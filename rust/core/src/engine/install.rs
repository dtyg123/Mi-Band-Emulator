//! Deliver a local package to MiWear using the guest filesystem and its normal
//! prepare / mass-receive handlers. Only the firmware can confirm installation.
use super::*;
use crate::package::{Package, PackageKind};
use md5::{Digest, Md5};
use std::sync::Arc;

// Entry points and outbound reply sites for each verified AP. An installation
// only succeeds after the guest has registered it or returned a matching reply.
struct Protocol {
    remove_staged: u64,
    app_prepare: u64,
    app_receive: u64,
    face_prepare: u64,
    face_receive: u64,
    face_lookup: u64,
    app_ready: u64,
    face_ready: u64,
    app_result: u64,
    face_result: u64,
}

fn protocol(board: Board) -> &'static Protocol {
    match board {
        Board::N67 => &Protocol {
            remove_staged: 0xc2c216c,
            app_prepare: 0xc2c5848,
            app_receive: 0xc2c59b0,
            face_prepare: 0xc317c6c,
            face_receive: 0xc3181f0,
            face_lookup: 0xc4562e8,
            app_ready: 0xc2c5908,
            face_ready: 0xc317de8,
            app_result: 0xc2c201a,
            face_result: 0xc318294,
        },
        Board::P67 => &Protocol {
            remove_staged: 0xc5469b4,
            app_prepare: 0xc549d5c,
            app_receive: 0xc549a34,
            face_prepare: 0xc5ec94c,
            face_receive: 0xc5ef3fc,
            face_lookup: 0xca788e0,
            app_ready: 0xc549de8,
            face_ready: 0xc5eca06,
            app_result: 0xc54a0cc,
            face_result: 0xc5ef59e,
        },
    }
}
// Borrow the unused low part of the simulator's existing 64 KiB mailbox.
pub(super) const BASE: u64 = 0x3000_0000;
const PATH: u64 = BASE + 0x40;
const ID: u64 = BASE + 0x100;
const EVENT: u64 = BASE + 0x200;
const MESSAGE: u64 = BASE + 0x240;
pub(super) const CHUNK: u64 = BASE + 0x1000;
pub(super) const CHUNK_LEN: usize = 48 * 1024;

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub enum InstallStatus {
    #[default]
    Idle,
    Working { percent: u8, message: String },
    Success(String),
    Failed(String),
}

#[derive(Default)]
pub(super) struct Installer {
    pub(super) files: files::Service,
    ui_started: bool,
    status: InstallStatus,
    job: Option<Job>,
    uncertain: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase { Directory, Open, Write, Close, Prepare, Receive, AwaitApp, Lookup, Cleanup }

struct Job {
    package: Arc<Package>,
    digest: [u8; 16],
    phase: Phase,
    fd: u32,
    opened: bool,
    offset: usize,
    in_call: bool,
    reply: Option<u8>,
    failure: Option<String>,
    since: Instant,
}

impl Engine {
    pub fn install_status(&self) -> &InstallStatus { &self.state.installer.status }

    /// Boot readiness is independent of pairing and of the desktop logo animation.
    pub fn install_ready(&self) -> bool {
        self.state.firmware.full_support() && self.state.power == PowerState::Running && self.state.installer.ui_started
    }

    pub fn install_package(&mut self, package: Arc<Package>) -> Result<(), String> {
        if !self.state.firmware.full_support() {
            return Err("请使用已适配的原版固件安装应用或表盘".into());
        }
        if !self.install_ready() {
            return Err("请等待手环启动完成后再安装".into());
        }
        let s = &mut self.state;
        if s.installer.files.busy() {
            return Err("请等待文件操作结束后再安装".into());
        }
        if s.installer.job.is_some() {
            return Err("已有安装任务正在进行".into());
        }
        if s.installer.uncertain {
            return Err("上次安装尚未确认结束，请先重启手环再重试".into());
        }
        package.validate_for_install()?;
        if package.id.is_empty() || package.id.len() >= 64 || package.id.contains('\0') {
            return Err("手环要求包名或表盘 ID 不超过 63 字节".into());
        }
        let digest = Md5::digest(&package.bytes).into();
        s.installer.job = Some(Job {
            package, digest, phase: Phase::Directory, fd: 0, opened: false, offset: 0,
            in_call: false, reply: None, failure: None, since: Instant::now(),
        });
        s.installer.progress(0, "准备传入手环");
        Ok(())
    }
}

impl Installer {
    pub(super) fn can_save(&self) -> bool {
        self.job.is_none() && !self.uncertain && self.files.can_save()
    }

    // On this AP the first LVGL commit is still a centered HyperOS splash.
    // The language picker and the restored watchface both paint outside it.
    pub(super) fn observe_ui(&mut self, frame: &[u8]) {
        if !self.ui_started && frame.len() == FRAME_BYTES {
            let quarter = FRAME_BYTES / 4;
            self.ui_started = frame[..quarter].iter().chain(&frame[3 * quarter..]).any(|&v| v != 0);
        }
    }

    pub(super) fn interrupted(&mut self) {
        self.files.interrupt();
        if self.job.take().is_some() || self.uncertain {
            self.status = InstallStatus::Failed("安装已被关机或重启中断，请重新选择安装包".into());
            // Do not checkpoint a partially transferred package at power-off.
            // A fresh boot clears the flag after replacing the guest CPU.
            self.uncertain = true;
        }
    }

    pub(super) fn after_reset(&self) -> Self {
        let mut next = Self::default();
        if self.job.is_some() || self.uncertain {
            next.status = InstallStatus::Failed("安装已被关机或重启中断，请重试".into());
        } else if matches!(self.status, InstallStatus::Failed(_)) {
            next.status = self.status.clone();
        }
        next
    }

    pub(super) fn check_timeout(&mut self) {
        self.files.check_timeout();
        // Never free a guest call's mailbox or retry while its stack is active.
        if self.job.as_ref().is_some_and(|job| job.since.elapsed() > Duration::from_secs(120)) {
            self.uncertain = true;
            self.status = InstallStatus::Failed("安装耗时过长，结果未确认；请重启手环后再重试".into());
        }
    }

    fn progress(&mut self, percent: u8, message: &str) {
        self.status = InstallStatus::Working { percent, message: message.into() };
    }
}

pub(super) fn configure(uc: &mut Cpu, ud: *mut c_void, board: Board) {
    let p = protocol(board);
    for site in [p.app_ready, p.face_ready, p.app_result, p.face_result] {
        add_code(uc, reply_hook, ud, site);
    }
}

unsafe extern "C" fn reply_hook(_: CpuHandle, address: u64, _: u32, data: *mut c_void) {
    let s = &mut *data.cast::<EngineState>();
    let Some(job) = s.installer.job.as_ref() else { return };
    let ptr = s.ops.reg_read(reg::R0);
    let p = protocol(s.firmware.profile.board);
    let offset = match (job.package.kind, job.phase) {
        (PackageKind::QuickApp, Phase::Prepare) if address == p.app_ready => 0x10,
        (PackageKind::Watchface, Phase::Prepare) if address == p.face_ready => 0x10,
        (PackageKind::Watchface, Phase::Receive) if address == p.face_result => 0x15,
        (PackageKind::QuickApp, Phase::Receive | Phase::AwaitApp) if address == p.app_result => {
            let Some(bytes) = s.read_bytes(ptr + 0x14, 4) else { return };
            let name = u32::from_le_bytes(bytes.try_into().unwrap());
            if s.read_c_string(name as u64, 64) != job.package.id.as_bytes() { return; }
            0x10
        }
        _ => return,
    };
    let reply = s.read_bytes(ptr + offset, 1).map(|v| v[0]);
    if let Some(job) = &mut s.installer.job { job.reply = reply; }
}

fn put_u32(buffer: &mut [u8], offset: usize, n: u32) {
    buffer[offset..offset + 4].copy_from_slice(&n.to_le_bytes());
}

// MiWear receives an event containing a pointer to the decoded request. The
// watchface transfer handler instead takes the mass-file descriptor directly.
fn message(job: &Job) -> [u8; 0x180] {
    let mut event = [0; 0x180];
    put_u32(&mut event, 0x18, MESSAGE as u32);
    let app = job.package.kind == PackageKind::QuickApp;
    let msg = &mut event[(MESSAGE - EVENT) as usize..];
    if job.phase == Phase::Prepare {
        msg[..2].copy_from_slice(if app { &[20, 1] } else { &[4, 4] });
        put_u32(msg, 0x10, ID as u32);
        if app { put_u32(msg, 0x14, job.package.version_code); }
        put_u32(msg, if app { 0x18 } else { 0x14 }, job.package.bytes.len() as u32);
    } else {
        msg[0] = 5;
        msg[4] = if app { 64 } else { 16 };
        msg[5..21].copy_from_slice(&job.digest);
        put_u32(msg, 0x18, job.package.bytes.len() as u32);
        put_u32(msg, 0x1c, job.package.bytes.len() as u32);
        event[0] = 1;
    }
    event
}

impl Job {
    fn call(&self, s: &EngineState) -> Result<(u64, [u64; 3]), String> {
        let fs = files::vfs(s.firmware.profile.board);
        let p = protocol(s.firmware.profile.board);
        let path = || format!("/data/mass/{}\0", hex_string(&self.digest));
        let write = |dst, bytes: &[u8]| s.write_bytes(dst, bytes).then_some(())
            .ok_or_else(|| "无法写入模拟器传输缓冲区".to_string());
        Ok(match self.phase {
            Phase::Directory => {
                write(BASE, b"/data/mass\0")?;
                write(PATH, path().as_bytes())?;
                write(ID, format!("{}\0", self.package.id).as_bytes())?;
                (fs.mkdir, [BASE, 0o777, 0])
            }
            Phase::Open => (fs.open, [PATH, 0x406, 0o666]),
            Phase::Write => {
                let end = (self.offset + CHUNK_LEN).min(self.package.bytes.len());
                write(CHUNK, &self.package.bytes[self.offset..end])?;
                (fs.write, [self.fd as u64, CHUNK, (end - self.offset) as u64])
            }
            Phase::Close => (fs.close, [self.fd as u64, 0, 0]),
            Phase::Prepare | Phase::Receive => {
                write(EVENT, &message(self))?;
                match (self.package.kind, self.phase == Phase::Prepare) {
                    (PackageKind::QuickApp, true) => (p.app_prepare, [EVENT, 0, 0]),
                    (PackageKind::QuickApp, false) => (p.app_receive, [EVENT, 0, 0]),
                    (PackageKind::Watchface, true) => (p.face_prepare, [EVENT, 0, 0]),
                    (PackageKind::Watchface, false) => (p.face_receive, [MESSAGE + 4, 0, 0]),
                }
            }
            Phase::Lookup => (p.face_lookup, [ID, 0, 0]),
            Phase::Cleanup => (p.remove_staged, [PATH, 0, 0]),
            Phase::AwaitApp => return Err("正在等待快应用安装结果".into()),
        })
    }
}

pub(super) fn dispatch(s: &mut EngineState) -> bool {
    let Some(mut job) = s.installer.job.take() else { return files::dispatch(s) };
    if job.phase == Phase::AwaitApp {
        if job.reply.is_some() { s.installer.uncertain = false; }
        match job.reply {
            Some(0) => s.installer.status = InstallStatus::Success(format!("{} 已安装，可在手环应用列表中查看", job.package.name)),
            Some(code) => s.installer.status = InstallStatus::Failed(format!("固件拒绝安装快应用（状态 {code}），请检查包的签名和兼容性")),
            None if job.since.elapsed() > Duration::from_secs(90) => {
                s.installer.uncertain = true;
                s.installer.status = InstallStatus::Failed("等待固件确认超时，请在应用列表中核对结果，重启手环后再重试".into());
            }
            None => s.installer.job = Some(job),
        }
        return false;
    }
    let (pc, args) = match job.call(s) {
        Ok(call) => call,
        Err(reason) => {
            if job.phase != Phase::Cleanup {
                job.failure = Some(reason);
                job.phase = if job.opened { Phase::Close } else { Phase::Cleanup };
                s.installer.job = Some(job);
            } else {
                s.installer.status = InstallStatus::Failed(format!("{reason}；临时文件未能清理，请重启手环"));
            }
            return false;
        }
    };
    job.in_call = true;
    s.installer.job = Some(job);
    enter(s, pc, args)
}

pub(super) fn enter(s: &mut EngineState, pc: u64, args: [u64; 3]) -> bool {
    s.setup_saved = Some(s.read_regs());
    for (reg, value) in [reg::R0, reg::R1, reg::R2].into_iter().zip(args) {
        s.ops.reg_write(reg, value);
    }
    s.ops.reg_write(reg::LR, SETUP_RETURN | 1);
    s.ops.reg_write(reg::PC, pc | 1);
    true
}

// Return from exactly one guest call. Other UI operations share SETUP_RETURN.
pub(super) fn returned(s: &mut EngineState) {
    files::returned(s);
    if !s.installer.job.as_ref().is_some_and(|job| job.in_call) { return; }
    let mut job = s.installer.job.take().unwrap();
    job.in_call = false;
    let result = s.ops.reg_read(reg::R0) as i32;
    if s.touch_debug {
        eprintln!("[install] {:?}: {result} reply={:?}", job.phase, job.reply);
    }
    job.phase = match job.phase {
        Phase::Directory => Phase::Open, // An existing directory is fine.
        Phase::Open if result < 0 => {
            s.installer.status = InstallStatus::Failed("无法在手环中创建安装临时文件".into());
            return;
        }
        Phase::Open => { job.fd = result as u32; job.opened = true; Phase::Write }
        Phase::Write => {
            let len = job.package.bytes.len();
            if result <= 0 || result as usize > (len - job.offset).min(CHUNK_LEN) {
                job.failure = Some("手环写入失败，请检查剩余空间".into());
                Phase::Close
            } else {
                job.offset += result as usize;
                s.installer.progress((job.offset * 85 / len) as u8, "正在传入手环");
                if job.offset == len { Phase::Close } else { Phase::Write }
            }
        }
        Phase::Close => {
            job.opened = false;
            if result < 0 || job.failure.is_some() {
                job.failure.get_or_insert_with(|| "手环保存安装包失败".into());
                Phase::Cleanup
            } else {
                s.installer.progress(88, "等待固件检查安装条件");
                Phase::Prepare
            }
        }
        Phase::Prepare => match job.reply.take() {
            Some(0) => {
                s.installer.progress(92, "正在由手环安装");
                Phase::Receive
            }
            code => {
                job.failure = Some(match code {
                    Some(1) => "手环当前忙，请稍后重试".into(),
                    Some(3 | 7) => "固件拒绝安装，请检查剩余空间和安装数量".into(),
                    Some(n) => format!("固件拒绝安装请求（状态 {n}）"),
                    None => "固件未确认安装请求".into(),
                });
                Phase::Cleanup
            }
        },
        Phase::Receive if job.package.kind == PackageKind::QuickApp => {
            job.since = Instant::now();
            Phase::AwaitApp
        }
        Phase::Receive if job.reply == Some(1) => Phase::Lookup,
        Phase::Receive => {
            job.failure = Some("固件未能加载此表盘，请检查机型和资源格式".into());
            Phase::Cleanup
        }
        Phase::Lookup => {
            s.installer.uncertain = false;
            let active = result != 0 && s.read_bytes(result as u32 as u64 + 0x90, 1).as_deref() == Some(&[1]);
            s.installer.status = if active {
                InstallStatus::Success(format!("表盘 {} 已安装并启用", job.package.id))
            } else if result != 0 {
                InstallStatus::Success("表盘已安装，请在手环上选择表盘".into())
            } else {
                InstallStatus::Failed("固件未在表盘列表中登记此表盘".into())
            };
            return;
        }
        Phase::Cleanup => {
            let mut reason = job.failure.unwrap_or_else(|| "安装失败".into());
            if result != 0 { reason.push_str("；临时文件清理未确认，请重启手环后重试"); }
            s.installer.status = InstallStatus::Failed(reason);
            return;
        }
        Phase::AwaitApp => unreachable!(),
    };
    s.installer.job = Some(job);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn boot_splashes_do_not_enable_installation_and_reset_requires_a_new_ui() {
        let mut installer = Installer::default();
        let mut frame = vec![0; FRAME_BYTES];
        installer.observe_ui(&frame);
        frame[FRAME_BYTES / 2] = 255;
        installer.observe_ui(&frame);
        assert!(!installer.ui_started);
        frame[FRAME_BYTES / 8] = 34;
        installer.observe_ui(&frame);
        assert!(installer.ui_started);
        assert!(!installer.after_reset().ui_started);
    }

    fn job(kind: PackageKind, phase: Phase) -> Job {
        Job {
            package: Arc::new(Package { kind, id: "1234567890".into(), name: "测试".into(),
                version: "1".into(), version_code: 4, bytes: Arc::from([1u8; 12]) }),
            digest: [7; 16], phase, fd: 0, opened: false, offset: 0, in_call: false,
            reply: None, failure: None, since: Instant::now(),
        }
    }

    #[test]
    fn decoded_requests_use_distinct_prepare_and_transfer_layouts() {
        for kind in [PackageKind::QuickApp, PackageKind::Watchface] {
            let mut task = job(kind, Phase::Prepare);
            let request = message(&task);
            let msg = &request[(MESSAGE - EVENT) as usize..];
            assert_eq!(&request[0x18..0x1c], &(MESSAGE as u32).to_le_bytes());
            assert_eq!(&msg[0x10..0x14], &(ID as u32).to_le_bytes());
            assert_eq!(&msg[..2], if kind == PackageKind::QuickApp { &[20, 1] } else { &[4, 4] });
            task.phase = Phase::Receive;
            let request = message(&task);
            let msg = &request[(MESSAGE - EVENT) as usize..];
            assert_eq!(request[0], 1);
            assert_eq!(&msg[5..21], &[7; 16]);
            assert_eq!(&msg[0x1c..0x20], &12u32.to_le_bytes());
        }
    }

    #[test]
    fn interrupted_and_timed_out_installs_cannot_silently_become_idle() {
        let mut installer = Installer { job: Some(job(PackageKind::QuickApp, Phase::AwaitApp)),
            ..Installer::default() };
        assert!(!installer.can_save());
        installer.job.as_mut().unwrap().since = Instant::now() - Duration::from_secs(121);
        installer.check_timeout();
        assert!(installer.uncertain && installer.job.is_some());
        assert!(matches!(installer.status, InstallStatus::Failed(_)));
        let next = installer.after_reset();
        assert!(!next.uncertain && next.job.is_none());
        assert!(matches!(next.status, InstallStatus::Failed(_)));
        installer.interrupted();
        assert!(installer.job.is_none() && !installer.can_save());
        assert!(installer.after_reset().can_save());
        assert!(matches!(installer.after_reset().status, InstallStatus::Failed(_)));
    }
}

//! NuttX files. All operations run in the guest's UI thread,
//! serialized with package installation. No guest path becomes a host path.
pub mod bridge;

use super::{
    install::{self, BASE, CHUNK, CHUNK_LEN}, Board,
    reg, Engine, EngineState,
};
use std::{
    fs::File,
    io::{Read, Seek, SeekFrom},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

// Both ABIs use nx_stat(path, stat, follow_links) with negative errno.
// POSIX calls and errno_location must execute on the same guest UI thread.
pub(super) struct Vfs {
    nx_stat: u64,
    errno_location: u64,
    read: u64,
    rename: u64,
    rmdir: u64,
    unlink: u64,
    pub(super) open: u64,
    pub(super) close: u64,
    pub(super) write: u64,
    pub(super) mkdir: u64,
}

pub(super) fn vfs(board: Board) -> &'static Vfs {
    match board {
        Board::N67 => &Vfs {
            nx_stat: 0xc37d0bc,
            errno_location: 0xc0e4b6c,
            read: 0xc37f9ea,
            rename: 0xc37fa24,
            rmdir: 0xc37fd08,
            unlink: 0xc3800e8,
            open: 0xc37f760,
            close: 0xc37eff8,
            write: 0xc380106,
            mkdir: 0xc37f69c,
        },
        Board::P67 => &Vfs {
            nx_stat: 0xc1d1df0,
            errno_location: 0xc1e45bc,
            read: 0xc1d129c,
            rename: 0xc1d12e8,
            rmdir: 0xc1d1648,
            unlink: 0xc1d2444,
            open: 0xc1d0a98,
            close: 0xc1b9e48,
            write: 0xc1d2640,
            mkdir: 0xc1d05e8,
        },
    }
}
const SECOND: u64 = BASE + (CHUNK - BASE) / 2;
const DIRENT: usize = 98; // d_type, d_name[97]
#[cfg(test)]
pub const USER: &str = "/data/user";
const INTERRUPTED: &str = "文件操作已被关机或重启中断";

#[derive(Clone, Debug)]
enum UploadSource {
    File(Arc<File>),
    Bytes(Arc<[u8]>),
}

/// The host supplies file bytes or an open host file. Never derive a host path from the guest.
#[derive(Clone, Debug)]
pub struct Upload {
    source: UploadSource,
    size: u64,
}

impl PartialEq for Upload {
    fn eq(&self, other: &Self) -> bool {
        match (&self.source, &other.source) {
            (UploadSource::File(a), UploadSource::File(b)) => Arc::ptr_eq(a, b),
            (UploadSource::Bytes(a), UploadSource::Bytes(b)) => a == b,
            _ => false,
        }
    }
}
impl Eq for Upload {}

impl Upload {
    pub fn new(file: File) -> Result<Self, String> {
        let meta = file.metadata().map_err(|e| e.to_string())?;
        if !meta.is_file() {
            return Err("请选择普通文件".into());
        }
        Ok(Self { source: UploadSource::File(Arc::new(file)), size: meta.len() })
    }

    pub fn from_bytes(bytes: impl Into<Arc<[u8]>>) -> Self {
        let bytes = bytes.into();
        let size = bytes.len() as u64;
        Self { source: UploadSource::Bytes(bytes), size }
    }

    pub fn size(&self) -> u64 {
        self.size
    }

    fn read_chunk(&self, pos: u64, buf: &mut [u8]) -> Result<(), String> {
        match &self.source {
            UploadSource::File(file) => {
                let mut file = &**file;
                file.seek(SeekFrom::Start(pos))
                    .and_then(|_| file.read_exact(buf))
                    .map_err(|e| format!("读取电脑文件失败：{e}"))
            }
            UploadSource::Bytes(bytes) => {
                let start = usize::try_from(pos).map_err(|_| "文件偏移超出范围".to_string())?;
                let end = start.checked_add(buf.len()).ok_or("文件偏移超出范围")?;
                let slice = bytes.get(start..end).ok_or("读取上传数据失败")?;
                buf.copy_from_slice(slice);
                Ok(())
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Request {
    Stat { path: String, follow: bool },
    List(String),
    Read(String),
    CreateDir(String),
    Import(String, Arc<[u8]>),
    Upload { path: String, source: Upload, replace: bool },
    Rename(String, String),
    ReplaceByRename(String, String),
    Move { from: String, to: String, replace: bool },
    Delete(String, bool), // true for an empty directory
}

#[derive(Debug, PartialEq, Eq)]
pub struct Entry {
    pub name: String,
    pub directory: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Reply {
    Metadata { directory: bool, link: bool, size: u64, modified: u64 },
    Missing,
    Entries(Vec<Entry>),
    Data(Vec<u8>),
    Changed,
}

pub type Response = Result<Reply, String>;

pub fn child(parent: &str, name: &str) -> Result<String, String> {
    if matches!(name, "" | "." | "..") || name.contains(['/', '\0']) {
        return Err("请输入单个有效的手环文件名".into());
    }
    if name.len() > DIRENT - 2 {
        return Err("文件名超过固件目录项可容纳的 96 个 UTF-8 字节".into());
    }
    let path = format!("{}/{name}", parent.trim_end_matches('/'));
    check_buffer(&path)?;
    Ok(path)
}

fn check_buffer(path: &str) -> Result<(), String> {
    if path.len() >= (SECOND - BASE) as usize {
        return Err("路径超过固件调用缓冲区".into());
    }
    Ok(())
}

impl Request {
    fn path(&self) -> &str {
        match self {
            Self::Stat { path: p, .. }
            | Self::Move { from: p, .. }
            | Self::List(p)
            | Self::Read(p)
            | Self::CreateDir(p)
            | Self::Import(p, _)
            | Self::Upload { path: p, .. }
            | Self::Rename(p, _)
            | Self::ReplaceByRename(p, _)
            | Self::Delete(p, _) => p,
        }
    }

    fn validate(&self) -> Result<(), String> {
        let path = self.path();
        if path == "/" && matches!(self, Self::List(_) | Self::Stat { .. }) {
            return Ok(());
        }
        let relative = path.strip_prefix('/').ok_or("请输入手环绝对路径")?;
        check_buffer(path)?;
        for part in relative.split('/') {
            child("", part)?;
        }
        let parent = path.rsplit_once('/').unwrap().0;
        if let Self::Move { to, .. } = self {
            Self::CreateDir(to.clone()).validate()?;
            if to == path || to.strip_prefix(path).is_some_and(|s| s.starts_with('/')) {
                return Err("不能将目录移入自身".into());
            }
        }
        if let Self::Rename(_, name) | Self::ReplaceByRename(_, name) = self {
            if child(parent, name)? == path {
                return Err("新名称与原名称相同".into());
            }
        }
        Ok(())
    }

    fn modifies(&self) -> bool {
        !matches!(self, Self::Read(_) | Self::List(_) | Self::Stat { .. })
    }

    fn import_size(&self) -> Option<u64> {
        match self {
            Self::Import(_, data) => Some(data.len() as u64),
            Self::Upload { source, .. } => Some(source.size),
            _ => None,
        }
    }
}

#[derive(Default)]
pub(super) struct Service {
    job: Option<Job>,
    result: Option<Response>,
    interrupted_write: bool,
}

impl Service {
    pub(super) fn busy(&self) -> bool {
        self.job.is_some() || self.interrupted_write
    }
    pub(super) fn can_save(&self) -> bool {
        !self.interrupted_write && !self.job.as_ref().is_some_and(|j| j.request.modifies())
    }

    pub(super) fn interrupt(&mut self) {
        if let Some(job) = self.job.take() {
            self.interrupted_write = job.request.modifies();
            self.result = Some(Err(INTERRUPTED.into()));
        }
    }

    // Called between guest calls, before sending MiWear the power command.
    // A reboot retains NAND, so cancelling the checkpoint alone is insufficient.
    pub(super) fn prepare_shutdown(&mut self) -> bool {
        let Some(job) = &mut self.job else { return false };
        debug_assert!(!job.in_call);
        if job.cancel(INTERRUPTED) {
            return true; // Close the live descriptor and unlink a partial import.
        }
        self.job = None;
        self.result = Some(Err(INTERRUPTED.into()));
        false
    }

    pub(super) fn check_timeout(&mut self) {
        let Some(job) = &mut self.job else { return };
        if job.timed_out || job.last_progress.elapsed() < Duration::from_secs(90) {
            return;
        }
        job.timed_out = true;
        self.result = Some(Err("手环文件操作超时，请重启手环后刷新".into()));
        // Keep in-flight calls and open descriptors until the guest returns.
        // Never start a delayed create, rename or delete after reporting failure.
        if !job.in_call && !job.cancel("操作超时") {
            self.job = None;
        }
    }
}

impl Engine {
    pub fn request_files(&mut self, request: Request) -> Result<(), String> {
        if !self.install_ready() {
            return Err("请等待手环启动完成".into());
        }
        let installer = &mut self.state.installer;
        if !installer.can_save() || installer.files.busy() || installer.files.result.is_some() {
            return Err("请等待安装或文件操作完成后重试".into());
        }
        request.validate()?;
        installer.files.job = Some(Job::new(request));
        super::power::wake_setup_ui(&mut self.state);
        Ok(())
    }

    pub fn take_file_result(&mut self) -> Option<Response> {
        self.state.installer.files.result.take()
    }

    /// Leave a native call in progress alone. Dispatch handles cancellation between calls.
    pub fn cancel_file_transfer(&mut self) {
        if let Some(job) = &mut self.state.installer.files.job {
            if !job.request.modifies() || job.request.import_size().is_some() {
                job.cancel_requested = true;
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Errno,
    Check,
    Destination,
    Open,
    Transfer,
    Close,
    Change,
    Commit,
    Cleanup,
}

struct Job {
    request: Request,
    phase: Phase,
    fd: u64,
    offset: u64,
    errno: u64,
    staging: Option<String>,
    stream: bool,
    cancel_requested: bool,
    bytes: Vec<u8>,
    entries: Vec<Entry>,
    failure: Option<String>,
    in_call: bool,
    last_progress: Instant,
    timed_out: bool,
}

impl Job {
    fn new(request: Request) -> Self {
        Self {
            request,
            phase: Phase::Errno,
            fd: 0,
            offset: 0,
            errno: 0,
            staging: None,
            stream: false,
            cancel_requested: false,
            bytes: vec![],
            entries: vec![],
            failure: None,
            in_call: false,
            last_progress: Instant::now(),
            timed_out: false,
        }
    }

    fn cancel(&mut self, reason: &str) -> bool {
        match self.phase {
            Phase::Transfer => {
                self.failure = Some(reason.into());
                self.phase = Phase::Close;
                true
            }
            Phase::Commit => {
                self.failure = Some(reason.into());
                self.phase = Phase::Cleanup;
                true
            }
            Phase::Close | Phase::Cleanup => true,
            _ => false,
        }
    }

    fn prepare_call(&mut self) -> bool {
        if self.cancel_requested && !self.timed_out {
            self.cancel_requested = false;
            return self.cancel("已取消文件传输");
        }
        true
    }

    fn call(&self, s: &EngineState) -> Result<(u64, [u64; 3]), String> {
        let fs = vfs(s.firmware.profile.board);
        let path = self.request.path();
        let put = |ptr, data: &[u8]| {
            s.write_bytes(ptr, data).then_some(()).ok_or_else(|| "无法访问手环文件缓冲区".to_string())
        };
        Ok(match self.phase {
            Phase::Errno => (fs.errno_location, [0; 3]),
            Phase::Check => {
                put(BASE, format!("{path}\0").as_bytes())?;
                let follow = match self.request {
                    Request::Stat { follow, .. } => follow,
                    _ => !self.request.modifies(),
                };
                (fs.nx_stat, [BASE, CHUNK, u64::from(follow)])
            }
            Phase::Destination => {
                let destination = match &self.request {
                    Request::Rename(_, name) | Request::ReplaceByRename(_, name) => {
                        child(path.rsplit_once('/').unwrap().0, name)?
                    }
                    Request::Move { to, .. } => to.clone(),
                    _ => unreachable!(),
                };
                put(SECOND, format!("{destination}\0").as_bytes())?;
                (fs.nx_stat, [SECOND, CHUNK, 0])
            }
            Phase::Open => {
                if let Some(staging) = &self.staging {
                    put(SECOND, format!("{path}\0").as_bytes())?;
                    put(BASE, format!("{staging}\0").as_bytes())?;
                }
                // O_DIRECTORY|O_RDONLY, O_WRONLY|O_CREAT|O_EXCL, O_RDONLY; all CLOEXEC.
                let flags = match self.request {
                    Request::List(_) => 0xc01,
                    Request::Import(..) | Request::Upload { .. } => 0x40e,
                    Request::Read(_) if self.stream => 0x441, // O_RDONLY | O_NONBLOCK | O_CLOEXEC
                    _ => 0x401,
                };
                (fs.open, [BASE, flags, 0o600])
            }
            Phase::Transfer => match &self.request {
                Request::Import(_, data) => {
                    let start = self.offset as usize;
                    let n = (data.len() - start).min(CHUNK_LEN);
                    put(CHUNK, &data[start..start + n])?;
                    (fs.write, [self.fd, CHUNK, n as u64])
                }
                Request::Upload { source, .. } => {
                    let n = (source.size - self.offset).min(CHUNK_LEN as u64) as usize;
                    match &source.source {
                        UploadSource::Bytes(bytes) => {
                            let start = usize::try_from(self.offset).map_err(|_| "文件偏移超出范围".to_string())?;
                            let end = start.checked_add(n).ok_or("文件偏移超出范围")?;
                            let slice = bytes.get(start..end).ok_or("读取上传数据失败")?;
                            put(CHUNK, slice)?;
                        }
                        UploadSource::File(_) => {
                            let mut buf = vec![0; n];
                            source.read_chunk(self.offset, &mut buf)?;
                            put(CHUNK, &buf)?;
                        }
                    }
                    (fs.write, [self.fd, CHUNK, n as u64])
                }
                Request::List(_) => (fs.read, [self.fd, CHUNK, DIRENT as u64]),
                _ => (fs.read, [self.fd, CHUNK, CHUNK_LEN as u64]),
            },
            Phase::Close => (fs.close, [self.fd, 0, 0]),
            Phase::Commit => (fs.rename, [BASE, SECOND, 0]),
            Phase::Cleanup => (fs.unlink, [BASE, 0, 0]),
            Phase::Change => match self.request {
                Request::CreateDir(_) => (fs.mkdir, [BASE, 0o755, 0]),
                Request::Rename(..) | Request::ReplaceByRename(..) | Request::Move { .. } => (fs.rename, [BASE, SECOND, 0]),
                Request::Delete(_, dir) => (if dir { fs.rmdir } else { fs.unlink }, [BASE, 0, 0]),
                _ => unreachable!(),
            },
        })
    }

    fn checked(&mut self, s: &EngineState, rc: i32) -> Result<(), String> {
        if let Request::Upload { path, replace: true, .. } = &self.request {
            if rc == 0 {
                if file_kind(s)? == 0x4000 {
                    return Err("目标是目录，请在目录内导入文件".into());
                }
                // Never truncate the old file. Publish the new file with a guest rename after close.
                static NEXT: AtomicU64 = AtomicU64::new(1);
                let token = NEXT.fetch_add(1, Ordering::Relaxed);
                self.staging = Some(child(
                    path.rsplit_once('/').unwrap().0,
                    &format!(".n67-{:x}-{token:x}", std::process::id()),
                )?);
                self.phase = Phase::Open;
                return Ok(());
            }
        }
        if matches!(self.request, Request::CreateDir(_)) || self.request.import_size().is_some() {
            check_absent(rc)?;
            self.phase =
                if matches!(self.request, Request::CreateDir(_)) { Phase::Change } else { Phase::Open };
            return Ok(());
        }
        if rc != 0 {
            return Err(format!("手环路径不存在或无法访问（{rc}）"));
        }
        let kind = file_kind(s)?;
        self.phase = match self.request {
            Request::List(_) if kind == 0x4000 => Phase::Open,
            Request::Read(_) if kind != 0x4000 => {
                self.stream = kind != 0x8000;
                Phase::Open
            }
            Request::Rename(..) | Request::ReplaceByRename(..) | Request::Move { .. } => Phase::Destination,
            Request::Delete(_, dir) if dir == (kind == 0x4000) => Phase::Change,
            _ => return Err("文件类型已变化或不受支持，请刷新".into()),
        };
        Ok(())
    }

    fn transfer(&mut self, s: &EngineState, rc: i32) -> Result<(), String> {
        if rc < 0 || rc as usize > CHUNK_LEN {
            return Err("读写失败，请检查手环空间和文件状态".into());
        }
        let n = rc as usize;
        if let Some(size) = self.request.import_size() {
            if n == 0 || n as u64 > size - self.offset {
                return Err("写入失败，手环空间可能不足".into());
            }
            self.offset += n as u64;
            if self.offset == size {
                self.phase = Phase::Close;
            }
        } else if n == 0 {
            self.phase = Phase::Close;
        } else if matches!(self.request, Request::List(_)) {
            if n != DIRENT {
                return Err("手环返回了不完整的目录项".into());
            }
            let raw = s.read_array::<DIRENT>(CHUNK).ok_or("读取目录项失败")?;
            let end = raw[1..].iter().position(|&c| c == 0).ok_or("目录项过长")?;
            let name = std::str::from_utf8(&raw[1..1 + end]).map_err(|_| "目录含非 UTF-8 文件名")?;
            if !matches!(name, "." | ".." | "") {
                self.entries.try_reserve(1).map_err(|_| "电脑内存不足，无法继续读取目录")?;
                self.entries.push(Entry { name: name.into(), directory: raw[0] == 4 });
            }
        } else {
            let start = self.bytes.len();
            self.bytes.try_reserve(n).map_err(|_| "电脑内存不足，无法继续读取文件")?;
            self.bytes.resize(start + n, 0);
            if s.ops.mem_read(CHUNK, &mut self.bytes[start..]).is_err() {
                self.bytes.truncate(start);
                return Err("读取手环数据失败".into());
            }
        }
        Ok(())
    }

    fn advance(&mut self, s: &EngineState, rc: i32) -> Result<Option<Reply>, String> {
        match self.phase {
            Phase::Errno => {
                self.errno = rc as u32 as u64;
                self.phase = Phase::Check;
            }
            Phase::Check if matches!(self.request, Request::Stat { .. }) && rc == -2 => {
                return Ok(Some(Reply::Missing));
            }
            Phase::Check if matches!(self.request, Request::Stat { .. }) && rc == 0 => {
                let stat = s.read_array::<64>(CHUNK).ok_or("无法读取文件属性")?;
                let kind = u32::from_le_bytes(stat[8..12].try_into().unwrap()) & 0xf000;
                // The two NuttX ABIs place st_size and st_mtim.tv_sec eight bytes apart.
                let offset = match s.firmware.profile.board { Board::N67 => 24, Board::P67 => 32 };
                let field = |at| u64::from_le_bytes(stat[at..at + 8].try_into().unwrap());
                return Ok(Some(Reply::Metadata {
                    directory: kind == 0x4000,
                    link: kind == 0xa000,
                    size: if kind == 0x4000 { 0 } else { field(offset) },
                    modified: field(offset + 24),
                }));
            }
            Phase::Check => self.checked(s, rc)?,
            Phase::Destination => {
                if rc != 0 || !matches!(self.request, Request::ReplaceByRename(..) | Request::Move { replace: true, .. }) {
                    check_absent(rc)?;
                }
                self.phase = Phase::Change;
            }
            Phase::Open => {
                if rc < 0 {
                    return Err(self.os_error(s, "打开"));
                }
                self.fd = rc as u64;
                self.phase =
                    if self.request.import_size() == Some(0) { Phase::Close } else { Phase::Transfer };
            }
            Phase::Transfer => {
                if let Err(error) = self.transfer(s, rc) {
                    self.failure = Some(if rc < 0 { self.os_error(s, "读写") } else { error });
                    self.phase = Phase::Close;
                }
            }
            Phase::Close => {
                if rc != 0 {
                    self.failure = Some("手环关闭文件失败".into());
                }
                if self.failure.is_some() && self.request.import_size().is_some() {
                    self.phase = Phase::Cleanup;
                } else if let Some(error) = self.failure.take() {
                    return Err(error);
                } else if self.staging.is_some() {
                    self.phase = Phase::Commit;
                } else {
                    return Ok(Some(match self.request {
                        Request::List(_) => {
                            self.entries
                                .sort_by(|a, b| b.directory.cmp(&a.directory).then(a.name.cmp(&b.name)));
                            Reply::Entries(std::mem::take(&mut self.entries))
                        }
                        Request::Read(_) => Reply::Data(std::mem::take(&mut self.bytes)),
                        _ => Reply::Changed,
                    }));
                }
            }
            Phase::Cleanup => {
                return Err(if rc == 0 {
                    self.failure.take().unwrap()
                } else {
                    "导入失败，手环中可能留有不完整文件，请刷新检查".into()
                })
            }
            Phase::Commit if rc != 0 => {
                self.failure = Some(self.os_error(s, "替换"));
                self.phase = Phase::Cleanup;
            }
            Phase::Change if rc != 0 => return Err(self.os_error(s, "修改")),
            Phase::Change | Phase::Commit => return Ok(Some(Reply::Changed)),
        }
        Ok(None)
    }

    fn os_error(&self, s: &EngineState, op: &str) -> String {
        let code = s.read_array::<4>(self.errno).map(u32::from_le_bytes).unwrap_or(0);
        let reason = match code {
            1 | 13 => "权限不足",
            2 => "路径不存在",
            17 => "目标已存在",
            21 => "目标是目录",
            22 if self.request.import_size().is_some() && self.offset > 0 => {
                "固件拒绝继续写入，请检查剩余空间和文件状态"
            }
            22 => "参数无效",
            27 => "文件超过文件系统可用范围",
            28 => "空间不足",
            30 => "只读文件系统",
            36 => "名称过长",
            39 => "目录非空",
            _ => "文件系统拒绝操作",
        };
        let progress =
            if self.offset == 0 { String::new() } else { format!("，已写入 {} 字节", self.offset) };
        format!("手环{op}失败：{reason}（errno {code}{progress}）")
    }
}

fn file_kind(s: &EngineState) -> Result<u32, String> {
    let mode = s.read_array::<4>(CHUNK + 8).ok_or("无法读取文件属性")?;
    Ok(u32::from_le_bytes(mode) & 0xf000)
}

fn check_absent(rc: i32) -> Result<(), String> {
    match rc {
        -2 => Ok(()), // ENOENT
        0 => Err("已存在同名文件或目录，请换个名称".into()),
        _ => Err(format!("无法检查目标路径（{rc}）")),
    }
}

pub(super) fn dispatch(s: &mut EngineState) -> bool {
    let Some(mut job) = s.installer.files.job.take() else { return false };
    if !job.prepare_call() {
        s.installer.files.result = Some(Err("已取消文件传输".into()));
        return false;
    }
    let (pc, args) = match job.call(s) {
        Ok(call) => call,
        Err(error) => {
            if job.phase == Phase::Transfer {
                job.failure = Some(error);
                job.phase = Phase::Close;
                s.installer.files.job = Some(job);
            } else {
                s.installer.files.result = Some(Err(error));
            }
            return false;
        }
    };
    job.in_call = true;
    s.installer.files.job = Some(job);
    install::enter(s, pc, args)
}

pub(super) fn returned(s: &mut EngineState) {
    if !s.installer.files.job.as_ref().is_some_and(|j| j.in_call) {
        return;
    }
    let mut job = s.installer.files.job.take().unwrap();
    job.in_call = false;
    let rc = s.ops.reg_read(reg::R0) as i32;
    if s.touch_debug {
        eprintln!("[files] {:?}: {rc}", job.phase);
    }
    match job.advance(s, rc) {
        Ok(None) => {
            job.last_progress = Instant::now();
            if !job.timed_out || job.cancel("操作超时") {
                s.installer.files.job = Some(job);
            }
        }
        Ok(Some(reply)) if !job.timed_out => s.installer.files.result = Some(Ok(reply)),
        Err(error) if !job.timed_out => s.installer.files.result = Some(Err(error)),
        _ => (),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Request::*;

    #[test]
    fn allow_all_guest_mounts_and_keep_component_boundaries() {
        assert!(List("/".into()).validate().is_ok());
        assert_eq!(child("/", "dev").unwrap(), "/dev");
        for path in ["/tmp/test", "/system/font", "/data/app/watchface", USER, "/data/user2/file", "/dev"] {
            assert!(List(path.into()).validate().is_ok());
            assert!(Delete(path.into(), true).validate().is_ok());
            assert!(Rename(path.into(), "moved".into()).validate().is_ok());
            assert!(Import(path.into(), Arc::from([])).validate().is_ok());
        }
        for path in [
            "",
            "data/file",
            "//data",
            "/data/user/",
            "/data//x",
            "/data/user/./x",
            "/data/user/../db",
            "/data/user/x\0y",
        ] {
            assert!(Read(path.into()).validate().is_err(), "{path:?}");
        }
        assert!(CreateDir(USER.into()).validate().is_ok());
        assert!(CreateDir("/data/user/目录/照片".into()).validate().is_ok());
    }

    #[test]
    fn stat_is_read_only_and_moves_validate_both_paths() {
        for follow in [true, false] {
            let stat = Stat { path: "/".into(), follow };
            assert!(stat.validate().is_ok());
            assert!(!stat.modifies());
        }
        let move_to = |to: &str| Move { from: "/data/a".into(), to: to.into(), replace: true };
        for target in ["/", "relative", "/data/../a", "/data/a", "/data/a/sub"] {
            assert!(move_to(target).validate().is_err());
        }
        assert!(move_to("/data/ab").validate().is_ok());
        assert!(move_to("/tmp/文件").validate().is_ok());
        assert!(move_to("/tmp/文件").modifies());
    }

    #[test]
    fn check_byte_lengths_names_and_collision_errors() {
        let p = child(USER, &"名".repeat(32)).unwrap();
        for name in ["", "..", "dir/x", "x\0y", &"名".repeat(33)] {
            assert!(Rename(p.clone(), name.into()).validate().is_err());
        }
        assert!(child(&"/abcd".repeat(54), "a").is_ok());
        assert!(child(&"/abcd".repeat(500), "a").is_err());
        assert!(check_absent(-2).is_ok());
        for rc in [-13, -5, 0, 1] {
            assert!(check_absent(rc).is_err());
        }
        assert!(Import(p, vec![0; 8 * 1024 * 1024 + 1].into()).validate().is_ok());
    }

    #[test]
    fn save_gate_and_interruption_follow_the_operation() {
        for (request, read_only) in
            [(List(USER.into()), true), (CreateDir(child(USER, "new").unwrap()), false)]
        {
            let mut files = Service { job: Some(Job::new(request)), ..Default::default() };
            assert!(files.busy());
            assert_eq!(files.can_save(), read_only);
            files.interrupt();
            assert_eq!(files.can_save(), read_only);
            assert!(matches!(files.result, Some(Err(_))));
        }
    }

    #[test]
    fn shutdown_drops_unstarted_changes_but_drains_open_files_before_power_off() {
        for (phase, expected) in [
            (Phase::Errno, None),
            (Phase::Check, None),
            (Phase::Open, None),
            (Phase::Change, None),
            (Phase::Transfer, Some(Phase::Close)),
            (Phase::Close, Some(Phase::Close)),
            (Phase::Commit, Some(Phase::Cleanup)),
            (Phase::Cleanup, Some(Phase::Cleanup)),
        ] {
            let mut job = Job::new(Import("/data/user/test".into(), Arc::from([42])));
            job.phase = phase;
            let mut files = Service { job: Some(job), ..Default::default() };
            assert_eq!(files.prepare_shutdown(), expected.is_some());
            assert_eq!(files.job.as_ref().map(|job| job.phase), expected);
            assert_eq!(files.can_save(), expected.is_none());
            if phase == Phase::Transfer {
                assert_eq!(files.job.unwrap().failure.as_deref(), Some(INTERRUPTED));
            } else if expected.is_none() {
                assert_eq!(files.result, Some(Err(INTERRUPTED.into())));
            }
        }
    }

    #[test]
    fn cancel_before_transfer_or_publish_cannot_overwrite_the_destination() {
        for (phase, next) in [
            (Phase::Open, None),
            (Phase::Transfer, Some(Phase::Close)),
            (Phase::Commit, Some(Phase::Cleanup)),
        ] {
            let mut job = Job::new(Import("/data/keep".into(), Arc::from([1])));
            job.phase = phase;
            job.cancel_requested = true;
            assert_eq!(job.prepare_call(), next.is_some());
            if let Some(next) = next {
                assert_eq!(job.phase, next);
                assert!(job.failure.as_ref().unwrap().contains("取消"));
            }
        }
    }

    #[test]
    fn timeout_cancels_pending_mutation_but_retains_live_guest_buffers() {
        for (phase, in_call, expected) in [
            (Phase::Change, false, None),
            (Phase::Transfer, false, Some(Phase::Close)),
            (Phase::Transfer, true, Some(Phase::Transfer)),
            (Phase::Close, true, Some(Phase::Close)),
        ] {
            let mut job = Job::new(Import("/data/user/test".into(), Arc::from([42])));
            job.phase = phase;
            job.in_call = in_call;
            job.last_progress -= Duration::from_secs(91);
            let mut files = Service { job: Some(job), ..Default::default() };
            files.check_timeout();
            assert_eq!(files.job.as_ref().map(|j| j.phase), expected);
            assert!(matches!(files.result.take(), Some(Err(_))));
            files.check_timeout();
            assert!(files.result.is_none());
        }
    }
}

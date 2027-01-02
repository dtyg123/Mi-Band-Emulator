#![cfg_attr(all(windows, not(test)), windows_subsystem = "windows")]

// Keep redirected output for CLI diagnostics, and deliver each line to the
// current engine's log without redirecting process-wide stdout or stderr.
macro_rules! println {
    ($($arg:tt)*) => { n67_core::diagnostics::write(false, format_args!($($arg)*)) };
}
macro_rules! eprintln {
    ($($arg:tt)*) => { n67_core::diagnostics::write(true, format_args!($($arg)*)) };
}

mod catalog;
mod companion;
mod files;
mod gui;
mod installer;
mod logs;
mod saves;
mod startup;

use std::env;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

use n67_core::bluetooth::{self, BluetoothBridge};
use n67_core::engine::{CompanionLink, Engine, EngineConfig, InstallStatus, PowerAction, PowerState};
use n67_core::{extract, import, nand};
use gui::{BatterySetting, GuiEvent, GuiHub, TimeSetting};
use logs::LogBuffer;

#[derive(Clone)]
struct Project {
    device: Option<catalog::Device>,
    root: PathBuf,
    source: Option<PathBuf>,
    startup: PathBuf,
    firmware: n67_core::firmware::Firmware,
    // The startup animation and subsequent boots still need the extracted system.
    files: Option<std::sync::Arc<import::Session>>,
}

fn logged<R>(log: &LogBuffer, run: impl FnOnce() -> R) -> R {
    let log = log.clone();
    n67_core::diagnostics::with_sink(move |error, text| log.push(error, text), run)
}

// Before eframe opens there is no log panel to display fatal setup errors.
fn startup_error(code: i32, message: String) -> ! {
    eprintln!("{message}");
    #[cfg(windows)]
    if env::var_os("N67_BATCH").is_none() && env::var_os("N67_AUTOCLOSE_MS").is_none()
        && env::var("N67_TEMPORARY").as_deref() != Ok("1")
    {
        use windows_sys::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONERROR};
        let text: Vec<_> = message.encode_utf16().chain([0]).collect();
        // Both strings are NUL-terminated and valid until MessageBoxW returns.
        unsafe { MessageBoxW(std::ptr::null_mut(), text.as_ptr(), windows_sys::w!("手环模拟器"), MB_ICONERROR); }
    }
    std::process::exit(code)
}

fn main() {
    let argument = env::args_os().nth(1);
    if argument.as_ref().is_some_and(|arg| arg == "--license") {
        // Single-file downloads carry the notices even without a guest system.
        std::print!(
            "{}\n{}\n{}",
            include_str!("../../../LICENSE"),
            include_str!("../../../THIRD_PARTY.md"),
            include_str!("../../../LICENSE-APACHE-2.0")
        );
        return;
    }
    let root = find_project_root()
        .or_else(|| env::current_exe().ok()?.parent().map(Path::to_path_buf))
        .unwrap_or_else(|| PathBuf::from("."));
    let root = root.canonicalize().unwrap_or(root);
    let log = LogBuffer::default();
    let selected = argument.map(PathBuf::from).filter(|p| !p.is_dir());
    let mut source = selected.or_else(|| env::var_os("N67_AP").map(PathBuf::from));
    let interactive = !["N67_BATCH", "N67_TEMPORARY", "N67_AUTOCLOSE_MS"].iter().any(|key| env::var_os(key).is_some());
    if interactive && source.is_none() && !root.join("guest").exists() {
        if let Err(error) = catalog::Store::launcher().and_then(|store| store.recover_guest(&root)) {
            eprintln!("无法恢复基础系统：{error}");
        }
    }
    if interactive && source.is_none() && !extract::has_system(&root.join("guest"))
        && !["firmware.bin", "系统.bin"].iter().any(|name| root.join(name).is_file())
    {
        if let Some(font) = catalog::setup_font() {
            if let Err(error) = gui::run_setup(root, font) {
                startup_error(1, format!("无法打开启动器：{error}"));
            }
            return;
        }
    }
    let (project, image) = logged(&log, || {
        match ensure_guest(&root, &mut source) {
            Ok(true) => (),
            Ok(false) => std::process::exit(0),
            Err(err) => startup_error(1, format!("固件准备失败：{err}")),
        }
        if interactive && source.is_none() {
            match catalog::Store::launcher().and_then(|store| store.restore(&root)) {
                Ok(Some(loaded)) => return loaded,
                Ok(None) => (),
                Err(error) => eprintln!("无法恢复上次设备，已回到默认系统：{error}"),
            }
        }
        Project::load(root, source, env::var_os("N67_SKIP_LAYOUT").is_some())
            .unwrap_or_else(|err| startup_error(2, format!("导入失败：{err}")))
    });
    if let Err(error) = gui::run_gui(project, image, log) {
        startup_error(1, format!("无法打开模拟器：{error}"));
    }
}

/// Find the directory that contains the unpacked `guest` tree or `firmware.bin`.
/// Works both from the project root and from `rust/target/{debug,release}`.
fn find_project_root() -> Option<PathBuf> {
    let exe = env::current_exe().ok()?;
    let cwd = env::current_dir().ok()?;
    let launcher = exe.parent()?;
    let has_base = |dir: &&Path| dir.join("guest").is_dir() || dir.join("firmware.bin").is_file() || dir.join("系统.bin").is_file();
    launcher.ancestors().find(has_base)
        .or_else(|| launcher.join("firmwares/devices.json").is_file().then_some(launcher))
        .or_else(|| cwd.ancestors().find(has_base)).map(Path::to_path_buf)
}

fn ensure_guest(root: &Path, source: &mut Option<PathBuf>) -> Result<bool, String> {
    let guest = root.join("guest");
    if extract::has_system(&guest) {
        return Ok(true);
    }
    let firmware = [root.join("firmware.bin"), root.join("系统.bin")]
        .into_iter().find(|path| path.is_file());
    let file = if let Some(file) = firmware.or_else(|| source.take()) {
        file
    } else if ["N67_BATCH", "N67_AUTOCLOSE_MS", "N67_TEMPORARY"].iter().any(|k| env::var_os(k).is_some()) {
        return Err("请选择小米手环 9 Pro 完整系统 .bin 或 10 Pro 原始升级 .zip".into());
    } else {
        let Some(file) = installer::pick_system()? else { return Ok(false) };
        let store = catalog::Store::launcher()?;
        let preview = store.preview(root, &file)?;
        store.create(root, &preview, &preview.default_name())?;
        return Ok(true);
    };
    extract::install_system(&file, &guest, None)?;
    Ok(true)
}

impl Project {
    fn load(root: PathBuf, source: Option<PathBuf>, skip_layout: bool) -> Result<(Self, import::Image), String> {
        let (image, files) = import::prepare(&root, source.as_deref(), skip_layout)?;
        println!("已识别固件：{}", image.firmware);
        let project = Self {
            device: None,
            root, source,
            startup: image.system.join("image/startup"),
            firmware: image.firmware.clone(),
            files: files.map(std::sync::Arc::new),
        };
        Ok((project, image))
    }

    fn reload(&self) -> Result<import::Image, String> {
        let image = if let Some(files) = &self.files {
            // A full BIN was unpacked once into a private session directory.
            files.image()?
        } else {
            let (image, files) = import::prepare(&self.root, self.source.as_deref(), env::var_os("N67_SKIP_LAYOUT").is_some())?;
            if files.is_some() { return Err("系统文件已更改，请重新导入。".into()); }
            image
        };
        if image.firmware.id != self.firmware.id || image.firmware.profile.code != self.firmware.profile.code {
            return Err("固件已更改，请重新打开启动器。".into());
        }
        Ok(image)
    }
}

fn run_sessions(
    project: Project,
    hub: &GuiHub,
    events: Receiver<GuiEvent>,
    mut initial: Option<import::Image>,
    launcher: Option<Receiver<saves::Request>>,
) -> Result<(), String> {
    let root = &project.root;
    let Some(requests) = launcher else {
        let log = BootLog::acquire(root);
        let mut engine = create_engine(root, initial.unwrap(), log.path())?;
        engine.boot()?;
        return run_engine(hub, &events, engine, saves::Session::temporary(), false);
    };
    // The launcher owns the only sender. Closing it wakes this thread without
    // creating an engine, a NAND file, a boot log or a Bluetooth bridge.
    while let Ok(mut request) = requests.recv() {
        if hub.should_close() { break; }
        let log = BootLog::acquire(root);
        let launch = (|| -> Result<_, String> {
            let image = match initial.take() {
                Some(image) => image,
                None => project.reload()?,
            };
            let mut engine = create_engine(root, image, log.path())?;
            let (session, started) = request.open(&mut engine)?;
            engine.boot()?;
            Ok((engine, session, started))
        })();
        let (engine, session, started) = match launch {
            Ok(result) => result,
            Err(e) => {
                eprintln!("[launcher] 开机失败：{e}");
                request.reply(Err(e));
                continue;
            }
        };
        // No input or feedback from a previous board belongs to this one.
        events.try_iter().for_each(drop);
        hub.reset_session();
        let saved = started.name.is_some();
        println!("[save] 启动：{}", started.name.as_deref().unwrap_or("临时会话"));
        if !request.reply(Ok(started)) { break; }
        run_engine(hub, &events, engine, session, saved)?;
        if hub.should_close() { break; }
        // The old engine and its exclusive save lock have now been released.
        hub.return_to_launcher();
    }
    Ok(())
}

// One writer per directory keeps the legacy diagnostic file usable even with
// several tabs or processes. Every board has its own in-memory firmware log.
struct BootLog(Option<(std::fs::File, PathBuf)>);

impl BootLog {
    fn acquire(root: &Path) -> Self {
        let mut options = std::fs::OpenOptions::new();
        options.create(true).write(true).truncate(false);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            options.share_mode(0).custom_flags(0x0400_0000); // FILE_FLAG_DELETE_ON_CLOSE
        }
        let lock = options.open(root.join(".n67sim-boot.lock")).ok()
            .filter(|f| f.try_lock().is_ok());
        Self(lock.map(|f| (f, root.join("boot.log"))))
    }

    fn path(&self) -> Option<PathBuf> {
        self.0.as_ref().map(|(_, path)| path.clone())
    }
}

fn create_engine(root: &Path, image: import::Image, log_path: Option<PathBuf>) -> Result<Engine, String> {
    let firmware = root
        .join("guest")
        .join("data")
        .join("ota")
        .join("app")
        .join("vela_ap.bin");
    let system = image.system;
    let font = system.join("font").join("MiSans-Medium.ttf");

    let nand_image = match image.resource {
        Some(romfs) => romfs,
        None => {
            println!("正在构建 NAND 镜像…");
            nand::create_file_source(&system, &env::temp_dir())?
        }
    };
    println!("NAND 镜像: {} 字节（按页读取）", nand_image.len());

    Engine::new(EngineConfig {
        firmware_bin: firmware,
        imported_ap: Some(image.ap),
        nand_image,
        font_ttf: font,
        log_path,
    })
}

struct SessionActivityGuard<'a>(&'a GuiHub);

impl Drop for SessionActivityGuard<'_> {
    fn drop(&mut self) {
        self.0.set_file_opening(false);
        self.0.set_save_pending(false);
    }
}

fn handle_return_to_launcher(hub: &GuiHub, finish: impl FnOnce() -> Result<(), String>) -> bool {
    match finish() {
        Ok(()) => {
            hub.set_save_pending(false);
            hub.set_file_opening(false);
            true
        }
        Err(error) => {
            hub.set_save_status(Err(error));
            false
        }
    }
}

fn handle_save_now(
    hub: &GuiHub,
    saved: bool,
    checkpoint: impl FnOnce() -> Option<Result<String, String>>,
) {
    if !saved {
        hub.set_save_pending(false);
        return;
    }
    let result = checkpoint().unwrap_or_else(|| Err("手环尚未就绪，请稍后再保存。".into()));
    hub.set_save_status(result);
}

fn handle_open_files(hub: &GuiHub, running: bool, open: impl FnOnce() -> Result<(), String>) {
    if !running {
        hub.set_file_opening(false);
        return;
    }
    if let Err(error) = open() {
        hub.set_file_opening(false);
        hub.file_error(error);
    }
}

fn apply_file_poll(hub: &GuiHub, outcome: files::PollOutcome) {
    if let Some(result) = outcome.open_done {
        hub.set_file_opening(false);
        if let Err(error) = result {
            hub.file_error(error);
        }
    }
    if let Some(error) = outcome.error {
        hub.set_file_opening(false);
        hub.file_error(error);
    }
}

fn run_engine(
    hub: &GuiHub,
    events: &Receiver<GuiEvent>,
    mut engine: Engine,
    mut session: saves::Session,
    saved: bool,
) -> Result<(), String> {
    let _activity_guard = SessionActivityGuard(hub);
    println!("引擎启动中…");
    engine.set_diagnostic_files(hub.id == 1);
    if let Some(frame) = engine.publish_frame() {
        hub.offer_frame(frame, engine.install_ready());
    }
    println!("引擎就绪");

    // Explicit diagnostic paths, test sequences and TCP ports belong to the
    // first board only. New tabs always use their own UI and input stream.
    let setting = |key| (hub.id == 1).then(|| env::var(key).ok()).flatten();
    let dump_frame = setting("N67_DUMP_FRAME").map(PathBuf::from);
    let dump_frame_after = env::var("N67_DUMP_FRAME_AFTER")
        .ok()
        .and_then(|value| value.parse::<u32>().ok())
        .unwrap_or(1)
        .max(1);
    let dump_dir = setting("N67_DUMP_DIR").map(PathBuf::from);
    if let Some(dir) = dump_dir.as_ref() {
        std::fs::create_dir_all(dir).map_err(|e| format!("无法创建抓帧目录: {e}"))?;
    }
    let mut dumped = false;
    let mut dump_count = 0_u32;
    // Temporary engine-level touch probe: x,y,start_frame,gap_frames.
    let test_touch = setting("N67_TEST_TOUCH").and_then(|value| {
        let parts = value.split(',').map(|part| part.trim()).collect::<Vec<_>>();
        if parts.len() != 4 {
            return None;
        }
        Some((
            parts[0].parse::<i32>().ok()?,
            parts[1].parse::<i32>().ok()?,
            parts[2].parse::<u32>().ok()?,
            parts[3].parse::<u32>().ok()?,
        ))
    });
    let mut test_touch_down_sent = false;
    let mut test_touch_up_at: Option<u32> = None;
    // N67_TEST_SEQ: "x,y,code,frame;...". Decimal codes: 2 down, 4 move,
    // 8 up, 64 mock pairing (x=1 pair, x=0 unpair), 65 battery, 66 Unix seconds
    // (x=-1 restores the host source for battery or time).
    // 67 steps (x), 68 goal (x), 69 find (x=1 start, 0 stop), 70 connection (x=0 offline, 1 online).
    // 71 asks MiWear to shut down (x=0) or restart (x=1).
    // 72 submits N67_TEST_INSTALL through the same core validation and boot gate.
    let test_seq: Vec<(i32, i32, u8, u32)> = setting("N67_TEST_SEQ")
        .map(|v| {
            v.split(';')
                .filter_map(|part| {
                    let part = part.trim();
                    if part.is_empty() {
                        return None;
                    }
                    let mut it = part.split(',');
                    let x = it.next()?.trim().parse().ok()?;
                    let y = it.next()?.trim().parse().ok()?;
                    let code: u8 = it.next()?.trim().parse().ok()?;
                    let frame: u32 = it.next()?.trim().parse().ok()?;
                    Some((x, y, code, frame))
                })
                .collect()
        })
        .unwrap_or_default();
    let mut test_seq_sent = vec![false; test_seq.len()];
    let mut bridge = BluetoothBridge::new();
    let bt_bridge = match setting("N67_BT_ADDR") {
        Some(addr) if !addr.trim().is_empty() => Some(bluetooth::TcpBridge::start(addr.trim())?),
        _ => None,
    };
    let mut hci_log = match setting("N67_HCI_LOG") {
        Some(path) => Some(
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&path)
                .map_err(|e| format!("无法打开 HCI 日志 {}: {e}", path))?,
        ),
        None => None,
    };
    let mut last_report = Instant::now();
    let mut step_ms_sum = 0.0_f64;
    let mut step_ms_max = 0.0_f64;
    let mut report_frames = 0_u64;
    let mut report_steps = 0_u64;
    let mut pending_companion = 0;
    let mut power = PowerState::Running;
    // Battery state is pushed after user input or once per second while
    // simulated charging runs; idle boards never poll it.
    let mut last_battery = engine.battery_state();
    hub.set_battery_state(last_battery);
    let mut battery_dirty = false;
    let mut battery_tick = Instant::now();
    let mut install_status = InstallStatus::Idle;
    let mut log_cursor = 0;
    let mut files = files::Manager::default();
    hub.log.reset_firmware();
    while !hub.should_close() {
        while let Ok(event) = events.try_recv() {
            if matches!(event, GuiEvent::Link(_) | GuiEvent::Steps(_) | GuiEvent::Goal(_) | GuiEvent::Find(_)) {
                pending_companion += 1;
            }
            if matches!(event, GuiEvent::Battery(_)) {
                battery_dirty = true;
            }
            match event {
                GuiEvent::ReturnToLauncher => {
                    // Save any pending changes before releasing the save slot
                    // and returning to the launcher.
                    if handle_return_to_launcher(hub, || session.finish(&engine)) {
                        return Ok(());
                    }
                }
                GuiEvent::SaveNow => {
                    handle_save_now(hub, saved, || session.checkpoint(&engine, true));
                }
                GuiEvent::SaveAndClose => {
                    if !saved {
                        hub.request_close();
                        return Ok(());
                    }
                    match session.checkpoint(&engine, true) {
                        Some(Ok(message)) => {
                            println!("[save] 退出：{message}");
                            hub.request_close();
                            return Ok(());
                        }
                        Some(Err(error)) => hub.close_failed(error),
                        None => hub.close_failed("手环尚未就绪。请等待开关机、安装或文件操作结束后再试。".into()),
                    }
                }
                GuiEvent::DiscardAndClose => {
                    hub.request_close();
                    return Ok(());
                }
                GuiEvent::OpenFiles => {
                    handle_open_files(hub, engine.power_state() == PowerState::Running, || {
                        files.open(&engine)
                    });
                }
                GuiEvent::Install(package) => {
                    if let Err(reason) = engine.install_package(package) {
                        let status = engine.install_status().clone();
                        if matches!(status, InstallStatus::Working { .. }) {
                            hub.set_install_status(status);
                        } else {
                            hub.set_install_status(InstallStatus::Failed(reason));
                        }
                    } else {
                        install_status = InstallStatus::Idle;
                    }
                }
                GuiEvent::Power(action) => engine.request_power(action),
                GuiEvent::Link(link) => engine.set_companion_link(link),
                GuiEvent::Steps(steps) => engine.set_companion_steps(steps),
                GuiEvent::Goal(goal) => engine.sync_companion_goal(goal),
                GuiEvent::Find(active) => engine.find_band(active),
                GuiEvent::Touch { x, y, event } => engine.push_touch(x, y, event),
                GuiEvent::Time(TimeSetting::Host) => engine.set_time_bridge(None),
                GuiEvent::Time(TimeSetting::Custom(seconds)) => {
                    engine.set_time_bridge(Some(seconds))
                }
                GuiEvent::Battery(BatterySetting::Host) => engine.set_battery_bridge(None),
                GuiEvent::Battery(BatterySetting::Custom(percent)) => {
                    engine.set_battery_bridge(Some(percent))
                }
                GuiEvent::Battery(BatterySetting::Charging(percent)) => {
                    engine.set_battery(Some(percent), true)
                }
            }
        }
        if engine.power_state() == PowerState::Off {
            std::thread::sleep(Duration::from_millis(50));
            continue;
        }
        for (i, (sx, sy, code, frame)) in test_seq.iter().enumerate() {
            if !test_seq_sent[i] && dump_count >= *frame {
                if *code == 0x40 {
                    engine.simulate_pairing(*sx != 0);
                } else if *code == 0x41 {
                    engine.set_battery_bridge((*sx >= 0).then(|| (*sx).min(100) as u8));
                    battery_dirty = true;
                } else if *code == 0x42 {
                    engine.set_time_bridge((*sx >= 0).then_some(i64::from(*sx)));
                } else if *code == 67 {
                    engine.set_companion_steps((*sx).max(0) as u32);
                } else if *code == 68 {
                    engine.sync_companion_goal((*sx).clamp(1000, 20000) as u16);
                } else if *code == 69 {
                    engine.find_band(*sx != 0);
                } else if *code == 70 {
                    engine.set_companion_link(if *sx != 0 { CompanionLink::Connected } else { CompanionLink::Offline });
                } else if *code == 71 {
                    engine.request_power(if *sx != 0 { PowerAction::Restart } else { PowerAction::Off });
                } else if *code == 72 {
                    let result = env::var_os("N67_TEST_INSTALL")
                        .ok_or_else(|| "测试安装缺少 N67_TEST_INSTALL".to_string())
                        .and_then(|file| n67_core::package::Package::read(Path::new(&file)))
                        .and_then(|package| engine.install_package(package.into()));
                    if let Err(reason) = result {
                        eprintln!("[install] Failed({reason})");
                        hub.set_install_status(InstallStatus::Failed(reason));
                    }
                } else {
                    engine.push_touch(*sx, *sy, *code);
                }
                test_seq_sent[i] = true;
                eprintln!(
                    "[test-seq] #{i} x={sx} y={sy} code={:#04x} frame={dump_count}",
                    code
                );
            }
        }
        if let Some((x, y, start_frame, gap_frames)) = test_touch {
            if !test_touch_down_sent && dump_count >= start_frame {
                engine.push_touch(x, y, 0x02);
                test_touch_down_sent = true;
                if env::var_os("N67_TEST_TOUCH_UP").is_none() {
                    // DOWN only: no release, see if next screen holds.
                    println!("[test-touch] DOWN x={x} y={y} frame={dump_count}");
                } else {
                    test_touch_up_at = Some(dump_count + gap_frames);
                    println!("[test-touch] DOWN x={x} y={y} frame={dump_count}");
                }
            }
            if let Some(up_frame) = test_touch_up_at {
                if dump_count >= up_frame {
                    engine.push_touch(x, y, 0x08);
                    test_touch_up_at = None;
                    println!("[test-touch] UP x={x} y={y} frame={dump_count}");
                }
            }
        }
        apply_file_poll(hub, files.poll(&mut engine));
        let step_started = Instant::now();
        let finding = engine.finding_band();
        let result = engine.step();
        let bytes = engine.boot_log();
        if bytes.len() < log_cursor || power == PowerState::Restarting {
            log_cursor = 0;
            hub.log.reset_firmware();
        }
        if bytes.len() > log_cursor {
            hub.log.firmware(&bytes[log_cursor..]);
            log_cursor = bytes.len();
        }
        if let Err(reason) = result {
            hub.set_install_status(InstallStatus::Failed(format!("手环引擎停止：{reason}")));
            return Err(reason);
        }
        if battery_dirty
            || (matches!(last_battery, Some((_, true)))
                && battery_tick.elapsed() >= Duration::from_secs(1))
        {
            battery_dirty = false;
            battery_tick = Instant::now();
            let battery = engine.battery_state();
            if battery != last_battery {
                last_battery = battery;
                hub.set_battery_state(battery);
            }
        }
        let mut save_now = false;
        if let Some(result) = engine.take_file_result() {
            save_now = matches!(result, Ok(n67_core::engine::files::Reply::Changed));
            files.finish(result);
        }
        if engine.install_status() != &install_status {
            install_status = engine.install_status().clone();
            save_now |= matches!(install_status, InstallStatus::Success(_));
            eprintln!("[install] {install_status:?}");
            hub.set_install_status(install_status.clone());
        }
        save_now |= power != engine.power_state()
            && matches!(engine.power_state(), PowerState::Off | PowerState::Restarting);
        if let Some(result) = session.checkpoint(&engine, save_now) {
            hub.set_save_status(result);
        }
        if power != engine.power_state() {
            power = engine.power_state();
            hub.set_power(power);
            if matches!(power, PowerState::Off | PowerState::Restarting) {
                files = files::Manager::default();
                hub.set_file_opening(false);
                hub.confirm_companion(pending_companion, false);
                pending_companion = 0;
                test_touch_up_at = None;
                continue;
            }
        }
        if pending_companion != 0 && engine.companion_applied() {
            hub.confirm_companion(pending_companion, engine.finding_band());
            pending_companion = 0;
        } else if finding && !engine.finding_band() {
            hub.confirm_companion(0, false);
        }
        let step_ms = step_started.elapsed().as_secs_f64() * 1000.0;
        step_ms_sum += step_ms;
        step_ms_max = step_ms_max.max(step_ms);
        report_steps += 1;

        if let Some(frame) = engine.publish_frame() {
            report_frames += 1;
            dump_count += 1;
            if let Some(path) = dump_frame.as_ref() {
                if !dumped && dump_count >= dump_frame_after {
                    save_frame_png(path, &frame)?;
                    println!("帧已转储: {} (第 {} 帧)", path.display(), dump_count);
                    dumped = true;
                }
            }
            if let Some(dir) = dump_dir.as_ref() {
                let path = dir.join(format!("frame-{dump_count:05}.png"));
                save_frame_png(&path, &frame)?;
            }
            hub.offer_frame(frame, engine.install_ready());
        }

        for (sequence, address, bytes) in engine.take_hci_packets() {
            bridge.record_packet(sequence, address, bytes);
        }
        let packets = bridge.drain_packets();
        if !packets.is_empty() {
            let line = bluetooth::json_line(&packets);
            if let Some(bridge) = bt_bridge.as_ref() {
                bridge.broadcast(&line);
            }
            if let Some(file) = hci_log.as_mut() {
                writeln!(file, "{line}").map_err(|e| format!("写入 HCI 日志失败: {e}"))?;
            }
        }

        if last_report.elapsed() >= Duration::from_secs(5) {
            let step_avg = if report_steps > 0 {
                step_ms_sum / report_steps as f64
            } else {
                0.0
            };
            println!(
                "实时状态: step_avg_ms={:.3} step_max_ms={:.3} frames={} hci={}",
                step_avg,
                step_ms_max,
                report_frames,
                bridge.stats().total_packets
            );
            println!("{}", engine.stats());
            println!("蓝牙桥接: {:?}", bridge.stats());
            last_report = Instant::now();
            step_ms_sum = 0.0;
            step_ms_max = 0.0;
            report_frames = 0;
            report_steps = 0;
        }
        // Hidden tabs keep running at a low rate so the guest clock and
        // background tasks stay alive without competing for CPU.
        if !hub.is_visible() {
            std::thread::sleep(Duration::from_millis(16));
        }
    }
    // Timed test shutdown or a platform close that bypassed egui's close event.
    if let Some(result) = session.checkpoint(&engine, true) {
        result?;
    }
    Ok(())
}

fn save_frame_png(path: &Path, bgr: &[u8]) -> Result<(), String> {
    let pixels = bgr.len() / 3;
    let mut rgb = vec![0u8; pixels * 3];
    for (dst, chunk) in rgb
        .as_chunks_mut::<3>()
        .0
        .iter_mut()
        .zip(bgr.as_chunks::<3>().0.iter())
    {
        dst[0] = chunk[2];
        dst[1] = chunk[1];
        dst[2] = chunk[0];
    }
    image::save_buffer(
        path,
        &rgb,
        gui::SCREEN_W as u32,
        gui::SCREEN_H as u32,
        image::ColorType::Rgb8,
    )
    .map_err(|e| format!("PNG 转储失败: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn boot_log_has_one_writer_per_directory_and_releases_the_lock() {
        let dir = env::temp_dir().join(format!("n67-boot-log-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let first = BootLog::acquire(&dir);
        assert_eq!(first.path(), Some(dir.join("boot.log")));
        assert_eq!(BootLog::acquire(&dir).path(), None);
        drop(first);
        assert_eq!(BootLog::acquire(&dir).path(), Some(dir.join("boot.log")));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn return_to_launcher_failure_keeps_engine_alive_and_reports_error() {
        let (hub, _rx) = GuiHub::new();
        hub.set_save_pending(true);
        assert!(!handle_return_to_launcher(&hub, || Err("磁盘空间不足".into())));
        assert!(!hub.save_pending());
        assert_eq!(hub.last_save_status(), Some(Err("磁盘空间不足".into())));

        hub.set_save_pending(true);
        hub.set_file_opening(true);
        assert!(handle_return_to_launcher(&hub, || Ok(())));
        assert!(!hub.save_pending());
        assert!(!hub.file_opening());
    }

    #[test]
    fn save_now_handles_temporary_not_ready_and_results() {
        let (hub, _rx) = GuiHub::new();
        hub.set_save_pending(true);
        handle_save_now(&hub, false, || None);
        assert!(!hub.save_pending());
        assert_eq!(hub.last_save_status(), None);

        hub.set_save_pending(true);
        handle_save_now(&hub, true, || None);
        assert!(!hub.save_pending());
        assert_eq!(
            hub.last_save_status(),
            Some(Err("手环尚未就绪，请稍后再保存。".into()))
        );

        hub.set_save_pending(true);
        handle_save_now(&hub, true, || Some(Ok("已保存 12:00:00".into())));
        assert!(!hub.save_pending());
        assert_eq!(hub.last_save_status(), Some(Ok("已保存 12:00:00".into())));
    }

    #[test]
    fn open_files_and_session_guard_always_reset_opening_flags() {
        let (hub, _rx) = GuiHub::new();
        hub.set_file_opening(true);
        handle_open_files(&hub, false, || unreachable!("not running"));
        assert!(!hub.file_opening());
        assert_eq!(hub.last_file_error(), None);

        hub.set_file_opening(true);
        handle_open_files(&hub, true, || Err("无法连接手环文件系统".into()));
        assert!(!hub.file_opening());
        assert_eq!(hub.last_file_error().as_deref(), Some("无法连接手环文件系统"));

        // Async launch keeps file_opening true until Manager::poll reports completion.
        hub.set_file_opening(true);
        handle_open_files(&hub, true, || Ok(()));
        assert!(hub.file_opening());

        apply_file_poll(&hub, files::PollOutcome { open_done: Some(Ok(())), error: None });
        assert!(!hub.file_opening());

        hub.set_file_opening(true);
        apply_file_poll(
            &hub,
            files::PollOutcome { open_done: Some(Err("系统文件管理器未响应".into())), error: None },
        );
        assert!(!hub.file_opening());
        assert_eq!(hub.last_file_error().as_deref(), Some("系统文件管理器未响应"));

        hub.set_file_opening(true);
        apply_file_poll(
            &hub,
            files::PollOutcome { open_done: None, error: Some("手环文件连接已断开".into()) },
        );
        assert!(!hub.file_opening());
        assert_eq!(hub.last_file_error().as_deref(), Some("手环文件连接已断开"));

        {
            let _guard = SessionActivityGuard(&hub);
            hub.set_file_opening(true);
            hub.set_save_pending(true);
        }
        assert!(!hub.file_opening());
        assert!(!hub.save_pending());
    }
}

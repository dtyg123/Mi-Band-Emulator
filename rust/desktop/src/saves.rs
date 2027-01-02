//! Desktop save slots. Firmware identity and user labels never share a path component.
use crate::companion::format_utc_time;
use crate::startup::{Action, Entry, Startup};
use eframe::egui;
use n67_core::engine::{snapshot::DeviceState, Engine};
use std::fs::{self, File};
use std::io::{BufReader, BufWriter, Read, Write};
#[cfg(windows)]
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

type Result<T> = std::result::Result<T, String>;
const DATA: &str = "device.bin";
const NAME: &str = "name.txt";
const LOCK: &str = "active.lock";

fn clock(time: SystemTime) -> String {
    let secs = time.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
    format_utc_time(secs as i64 + 8 * 3600)
}

fn io_error(e: std::io::Error) -> String { format!("存档读写失败：{e}") }

// A failure before replacement leaves the previous file intact. The writer
// owns the slot lock, so a leftover staging file from a crash can be removed.
fn replace(path: &Path, write: impl FnOnce(&mut BufWriter<File>) -> Result<()>) -> Result<()> {
    let tmp = path.with_extension("tmp");
    if tmp.try_exists().map_err(io_error)? {
        fs::remove_file(&tmp).map_err(io_error)?;
    }
    let file = File::create_new(&tmp).map_err(io_error)?;
    let result = (|| {
        let mut out = BufWriter::with_capacity(128 * 1024, file);
        write(&mut out)?;
        out.flush().map_err(io_error)?;
        out.get_ref().sync_all().map_err(io_error)?;
        drop(out);
        // Same directory; Windows rename uses replace-existing. Never unlink the old file.
        fs::rename(&tmp, path).map_err(io_error)
    })();
    if result.is_err() { let _ = fs::remove_file(tmp); }
    result
}

fn valid_id(id: &str) -> bool {
    id.len() == 32 && id.bytes().all(|c| c.is_ascii_hexdigit())
}

fn slot_dir(meta: &fs::Metadata) -> bool {
    // Windows junctions can look like directories even with symlink_metadata.
    #[cfg(windows)]
    if meta.file_attributes() & 0x400 != 0 { return false; } // FILE_ATTRIBUTE_REPARSE_POINT
    meta.is_dir()
}

fn data_meta(dir: &Path) -> Result<Option<fs::Metadata>> {
    match dir.join(DATA).symlink_metadata() {
        Ok(meta) => Ok(meta.is_file().then_some(meta)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(io_error(e)),
    }
}

fn label(dir: &Path) -> Result<String> {
    let mut name = String::new();
    File::open(dir.join(NAME)).map_err(io_error)?.take(256)
        .read_to_string(&mut name).map_err(io_error)?;
    if name.trim().is_empty() || name.chars().count() > 40 || name.chars().any(char::is_control) {
        return Err("存档名称损坏，请重命名后重试".into());
    }
    Ok(name)
}

struct Library(PathBuf);

impl Library {
    // Reserve names until the initial snapshot becomes visible in list().
    fn lock_names(&self) -> Result<File> {
        fs::create_dir_all(&self.0).map_err(io_error)?;
        lock_file(&self.0.join("names.lock"), "其他窗口正在更新存档列表，请重试")
    }

    fn list(&self) -> Result<Vec<Entry>> {
        let dirs = match fs::read_dir(&self.0) {
            Ok(dirs) => dirs,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(io_error(e)),
        };
        let mut rows = Vec::new();
        for dir in dirs {
            let dir = dir.map_err(io_error)?;
            let id = dir.file_name().to_string_lossy().into_owned();
            if !valid_id(&id) || !slot_dir(&dir.metadata().map_err(io_error)?) { continue; }
            let path = dir.path();
            let Some(meta) = data_meta(&path)? else { continue };
            let time = meta.modified().unwrap_or(UNIX_EPOCH);
            rows.push((time, Entry {
                name: label(&path).unwrap_or_else(|_| format!("未命名 · {}", &id[16..24])),
                id,
                modified: clock(time),
                size: format!("{:.2} MiB", meta.len() as f64 / 1048576.),
            }));
        }
        rows.sort_unstable_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.id.cmp(&a.1.id)));
        Ok(rows.into_iter().map(|(_, entry)| entry).collect())
    }

    fn name(&self, raw: &str, except: Option<&str>) -> Result<String> {
        let name = raw.trim();
        if name.chars().count() > 40 || name.chars().any(char::is_control) {
            return Err("请使用不超过 40 个字符的单行名称".into());
        }
        let entries = self.list()?;
        let taken = |s: &str| entries.iter().any(|e| Some(e.id.as_str()) != except && e.name == s);
        if name.is_empty() {
            if except.is_some() { return Err("请输入存档名称".into()); }
            let base = format!("存档 {}", clock(SystemTime::now()));
            let mut candidate = base.clone();
            let mut i = 1;
            while taken(&candidate) {
                i += 1;
                candidate = format!("{base} ({i})");
            }
            return Ok(candidate);
        }
        if taken(name) { return Err("已有同名存档，请换一个名称".into()); }
        Ok(name.to_owned())
    }

    fn create(&self, raw: &str) -> Result<Slot> {
        let name = self.name(raw, None)?;
        fs::create_dir_all(&self.0).map_err(io_error)?;
        let seed = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos();
        let mut n = seed;
        let dir = loop {
            let path = self.0.join(format!("{n:032x}"));
            match fs::create_dir(&path) {
                Ok(()) => break path,
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => n += 1,
                Err(e) => return Err(io_error(e)),
            }
        };
        let slot = Slot::lock(dir.clone()).and_then(|slot| {
            slot.rename(&name)?;
            Ok(slot)
        });
        if slot.is_err() { remove_empty_slot(&dir); }
        slot
    }

    fn open(&self, id: &str) -> Result<Slot> {
        if !valid_id(id) { return Err("存档编号无效".into()); }
        let dir = self.0.join(id);
        if !slot_dir(&dir.symlink_metadata().map_err(io_error)?) || data_meta(&dir)?.is_none() {
            return Err("此存档已被移除，请重新选择".into());
        }
        let slot = Slot::lock(dir)?;
        // A delete in another window may have completed just before try_lock.
        if data_meta(&slot.dir)?.is_none() { return Err("此存档已被移除，请重新选择".into()); }
        Ok(slot)
    }
}

fn remove_empty_slot(dir: &Path) {
    // Never recursively remove a folder containing unrelated user files.
    for file in [NAME, LOCK, "device.tmp", "name.tmp"] {
        let _ = fs::remove_file(dir.join(file));
    }
    let _ = fs::remove_dir(dir);
}

struct Slot {
    dir: PathBuf,
    _lock: File,
}

fn lock_file(path: &Path, busy: &str) -> Result<File> {
    let mut options = File::options();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(windows)]
    options.share_mode(3); // FILE_SHARE_READ | FILE_SHARE_WRITE, deny deletion while locked
    let file = options.open(path).map_err(io_error)?;
    file.try_lock().map_err(|e| match e {
        std::fs::TryLockError::WouldBlock => busy.to_owned(),
        std::fs::TryLockError::Error(e) => io_error(e),
    })?;
    Ok(file)
}

impl Slot {
    fn lock(dir: PathBuf) -> Result<Self> {
        let file = lock_file(&dir.join(LOCK), "这份存档正在被另一台手环使用，请换一份存档或选择临时模式。")?;
        Ok(Self { dir, _lock: file })
    }

    fn rename(&self, name: &str) -> Result<()> {
        replace(&self.dir.join(NAME), |out| out.write_all(name.as_bytes()).map_err(io_error))
    }

    fn delete(self) -> Result<()> {
        fs::remove_file(self.dir.join(DATA)).map_err(io_error)?;
        drop(self._lock);
        remove_empty_slot(&self.dir);
        Ok(())
    }

    fn save(&self, engine: &Engine) -> Result<()> {
        replace(&self.dir.join(DATA), |out| engine.save_snapshot(out))
    }

    fn load(&self, engine: &mut Engine) -> Result<DeviceState> {
        self.read_snapshot(|input| engine.load_snapshot(input))
    }

    fn read_snapshot<T>(&self, decode: impl FnOnce(&mut BufReader<&File>) -> Result<T>) -> Result<T> {
        let file = File::options().read(true).write(true).open(self.dir.join(DATA)).map_err(io_error)?;
        let state = decode(&mut BufReader::new(&file))?;
        // Continuing an older slot makes it the next default even if untouched.
        let _ = file.set_modified(SystemTime::now());
        Ok(state)
    }
}

pub(crate) struct Started {
    pub name: Option<String>,
    pub device: DeviceState,
}

pub(crate) struct Request {
    slot: Option<Slot>,
    reservation: Option<File>,
    reply: Sender<Result<Started>>,
}

pub(crate) struct Picker {
    model: &'static str,
    library: Library,
    entries: Vec<Entry>,
    view: Startup,
    error: Option<String>,
    tx: Sender<Request>,
    pending: Option<Receiver<Result<Started>>>,
}

// A diagnostic working directory can supply guest files and boot.log. A bundled
// launcher still owns its saves; development builds use the project root.
fn default_save_dir(root: &Path, exe: Option<&Path>) -> PathBuf {
    let launcher = exe.and_then(Path::parent).and_then(|dir| {
        dir.ancestors().find(|p| p.join("guest").is_dir() || p.join("firmware.bin").is_file())
    });
    launcher.unwrap_or(root).join("saves")
}

impl Picker {
    pub fn start_new_save(&mut self) {
        self.view.start_new_save();
        self.refresh();
    }

    pub fn new(root: &Path, firmware: &n67_core::firmware::Firmware) -> (Self, Receiver<Request>) {
        let (len, crc) = firmware.id;
        let code = firmware.profile.code;
        let base = std::env::var_os("N67_SAVE_DIR").filter(|s| !s.is_empty()).map(PathBuf::from)
            .unwrap_or_else(|| default_save_dir(root, std::env::current_exe().ok().as_deref()));
        let library = Library(base.join(format!("{code}-{len}-{crc:08x}")));
        let (tx, rx) = mpsc::channel();
        let picker = Self {
            model: firmware.profile.name, library, entries: Vec::new(), view: Startup::new(), error: None, tx, pending: None,
        };
        (picker, rx)
    }

    pub fn reset(&mut self) {
        self.pending = None;
        self.view.reset_keeping_mode();
        self.error = None;
        self.entries.clear();
        if self.view.using_saves() {
            self.refresh();
        }
    }

    fn refresh(&mut self) {
        match self.library.list() {
            Ok(entries) => self.entries = entries,
            Err(e) => {
                self.entries.clear();
                self.error = Some(e);
            }
        }
    }

    fn apply(&mut self, action: Action) -> Result<()> {
        let (slot, reservation) = match action {
            Action::New(name) => {
                let guard = self.library.lock_names()?;
                (Some(self.library.create(&name)?), Some(guard))
            }
            Action::Open(id) => (Some(self.library.open(&id)?), None),
            Action::Temporary => (None, None),
            Action::Rename(id, name) => {
                let _guard = self.library.lock_names()?;
                let name = self.library.name(&name, Some(&id))?;
                return self.library.open(&id)?.rename(&name);
            }
            Action::Delete(id) => return self.library.open(&id)?.delete(),
        };
        let (reply, rx) = mpsc::channel();
        self.tx.send(Request { slot, reservation, reply }).map_err(|_| "引擎已停止")?;
        self.pending = Some(rx);
        Ok(())
    }

    pub fn pending(&self) -> bool { self.pending.is_some() }

    pub fn activated(&mut self) {
        if self.view.using_saves() && !self.pending() { self.refresh(); }
    }

    // Background tabs must receive the save name before the whole window can
    // close, even when the user switched tabs during launch.
    pub fn poll(&mut self) -> Option<Started> {
        if let Some(rx) = &self.pending {
            match rx.try_recv() {
                Ok(Ok(started)) => {
                    self.pending = None;
                    return Some(started);
                }
                Ok(Err(e)) => self.error = Some(e),
                Err(mpsc::TryRecvError::Disconnected) => self.error = Some("引擎已停止".into()),
                Err(mpsc::TryRecvError::Empty) => return None,
            }
            self.pending = None;
            if self.view.using_saves() { self.refresh(); }
        }
        None
    }

    pub fn show(&mut self, ui: &mut egui::Ui) {
        if self.pending() {
            ui.centered_and_justified(|ui| ui.label("正在开机，准备手环数据…"));
            ui.ctx().request_repaint_after(Duration::from_millis(30));
            return;
        }
        let browsing = self.view.using_saves();
        if let Some(action) = self.view.show(ui, self.model, &self.library.0.to_string_lossy(),
                                            &self.entries, self.error.as_deref()) {
            self.error = self.apply(action).err();
            if self.pending.is_none() && browsing { self.refresh(); }
            ui.ctx().request_repaint();
        } else if browsing != self.view.using_saves() {
            // Do not even enumerate a user's save directory in temporary mode.
            self.error = None;
            if !browsing { self.refresh(); }
            ui.ctx().request_repaint();
        }
    }
}

pub(crate) struct Session {
    slot: Option<Slot>,
    revision: Option<u64>,
    last_attempt: Instant,
}

impl Request {
    // No failure may fall back to an empty boot with the old slot attached.
    pub fn open(&mut self, engine: &mut Engine) -> Result<(Session, Started)> {
        let name = self.slot.as_ref().map(|slot| label(&slot.dir)).transpose()?;
        let device = match &self.slot {
            None => engine.device_state(),
            Some(slot) if self.reservation.is_some() => {
                slot.save(engine)?;
                engine.device_state()
            }
            Some(slot) => slot.load(engine).map_err(|e| format!("读取存档失败，原文件已保留：{e}"))?,
        };
        let session = Session {
            slot: self.slot.take(), revision: Some(engine.storage_revision()), last_attempt: Instant::now(),
        };
        self.reservation = None;
        Ok((session, Started { name, device }))
    }

    pub fn reply(&self, result: Result<Started>) -> bool {
        self.reply.send(result).is_ok()
    }
}

impl Drop for Request {
    fn drop(&mut self) {
        // Cancelled while preparing the firmware: release the name and the
        // unfinished directory, without touching any existing save.
        if self.reservation.is_some() {
            if let Some(slot) = self.slot.take() {
                let dir = slot.dir.clone();
                drop(slot);
                remove_empty_slot(&dir);
            }
        }
    }
}

impl Session {
    pub fn temporary() -> Self {
        Self { slot: None, revision: None, last_attempt: Instant::now() }
    }

    pub fn finish(&mut self, engine: &Engine) -> Result<()> {
        if self.slot.is_none() || self.revision == Some(engine.storage_revision()) {
            return Ok(());
        }
        self.checkpoint(engine, true)
            .ok_or_else(|| "手环尚未就绪，请稍后重试。".to_owned())?
            .map(|_| ())
    }

    pub fn checkpoint(&mut self, engine: &Engine, force: bool) -> Option<Result<String>> {
        self.try_save(engine.storage_revision(), force, || engine.storage_ready(), |s| s.save(engine))
    }

    fn try_save(&mut self, revision: u64, force: bool, ready: impl FnOnce() -> bool,
                save: impl FnOnce(&Slot) -> Result<()>) -> Option<Result<String>> {
        let slot = self.slot.as_ref()?;
        if !force && (Some(revision) == self.revision
            || self.last_attempt.elapsed() < Duration::from_secs(12)) { return None; }
        if !ready() { return None; }
        self.last_attempt = Instant::now();
        // Even a forced write with an unchanged revision must be retried on failure.
        self.revision = None;
        Some(save(slot).map(|()| {
            self.revision = Some(revision);
            let now = clock(SystemTime::now());
            format!("已保存 {}", &now[11..])
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Temp(Library);

    impl Temp {
        fn new() -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let n = NEXT.fetch_add(1, Ordering::Relaxed);
            let stamp = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
            let root = std::env::temp_dir().join(format!("n67-test-{}-{stamp}-{n}", std::process::id()));
            fs::create_dir(&root).unwrap();
            Self(Library(root))
        }

        fn add(&self, name: &str, bytes: &[u8]) -> String {
            let slot = self.0.create(name).unwrap();
            write(&slot, bytes).unwrap();
            slot.dir.file_name().unwrap().to_str().unwrap().to_owned()
        }
    }

    impl Drop for Temp {
        fn drop(&mut self) { let _ = fs::remove_dir_all(&self.0.0); }
    }

    fn write(slot: &Slot, bytes: &[u8]) -> Result<()> {
        replace(&slot.dir.join(DATA), |out| out.write_all(bytes).map_err(io_error))
    }

    fn timestamp(path: &Path, seconds: u64) {
        File::options().write(true).open(path).unwrap()
            .set_modified(UNIX_EPOCH + Duration::from_secs(1_700_000_000 + seconds)).unwrap();
    }

    #[test]
    fn bundled_launcher_keeps_saves_beside_the_exe_even_with_another_guest_root() {
        let temp = Temp::new();
        let root = &temp.0.0;
        let launcher = root.join("dist/n67sim");
        fs::create_dir(root.join("guest")).unwrap();
        fs::create_dir_all(launcher.join("guest")).unwrap();
        let exe = launcher.join("n67sim.exe");
        assert_eq!(default_save_dir(root, Some(&exe)), launcher.join("saves"));
        assert!(!launcher.join("saves").exists());
    }

    #[test]
    fn development_build_uses_the_project_save_directory_even_with_another_guest_root() {
        let temp = Temp::new();
        let root = &temp.0.0;
        let other = root.join("diagnostics");
        fs::create_dir(root.join("guest")).unwrap();
        fs::create_dir_all(other.join("guest")).unwrap();
        let exe = root.join("rust/target/release/n67sim.exe");
        assert_eq!(default_save_dir(&other, Some(&exe)), root.join("saves"));
        assert_eq!(default_save_dir(root, None), root.join("saves"));
    }

    #[test]
    fn display_names_do_not_change_existing_firmware_directories() {
        use n67_core::firmware::{N67, P67};
        for (p, folder) in [(&N67, "N67CN-7774696-32f59155"), (&P67, "P67CN-13795552-66d8ba35")] {
            let (picker, _) = Picker::new(Path::new("."), &p.reference());
            assert_eq!(picker.model, p.name);
            assert!(picker.library.0.ends_with(folder));
        }
    }

    #[test]
    fn temporary_request_does_not_create_a_save_and_cancel_releases_the_name() {
        let temp = Temp::new();
        let (mut picker, requests) = Picker::new(&temp.0.0, &n67_core::firmware::N67.reference());
        let dir = temp.0.0.join("test-device");
        picker.library = Library(dir.clone());
        picker.apply(Action::Temporary).unwrap();
        let request = requests.try_recv().unwrap();
        assert!(request.slot.is_none() && request.reservation.is_none());
        drop(request);
        picker.reset();
        assert!(!dir.exists());
        picker.apply(Action::New("甲".into())).unwrap();
        let request = requests.try_recv().unwrap();
        let pending = request.slot.as_ref().unwrap().dir.clone();
        assert!(pending.exists());
        drop(request);
        assert!(!pending.exists());
        assert!(picker.library.lock_names().is_ok());
    }

    #[test]
    fn picker_reset_preserves_mode_and_refreshes_saves_when_persistent() {
        let temp = Temp::new();
        let id = temp.add("甲", b"a");
        let (mut picker, _) = Picker::new(&temp.0.0, &n67_core::firmware::N67.reference());
        picker.library = Library(temp.0.0.clone());
        picker.error = Some("旧错误".into());
        picker.reset();
        assert!(!picker.view.using_saves());
        assert!(picker.entries.is_empty());
        assert!(picker.error.is_none());

        picker.start_new_save();
        assert!(picker.view.using_saves());
        assert_eq!(picker.entries.len(), 1);
        picker.entries.clear();
        picker.error = Some("旧错误".into());
        picker.reset();
        assert!(picker.view.using_saves());
        assert!(picker.error.is_none());
        assert_eq!(picker.entries.len(), 1);
        assert_eq!(picker.entries[0].id, id);
    }

    #[test]
    fn names_and_order_are_independent_of_directory_enumeration() {
        let temp = Temp::new();
        let lib = &temp.0;
        let a = temp.add("  ../甲  ", b"a");
        let b = temp.add("", b"b");
        let c = temp.add(" ", b"c");
        assert!(lib.create("../甲").is_err());
        assert!(lib.create("甲\n乙").is_err());
        assert!(lib.create(&"甲".repeat(41)).is_err());
        assert!(lib.open("..").is_err());
        assert!(lib.name("", Some(&a)).is_err());
        assert!(lib.name("../甲", Some(&a)).is_ok());
        assert!(lib.name("../甲", Some(&b)).is_err());
        timestamp(&lib.0.join(&a).join(DATA), 60);
        for id in [&b, &c] { timestamp(&lib.0.join(id).join(DATA), 0); }
        let rows = lib.list().unwrap();
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].id, a);
        assert_eq!(rows[0].name, "../甲");
        assert!(rows[1].id > rows[2].id);
        assert!(rows[1].name.starts_with("存档 "));
        assert_ne!(rows[1].name, rows[2].name);
    }

    #[test]
    fn rename_and_delete_leave_siblings_and_unrelated_files_alone() {
        let temp = Temp::new();
        let lib = &temp.0;
        let a = temp.add("甲", b"a");
        let b = temp.add("乙", b"b");
        let slot = lib.open(&a).unwrap();
        let dir = slot.dir.clone();
        fs::write(dir.join("notes"), b"keep").unwrap();
        slot.rename("丙").unwrap();
        assert_eq!(label(&dir).unwrap(), "丙");
        assert_eq!(fs::read(dir.join(DATA)).unwrap(), b"a");
        slot.delete().unwrap();
        assert!(lib.open(&a).is_err());
        assert_eq!(fs::read(dir.join("notes")).unwrap(), b"keep");
        let rows = lib.list().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].name, "乙");
        assert_eq!(fs::read(lib.0.join(b).join(DATA)).unwrap(), b"b");
    }

    #[test]
    fn lock_is_exclusive_and_reusable_after_drop() {
        let temp = Temp::new();
        let guard = temp.0.lock_names().unwrap();
        assert!(temp.0.lock_names().is_err());
        drop(guard);
        drop(temp.0.lock_names().unwrap());
        let id = temp.add("甲", b"old");
        let slot = temp.0.open(&id).unwrap();
        assert!(temp.0.open(&id).is_err());
        #[cfg(windows)]
        assert!(fs::remove_file(slot.dir.join(LOCK)).is_err());
        drop(slot);
        temp.0.open(&id).unwrap().delete().unwrap();
        assert!(!temp.0.0.join(id).exists());
    }

    #[test]
    fn invalid_name_can_be_repaired_and_failed_decode_does_not_touch_data() {
        let temp = Temp::new();
        let id = temp.add("甲", b"broken");
        let slot = temp.0.open(&id).unwrap();
        fs::write(slot.dir.join(NAME), [0xff]).unwrap();
        assert!(label(&slot.dir).is_err());
        assert_eq!(temp.0.list().unwrap()[0].id, id);
        slot.rename("修复").unwrap();
        let path = slot.dir.join(DATA);
        timestamp(&path, 0);
        let before = path.metadata().unwrap().modified().unwrap();
        assert!(slot.read_snapshot::<()>(|_| Err("损坏".into())).is_err());
        assert_eq!(path.metadata().unwrap().modified().unwrap(), before);
        assert_eq!(fs::read(path).unwrap(), b"broken");
    }

    #[test]
    fn failed_write_preserves_last_commit_and_retries_after_cooldown() {
        let temp = Temp::new();
        let id = temp.add("甲", b"old");
        let slot = temp.0.open(&id).unwrap();
        let path = slot.dir.join(DATA);
        let tmp = path.with_extension("tmp");
        fs::write(&tmp, b"stale").unwrap();
        let mut session = Session { slot: Some(slot), revision: Some(1), last_attempt: Instant::now() };
        let failed = session.try_save(1, true, || true, |_| replace(&path, |out| {
            out.write_all(b"partial").unwrap();
            Err("写入失败".into())
        }));
        assert!(matches!(failed, Some(Err(_))));
        assert!(!tmp.exists());
        assert_eq!(fs::read(&path).unwrap(), b"old");
        assert!(session.try_save(1, false, || true, |_| panic!()).is_none());
        session.last_attempt -= Duration::from_secs(13);
        assert!(session.try_save(1, false, || false, |_| panic!()).is_none());
        assert!(session.try_save(1, false, || true, |s| write(s, b"new")).unwrap().is_ok());
        assert_eq!(fs::read(path).unwrap(), b"new");
        session.last_attempt -= Duration::from_secs(13);
        assert!(session.try_save(1, false, || true, |_| panic!()).is_none());
    }

    #[cfg(windows)]
    #[test]
    fn blocked_windows_replace_keeps_old_file() {
        let temp = Temp::new();
        let id = temp.add("甲", b"old");
        let slot = temp.0.open(&id).unwrap();
        let path = slot.dir.join(DATA);
        let reader = File::options().read(true).share_mode(1).open(&path).unwrap();
        assert!(write(&slot, b"new").is_err());
        assert_eq!(fs::read(&path).unwrap(), b"old");
        assert!(!path.with_extension("tmp").exists());
        drop(reader);
        write(&slot, b"new").unwrap();
    }
}

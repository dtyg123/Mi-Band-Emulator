//! A device identifies one firmware. Save slots remain keyed by the AP fingerprint.
use crate::Project;
use n67_core::{
    extract,
    firmware::{self, Firmware},
    import::{self, Image},
};
use serde::{Deserialize, Serialize};
use std::{
    env, fs, io,
    path::{Path, PathBuf},
};

type Loaded = (Project, Image);

#[cfg(test)]
mod tests;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub(crate) struct Device {
    // An empty id is reserved for the pre-installed guest and never serialized.
    id: String,
    pub name: String,
    model: String,
    version: String,
    fingerprint: (u64, u32),
    zip: bool,
}

impl Device {
    fn new(id: String, name: String, fw: &Firmware, zip: bool) -> Self {
        Self {
            id,
            name,
            model: fw.profile.code.into(),
            version: fw.version.clone(),
            fingerprint: fw.id,
            zip,
        }
    }

    pub fn matches(&self, fw: &Firmware) -> bool {
        self.model == fw.profile.code && self.fingerprint == fw.id
    }

    // Different packaging or a rebuild of a known version should not add a second device.
    // Keep the exact fingerprint check for loading, repairs and save compatibility.
    fn same_version(&self, fw: &Firmware) -> bool {
        self.matches(fw)
            || (self.model == fw.profile.code
                && fw.version != "版本未知"
                && self.version == fw.version)
    }

    pub fn label(&self) -> String {
        if self.name.ends_with(&format!("({})", self.version)) {
            format!("{}  ·  {}", self.name, self.model)
        } else {
            format!("{}  ·  {} {}", self.name, self.model, self.version)
        }
    }
}

#[derive(Default, Serialize, Deserialize)]
struct Index {
    devices: Vec<Device>,
    last: Option<String>,
}

#[derive(Clone)]
pub(crate) struct Preview {
    pub source: PathBuf,
    pub bytes: u64,
    pub firmware: Firmware,
    devices: Vec<Device>,
    pub repair: bool,
}

impl Preview {
    pub fn default_name(&self) -> String {
        format!("{} ({})", self.firmware.profile.name, self.firmware.version)
    }

    pub fn existing(&self) -> Option<&Device> {
        self.devices.iter().find(|d| d.same_version(&self.firmware))
    }

    pub fn name(&self, input: &str) -> Result<String, String> {
        let name = if input.trim().is_empty() {
            self.default_name()
        } else {
            input.trim().to_owned()
        };
        validate_name(&name, &self.devices)?;
        Ok(name)
    }
}

fn validate_name(name: &str, devices: &[Device]) -> Result<(), String> {
    if name.chars().count() > 40 {
        return Err("设备名称最多 40 个字符，请缩短一些。".into());
    }
    if name.is_empty()
        || name == "."
        || name == ".."
        || name
            .chars()
            .any(|c| c.is_control() || r#"\/:*?"<>|"#.contains(c))
    {
        return Err("名称中请勿使用 \\ / : * ? \" < > | 等特殊字符。".into());
    }
    if devices
        .iter()
        .any(|d| d.name.to_lowercase() == name.to_lowercase())
    {
        return Err("这个名称已被使用，请换一个名称。".into());
    }
    Ok(())
}

pub(crate) struct Store(PathBuf);

fn disk(e: io::Error) -> String {
    format!("无法读写固件库，请检查目录权限和剩余空间：{e}")
}

fn identifier() -> Result<String, String> {
    let mut bytes = [0; 16];
    getrandom::fill(&mut bytes).map_err(|e| e.to_string())?;
    Ok(format!("{:032x}", u128::from_le_bytes(bytes)))
}

impl Store {
    pub fn launcher() -> Result<Self, String> {
        let exe = env::current_exe().map_err(disk)?;
        Ok(Self(
            exe.parent().ok_or("找不到启动器目录")?.join("firmwares"),
        ))
    }

    fn read(&self) -> Result<Index, String> {
        let bytes = match fs::read(self.0.join("devices.json")) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Index::default()),
            Err(e) => return Err(disk(e)),
        };
        let index: Index =
            serde_json::from_slice(&bytes).map_err(|e| format!("设备列表损坏：{e}"))?;
        if index
            .devices
            .iter()
            .any(|d| d.id.len() != 32 || !d.id.bytes().all(|c| c.is_ascii_hexdigit()))
        {
            return Err("设备目录标识无效，请检查 firmwares/devices.json".into());
        }
        Ok(index)
    }

    // The initial guest may predate the library. Do not list it twice after setup.
    pub fn devices(&self, root: &Path) -> Result<Vec<Device>, String> {
        let mut devices = self.read()?.devices;
        let guest = root.join("guest");
        if extract::has_system(&guest) {
            let ap = fs::read(guest.join("data/ota/app/vela_ap.bin")).map_err(disk)?;
            let fw = firmware::identify(&ap)?;
            if !devices.iter().any(|d| d.same_version(&fw)) {
                devices.insert(
                    0,
                    Device::new(
                        String::new(),
                        format!("{} ({})", fw.profile.name, fw.version),
                        &fw,
                        false,
                    ),
                );
            }
        }
        Ok(devices)
    }

    fn lock(&self) -> Result<fs::File, String> {
        fs::create_dir_all(&self.0).map_err(disk)?;
        let lock = fs::File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(self.0.join("library.lock"))
            .map_err(disk)?;
        lock.try_lock()
            .map_err(|_| "设备列表正在更新，请稍后重试。")?;
        Ok(lock)
    }

    fn save(&self, index: &Index) -> Result<(), String> {
        let mut file = tempfile::NamedTempFile::new_in(&self.0).map_err(disk)?;
        serde_json::to_writer_pretty(&mut file, index).map_err(|e| e.to_string())?;
        file.as_file().sync_all().map_err(disk)?;
        file.persist(self.0.join("devices.json"))
            .map_err(|e| disk(e.error))?;
        Ok(())
    }

    fn source(&self, device: &Device) -> Option<PathBuf> {
        (!device.id.is_empty()).then(|| {
            self.0.join(&device.id).join(if device.zip {
                "firmware.zip"
            } else {
                "firmware.bin"
            })
        })
    }

    fn load(&self, root: &Path, device: &Device) -> Result<Loaded, String> {
        let (mut project, image) = Project::load(root.to_owned(), self.source(device), false)?;
        if !device.matches(&project.firmware) {
            return Err("固件内容已变化，请重新选择文件。".into());
        }
        if !device.id.is_empty() {
            project.device = Some(device.clone());
        }
        Ok((project, image))
    }

    pub fn restore(&self, root: &Path) -> Result<Option<Loaded>, String> {
        let index = self.read()?;
        let Some(last) = index.last else {
            return Ok(None);
        };
        let device = index
            .devices
            .iter()
            .find(|d| d.id == last)
            .ok_or("上次设备已不存在")?;
        self.load(root, device).map(Some)
    }

    // A portable launcher may have been moved with its library but without the extracted guest.
    pub fn recover_guest(&self, root: &Path) -> Result<(), String> {
        let guest = root.join("guest");
        if guest.exists() || !self.0.join("devices.json").is_file() {
            return Ok(());
        }
        let _guard = self.lock()?;
        for device in self.read()?.devices {
            if let Some(source) = self.source(&device) {
                if source.is_file() && extract::install_system(&source, &guest, None).is_ok() {
                    return Ok(());
                }
            }
        }
        Err("未找到可恢复基础系统的固件，请重新选择完整固件。".into())
    }

    pub fn select(&self, root: &Path, device: &Device) -> Result<Loaded, String> {
        let loaded = self.load(root, device)?;
        if device.id.is_empty() && !self.0.join("devices.json").exists() {
            return Ok(loaded);
        }
        let _guard = self.lock()?;
        let mut index = self.read()?;
        if !device.id.is_empty() && !index.devices.contains(device) {
            return Err("设备列表已更新，请重新选择。".into());
        }
        index.last = loaded.0.device.as_ref().map(|d| d.id.clone());
        self.save(&index)?;
        Ok(loaded)
    }

    // Preflight may unpack a system, but never writes to the launcher or changes the active device.
    pub fn preview(&self, root: &Path, file: &Path) -> Result<Preview, String> {
        if !file.is_file() || !import::is_system_file(file) {
            return Err("请选择一个有效的 .bin 或 .zip 固件文件。".into());
        }
        let bytes = file.metadata().map_err(disk)?.len();
        let loaded = if extract::has_system(&root.join("guest")) {
            Project::load(root.to_owned(), Some(file.to_owned()), false)
        } else {
            let temp = tempfile::tempdir().map_err(disk)?;
            extract::install_system(file, &temp.path().join("guest"), None)
                .and_then(|()| Project::load(temp.path().to_owned(), None, false))
        };
        let (project, _image) = loaded.map_err(|e| {
            if e.contains("vela_resource.bin")
                && file
                    .extension()
                    .is_some_and(|s| s.eq_ignore_ascii_case("zip"))
                && e.contains("缺少")
            {
                "压缩包缺少 vela_resource.bin，请确认是否为完整升级包。".to_owned()
            } else if e.contains("archive") || e.contains("Zip") {
                "无法读取升级包，请选择完整、未损坏的 ZIP 文件。".to_owned()
            } else {
                e
            }
        })?;
        let mut preview = Preview {
            source: file.to_owned(),
            bytes,
            firmware: project.firmware,
            devices: self.devices(root)?,
            repair: false,
        };
        if let Some(existing) = preview.existing() {
            preview.repair = !existing.id.is_empty()
                && existing.matches(&preview.firmware)
                && self.load(root, existing).is_err();
        }
        Ok(preview)
    }

    pub fn create(&self, root: &Path, preview: &Preview, name: &str) -> Result<Loaded, String> {
        let file = &preview.source;
        let fw = &preview.firmware;
        let _guard = self.lock()?;
        // Another launcher may have added this firmware during preview. Check before copying.
        let devices = self.devices(root)?;
        let existing = devices.iter().find(|d| d.same_version(fw));
        if preview.repair {
            let original = existing
                .filter(|d| Some(*d) == preview.existing() && d.matches(fw) && !d.id.is_empty())
                .ok_or("设备列表已更新，请重新选择固件。")?;
            if self.load(root, original).is_ok() {
                return Err("此设备已修复，请重新选择固件以切换设备。".into());
            }
        } else {
            if existing.is_some() {
                return Err("该固件已存在，请重新选择文件以切换到已有设备。".into());
            }
            validate_name(name, &devices)?;
        }
        let mut index = self.read()?;
        let zip = file
            .extension()
            .is_some_and(|s| s.eq_ignore_ascii_case("zip"));
        let device = Device::new(
            identifier()?,
            existing.map_or(name, |d| &d.name).to_owned(),
            fw,
            zip,
        );
        let dest = self.source(&device).unwrap();
        let dir = dest.parent().unwrap();
        fs::create_dir(dir).map_err(disk)?;
        let guest = root.join("guest");
        let mut installed = false;
        let result = (|| {
            if fs::copy(file, &dest).map_err(disk)? != preview.bytes {
                return Err("源文件已变化，请重新选择固件。".into());
            }
            if !zip && fw.profile.code == firmware::P67.code {
                fs::copy(
                    file.with_file_name("vela_resource.bin"),
                    dest.with_file_name("vela_resource.bin"),
                )
                .map_err(|_| "请将配套的 vela_resource.bin 放在 AP 文件旁。")?;
            }
            if !extract::has_system(&guest) {
                extract::install_system(&dest, &guest, None)?;
                installed = true;
            }
            // Revalidate the managed copy before publishing the index, even after a successful preview.
            let loaded = self.load(root, &device)?;
            index.last = Some(device.id.clone());
            if let Some(original) = existing {
                let entry = index
                    .devices
                    .iter_mut()
                    .find(|d| d.id == original.id)
                    .ok_or("设备列表已更新，请重新选择固件。")?;
                *entry = device;
            } else {
                index.devices.push(device);
            }
            self.save(&index)?;
            Ok(loaded)
        })();
        if result.is_err() {
            let _ = fs::remove_dir_all(dir);
            if installed {
                let _ = fs::remove_dir_all(guest);
            }
        } else if let Some(old) = existing.and_then(|d| self.source(d)) {
            // Remove only files managed by this launcher, after publishing the verified replacement.
            let _ = fs::remove_file(&old);
            let _ = fs::remove_file(old.with_file_name("vela_resource.bin"));
            if let Some(folder) = old.parent() {
                let _ = fs::remove_dir(folder);
            }
        }
        result
    }
}

// Before the first firmware supplies MiSans, use the host's Chinese font.
pub fn setup_font() -> Option<Vec<u8>> {
    #[cfg(windows)]
    let paths = [
        PathBuf::from(env::var_os("WINDIR")?).join("Fonts/msyh.ttc"),
        PathBuf::from(env::var_os("WINDIR")?).join("Fonts/simsun.ttc"),
    ];
    #[cfg(target_os = "macos")]
    let paths = [
        "/System/Library/Fonts/PingFang.ttc",
        "/System/Library/Fonts/STHeiti Light.ttc",
    ];
    #[cfg(not(any(windows, target_os = "macos")))]
    let paths = [
        "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
        "/usr/share/fonts/truetype/wqy/wqy-zenhei.ttc",
        "/usr/share/fonts/noto-cjk/NotoSansCJK-Regular.ttc",
    ];
    paths.into_iter().find_map(|p| fs::read(p).ok())
}

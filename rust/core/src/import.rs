use crate::extract;
use crate::engine::NandSource;
use crate::firmware::{self, Firmware, N67, P67};
use std::{
    fs,
    io::{self, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
};

pub struct Image {
    pub system: PathBuf,
    pub ap: Vec<u8>,
    pub firmware: Firmware,
    pub resource: Option<NandSource>,
}

pub fn p67_ap(ap: &[u8]) -> bool {
    ap.len() as u64 == P67.id.0 && firmware::fingerprint(ap) == P67.id
}

fn zip_file(archive: &mut zip::ZipArchive<fs::File>, name: &str, limit: u64) -> Result<Vec<u8>, String> {
    let file = archive.by_name(name).map_err(|_| format!("固件包缺少 {name}"))?;
    let mut data = Vec::with_capacity(file.size().min(limit) as usize);
    file.take(limit + 1).read_to_end(&mut data).map_err(|e| e.to_string())?;
    if data.len() as u64 > limit { return Err(format!("{name} 文件过大")); }
    Ok(data)
}

const RESOURCE: &str = "vela_resource.bin";

// The Android file picker supplies a temporary file with no original extension.
// Reuse the same streamed ROMFS validation for ZIPs and loose AP/resource pairs.
pub(crate) fn install_p67(path: &Path, staging: &Path, loose: Option<Vec<u8>>) -> Result<(), String> {
    let mut archive = None;
    let ap = if let Some(ap) = loose {
        ap
    } else {
        let input = fs::File::open(path).map_err(|e| e.to_string())?;
        let mut zip = zip::ZipArchive::new(input).map_err(|e| e.to_string())?;
        let bytes = zip_file(&mut zip, "vela_ap.bin", P67.id.0)?;
        archive = Some(zip);
        bytes
    };
    let fw = firmware::identify(&ap)?;
    let Some((len, crc)) = fw.profile.romfs else {
        return Err(format!("已识别 {fw}，请使用小米手环 9 Pro 完整系统 .bin"));
    };
    let target = staging.join(AP);
    let font = staging.join("system/font/MiSans-Medium.ttf");
    for file in [&target, &font] {
        fs::create_dir_all(file.parent().unwrap()).map_err(|e| e.to_string())?;
    }
    let resource = target.with_file_name(RESOURCE);
    let output = fs::File::create(&resource).map_err(|e| e.to_string())?;
    if let Some(mut zip) = archive {
        let entry = zip.by_name(RESOURCE).map_err(|_| "小米手环 10 Pro 升级包缺少 vela_resource.bin")?;
        verify_romfs(entry, output, len, crc)?;
    } else {
        let input = open_resource(path)?;
        verify_romfs(input, output, len, crc)?;
    }
    let mut rom = fs::File::open(resource).map_err(|e| e.to_string())?;
    copy_p67_font(&mut rom, fs::File::create(font).map_err(|e| e.to_string())?)?;
    fs::write(target, ap).map_err(|e| e.to_string())
}

// P67CN 3.101.042: the full CJK font follows its 48-byte ROMFS entry.
// Only use this extent after checking the entire ROMFS against the profile.
fn copy_p67_font(input: &mut (impl Read + Seek), mut output: impl Write) -> Result<(), String> {
    const SIZE: u32 = 12_725_040;
    let mut header = [0; 48];
    input.seek(SeekFrom::Start(91_418_416 - 48)).and_then(|_| input.read_exact(&mut header))
        .map_err(|e| e.to_string())?;
    if header[8..12] != SIZE.to_be_bytes() || !header[16..].starts_with(b"MiSans-Medium-All.ttf\0") {
        return Err("P67 资源镜像中的字体目录不匹配".into());
    }
    if io::copy(&mut input.take(SIZE.into()), &mut output).map_err(|e| e.to_string())? != u64::from(SIZE) {
        return Err("P67 字体不完整".into());
    }
    Ok(())
}

fn open_resource(ap: &Path) -> Result<fs::File, String> {
    fs::File::open(ap.with_file_name(RESOURCE))
        .map_err(|_| "小米手环 10 Pro 需要同目录的 vela_resource.bin，也可以直接导入原始 ZIP".into())
}

fn validated_resource(path: &Path, size: u64, crc: u32) -> Result<NandSource, String> {
    let mut resource = open_resource(path)?;
    verify_romfs(&mut resource, io::sink(), size, crc)?;
    NandSource::from_validated_file(resource)
}

fn verify_romfs(
    input: impl Read,
    mut output: impl Write,
    expected_len: u64,
    expected_crc: u32,
) -> Result<(), String> {
    const INVALID: &str = "P67CN 3.101.042 资源镜像不匹配";
    let mut input = input.take(expected_len + 1);
    let mut header = [0; 8];
    input.read_exact(&mut header).map_err(|e| format!("{INVALID}: {e}"))?;
    if &header != b"-rom1fs-" {
        return Err(INVALID.into());
    }
    let mut crc = crc32fast::Hasher::new();
    crc.update(&header);
    output.write_all(&header).map_err(|e| e.to_string())?;
    let mut len = header.len() as u64;
    let mut buffer = [0; 64 * 1024];
    loop {
        let count = match input.read(&mut buffer) {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            result => result.map_err(|e| e.to_string())?,
        };
        if count == 0 {
            break;
        }
        len += count as u64;
        if len > expected_len {
            return Err(INVALID.into());
        }
        crc.update(&buffer[..count]);
        output.write_all(&buffer[..count]).map_err(|e| e.to_string())?;
    }
    if len != expected_len || crc.finalize() != expected_crc {
        return Err(INVALID.into());
    }
    Ok(())
}

pub struct Session(PathBuf);
impl Session {
    pub fn image(&self) -> Result<Image, String> {
        let ap = fs::read(self.0.join(AP)).map_err(|e| format!("读取导入的系统失败：{e}"))?;
        let firmware = firmware::identify_with_layout(&ap, std::env::var_os("N67_SKIP_LAYOUT").is_some())?;
        Ok(Image { system: self.0.join("system"), ap, firmware, resource: None })
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

const AP: &str = "data/ota/app/vela_ap.bin";
const BASE: usize = N67.base as usize;
// Addresses used by the N67CN 3.1.175 emulation hooks. This only checks
// compatibility of their entry instructions, not authenticity or safety.
const SITES: &[usize] = &[
    BASE + 0x10,
    0xc0e55d6,
    0xc0e5afc,
    0xc528390,
    0xc0f402e, // Runtime HCI transmit, after the controller bootstrap path.
    0xc101434,
    0xc0e3bb0,
    0xc0dd2b0, // N67 skin/shell temperature conversion and its two callers
    0xc30136e,
    0xc301382,
    0xc2ff2c0,
    0xc0dcfb8,
    0xc3cbd36,
    0xc4dc694,
    0xc44cff8,
    0xc44cd48,
    0xc44cce4, // MiWear reboot
    0xc10646c, // NuttX system(command)
    0xc309dfc,
    0xc30a034,
    0xc63f57c,
    0xc51ab30,
    0xc51aab0,
    0xc51ac04,
    0xc0dd244,
    0xc0dd44c,
    0xc0e276a,
    0xc0e296c,
    0xc521f46,
    0xc269bda,
    0xc5186c8,
    0xc24c794,
    0xc25c9ec,
    0xc49ddcc, // companion property reads and native activity/reminder calls
    0xc3054d8,
    0xc30545c,
    0xc3054aa,
    0xc305630,
    0xc305652,
    0xc45f118,
    0xc45f150,
    0xc667a60,
    0xc647952,
    0xc647a79,
    0xc465d14,
    0xc36bd2a,
    0xc305574,
    0xc27c29c,
    0xc27c614,
    0xc27caa4,
    0xc27cb18,
    0xc4379f4,
    0xc274e16,
    0xc2747f4,
    0xc274a80,
    0xc64cbac,
    0xc674e64,
    0xc2d5fa8,
    0xc2d6038,
    0xc2d604c,
    0xc2de950,
    0xc2de9ee,
    0xc2db770,
    0xc6b1a20,
    0xc24f1f4,
    0xc24f4fa,
    0xc24f416,
    0xc26391c,
    0xc23cf4e,
    0xc24e42e,
    0xc24e3c8,
    0xc24e3ea,
    0xc2614fc,
    0xc24e490,
    0xc24e454,
    0xc16c9fa,
    0xc263898,
    0xc504314,
    0xc0bb39c,
    0xc15fa9e,
    0xc0bb386,
    0xc0bb408,
    0xc24f62a,
    0xc24e4e6,
    0xc24e53c,
];

// Fingerprint the same 85 hook windows when no separate reference is available
// (e.g. a pre-existing guest tree). Never compare a default AP to itself.
pub(crate) fn matches_n67_layout(ap: &[u8]) -> bool {
    if ap.len() > 0x1f80000 { return false; }
    let mut crc = crc32fast::Hasher::new();
    for &site in SITES {
        let start = site - BASE;
        let Some(window) = ap.get(start..start + 16) else { return false };
        crc.update(window);
    }
    crc.finalize() == 0x58091adb
}

pub(crate) fn compatible(ap: &[u8], reference: &[u8]) -> Result<(), String> {
    if ap.len() > 0x1f80000 || ap.get(100..104) != Some(&(BASE as u32 + 21).to_le_bytes()[..]) {
        return Err("需要 N67CN AP 镜像或完整系统包，入口地址或大小不符".into());
    }
    for &site in SITES {
        let start = site - BASE;
        if ap.get(start..start + 16).is_none()
            || ap.get(start..start + 16) != reference.get(start..start + 16)
        {
            return Err(format!(
                "与 N67CN 3.1.175 的固件布局不兼容（{site:#x}），已停止加载"
            ));
        }
    }
    Ok(())
}

pub fn is_system_file(file: &Path) -> bool {
    file.extension().is_some_and(|e| e.eq_ignore_ascii_case("bin") || e.eq_ignore_ascii_case("zip"))
}

pub fn prepare(
    root: &Path,
    file: Option<&Path>,
    skip_layout: bool,
) -> Result<(Image, Option<Session>), String> {
    let guest = root.join("guest");
    let mut system = guest.join("system");
    let Some(file) = file else {
        let ap = fs::read(guest.join(AP)).map_err(|e| format!("读取内置固件失败：{e}"))?;
        let firmware = firmware::identify(&ap)?;
        let resource = firmware.profile.romfs
            .map(|(size, crc)| validated_resource(&guest.join(AP), size, crc)).transpose()?;
        return Ok((Image { system, ap, firmware, resource }, None));
    };
    let zip = file.extension().is_some_and(|e| e.eq_ignore_ascii_case("zip"));
    if !file.is_file() || !is_system_file(file) {
        return Err(format!("请指定存在的 .bin 或 .zip 文件：{}", file.display()));
    }
    const MAX: u64 = 128 * 1024 * 1024;
    let input = fs::File::open(file).map_err(|e| e.to_string())?;
    let mut archive = None;
    let data = if zip {
        let mut z = zip::ZipArchive::new(input).map_err(|e| e.to_string())?;
        let bytes = zip_file(&mut z, "vela_ap.bin", MAX)?;
        archive = Some(z);
        bytes
    } else {
        let cap = input.metadata().ok().map_or(0, |m| m.len().min(MAX) as usize);
        let mut bytes = Vec::with_capacity(cap);
        input.take(MAX + 1).read_to_end(&mut bytes).map_err(|e| e.to_string())?;
        bytes
    };
    if data.len() as u64 > MAX {
        return Err("BIN 文件超过 128 MiB".into());
    }
    let mut session = None;
    let ap = if data.starts_with(b"`ZZ~") {
        let dir = std::env::temp_dir().join(format!(
            "n67sim-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        fs::create_dir(&dir).map_err(|e| e.to_string())?;
        let temp = Session(dir);
        extract::unpack(&data, &temp.0, true)?;
        drop(data);
        system = temp.0.join("system");
        let bytes = fs::read(temp.0.join(AP)).map_err(|e| format!("无法提取 vela_ap.bin：{e}"))?;
        session = Some(temp);
        bytes
    } else {
        data
    };
    let firmware = firmware::identify_with_layout(&ap, skip_layout)?;
    let resource = if let Some((size, crc)) = firmware.profile.romfs {
        if session.is_some() {
            return Err(format!("{} 需要配套 ROMFS，请使用原始升级 ZIP", firmware.profile.name));
        }
        let resource = if let Some(mut z) = archive {
            let entry = z.by_name("vela_resource.bin")
                .map_err(|_| format!("{} 固件包缺少 vela_resource.bin", firmware.profile.name))?;
            NandSource::generate_in(&std::env::temp_dir(), |file| {
                verify_romfs(entry, file, size, crc)
            })?
        } else {
            validated_resource(file, size, crc)?
        };
        println!("{firmware}：已加载 AP 和 ROMFS 资源");
        Some(resource)
    } else {
        if session.is_some() && !system.join("font/MiSans-Medium.ttf").is_file() {
            return Err(format!("{} 系统包缺少字体资源", firmware.profile.name));
        }
        let base = fs::read(guest.join(AP)).map_err(|e| e.to_string())?;
        if p67_ap(&base) {
            if session.is_none() {
                return Err("当前默认系统为小米手环 10 Pro，请导入小米手环 9 Pro 完整系统 .bin 以提供配套资源".into());
            }
            // identify_with_layout already checked the built-in N67 reference.
        } else if skip_layout {
            println!("本次使用：{}，已跳过 N67CN 布局检查", file.display());
        } else {
            compatible(&ap, &base)?;
            println!("本次使用：{}，N67CN 入口布局检查通过", file.display());
        }
        None
    };
    Ok((Image { system, ap, firmware, resource }, session))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn launcher_accepts_bin_and_zip_case_insensitively() {
        for file in ["系统.bin", "renamed.BiN", "update.zip", "UPDATE.ZIP"] {
            assert!(is_system_file(Path::new(file)));
        }
        for file in ["zip", "system.zip.txt", "app.rpk", "theme.face"] {
            assert!(!is_system_file(Path::new(file)));
        }
    }

    #[test]
    fn romfs_stream_checks_size_header_and_crc() {
        let input = [b"-rom1fs-".as_slice(), &[0x5a; 70_000]].concat();
        let size = input.len() as u64;
        let crc = crc32fast::hash(&input);
        let mut output = Vec::new();
        verify_romfs(input.as_slice(), &mut output, size, crc).unwrap();
        assert_eq!(output, input);
        assert!(verify_romfs(input.as_slice(), io::sink(), size - 1, crc).is_err());
        assert!(verify_romfs(input.as_slice(), io::sink(), size + 1, crc).is_err());
        assert!(verify_romfs(input.as_slice(), io::sink(), size, crc ^ 1).is_err());
        assert!(verify_romfs(&input[1..], io::sink(), size - 1, crc).is_err());
    }
    #[test]
    fn checks_entry_and_hook_layout() {
        let mut reference = vec![0; SITES.iter().max().unwrap() - BASE + 16];
        reference[100..104].copy_from_slice(&(BASE as u32 + 21).to_le_bytes());
        let mut candidate = reference.clone();
        candidate[200] += 1;
        assert!(compatible(&candidate, &reference).is_ok());
        candidate[SITES[3] - BASE] += 1;
        assert!(compatible(&candidate, &reference).is_err());
        assert!(compatible(&reference[..104], &reference).is_err());
        assert!(compatible(&[], &reference).is_err());
    }
}

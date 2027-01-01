use crate::extract;
use crate::engine::NandSource;
use std::{
    fs,
    io::{self, Read, Write},
    path::{Path, PathBuf},
};

pub struct Image {
    pub system: PathBuf,
    pub ap: Option<Vec<u8>>,
    pub resource: Option<NandSource>,
}

pub fn p67_ap(ap: &[u8]) -> bool {
    ap.len() == 13_795_552 && crc32fast::hash(ap) == 0x66d8ba35
}

fn zip_file(archive: &mut zip::ZipArchive<fs::File>, name: &str, limit: u64) -> Result<Vec<u8>, String> {
    let file = archive.by_name(name).map_err(|_| format!("固件包缺少 {name}"))?;
    let mut data = Vec::new();
    file.take(limit + 1).read_to_end(&mut data).map_err(|e| e.to_string())?;
    if data.len() as u64 > limit { return Err(format!("{name} 文件过大")); }
    Ok(data)
}

const P67_ROMFS_SIZE: u64 = 171_755_520;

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
        Ok(Image { system: self.0.join("system"), ap: Some(ap), resource: None })
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

const AP: &str = "data/ota/app/vela_ap.bin";
const BASE: usize = 0xc080000;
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

pub fn prepare(
    root: &Path,
    file: Option<&Path>,
    skip_layout: bool,
) -> Result<(Image, Option<Session>), String> {
    let guest = root.join("guest");
    let mut system = guest.join("system");
    let Some(file) = file else {
        return Ok((Image { system, ap: None, resource: None }, None));
    };
    let zip = file.extension().is_some_and(|e| e.eq_ignore_ascii_case("zip"));
    if !file.is_file() || !(zip || file.extension().is_some_and(|e| e.eq_ignore_ascii_case("bin"))) {
        return Err(format!("请指定存在的 .bin 或 .zip 文件：{}", file.display()));
    }
    let mut data = Vec::new();
    const MAX: u64 = 128 * 1024 * 1024;
    let input = fs::File::open(file).map_err(|e| e.to_string())?;
    let mut archive = None;
    if zip {
        let mut z = zip::ZipArchive::new(input).map_err(|e| e.to_string())?;
        data = zip_file(&mut z, "vela_ap.bin", MAX)?;
        archive = Some(z);
    } else {
        input.take(MAX + 1).read_to_end(&mut data).map_err(|e| e.to_string())?;
    }
    if data.len() as u64 > MAX {
        return Err("BIN 文件超过 128 MiB".into());
    }
    if p67_ap(&data) {
        let resource = if let Some(mut z) = archive {
            let entry = z.by_name("vela_resource.bin")
                .map_err(|_| "固件包缺少 vela_resource.bin")?;
            NandSource::generate_in(&std::env::temp_dir(), |file| {
                verify_romfs(entry, file, P67_ROMFS_SIZE, 0xab32fa8b)
            })?
        } else {
            let mut resource = fs::File::open(file.with_file_name("vela_resource.bin"))
                .map_err(|_| "P67CN 需要同目录的 vela_resource.bin，也可以直接拖入原始 ZIP")?;
            verify_romfs(&mut resource, io::sink(), P67_ROMFS_SIZE, 0xab32fa8b)?;
            NandSource::from_validated_file(resource)?
        };
        println!("P67CN 3.101.042：已加载 AP 和 ROMFS 资源");
        return Ok((Image { system, ap: Some(data), resource: Some(resource) }, None));
    }
    if data.get(100..104) == Some(&0x0c0c0015u32.to_le_bytes()[..]) {
        return Err("当前 P67CN 仅适配 3.101.042 的固件布局".into());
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
        system = temp.0.join("system");
        if !system.join("font/MiSans-Medium.ttf").is_file() {
            return Err("系统包缺少 N67CN 字体资源".into());
        }
        let bytes = fs::read(temp.0.join(AP)).map_err(|e| format!("无法提取 vela_ap.bin：{e}"))?;
        session = Some(temp);
        bytes
    } else {
        data
    };
    if skip_layout {
        println!("本次使用：{}，已跳过 N67CN 布局检查", file.display());
    } else {
        compatible(&ap, &fs::read(guest.join(AP)).map_err(|e| e.to_string())?)?;
        println!("本次使用：{}，N67CN 入口布局检查通过", file.display());
    }
    Ok((
        Image {
            system,
            ap: Some(ap),
            resource: None,
        },
        session,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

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

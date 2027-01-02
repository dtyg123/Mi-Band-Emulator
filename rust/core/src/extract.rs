use crc32fast::Hasher;
use md5::{Digest, Md5};
use std::ffi::OsString;
use std::fs;
use std::io::{Cursor, Read, Seek};
use std::path::{Component, Path, PathBuf};
use zip::ZipArchive;

const EXPECTED_MD5: &str = "0bbe5fcaf94970bb5f23d2832adf07b2";
const BASE_BYTES: u64 = 50_302_103;

pub fn has_system(guest: &Path) -> bool {
    guest.join("data/ota/app/vela_ap.bin").is_file()
        && guest.join("system/font/MiSans-Medium.ttf").is_file()
}

/// Install into a fresh directory. Only allow alternate layouts with an existing reference.
pub fn install_system(firmware: &Path, guest: &Path, reference: Option<&Path>) -> Result<(), String> {
    if guest.exists() {
        return Err(format!("已有目录 {}，请先备份并移走不完整的资源", guest.display()));
    }
    let staging = guest.with_file_name(format!(".guest-import-{}", std::process::id()));
    fs::create_dir(&staging).map_err(|e| format!("无法创建系统临时目录：{e}"))?;
    let result = extract_checked(firmware, &staging, reference).and_then(|()| {
        if !has_system(&staging) {
            return Err("系统包缺少 AP 或字体资源".into());
        }
        fs::rename(&staging, guest).map_err(|e| format!("无法保存系统资源：{e}"))
    });
    if result.is_err() {
        let _ = fs::remove_dir_all(staging);
    }
    result
}

/// Extract firmware.bin into ./guest, matching extract.py's no-argument CLI.
pub fn extract() -> Result<(), String> {
    extract_to(Path::new("firmware.bin"), Path::new("guest"))
}

/// Path-parameterized form used by the demo and verification tests.
pub fn extract_to(firmware: &Path, guest_dir: &Path) -> Result<(), String> {
    extract_checked(firmware, guest_dir, None)
}

fn extract_checked(firmware: &Path, guest_dir: &Path, reference: Option<&Path>) -> Result<(), String> {
    let mut file = fs::File::open(firmware).map_err(|e| format!("无法打开 {}：{e}", firmware.display()))?;
    let mut magic = [0; 4];
    file.read_exact(&mut magic).map_err(|e| format!("系统包文件头不完整：{e}"))?;
    if &magic == b"PK\x03\x04" {
        return crate::import::install_p67(firmware, guest_dir, None);
    }
    file.rewind().map_err(|e| e.to_string())?;
    let limit = if reference.is_some() { 128 * 1024 * 1024 } else { BASE_BYTES };
    let cap = file.metadata().ok().map_or(0, |m| m.len().min(limit) as usize);
    let mut data = Vec::with_capacity(cap);
    file.take(limit + 1).read_to_end(&mut data).map_err(|e| format!("读取系统包失败：{e}"))?;
    if data.len() as u64 == BASE_BYTES && format!("{:x}", Md5::digest(&data)) == EXPECTED_MD5 {
        return unpack(&data, guest_dir, false);
    }
    if !data.starts_with(b"`ZZ~") {
        return crate::import::install_p67(firmware, guest_dir, Some(data));
    }
    let Some(base) = reference.filter(|base| has_system(base)) else {
        return Err("基础系统校验失败，请选择小米手环 9 Pro（N67CN 3.1.175）完整系统 .bin".into());
    };
    if data.len() as u64 > limit { return Err("系统文件超过 128 MiB".into()); }
    // An alternate package may provide only system resources and the AP, never user data.
    unpack(&data, guest_dir, true)?;
    drop(data);
    let read_ap = |dir: &Path| fs::read(dir.join("data/ota/app/vela_ap.bin"))
        .map_err(|e| format!("无法读取系统包中的 AP：{e}"));
    let ap = read_ap(guest_dir)?;
    let info = crate::firmware::identify(&ap)?;
    if info.profile.romfs.is_some() {
        return Err(format!("已识别 {}，此平台需要小米手环 9 Pro 完整系统 .bin", info.profile.name));
    }
    crate::import::compatible(&ap, &read_ap(base)?)
}

pub fn unpack(data: &[u8], guest_dir: &Path, imported: bool) -> Result<(), String> {
    if !data.starts_with(b"`ZZ~") {
        return Err("无法识别 N67CN 系统包文件头".into());
    }
    let start = read_u32(data, 84, "firmware start")? as usize;
    let length = read_u32(data, 84 + 4, "firmware length")? as usize;
    let end = start
        .checked_add(length)
        .ok_or_else(|| "firmware payload range overflow".to_string())?;
    let payload = data
        .get(start..end)
        .ok_or_else(|| "firmware payload range is invalid".to_string())?;
    if !payload.starts_with(b"ZZZ~") {
        return Err("不支持的系统包格式".into());
    }
    let count = read_u16(payload, 70, "entry count")? as usize;
    if count == 0 || count > 4096 {
        return Err("系统包文件数异常".into());
    }
    let root = resolve_non_strict(guest_dir)?;

    let mut total = 0usize;
    let mut extracted = 0;
    for index in 0..count {
        let record = 84usize
            .checked_add(
                index
                    .checked_mul(128)
                    .ok_or_else(|| "entry table overflow".to_string())?,
            )
            .ok_or_else(|| "entry table overflow".to_string())?;
        let offset = read_u32(payload, record, "entry offset")? as usize;
        let size = read_u32(payload, record + 4, "entry size")? as usize;
        let name_bytes = payload
            .get(record + 8..record + 124)
            .ok_or_else(|| format!("entry {index} name is truncated"))?;
        let nul = name_bytes
            .iter()
            .position(|byte| *byte == 0)
            .unwrap_or(name_bytes.len());
        let name = std::str::from_utf8(&name_bytes[..nul])
            .map_err(|e| format!("entry {index} name is not UTF-8: {e}"))?;
        let relative = name.trim_start_matches('/');
        if imported && !(relative.starts_with("system/") || relative == "data/ota/app/vela_ap.bin")
        {
            continue;
        }
        if relative.split('/').any(|part| {
            part.is_empty()
                || part.ends_with([' ', '.'])
                || part.contains([':', '\\'])
                || part.chars().any(char::is_control)
        }) {
            return Err("系统包路径无效".into());
        }
        let target = resolve_non_strict(&root.join(relative))?;
        if !path_is_relative_to(&target, &root) {
            return Err(target.display().to_string());
        }

        let zip_end = offset
            .checked_add(size)
            .ok_or_else(|| format!("entry {index} range overflow"))?;
        let zip_bytes = payload
            .get(offset..zip_end)
            .ok_or_else(|| format!("entry {index} ZIP range is invalid"))?;
        let expected_crc = read_u32(payload, zip_end, "entry CRC")?;

        let mut archive = ZipArchive::new(Cursor::new(zip_bytes))
            .map_err(|e| format!("open ZIP for {}: {e}", target.display()))?;
        if archive.len() != 1 {
            return Err(format!(
                "ZIP for {} contains {} entries, expected exactly one",
                target.display(),
                archive.len()
            ));
        }
        let raw = {
            let entry = archive
                .by_index(0)
                .map_err(|e| format!("read ZIP entry for {}: {e}", target.display()))?;
            let limit = (256 * 1024 * 1024 - total).min(64 * 1024 * 1024) as u64;
            let mut raw = Vec::with_capacity(entry.size().min(limit) as usize);
            entry
                .take(limit + 1)
                .read_to_end(&mut raw)
                .map_err(|e| format!("read ZIP data for {}: {e}", target.display()))?;
            if raw.len() as u64 > limit {
                return Err("系统包解压大小超出限制".into());
            }
            raw
        };

        let mut hasher = Hasher::new();
        hasher.update(&raw);
        if hasher.finalize() != expected_crc {
            return Err(target.display().to_string());
        }

        let parent = target
            .parent()
            .ok_or_else(|| format!("target has no parent: {}", target.display()))?;
        fs::create_dir_all(parent).map_err(|e| format!("create {}: {e}", parent.display()))?;
        let raw_len = raw.len();
        fs::write(&target, raw).map_err(|e| format!("write {}: {e}", target.display()))?;
        extracted += 1;
        total = total
            .checked_add(raw_len)
            .ok_or_else(|| "extracted size overflow".to_string())?;
    }

    println!("CRC OK: {extracted}/{count} entries, {total} bytes");
    Ok(())
}

fn read_u16(data: &[u8], offset: usize, what: &str) -> Result<u16, String> {
    let bytes = data
        .get(offset..offset + 2)
        .ok_or_else(|| format!("truncated {what} at offset {offset}"))?;
    Ok(u16::from_le_bytes([bytes[0], bytes[1]]))
}

fn read_u32(data: &[u8], offset: usize, what: &str) -> Result<u32, String> {
    let bytes = data
        .get(offset..offset + 4)
        .ok_or_else(|| format!("truncated {what} at offset {offset}"))?;
    Ok(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

/// Resolve an absolute path even when the final components do not yet exist.
/// Existing prefixes are canonicalized so symlink redirection is respected.
fn resolve_non_strict(path: &Path) -> Result<PathBuf, String> {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|e| format!("get current directory: {e}"))?
            .join(path)
    };
    let absolute = lexical_clean(&absolute);

    let mut existing = absolute.clone();
    let mut missing = Vec::<OsString>::new();
    loop {
        match fs::canonicalize(&existing) {
            Ok(mut resolved) => {
                for part in missing.into_iter().rev() {
                    resolved.push(part);
                }
                return Ok(resolved);
            }
            Err(_) => {
                let name = match existing.file_name() {
                    Some(name) => name.to_os_string(),
                    None => return Ok(absolute),
                };
                missing.push(name);
                if !existing.pop() {
                    return Ok(absolute);
                }
            }
        }
    }
}

fn lexical_clean(path: &Path) -> PathBuf {
    let mut cleaned = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                cleaned.pop();
            }
            _ => cleaned.push(component.as_os_str()),
        }
    }
    cleaned
}

fn path_is_relative_to(path: &Path, root: &Path) -> bool {
    let mut path_components = path.components();
    for root_component in root.components() {
        match path_components.next() {
            Some(path_component)
                if os_string_eq_ignore_case(
                    path_component.as_os_str(),
                    root_component.as_os_str(),
                ) => {}
            _ => return false,
        }
    }
    true
}

fn os_string_eq_ignore_case(left: &std::ffi::OsStr, right: &std::ffi::OsStr) -> bool {
    left.to_string_lossy().to_lowercase() == right.to_string_lossy().to_lowercase()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_system_does_not_create_or_replace_guest() {
        let root = std::env::temp_dir().join(format!("n67-base-test-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let bin = root.join("系统.BIN");
        let guest = root.join("guest");
        fs::write(&bin, b"`ZZ~truncated").unwrap();
        assert!(install_system(&bin, &guest, None).unwrap_err().contains("完整系统"));
        assert!(!guest.exists());
        assert_eq!(fs::read_dir(&root).unwrap().count(), 1);
        fs::create_dir(&guest).unwrap();
        fs::write(guest.join("keep"), b"original").unwrap();
        assert!(install_system(&bin, &guest, None).is_err());
        assert_eq!(fs::read(guest.join("keep")).unwrap(), b"original");
        fs::remove_dir_all(root).unwrap();
    }
}

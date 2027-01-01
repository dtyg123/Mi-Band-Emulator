use serde_json::Value;
use std::fs::File;
use std::io::{self, Cursor, Read};
use std::path::Path;
use std::sync::Arc;
use zip::ZipArchive;

pub const MAX_BYTES: usize = 8 * 1024 * 1024;
const MAX_ENTRIES: usize = 4096;
const MAX_EXPANDED: u64 = 32 * 1024 * 1024;
const MAX_MANIFEST: u64 = 256 * 1024;
const WATCH_MAGIC: &[u8] = &[0x5a, 0xa5, 0x34, 0x12];
const WATCH_HEADER: usize = 2048;
const RPK_FOOTER: &[u8] = b"RPK Sig Block 42";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PackageKind {
    QuickApp,
    Watchface,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Package {
    pub kind: PackageKind,
    pub id: String,
    pub name: String,
    pub version: String,
    pub version_code: u32,
    pub bytes: Arc<[u8]>,
}

impl Package {
    pub fn read(path: &Path) -> Result<Self, String> {
        let file = File::open(path).map_err(|_| "无法打开安装包")?;
        let mut bytes = Vec::new();
        file.take(MAX_BYTES as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| "读取安装包失败")?;
        let package = Self::parse(bytes)?;
        package.validate_for_install()?;
        Ok(package)
    }

    /// 仅预检安装包结构，签名真实性仍由固件验证。
    pub fn validate_for_install(&self) -> Result<(), String> {
        let bytes = self.bytes.as_ref();
        if bytes.is_empty() || bytes.len() > MAX_BYTES {
            return Err("安装包为空或超过 8 MiB 限制".into());
        }
        match self.kind {
            PackageKind::QuickApp => {
                if !bytes.starts_with(b"PK\x03\x04") {
                    return Err("快应用压缩包文件头无效".into());
                }
                let manifest = read_manifest(bytes, true)?;
                if manifest["package"].as_str() != Some(self.id.as_str()) {
                    return Err("快应用包名与元数据不一致".into());
                }
            }
            PackageKind::Watchface => {
                if !bytes.starts_with(WATCH_MAGIC) || bytes.len() < WATCH_HEADER {
                    return Err("表盘魔数无效或文件头不完整".into());
                }
                let offset = u32::from_le_bytes(bytes[16..20].try_into().unwrap()) as usize;
                if !(WATCH_HEADER..bytes.len()).contains(&offset) {
                    return Err("表盘资源起始位置无效".into());
                }
                if watch_id(bytes)? != self.id {
                    return Err("表盘 ID 与元数据不一致".into());
                }
            }
        }
        Ok(())
    }

    pub fn parse(bytes: Vec<u8>) -> Result<Self, String> {
        if bytes.len() > MAX_BYTES {
            return Err("安装包超过 8 MiB 限制".into());
        }
        if bytes.starts_with(WATCH_MAGIC) {
            return Self::watchface(bytes);
        }
        if !bytes.starts_with(b"PK\x03\x04") {
            return Err("无法识别安装包格式".into());
        }

        let manifest = read_manifest(&bytes, false)?;
        let text = |key: &str| {
            manifest[key]
                .as_str()
                .filter(|s| !s.trim().is_empty() && !s.chars().any(char::is_control))
                .map(str::to_owned)
                .ok_or_else(|| format!("快应用清单的 {key} 字段缺失或无效"))
        };
        let id = text("package")?;
        if id.len() > 128
            || id.split('.').any(|part| {
                part.is_empty() || !part.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
            })
        {
            return Err("快应用包名过长或含有不安全字符".into());
        }
        let version_code = manifest["versionCode"]
            .as_u64()
            .and_then(|n| u32::try_from(n).ok())
            .ok_or("快应用清单的 versionCode 必须是 32 位无符号整数")?;
        Ok(Self {
            kind: PackageKind::QuickApp,
            id,
            name: text("name")?,
            version: text("versionName")?,
            version_code,
            bytes: bytes.into(),
        })
    }

    fn watchface(bytes: Vec<u8>) -> Result<Self, String> {
        let id = watch_id(&bytes)?.to_owned();
        Ok(Self {
            kind: PackageKind::Watchface,
            name: format!("表盘 {id}"),
            id,
            version: String::new(),
            version_code: 0,
            bytes: bytes.into(),
        })
    }
}

fn watch_id(bytes: &[u8]) -> Result<&str, String> {
    if bytes.len() < 64 {
        return Err("表盘文件头不完整".into());
    }
    let field = &bytes[40..61];
    let end = field
        .iter()
        .position(|&c| c == 0)
        .ok_or("表盘 ID 过长或缺少结束符")?;
    if end == 0 || !field[..end].iter().all(u8::is_ascii_digit) {
        return Err("表盘 ID 必须为 1 至 20 位数字".into());
    }
    std::str::from_utf8(&field[..end]).map_err(|_| "表盘 ID 编码无效".into())
}

fn signing_block_start(prefix: &[u8]) -> Result<usize, String> {
    let body = prefix
        .strip_suffix(RPK_FOOTER)
        .ok_or("快应用中央目录前缺少 RPK 签名块")?;
    let size = body.last_chunk::<8>().ok_or("RPK 签名块尾部不完整")?;
    let length = u64::from_le_bytes(*size);
    // 长度包含尾部 24 字节，不包含起始的 8 字节长度字段。
    if length <= 24 || length > prefix.len().saturating_sub(8) as u64 {
        return Err("RPK 签名块长度无效".into());
    }
    let start = prefix.len() - length as usize - 8;
    if &prefix[start..start + 8] != size {
        return Err("RPK 签名块首尾长度不一致".into());
    }
    Ok(start)
}

// zip 2 会按文件名合并同名条目，须以原始中央目录记录数校验唯一性。
fn directory(bytes: &[u8]) -> Result<(usize, usize), String> {
    let tail = &bytes[bytes.len().saturating_sub(22 + u16::MAX as usize)..];
    let (index, end) = tail
        .windows(22)
        .enumerate()
        .rev()
        .find(|(i, record)| {
            record.starts_with(b"PK\x05\x06")
                && i + 22 + u16::from_le_bytes([record[20], record[21]]) as usize == tail.len()
        })
        .ok_or("快应用压缩包缺少有效的目录结束记录")?;
    let count = u16::from_le_bytes([end[10], end[11]]) as usize;
    if end[4..8] != [0; 4] || end[8..10] != end[10..12] || count > MAX_ENTRIES {
        return Err("快应用压缩包分卷或条目数超限".into());
    }
    let size = u32::from_le_bytes(end[12..16].try_into().unwrap()) as usize;
    let offset = u32::from_le_bytes(end[16..20].try_into().unwrap()) as usize;
    if offset.checked_add(size) != Some(bytes.len() - tail.len() + index) {
        return Err("快应用中央目录位置或长度无效".into());
    }
    Ok((count, offset))
}

fn read_manifest(bytes: &[u8], install: bool) -> Result<Value, String> {
    let (count, offset) = directory(bytes)?;
    let data_end = if install {
        signing_block_start(&bytes[..offset])?
    } else {
        offset
    };
    let mut zip = ZipArchive::new(Cursor::new(bytes)).map_err(|_| "快应用压缩包目录损坏")?;
    if zip.len() != count {
        return Err("快应用压缩包存在重名条目或目录计数错误".into());
    }
    let mut remaining = MAX_EXPANDED;
    let mut manifest = None;
    for index in 0..count {
        let entry = zip
            .by_index(index)
            .map_err(|_| "快应用压缩包条目损坏或压缩方式不受支持")?;
        let path = entry.name();
        if entry.data_start().saturating_add(entry.compressed_size()) > data_end as u64 {
            return Err("快应用条目超出文件数据区".into());
        }
        let is_manifest = path == "manifest.json";
        let clean = path.strip_suffix('/').unwrap_or(path);
        if entry.is_symlink()
            || path.contains(['\\', ':'])
            || path.chars().any(char::is_control)
            || clean
                .split('/')
                .any(|part| part.is_empty() || part.ends_with(['.', ' ']))
            || (clean.eq_ignore_ascii_case("manifest.json") && !is_manifest)
        {
            return Err("快应用压缩包包含不安全路径或非法清单名称".into());
        }
        let size = entry.size();
        if size > remaining || (is_manifest && size > MAX_MANIFEST) {
            return Err("快应用解压总量或清单大小超限".into());
        }
        remaining -= size;
        // 多读一个字节以发现伪造的解压长度，并让读取器完成校验。
        let mut reader = entry.take(size + 1);
        let actual = if is_manifest {
            let mut data = Vec::new();
            let result = io::copy(&mut reader, &mut data);
            manifest = Some(data);
            result
        } else {
            io::copy(&mut reader, &mut io::sink())
        }
        .map_err(|_| "快应用条目解压或校验失败")?;
        if actual != size {
            return Err("快应用条目解压长度与声明不符".into());
        }
    }
    let data = manifest.ok_or("快应用根目录缺少 manifest.json")?;
    let manifest = serde_json::from_slice(&data).map_err(|_| "快应用清单格式错误")?;
    if install {
        validate_contents(&manifest, |path| {
            zip.by_name(path)
                .is_ok_and(|entry| entry.is_file() && entry.size() > 0)
        })?;
    }
    Ok(manifest)
}

fn validate_contents(
    manifest: &Value,
    mut has_file: impl FnMut(&str) -> bool,
) -> Result<(), String> {
    if !has_file("META-INF/CERT") {
        return Err("快应用缺少 META-INF/CERT 或文件为空".into());
    }
    let router = &manifest["router"];
    let entry = router["entry"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .ok_or("快应用清单缺少有效的 router.entry")?;
    if !router["pages"][entry].is_object() {
        return Err("快应用清单的 router.pages 缺少入口页面配置".into());
    }
    let icon = manifest["icon"].as_str().ok_or("快应用清单缺少图标路径")?;
    if !has_file(icon.strip_prefix('/').unwrap_or(icon)) {
        return Err("快应用图标文件缺失或为空".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use zip::{write::SimpleFileOptions, CompressionMethod, ZipWriter};

    const JSON: &str =
        r#"{"package":"com.example.app_1","name":"示例","versionName":"1.2","versionCode":42}"#;

    fn archive(files: &[(&str, &[u8])]) -> Vec<u8> {
        let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
        let options = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
        for &(path, data) in files {
            zip.start_file(path, options).unwrap();
            zip.write_all(data).unwrap();
        }
        zip.finish().unwrap().into_inner()
    }

    #[test]
    fn quick_app_metadata_and_original_bytes() {
        let bytes = archive(&[("js/main.js", b""), ("manifest.json", JSON.as_bytes())]);
        let app = Package::parse(bytes.clone()).unwrap();
        assert_eq!(app, app.clone());
        assert_eq!(app.kind, PackageKind::QuickApp);
        assert_eq!(app.id, "com.example.app_1");
        assert_eq!(app.name, "示例");
        assert_eq!(app.version, "1.2");
        assert_eq!(app.version_code, 42);
        assert_eq!(&*app.bytes, bytes.as_slice());
    }

    #[test]
    fn unsigned_app_is_recognized_but_not_installable() {
        let bytes = archive(&[("manifest.json", JSON.as_bytes()), ("app.js", b"app")]);
        let app = Package::parse(bytes).unwrap();
        assert!(app.validate_for_install().unwrap_err().contains("签名块"));
    }

    #[test]
    fn rejects_broken_signing_block_lengths() {
        assert!(signing_block_start(RPK_FOOTER).is_err());
        for size in [0u64, 24, 40, u64::MAX] {
            let mut prefix = vec![0; 32];
            prefix.extend_from_slice(&size.to_le_bytes());
            prefix.extend_from_slice(RPK_FOOTER);
            assert!(signing_block_start(&prefix).is_err());
        }
    }

    #[test]
    fn requires_certificate_icon_and_mapped_entry() {
        let mut manifest = serde_json::json!({
            "icon": "/assets/logo.png",
            "router": {"entry": "home", "pages": {"home": {"component": "index"}}}
        });
        let present = |path: &str| matches!(path, "META-INF/CERT" | "assets/logo.png");
        assert!(validate_contents(&manifest, present).is_ok());
        for missing in ["META-INF/CERT", "assets/logo.png"] {
            assert!(validate_contents(&manifest, |p| present(p) && p != missing).is_err());
        }
        for entry in ["", "other"] {
            manifest["router"]["entry"] = entry.into();
            assert!(validate_contents(&manifest, present).is_err());
        }
        manifest["router"]["entry"] = "home".into();
        manifest["router"]["pages"] = Value::Null;
        assert!(validate_contents(&manifest, present).is_err());
    }

    #[test]
    fn rejects_invalid_metadata() {
        for json in [
            "{".to_owned(),
            "{}".to_owned(),
            JSON.replace("42", "4294967296"),
            JSON.replace("42", "-1"),
            JSON.replace("示例", " "),
            JSON.replace("versionName", "other"),
            JSON.replace("app_1", &"x".repeat(129)),
            JSON.replace("app_1", "../bad"),
            JSON.replace("app_1", ".bad"),
        ] {
            assert!(Package::parse(archive(&[("manifest.json", json.as_bytes())])).is_err());
        }
    }

    #[test]
    fn requires_unique_root_manifest() {
        let json = JSON.as_bytes();
        assert!(Package::parse(archive(&[("sub/manifest.json", json)])).is_err());
        // 写入后同时修改本地文件头和中央目录，构造同名条目。
        let mut bytes = archive(&[("manifest.json", json), ("manifesz.json", json)]);
        while let Some(i) = bytes.windows(13).position(|s| s == b"manifesz.json") {
            bytes[i + 7] = b't';
        }
        assert!(Package::parse(bytes).is_err());
    }

    #[test]
    fn rejects_unsafe_paths_and_expansion() {
        for path in ["../a", "a/../b", "/a", "C:/a", "a\\b", "./manifest.json"] {
            assert!(
                Package::parse(archive(&[("manifest.json", JSON.as_bytes()), (path, b"x")]))
                    .is_err()
            );
        }
        let mut large = JSON.as_bytes().to_vec();
        large.resize(MAX_MANIFEST as usize + 1, b' ');
        assert!(Package::parse(archive(&[("manifest.json", &large)])).is_err());
        let mut bytes = archive(&[("manifest.json", JSON.as_bytes()), ("asset", b"x")]);
        let pos = bytes.windows(4).rposition(|s| s == b"PK\x01\x02").unwrap();
        bytes[pos + 24..pos + 28].copy_from_slice(&(MAX_EXPANDED as u32).to_le_bytes());
        assert!(Package::parse(bytes).is_err());
    }

    fn watch(id: &[u8]) -> Vec<u8> {
        let mut bytes = vec![0; 128];
        bytes[..4].copy_from_slice(WATCH_MAGIC);
        bytes[40..40 + id.len()].copy_from_slice(id);
        bytes
    }

    #[test]
    fn watchface_install_checks_header_resources_and_id() {
        let mut bytes = watch(b"0123");
        let mut face = Package::parse(bytes.clone()).unwrap();
        assert!(face.validate_for_install().is_err());
        bytes.resize(WATCH_HEADER + 1, 0);
        for offset in [0u32, 2047, 2049, u32::MAX] {
            bytes[16..20].copy_from_slice(&offset.to_le_bytes());
            face.bytes = bytes.clone().into();
            assert!(face.validate_for_install().is_err());
        }
        bytes[16..20].copy_from_slice(&2048u32.to_le_bytes());
        face.bytes = bytes.clone().into();
        assert!(face.validate_for_install().is_ok());
        bytes[3] ^= 1;
        face.bytes = bytes.clone().into();
        assert!(face.validate_for_install().is_err());
        bytes[3] ^= 1;
        face.bytes = bytes.into();
        face.id = "123".into();
        assert!(face.validate_for_install().is_err());
        for size in [0, MAX_BYTES + 1] {
            face.bytes = vec![0; size].into();
            assert!(face.validate_for_install().is_err());
        }
    }

    #[test]
    fn watchface_ids_preserve_leading_zeroes() {
        for id in ["0123456789", "120917345000", "12345678901234567890"] {
            let face = Package::parse(watch(id.as_bytes())).unwrap();
            assert_eq!(face.kind, PackageKind::Watchface);
            assert_eq!(face.id, id);
            assert_eq!(face.name, format!("表盘 {id}"));
        }
    }

    #[test]
    fn rejects_invalid_watchface_and_size() {
        for id in ["", "123abc", "123456789012345678901"] {
            assert!(Package::parse(watch(id.as_bytes())).is_err());
        }
        let mut bytes = watch(b"1234567890");
        assert!(Package::parse(bytes[..51].to_vec()).is_err());
        bytes[3] ^= 1;
        assert!(Package::parse(bytes).is_err());
        let mut bytes = watch(b"1234567890");
        bytes.resize(MAX_BYTES + 1, 0);
        assert!(Package::parse(bytes).is_err());
    }
}

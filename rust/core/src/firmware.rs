//! Identify the AP inside a container before selecting any board-specific hooks.
//! CRC32 here is the existing save/firmware identifier, not authentication.
use std::{fmt, ops::Range};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Board {
    N67,
    P67,
}

#[derive(Debug)]
pub struct Profile {
    pub board: Board,
    /// Stable key used by existing save directories. Never localize this field.
    pub code: &'static str,
    pub name: &'static str,
    pub version: &'static str,
    pub id: (u64, u32),
    support: Support,
    pub(crate) base: u64,
    pub(crate) timer_step: u32,
    pub(crate) nand_id: u8,
    pub(crate) blocks: Range<u64>,
    pub(crate) snapshot_tag: u8,
    pub(crate) romfs: Option<(u64, u32)>,
    marker: &'static [u8],
}

pub static N67: Profile = Profile {
    board: Board::N67,
    code: "N67CN",
    name: "小米手环 9 Pro",
    version: "3.1.175",
    id: (7_774_696, 0x32f59155),
    support: Support::Full,
    base: 0x0c08_0000,
    timer_step: 32,
    nand_id: 0x82,
    blocks: 900..2048,
    snapshot_tag: 0,
    romfs: None,
    marker: b"miwear.watch.n67cn",
};

pub static P67: Profile = Profile {
    board: Board::P67,
    code: "P67CN",
    name: "小米手环 10 Pro",
    version: "3.101.042",
    id: (13_795_552, 0x66d8ba35),
    support: Support::Full,
    base: 0x0c0c_0000,
    timer_step: 1,
    nand_id: 0x85,
    blocks: 1600..4096,
    snapshot_tag: 1,
    romfs: Some((171_755_520, 0xab32fa8b)),
    marker: b"miwear.watch.p67cn",
};

pub const PROFILES: &[&Profile] = &[&N67, &P67];

impl Profile {
    pub fn reference(&'static self) -> Firmware {
        Firmware {
            profile: self,
            id: self.id,
            version: self.version.into(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Support {
    Full,
    Compatible,
}

impl Support {
    pub fn label(self) -> &'static str {
        match self {
            Self::Full => "完整支持",
            Self::Compatible => "兼容模式",
        }
    }
}

#[derive(Clone, Debug)]
pub struct Firmware {
    pub profile: &'static Profile,
    pub id: (u64, u32),
    pub version: String,
}

impl Firmware {
    pub fn support(&self) -> Support {
        if self.id == self.profile.id {
            self.profile.support
        } else {
            Support::Compatible
        }
    }

    pub fn full_support(&self) -> bool {
        self.support() == Support::Full
    }
}

impl fmt::Display for Firmware {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} · {} {} · {}",
            self.profile.name,
            self.profile.code,
            self.version,
            self.support().label()
        )
    }
}

pub fn fingerprint(ap: &[u8]) -> (u64, u32) {
    (ap.len() as u64, crc32fast::hash(ap))
}

fn version(ap: &[u8]) -> Option<&str> {
    let field = ap.get(0x810..0x830)?;
    let text = std::str::from_utf8(&field[..field.iter().position(|&b| b == 0)?]).ok()?;
    let mut parts = text.split('.');
    for _ in 0..3 {
        let part = parts.next()?;
        if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
    }
    parts.next().is_none().then_some(text)
}

/// Exact APs take the fast path. Product strings can also occur in a list of
/// supported devices, so a marker alone must never select a board or its hooks.
pub fn identify(ap: &[u8]) -> Result<Firmware, String> {
    identify_with_layout(ap, false)
}

pub(crate) fn identify_with_layout(ap: &[u8], skip_layout: bool) -> Result<Firmware, String> {
    let entry = ap
        .get(100..104)
        .ok_or("无法识别手环固件：AP 文件头不完整")?;
    let id = fingerprint(ap);
    let matches_entry = |p: &Profile| entry == (p.base as u32 + 21).to_le_bytes();
    if let Some(&profile) = PROFILES.iter().find(|p| p.id == id && matches_entry(p)) {
        return Ok(profile.reference());
    }

    // A truncated N67 can still contain all the hook sites. Check the declared
    // AP length when its Vela metadata header is present.
    if matches_entry(&N67) && ap.get(0x800..0x804) == Some(&[0xad, 0xde, 0xad, 0xde]) {
        let length = ap.get(0x808..0x80c).ok_or("小米手环 9 Pro 固件头不完整")?;
        if u32::from_le_bytes(length.try_into().unwrap()) as usize > ap.len() {
            return Err("小米手环 9 Pro 固件不完整：AP 短于声明长度".into());
        }
    }
    // Preserve layout-compatible N67 builds, including builds without a product string.
    if matches_entry(&N67) && crate::import::matches_n67_layout(ap) {
        return Ok(Firmware {
            profile: &N67,
            id,
            version: version(ap).unwrap_or("版本未知").into(),
        });
    }
    if let Some(version) = version(ap) {
        for &profile in PROFILES {
            if !matches_entry(profile)
                || !ap
                    .windows(profile.marker.len())
                    .any(|w| w == profile.marker)
            {
                continue;
            }
            if skip_layout && profile.board == Board::N67 {
                return Ok(Firmware {
                    profile,
                    id,
                    version: version.into(),
                });
            }
            return Err(format!(
                "识别到 {}（{} {version}），固件布局不匹配或文件损坏，请使用 {} 原版固件",
                profile.name, profile.code, profile.version
            ));
        }
    }
    Err("无法识别手环型号，请检查 AP 是否完整或使用已适配的系统包".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(profile: &Profile) -> Vec<u8> {
        let mut ap = vec![0; 0x840];
        ap[100..104].copy_from_slice(&(profile.base as u32 + 21).to_le_bytes());
        ap[0x810..0x815].copy_from_slice(b"4.1.2");
        ap.extend_from_slice(profile.marker);
        ap
    }

    #[test]
    fn known_models_report_unsupported_versions_without_enabling_hooks() {
        for &p in PROFILES {
            let ap = sample(p);
            let error = identify(&ap).unwrap_err();
            assert!(error.contains(p.name) && error.contains(p.code) && error.contains("4.1.2"));
            assert!(identify(&ap[..103]).is_err());
            assert!(identify(&ap[..0x840]).unwrap_err().contains("无法识别"));
        }
        assert!(identify_with_layout(&sample(&P67), true).is_err());
        assert_eq!(
            identify_with_layout(&sample(&N67), true).unwrap().support(),
            Support::Compatible
        );
    }

    #[test]
    fn malformed_versions_and_conflicting_markers_are_not_a_model_match() {
        let mut ap = sample(&P67);
        ap[100..104].copy_from_slice(&(N67.base as u32 + 21).to_le_bytes());
        assert!(identify_with_layout(&ap, true).is_err());
        ap.extend_from_slice(N67.marker);
        for bad in [b"4..12", b"4.1.x", b"4.1.\n"] {
            ap[0x810..0x815].copy_from_slice(bad);
            assert!(identify_with_layout(&ap, true).is_err());
        }
    }

    #[test]
    fn truncated_n67_does_not_enter_compatibility_mode() {
        let mut ap = sample(&N67);
        ap[0x800..0x804].copy_from_slice(&[0xad, 0xde, 0xad, 0xde]);
        ap[0x808..0x80c].copy_from_slice(&(N67.id.0 as u32).to_le_bytes());
        assert!(identify_with_layout(&ap, true)
            .unwrap_err()
            .contains("不完整"));
    }

    #[test]
    fn reference_profiles_keep_distinct_save_keys_and_capabilities() {
        let mut fw = N67.reference();
        assert_eq!(fw.support(), Support::Full);
        assert_eq!(P67.reference().support(), Support::Full);
        fw.id.1 ^= 1;
        assert_eq!(fw.support(), Support::Compatible);
        for (i, profile) in PROFILES.iter().enumerate() {
            assert!(profile.reference().to_string().contains(profile.name));
            for other in &PROFILES[..i] {
                assert_ne!(profile.snapshot_tag, other.snapshot_tag);
                assert_ne!(profile.code, other.code);
                assert_ne!(profile.id, other.id);
            }
        }
    }
}

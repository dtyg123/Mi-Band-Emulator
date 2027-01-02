use super::{Device, Index, Preview, Store};
use n67_core::firmware::{N67, P67};
use std::fs;

fn preview() -> Preview {
    let firmware = N67.reference();
    let device = Device::new("a".repeat(32), "测试机 A".into(), &P67.reference(), true);
    Preview {
        source: "original.bin".into(),
        bytes: firmware.id.0,
        firmware,
        devices: vec![device],
        repair: false,
    }
}

impl Preview {
    pub(crate) fn for_test(duplicate: bool) -> Self {
        let mut p = preview();
        if duplicate {
            p.devices.push(Device::new(
                "b".repeat(32),
                "日常".into(),
                &p.firmware,
                false,
            ));
        }
        p
    }
}

#[test]
fn name_preview_trims_input_and_rejects_duplicates() {
    let mut p = preview();
    assert_eq!(p.default_name(), "小米手环 9 Pro (3.1.175)");
    assert_eq!(p.name("  ").unwrap(), p.default_name());
    assert_eq!(p.name("  日常  ").unwrap(), "日常");
    assert!(p.name(" 测试机 a ").is_err());
    p.devices[0].name = p.default_name();
    assert!(p.name("").is_err());
}

#[test]
fn name_limit_counts_characters_and_rejects_invalid_names() {
    let p = preview();
    assert!(p.name(&"环".repeat(40)).is_ok());
    assert!(p.name(&"环".repeat(41)).is_err());
    for name in [
        ".", "..", "a\nb", "a/b", "a\\b", "a:b", "a*b", "a?b", "a\"b", "a<b", "a>b", "a|b",
    ] {
        assert!(p.name(name).is_err(), "{name:?}");
    }
}

#[test]
fn duplicate_detection_uses_firmware_identity_across_file_names() {
    let mut p = preview();
    assert!(p.existing().is_none());
    let device = Device::new("b".repeat(32), "日常".into(), &p.firmware, false);
    p.devices.push(device.clone());
    assert_eq!(p.existing(), Some(&device));
    p.source = "renamed.bin".into();
    assert_eq!(p.existing(), Some(&device));
    p.firmware.id.1 ^= 1;
    assert_eq!(p.existing(), Some(&device));
    assert!(!device.matches(&p.firmware));
    p.firmware.version = "3.1.176".into();
    assert!(p.existing().is_none());
}

#[test]
fn rejects_corrupt_json_and_invalid_device_ids() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store(dir.path().to_owned());
    let path = dir.path().join("devices.json");
    fs::write(&path, b"{").unwrap();
    assert!(store.read().is_err());
    for id in [
        String::new(),
        "a".repeat(31),
        "g".repeat(32),
        "a".repeat(33),
    ] {
        let device = Device::new(id.clone(), "日常".into(), &N67.reference(), false);
        let index = Index {
            devices: vec![device],
            last: None,
        };
        fs::write(&path, serde_json::to_vec(&index).unwrap()).unwrap();
        assert!(store.read().is_err(), "{id:?}");
    }
}

#[test]
fn index_round_trips_devices_and_replaces_last_selection() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store(dir.path().join("firmwares"));
    let mut index = store.read().unwrap();
    assert!(index.devices.is_empty() && index.last.is_none());
    let _guard = store.lock().unwrap();
    index.devices = preview().devices;
    index.last = Some(index.devices[0].id.clone());
    store.save(&index).unwrap();
    let reopened = Store(dir.path().join("firmwares"));
    let saved = reopened.read().unwrap();
    assert_eq!(saved.devices, index.devices);
    assert_eq!(saved.last, index.last);
    index.last = None;
    store.save(&index).unwrap();
    let saved = reopened.read().unwrap();
    assert_eq!(saved.devices, index.devices);
    assert!(saved.last.is_none());
}

#[test]
fn second_writer_can_lock_only_after_first_releases() {
    let dir = tempfile::tempdir().unwrap();
    let first = Store(dir.path().join("firmwares"));
    let second = Store(dir.path().join("firmwares"));
    let guard = first.lock().unwrap();
    assert!(second.lock().is_err());
    drop(guard);
    assert!(second.lock().is_ok());
}

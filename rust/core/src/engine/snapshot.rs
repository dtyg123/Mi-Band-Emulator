//! Cold-boot persistence. NOR comes from the imported firmware; neither its
//! executable mappings nor any live CPU, RAM or peripheral state belong here.
//! V1 is little-endian: header, sorted NAND records, CRC32 of all preceding
//! bytes, then EOF. CRC detects corruption; it does not authenticate a file.
use super::{companion::Bridge, p67, CompanionLink, Engine, PAGE};
use crc32fast::Hasher;
use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::ops::Range;
use std::time::{SystemTime, UNIX_EPOCH};

type Pages = HashMap<u64, Vec<u8>>;
type FirmwareId = (u64, u32);
const MAGIC: &[u8; 8] = b"N67SNAP\0";
const VERSION: u16 = 1;
const CHUNK: usize = 64;
const _: () = assert!(PAGE == 32 * CHUNK);

#[derive(Clone, Debug, Default, PartialEq)]
pub struct DeviceState {
    pub link: CompanionLink,
    pub steps: Option<u32>,
    pub goal: Option<u16>,
    pub battery: Option<u8>,
    /// Current custom Unix seconds, or None when following the host.
    pub time: Option<i64>,
}

impl DeviceState {
    fn validate(&self, is_p67: bool) -> Result<(), String> {
        if (is_p67 && self.link != CompanionLink::Unpaired)
            || (self.link == CompanionLink::Unpaired
                && (self.steps.is_some() || self.goal.is_some()))
            || self.goal.is_some_and(|v| !(1000..=20000).contains(&v))
            || self.battery.is_some_and(|v| v > 100)
        {
            return Err("invalid snapshot device settings".into());
        }
        Ok(())
    }
}

fn wall_seconds() -> Result<u64, String> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .map_err(|_| "snapshot clock precedes Unix epoch".into())
}

// Same block limits as modify_page_hook, converted to absolute page numbers.
fn writable(is_p67: bool) -> Range<u64> {
    if is_p67 {
        1600 * 64..4096 * 64
    } else {
        900 * 64..2048 * 64
    }
}

impl Engine {
    pub fn device_state(&self) -> DeviceState {
        let s = &self.state;
        DeviceState {
            link: s.companion.link,
            steps: s.companion.steps,
            goal: s.companion.goal,
            battery: s.battery_custom_percent,
            time: s
                .custom_time
                .map(|(t, anchor)| t.saturating_add(anchor.elapsed().as_secs() as i64)),
        }
    }

    pub fn save_snapshot(&self, out: &mut impl Write) -> Result<(), String> {
        let s = &self.state;
        // A new slot may be seeded before boot. Once execution starts, avoid
        // persisting a partially installed package or a failed boot.
        if s.error.is_some() || ((s.booted || s.steps != 0) && !self.storage_ready()) {
            return Err("storage is not ready for a snapshot".into());
        }
        encode(
            out,
            s.firmware_id,
            s.base == p67::BASE,
            &self.device_state(),
            wall_seconds()?,
            &s.data_pages,
        )
    }

    pub fn load_snapshot(&mut self, input: &mut impl Read) -> Result<DeviceState, String> {
        let s = &mut self.state;
        // step() is also public and can execute guest code without boot().
        if s.booted || s.steps != 0 || s.error.is_some() {
            return Err("snapshot must be loaded before boot".into());
        }
        let device = restore_pages(
            input,
            s.firmware_id,
            s.base == p67::BASE,
            &mut s.data_pages,
            wall_seconds,
        )?;
        // Discard any pre-boot request from a previous slot. The companion
        // replays pairing only when the guest actually opens the wizard.
        s.setup_request = None;
        s.companion = Bridge::restored(device.link, device.steps, device.goal);
        self.set_battery_bridge(device.battery);
        self.set_time_bridge(device.time);
        Ok(device)
    }
}

fn restore_pages(
    input: &mut impl Read,
    id: FirmwareId,
    is_p67: bool,
    target: &mut Pages,
    clock: impl FnOnce() -> Result<u64, String>,
) -> Result<DeviceState, String> {
    // Replace, never merge: erased N67 seed pages must not reappear. Defer
    // publication until even EOF and elapsed-time checks have succeeded.
    let (device, pages) = decode(input, id, is_p67, clock)?;
    *target = pages;
    Ok(device)
}

fn io_error(e: io::Error) -> String {
    format!("snapshot I/O: {e}")
}

fn encode(
    out: &mut impl Write,
    id: FirmwareId,
    is_p67: bool,
    d: &DeviceState,
    now: u64,
    pages: &Pages,
) -> Result<(), String> {
    d.validate(is_p67)?;
    if now > i64::MAX as u64 {
        return Err("invalid snapshot timestamp".into());
    }
    let range = writable(is_p67);
    if pages
        .iter()
        .any(|(n, data)| !range.contains(n) || data.len() != PAGE)
    {
        return Err("invalid snapshot NAND page".into());
    }
    let mut crc = Hasher::new();
    let mut put = |bytes: &[u8]| {
        out.write_all(bytes).map_err(io_error)?;
        crc.update(bytes);
        Ok::<_, String>(())
    };
    put(MAGIC)?;
    put(&VERSION.to_le_bytes())?;
    put(&id.0.to_le_bytes())?;
    put(&id.1.to_le_bytes())?;
    let link = match d.link {
        CompanionLink::Unpaired => 0,
        CompanionLink::Connected => 1,
        CompanionLink::Offline => 2,
    };
    let flags = u8::from(d.steps.is_some()) | (u8::from(d.time.is_some()) << 1);
    put(&[u8::from(is_p67), link, flags, d.battery.unwrap_or(255)])?;
    put(&d.steps.unwrap_or_default().to_le_bytes())?;
    put(&d.goal.unwrap_or_default().to_le_bytes())?;
    put(&d.time.unwrap_or_default().to_le_bytes())?;
    put(&now.to_le_bytes())?;
    put(&(pages.len() as u32).to_le_bytes())?;

    // A bitmap skips erased chunks, including padding before the spare area.
    // An explicit all-FF page still has a record (it masks the base image).
    let mut keys: Vec<_> = pages.keys().copied().collect();
    keys.sort_unstable();
    let mut record = [0u8; 8 + PAGE];
    for key in keys {
        let mut mask = 0u32;
        let mut end = 8;
        for (i, chunk) in pages[&key].chunks_exact(CHUNK).enumerate() {
            if chunk != [0xff; CHUNK] {
                mask |= 1 << i;
                record[end..end + CHUNK].copy_from_slice(chunk);
                end += CHUNK;
            }
        }
        record[..4].copy_from_slice(&(key as u32).to_le_bytes());
        record[4..8].copy_from_slice(&mask.to_le_bytes());
        put(&record[..end])?;
    }
    out.write_all(&crc.finalize().to_le_bytes())
        .and_then(|()| out.flush())
        .map_err(io_error)
}

struct Reader<R> {
    input: R,
    crc: Hasher,
}

impl<R: Read> Reader<R> {
    fn take<const N: usize>(&mut self) -> Result<[u8; N], String> {
        let mut bytes = [0; N];
        self.input.read_exact(&mut bytes).map_err(io_error)?;
        self.crc.update(&bytes);
        Ok(bytes)
    }
}

fn decode(
    input: &mut impl Read,
    id: FirmwareId,
    is_p67: bool,
    now: impl FnOnce() -> Result<u64, String>,
) -> Result<(DeviceState, Pages), String> {
    let mut r = Reader {
        input: io::BufReader::new(input),
        crc: Hasher::new(),
    };
    if &r.take::<8>()? != MAGIC || u16::from_le_bytes(r.take()?) != VERSION {
        return Err("unknown snapshot format or version".into());
    }
    let saved_id = (u64::from_le_bytes(r.take()?), u32::from_le_bytes(r.take()?));
    let [model, link, flags, battery] = r.take::<4>()?;
    if saved_id != id || model != u8::from(is_p67) {
        return Err("snapshot firmware mismatch".into());
    }
    let steps = u32::from_le_bytes(r.take()?);
    let goal = u16::from_le_bytes(r.take()?);
    let time = i64::from_le_bytes(r.take()?);
    let saved_at = u64::from_le_bytes(r.take()?);
    if flags & !3 != 0
        || (flags & 1 == 0 && steps != 0)
        || (flags & 2 == 0 && time != 0)
        || saved_at > i64::MAX as u64
    {
        return Err("invalid snapshot header".into());
    }
    let mut device = DeviceState {
        link: match link {
            0 => CompanionLink::Unpaired,
            1 => CompanionLink::Connected,
            2 => CompanionLink::Offline,
            _ => return Err("invalid snapshot link".into()),
        },
        steps: (flags & 1 != 0).then_some(steps),
        goal: (goal != 0).then_some(goal),
        battery: (battery != 255).then_some(battery),
        time: (flags & 2 != 0).then_some(time),
    };
    device.validate(is_p67)?;
    let count = u32::from_le_bytes(r.take()?);
    let range = writable(is_p67);
    if u64::from(count) > range.end - range.start {
        return Err("too many snapshot NAND pages".into());
    }
    let mut pages = Pages::new();
    let mut next = range.start;
    for remaining in (0..u64::from(count)).rev() {
        let key = u64::from(u32::from_le_bytes(r.take()?));
        if key < next || key >= range.end - remaining {
            return Err("out-of-range or unordered snapshot NAND page".into());
        }
        next = key + 1;
        let mask = u32::from_le_bytes(r.take()?);
        // Even empty masks expand to full pages. Allocate incrementally so
        // a truncated stream can't force allocation of the entire partition.
        pages
            .try_reserve(1)
            .map_err(|_| "snapshot page table allocation failed")?;
        let mut page = Vec::new();
        page.try_reserve_exact(PAGE)
            .map_err(|_| "snapshot page allocation failed")?;
        page.resize(PAGE, 0xff);
        if mask == u32::MAX {
            r.input.read_exact(&mut page).map_err(io_error)?;
            r.crc.update(&page);
        } else {
            for (i, chunk) in page.chunks_exact_mut(CHUNK).enumerate() {
                if mask & (1 << i) != 0 {
                    chunk.copy_from_slice(&r.take::<CHUNK>()?);
                }
            }
        }
        pages.insert(key, page);
    }
    let mut checksum = [0; 4];
    r.input.read_exact(&mut checksum).map_err(io_error)?;
    if r.crc.finalize() != u32::from_le_bytes(checksum) {
        return Err("snapshot checksum mismatch".into());
    }
    if r.input.read(&mut [0]).map_err(io_error)? != 0 {
        return Err("trailing snapshot data".into());
    }
    if let Some(t) = &mut device.time {
        let elapsed =
            i64::try_from(now()?.saturating_sub(saved_at)).map_err(|_| "invalid elapsed time")?;
        *t = t.checked_add(elapsed).ok_or("snapshot time overflow")?;
    }
    Ok((device, pages))
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: FirmwareId = (7_774_696, 0x32f59155);

    fn save(p67: bool, state: &DeviceState, pages: &Pages) -> Vec<u8> {
        let mut bytes = Vec::new();
        encode(&mut bytes, ID, p67, state, 100, pages).unwrap();
        bytes
    }

    #[test]
    fn offline_goal_and_sparse_pages_survive_cold_boot() {
        let mut state = DeviceState {
            link: CompanionLink::Offline,
            steps: Some(0),
            goal: Some(20000),
            battery: Some(0),
            time: Some(-10),
        };
        let mut pages = Pages::new();
        let mut data = vec![0xff; PAGE];
        data[0] = 1;
        data[PAGE - 1] = 2;
        pages.insert(900 * 64 + 1, data);
        pages.insert(2048 * 64 - 1, vec![0xff; PAGE]);
        let bytes = save(false, &state, &pages);
        assert!(bytes.len() < 256);
        let (restored, loaded) = decode(&mut &bytes[..], ID, false, || Ok(125)).unwrap();
        state.time = Some(15);
        assert_eq!(restored, state);
        assert_eq!(loaded, pages);
        assert!(!loaded.contains_key(&(900 * 64)));
        assert_eq!(
            decode(&mut &bytes[..], ID, false, || Ok(80)).unwrap().0.time,
            Some(-10)
        );
    }

    #[test]
    fn both_models_enforce_page_limits_and_preserve_system_defaults() {
        let d = DeviceState::default();
        for (p67, first, end) in [(false, 900 * 64, 2048 * 64), (true, 1600 * 64, 4096 * 64)] {
            let pages = Pages::from([(first, vec![0; PAGE]), (end - 1, vec![42; PAGE])]);
            let bytes = save(p67, &d, &pages);
            assert_eq!(
                decode(&mut &bytes[..], ID, p67, || Ok(500)).unwrap(),
                (d.clone(), pages)
            );
            assert!(decode(&mut &bytes[..], ID, !p67, || Ok(500)).is_err());
            for (key, len) in [(first - 1, PAGE), (end, PAGE), (first, PAGE - 1)] {
                let invalid = Pages::from([(key, vec![0; len])]);
                assert!(encode(&mut Vec::new(), ID, p67, &d, 100, &invalid).is_err());
            }
        }
    }

    #[test]
    fn erased_blocks_replace_seed_pages_and_keep_explicit_ff_pages() {
        for (p67, block) in [(false, 900), (true, 1600)] {
            let first = block * 64;
            let mut target = Pages::from([(first, vec![0x42; PAGE])]);
            let mut saved = target.clone();
            super::super::erase_nand_overlays(&mut saved, block);
            saved.insert(first + 64, vec![0xff; PAGE]);
            let bytes = save(p67, &DeviceState::default(), &saved);
            restore_pages(&mut &bytes[..], ID, p67, &mut target, || unreachable!()).unwrap();
            assert_eq!(target, saved);
            assert!(!target.contains_key(&first));

            let empty = save(p67, &DeviceState::default(), &Pages::new());
            restore_pages(&mut &empty[..], ID, p67, &mut target, || unreachable!()).unwrap();
            assert!(target.is_empty());
        }
    }

    #[test]
    fn late_errors_preserve_previous_pages_and_allow_retry() {
        let original = Pages::from([(57600, vec![7; PAGE])]);
        let mut target = original.clone();
        let state = DeviceState {
            time: Some(i64::MAX),
            ..DeviceState::default()
        };
        let replacement = Pages::from([(57601, vec![1; PAGE])]);
        let bytes = save(false, &state, &replacement);
        let mut damaged = bytes.clone();
        damaged[60] ^= 1;
        let mut extra = bytes.clone();
        extra.push(1);
        for bad in [&damaged[..], &extra[..], &bytes[..bytes.len() - 5]] {
            assert!(restore_pages(&mut &bad[..], ID, false, &mut target, || Ok(100)).is_err());
            assert_eq!(target, original);
        }
        assert!(restore_pages(&mut &bytes[..], ID, false, &mut target, || Ok(101)).is_err());
        assert_eq!(target, original);
        let clock_error = || Err("clock".into());
        assert!(restore_pages(&mut &bytes[..], ID, false, &mut target, clock_error).is_err());
        assert_eq!(target, original);
        let restored = restore_pages(&mut &bytes[..], ID, false, &mut target, || Ok(100)).unwrap();
        assert_eq!(restored, state);
        assert_eq!(target, replacement);
    }

    #[test]
    fn buffered_write_failure_is_reported() {
        struct FailedFlush;
        impl Write for FailedFlush {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                Ok(bytes.len())
            }

            fn flush(&mut self) -> io::Result<()> {
                Err(io::Error::other("flush failed"))
            }
        }
        let result = encode(
            &mut FailedFlush,
            ID,
            false,
            &DeviceState::default(),
            100,
            &Pages::new(),
        );
        assert!(result.unwrap_err().contains("flush failed"));
    }

    #[test]
    fn invalid_settings_fail_before_writing() {
        let mut bytes = Vec::new();
        let pages = Pages::new();
        let d = DeviceState::default();
        assert!(encode(&mut bytes, ID, false, &d, u64::MAX, &pages).is_err());
        let mut d = DeviceState { steps: Some(0), ..d };
        assert!(encode(&mut bytes, ID, false, &d, 100, &pages).is_err());
        d.link = CompanionLink::Connected;
        assert!(encode(&mut bytes, ID, true, &d, 100, &pages).is_err());
        for goal in [0, 999, 20001] {
            d.goal = Some(goal);
            assert!(encode(&mut bytes, ID, false, &d, 100, &pages).is_err());
        }
        assert!(bytes.is_empty());
    }

    #[test]
    fn rejects_damage_wrong_firmware_and_trailing_bytes() {
        let bytes = save(false, &DeviceState::default(), &Pages::new());
        for len in 0..bytes.len() {
            assert!(decode(&mut &bytes[..len], ID, false, || Ok(100)).is_err());
        }
        for id in [(ID.0 + 1, ID.1), (ID.0, ID.1 ^ 1)] {
            assert!(decode(&mut &bytes[..], id, false, || Ok(100)).is_err());
        }
        let mut damaged = bytes.clone();
        damaged[40] ^= 1; // valid timestamp, wrong CRC
        assert!(decode(&mut &damaged[..], ID, false, || Ok(100)).is_err());
        let mut extra = bytes;
        extra.push(0);
        assert!(decode(&mut &extra[..], ID, false, || Ok(100)).is_err());
    }

    #[test]
    fn valid_checksum_cannot_bypass_format_and_range_checks() {
        let pages = Pages::from([(57600, vec![0xff; PAGE]), (57601, vec![0xff; PAGE])]);
        let bytes = save(false, &DeviceState::default(), &pages);
        for (offset, value) in [
            (8, 2u32 | (ID.0 as u32) << 16), // version, retaining low AP length bytes
            (22, u32::from_le_bytes([0, 0, 0, 101])), // battery
            (48, u32::MAX),                  // count
            (48, (2048 - 900) * 64 + 1),    // one page beyond capacity
            (52, 2048 * 64 - 1),            // no room for second record
            (52, 57599),                     // system page
            (60, 57600),                     // duplicate
            (60, 2048 * 64),                 // past end
        ] {
            let mut bad = bytes.clone();
            bad[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
            let n = bad.len() - 4;
            let crc = crc32fast::hash(&bad[..n]);
            bad[n..].copy_from_slice(&crc.to_le_bytes());
            assert!(decode(&mut &bad[..], ID, false, || Ok(100)).is_err());
        }
    }
}

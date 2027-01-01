//! Windows, N67CN 3.1.175 only. The firmware still builds and draws its own UI.
use super::{add_code, reg, track_fb_writes, CompanionLink, Engine, EngineState, UcHandle};
use std::ffi::c_void;
use std::time::{Duration, Instant};

const STARTUP_TIMER_SLOT: usize = 0x000c_e5d4;
const STARTUP_CALLBACK: u32 = 0x0c2d_ad81;
const CLEAR_BSS: u64 = 0x0c08_0a16;
const CLEAR_HEAP: u64 = 0x0c08_0a2c;

impl Engine {
    pub(super) fn resume_before_slice(&mut self, start: Instant) {
        let ud = (&mut *self.state as *mut EngineState).cast();
        // LCD transfers still commit whole frames. Per-store tracking is for
        // the idle-buffer fallback; enable it before normal interaction, or
        // immediately if this boot did not restore a paired device.
        if self.state.companion.link == CompanionLink::Unpaired
            || self.install_ready()
            || start.elapsed() >= Duration::from_secs(12)
        {
            self.state.resume_start = None;
            track_fb_writes(&mut self.unicorn, ud);
            return;
        }
        if self.state.steps == 0 {
            add_code(&mut self.unicorn, clear_psram, ud, CLEAR_BSS);
            add_code(&mut self.unicorn, clear_psram, ud, CLEAR_HEAP);
        }
        // Leaving the startup page before the link and activity topics are
        // consumed sends a paired save back to the setup wizard.
        if self.state.lcd.started && self.companion_applied() {
            let slot = &self.state.ram[STARTUP_TIMER_SLOT..STARTUP_TIMER_SLOT + 4];
            let ptr = u32::from_le_bytes(slot.try_into().unwrap());
            expedite_startup_timer(&mut self.state.psram, ptr);
        }
    }
}

// Only shorten the startup icon's live, single-shot LVGL timer. Keep its
// last_run, callback and repeat count intact; LVGL dispatches and frees it.
fn expedite_startup_timer(psram: &mut [u8], ptr: u32) {
    let Some(offset) = ptr.checked_sub(0x3c00_0000) else {
        return;
    };
    let Some(timer) = psram
        .get_mut(offset as usize..)
        .and_then(|tail| tail.get_mut(..21))
    else {
        return;
    };
    if ptr & 3 == 0
        && timer[..4] == 800u32.to_le_bytes()
        && timer[8..12] == STARTUP_CALLBACK.to_le_bytes()
        && timer[16..20] == 1u32.to_le_bytes()
        && timer[20] & 1 == 0
    {
        timer[..4].copy_from_slice(&1u32.to_le_bytes());
    }
}

// The two reset loops store zero words into PSRAM. Execute the same stores
// in bulk, leaving the final CMP, its flags and the branch to the guest.
fn clear_range(pc: u64, start: u64, end: u64, value: u64) -> Option<std::ops::Range<usize>> {
    match (pc, start, end, value) {
        (CLEAR_BSS, 0x3c02_bc40, 0x3ce5_e080, 0) => Some(0x02_bc40..0xe5_e080),
        (CLEAR_HEAP, 0x38e5_e080, 0x38f5_e080, 0) => Some(0xe5_e080..0xf5_e080),
        _ => None,
    }
}

unsafe extern "C" fn clear_psram(_: UcHandle, pc: u64, _: u32, data: *mut c_void) {
    let s = &mut *data.cast::<EngineState>();
    let end = s.ops.reg_read(reg::R2);
    if let Some(range) = clear_range(pc, s.ops.reg_read(reg::R3), end, s.ops.reg_read(reg::R1)) {
        if let Some(bytes) = s.psram.get_mut(range) {
            bytes.fill(0);
            s.ops.reg_write(reg::R3, end);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_active_startup_timer_changes_and_only_once() {
        let mut ram = [0; 32];
        ram[4..8].copy_from_slice(&800u32.to_le_bytes());
        ram[12..16].copy_from_slice(&STARTUP_CALLBACK.to_le_bytes());
        ram[20] = 1;
        let original = ram;
        for ptr in [0, 0x3c00_0005, 0x3c00_000c, u32::MAX] {
            expedite_startup_timer(&mut ram, ptr);
            assert_eq!(ram, original);
        }
        for byte in [4, 12, 20, 24] {
            let mut other = original;
            other[byte] ^= 1;
            let before = other;
            expedite_startup_timer(&mut other, 0x3c00_0004);
            assert_eq!(other, before);
        }
        let mut expected = original;
        expected[4..8].copy_from_slice(&1u32.to_le_bytes());
        for _ in 0..2 {
            expedite_startup_timer(&mut ram, 0x3c00_0004);
            assert_eq!(ram, expected);
        }
    }

    #[test]
    fn reset_loops_require_exact_alias_bounds_and_zero() {
        let a = clear_range(CLEAR_BSS, 0x3c02_bc40, 0x3ce5_e080, 0).unwrap();
        let b = clear_range(CLEAR_HEAP, 0x38e5_e080, 0x38f5_e080, 0).unwrap();
        assert_eq!(a.end, b.start);
        assert_eq!(a.len() + b.len(), 0xf5_e080 - 0x02_bc40);
        assert!(clear_range(CLEAR_HEAP, 0x3c02_bc40, 0x3ce5_e080, 0).is_none());
        assert!(clear_range(CLEAR_BSS, 0x3c02_bc40, 0x3ce5_e080, 1).is_none());
        assert!(clear_range(CLEAR_HEAP, 0x38e5_e080, 0x38f5_e084, 0).is_none());
    }
}

//! P67CN 3.101.042 (BES1503). Import checks the AP layout before enabling these hooks.
use super::*;

pub(super) const PROGRAM: u64 = 0xc221b74;
const IRQ_RETURN: u64 = 0xc19b844;
const RUNNING: u64 = 0x200b24d0;
const READY: u64 = 0x200b24d4;
const FRAME: usize = 220;
const PLANE: usize = 0xc8d70;
const DISPLAY: u64 = 0x3c08_5000;
const STRIDE: usize = FRAME_WIDTH * 3;
const TOUCH_DEVICE: usize = 0x1068a8;
const TOUCH_GESTURE: usize = 0x1068a0;
const TOUCH_RETURN: u64 = 0x3000_ffe0;
const LCD_DONE: u64 = 0xc4b7325;

pub(super) fn configure(uc: &mut Cpu, ud: *mut c_void, tp: &mut HashMap<u64, Vec<u8>>) {
    // VG Lite waits for these idle bits after reset (RAM code 0x2ba2d0).
    // Without them MiWear never reaches its event loop to feed the watchdog.
    must_write_u32(uc, 0x4022_0004, 0xb05);
    add_code(uc, software_draw, ud, 0x1c045598);
    add_code(uc, clip_sw, ud, 0x1c03deee);
    add_code(uc, bitmap_font, ud, 0xc85f768);
    add_code(uc, pan_display, ud, 0xc1aec98);
    add_code(uc, lcd_copy, ud, 0xc2201bc);
    // GTW631 identity, matching ROMFS firmware version, and ESD health word.
    for (reg, value) in [(0xcc00, 0xe631u16), (0x12, 9), (0x121, 0), (0x13, 0x11), (0x1c, 0x5a49)] {
        tp.insert(reg, value.to_le_bytes().to_vec());
    }
    add_code(uc, touch_i2c, ud, 0xc19d974);
    must_write(uc, TOUCH_RETURN, &0x4770u16.to_le_bytes());
    add_code(uc, touch_return_hook, ud, TOUCH_RETURN);
    add_code(uc, report_hook, ud, 0xc1e4180);
    add_code(uc, nand_read_hook, ud, 0xc221bf4);
    add_code(uc, modify_page_hook, ud, PROGRAM);
    add_code(uc, modify_page_hook, ud, 0xc221cc8);
    add_code(uc, idle, ud, 0xc19f18c);
    add_code(uc, finish, ud, IRQ_RETURN);
    add_code(uc, emit, ud, 0xc1ed83c);
    add_code(uc, emit, ud, 0xc1ed780);
    add_code(uc, send_hook, ud, 0xc2314dc);
    add_code(uc, voltage_hook, ud, 0xc3dc1b8);
    add_code(uc, temperature, ud, 0xc3dbcfc);
    add_code(uc, temperature, ud, 0xc3dbe40);
}

// The ESD check submits I2C messages directly, outside the usual touch
// helpers. Handle only single transfers to this controller on its own bus.
unsafe extern "C" fn touch_i2c(_: CpuHandle, _: u64, _: u32, ud: *mut c_void) {
    let s = &mut *ud.cast::<EngineState>();
    if s.ops.reg_read(reg::R0) != 0x200c7e6c || s.ops.reg_read(reg::R2) != 1 { return; }
    let mut message = [0; 16];
    if s.ops.mem_read(s.ops.reg_read(reg::R1), &mut message).is_err() { return; }
    if let Some((write, ptr, count)) = touch_message(&message) {
        zinitix_transfer(s, write, ptr, count);
    }
}

fn touch_message(message: &[u8; 16]) -> Option<(bool, u64, usize)> {
    if message[4..6] != [0x20, 0] { return None; }
    let flags = u16::from_le_bytes([message[6], message[7]]);
    let ptr = u32::from_le_bytes(message[8..12].try_into().unwrap());
    let count = u32::from_le_bytes(message[12..16].try_into().unwrap());
    // At most one register address plus a 256-byte page per transaction.
    (flags <= 1 && (1..=258).contains(&count)).then_some((flags == 0, ptr.into(), count as usize))
}

fn clip_area(mut clip: [i32; 4], area: [i32; 4]) -> Option<[i32; 4]> {
    for axis in 0..2 {
        clip[axis] = clip[axis].max(area[axis]);
        clip[axis + 2] = clip[axis + 2].min(area[axis + 2]);
        if clip[axis] > clip[axis + 2] { return None; }
    }
    Some(clip)
}

// The SW unit doesn't apply VG Lite's layer matrix. Its task clip must fit
// the allocated layer, including scaled layers in the setup animation.
unsafe extern "C" fn clip_sw(_: CpuHandle, _: u64, _: u32, ud: *mut c_void) {
    let s = &*ud.cast::<EngineState>();
    let clip_ptr = s.ops.reg_read(reg::R6) + 0x38;
    let layer = s.ops.reg_read(reg::R5);
    let rect = |ptr| {
        let mut bytes = [0; 16];
        s.ops.mem_read(ptr, &mut bytes).ok()?;
        Some(std::array::from_fn(|i| i32::from_le_bytes(bytes[4 * i..4 * i + 4].try_into().unwrap())))
    };
    let (Some(clip), Some(area)) = (rect(clip_ptr), rect(layer + 4)) else { return };
    match clip_area(clip, area) {
        Some(bounded) if bounded != clip => {
            for (i, v) in bounded.into_iter().enumerate() { s.write_u32(clip_ptr + i as u64 * 4, v as u32); }
        }
        None => s.ops.reg_write(reg::PC, 0x1c03df19), // finish the fully clipped task
        _ => (),
    }
}

// lv_freetype_font_create: use the firmware's bitmap renderer. The outline
// callbacks are only registered by the hardware draw unit.
unsafe extern "C" fn bitmap_font(_: CpuHandle, _: u64, _: u32, ud: *mut c_void) {
    let s = &*ud.cast::<EngineState>();
    s.ops.reg_write(reg::R1, 0);
}

// Leave LVGL's SW unit registered as the sole drawing backend.
unsafe extern "C" fn software_draw(_: CpuHandle, _: u64, _: u32, ud: *mut c_void) {
    let s = &*ud.cast::<EngineState>();
    s.ops.reg_write(reg::R0, 0);
    s.ops.reg_write(reg::PC, s.ops.reg_read(reg::LR));
}

// Consume the primary plane synchronously. Without a panel IRQ the NuttX
// pan queue fills up and the next FBIO_WAITFORVSYNC sleeps indefinitely.
unsafe extern "C" fn pan_display(_: CpuHandle, _: u64, _: u32, ud: *mut c_void) {
    let s = &mut *ud.cast::<EngineState>();
    if s.ops.reg_read(reg::LR) != 0xc1af46f { return; }
    let mut plane = [0; 28];
    if s.ops.mem_read(s.ops.reg_read(reg::R1), &mut plane).is_err() { return; }
    if let Some(y) = plane_y(&plane) {
        s.ram[PLANE + 24..PLANE + 28].copy_from_slice(&y.to_le_bytes());
        s.frame_ready = true;
        s.ops.reg_write(reg::R0, 0);
        s.ops.reg_write(reg::PC, s.ops.reg_read(reg::LR));
    }
}

unsafe extern "C" fn lcd_copy(_: CpuHandle, _: u64, _: u32, ud: *mut c_void) {
    let s = &mut *ud.cast::<EngineState>();
    if s.ops.reg_read(reg::LR) != 0xc4b78fb { return; }
    let dst = s.ops.reg_read(reg::R0);
    let src = s.ops.reg_read(reg::R1);
    let len = s.ops.reg_read(reg::R2) as usize;
    if len != FRAME_BYTES / 2 || s.ops.reg_read(reg::R3) != LCD_DONE { return; }
    let Some(offset) = lcd_half_offset(src) else { return };
    let Some(base) = dst.checked_sub(offset) else { return };
    if base != DISPLAY && base != DISPLAY + FRAME_BYTES as u64 { return; }
    let start = (dst - 0x3c00_0000) as usize;
    s.psram[start..start + len].copy_from_slice(&s.ram[offset as usize..offset as usize + len]);
    s.lcd.started = true;
    s.frame_ready = false; // wait for the matching pan before exposing either half
    s.ops.reg_write(reg::R0, 0);
    s.ops.reg_write(reg::PC, LCD_DONE);
}

unsafe extern "C" fn temperature(_: CpuHandle, _: u64, _: u32, ud: *mut c_void) {
    let s = &mut *ud.cast::<EngineState>();
    s.ops.reg_write(reg::S0, 25f32.to_bits() as u64);
    s.ops.reg_write(reg::PC, s.ops.reg_read(reg::LR));
}

fn plane_y(plane: &[u8]) -> Option<u32> {
    if plane.len() < 28 { return None; }
    let base = u32::from_le_bytes(plane[..4].try_into().ok()?) as u64;
    if base != DISPLAY || plane[8..12] != [0xf0, 3, 0, 24] { return None; }
    // xoffset is at +20, yoffset at +24. Only full-width rows are supported.
    if plane[20..24] != [0; 4] { return None; }
    let y = u32::from_le_bytes(plane[24..28].try_into().ok()?);
    (y <= FRAME_HEIGHT as u32).then_some(y)
}

// Before the first LCD transfer, firmware draws directly into the live plane.
// Sample twice to avoid presenting a partially drawn logo. Keep the original
// deadline across changes so continuous animation cannot starve presentation.
fn startup_ready(pending: &mut Option<(u64, Instant)>, hash: u64, now: Instant) -> bool {
    let Some((previous, since)) = pending else {
        *pending = Some((hash, now));
        return false;
    };
    if *previous == hash || now.duration_since(*since) >= Duration::from_millis(48) {
        return true;
    }
    *previous = hash;
    false
}

pub(super) fn publish(s: &mut EngineState) -> Option<Vec<u8>> {
    s.publish_calls += 1;
    if s.lcd.started && !s.frame_ready { return None; }
    if s.last_publish.elapsed() < Duration::from_millis(16) { return None; }
    s.last_publish = Instant::now();
    // fb_planeinfo_s: two stacked 336 x 480 BGR888 buffers.
    let y = plane_y(&s.ram[PLANE..PLANE + 28])?;
    let address = DISPLAY + u64::from(y) * STRIDE as u64;
    s.frame_ready = false;
    s.framebuf_base = Some(address);
    let start = framebuffer_psram_offset(address)?;
    let frame = &s.psram[start..start + FRAME_BYTES];
    let hash = crc32fast::hash(frame) as u64;
    if s.last_fb_hash == hash { return None; }
    if s.screen_frames == 0 {
        if frame.iter().all(|&x| x == 0) {
            s.lcd.p67_startup = None;
            return None;
        }
        if !s.lcd.started && !startup_ready(&mut s.lcd.p67_startup, hash, s.last_publish) {
            return None;
        }
        s.lcd.p67_startup = None;
    }
    s.last_fb_hash = hash;
    s.screen_frames += 1;
    s.installer.observe_ui(frame);
    Some(frame.to_vec())
}

// P67 saves CONTROL before EXC_RETURN. The stack limit remains at word 28.
fn encode(regs: &[u32; 54]) -> [u8; FRAME] {
    let mut bytes = [0; FRAME];
    for (i, word) in regs.iter().enumerate() {
        let start = (i + usize::from(i >= 10)) * 4;
        bytes[start..start+4].copy_from_slice(&word.to_le_bytes());
    }
    bytes[40..44].copy_from_slice(&14u32.to_le_bytes());
    bytes[44..48].copy_from_slice(&0xffffffedu32.to_le_bytes());
    bytes
}

fn decode(bytes: &[u8]) -> [u32; 54] {
    std::array::from_fn(|i| {
        let start = (i + usize::from(i >= 10)) * 4;
        u32::from_le_bytes(bytes[start..start+4].try_into().unwrap())
    })
}

fn restore(s: &mut EngineState, ptr: u64) {
    let Some(bytes) = s.read_array::<FRAME>(ptr) else {
        s.set_error(format!("P67CN: invalid context {ptr:#x}"));
        return;
    };
    s.ops.reg_write(reg::IPSR, 0);
    s.write_regs(&decode(&bytes));
}

pub(super) fn switch(s: &mut EngineState, op: u32, save: u64, next: u64) {
    if op == 2 {
        let regs = s.read_regs();
        let ptr = regs[0].wrapping_sub(FRAME as u32);
        if !s.write_bytes(ptr as u64, &encode(&regs)) || !s.write_u32(save, ptr) {
            s.set_error("P67CN: failed to save context".into());
            return;
        }
    }
    // SVC is handled here, so mirror the scheduler's running-task update.
    if let Some(task) = s.read_array::<4>(READY) { s.write_bytes(RUNNING, &task); }
    s.switches += 1;
    restore(s, if op == 1 { save } else { next });
}

unsafe extern "C" fn idle(_: CpuHandle, _: u64, _: u32, ud: *mut c_void) {
    let s = &mut *ud.cast::<EngineState>();
    // zinitix_interrupt schedules the controller's own work item. Do not
    // queue it twice while the driver is waiting for a work-queue slot.
    if s.wake_pending && s.ram[TOUCH_GESTURE] == 0 {
        s.wake_pending = false;
        s.touch_work_pending = false;
    }
    if !s.touch_queue.is_empty() && !s.touch_work_pending && s.touch_saved.is_none()
        && s.lcd.started && s.ram[TOUCH_DEVICE + 0x40..TOUCH_DEVICE + 0x44] == [0; 4]
        && s.ram[TOUCH_DEVICE + 0x1c..TOUCH_DEVICE + 0x20] != [0; 4]
    {
        s.touch_work_pending = true;
        s.touch_saved = Some(s.read_regs());
        s.ops.reg_write(reg::LR, TOUCH_RETURN | 1);
        s.ops.reg_write(reg::PC, 0xc3f59e9);
        return;
    }
    let mut regs = s.read_regs();
    regs[34] = regs[33] & !1; // return from up_idle after the timer interrupt
    let ptr = regs[0].wrapping_sub(FRAME as u32) as u64;
    if !s.write_bytes(ptr, &encode(&regs)) {
        s.set_error("P67CN: failed to save IRQ context".into());
        return;
    }
    let timer = &mut s.clocks[0];
    let elapsed = timer.read(32, 0).max(32);
    timer.read(4, elapsed);
    timer.interrupt();
    s.active = ActiveState::Scheduled(ptr);
    s.idle_irq();
    s.ops.reg_write(reg::R0, 62);
    s.ops.reg_write(reg::R1, ptr);
    s.ops.reg_write(reg::IPSR, 62);
    s.ops.reg_write(reg::SP, 0x200b2088);
    s.ops.reg_write(reg::LR, IRQ_RETURN | 1);
    s.ops.reg_write(reg::PC, 0xc19bb8d);
}

unsafe extern "C" fn finish(_: CpuHandle, _: u64, _: u32, ud: *mut c_void) {
    let s = &mut *ud.cast::<EngineState>();
    let ActiveState::Scheduled(prev) = s.active else { return; };
    let ptr = s.ops.reg_read(reg::R0);
    s.switches += u64::from(prev != ptr);
    s.active = ActiveState::Finished;
    restore(s, ptr);
}

unsafe extern "C" fn emit(_: CpuHandle, addr: u64, _: u32, ud: *mut c_void) {
    let s = &mut *ud.cast::<EngineState>();
    if s.log.len() >= 4 * 1024 * 1024 { return; }
    let arg = s.ops.reg_read(reg::R1);
    if addr == 0xc1ed83c {
        s.log.push(arg as u8);
    } else {
        let len = s.ops.reg_read(reg::R2).min(4096) as usize;
        let start = s.log.len();
        s.log.resize(start + len, 0);
        if s.ops.mem_read(arg, &mut s.log[start..]).is_err() {
            s.log.truncate(start);
        }
    }
}

#[test]
fn software_clip_fits_scaled_layers() {
    let layer = [336, 480, 565, 807];
    assert_eq!(clip_area([336, 480, 671, 959], layer), Some(layer));
    assert_eq!(clip_area([0, -1, 336, 480], layer), Some([336, 480, 336, 480]));
    assert_eq!(clip_area([0, 0, 335, 479], layer), None);
}

#[test]
fn first_live_plane_waits_for_stable_pixels_with_a_deadline() {
    let t = Instant::now();
    let tick = Duration::from_millis(16);
    let mut partial = None;
    assert!(!startup_ready(&mut partial, 1, t));
    assert!(!startup_ready(&mut partial, 2, t + tick));
    assert!(startup_ready(&mut partial, 2, t + tick * 2));
    let mut animated = None;
    for i in 0..3 {
        assert!(!startup_ready(&mut animated, i.into(), t + tick * i));
    }
    assert!(startup_ready(&mut animated, 3, t + tick * 3));
}

#[test]
fn plane_uses_vertical_offset_and_rejects_overrun() {
    let mut plane = [0; 28];
    plane[..4].copy_from_slice(&(DISPLAY as u32).to_le_bytes());
    plane[8..12].copy_from_slice(&[0xf0, 3, 0, 24]);
    assert_eq!(plane_y(&plane), Some(0));
    plane[24..].copy_from_slice(&480u32.to_le_bytes());
    assert_eq!(plane_y(&plane), Some(480));
    plane[24] += 1;
    assert_eq!(plane_y(&plane), None);
    assert_eq!(plane_y(&plane[..24]), None);
}

#[test]
fn touch_bus_only_claims_bounded_gtw631_transfers() {
    let mut msg = [0; 16];
    msg[4] = 0x20;
    msg[8..12].copy_from_slice(&0x2000_1000u32.to_le_bytes());
    msg[12] = 2;
    assert_eq!(touch_message(&msg), Some((true, 0x2000_1000, 2)));
    msg[6] = 1;
    assert_eq!(touch_message(&msg), Some((false, 0x2000_1000, 2)));
    msg[4] = 0x21;
    assert_eq!(touch_message(&msg), None);
    msg[4] = 0x20;
    msg[12..].copy_from_slice(&u32::MAX.to_le_bytes());
    assert_eq!(touch_message(&msg), None);
}

#[test]
fn p67_context_offsets() {
    let mut regs = std::array::from_fn(|i| i as u32);
    regs[10] = 0xffffffed;
    regs[34] = 0xc2091bc;
    let saved = encode(&regs);
    assert_eq!(&saved[140..144], &0xc2091bcu32.to_le_bytes());
    assert_eq!(decode(&saved), regs);
}

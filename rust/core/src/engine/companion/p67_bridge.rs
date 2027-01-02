//! P67CN 3.101.042: the UI task owns MiWear calls, including its
//! uORB publishers. Do not publish from a host input thread or an IRQ.
use super::*;

const ACTIVITY_DATA: usize = 0xceda4;
pub(super) const MAP: Layout = Layout {
    system: 0x10cc58,
    steps: ACTIVITY_DATA + 0x6c,
    goal: 0x10d8c0 + 0xe,
    face_steps: 0x13ffb8 + 8,
    face_goal: 0x13ffb0 + 2,
    find: 0x124550 + 9,
    wizard: 0x1137b9,
    paired: 0x10c971,
};

const PROPERTY_GET_BOOL: u64 = 0xc3dae94;
const NAVIGATE_TO_APP: u64 = 0xc4b88d0;
const RESTORE_STEPS: u64 = 0xc4cf704;
const PROFILE_LOADED: u64 = 0xc4c74a2;
const FIND_CREATE: u64 = 0xc6ab638;
const FIND_CLOSE: u64 = 0xc6ab5dc;
const FIND_ALERT: u64 = 0xc6ab878;
const PUBLISH_ONCE: u64 = 0xc2e64ac;
const BEFORE_CLOSE: u64 = 0xc2e64e2;
const ORB_PUBLISH: u64 = 0xc2e97a0;
const CONNECTION: u64 = 0x2cdc2fd8;
const ACTIVITY_TOPIC: u64 = 0x2cdc3000;
const BATTERY: u64 = 0x2ccdb870;
const SCREEN_NORMAL_REFS: usize = 0x13f368 + 0x1bc;

pub(in crate::engine) fn configure_p67(uc: &mut Cpu, ud: *mut c_void) {
    for site in [PROPERTY_GET_BOOL, NAVIGATE_TO_APP, RESTORE_STEPS,
        PROFILE_LOADED, FIND_CREATE, FIND_CLOSE, FIND_ALERT, 0xc4c2358, BEFORE_CLOSE, 0xca6ea9c] {
        add_code(uc, observe_p67, ud, site);
    }
}

unsafe extern "C" fn observe_p67(_: CpuHandle, site: u64, _: u32, data: *mut c_void) {
    let Some(s) = data.cast::<EngineState>().as_mut() else { return };
    match site {
        0xca6ea9c if s.battery_sent == Some(0) && s.ops.reg_read(reg::LR) == 0xc5d61a5 => {
            s.ops.reg_write(reg::R0, 0);
            s.ops.reg_write(reg::PC, s.ops.reg_read(reg::LR));
        }
        BEFORE_CLOSE if s.setup_saved.is_some() && s.ops.reg_read(reg::R4) == 0 => {
            // Retain only our own two sensor publishers. The ordinary
            // publish-once helper would discard the last sample at close.
            let fd = match (s.ops.reg_read(reg::R5), s.ops.reg_read(reg::R6)) {
                (BATTERY, BATTERY_MESSAGE) => &mut s.companion.battery_fd,
                (ACTIVITY_TOPIC, STEP_DATA) => &mut s.companion.activity_fd,
                _ => return,
            };
            *fd = Some(s.ops.reg_read(reg::R0) as u32);
            s.ops.reg_write(reg::PC, BEFORE_CLOSE + 5);
        }
        PROPERTY_GET_BOOL if matches!(s.ops.reg_read(reg::R0), 0x2cb87cd8 | 0x2cb72464) => {
            s.ops.reg_write(reg::R0, u64::from(s.companion.link == CompanionLink::Connected));
            s.ops.reg_write(reg::PC, s.ops.reg_read(reg::LR));
        }
        // MiWear chooses the initial page before the first LVGL frame.
        // Restore the runtime flag here, leaving the guest's phone records alone.
        NAVIGATE_TO_APP if s.companion.resume_pairing => {
            s.companion.original_setup.get_or_insert(s.ram[MAP.paired]);
            s.ram[MAP.paired] = 1;
        }
        0xc4c2358 if s.touch_debug => {
            let ptr = s.ops.reg_read(reg::R5);
            eprintln!("[battery] guest {:?}",s.read_bytes(ptr+8, 12));
        }
        RESTORE_STEPS if s.companion.original_steps.is_some() => {
            if let Some(steps) = s.companion.steps.or(s.companion.original_steps) {
                s.ops.reg_write(reg::R3, steps.into());
            }
        }
        PROFILE_LOADED if s.companion.original_goal.is_some() => {
            if let Some(goal) = s.companion.goal {
                s.ram[MAP.goal..MAP.goal+2].copy_from_slice(&goal.to_le_bytes());
            }
        }
        FIND_CREATE => s.companion.find_count = s.companion.find_count.saturating_add(1),
        FIND_ALERT => s.companion.vibrations = s.companion.vibrations.saturating_add(1),
        FIND_CLOSE => s.companion.finish_find(),
        _ => (),
    }
}

fn publish(s: &mut EngineState, topic: u64, data: u64, message: &[u8]) -> bool {
    if !s.write_bytes(data, message) { return false; }
    let fd = match topic {
        BATTERY => s.companion.battery_fd,
        ACTIVITY_TOPIC => s.companion.activity_fd,
        _ => None,
    };
    match fd {
        Some(fd) => install::enter(s, ORB_PUBLISH, [fd.into(), data, message.len() as u64]),
        None => install::enter(s, PUBLISH_ONCE, [topic, data, 0]),
    }
}

fn activity(s: &EngineState, steps: u32) -> [u8; 24] {
    let mut event = [0; 24];
    let spec = realtime_spec(s.custom_time);
    let secs = i64::from_le_bytes(spec[..8].try_into().unwrap());
    event[..8].copy_from_slice(&secs.saturating_mul(1_000_000).to_le_bytes());
    event[8..12].copy_from_slice(&steps.to_le_bytes());
    event[16..20].copy_from_slice(&(word(&s.ram, ACTIVITY_DATA + 4) as f32).to_le_bytes());
    for (to, from) in [(20, 0x13c), (22, 0xd4)] {
        event[to..to+2].copy_from_slice(&half(&s.ram, ACTIVITY_DATA + from).to_le_bytes());
    }
    event
}

pub(in crate::engine) fn dispatch_p67(s: &mut EngineState) -> bool {
    if word(&s.ram, MAP.system) == 0 { return false; }
    if !s.panel_lock {
        // P67 inlines MiWearScreen::stay_normal. Take one reference while
        // already awake; only the firmware may perform the 0 -> 1 transition.
        // A page session alone loses priority when a foreground view changes.
        let count = word(&s.ram, SCREEN_NORMAL_REFS);
        if (1..i32::MAX as u32).contains(&count) {
            s.ram[SCREEN_NORMAL_REFS..SCREEN_NORMAL_REFS+4].copy_from_slice(&(count+1).to_le_bytes());
            s.panel_lock = true;
        }
    }
    let percent = s.battery_percent();
    if s.battery_sent != Some(percent) {
        let charging = s.battery_custom_percent.is_some() && s.battery_charging && percent < 100;
        if publish(s, BATTERY, BATTERY_MESSAGE, &battery_message(percent, charging)) {
            s.battery_sent = Some(percent);
            return true;
        }
    }
    if s.companion.resume_pairing && s.ram[MAP.wizard] == 1 {
        s.companion.resume_pairing = false;
        s.setup_request = Some(6);
    }
    if s.companion.find_until.is_some_and(|deadline| Instant::now() >= deadline) {
        s.companion.find_requested = false;
    }
    if !s.companion.find_requested && s.companion.find_until.take().is_some() {
        return install::enter(s, 0xc6ab928, [1, 0, 0]);
    }
    if s.companion.link_dirty {
        if s.companion.link == CompanionLink::Unpaired {
            if let Some(original) = s.companion.original_setup.take() {
                s.ram[MAP.paired] = original;
            }
        } else {
            s.companion.original_setup.get_or_insert(s.ram[MAP.paired]);
            s.ram[MAP.paired] = 1;
        }
        let event = connection_event(s.companion.link == CompanionLink::Connected);
        if publish(s, CONNECTION, LINK_DATA, &event) {
            s.companion.link_dirty = false;
            return true;
        }
    }
    if s.companion.goal_dirty {
        let original = *s.companion.original_goal.get_or_insert_with(|| half(&s.ram, MAP.goal));
        let goal = s.companion.goal.unwrap_or(original);
        for i in [MAP.goal, MAP.face_goal] {
            s.ram[i..i+2].copy_from_slice(&goal.to_le_bytes());
        }
        s.companion.goal_dirty = false;
        s.companion.notify_goal = true;
        return install::enter(s, 0xc4c73bc, [0; 3]);
    }
    if s.companion.steps_dirty {
        let original = *s.companion.original_steps.get_or_insert_with(|| word(&s.ram, MAP.steps));
        let steps = s.companion.steps.unwrap_or(original);
        let event = activity(s, steps);
        if publish(s, ACTIVITY_TOPIC, STEP_DATA, &event) {
            s.companion.steps_dirty = false;
            s.ram[MAP.face_steps..MAP.face_steps+4].copy_from_slice(&steps.to_le_bytes());
            // The activity page subscribes only while visible. A decreasing
            // count also needs a cache refresh because the live sensor is monotonic.
            s.companion.refresh_widgets = s.ram[0x10dad8] == 0 || steps < word(&s.ram, MAP.steps);
            return true;
        }
    }
    if std::mem::take(&mut s.companion.refresh_widgets) {
        return install::enter(s, 0xc4cf6a8, [0; 3]);
    }
    if std::mem::take(&mut s.companion.notify_goal) {
        return install::enter(s, 0xca414d4, [ACTIVITY_CHANGED, 2, 1]);
    }
    if s.companion.link == CompanionLink::Unpaired {
        if s.companion.original_steps == Some(word(&s.ram, MAP.steps)) {
            s.companion.original_steps = None;
        }
        if s.companion.original_goal == Some(half(&s.ram, MAP.goal)) {
            s.companion.original_goal = None;
        }
    }
    if s.companion.find_requested && s.companion.find_until.is_none() && s.setup_request.is_none() {
        s.companion.find_until = Some(Instant::now() + Duration::from_secs(3));
        return install::enter(s, 0xc6ab804, [0, 3, 0]);
    }
    false
}

//! Local companion. The firmware consumes its own activity and
//! connection topics and creates/dismisses its own find-wear reminder.
use super::*;
mod p67_bridge;
pub(super) use p67_bridge::{configure_p67, dispatch_p67};

const BT_PROPERTY: u64 = 0x2c64_7952;
const MIWEAR_PROPERTY: u64 = 0x2c64_7a79;
const CP_EVENT: u64 = 0x2c64_cbac;
const VIGOR: u64 = 0x2c67_4e64;
const PUBLISH: u64 = 0x0c4d_c694;
const ACTIVITY: usize = 0xa0d54;
const STEP_COUNT: usize = ACTIVITY + 0x70;
const STEP_GOAL: usize = 0xbb466 + 0xe;
const SYSTEM_STATE: usize = 0xba3d4;
// Runtime copy of the setup wizard status read by the reminder manager.
// Keep the guest's persistent setup and phone records untouched.
const SETUP_STATUS: usize = 0xca1fe;
const WATCHFACE_STEPS: usize = 0xd79d0 + 8;
const WATCHFACE_GOAL: usize = 0xd79e8 + 2;
// activities_subscribe_uorb increments this while an activity page is open.
const ACTIVITY_SUBSCRIBERS: usize = 0xcad28;
const REFRESH_WIDGETS: u64 = 0x0c27_c614;
const SEND_EVENT: u64 = 0x0c43_79f4;
const ACTIVITY_CHANGED: u64 = 0x130001;
const SEND_GOALS: u64 = 0x0c27_4a80;
const FIND_HANDLER: u64 = 0x0c30_5574;
const FIND_PRIORITY: u64 = 0x0c30_5630;
const FIND_RESULT: u64 = 0x0c30_5652;
const FIND_RESUME: u64 = 0x0c30_545c;
const FIND_VIBRATE: u64 = 0x0c30_54aa;
const FIND_DESTROY: u64 = 0x0c30_54d8;
const TASK_START: u64 = 0x0c45_f118;
const TASK_FINISH: u64 = 0x0c45_f150;
const PAIR_TAG: u64 = 0x2c66_7a60;
const FIND_STATE: usize = 0xcefc8;
const READ_BOOL: u64 = 0x0c49_ddcc;
const LOAD_STEPS: u64 = 0x0c27_c29c;
const PROFILE_READY: u64 = 0x0c27_47f4;
// Reserved emulator scratch, below BATTERY_MESSAGE. Do not use the guest heap.
const LINK_DATA: u64 = 0x3000_fe00;
const INSTANCE: u64 = LINK_DATA + 72;
const STEP_DATA: u64 = 0x3000_fe50;
const FIND_DATA: u64 = 0x3000_fe80;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum CompanionLink {
    #[default]
    Unpaired,
    Connected,
    Offline,
}

#[derive(Default)]
pub(super) struct Bridge {
    pub(super) link: CompanionLink,
    link_dirty: bool,
    pub(super) steps: Option<u32>,
    pub(super) goal: Option<u16>,
    original_steps: Option<u32>,
    original_goal: Option<u16>,
    original_setup: Option<u8>,
    steps_dirty: bool,
    goal_dirty: bool,
    refresh_widgets: bool,
    notify_goal: bool,
    pairing_task: bool,
    resume_pairing: bool,
    find_requested: bool,
    find_until: Option<Instant>,
    find_count: u32,
    vibrations: u32,
    // Open UI-task publishers keep the most recent samples available to
    // late subscribers. These guest descriptors die with the board on reset.
    battery_fd: Option<u32>,
    activity_fd: Option<u32>,
}

impl Bridge {
    // Re-publish session values against the new firmware's RAM. Never replay a
    // pending find or restore a pointer, task, or cached value from the old CPU.
    pub(super) fn after_reset(&self) -> Self {
        Self::restored(self.link, self.steps, self.goal)
    }

    pub(super) fn restored(link: CompanionLink, steps: Option<u32>, goal: Option<u16>) -> Self {
        Self {
            link,
            link_dirty: link != CompanionLink::Unpaired,
            resume_pairing: link != CompanionLink::Unpaired,
            steps,
            goal,
            steps_dirty: steps.is_some(),
            goal_dirty: goal.is_some(),
            ..Self::default()
        }
    }

    pub(super) fn set_link(&mut self, link: CompanionLink) {
        if link == self.link { return; }
        self.link = link;
        self.link_dirty = true;
        if link != CompanionLink::Connected { self.find(false); }
        if link == CompanionLink::Unpaired {
            self.resume_pairing = false;
            self.steps_dirty = self.steps.take().is_some();
            self.goal_dirty = self.goal.take().is_some();
        }
    }

    fn resume_wizard(&mut self, page: u8) -> bool {
        if !self.resume_pairing || !self.pairing_task || !matches!(page, 1 | 6) {
            return false;
        }
        self.resume_pairing = false;
        page == 1
    }

    pub(super) fn set_steps(&mut self, steps: u32) {
        if self.link != CompanionLink::Unpaired {
            self.steps = Some(steps);
            self.steps_dirty = true;
        }
    }

    pub(super) fn set_goal(&mut self, goal: u16) {
        if self.link == CompanionLink::Connected {
            self.goal = Some(goal.clamp(1000, 20000));
            self.goal_dirty = true;
        }
    }

    pub(super) fn find(&mut self, active: bool) {
        self.find_requested = active && self.link == CompanionLink::Connected;
    }

    fn finish_find(&mut self) {
        // A new request can arrive while the previous STOP is in flight.
        if self.find_until.take().is_some() {
            self.find_requested = false;
        }
    }

    fn matches_guest(&self, links: [u8; 2], steps: u32, goal: u16, finding: bool) -> bool {
        let status = if self.link == CompanionLink::Connected { 2 } else { 1 };
        links == [status, status]
            && self.steps.is_none_or(|target| target == steps)
            && self.goal.is_none_or(|target| target == goal)
            && self.find_requested == finding
    }
}

impl Engine {
    /// Includes a pending START so the clients don't cancel it before dispatch.
    pub fn finding_band(&self) -> bool {
        self.state.companion.find_requested
    }

    fn guest_links(&self) -> [u8; 2] {
        let s = &self.state;
        let mut states = [0; 2];
        let address = word(&s.ram, layout(s).system);
        if address != 0 {
            // update_from_bt_state stores Mi Fitness at +1, Bluetooth at +2.
            let _ = s.ops.mem_read(u64::from(address) + 1, &mut states);
        }
        states
    }

    /// Only acknowledge a batch once the guest has processed its topics. A
    /// successful return from orb_publish alone does not imply delivery.
    pub fn companion_applied(&self) -> bool {
        let s = &self.state;
        let b = &s.companion;
        if s.setup_saved.is_some() || s.setup_request == Some(6)
            || b.link_dirty || b.steps_dirty || b.goal_dirty || b.refresh_widgets || b.notify_goal
            || (b.link == CompanionLink::Unpaired && (b.original_steps.is_some() || b.original_goal.is_some()))
        {
            return false;
        }
        let map = layout(s);
        b.matches_guest(self.guest_links(), word(&s.ram, map.steps), half(&s.ram, map.goal), s.ram[map.find] == 1)
    }

    pub(super) fn companion_stats(&self) -> String {
        let s = &self.state;
        let map = layout(s);
        let states = self.guest_links();
        let steps = word(&s.ram, map.steps);
        let goal = half(&s.ram, map.goal);
        let face_steps = word(&s.ram, map.face_steps);
        let face_goal = half(&s.ram, map.face_goal);
        format!("Companion {:?} guest miwear={} bt={} steps={steps} goal={goal} watchface={face_steps}/{face_goal} find={} shown={} vibration_requests={} wizard={} paired={} applied={}",
            s.companion.link, states[0], states[1], s.ram[map.find], s.companion.find_count,
            s.companion.vibrations, s.ram[map.wizard], s.ram[map.paired], self.companion_applied())
    }
}

// Offsets into the AP's RAM. These are also the source of truth for delivery
// acknowledgements; the host's requested values alone cannot acknowledge a sync.
struct Layout {
    system: usize, steps: usize, goal: usize, face_steps: usize, face_goal: usize,
    find: usize, wizard: usize, paired: usize,
}
fn layout(s: &EngineState) -> &'static Layout {
    match s.firmware.profile.board {
        Board::N67 => &Layout {
            system: SYSTEM_STATE, steps: STEP_COUNT, goal: STEP_GOAL, face_steps: WATCHFACE_STEPS,
            face_goal: WATCHFACE_GOAL, find: FIND_STATE, wizard: 0xcdbb0, paired: SETUP_STATUS,
        },
        Board::P67 => &p67_bridge::MAP,
    }
}

fn half(ram: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes(ram[offset..offset + 2].try_into().unwrap())
}

fn connection_event(online: bool) -> [u8; 72] {
    // cpevent type 0: bit 0 is BT, bit 1 is the Mi Fitness application.
    let mut event = [0; 72];
    event[4] = if online { 3 } else { 0 };
    event
}

fn find_message(active: bool) -> [u8; 52] {
    // mq_app_data_t followed by the decoded WearPacket (system, find wear).
    let mut msg = [0; 52];
    msg[24..28].copy_from_slice(&((FIND_DATA + 32) as u32).to_le_bytes());
    msg[28..32].copy_from_slice(&20u32.to_le_bytes());
    msg[32..34].copy_from_slice(&[2, 0x12]);
    msg[32 + 0x10] = u8::from(!active); // FIND_START = 0, FIND_STOP = 1
    msg
}

fn word(ram: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(ram[offset..offset + 4].try_into().unwrap())
}

fn step_goal(ram: &[u8]) -> u16 {
    u16::from_le_bytes(ram[STEP_GOAL..STEP_GOAL + 2].try_into().unwrap())
}

fn vigor(s: &EngineState, steps: u32) -> [u8; 24] {
    let spec = realtime_spec(s.custom_time);
    let secs = i64::from_le_bytes(spec[..8].try_into().unwrap());
    let mut event = [0; 24];
    event[..8].copy_from_slice(&secs.saturating_mul(1_000_000).to_le_bytes());
    event[8..12].copy_from_slice(&steps.to_le_bytes());
    // A walking action must not zero the other activity counters.
    event[16..20].copy_from_slice(&(word(&s.ram, ACTIVITY + 4) as f32).to_le_bytes());
    event[20..22].copy_from_slice(&s.ram[ACTIVITY + 0x148..ACTIVITY + 0x14a]);
    event[22..24].copy_from_slice(&s.ram[ACTIVITY + 0xdc..ACTIVITY + 0xde]);
    event
}

pub(super) fn configure(uc: &mut Cpu, ud: *mut c_void) {
    must_write(uc, INSTANCE, &0u32.to_le_bytes());
    for address in [READ_BOOL, FIND_DESTROY, LOAD_STEPS, PROFILE_READY, FIND_RESUME,
        FIND_PRIORITY, FIND_RESULT, FIND_VIBRATE, TASK_START, TASK_FINISH] {
        add_code(uc, observe, ud, address);
    }
}

unsafe extern "C" fn observe(_: CpuHandle, address: u64, _: u32, data: *mut c_void) {
    let Some(s) = data.cast::<EngineState>().as_mut() else { return };
    match address {
        READ_BOOL => {
            if matches!(s.ops.reg_read(reg::R0), BT_PROPERTY | MIWEAR_PROPERTY) {
                s.ops.reg_write(reg::R0, u64::from(s.companion.link == CompanionLink::Connected));
                s.ops.reg_write(reg::PC, s.ops.reg_read(reg::LR));
            }
        }
        TASK_START => s.companion.pairing_task = s.ops.reg_read(reg::R0) == PAIR_TAG,
        TASK_FINISH => s.companion.pairing_task = false,
        FIND_PRIORITY => {
            // The success page keeps the pairing task at priority 1 until the
            // user taps Start. Only elevate this simulated reminder on that
            // page; leave the task, other reminders and OTA/DND checks intact.
            if s.companion.find_requested && s.companion.pairing_task && s.ram[0xcdbb0] == 6 {
                s.ops.reg_write(reg::R3, 0);
            }
        }
        FIND_RESULT if s.ops.reg_read(reg::R0) == 0 => s.companion.finish_find(),
        FIND_DESTROY => s.companion.finish_find(),
        FIND_RESUME => {
            s.companion.find_count = s.companion.find_count.saturating_add(1);
        }
        FIND_VIBRATE => s.companion.vibrations = s.companion.vibrations.saturating_add(1),
        LOAD_STEPS if s.companion.original_steps.is_some() => {
            // The activity app reloads the daily cache when the widget opens.
            if let Some(steps) = s.companion.steps.or(s.companion.original_steps) {
                s.ops.reg_write(reg::R3, steps.into());
            }
        }
        PROFILE_READY if s.companion.original_goal.is_some() => {
            if let Some(goal) = s.companion.goal {
                s.ram[STEP_GOAL..STEP_GOAL + 2].copy_from_slice(&goal.to_le_bytes());
            }
        }
        _ => (),
    }
}

fn call(s: &mut EngineState, function: u64, r0: u64, r1: u64) -> bool {
    if s.touch_debug {
        eprintln!("[companion] frame={} call={function:#x} r0={r0:#x} r1={r1:#x} state={:#x} find={}",
            s.screen_frames, word(&s.ram, SYSTEM_STATE), s.ram[FIND_STATE]);
    }
    s.setup_saved = Some(s.read_regs());
    s.ops.reg_write(reg::R0, r0);
    s.ops.reg_write(reg::R1, r1);
    // orb's null instance argument selects the first *unused* topic. The
    // firmware's existing cpevent and activity subscribers use instance 0.
    s.ops.reg_write(reg::R2, match function {
        PUBLISH => INSTANCE,
        SEND_EVENT => 1,
        _ => 0,
    });
    s.ops.reg_write(reg::LR, SETUP_RETURN | 1);
    s.ops.reg_write(reg::PC, function | 1);
    true
}

// Called only between LVGL redraws, sharing the wizard's saved register frame.
pub(super) fn dispatch(s: &mut EngineState) -> bool {
    // A paired cold boot can still enter guidance. Queue success only for a
    // live wizard: a pending request on the watchface would block Find Band.
    if s.companion.resume_wizard(s.ram[0xcdbb0]) {
        s.setup_request = Some(6);
    }
    if s.companion.find_until.is_some_and(|until| Instant::now() >= until) {
        s.companion.find_requested = false;
    }
    if !s.companion.find_requested && s.companion.find_until.is_some() {
        if s.write_bytes(FIND_DATA, &find_message(false)) {
            s.companion.find_until = None;
            return call(s, FIND_HANDLER, FIND_DATA, 0);
        }
    }
    if s.companion.link_dirty {
        if word(&s.ram, SYSTEM_STATE) == 0 { return false; }
        let online = s.companion.link == CompanionLink::Connected;
        if s.companion.link == CompanionLink::Unpaired {
            if let Some(original) = s.companion.original_setup.take() {
                s.ram[SETUP_STATUS] = original;
            }
        } else {
            s.companion.original_setup.get_or_insert(s.ram[SETUP_STATUS]);
            s.ram[SETUP_STATUS] = 1;
        }
        if s.write_bytes(LINK_DATA, &connection_event(online)) {
            s.companion.link_dirty = false;
            return call(s, PUBLISH, CP_EVENT, LINK_DATA);
        }
    }
    if s.companion.steps_dirty || s.companion.goal_dirty {
        if s.companion.goal_dirty {
            let goal = *s.companion.original_goal.get_or_insert_with(|| step_goal(&s.ram));
            let goal = s.companion.goal.unwrap_or(goal);
            s.ram[STEP_GOAL..STEP_GOAL + 2].copy_from_slice(&goal.to_le_bytes());
            s.ram[WATCHFACE_GOAL..WATCHFACE_GOAL + 2].copy_from_slice(&goal.to_le_bytes());
            s.companion.goal_dirty = false;
            s.companion.notify_goal = true;
            return call(s, SEND_GOALS, 0, 0);
        }
        let original = *s.companion.original_steps.get_or_insert_with(|| word(&s.ram, STEP_COUNT));
        let steps = s.companion.steps.unwrap_or(original);
        if s.write_bytes(STEP_DATA, &vigor(s, steps)) {
            s.companion.steps_dirty = false;
            // parse_uorb compares with STEP_COUNT before invalidating the UI.
            // Pre-writing that field makes it discard every step as a duplicate.
            // When the app is closed, use its own cache reload + widget refresh.
            s.companion.refresh_widgets = s.ram[ACTIVITY_SUBSCRIBERS] == 0;
            s.ram[WATCHFACE_STEPS..WATCHFACE_STEPS + 4].copy_from_slice(&steps.to_le_bytes());
            return call(s, PUBLISH, VIGOR, STEP_DATA);
        }
    }
    if std::mem::take(&mut s.companion.refresh_widgets) {
        return call(s, REFRESH_WIDGETS, 0, 0);
    }
    if std::mem::take(&mut s.companion.notify_goal) {
        // userprofile_write_local notifies activity pages after the watchface.
        return call(s, SEND_EVENT, ACTIVITY_CHANGED, 2);
    }
    if s.companion.link == CompanionLink::Unpaired {
        // A subscribed activity page restores its cache asynchronously.
        if s.companion.original_steps.is_some_and(|v| v == word(&s.ram, STEP_COUNT)) {
            s.companion.original_steps = None;
        }
        if s.companion.original_goal.is_some_and(|v| v == step_goal(&s.ram)) {
            s.companion.original_goal = None;
        }
    }
    if s.companion.find_requested && s.companion.find_until.is_none()
        && s.setup_request.is_none() && s.write_bytes(FIND_DATA, &find_message(true))
    {
        s.companion.find_until = Some(Instant::now() + Duration::from_secs(3));
        return call(s, FIND_HANDLER, FIND_DATA, 0);
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restored_link_only_advances_an_active_wizard_once() {
        for link in [CompanionLink::Connected, CompanionLink::Offline] {
            let mut b = Bridge::restored(link, None, None);
            assert!(!b.resume_wizard(1));
            b.pairing_task = true;
            assert!(!b.resume_wizard(0));
            assert!(b.resume_wizard(1));
            assert!(!b.resume_wizard(1));
            let mut b = b.after_reset();
            b.pairing_task = true;
            b.set_link(CompanionLink::Unpaired);
            assert!(!b.resume_wizard(1));
        }
    }

    #[test]
    fn reboot_keeps_session_data_but_discards_find_and_guest_cache() {
        let mut b = Bridge::default();
        b.set_link(CompanionLink::Connected);
        b.set_steps(3380);
        b.set_goal(9500);
        b.find(true);
        b.original_goal = Some(6000);
        b.find_until = Some(Instant::now());
        for link in [CompanionLink::Connected, CompanionLink::Offline] {
            b.set_link(link);
            let next = b.after_reset();
            assert_eq!((next.link, next.steps, next.goal), (link, Some(3380), Some(9500)));
            assert!(next.steps_dirty && next.goal_dirty && next.link_dirty);
            assert!(!next.find_requested && next.find_until.is_none() && next.original_goal.is_none());
        }
        b.set_link(CompanionLink::Unpaired);
        let next = b.after_reset();
        assert_eq!((next.steps, next.goal), (None, None));
        assert!(!next.link_dirty && !next.steps_dirty && !next.goal_dirty);
    }

    #[test]
    fn offline_keeps_activity_but_rejects_phone_commands() {
        let mut b = Bridge::default();
        b.set_link(CompanionLink::Connected);
        b.set_goal(8000);
        b.find(true);
        assert!(b.find_requested);
        b.set_link(CompanionLink::Offline);
        b.set_steps(3380);
        b.find(true);
        b.set_goal(9500);
        assert_eq!((b.steps, b.goal, b.find_requested), (Some(3380), Some(8000), false));
        b.set_link(CompanionLink::Connected);
        b.set_goal(9500);
        assert_eq!(b.goal, Some(9500));
        b.set_link(CompanionLink::Unpaired);
        b.set_steps(10);
        assert_eq!((b.steps, b.goal), (None, None));
    }

    #[test]
    fn firmware_events_encode_both_connections_and_find_modes() {
        assert!(INSTANCE + 4 <= STEP_DATA);
        assert!(STEP_DATA + 24 <= FIND_DATA);
        assert!(FIND_DATA + 52 <= BATTERY_MESSAGE);
        assert_eq!(connection_event(true)[4], 3);
        assert_eq!(connection_event(false)[4], 0);
        let start = find_message(true);
        assert_eq!(word(&start, 24) as u64, FIND_DATA + 32);
        assert_eq!(word(&start, 28), 20);
        assert_eq!(&start[32..34], &[2, 0x12]);
        assert_eq!(start[48], 0);
        assert_eq!(find_message(false)[48], 1);
    }

    #[test]
    fn confirmation_requires_the_guest_link_activity_and_reminder() {
        let mut b = Bridge::default();
        b.set_link(CompanionLink::Connected);
        b.set_steps(3380);
        b.set_goal(9500);
        b.find(true);
        assert!(!b.matches_guest([1, 2], 3380, 9500, true));
        assert!(!b.matches_guest([2, 1], 3380, 9500, true));
        assert!(!b.matches_guest([2, 2], 3280, 9500, true));
        assert!(!b.matches_guest([2, 2], 3380, 8000, true));
        assert!(!b.matches_guest([2, 2], 3380, 9500, false));
        assert!(b.matches_guest([2, 2], 3380, 9500, true));
        b.set_link(CompanionLink::Offline);
        assert!(b.matches_guest([1, 1], 3380, 9500, false));
    }

    #[test]
    fn old_stop_does_not_cancel_a_queued_restart() {
        let mut b = Bridge::default();
        b.set_link(CompanionLink::Connected);
        b.find(true);
        b.finish_find(); // previous STOP already dispatched, next START queued
        assert!(b.find_requested);
        b.find_until = Some(Instant::now());
        b.finish_find(); // firmware's stop button
        assert!(!b.find_requested);
        assert!(b.find_until.is_none());
    }

    #[test]
    fn goal_changes_are_bounded_and_unpair_clears_a_pending_find() {
        let mut b = Bridge::default();
        b.set_link(CompanionLink::Connected);
        b.set_goal(0);
        assert_eq!(b.goal, Some(1000));
        b.set_goal(u16::MAX);
        assert_eq!(b.goal, Some(20000));
        b.find(true);
        b.set_link(CompanionLink::Unpaired);
        assert!(!b.find_requested);
        assert!(b.goal_dirty);
        b.find(true);
        assert!(!b.find_requested);
    }
}

//! Virtual board power for N67CN 3.1.175 and P67CN 3.101.042.
use super::*;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(i32)] // nativeStep result, also consumed by MainActivity
pub enum PowerState {
    #[default]
    Running = 0,
    Off = 1,
    Restarting = 2,
    ShuttingDown = 3,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PowerAction { On, Off, Restart }

impl Engine {
    pub fn power_state(&self) -> PowerState { self.state.power }

    pub fn request_power(&mut self, action: PowerAction) {
        let s = &mut self.state;
        match (s.power, action) {
            (PowerState::Off, PowerAction::On) => s.power = PowerState::Restarting,
            (PowerState::Running, PowerAction::Off | PowerAction::Restart) => {
                wake_setup_ui(s);
                s.power_request = Some(action);
                s.power = PowerState::ShuttingDown;
            }
            _ => return,
        }
        eprintln!("[power] request {action:?}");
    }

    // Only run after the CPU slice returns. Drop the old mappings before
    // clearing any of their backing buffers. Keep the same imported NOR and
    // the open NAND/ROMFS file, including session writes and erased blocks.
    pub(super) fn reset_board(&mut self) -> Result<(), String> {
        self.cpu = Cpu::new();
        let old = &mut *self.state;
        old.bt.fill(0);
        old.psram.fill(0);
        old.ram.fill(0);
        let mut next = EngineState::new(EngineInit {
            ops: self.cpu.ops(),
            nor: std::mem::take(&mut old.nor),
            bt: std::mem::take(&mut old.bt),
            psram: std::mem::take(&mut old.psram),
            ram: std::mem::take(&mut old.ram),
            nand_image: std::mem::replace(&mut old.nand_image, NandSource::from_bytes(Vec::new())),
            data_pages: std::mem::take(&mut old.data_pages),
            font_path: std::mem::take(&mut old.font_path),
            log_path: old.log_path.take(),
            emit_enabled: old.emit_enabled,
            firmware: old.firmware.clone(),
        });
        next.battery_custom_percent = old.battery_custom_percent;
        next.battery_charging = old.battery_charging;
        next.battery_charge_started = old.battery_charge_started;
        next.diagnostic_files = old.diagnostic_files;
        next.custom_time = old.custom_time;
        next.hci_count = old.hci_count;
        next.companion = old.companion.after_reset();
        next.storage_revision = old.storage_revision;
        next.installer = old.installer.after_reset();
        *old = next;
        self.attach()?;
        self.state.booted = true;
        eprintln!("[power] boot base={:#x}", self.state.firmware.profile.base);
        Ok(())
    }
}

pub(super) fn configure(uc: &mut Cpu, ud: *mut c_void, board: Board) {
    must_write(uc, SETUP_RETURN, &0x4770u16.to_le_bytes());
    must_write(uc, PANEL_TAG, b"n67sim\0");
    add_code(uc, setup_page_hook, ud, SETUP_RETURN);
    if board == Board::P67 {
        // The loader copies lv_timer_handler from NOR 0xc16d260 into PSRAM.
        add_code(uc, setup_page_hook, ud, 0x1c05fe20);
        add_code(uc, system_command, ud, 0xc240398);
    } else {
        add_code(uc, system_command, ud, 0xc10646c);
    }
}

// A host button uses the same MiWear routines as a confirmed settings action.
// Run between redraws, with the UI task's registers restored on return.
pub(super) fn dispatch(s: &mut EngineState) -> bool {
    if s.screen_frames == 0 || !s.lcd.started { return false; }
    if s.power_request.is_some() && s.installer.files.prepare_shutdown() {
        // Leave the request queued until close/cleanup have returned.
        return files::dispatch(s);
    }
    let Some(action) = s.power_request.take() else { return false };
    let pc = match (s.firmware.profile.board, action) {
        (Board::N67, PowerAction::Off) => 0xc44cd48,
        (Board::N67, PowerAction::Restart) => 0xc44cce4,
        (Board::P67, PowerAction::Off) => 0xca6ea9c,
        (Board::P67, PowerAction::Restart) => 0xca6ea38,
        (_, PowerAction::On) => return false,
    };
    s.setup_saved = Some(s.read_regs());
    s.ops.reg_write(reg::R0, PANEL_TAG);
    s.ops.reg_write(reg::R1, 0);
    s.ops.reg_write(reg::LR, SETUP_RETURN | 1);
    s.ops.reg_write(reg::PC, pc | 1);
    true
}

// Unpaired N67 may sleep until ship-mode shutdown. Wake the UI task in
// the wizard's unused rounded corner before scheduling a guest call.
pub(super) fn wake_setup_ui(s: &mut EngineState) {
    if s.firmware.full_support() && s.panel_lock && s.companion.link == CompanionLink::Unpaired
        && matches!(s.ram[s.wizard_address() as usize - 0x20000000], 0 | 1) && !s.pointer.pressed
        && !s.touch_work_pending && s.touch_queue.is_empty()
    {
        for event in [0x02, 0x08] {
            s.touch_queue.push(TouchReport { event, x: 1, y: 1 });
        }
    }
}

fn terminal_command(command: &[u8]) -> Option<PowerState> {
    match command {
        b"poweroff" | b"poweroff 1" | b"poweroff 2" => Some(PowerState::Off),
        b"reboot" | b"reboot 0" => Some(PowerState::Restarting),
        _ => None,
    }
}

// NuttX system() is reached after MiWear's display, service and property
// cleanup. Leave unrelated shell commands and recovery modes to the guest.
unsafe extern "C" fn system_command(_: CpuHandle, _: u64, _: u32, data: *mut c_void) {
    let s = &mut *data.cast::<EngineState>();
    let cmd = s.read_c_string(s.ops.reg_read(reg::R0), 16);
    if let Some(state) = terminal_command(&cmd) {
        eprintln!("[power] guest {} -> {state:?}", String::from_utf8_lossy(&cmd));
        s.power = state;
        s.installer.interrupted();
        s.ops.emu_stop();
    }
}

#[test]
fn only_terminal_commands_change_power() {
    assert_eq!(terminal_command(b"poweroff"), Some(PowerState::Off));
    assert_eq!(terminal_command(b"poweroff 1"), Some(PowerState::Off));
    assert_eq!(terminal_command(b"reboot 0"), Some(PowerState::Restarting));
    for other in [b"reboot recovery".as_slice(), b"reboot restore", b"offline_log stop", b"poweroff?", b"ASSERT"] {
        assert_eq!(terminal_command(other), None);
    }
}

//! eframe GUI for the 336x480 virtual band display.
//!
//! Threading contract:
//! - Each engine owns the receiver returned by GuiHub::for_device and handles its own input.
//! - The engine thread (or any producer) calls GuiHub::offer_frame with a tightly packed
//!   336 x 480 x 3 byte BGR frame.
//! - The GUI thread owns eframe. Each GUI pass locks the shared frame only long enough to
//!   copy the newest frame. The mutex-protected frame is a one-slot queue: a newer frame
//!   replaces an unread older frame, matching the max-size-one frame queue in simulator.py.
//! - seq increases for every changed frame and is used to avoid rebuilding the egui texture
//!   when no new frame arrived.
//! - Touch events are sent through an unbounded std mpsc channel. The GUI never waits for
//!   the engine; if the receiver is gone, events are simply dropped.

use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc, Mutex,
    },
    time::{Duration, Instant},
};

use eframe::{
    egui::{
        self, Button, Color32, ColorImage, Context, Key, Pos2, Rect, RichText, Sense,
        TextureHandle, TextureOptions, Ui, Vec2, ViewportBuilder, ViewportCommand,
    },
    App, NativeOptions,
};
use n67_core::firmware::{Board, Firmware, Support};
use n67_core::engine::{InstallStatus, PowerAction, PowerState};

mod workspace;
pub(crate) use workspace::run_gui;

pub const SCREEN_W: usize = 336;
pub const SCREEN_H: usize = 480;
pub const FRAME_BYTES: usize = SCREEN_W * SCREEN_H * 3;

pub const EV_DOWN: u8 = 0x02;
pub const EV_MOVE: u8 = 0x04;
pub const EV_UP: u8 = 0x08;

const DEFAULT_WINDOW_W: f32 = 420.0;
const DEFAULT_WINDOW_H: f32 = 600.0;
const TOOLBAR_W: f32 = 300.0;
const REPAINT_AFTER: Duration = Duration::from_millis(33);
const APP_CLEAR_GRACE: Duration = Duration::from_millis(140);
// An unfamiliar firmware or a very dark face may never set install_ready.
const RESUME_TIMEOUT: Duration = Duration::from_secs(12);

// Ferry can clear the LCD while switching from the launcher to the first page.
// Keep the last texture briefly, without delaying input or nonblank frames.
fn defer_blank(tap: Option<Instant>, blank: Option<Instant>, now: Instant) -> bool {
    tap.zip(blank).is_some_and(|(tap, blank)| {
        blank >= tap && blank.duration_since(tap) < Duration::from_secs(1)
            && now.saturating_duration_since(blank) < APP_CLEAR_GRACE
    })
}

/// Latest complete BGR frame produced by the firmware engine.
#[derive(Debug)]
pub struct FrameBuf {
    /// Immutable BGR pixels, shared with the producer and displayed frame.
    shared: Option<Arc<Vec<u8>>>,
    /// Monotonically increasing producer sequence number.
    pub seq: u64,
    power: PowerState,
    install_ready: bool,
    blank_since: Option<Instant>,
    cleared_at: u64,
}

impl Default for FrameBuf {
    fn default() -> Self {
        Self {
            shared: None,
            seq: 0,
            power: PowerState::Running,
            install_ready: false,
            blank_since: None,
            cleared_at: 0,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TimeSetting {
    Host,
    Custom(i64),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BatterySetting {
    Host,
    Custom(u8),
    Charging(u8),
}

/// Event sent from the GUI thread to the firmware engine.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GuiEvent {
    ReturnToLauncher,
    SaveAndClose,
    DiscardAndClose,
    Install(Arc<n67_core::package::Package>),
    Files(n67_core::engine::files::Request),
    CancelFileTransfer,
    Power(PowerAction),
    Link(n67_core::engine::CompanionLink),
    Steps(u32),
    Goal(u16),
    Find(bool),
    Touch { x: i32, y: i32, event: u8 },
    Time(TimeSetting),
    Battery(BatterySetting),
}

#[derive(Debug, Default)]
struct CompanionFeedback {
    pending: usize,
    finding: bool,
    battery: Option<(u8, bool)>,
}

#[derive(Debug, Default)]
struct SaveFeedback {
    last: Option<Result<String, String>>,
    close_error: Option<String>,
    returned: bool,
}

/// Shared handles connecting the engine and GUI threads.
#[derive(Clone)]
pub struct GuiHub {
    pub(crate) id: u64,
    pub(crate) log: crate::logs::LogBuffer,
    frame: Arc<Mutex<FrameBuf>>,
    events: mpsc::Sender<GuiEvent>,
    close_requested: Arc<AtomicBool>,
    visible: Arc<AtomicBool>,
    feedback: Arc<Mutex<CompanionFeedback>>,
    install: Arc<Mutex<InstallStatus>>,
    file_result: Arc<Mutex<Option<n67_core::engine::files::Response>>>,
    saves: Arc<Mutex<SaveFeedback>>,
    repaint_ctx: Arc<Mutex<Option<Context>>>,
}

impl GuiHub {
    #[cfg(test)]
    pub fn new() -> (Self, mpsc::Receiver<GuiEvent>) {
        Self::for_device(1, Default::default())
    }

    /// Creates the shared frame slot and touch-event channel.
    ///
    /// The returned receiver must be consumed on the engine thread. Cloning the
    /// hub gives producers the same frame slot and event sender.
    fn for_device(id: u64, log: crate::logs::LogBuffer) -> (Self, mpsc::Receiver<GuiEvent>) {
        let (events, receiver) = mpsc::channel();
        (
            Self {
                id,
                log,
                frame: Arc::new(Mutex::new(FrameBuf::default())),
                events,
                close_requested: Arc::new(AtomicBool::new(false)),
                visible: Arc::new(AtomicBool::new(true)),
                feedback: Arc::default(),
                install: Arc::default(),
                file_result: Arc::default(),
                saves: Arc::default(),
                repaint_ctx: Arc::new(Mutex::new(None)),
            },
            receiver,
        )
    }

    /// Replaces the one-slot frame queue with a new BGR frame.
    ///
    /// Panics if the frame length is not exactly FRAME_BYTES. This is an
    /// engine contract violation, not a recoverable GUI error.
    pub fn offer_frame(&self, bgr: Arc<Vec<u8>>, install_ready: bool) {
        assert_eq!(
            bgr.len(),
            FRAME_BYTES,
            "BGR frame must contain exactly {} bytes",
            FRAME_BYTES
        );
        let mut frame = self
            .frame
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // The engine hands out the same Arc while the screen is unchanged;
        // pointer equality avoids a 483 KB memcmp on every 60 Hz publish.
        if frame.install_ready == install_ready
            && frame.shared.as_ref().is_some_and(|prev| Arc::ptr_eq(prev, &bgr))
        {
            return;
        }
        if frame.install_ready == install_ready && frame.shared.as_deref() == Some(bgr.as_ref()) {
            frame.shared = Some(bgr);
            return;
        }
        frame.blank_since = (install_ready && bgr.iter().all(|&v| v == 0)).then(Instant::now);
        frame.install_ready = install_ready;
        frame.seq = frame.seq.wrapping_add(1);
        frame.shared = Some(bgr);
        drop(frame);

        // A background board still publishes its latest frame. Only the visible
        // display should drive the window's refresh rate.
        if self.visible.load(Ordering::Relaxed) { self.request_repaint(); }
    }

    /// Requests that this device close at the next update pass.
    pub fn request_close(&self) {
        self.close_requested.store(true, Ordering::Release);
        self.request_repaint();
    }

    pub fn reset_session(&self) {
        *self.frame.lock().unwrap() = FrameBuf::default();
        *self.feedback.lock().unwrap() = CompanionFeedback::default();
        *self.install.lock().unwrap() = InstallStatus::Idle;
        self.file_result.lock().unwrap().take();
        *self.saves.lock().unwrap() = SaveFeedback::default();
    }

    pub fn return_to_launcher(&self) {
        self.saves.lock().unwrap().returned = true;
        self.request_repaint();
    }

    pub fn set_save_status(&self, result: Result<String, String>) {
        match &result {
            Ok(message) => println!("[save] {message}"),
            Err(reason) => eprintln!("[save] 保存失败：{reason}"),
        }
        self.saves.lock().unwrap().last = Some(result);
        self.request_repaint();
    }

    pub fn close_failed(&self, reason: String) {
        self.saves.lock().unwrap().close_error = Some(reason);
        self.request_repaint();
    }

    pub fn set_power(&self, power: PowerState) {
        let mut frame = self.frame.lock().unwrap();
        frame.power = power;
        if power != PowerState::Running {
            frame.install_ready = false;
            frame.blank_since = None;
        }
        if matches!(power, PowerState::Off | PowerState::Restarting) {
            frame.shared = None;
            frame.seq += 1;
            frame.cleared_at = frame.seq;
            self.feedback.lock().unwrap().finding = false;
            let mut install = self.install.lock().unwrap();
            if matches!(*install, InstallStatus::Working { .. }) {
                *install = InstallStatus::Failed("安装已被关机或重启中断，请重试".into());
            }
        }
        drop(frame);
        self.request_repaint();
    }

    pub fn set_battery_state(&self, battery: Option<(u8, bool)>) {
        let mut feedback = self.feedback.lock().unwrap();
        if feedback.battery == battery {
            return;
        }
        feedback.battery = battery;
        drop(feedback);
        self.request_repaint();
    }

    pub(super) fn battery_state(&self) -> Option<(u8, bool)> {
        self.feedback.lock().unwrap().battery
    }

    pub fn finish_files(&self, result: n67_core::engine::files::Response) {
        *self.file_result.lock().unwrap() = Some(result);
        self.request_repaint();
    }

    pub(super) fn take_files(&self) -> Option<n67_core::engine::files::Response> {
        self.file_result.lock().unwrap().take()
    }

    pub(super) fn submit_files(&self, request: n67_core::engine::files::Request) {
        if self.events.send(GuiEvent::Files(request)).is_err() {
            self.finish_files(Err("手环引擎已断开".into()));
        }
    }

    pub(super) fn cancel_file_transfer(&self) {
        let _ = self.events.send(GuiEvent::CancelFileTransfer);
    }

    pub fn set_install_status(&self, status: InstallStatus) {
        *self.install.lock().unwrap() = status;
        self.request_repaint();
    }

    pub(super) fn install_status(&self) -> InstallStatus {
        self.install.lock().unwrap().clone()
    }

    pub(super) fn submit_install(&self, package: Arc<n67_core::package::Package>) {
        let frame = self.frame.lock().unwrap();
        let mut status = self.install.lock().unwrap();
        if !frame.install_ready || frame.power != PowerState::Running || matches!(*status, InstallStatus::Working { .. }) {
            return;
        }
        *status = if self.events.send(GuiEvent::Install(package)).is_ok() {
            InstallStatus::Working { percent: 0, message: "等待手环响应…".into() }
        } else {
            InstallStatus::Failed("手环引擎已断开".into())
        };
    }

    fn send_companion(&self, event: GuiEvent) {
        let mut feedback = self.feedback.lock().unwrap();
        if self.events.send(event).is_ok() {
            feedback.pending += 1;
        } else {
            self.request_close();
        }
    }

    pub fn confirm_companion(&self, applied: usize, finding: bool) {
        let mut feedback = self.feedback.lock().unwrap();
        feedback.pending -= applied;
        feedback.finding = finding;
        drop(feedback);
        self.request_repaint();
    }

    pub(crate) fn should_close(&self) -> bool {
        self.close_requested.load(Ordering::Acquire)
    }

    fn set_repaint_ctx(&self, ctx: Context) {
        let mut slot = self
            .repaint_ctx
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *slot = Some(ctx);
    }

    fn request_repaint(&self) {
        let ctx = self
            .repaint_ctx
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        if let Some(ctx) = ctx {
            ctx.request_repaint();
        }
    }
}

#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
enum Tool {
    Connection,
    Power,
    Activity,
    Time,
    Install,
    Files,
}

// The same menu defines the visible controls, their order and their shortcuts.
fn tools(support: Support) -> &'static [(Tool, &'static str, Key)] {
    const ALL: &[(Tool, &str, Key)] = &[
        (Tool::Connection, "模拟连接", Key::F6), (Tool::Power, "电源", Key::F7),
        (Tool::Activity, "运动数据", Key::F8), (Tool::Time, "时间", Key::F9),
        (Tool::Install, "应用与表盘", Key::F10), (Tool::Files, "文件管理", Key::F12),
    ];
    match support {
        Support::Full => ALL,
        Support::Compatible => &ALL[..4], // No native installer or file hooks.
    }
}

pub(super) fn section(ui: &mut Ui, title: &str, body: impl FnOnce(&mut Ui)) {
    egui::Frame::new()
        .fill(Color32::from_rgb(34, 38, 45))
        .corner_radius(10)
        .inner_margin(12)
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 10.;
            ui.label(RichText::new(title).size(16.).color(Color32::WHITE));
            body(ui);
        });
}

pub(super) fn action(ui: &mut Ui, label: &str) -> bool {
    ui.add_sized([ui.available_width(), 36.], Button::new(RichText::new(label).size(14.)))
        .clicked()
}

struct SimulatorApp {
    firmware: Firmware,
    picker: Option<crate::saves::Picker>,
    in_session: bool,
    save_name: Option<String>,
    closing: bool,
    startup: std::path::PathBuf,
    power: PowerState,
    cleared_at: u64,
    active_tool: Option<Tool>,
    companion: crate::companion::Companion,
    device: crate::companion::DeviceSettings,
    installer: crate::installer::Installer,
    files: crate::files::Manager,
    hub: GuiHub,
    previous: Arc<Vec<u8>>,
    skip_boot: bool,
    waiting_for_ui: Option<Instant>,
    boot_fade: Option<BootFade>,
    scroll: Option<Scroll>,
    smooth: bool,
    trace: bool,
    texture: Option<TextureHandle>,
    last_rendered_seq: Option<u64>,
    primary_down: bool,
    pending_drag_frame: bool,
    press_origin: Option<(i32, i32)>,
    last_tap: Option<Instant>,
    last_touch: Option<(i32, i32)>,
    // raw_input_hook runs before ui(), so reuse the last laid-out display rect.
    current_screen_rect: Rect,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PointerAction {
    Move,
    Press,
    Release,
    Gone,
}

impl SimulatorApp {
    fn new(hub: GuiHub, firmware: Firmware) -> Self {
        Self {
            picker: None,
            in_session: false,
            save_name: None,
            closing: false,
            startup: Default::default(),
            power: PowerState::Running,
            cleared_at: 0,
            active_tool: Some(tools(firmware.support())[0].0),
            firmware,
            companion: Default::default(),
            device: Default::default(),
            installer: Default::default(),
            files: Default::default(),
            hub,
            previous: Arc::default(),
            skip_boot: std::env::var("N67_SKIP_BOOT").as_deref() != Ok("0"),
            waiting_for_ui: None,
            boot_fade: None,
            scroll: None,
            smooth: std::env::var("N67_SMOOTH_SCROLL").as_deref() != Ok("0"),
            trace: std::env::var_os("N67_DISPLAY_STATS").is_some(),
            texture: None,
            // Sequence zero is the empty slot before the first firmware frame.
            last_rendered_seq: Some(0),
            primary_down: false,
            pending_drag_frame: false,
            press_origin: None,
            last_tap: None,
            last_touch: None,
            current_screen_rect: Rect::from_min_size(
                Pos2::ZERO,
                Vec2::new(DEFAULT_WINDOW_W, DEFAULT_WINDOW_H),
            ),
        }
    }

    fn start_session(&mut self, started: crate::saves::Started) {
        self.in_session = true;
        self.save_name = started.name;
        self.device.restore(&started.device);
        self.companion.restore(&started.device);
        self.reset_display();
    }

    fn sync_session(&mut self) {
        if self.picker.is_none() { return; }
        if self.in_session {
            if !std::mem::take(&mut self.hub.saves.lock().unwrap().returned) { return; }
            // Release session-only UI state, including package previews, old
            // textures and pointer gestures, before showing the next device.
            let mut app = Self::new(self.hub.clone(), self.firmware.clone());
            app.startup = std::mem::take(&mut self.startup);
            app.picker = self.picker.take();
            app.picker.as_mut().unwrap().reset();
            *self = app;
        } else if let Some(started) = self.picker.as_mut().unwrap().poll() {
            self.start_session(started);
        }
    }

    // Keep the window alive until the engine has atomically saved the last
    // state. A blocked or failed write must never silently discard changes.
    fn begin_close(&mut self) {
        if self.closing { return; }
        // The save prompt consumes the physical release, even if the user later cancels.
        self.handle_pointer(PointerAction::Gone, Pos2::ZERO, Rect::NOTHING);
        self.closing = true;
        if self.save_name.is_none() || self.hub.events.send(GuiEvent::SaveAndClose).is_err() {
            self.hub.request_close();
        }
    }

    fn handle_close(&mut self, ui: &mut Ui) -> bool {
        if !self.closing { return false; }
        let error = self.hub.saves.lock().unwrap().close_error.clone();
        if let Some(error) = error {
            ui.add_space(40.);
            ui.vertical_centered(|ui| {
                ui.set_max_width(420.);
                ui.heading("尚未保存最新数据");
                ui.add_space(12.);
                ui.colored_label(Color32::LIGHT_RED, error);
                ui.label("上次成功保存的数据仍会保留。");
                ui.add_space(16.);
                if action(ui, "返回模拟器") {
                    self.hub.saves.lock().unwrap().close_error = None;
                    self.closing = false;
                }
                if ui.button("不保存并退出").clicked() {
                    let _ = self.hub.events.send(GuiEvent::DiscardAndClose);
                }
            });
        } else {
            ui.centered_and_justified(|ui| ui.label("正在保存手环数据…"));
        }
        ui.ctx().request_repaint_after(REPAINT_AFTER);
        true
    }

    fn reset_display(&mut self) {
        self.files = Default::default();
        self.hub.take_files();
        self.texture = None;
        self.scroll = None;
        self.previous = Arc::default();
        self.primary_down = false;
        self.press_origin = None;
        self.last_tap = None;
        self.last_touch = None;
        self.pending_drag_frame = false;
        self.boot_fade = None;
        self.waiting_for_ui = None;
        if self.firmware.profile.board == Board::P67 || self.power != PowerState::Running { return; }
        if self.firmware.full_support() && self.skip_boot && self.companion.state().0 != n67_core::engine::CompanionLink::Unpaired {
            self.waiting_for_ui = Some(Instant::now());
            return;
        }
        self.boot_fade = (std::env::var("N67_BOOT_FADE").as_deref() != Ok("0")).then(|| {
            let mut fade = BootFade::new();
            fade.sequence = BootSequence::load(&self.startup);
            fade
        });
    }

    fn send_touch(&self, point: (i32, i32), event: u8) -> bool {
        self.hub
            .events
            .send(GuiEvent::Touch {
                x: point.0,
                y: point.1,
                event,
            })
            .is_ok()
    }

    fn toggle_tool(&mut self, tool: Tool) {
        self.active_tool = (self.active_tool != Some(tool)).then_some(tool);
    }

    fn send_move(&mut self, point: (i32, i32)) {
        if self.last_touch != Some(point) && self.send_touch(point, EV_MOVE) {
            self.last_touch = Some(point);
            self.pending_drag_frame = true;
        }
    }

    fn layout_window(&mut self, ui: &mut Ui) {
        use egui::{Align, Layout, UiBuilder};
        let bounds = ui.max_rect();
        let split = bounds.right() - TOOLBAR_W.min(bounds.width() * 0.6);
        let band = Rect::from_min_max(bounds.min, Pos2::new(split, bounds.bottom()));
        let sidebar = Rect::from_min_max(Pos2::new(split, bounds.top()), bounds.max);
        self.current_screen_rect = display_rect(band);
        ui.painter().rect_filled(band, 0., Color32::BLACK);
        ui.painter()
            .rect_filled(sidebar, 0., Color32::from_rgb(24, 26, 30));
        ui.allocate_rect(band, Sense::hover());
        ui.scope_builder(
            UiBuilder::new()
                .id_salt("simulator-tools")
                .max_rect(sidebar.shrink(14.)),
            |ui| {
                ui.set_clip_rect(sidebar);
                let visuals = ui.visuals_mut();
                visuals.widgets.noninteractive.fg_stroke.color = Color32::from_gray(230);
                visuals.widgets.inactive.weak_bg_fill = Color32::from_rgb(48, 54, 64);
                visuals.widgets.hovered.weak_bg_fill = Color32::from_rgb(60, 70, 83);
                visuals.selection.bg_fill = Color32::from_rgb(25, 87, 126);
                visuals.selection.stroke.color = Color32::from_rgb(125, 207, 255);
                ui.spacing_mut().item_spacing = egui::vec2(8., 10.);
                ui.spacing_mut().button_padding = egui::vec2(8., 5.);
                ui.horizontal(|ui| {
                    ui.label(RichText::new(if self.save_name.is_some() { "模拟器工具" } else { "临时启动 · 不保存" }).size(17.));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.label(RichText::new(self.firmware.profile.code).color(Color32::from_gray(155)))
                            .on_hover_text(self.firmware.to_string());
                        if self.waiting_for_ui.is_some() { ui.weak("正在恢复表盘…"); }
                    });
                });
                if let Some(name) = &self.save_name {
                    let last = self.hub.saves.lock().unwrap().last.clone();
                    ui.horizontal(|ui| {
                        let (message, color) = match &last {
                            Some(Ok(msg)) => (msg.as_str(), Color32::LIGHT_GREEN),
                            Some(Err(_)) => ("保存失败 · 查看原因", Color32::LIGHT_RED),
                            None => ("自动保存", Color32::LIGHT_BLUE),
                        };
                        let label = ui.label(RichText::new(message).size(12.).color(color));
                        if let Some(Err(reason)) = last { label.on_hover_text(reason); }
                        ui.add(egui::Label::new(name).truncate()).on_hover_text(name);
                    });
                }
                if self.power != PowerState::Running {
                    if self.power == PowerState::Off {
                        section(ui, "手环已关机", |ui| {
                            if action(ui, "开机  F7") {
                                let _ = self.hub.events.send(GuiEvent::Power(PowerAction::On));
                            }
                            if self.picker.is_some() {
                                if action(ui, "返回启动器") {
                                    let _ = self.hub.events.send(GuiEvent::ReturnToLauncher);
                                }
                                ui.weak(if self.save_name.is_some() {
                                    "返回后可切换存档。"
                                } else {
                                    "返回后将清空本次临时数据。"
                                });
                            }
                        });
                    } else {
                        ui.label(if self.power == PowerState::Restarting { "正在开机…" } else { "正在关闭手环系统…" });
                    }
                    return;
                }
                // Give the file list the full sidebar and keep its navigation outside the scroll area.
                if self.active_tool == Some(Tool::Files) && self.hub.frame.lock().unwrap().install_ready {
                    if self.files.show(ui, &self.hub, self.firmware.profile.board) {
                        self.active_tool = None;
                    }
                    return;
                }
                for row in tools(self.firmware.support()).chunks(2) {
                    ui.horizontal(|ui| {
                        let gap = ui.spacing().item_spacing.x;
                        let width = (ui.available_width() + gap) / row.len() as f32 - gap;
                        for &(id, label, key) in row {
                            let button = Button::new(RichText::new(label).size(14.))
                                .shortcut_text(key.name())
                                .selected(self.active_tool == Some(id))
                                .corner_radius(7);
                            if ui.add_sized([width, 36.], button).clicked() {
                                self.toggle_tool(id);
                            }
                        }
                    });
                }
                ui.separator();
                let Some(tool) = self.active_tool else {
                    ui.weak("选择上方工具展开操作面板");
                    return;
                };
                // Keep navigation fixed and remember each panel's own scroll position.
                egui::ScrollArea::vertical()
                    .id_salt(tool)
                    .auto_shrink([false, false])
                    .show(ui, |ui| self.show_tool(ui, tool));
            },
        );
        if let Some(time) = self.device.take_time_update(self.active_tool != Some(Tool::Time)) {
            let _ = self.hub.events.send(GuiEvent::Time(time));
        }
    }

    fn show_tool(&mut self, ui: &mut Ui, tool: Tool) {
        match tool {
            Tool::Files => {
                ui.strong("手环文件");
                ui.weak("请等待手环启动完成。");
            }
            Tool::Install => {
                let ready = self.hub.frame.lock().unwrap().install_ready;
                self.installer.show(ui, &self.hub, ready);
            }
            Tool::Power => {
                section(ui, "手环电源", |ui| {
                    ui.add_enabled_ui(!self.previous.is_empty(), |ui| {
                        for (label, command) in [("重启手环", PowerAction::Restart), ("关闭手环", PowerAction::Off)] {
                            if action(ui, label) {
                                let _ = self.hub.events.send(GuiEvent::Power(command));
                            }
                        }
                    });
                    ui.weak("关机后窗口会保留，按 F7 可再次开机。");
                });
                if let Some((percent, charging)) = self.hub.battery_state() {
                    self.device.sync_battery(percent, charging);
                }
                let old_battery = self.device.battery_setting();
                self.device.show_battery(ui);
                let battery = self.device.battery_setting();
                if battery != old_battery {
                    let _ = self.hub.events.send(GuiEvent::Battery(battery));
                }
            }
            Tool::Time => self.device.show_time(ui),
            Tool::Connection | Tool::Activity => self.show_companion(ui, tool),
        }
    }

    fn show_companion(&mut self, ui: &mut Ui, tool: Tool) {
        use n67_core::engine::CompanionLink;
        let pending = {
            let feedback = self.hub.feedback.lock().unwrap();
            // Never let a late dismissal override a newer START.
            if feedback.pending == 0 {
                self.companion.set_finding(feedback.finding);
            }
            feedback.pending != 0
        };
        let before = self.companion.state();
        if tool == Tool::Connection {
            self.companion.show_connection(ui, self.firmware.profile.name, pending);
        } else if before.0 == CompanionLink::Unpaired {
            section(ui, "手环尚未配对", |ui| {
                ui.label("配对后可以模拟行走、调整步数目标并同步数据。");
                if action(ui, "前往模拟连接") {
                    self.active_tool = Some(Tool::Connection);
                }
            });
        } else {
            self.companion.show_activity(ui, pending);
        }
        let (link, steps, goal, finding) = self.companion.state();
        let sync = self.companion.take_sync_request();
        if before.0 != link {
            self.hub.send_companion(GuiEvent::Link(link));
        }
        if link != CompanionLink::Unpaired && (before.1 != steps || sync) {
            self.hub.send_companion(GuiEvent::Steps(steps));
        }
        if link == CompanionLink::Connected && (before.2 != goal || sync) {
            self.hub.send_companion(GuiEvent::Goal(goal as u16));
        }
        if link == CompanionLink::Connected && before.3 != finding {
            self.hub.send_companion(GuiEvent::Find(finding));
        }
    }

    fn handle_pointer(&mut self, action: PointerAction, pos: Pos2, screen_rect: Rect) {
        if self.power != PowerState::Running || self.waiting_for_ui.is_some() { return; }
        match action {
            PointerAction::Move => {
                if self.primary_down {
                    if let Some(point) = pointer_to_firmware(pos, screen_rect) {
                        self.send_move(point);
                    }
                }
            }
            PointerAction::Press => {
                if !self.primary_down {
                    if let Some(point) = pointer_to_firmware(pos, screen_rect) {
                        if self.send_touch(point, EV_DOWN) {
                            self.last_tap = None;
                            self.primary_down = true;
                            self.press_origin = Some(point);
                            self.last_touch = Some(point);
                        }
                    }
                }
            }
            PointerAction::Release => {
                if self.primary_down {
                    let point = pointer_to_firmware(pos, screen_rect).or(self.last_touch);
                    if let Some(point) = point {
                        let drag = self.press_origin.is_some_and(|(x, y)| {
                            (point.1 - y).abs().max((point.0 - x).abs()) >= 8
                        });
                        if self.last_touch != Some(point) && drag {
                            self.send_move(point);
                        }
                        if self.send_touch(point, EV_UP) && self.firmware.profile.board == Board::N67 && !drag {
                            self.last_tap = Some(Instant::now());
                        }
                    }
                    self.primary_down = false;
                    self.last_touch = None;
                }
            }
            PointerAction::Gone => {
                if self.primary_down {
                    if let Some(point) = self.last_touch {
                        let _ = self.send_touch(point, EV_UP);
                    }
                    self.primary_down = false;
                    self.last_touch = None;
                }
            }
        }
        if !self.primary_down {
            self.press_origin = None;
        }
    }
}

impl App for SimulatorApp {
    fn raw_input_hook(
        &mut self,
        _ctx: &eframe::egui::Context,
        raw_input: &mut eframe::egui::RawInput,
    ) {
        if (self.picker.is_some() && !self.in_session) || self.closing { return; }
        let screen_rect = self.current_screen_rect;
        if self.firmware.full_support() && self.power == PowerState::Running && !raw_input.dropped_files.is_empty() {
            if self.active_tool == Some(Tool::Files) {
                self.files.drop_files(&raw_input.dropped_files);
            } else {
                self.active_tool = Some(Tool::Install);
                self.installer.drop_files(&raw_input.dropped_files, &self.hub);
            }
        }
        use egui::{Event, PointerButton};
        for event in &raw_input.events {
            match *event {
                Event::Key { key, pressed: true, repeat: false, .. } => {
                    if self.power == PowerState::Off && key == Key::F7 {
                        let _ = self.hub.events.send(GuiEvent::Power(PowerAction::On));
                    } else if self.power == PowerState::Running {
                        if key == Key::Escape {
                            self.active_tool = None;
                        } else if let Some(&(tool, _, _)) = tools(self.firmware.support()).iter().find(|t| t.2 == key) {
                            self.toggle_tool(tool);
                        }
                    }
                }
                // File rows handle secondary clicks on release. Don't switch tools on press.
                Event::PointerButton { pos, button: PointerButton::Secondary, pressed: true, .. }
                    if self.power == PowerState::Running
                        && (self.active_tool != Some(Tool::Files) || screen_rect.contains(pos)) =>
                {
                    self.toggle_tool(tools(self.firmware.support())[0].0);
                }
                Event::PointerMoved(pos) => {
                    self.handle_pointer(PointerAction::Move, pos, screen_rect);
                }
                Event::PointerButton {
                    pos,
                    button: PointerButton::Primary,
                    pressed,
                    ..
                } => {
                    let action = if pressed {
                        PointerAction::Press
                    } else {
                        PointerAction::Release
                    };
                    self.handle_pointer(action, pos, screen_rect);
                }
                Event::PointerGone => {
                    self.handle_pointer(PointerAction::Gone, Pos2::ZERO, screen_rect);
                }
                _ => {}
            }
        }
    }

    fn ui(&mut self, ui: &mut eframe::egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        if self.hub.should_close() { return; }
        self.sync_session();
        if self.handle_close(ui) { return; }
        if !self.in_session {
            if let Some(picker) = &mut self.picker {
                picker.show(ui);
                return;
            }
        }

        let (power, cleared_at, ui_ready, newest) = {
            let frame = self
                .hub
                .frame
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let changed = self.last_rendered_seq != Some(frame.seq) && frame.seq != frame.cleared_at;
            let defer = changed && defer_blank(self.last_tap, frame.blank_since, Instant::now());
            if defer {
                ctx.request_repaint_after(REPAINT_AFTER);
            }
            let newest = if changed && !defer {
                frame.shared.clone().map(|pixels| (frame.seq, pixels))
            } else { None };
            (frame.power, frame.cleared_at, frame.install_ready, newest)
        };
        let powered_on = power == PowerState::Running && self.power != PowerState::Running;
        self.power = power;
        // The engine can complete a reset between two GUI passes.
        if self.cleared_at != cleared_at || powered_on {
            self.cleared_at = cleared_at;
            self.reset_display();
            self.companion.set_finding(false);
        }

        // The install gate opens on the first UI beyond the centred boot logo.
        // Do not consume a hidden sequence: a static face may have no successor.
        if let Some(start) = self.waiting_for_ui {
            let remaining = RESUME_TIMEOUT.saturating_sub(start.elapsed());
            if ui_ready || remaining.is_zero() {
                self.waiting_for_ui = None;
            } else {
                ctx.request_repaint_after(remaining);
            }
        }
        if let Some((seq, bgr)) = newest.filter(|_| self.waiting_for_ui.is_none()) {
            // A fade renders intermediate pixels and a scroll uses a taller
            // texture. Neither is a valid base for a partial screen upload.
            let plain = self.boot_fade.is_none() && self.scroll.is_none();
            if let Some(fade) = &mut self.boot_fade {
                if !fade.retarget(&bgr) {
                    if self.trace {
                        crate::logged(&self.hub.log, || eprintln!(
                            "[boot-fade] updates={} active_ms={}",
                            fade.updates,
                            fade.active.as_millis()
                        ));
                    }
                    self.boot_fade = None;
                }
            }
            // On reversal restart from the viewport actually presented, not
            // the previous animation's destination. Never expose unknown rows.
            // A quick flick can finish between two firmware frames.
            let direct = std::mem::take(&mut self.pending_drag_frame) || self.primary_down;
            self.scroll = if !direct && self.smooth && self.boot_fade.is_none() {
                let visible = self
                    .scroll
                    .as_ref()
                    .map_or(self.previous.as_slice(), Scroll::visible);
                Scroll::between(visible, &bgr)
            } else {
                None
            };
            self.last_rendered_seq = Some(seq);
            if self.boot_fade.is_none() {
                let pixels = self.scroll.as_ref().map_or(bgr.as_slice(), |s| &s.strip);
                let can_patch = plain && self.scroll.is_none() && self.previous.len() == FRAME_BYTES;
                if let (true, Some(tex)) = (can_patch, &mut self.texture) {
                    update_rows(tex, &self.previous, pixels);
                } else {
                    set_image(&ctx, &mut self.texture, pixels);
                }
            }
            self.previous = bgr;
        }
        if let Some(fade) = &mut self.boot_fade {
            if fade.running {
                let changed = fade.advance(&self.previous);
                if self.texture.is_none() {
                    set_image(&ctx, &mut self.texture, &fade.current);
                } else if changed {
                    let patch = ColorImage::from_gray_iter([128, 144], logo_pixels(&fade.current));
                    self.texture.as_mut().unwrap().set_partial(
                        [104, 168],
                        patch,
                        TextureOptions::NEAREST,
                    );
                }
                ctx.request_repaint();
            }
        }

        let mut uv = Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0));
        if let Some(scroll) = &mut self.scroll {
            let elapsed = scroll.start.elapsed().as_secs_f32();
            let progress = if self.primary_down { 1.0 } else { (elapsed / scroll.duration).min(1.0) };
            let distance = scroll.shift.unsigned_abs();
            let offset = (distance as f32 * progress).round() as usize;
            let top = scroll.top(offset);
            let total = (SCREEN_H + distance) as f32;
            uv.min.y = top as f32 / total;
            uv.max.y = (top + SCREEN_H) as f32 / total;
            if offset != scroll.last {
                scroll.changes += 1;
                scroll.last = offset;
            }
            if progress < 1.0 {
                ctx.request_repaint();
            } else if self.trace && !scroll.reported {
                crate::logged(&self.hub.log, || eprintln!(
                    "[scroll] dy={} changes={} ms={:.2}",
                    scroll.shift,
                    scroll.changes,
                    elapsed * 1000.0
                ));
                scroll.reported = true;
            }
        }

        self.layout_window(ui);
        if let Some(texture) = &self.texture {
            ui.painter()
                .image(texture.id(), self.current_screen_rect, uv, Color32::WHITE);
        }
    }
}

const ROW: usize = SCREEN_W * 3;

fn update_rows(texture: &mut TextureHandle, old: &[u8], new: &[u8]) {
    let mut rows = old.as_chunks::<ROW>().0.iter().zip(new.as_chunks::<ROW>().0).enumerate()
        .filter_map(|(y, (a, b))| (a != b).then_some(y));
    let Some(first) = rows.next() else { return };
    let last = rows.next_back().unwrap_or(first);
    // A large in-place upload can stall behind the previous draw. Keep the
    // full replacement path for transitions and other broad changes.
    if last - first + 1 > SCREEN_H / 2 {
        texture.set(bgr_image(new), TextureOptions::NEAREST);
        return;
    }
    let changed = &new[first * ROW..(last + 1) * ROW];
    texture.set_partial([0, first], bgr_image(changed), TextureOptions::NEAREST);
}

fn set_image(ctx: &Context, texture: &mut Option<TextureHandle>, pixels: &[u8]) {
    let image = bgr_image(pixels);
    if let Some(tex) = texture {
        tex.set(image, TextureOptions::NEAREST);
    } else {
        *texture = Some(ctx.load_texture("band-frame", image, TextureOptions::NEAREST));
    }
}

fn logo_pixels(frame: &[u8]) -> impl Iterator<Item = u8> + '_ {
    frame
        .chunks_exact(ROW)
        .skip(168)
        .take(144)
        .flat_map(|row| row[104 * 3..232 * 3].iter().step_by(3).copied())
}

// Sample the active system's startup images on one clock. Firmware I/O can
// pause for seconds and then publish several adjacent images in one refresh.
struct BootSequence(Vec<Vec<u8>>);

impl BootSequence {
    fn load(dir: &std::path::Path) -> Option<Self> {
        let mut frames = vec![vec![0; 128 * 144]];
        for index in 0..24 {
            let file = dir.join(format!("{index}.bin"));
            if file.metadata().ok()?.len() != 4 + 128 * 144 * 4 {
                return None;
            }
            let data = std::fs::read(file).ok()?;
            if data.len() != 4 + 128 * 144 * 4
                || data[..4] != [5, 0, 2, 18]
                || data[4..]
                    .chunks_exact(4)
                    .any(|p| p[0] != p[1] || p[1] != p[2])
            {
                return None;
            }
            frames.push(data[4..].iter().step_by(4).copied().collect());
        }
        Some(Self(frames))
    }

    fn sample(&self, seconds: f32) -> (&[u8], &[u8], f32) {
        let position = (seconds * 4.0).min(24.0);
        let index = (position as usize).min(23);
        (&self.0[index], &self.0[index + 1], position - index as f32)
    }
}

// Only the first monochrome boot mark on a black screen is eligible. The
// first other screen permanently disables blending, including for all text.
struct BootFade {
    sequence: Option<BootSequence>,
    playing: bool,
    current: Vec<u8>,
    from: Vec<u8>,
    start: Instant,
    last: Instant,
    duration: f32,
    running: bool,
    updates: u32,
    active: Duration,
}

impl BootFade {
    fn new() -> Self {
        let now = Instant::now();
        Self {
            sequence: None,
            playing: false,
            current: vec![0; FRAME_BYTES],
            from: vec![0; FRAME_BYTES],
            start: now,
            last: now,
            duration: 0.0,
            running: false,
            updates: 0,
            active: Duration::ZERO,
        }
    }

    fn logo_peak(pixels: &[u8]) -> Option<u8> {
        let mut lit = 0;
        let mut peak = 0;
        for (i, p) in pixels.chunks_exact(3).enumerate() {
            if p == [0, 0, 0] {
                continue;
            }
            if !(108..228).contains(&(i % SCREEN_W))
                || !(168..300).contains(&(i / SCREEN_W))
                || p[0] != p[1]
                || p[1] != p[2]
            {
                return None;
            }
            lit += 1;
            peak = peak.max(p[0]);
        }
        (5000..=10000).contains(&lit).then_some(peak)
    }

    fn retarget(&mut self, pixels: &[u8]) -> bool {
        let Some(peak) = Self::logo_peak(pixels) else {
            return false;
        };
        if let Some(sequence) = &self.sequence {
            if sequence
                .0
                .iter()
                .any(|frame| logo_pixels(pixels).eq(frame.iter().copied()))
            {
                if !self.playing {
                    self.playing = true;
                    self.start = Instant::now();
                    self.last = self.start;
                    self.running = true;
                }
                return true;
            }
            if self.playing {
                return false;
            }
            self.sequence = None;
        }
        self.from.copy_from_slice(&self.current);
        self.start = Instant::now();
        if !self.running {
            self.last = self.start;
        }
        self.running = true;
        // Firmware draws the dim first half in bursts, followed by a rapid
        // contrast reveal. Always restart from the last displayed pixels.
        self.duration = match peak {
            0..=80 => 0.48,
            81..=160 => 0.72,
            161..=220 => 1.95,
            _ => 0.52,
        };
        true
    }

    fn advance(&mut self, target: &[u8]) -> bool {
        let now = Instant::now();
        let elapsed = now.duration_since(self.start).as_secs_f32();
        if let Some(sequence) = &self.sequence {
            let (a, b, t) = sequence.sample(elapsed);
            // A subtle brightness cycle keeps the final mark alive while the
            // guest initializes. The next actual UI frame always takes priority.
            let gain = 0.94 + 0.06 * ((elapsed - 6.).max(0.) * std::f32::consts::TAU / 3.).cos();
            let mut changed = false;
            for (row, (left, right)) in self
                .current
                .chunks_exact_mut(ROW)
                .skip(168)
                .take(144)
                .zip(a.chunks_exact(128).zip(b.chunks_exact(128)))
            {
                for (pixel, (&x, &y)) in row[104 * 3..232 * 3]
                    .chunks_exact_mut(3)
                    .zip(left.iter().zip(right))
                {
                    let value = ((x as f32 * (1. - t) + y as f32 * t) * gain).round() as u8;
                    changed |= pixel[0] != value;
                    pixel.fill(value);
                }
            }
            self.updates += changed as u32;
            self.active = now.duration_since(self.start);
            return changed;
        }
        let t = (now.duration_since(self.start).as_secs_f32() / self.duration).min(1.0);
        // Keep a non-zero slope near the end of long gaps between firmware
        // frames. Round only after interpolation, even at very low luminance.
        let weight = (t * (1.25 - 0.25 * t) * 65536.0).round() as u32;
        let mut changed = false;
        for y in 168..300 {
            for i in (y * ROW + 108 * 3..y * ROW + 228 * 3).step_by(3) {
                let value =
                    ((self.from[i] as u32 * (65536 - weight) + target[i] as u32 * weight + 32768)
                        >> 16) as u8;
                changed |= self.current[i] != value;
                self.current[i..i + 3].fill(value);
            }
        }
        self.updates += changed as u32;
        self.active += now.duration_since(self.last);
        self.last = now;
        self.running = t < 1.0;
        changed
    }
}

struct Scroll {
    strip: Vec<u8>,
    shift: isize,
    start: Instant,
    duration: f32,
    last: usize,
    changes: usize,
    reported: bool,
}

impl Scroll {
    fn top(&self, offset: usize) -> usize {
        if self.shift < 0 {
            offset
        } else {
            self.shift as usize - offset
        }
    }

    fn visible(&self) -> &[u8] {
        let start = self.top(self.last) * ROW;
        &self.strip[start..start + FRAME_BYTES]
    }
    // Vote with unique scanlines so blank margins and repeated button fills
    // cannot be mistaken for movement. Verify the actual overlap as well.
    fn between(old: &[u8], new: &[u8]) -> Option<Self> {
        if old.len() != FRAME_BYTES || new.len() != FRAME_BYTES {
            return None;
        }
        let mut rows = std::collections::HashMap::new();
        for (y, row) in old.chunks_exact(ROW).enumerate() {
            rows.entry(row).and_modify(|v| *v = None).or_insert(Some(y));
        }
        let mut votes = [0usize; 2 * SCREEN_H];
        for (y, row) in new.chunks_exact(ROW).enumerate() {
            if let Some(Some(prev)) = rows.get(row) {
                votes[SCREEN_H + y - prev] += 1;
            }
        }
        let (index, count) = votes.iter().enumerate().max_by_key(|(_, n)| **n)?;
        let shift = index as isize - SCREEN_H as isize;
        let d = shift.unsigned_abs();
        if *count < 20 || !(3..=320).contains(&d) {
            return None;
        }
        let (upper, lower) = if shift < 0 { (old, new) } else { (new, old) };
        if upper[d * ROW..] != lower[..FRAME_BYTES - d * ROW] {
            return None;
        }
        // One contiguous texture, never alpha-blend text from two frames.
        let strip = if shift < 0 {
            [&old[..d * ROW], new].concat()
        } else {
            [new, &old[FRAME_BYTES - d * ROW..]].concat()
        };
        Some(Self {
            strip,
            shift,
            start: Instant::now(),
            duration: (d as f32 / 1500.0).clamp(0.016, 0.045),
            last: 0,
            changes: 0,
            reported: false,
        })
    }
}

fn bgr_image(bgr: &[u8]) -> ColorImage {
    debug_assert_eq!(bgr.len() % ROW, 0);
    let pixels = bgr
        .chunks_exact(3)
        .map(|p| Color32::from_rgb(p[2], p[1], p[0]))
        .collect();
    ColorImage::new([SCREEN_W, bgr.len() / ROW], pixels)
}

fn display_rect(available: Rect) -> Rect {
    let scale = (available.width() / SCREEN_W as f32)
        .min(available.height() / SCREEN_H as f32)
        .max(0.0);
    let size = Vec2::new(SCREEN_W as f32 * scale, SCREEN_H as f32 * scale);
    Rect::from_center_size(available.center(), size)
}

/// Maps a logical window position into firmware coordinates.
///
/// At the default 420x600 content rectangle this is exactly:
/// x = round(px * 336 / 420) and y = round(py * 480 / 600).
/// After resizing, the same mapping is relative to the letterboxed display
/// rectangle. The black border is a dead zone and never becomes an edge touch.
fn pointer_to_firmware(pos: Pos2, screen_rect: Rect) -> Option<(i32, i32)> {
    if screen_rect.width() <= 0.0
        || screen_rect.height() <= 0.0
        || pos.x < screen_rect.left()
        || pos.x >= screen_rect.right()
        || pos.y < screen_rect.top()
        || pos.y >= screen_rect.bottom()
    {
        return None;
    }
    let px = (pos.x - screen_rect.left()) as f64 * SCREEN_W as f64 / screen_rect.width() as f64;
    let py = (pos.y - screen_rect.top()) as f64 * SCREEN_H as f64 / screen_rect.height() as f64;

    // Python round() uses ties-to-even; f64::round_ties_even matches it.
    let x = px.round_ties_even().clamp(0.0, (SCREEN_W - 1) as f64) as i32;
    let y = py.round_ties_even().clamp(0.0, (SCREEN_H - 1) as f64) as i32;
    Some((x, y))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires guest/system/image/startup from N67CN 3.1.175"]
    fn boot_sequence_ignores_guest_bursts_and_yields_to_ui() {
        let mut fade = BootFade::new();
        fade.sequence = BootSequence::load(std::path::Path::new("../../guest/system/image/startup"));
        let mut image = vec![0; FRAME_BYTES];
        let mut clock = None;
        for index in 1..=24 {
            let source = &fade.sequence.as_ref().unwrap().0[index];
            for (row, pixels) in image
                .chunks_exact_mut(ROW)
                .skip(168)
                .zip(source.chunks_exact(128))
            {
                for (pixel, &value) in row[104 * 3..232 * 3].chunks_exact_mut(3).zip(pixels) {
                    pixel.fill(value);
                }
            }
            assert!(fade.retarget(&image));
            assert_eq!(fade.start, *clock.get_or_insert(fade.start));
        }
        fade.start -= Duration::from_millis(2000);
        assert!(fade.advance(&image));
        assert!(fade.current.iter().any(|&p| p != 0));
        assert_ne!(fade.current, image);
        fade.start -= Duration::from_secs(5);
        assert!(fade.advance(&image));
        image[0] = 255;
        assert!(!fade.retarget(&image));
    }

    #[test]
    fn fade_stops_on_ui_and_finishes_exactly() {
        let mut f = BootFade::new();
        let mut image = vec![0; FRAME_BYTES];
        for y in 190..280 {
            image[y * ROW + 120 * 3..y * ROW + 210 * 3].fill(175);
        }
        assert!(f.retarget(&image));
        f.start -= Duration::from_secs(1);
        f.advance(&image);
        assert!(f.current != image && f.running);
        f.start -= Duration::from_secs(2);
        f.advance(&image);
        assert_eq!(f.current, image);
        assert!(!f.running);
        image[0] = 255;
        assert!(!f.retarget(&image));
    }

    #[test]
    fn scroll_preserves_both_endpoints_and_rejects_page_changes() {
        let mut pixels = vec![0; FRAME_BYTES + 90 * ROW];
        for (y, row) in pixels.chunks_exact_mut(ROW).enumerate() {
            row[..2].copy_from_slice(&(y as u16).to_le_bytes());
        }
        let a = &pixels[..FRAME_BYTES];
        let b = &pixels[90 * ROW..];
        for (from, to, dy) in [(a, b, -90), (b, a, 90)] {
            let scroll = Scroll::between(from, to).unwrap();
            assert_eq!(scroll.shift, dy);
            assert_eq!(scroll.strip, pixels);
            let image = bgr_image(&scroll.strip);
            assert_eq!(image.resolution(), [SCREEN_W, SCREEN_H + 90]);
            assert_eq!(image.pixels()[257 * SCREEN_W], Color32::from_rgb(0, 1, 1));
        }
        assert!(Scroll::between(a, a).is_none());
        assert!(Scroll::between(a, &vec![0; FRAME_BYTES]).is_none());
    }

    fn default_rect() -> Rect {
        Rect::from_min_size(Pos2::ZERO, Vec2::new(DEFAULT_WINDOW_W, DEFAULT_WINDOW_H))
    }

    fn test_firmware(p67: bool) -> Firmware {
        use n67_core::firmware::{N67, P67};
        if p67 { P67.reference() } else { N67.reference() }
    }

    #[test]
    fn compatible_images_hide_original_only_tools() {
        let items = tools(Support::Compatible);
        assert!(items.iter().any(|t| t.0 == Tool::Connection));
        assert!(!items.iter().any(|t| matches!(t.0, Tool::Install | Tool::Files)));
    }

    fn test_app() -> (SimulatorApp, std::sync::mpsc::Receiver<GuiEvent>) {
        let (hub, events) = GuiHub::new();
        (SimulatorApp::new(hub, test_firmware(false)), events)
    }

    fn draw_device(ctx: &Context, app: &mut SimulatorApp) {
        let _ = ctx.run_ui(egui::RawInput::default(), |ui| app.ui(ui, &mut eframe::Frame::_new_kittest()));
    }

    #[test]
    fn screen_upload_patches_small_changes_and_replaces_large_frames() {
        let ctx = Context::default();
        let mut previous = vec![0; FRAME_BYTES];
        let mut texture = ctx.load_texture("test", bgr_image(&previous), TextureOptions::NEAREST);
        let _ = ctx.run_ui(egui::RawInput::default(), |_| {});
        for (first, last) in [(0, 0), (11, 19), (SCREEN_H - 1, SCREEN_H - 1), (0, SCREEN_H - 1)] {
            let mut next = previous.clone();
            next[first * ROW] ^= 1;
            next[(last + 1) * ROW - 1] ^= 1;
            let out = ctx.run_ui(egui::RawInput::default(), |_| update_rows(&mut texture, &previous, &next));
            let patches = &out.textures_delta.set[&texture.id()];
            assert_eq!(patches.len(), 1);
            let patch = &patches[0];
            assert_eq!(patch.pos, (last - first + 1 <= SCREEN_H / 2).then_some([0, first]));
            assert_eq!(patch.image.resolution(), [SCREEN_W, last - first + 1]);
            previous = next;
        }
        let out = ctx.run_ui(egui::RawInput::default(), |_| update_rows(&mut texture, &previous, &previous));
        assert!(!out.textures_delta.set.contains_key(&texture.id()));
    }

    #[test]
    fn static_display_sleeps_until_a_changed_frame_arrives() {
        let (mut app, _events) = test_app();
        let ctx = Context::default();
        app.hub.set_repaint_ctx(ctx.clone());
        app.in_session = true;
        app.boot_fade = None;
        let pixels = Arc::new(vec![18; FRAME_BYTES]);
        app.hub.offer_frame(pixels.clone(), true);
        for _ in 0..4 {
            draw_device(&ctx, &mut app);
        }
        assert!(Arc::ptr_eq(&app.previous, &pixels));
        assert!(!ctx.has_requested_repaint());
        app.hub.offer_frame(pixels, true);
        app.hub.offer_frame(Arc::new(vec![18; FRAME_BYTES]), true);
        assert!(!ctx.has_requested_repaint());
        app.hub.offer_frame(Arc::new(vec![19; FRAME_BYTES]), true);
        assert!(ctx.has_requested_repaint());
        draw_device(&ctx, &mut app);
        assert_eq!(app.previous[0], 19);
    }

    #[test]
    fn paired_start_waits_for_ui_then_allows_touch_and_normal_frames() {
        use n67_core::engine::{snapshot::DeviceState, CompanionLink};
        for link in [CompanionLink::Connected, CompanionLink::Offline] {
            let (mut app, events) = test_app();
            app.skip_boot = true;
            let ctx = Context::default();
            app.start_session(crate::saves::Started {
                name: Some("测试".into()), device: DeviceState { link, ..Default::default() },
            });
            let startup = Arc::new(vec![32; FRAME_BYTES]);
            app.hub.offer_frame(startup.clone(), false);
            draw_device(&ctx, &mut app);
            assert!(app.texture.is_none() && app.previous.is_empty() && app.boot_fade.is_none());
            app.handle_pointer(PointerAction::Press, default_rect().center(), default_rect());
            assert!(events.try_recv().is_err());
            // Readiness alone may change while the firmware reuses a buffer.
            app.hub.offer_frame(startup, true);
            draw_device(&ctx, &mut app);
            assert!(app.texture.is_some() && app.scroll.is_none());
            app.handle_pointer(PointerAction::Press, default_rect().center(), default_rect());
            assert!(matches!(events.try_recv(), Ok(GuiEvent::Touch { event: EV_DOWN, .. })));
            app.hub.offer_frame(Arc::new(vec![40; FRAME_BYTES]), false);
            draw_device(&ctx, &mut app);
            assert_eq!(app.previous[0], 40);
        }
    }

    #[test]
    fn restart_between_gui_passes_does_not_reveal_the_boot_logo() {
        use n67_core::engine::{snapshot::DeviceState, CompanionLink};
        let (mut app, _events) = test_app();
        app.skip_boot = true;
        let ctx = Context::default();
        app.start_session(crate::saves::Started {
            name: Some("测试".into()), device: DeviceState { link: CompanionLink::Offline, ..Default::default() },
        });
        app.hub.offer_frame(Arc::new(vec![200; FRAME_BYTES]), true);
        draw_device(&ctx, &mut app);
        assert!(app.texture.is_some());
        app.hub.set_power(PowerState::Restarting);
        app.hub.set_power(PowerState::Running);
        app.hub.offer_frame(Arc::new(vec![50; FRAME_BYTES]), false);
        draw_device(&ctx, &mut app);
        assert!(app.texture.is_none() && app.previous.is_empty());
        app.hub.offer_frame(Arc::new(vec![230; FRAME_BYTES]), true);
        draw_device(&ctx, &mut app);
        assert_eq!(app.previous[0], 230);
    }

    #[test]
    fn power_on_times_out_to_the_latest_static_frame_without_another_publish() {
        use n67_core::engine::{snapshot::DeviceState, CompanionLink};
        let (mut app, _events) = test_app();
        app.skip_boot = true;
        let ctx = Context::default();
        app.start_session(crate::saves::Started {
            name: Some("测试".into()), device: DeviceState { link: CompanionLink::Connected, ..Default::default() },
        });
        app.hub.set_power(PowerState::Off);
        draw_device(&ctx, &mut app);
        assert!(app.waiting_for_ui.is_none());
        app.hub.set_power(PowerState::Running);
        app.hub.offer_frame(Arc::new(vec![18; FRAME_BYTES]), false);
        draw_device(&ctx, &mut app);
        assert!(app.waiting_for_ui.is_some() && app.texture.is_none());
        app.waiting_for_ui = Some(Instant::now() - RESUME_TIMEOUT);
        draw_device(&ctx, &mut app);
        assert_eq!(app.previous[0], 18);
        assert!(app.texture.is_some() && app.waiting_for_ui.is_none());
        assert!(!app.hub.frame.lock().unwrap().install_ready);
    }

    #[test]
    fn unpaired_p67_and_opt_out_keep_the_first_raw_frame() {
        use n67_core::engine::{snapshot::DeviceState, CompanionLink};
        for (p67, link, skip) in [
            (false, CompanionLink::Unpaired, true),
            (true, CompanionLink::Connected, true),
            (false, CompanionLink::Connected, false),
        ] {
            let (mut app, _events) = test_app();
            app.firmware = test_firmware(p67);
            app.skip_boot = skip;
            app.start_session(crate::saves::Started {
                name: Some("测试".into()), device: DeviceState { link, ..Default::default() },
            });
            app.hub.offer_frame(Arc::new(vec![77; FRAME_BYTES]), false);
            draw_device(&Context::default(), &mut app);
            assert!(app.waiting_for_ui.is_none());
            assert_eq!(app.previous[0], 77);
        }
    }

    #[test]
    fn launcher_blocks_device_input_and_clears_prior_session() {
        use egui::{Event, RawInput};
        use n67_core::engine::{snapshot::DeviceState, CompanionLink};
        let (mut app, events) = test_app();
        let (picker, requests) = crate::saves::Picker::new(std::path::Path::new("."), &test_firmware(false));
        app.picker = Some(picker);
        let ctx = Context::default();
        let render = |app: &mut SimulatorApp| {
            let mut input = RawInput::default();
            input.events.push(Event::Key {
                key: Key::F7, physical_key: None, pressed: true, repeat: false, modifiers: Default::default(),
            });
            input.events.push(Event::PointerButton {
                pos: default_rect().center(), button: egui::PointerButton::Primary,
                pressed: true, modifiers: Default::default(),
            });
            app.raw_input_hook(&ctx, &mut input);
            let _ = ctx.run_ui(input, |ui| app.ui(ui, &mut eframe::Frame::_new_kittest()));
        };
        render(&mut app);
        assert!(!app.in_session && !app.primary_down);
        assert!(events.try_recv().is_err() && requests.try_recv().is_err());
        app.start_session(crate::saves::Started {
            name: Some("测试".into()),
            device: DeviceState { link: CompanionLink::Offline, battery: Some(37), ..Default::default() },
        });
        assert!(app.in_session);
        assert_eq!(app.companion.state().0, CompanionLink::Offline);
        assert_eq!(app.device.battery_setting(), BatterySetting::Custom(37));
        app.hub.offer_frame(Arc::new(vec![120; FRAME_BYTES]), true);
        app.hub.set_power(PowerState::Off);
        app.hub.return_to_launcher();
        let _ = ctx.run_ui(RawInput::default(), |ui| app.ui(ui, &mut eframe::Frame::_new_kittest()));
        render(&mut app);
        assert!(!app.in_session && app.save_name.is_none() && app.texture.is_none());
        assert_eq!(app.companion.state().0, CompanionLink::Unpaired);
        assert_eq!(app.device.battery_setting(), BatterySetting::Host);
        assert!(events.try_recv().is_err() && requests.try_recv().is_err());
        drop(app);
        assert!(matches!(requests.try_recv(), Err(mpsc::TryRecvError::Disconnected)));
    }

    #[test]
    fn tool_shortcuts_only_open_supported_panels() {
        use egui::{Event, PointerButton, RawInput};
        let ctx = Context::default();
        for p67 in [false, true] {
            let (hub, events) = GuiHub::new();
            let mut app = SimulatorApp::new(hub, test_firmware(p67));
            let default = Tool::Connection;
            assert_eq!(app.active_tool, Some(default));
            for (key, tool) in [(Key::F8, Tool::Activity), (Key::F9, Tool::Time),
                (Key::F6, Tool::Connection), (Key::F7, Tool::Power), (Key::F10, Tool::Install),
                (Key::F12, Tool::Files)] {
                let mut raw = RawInput::default();
                for key in [Key::Escape, key] {
                    raw.events.push(Event::Key {
                        key, physical_key: None, pressed: true, repeat: false, modifiers: Default::default(),
                    });
                }
                app.raw_input_hook(&ctx, &mut raw);
                assert_eq!(app.active_tool, Some(tool));
            }
            let mut raw = RawInput::default();
            raw.events.push(Event::PointerButton {
                pos: Pos2::ZERO, button: PointerButton::Secondary, pressed: true, modifiers: Default::default(),
            });
            app.active_tool = None;
            app.raw_input_hook(&ctx, &mut raw);
            assert_eq!(app.active_tool, Some(default));
            assert!(events.try_recv().is_err());
        }
    }

    #[test]
    fn file_sidebar_keeps_secondary_clicks_while_the_display_toggles_tools() {
        let (mut app, events) = test_app();
        let ctx = Context::default();
        app.active_tool = Some(Tool::Files);
        app.current_screen_rect = Rect::from_min_max(Pos2::new(20., 40.), Pos2::new(400., 600.));
        for (x, tool) in [(500., Tool::Files), (120., Tool::Connection)] {
            let mut input = egui::RawInput::default();
            for pressed in [true, false] {
                input.events.push(egui::Event::PointerButton {
                    pos: Pos2::new(x, 250.), button: egui::PointerButton::Secondary,
                    pressed, modifiers: Default::default(),
                });
            }
            app.raw_input_hook(&ctx, &mut input);
            assert_eq!(app.active_tool, Some(tool));
            assert_eq!(input.events.len(), 2);
        }
        assert!(events.try_recv().is_err());
    }

    #[test]
    fn file_drops_open_preview_on_both_boards_and_never_submit() {
        #[derive(Debug)]
        struct LocalFile;
        impl egui::DroppedFile for LocalFile {
            fn path(&self) -> &std::path::Path { std::path::Path::new("demo.rpk") }
            fn bytes(&self) -> Result<Vec<u8>, String> { unreachable!() }
        }
        let ctx = Context::default();
        for p67 in [false, true] {
            let (hub, events) = GuiHub::new();
            let mut app = SimulatorApp::new(hub, test_firmware(p67));
            let mut raw = egui::RawInput {
                dropped_files: vec![Arc::new(LocalFile) as egui::DroppedFileHandle; 2],
                ..Default::default()
            };
            app.raw_input_hook(&ctx, &mut raw);
            assert_eq!(app.active_tool, Some(Tool::Install));
            assert!(matches!(app.hub.install_status(), InstallStatus::Failed(_)));
            assert!(events.try_recv().is_err());
        }
    }

    #[test]
    fn sidebar_panels_are_separate_at_minimum_size() {
        use egui::{RawInput, Shape};
        let ctx = Context::default();
        crate::companion::install_test_font(&ctx);
        let (mut app, events) = test_app();
        let panels = [(Tool::Connection, "发起模拟配对"), (Tool::Activity, "前往模拟连接"),
            (Tool::Time, "跟随本机时间"), (Tool::Power, "重启手环"),
            (Tool::Install, "选择文件"), (Tool::Files, "手环文件")];
        for (tool, _) in panels {
            app.active_tool = Some(tool);
            let raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(540., 360.))),
                ..RawInput::default()
            };
            let out = ctx.run_ui(raw, |ui| app.layout_window(ui));
            let labels: Vec<_> = out.shapes.iter().filter_map(|shape| match &shape.shape {
                Shape::Text(t) => {
                    let rect = t.galley.rect.translate(t.pos.to_vec2());
                    assert!(rect.left() >= 240. && rect.right() <= 540., "{}: {rect:?} clip={:?}", t.galley.text(), shape.clip_rect);
                    Some(t.galley.text())
                }
                _ => None,
            }).collect();
            for &(_, label, _) in tools(Support::Full) {
                assert!(labels.contains(&label), "{label}");
            }
            for (panel, label) in panels {
                assert_eq!(labels.contains(&label), panel == tool, "{label} in {tool:?}");
            }
        }
        assert!(events.try_recv().is_err());
    }

    #[test]
    fn battery_controls_appear_for_full_support_boards_in_running_power_panel() {
        let ctx = Context::default();
        crate::companion::install_test_font(&ctx);
        for (p67, tool, power, battery) in [
            (false, Tool::Power, PowerState::Running, true),
            (false, Tool::Time, PowerState::Running, false),
            (false, Tool::Power, PowerState::Off, false),
            (true, Tool::Power, PowerState::Running, true),
        ] {
            let (hub, events) = GuiHub::new();
            let mut app = SimulatorApp::new(hub, test_firmware(p67));
            app.active_tool = Some(tool);
            app.power = power;
            let raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(720., 600.))),
                ..Default::default()
            };
            let out = ctx.run_ui(raw, |ui| app.layout_window(ui));
            let visible = |label: &str| out.shapes.iter().any(|s| {
                matches!(&s.shape, egui::Shape::Text(t) if t.galley.text() == label)
            });
            assert_eq!(visible("跟随系统电量"), battery);
            assert_eq!(visible("跟随本机时间"), tool == Tool::Time);
            assert!(events.try_recv().is_err());
        }
    }

    #[test]
    fn brief_app_clear_is_deferred_only_after_a_tap_and_never_on_power_off() {
        let (hub, _events) = GuiHub::new();
        hub.offer_frame(Arc::new(vec![42; FRAME_BYTES]), true);
        let tap = Instant::now();
        hub.offer_frame(Arc::new(vec![0; FRAME_BYTES]), true);
        let blank = hub.frame.lock().unwrap().blank_since.unwrap();
        hub.offer_frame(Arc::new(vec![0; FRAME_BYTES]), true);
        assert_eq!(hub.frame.lock().unwrap().blank_since, Some(blank));
        assert!(defer_blank(Some(tap), Some(blank), blank + Duration::from_millis(71)));
        assert!(!defer_blank(Some(tap), Some(blank), blank + APP_CLEAR_GRACE));
        assert!(!defer_blank(None, Some(blank), blank));
        hub.offer_frame(Arc::new(vec![1; FRAME_BYTES]), true);
        assert!(hub.frame.lock().unwrap().blank_since.is_none());
        hub.offer_frame(Arc::new(vec![0; FRAME_BYTES]), true);
        hub.set_power(PowerState::Off);
        assert!(hub.frame.lock().unwrap().blank_since.is_none());
    }

    #[test]
    fn power_off_clears_the_frame_and_f7_wakes_without_a_touch() {
        use eframe::egui::{Event, Key, RawInput};
        let (mut app, events) = test_app();
        app.hub.offer_frame(Arc::new(vec![127; FRAME_BYTES]), true);
        app.hub.set_power(PowerState::Off);
        let ctx = Context::default();
        let _ = ctx.run_ui(RawInput::default(), |ui| app.ui(ui, &mut eframe::Frame::_new_kittest()));
        assert!(app.previous.is_empty() && app.texture.is_none());
        assert!(app.hub.frame.lock().unwrap().shared.is_none());
        app.handle_pointer(PointerAction::Press, default_rect().center(), default_rect());
        let mut raw = RawInput::default();
        raw.events.push(Event::Key {
            key: Key::F7, physical_key: None, pressed: true, repeat: false, modifiers: Default::default(),
        });
        app.raw_input_hook(&ctx, &mut raw);
        assert_eq!(events.try_recv().unwrap(), GuiEvent::Power(PowerAction::On));
        assert!(events.try_recv().is_err());
    }

    #[test]
    fn toolbar_keeps_band_visible_and_separates_input() {
        use eframe::egui::{Event, PointerButton, RawInput, Shape};
        let (mut app, events) = test_app();
        let ctx = Context::default();
        crate::companion::install_test_font(&ctx);
        let render = |app: &mut SimulatorApp, input: Vec<Event>| {
            let mut raw = RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(720., 600.))),
                events: input,
                ..Default::default()
            };
            app.raw_input_hook(&ctx, &mut raw);
            ctx.run_ui(raw, |ui| {
                app.layout_window(ui);
            })
        };
        let button = |pos, pressed| Event::PointerButton {
            pos,
            button: PointerButton::Primary,
            pressed,
            modifiers: Default::default(),
        };
        let _ = render(&mut app, vec![]);
        for expected_open in [false, true] {
            let out = render(&mut app, vec![]);
            let pos = out
                .shapes
                .iter()
                .find_map(|s| match &s.shape {
                    Shape::Text(t) if t.galley.text() == "模拟连接" => {
                        Some(t.pos + t.galley.size() * 0.5)
                    }
                    _ => None,
                })
                .unwrap();
            assert!(pos.x >= 420.);
            for pressed in [true, false] {
                let _ = render(
                    &mut app,
                    vec![Event::PointerMoved(pos), button(pos, pressed)],
                );
            }
            assert_eq!(app.active_tool.is_some(), expected_open);
            assert_eq!(app.current_screen_rect, default_rect());
            assert!(events.try_recv().is_err());
        }
        use n67_core::engine::CompanionLink::*;
        use GuiEvent::{Find, Goal, Link, Steps};
        for (label, change) in [
            ("运动数据", vec![]),
            ("前往模拟连接", vec![]),
            ("电源", vec![]),
            ("跟随系统电量", vec![GuiEvent::Battery(BatterySetting::Custom(80))]),
            ("时间", vec![]),
            ("模拟连接", vec![]),
            ("发起模拟配对", vec![Link(Connected), Steps(3280), Goal(8000)]),
            ("运动数据", vec![]),
            ("模拟行走 100 步", vec![Steps(3380)]),
            ("同步步数和目标", vec![Steps(3380), Goal(8000)]),
            ("模拟连接", vec![]),
            ("查找手环", vec![Find(true)]),
            ("停止查找", vec![Find(false)]),
            ("断开连接", vec![Link(Offline)]),
            ("运动数据", vec![]),
            ("模拟行走 100 步", vec![Steps(3480)]),
            ("模拟连接", vec![]),
            ("重新连接并同步", vec![Link(Connected), Steps(3480), Goal(8000)]),
            ("断开连接", vec![Link(Offline)]),
            ("解除配对并清除示例数据", vec![Link(Unpaired)]),
            ("电源", vec![]),
            ("跟随系统电量", vec![GuiEvent::Battery(BatterySetting::Host)]),
        ] {
            let _ = render(&mut app, vec![]);
            let out = render(&mut app, vec![]);
            let pos = out
                .shapes
                .iter()
                .find_map(|s| match &s.shape {
                    Shape::Text(t) if t.galley.text() == label => {
                        Some(t.pos + t.galley.size() * 0.5)
                    }
                    _ => None,
                })
                .unwrap_or_else(|| panic!("missing button {label}"));
            for pressed in [true, false] {
                let _ = render(
                    &mut app,
                    vec![Event::PointerMoved(pos), button(pos, pressed)],
                );
            }
            assert_eq!(events.try_iter().collect::<Vec<_>>(), change, "{label}");
            let pending = change.iter().filter(|e| matches!(e, Link(_) | Steps(_) | Goal(_) | Find(_))).count();
            assert_eq!(app.hub.feedback.lock().unwrap().pending, pending);
            app.hub.confirm_companion(pending, change.contains(&Find(true)));
        }
        let center = default_rect().center();
        let _ = render(&mut app, vec![button(center, true), button(center, false)]);
        assert_eq!(
            events.try_iter().collect::<Vec<_>>(),
            [EV_DOWN, EV_UP].map(|event| GuiEvent::Touch {
                x: 168,
                y: 240,
                event
            })
        );
    }

    #[test]
    fn delayed_find_end_keeps_a_new_start_pending() {
        let (hub, _events) = GuiHub::new();
        hub.send_companion(GuiEvent::Find(false));
        hub.send_companion(GuiEvent::Find(true));
        hub.confirm_companion(1, false);
        hub.confirm_companion(0, false);
        assert_eq!(hub.feedback.lock().unwrap().pending, 1);
        hub.confirm_companion(1, true);
        let feedback = hub.feedback.lock().unwrap();
        assert_eq!(feedback.pending, 0);
        assert!(feedback.finding);
    }

    #[test]
    fn default_layout_maps_window_coordinates_to_firmware_coordinates() {
        let rect = default_rect();
        assert_eq!(pointer_to_firmware(Pos2::ZERO, rect), Some((0, 0)));
        assert_eq!(
            pointer_to_firmware(Pos2::new(210.0, 300.0), rect),
            Some((168, 240))
        );
        assert_eq!(
            pointer_to_firmware(
                Pos2::new(DEFAULT_WINDOW_W - 0.01, DEFAULT_WINDOW_H - 0.01),
                rect
            ),
            Some((SCREEN_W as i32 - 1, SCREEN_H as i32 - 1))
        );
        assert_eq!(
            pointer_to_firmware(Pos2::new(DEFAULT_WINDOW_W, DEFAULT_WINDOW_H), rect),
            None
        );
    }

    #[test]
    fn letterboxed_layout_maps_relative_to_display_rectangle() {
        let rect = Rect::from_min_size(
            Pos2::new(10.0, 20.0),
            Vec2::new(SCREEN_W as f32, SCREEN_H as f32),
        );
        assert_eq!(
            pointer_to_firmware(Pos2::new(10.0 + 168.0, 20.0 + 240.0), rect),
            Some((168, 240))
        );
        assert_eq!(pointer_to_firmware(Pos2::new(9.0, 20.0), rect), None);
    }

    #[test]
    fn degenerate_layout_is_ignored() {
        assert_eq!(
            pointer_to_firmware(Pos2::ZERO, Rect::from_min_size(Pos2::ZERO, Vec2::ZERO)),
            None
        );
    }

    #[test]
    fn fast_horizontal_drag_sends_only_real_points_including_release() {
        let (mut app, events) = test_app();
        let rect = default_rect();
        app.handle_pointer(PointerAction::Press, Pos2::new(50.0, 300.0), rect);
        app.handle_pointer(PointerAction::Move, Pos2::new(250.0, 300.0), rect);
        app.handle_pointer(PointerAction::Release, Pos2::new(350.0, 300.0), rect);
        assert!(app.pending_drag_frame);
        assert_eq!(events.try_iter().collect::<Vec<_>>(),
            [(40, EV_DOWN), (200, EV_MOVE), (280, EV_MOVE), (280, EV_UP)]
                .map(|(x, event)| GuiEvent::Touch { x, y: 240, event }));
    }

    #[test]
    fn release_preserves_final_drag_position() {
        let (mut app, events) = test_app();
        app.boot_fade = None;
        app.smooth = true;
        let rect = default_rect();
        app.handle_pointer(PointerAction::Press, Pos2::new(210.0, 450.0), rect);
        app.handle_pointer(PointerAction::Move, Pos2::new(210.0, 445.0), rect);
        app.handle_pointer(PointerAction::Move, Pos2::new(210.0, 325.0), rect);
        app.handle_pointer(PointerAction::Release, Pos2::new(210.0, 300.0), rect);
        assert!(app.press_origin.is_none());
        assert_eq!(
            events.try_iter().last(),
            Some(GuiEvent::Touch {
                x: 168,
                y: 240,
                event: EV_UP
            })
        );
    }

    #[test]
    fn reversal_starts_at_visible_rows_without_gaps() {
        let mut page = vec![0; FRAME_BYTES + 220 * ROW];
        for (i, row) in page.chunks_exact_mut(ROW).enumerate() {
            row[..2].copy_from_slice(&(i as u16).to_le_bytes());
        }
        let first = &page[..FRAME_BYTES];
        let mut up = Scroll::between(first, &page[220 * ROW..]).unwrap();
        up.last = 93;
        let mut down = Scroll::between(up.visible(), first).unwrap();
        assert_eq!(down.visible(), up.visible());
        for n in 0..=93 {
            down.last = n;
            let start = (93 - n) * ROW;
            assert_eq!(down.visible(), &page[start..start + FRAME_BYTES]);
        }
        let mut torn = first.to_vec();
        torn[240 * ROW..].fill(0);
        assert!(Scroll::between(up.visible(), &torn).is_none());
    }

    #[test]
    fn down_move_up_sequence_is_delivered_in_order() {
        let (mut app, events) = test_app();
        let rect = default_rect();
        app.handle_pointer(PointerAction::Press, Pos2::new(210.0, 300.0), rect);
        app.handle_pointer(PointerAction::Move, Pos2::new(216.0, 306.0), rect);
        app.handle_pointer(PointerAction::Release, Pos2::new(216.0, 306.0), rect);

        assert_eq!(
            events.try_recv().unwrap(),
            GuiEvent::Touch {
                x: 168,
                y: 240,
                event: EV_DOWN
            }
        );
        assert_eq!(
            events.try_recv().unwrap(),
            GuiEvent::Touch {
                x: 173,
                y: 245,
                event: EV_MOVE
            }
        );
        assert_eq!(
            events.try_recv().unwrap(),
            GuiEvent::Touch {
                x: 173,
                y: 245,
                event: EV_UP
            }
        );
        assert!(events.try_recv().is_err());
    }

    #[test]
    fn press_in_black_border_does_not_start_touch() {
        let (mut app, events) = test_app();
        let rect = Rect::from_min_size(
            Pos2::new(10.0, 20.0),
            Vec2::new(SCREEN_W as f32, SCREEN_H as f32),
        );
        app.handle_pointer(PointerAction::Press, Pos2::new(9.0, 20.0), rect);
        app.handle_pointer(PointerAction::Move, Pos2::new(100.0, 100.0), rect);
        assert!(!app.primary_down);
        assert!(events.try_recv().is_err());
    }

    #[test]
    fn release_in_black_border_uses_last_valid_touch() {
        let (mut app, events) = test_app();
        let rect = Rect::from_min_size(
            Pos2::new(10.0, 20.0),
            Vec2::new(SCREEN_W as f32, SCREEN_H as f32),
        );
        app.handle_pointer(PointerAction::Press, Pos2::new(178.0, 260.0), rect);
        app.handle_pointer(PointerAction::Move, Pos2::new(5.0, 250.0), rect);
        app.handle_pointer(PointerAction::Release, Pos2::new(5.0, 250.0), rect);

        assert_eq!(
            events.try_recv().unwrap(),
            GuiEvent::Touch {
                x: 168,
                y: 240,
                event: EV_DOWN
            }
        );
        assert_eq!(
            events.try_recv().unwrap(),
            GuiEvent::Touch {
                x: 168,
                y: 240,
                event: EV_UP
            }
        );
        assert!(events.try_recv().is_err());
    }

    #[test]
    fn pointer_gone_releases_at_last_valid_touch() {
        let (mut app, events) = test_app();
        let rect = default_rect();
        app.handle_pointer(PointerAction::Press, Pos2::new(210.0, 300.0), rect);
        app.handle_pointer(PointerAction::Gone, Pos2::ZERO, rect);

        assert_eq!(
            events.try_recv().unwrap(),
            GuiEvent::Touch {
                x: 168,
                y: 240,
                event: EV_DOWN
            }
        );
        assert_eq!(
            events.try_recv().unwrap(),
            GuiEvent::Touch {
                x: 168,
                y: 240,
                event: EV_UP
            }
        );
    }

    #[test]
    fn duplicate_move_is_skipped() {
        let (mut app, events) = test_app();
        let rect = default_rect();
        app.handle_pointer(PointerAction::Press, Pos2::new(210.0, 300.0), rect);
        app.handle_pointer(PointerAction::Move, Pos2::new(210.0, 300.0), rect);
        app.handle_pointer(PointerAction::Release, Pos2::new(210.0, 300.0), rect);

        assert_eq!(
            events.try_recv().unwrap(),
            GuiEvent::Touch {
                x: 168,
                y: 240,
                event: EV_DOWN
            }
        );
        assert_eq!(
            events.try_recv().unwrap(),
            GuiEvent::Touch {
                x: 168,
                y: 240,
                event: EV_UP
            }
        );
        assert!(events.try_recv().is_err());
    }
}

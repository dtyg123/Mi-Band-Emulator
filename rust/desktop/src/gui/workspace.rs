//! One native window. Each tab owns one launch channel, engine worker and log.
use super::*;
use crate::{logs::{LogBuffer, LogPanel}, saves::Picker, Project};
use egui::{vec2, UiBuilder};
use n67_core::import::Image;
use std::{collections::VecDeque, env, thread::{self, JoinHandle}};

mod shortcuts;
mod system;
mod tab_bar;

const BAR: f32 = 46.;
const BAR_BG: Color32 = Color32::from_rgb(25, 30, 38);
const ACCENT: Color32 = Color32::from_rgb(117, 212, 255);

pub(crate) fn run_gui(project: Project, image: Image, log: LogBuffer) -> eframe::Result<()> {
    let font = n67_core::engine::static_font(&project.root.join("guest/system/font/MiSans-Medium.ttf"))
        .ok_or_else(|| eframe::Error::AppCreation("缺少 guest/system/font/MiSans-Medium.ttf".into()))?;
    let title = format!("{} · 手环模拟器", project.firmware.profile.name);
    let options = NativeOptions {
        viewport: ViewportBuilder::default()
            .with_drag_and_drop(true)
            .with_inner_size([DEFAULT_WINDOW_W + TOOLBAR_W, DEFAULT_WINDOW_H + BAR])
            .with_min_inner_size([TOOLBAR_W + 240., 360. + 145. + BAR])
            .with_resizable(true),
        run_and_return: true,
        ..NativeOptions::default()
    };
    eframe::run_native(&title, options, Box::new(move |cc| {
        let ctx = &cc.egui_ctx;
        crate::companion::install_font(ctx, font);
        ctx.set_theme(egui::Theme::Dark);
        let first = Tab::spawn(&project, 1, Some(image), log, ctx)?;
        let deadline = env::var("N67_AUTOCLOSE_MS").ok()
            .and_then(|v| v.parse().ok())
            .and_then(|ms| Instant::now().checked_add(Duration::from_millis(ms)));
        Ok(Box::new(Workspace {
            tabs: vec![first], active: 0, next_id: 2,
            new_firmware: Default::default(),
            strip: Default::default(), close_queue: VecDeque::new(),
            show_log: false, exiting: false, deadline,
        }))
    }))
}

struct Tab {
    project: Project,
    import: system::Import,
    app: SimulatorApp,
    panel: LogPanel,
    worker: Option<JoinHandle<Result<(), String>>>,
    failure: Option<String>,
}

impl Tab {
    fn spawn(project: &Project, id: u64, image: Option<Image>, log: LogBuffer, ctx: &Context) -> std::io::Result<Self> {
        let (hub, events) = GuiHub::for_device(id, log);
        hub.set_repaint_ctx(ctx.clone());
        let mut app = SimulatorApp::new(hub.clone(), project.firmware.clone());
        app.startup = project.startup.clone();
        let requests = if id == 1 && env::var("N67_TEMPORARY").as_deref() == Ok("1") {
            app.in_session = true;
            app.reset_display();
            None
        } else {
            let (picker, requests) = Picker::new(&project.root, &project.firmware);
            app.picker = Some(picker);
            Some(requests)
        };
        let worker_project = project.clone();
        hub.log.push(false, &format!("手环 {id} · {}", project.firmware));
        let worker = thread::Builder::new().name(format!("band-{id}")).spawn(move || {
            crate::logged(&hub.log, || {
                let result = crate::run_sessions(worker_project, &hub, events, image, requests);
                if let Err(err) = &result { eprintln!("模拟器引擎错误: {err}"); }
                hub.request_repaint();
                result
            })
        })?;
        Ok(Self { project: project.clone(), import: Default::default(), app, worker: Some(worker), panel: Default::default(), failure: None })
    }

    fn pending(&self) -> bool {
        self.app.picker.as_ref().is_some_and(Picker::pending)
    }

    fn update(&mut self) {
        if self.worker.as_ref().is_some_and(JoinHandle::is_finished) {
            let result = self.worker.take().unwrap().join();
            if let Err(reason) = result.unwrap_or_else(|_| {
                eprintln!("模拟器引擎线程异常退出");
                Err("模拟器引擎线程异常退出".into())
            }) {
                self.app.hub.log.push(true, &reason);
                self.failure = Some(reason);
                self.app.save_name = None;
                self.app.closing = false;
                if self.app.picker.is_none() { self.app.hub.request_close(); }
            }
        }
        if self.failure.is_none() { self.app.sync_session(); }
    }

    fn state_label(&self) -> String {
        let state = state_text(
            self.failure.is_some(),
            self.app.closing,
            self.pending(),
            self.app.in_session,
            self.app.hub.power_off(),
            self.app.save_name.as_deref(),
        );
        format!("手环 {} · {state}", self.app.hub.id)
    }

    fn label(&self) -> String {
        let fw = &self.project.firmware;
        format!("{} {} · {}", fw.profile.code, fw.version, self.state_label())
    }
}

/// The short state shown after the device number. Shared by the tab strip
/// cache and tooltip labels so both always agree.
fn state_text<'a>(
    failure: bool,
    closing: bool,
    pending: bool,
    in_session: bool,
    off: bool,
    save_name: Option<&'a str>,
) -> &'a str {
    if failure { "已停止" }
    else if closing { "保存中" }
    else if pending { "开机中" }
    else if !in_session { "启动器" }
    else if off { "已关机" }
    else { save_name.unwrap_or("临时") }
}

impl Drop for Tab {
    fn drop(&mut self) {
        self.app.hub.request_close();
        // Disconnect the launch channel before joining a worker waiting for power-on.
        self.app.picker.take();
        if let Some(worker) = self.worker.take() {
            if worker.join().is_err() { eprintln!("模拟器引擎线程异常退出"); }
        }
    }
}

struct Workspace {
    tabs: Vec<Tab>,
    active: usize,
    next_id: u64,
    new_firmware: system::Import,
    strip: tab_bar::TabBar,
    close_queue: VecDeque<u64>,
    show_log: bool,
    exiting: bool,
    deadline: Option<Instant>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Action {
    Select(usize), Add, AddFirmware, Close(usize), CloseOthers(usize), CloseRight(usize),
    Move(usize, usize), Logs,
}

impl Workspace {
    fn activate(&mut self, index: usize, ctx: &Context) {
        let old = &mut self.tabs[self.active].app;
        old.hub.visible.store(false, Ordering::Relaxed);
        old.handle_pointer(PointerAction::Gone, Pos2::ZERO, Rect::NOTHING);
        ctx.memory_mut(|m| m.stop_text_input());
        self.active = index;
        ctx.send_viewport_cmd(ViewportCommand::Title(format!("{} · 手环模拟器", self.tabs[index].project.firmware.profile.name)));
        self.strip.reveal = true;
        let app = &mut self.tabs[index].app;
        app.hub.visible.store(true, Ordering::Relaxed);
        app.current_screen_rect = Rect::NOTHING;
        if !app.in_session {
            if let Some(picker) = &mut app.picker { picker.activated(); }
        }
        ctx.request_repaint();
    }

    fn insert_tab(&mut self, tab: Tab, ctx: &Context) {
        self.next_id += 1;
        self.tabs.push(tab);
        self.activate(self.tabs.len() - 1, ctx);
    }

    fn apply(&mut self, action: Action, ctx: &Context) {
        match action {
            Action::Select(index) => {
                if index != self.active { self.activate(index, ctx); }
                self.strip.reveal = true;
            }
            Action::Move(from, to) => {
                let current = self.tabs[self.active].app.hub.id;
                let tab = self.tabs.remove(from);
                self.tabs.insert(to, tab);
                self.active = self.tabs.iter().position(|t| t.app.hub.id == current).unwrap();
                self.strip.reveal = true;
            }
            Action::Add => {
                match Tab::spawn(&self.tabs[self.active].project, self.next_id, None, Default::default(), ctx) {
                    Ok(tab) => self.insert_tab(tab, ctx),
                    Err(err) => {
                        self.tabs[self.active].app.hub.log.push(true, &format!("无法新建手环：{err}"));
                        self.show_log = true;
                    }
                }
            }
            Action::AddFirmware => {
                if !self.new_firmware.busy() {
                    self.open_firmware(crate::installer::pick_system());
                }
            }
            Action::Close(index) | Action::CloseOthers(index) | Action::CloseRight(index) => {
                // Queue device IDs, since the user can reorder tabs while a save is in flight.
                for (i, tab) in self.tabs.iter().enumerate() {
                    let target = match action {
                        Action::CloseOthers(_) => i != index,
                        Action::CloseRight(_) => i > index,
                        _ => i == index,
                    };
                    if target && !tab.pending() && !tab.app.closing && !self.close_queue.contains(&tab.app.hub.id) {
                        self.close_queue.push_back(tab.app.hub.id);
                    }
                }
                self.advance_close(ctx);
            }
            Action::Logs => {
                self.show_log = !self.show_log;
                let app = &mut self.tabs[self.active].app;
                app.handle_pointer(PointerAction::Gone, Pos2::ZERO, Rect::NOTHING);
                app.current_screen_rect = Rect::NOTHING;
            }
        }
        ctx.request_repaint();
    }

    fn advance_close(&mut self, ctx: &Context) {
        if self.tabs.iter().any(|t| t.app.closing || t.app.hub.should_close()) { return; }
        if self.exiting {
            if let Some(index) = self.tabs.iter().position(|t| t.app.save_name.is_some()) {
                if index != self.active { self.activate(index, ctx); }
                self.tabs[index].app.begin_close();
            } else if !self.tabs.iter().any(Tab::pending) {
                for tab in &mut self.tabs { tab.app.begin_close(); }
            }
        } else {
            while let Some(id) = self.close_queue.front() {
                if let Some(tab) = self.tabs.iter_mut().find(|t| t.app.hub.id == *id) {
                    if tab.pending() { return; }
                    tab.app.begin_close();
                    self.close_queue.pop_front();
                    break;
                }
                self.close_queue.pop_front();
            }
        }
    }

    // Handle saved boards one by one, including background tabs. Keep the
    // window and the failing board open if its final write needs a decision.
    fn update_tabs(&mut self, ctx: &Context) -> bool {
        if ctx.input(|i| i.viewport().close_requested()) {
            self.exiting = true;
            ctx.send_viewport_cmd(ViewportCommand::CancelClose);
        }
        for tab in &mut self.tabs {
            tab.update();
            // Disconnect the launcher before waiting for its engine worker.
            if tab.app.hub.should_close() { tab.app.picker.take(); }
        }
        for i in (0..self.tabs.len()).rev() {
            if !self.tabs[i].app.hub.should_close() || self.tabs[i].worker.is_some() { continue; }
            let removed_active = i == self.active;
            self.tabs.remove(i);
            if self.tabs.is_empty() {
                ctx.send_viewport_cmd(ViewportCommand::Close);
                return false;
            }
            if i < self.active { self.active -= 1; }
            if removed_active {
                self.active = i.min(self.tabs.len() - 1);
                self.activate(self.active, ctx);
            }
            self.strip.reveal = true;
        }
        if let Some(i) = self.tabs.iter().position(|t| t.app.closing &&
            t.app.hub.saves.lock().unwrap().close_error.is_some()) {
            if i != self.active { self.activate(i, ctx); }
        }
        self.advance_close(ctx);
        if self.exiting || !self.close_queue.is_empty() || self.tabs.iter().any(|t| t.pending() || t.app.closing || t.app.hub.should_close()) {
            ctx.request_repaint_after(REPAINT_AFTER);
        }
        !self.tabs[self.active].app.hub.should_close()
    }
}

impl App for Workspace {
    fn raw_input_hook(&mut self, ctx: &Context, input: &mut egui::RawInput) {
        if self.tabs.is_empty() || self.exiting { return; }
        // The menu owns this batch of input even if a shortcut dismisses it.
        let popup_was_open = egui::Popup::is_any_open(ctx);
        // Consume tab shortcuts before egui can move focus or edit a save name.
        input.events.retain(|event| {
            if self.tabs[self.active].app.closing { return true; }
            let Some(action) = shortcuts::shortcut(event, self.active, self.tabs.len()) else { return true; };
            egui::Popup::close_all(ctx);
            self.apply(action, ctx);
            false
        });
        let tab = &mut self.tabs[self.active];
        // SimulatorApp handles right-clicks and touches before egui dispatches
        // widgets. A menu floating over the display must own its input.
        if popup_was_open || input.events.iter().any(|e| matches!(e, egui::Event::WindowFocused(false))) {
            tab.app.handle_pointer(PointerAction::Gone, Pos2::ZERO, Rect::NOTHING);
            return;
        }
        if tab.failure.is_some() { return; }
        if tab.can_import() && !input.dropped_files.is_empty() {
            tab.drop_system(&input.dropped_files);
            input.dropped_files.clear();
            ctx.request_repaint();
            return;
        }
        let bar_click = |e: &egui::Event| matches!(e,
            egui::Event::PointerButton { pos, button: egui::PointerButton::Secondary, .. } if pos.y < BAR);
        if input.events.iter().any(bar_click) {
            let mut device = input.clone();
            device.events.retain(|e| !bar_click(e));
            tab.app.raw_input_hook(ctx, &mut device);
        } else {
            tab.app.raw_input_hook(ctx, input);
        }
    }

    fn ui(&mut self, ui: &mut Ui, frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        if let Some(end) = self.deadline {
            if Instant::now() >= end {
                self.deadline = None;
                self.exiting = true;
            }
            ctx.request_repaint_after(end.saturating_duration_since(Instant::now()));
        }
        if self.tabs.is_empty() || !self.update_tabs(&ctx) { return; }
        let bounds = ui.max_rect();
        let mut bar = bounds;
        bar.set_height(BAR);
        let locked = self.exiting || self.tabs[self.active].app.closing;
        if !locked {
            self.finish_import(&ctx);
            if let Some(action) = self.strip.show(ui, bar, &self.tabs, self.active, self.show_log, self.new_firmware.busy()) {
                self.apply(action, &ctx);
            }
        } else {
            ui.painter().rect_filled(bar, 0., BAR_BG);
            ui.painter().text(bar.center(), egui::Align2::CENTER_CENTER, self.tabs[self.active].label(),
                              egui::FontId::proportional(15.), ACCENT);
        }
        let tab = &mut self.tabs[self.active];
        let id = tab.app.hub.id;
        let mut body = bounds;
        body.set_top(bar.bottom());
        if self.show_log && !tab.app.closing {
            let mut panel = body;
            let height = (body.height() * 0.34).clamp(145., 300.);
            panel.set_top((body.bottom() - height).max(body.top() + 360.));
            body.set_bottom(panel.top());
            let mut console = ui.new_child(UiBuilder::new().id_salt(("log", id)).max_rect(panel));
            console.shrink_clip_rect(panel);
            // LogPanel schedules its own refresh while live and none while paused.
            tab.panel.show(&mut console, &tab.app.hub.log);
        }
        let mut content = ui.new_child(UiBuilder::new().id_salt(("device", id)).max_rect(body));
        content.shrink_clip_rect(body);
        if let Some(error) = &tab.failure {
            content.vertical_centered(|ui| {
                ui.add_space(50.);
                ui.heading("手环已停止");
                ui.colored_label(Color32::LIGHT_RED, error);
                ui.label("可查看运行日志，或点击上方“＋”新建手环。");
            });
        } else {
            if !self.exiting && tab.can_import() && tab.system_bar(&mut content) { return; }
            let closing = tab.app.closing;
            tab.app.ui(&mut content, frame);
            if closing && !tab.app.closing {
                self.exiting = false;
                self.close_queue.clear();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{Event, PointerButton, RawInput};

    mod navigation;

    pub(super) fn context() -> Context {
        let ctx = Context::default();
        crate::companion::install_test_font(&ctx);
        ctx
    }

    fn test_project() -> Project {
        Project { root: ".".into(), source: None, startup: Default::default(), firmware: n67_core::firmware::N67.reference(), files: None }
    }

    pub(super) fn boards() -> (Workspace, Vec<mpsc::Receiver<GuiEvent>>) {
        let mut receivers = Vec::new();
        let tabs = (1..=2).map(|id| {
            let (mut hub, rx) = GuiHub::new();
            receivers.push(rx);
            hub.id = id;
            let mut app = SimulatorApp::new(hub, n67_core::firmware::N67.reference());
            app.in_session = true;
            Tab { project: test_project(), import: Default::default(), app, panel: Default::default(), worker: None, failure: None }
        }).collect();
        (Workspace { tabs, active: 0, next_id: 3,
            new_firmware: Default::default(),
            strip: Default::default(), close_queue: VecDeque::new(),
            show_log: false, exiting: false, deadline: None }, receivers)
    }

    pub(super) fn render(app: &mut Workspace, ctx: &Context, input: Vec<Event>) {
        let mut raw = RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(720., 646.))),
            events: input, ..Default::default()
        };
        app.raw_input_hook(ctx, &mut raw);
        let _ = ctx.run_ui(raw, |ui| app.ui(ui, &mut eframe::Frame::_new_kittest()));
    }

    #[test]
    fn switching_tabs_releases_the_old_touch_and_ignores_log_clicks() {
        let (mut app, rx) = boards();
        let ctx = context();
        let click = |pos| Event::PointerButton { pos, button: PointerButton::Primary,
            pressed: true, modifiers: Default::default() };
        render(&mut app, &ctx, vec![]);
        let center = app.tabs[0].app.current_screen_rect.center();
        render(&mut app, &ctx, vec![click(center)]);
        app.apply(Action::Select(1), &ctx);
        assert!(matches!(rx[0].try_recv(), Ok(GuiEvent::Touch { event: EV_DOWN, .. })));
        assert!(matches!(rx[0].try_recv(), Ok(GuiEvent::Touch { event: EV_UP, .. })));
        app.apply(Action::Logs, &ctx);
        render(&mut app, &ctx, vec![]);
        assert!(app.tabs[1].app.current_screen_rect.bottom() <= 450.);
        render(&mut app, &ctx, vec![click(Pos2::new(100., 575.))]);
        assert!(rx[1].try_recv().is_err());
        render(&mut app, &ctx, vec![click(center)]);
        assert!(matches!(rx[1].try_recv(), Ok(GuiEvent::Touch { event: EV_DOWN, .. })));
        assert!(rx[0].try_recv().is_err());
    }

    #[test]
    fn close_all_waits_for_each_saved_device_and_preserves_a_failed_write() {
        let (mut app, rx) = boards();
        let ctx = context();
        for tab in &mut app.tabs { tab.app.save_name = Some(tab.label()); }
        app.active = 1;
        app.exiting = true;
        render(&mut app, &ctx, vec![]);
        assert_eq!(rx[0].try_recv(), Ok(GuiEvent::SaveAndClose));
        assert!(rx[1].try_recv().is_err());
        app.tabs[0].app.hub.close_failed("只读".into());
        render(&mut app, &ctx, vec![]);
        assert_eq!(app.tabs.len(), 2);
        assert_eq!(app.active, 0);
        assert!(rx[0].try_recv().is_err());
        app.tabs[0].app.hub.request_close();
        render(&mut app, &ctx, vec![]);
        assert_eq!(app.tabs.len(), 1);
        assert_eq!(app.tabs[0].app.hub.id, 2);
        assert_eq!(rx[1].try_recv(), Ok(GuiEvent::SaveAndClose));
        app.tabs[0].app.hub.request_close();
        render(&mut app, &ctx, vec![]);
        assert!(app.tabs.is_empty());
    }

    #[test]
    fn closing_one_temporary_tab_does_not_stop_its_neighbor() {
        let (mut app, _rx) = boards();
        let ctx = context();
        app.apply(Action::Close(app.active), &ctx);
        render(&mut app, &ctx, vec![]);
        assert_eq!(app.tabs.len(), 1);
        assert_eq!(app.tabs[0].app.hub.id, 2);
        assert!(!app.tabs[0].app.hub.should_close());
        assert!(!app.exiting);
    }

    #[test]
    fn new_tab_keeps_the_current_board_alive_and_waits_for_power() {
        let (mut app, _rx) = boards();
        let ctx = context();
        render(&mut app, &ctx, vec![]);
        app.apply(Action::Add, &ctx);
        render(&mut app, &ctx, vec![]);
        assert_eq!(app.active, 2);
        assert!(app.tabs[0].app.in_session && !app.tabs[0].app.hub.should_close());
        assert!(!app.tabs[2].app.in_session && !app.tabs[2].pending());
        assert_ne!(app.tabs[0].app.hub.id, app.tabs[2].app.hub.id);
        assert!(!Arc::ptr_eq(&app.tabs[0].app.hub.frame, &app.tabs[2].app.hub.frame));
        app.apply(Action::Close(app.active), &ctx);
        let end = Instant::now() + Duration::from_secs(3);
        while app.tabs.len() == 3 && Instant::now() < end {
            render(&mut app, &ctx, vec![]);
            std::thread::yield_now();
        }
        assert_eq!(app.tabs.len(), 2);
    }
}

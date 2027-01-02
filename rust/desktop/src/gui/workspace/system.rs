//! One creation flow for a fresh launcher, the home page, file drops and Ctrl+O.
use super::{Image, LogBuffer, Project, Tab, Workspace};
use crate::catalog::{Device, Preview, Store};
use eframe::egui::{self, Color32, RichText, Ui, ViewportCommand};
use std::{
    path::{Path, PathBuf},
    sync::mpsc,
    thread,
    time::Duration,
};

mod form;
use form::{Command, Draft};

type Prepared = (Project, Image, LogBuffer);

#[derive(Default)]
pub(super) struct Import {
    pending: Option<mpsc::Receiver<Result<Prepared, String>>>,
    checking: Option<mpsc::Receiver<Result<Preview, String>>>,
    draft: Option<Draft>,
    error: Option<String>,
    new_save: bool,
    choices: Option<Result<Vec<Device>, String>>,
}

impl Import {
    pub(super) fn busy(&self) -> bool {
        self.pending.is_some() || self.checking.is_some()
    }
    pub(super) fn editing(&self) -> bool {
        self.draft.is_some()
    }

    pub(super) fn saving(&self) -> bool {
        self.pending.is_some()
    }

    // Closing a launcher may discard a preview, but never interrupt a confirmed disk write.
    fn wait_on_exit(&mut self, ctx: &egui::Context) -> bool {
        let Some(rx) = &self.pending else {
            return false;
        };
        if matches!(rx.try_recv(), Err(mpsc::TryRecvError::Empty)) {
            ctx.request_repaint_after(Duration::from_millis(40));
            return true;
        }
        *self = Self::default();
        false
    }

    pub(super) fn drops(&mut self, root: &Path, files: &[egui::DroppedFileHandle]) {
        if self.pending.is_some() {
            return;
        }
        match files {
            [] => (),
            [file] => self.choose(root, Ok(Some(file.path().to_owned()))),
            _ => self.choose(root, Err("请一次只拖入一个 .bin 或 .zip 固件。".into())),
        }
    }

    fn choose(&mut self, root: &Path, selection: Result<Option<PathBuf>, String>) {
        if matches!(selection, Ok(None)) || self.pending.is_some() {
            return;
        }
        // Dropping an old receiver also discards a late result after another drop or Esc.
        self.checking = None;
        self.new_save = false;
        let draft = self.draft.get_or_insert_with(Default::default);
        draft.preview = None;
        draft.source = None;
        self.error = None;
        let path = match selection {
            Ok(Some(path)) => path,
            Ok(None) => return,
            Err(e) => {
                self.error = Some(e);
                return;
            }
        };
        if !n67_core::import::is_system_file(&path) {
            self.error = Some("请选择 .bin 或 .zip 固件。表盘请在开机后按 F10 安装。".into());
            return;
        }
        draft.source = Some(path.clone());
        let root = root.to_owned();
        let (tx, rx) = mpsc::channel();
        match thread::Builder::new()
            .name("firmware-preview".into())
            .spawn(move || {
                let _ = tx.send(Store::launcher().and_then(|store| store.preview(&root, &path)));
            }) {
            Ok(_) => self.checking = Some(rx),
            Err(e) => self.error = Some(format!("无法开始校验：{e}")),
        }
    }

    fn run(
        &mut self,
        log: LogBuffer,
        work: impl FnOnce(Store) -> Result<(Project, Image), String> + Send + 'static,
    ) {
        if self.busy() {
            return;
        }
        let (tx, rx) = mpsc::channel();
        self.error = None;
        match thread::Builder::new()
            .name("system-import".into())
            .spawn(move || {
                let result = crate::logged(&log, || Store::launcher().and_then(work));
                let _ = tx.send(result.map(|(project, image)| (project, image, log)));
            }) {
            Ok(_) => self.pending = Some(rx),
            Err(e) => self.error = Some(format!("无法开始导入：{e}")),
        }
    }

    fn poll(&mut self, id: u64, ctx: &egui::Context) -> Option<Tab> {
        if let Some(rx) = &self.checking {
            let result = match rx.try_recv() {
                Ok(result) => result,
                Err(mpsc::TryRecvError::Empty) => {
                    ctx.request_repaint_after(Duration::from_millis(40));
                    return None;
                }
                Err(mpsc::TryRecvError::Disconnected) => Err("校验意外中断，请重新选择。".into()),
            };
            self.checking = None;
            match result {
                Ok(preview) => {
                    if let Some(draft) = &mut self.draft {
                        draft.preview = Some(preview);
                    }
                }
                Err(e) => self.error = Some(format!("导入失败：{e}")),
            }
            ctx.request_repaint();
        }
        let result = match self.pending.as_ref()?.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Empty) => {
                ctx.request_repaint_after(Duration::from_millis(40));
                return None;
            }
            Err(mpsc::TryRecvError::Disconnected) => Err("读取中断，请重试。".into()),
        };
        self.pending = None;
        ctx.request_repaint();
        match result.and_then(|(project, image, log)| {
            Tab::spawn(&project, id, Some(image), log, ctx)
                .map_err(|e| format!("无法载入系统：{e}"))
        }) {
            Ok(mut tab) => {
                if self.new_save {
                    if let Some(picker) = &mut tab.app.picker {
                        picker.start_new_save();
                    }
                }
                *self = Self::default();
                Some(tab)
            }
            Err(e) => {
                self.error = Some(format!("导入失败：{e}"));
                None
            }
        }
    }

    pub(super) fn editor(&mut self, ui: &mut Ui, root: &Path, log: LogBuffer) {
        let draft = self.draft.as_mut().expect("device editor");
        let action = draft.show(
            ui,
            self.checking.is_some(),
            self.pending.is_some(),
            self.error.as_deref(),
        );
        let root = root.to_owned();
        match action {
            Command::None => return,
            Command::Cancel => *self = Self::default(),
            Command::Choose => self.choose(&root, crate::installer::pick_system()),
            Command::Switch(device) => {
                self.new_save = true;
                self.run(log, move |store| store.select(&root, &device));
            }
            Command::Repair => {
                let Some(preview) = draft.preview.clone() else {
                    return;
                };
                self.run(log, move |store| {
                    store.create(&root, &preview, &preview.default_name())
                });
            }
            Command::Create(name) => {
                let Some(preview) = draft.preview.clone() else {
                    return;
                };
                self.new_save = false;
                self.run(log, move |store| store.create(&root, &preview, &name));
            }
        }
        ui.ctx().request_repaint();
    }
}

impl Workspace {
    pub(super) fn wait_for_imports(&mut self, ctx: &egui::Context) -> bool {
        self.new_firmware.wait_on_exit(ctx)
            || self.tabs.iter_mut().any(|tab| tab.import.wait_on_exit(ctx))
    }

    pub(super) fn device_input(&mut self, input: &mut egui::RawInput) -> bool {
        let tab = &mut self.tabs[self.active];
        let import = if self.new_firmware.editing() {
            &mut self.new_firmware
        } else {
            &mut tab.import
        };
        if !import.editing() && !import.saving() {
            return false;
        }
        import.drops(&tab.project.root, &input.dropped_files);
        input.dropped_files.clear();
        true
    }

    pub(super) fn device_page(&mut self, ui: &mut Ui) -> bool {
        self.finish_import(ui.ctx());
        let tab = &mut self.tabs[self.active];
        if self.new_firmware.editing() {
            self.new_firmware
                .editor(ui, &tab.project.root, LogBuffer::default());
            return true;
        }
        if tab.import.editing() || tab.import.saving() {
            tab.system_bar(ui);
            return true;
        }
        false
    }

    pub(super) fn open_firmware(&mut self, selection: Result<Option<PathBuf>, String>) {
        self.new_firmware
            .choose(&self.tabs[self.active].project.root, selection);
    }

    pub(super) fn finish_import(&mut self, ctx: &egui::Context) {
        if let Some(tab) = self.new_firmware.poll(self.next_id, ctx) {
            self.insert_tab(tab, ctx);
        }
    }
}

impl Tab {
    pub(super) fn can_import(&self) -> bool {
        !self.app.in_session
            && !self.app.closing
            && !self.pending()
            && self.app.picker.is_some()
            && !self.app.hub.should_close()
    }

    pub(super) fn drop_system(&mut self, files: &[egui::DroppedFileHandle]) {
        self.import.drops(&self.project.root, files);
    }

    // A replacement receives a fresh engine and picker only after the managed copy is ready.
    pub(super) fn system_bar(&mut self, ui: &mut Ui) -> bool {
        if let Some(tab) = self.import.poll(self.app.hub.id, ui.ctx()) {
            *self = tab;
            ui.ctx().send_viewport_cmd(ViewportCommand::Title(format!(
                "{} · 手环模拟器",
                self.project.firmware.profile.name
            )));
            return true;
        }
        if self.import.editing() {
            self.import
                .editor(ui, &self.project.root, self.app.hub.log.clone());
            return true;
        }
        if self.import.busy() {
            ui.centered_and_justified(|ui| ui.label("正在切换设备…"));
            return true;
        }
        let compact = ui.available_height() < 500.;
        let fw = &self.project.firmware;
        let selected = self
            .project
            .device
            .as_ref()
            .map(Device::label)
            .unwrap_or_else(|| {
                format!(
                    "{} ({})  ·  {}",
                    fw.profile.name, fw.version, fw.profile.code
                )
            });
        let mut choice = None;
        let mut create = false;
        let mut pick = false;
        egui::Frame::new()
            .fill(super::BAR_BG)
            .inner_margin(egui::Margin::symmetric(
                if compact { 12 } else { 24 },
                if compact { 7 } else { 15 },
            ))
            .show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.spacing_mut().item_spacing = egui::vec2(10., 9.);
                ui.spacing_mut().interact_size.y = if compact { 30. } else { 36. };
                ui.horizontal(|ui| {
                    ui.label(RichText::new("设备").strong().size(16.));
                    let width = (ui.available_width() - 214.).max(115.);
                    let combo = egui::ComboBox::from_id_salt("device-selector")
                        .width(width)
                        .truncate()
                        .selected_text(&selected);
                    let response = combo.show_ui(ui, |ui| {
                        let entries = self.import.choices.get_or_insert_with(|| {
                            Store::launcher().and_then(|s| s.devices(&self.project.root))
                        });
                        match entries {
                            Ok(devices) => {
                                for d in devices {
                                    let active = d.matches(fw)
                                        && (self.project.device.is_some()
                                            || self.project.source.is_none());
                                    if ui.selectable_label(active, d.label()).clicked() && !active {
                                        choice = Some(d.clone());
                                    }
                                }
                            }
                            Err(e) => {
                                ui.colored_label(Color32::LIGHT_RED, e.as_str());
                            }
                        }
                        ui.separator();
                        create |= ui.button("＋ 新建设备").clicked();
                    });
                    if response.inner.is_none() {
                        self.import.choices = None;
                    }
                    response.response.on_hover_text(&selected);
                    let h = ui.spacing().interact_size.y;
                    create |= ui
                        .add_sized([94., h], egui::Button::new("新建设备").corner_radius(7))
                        .clicked();
                    pick = ui.add_sized([98., h], form::primary("导入固件")).clicked();
                });
                if let Some(error) = &self.import.error {
                    ui.colored_label(Color32::LIGHT_RED, error);
                } else if !compact {
                    ui.horizontal(|ui| {
                        ui.colored_label(
                            if fw.full_support() {
                                form::MINT
                            } else {
                                super::ACCENT
                            },
                            fw.support().label(),
                        );
                        ui.add(
                            egui::Label::new(
                                RichText::new(
                                    "拖入 .bin / .zip 添加其他固件，同一设备的不同环境请使用存档。",
                                )
                                .color(form::MUTED)
                                .size(13.),
                            )
                            .truncate(),
                        );
                    });
                }
            });
        if pick {
            self.import
                .choose(&self.project.root, crate::installer::pick_system());
        } else if create {
            self.import.error = None;
            self.import.draft = Some(Draft::default());
        } else if let Some(target) = choice {
            let root = self.project.root.clone();
            self.import
                .run(self.app.hub.log.clone(), move |s| s.select(&root, &target));
        }
        let changed = self.import.busy() || self.import.editing();
        if changed {
            ui.ctx().request_repaint();
        }
        changed
    }
}

struct Setup {
    root: PathBuf,
    import: Import,
    workspace: Option<Workspace>,
    closing: bool,
}

pub(crate) fn run_setup(root: PathBuf, font: Vec<u8>) -> eframe::Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_drag_and_drop(true)
            .with_inner_size([
                super::DEFAULT_WINDOW_W + super::TOOLBAR_W,
                super::DEFAULT_WINDOW_H + super::BAR,
            ])
            .with_min_inner_size([540., 551.]),
        run_and_return: true,
        ..Default::default()
    };
    eframe::run_native(
        "手环模拟器启动器",
        options,
        Box::new(move |cc| {
            let mut fonts = egui::FontDefinitions::empty();
            fonts
                .font_data
                .insert("setup".into(), egui::FontData::from_owned(font).into());
            for family in [egui::FontFamily::Proportional, egui::FontFamily::Monospace] {
                fonts.families.insert(family, vec!["setup".into()]);
            }
            cc.egui_ctx.set_fonts(fonts);
            cc.egui_ctx.set_theme(egui::Theme::Dark);
            Ok(Box::new(Setup {
                root,
                import: Import {
                    draft: Some(Draft::default()),
                    ..Default::default()
                },
                workspace: None,
                closing: false,
            }))
        }),
    )
}

impl eframe::App for Setup {
    fn raw_input_hook(&mut self, ctx: &egui::Context, input: &mut egui::RawInput) {
        if let Some(ws) = &mut self.workspace {
            return ws.raw_input_hook(ctx, input);
        }
        self.import.drops(&self.root, &input.dropped_files);
        input.dropped_files.clear();
    }

    fn ui(&mut self, ui: &mut Ui, frame: &mut eframe::Frame) {
        if let Some(ws) = &mut self.workspace {
            return ws.ui(ui, frame);
        }
        self.closing |= ui.input(|i| i.viewport().close_requested());
        if self.closing {
            if self.import.wait_on_exit(ui.ctx()) {
                ui.ctx().send_viewport_cmd(ViewportCommand::CancelClose);
                ui.centered_and_justified(|ui| ui.label("正在保存设备，完成后将关闭…"));
            } else {
                ui.ctx().send_viewport_cmd(ViewportCommand::Close);
            }
            return;
        }
        if let Some(tab) = self.import.poll(1, ui.ctx()) {
            ui.ctx().send_viewport_cmd(ViewportCommand::Title(format!(
                "{} · 手环模拟器",
                tab.project.firmware.profile.name
            )));
            self.workspace = Some(Workspace::first(tab));
            return;
        }
        if self.import.editing() {
            self.import.editor(ui, &self.root, LogBuffer::default());
        }
        if !self.import.editing() {
            ui.ctx().send_viewport_cmd(ViewportCommand::Close);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gui::workspace::tests::{boards, context, render};
    use std::sync::Arc;

    #[test]
    fn cancel_or_invalid_firmware_keeps_running_tabs_and_next_id() {
        let (mut window, _receivers) = boards();
        let ctx = context();
        window.open_firmware(Ok(None));
        assert!(!window.new_firmware.busy() && !window.show_log);
        window.open_firmware(Ok(Some("not-firmware.txt".into())));
        render(&mut window, &ctx, vec![]);
        assert!(!window.show_log && window.new_firmware.error.is_some());
        window.open_firmware(Ok(Some("missing-system.ZIP".into())));
        let end = std::time::Instant::now() + Duration::from_secs(5);
        while window.new_firmware.busy() && std::time::Instant::now() < end {
            render(&mut window, &ctx, vec![]);
        }
        assert!(!window.show_log && !window.new_firmware.busy());
        assert!(window
            .new_firmware
            .error
            .as_deref()
            .unwrap()
            .contains("导入失败"));
        assert_eq!(
            (window.tabs.len(), window.active, window.next_id),
            (2, 0, 3)
        );
        assert!(window.tabs.iter().all(|t| t.app.in_session));
    }

    #[test]
    fn validated_firmware_gets_a_fresh_launcher_even_after_another_tab_opens() {
        let (mut window, _receivers) = boards();
        let ctx = context();
        let mut project = window.tabs[0].project.clone();
        project.source = Some("other.zip".into());
        project.firmware = n67_core::firmware::P67.reference();
        let image = Image {
            system: Default::default(),
            ap: Vec::new(),
            resource: None,
            firmware: project.firmware.clone(),
        };
        let (tx, rx) = mpsc::channel();
        window.new_firmware.pending = Some(rx);
        window.apply(super::super::Action::Add, &ctx);
        render(&mut window, &ctx, vec![]);
        assert_eq!(window.tabs[2].app.hub.id, 3);
        assert!(window.tabs[2].label().contains("N67CN 3.1.175"));
        tx.send(Ok((project, image, LogBuffer::default()))).unwrap();
        render(&mut window, &ctx, vec![]);
        let tab = &window.tabs[window.active];
        assert_eq!(
            (window.tabs.len(), tab.app.hub.id, window.next_id),
            (4, 4, 5)
        );
        assert!(tab.can_import() && !tab.app.in_session);
        assert!(tab.label().contains("P67CN 3.101.042"));
        assert_eq!(tab.app.firmware.profile.code, "P67CN");
        assert!(window.tabs[0].app.in_session && window.tabs[0].project.source.is_none());
    }

    #[test]
    fn tab_label_uses_the_imported_version_and_preserves_save_name() {
        let (mut window, _receivers) = boards();
        let tab = &mut window.tabs[0];
        tab.project.firmware.version = "3.1.999".into();
        tab.app.save_name = Some("运动".into());
        assert_eq!(tab.label(), "N67CN 3.1.999 · 手环 1 · 运动");
    }

    #[derive(Debug)]
    struct Dropped(PathBuf);
    impl egui::DroppedFile for Dropped {
        fn path(&self) -> &std::path::Path {
            &self.0
        }
        fn bytes(&self) -> Result<Vec<u8>, String> {
            unreachable!()
        }
    }

    #[test]
    fn editor_owns_page_drops_and_tab_shortcuts_until_cancel() {
        use eframe::App;
        let (mut window, _receivers) = boards();
        let ctx = context();
        window.apply(super::super::Action::Add, &ctx);
        window.tabs[2].import.draft = Some(Draft::default());
        let mut input = egui::RawInput::default();
        input
            .dropped_files
            .push(Arc::new(Dropped("elsewhere.zip".into())));
        input.events.push(egui::Event::Key {
            key: egui::Key::W,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::CTRL,
        });
        window.raw_input_hook(&ctx, &mut input);
        assert!(input.dropped_files.is_empty() && window.close_queue.is_empty());
        let draft = window.tabs[2].import.draft.as_ref().unwrap();
        assert_eq!(draft.source.as_deref(), Some(Path::new("elsewhere.zip")));
        assert!(window.tabs[2].import.busy());
        render(
            &mut window,
            &ctx,
            vec![egui::Event::Key {
                key: egui::Key::Escape,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Default::default(),
            }],
        );
        assert!(!window.tabs[2].import.editing() && !window.tabs[2].import.busy());
        assert_eq!((window.tabs.len(), window.active), (3, 2));
    }

    #[test]
    fn exit_waits_for_confirmed_import_but_not_for_preview() {
        let (mut window, _receivers) = boards();
        let ctx = context();
        let (_preview, rx) = mpsc::channel();
        window.new_firmware.checking = Some(rx);
        assert!(!window.wait_for_imports(&ctx));
        let (tx, rx) = mpsc::channel();
        window.tabs[0].import.pending = Some(rx);
        assert!(window.wait_for_imports(&ctx));
        tx.send(Err("磁盘不可写".into())).unwrap();
        assert!(!window.wait_for_imports(&ctx));
    }

    #[test]
    fn import_is_limited_to_idle_launchers_and_failure_preserves_the_tab() {
        let (mut window, _receivers) = boards();
        let ctx = context();
        assert!(!window.tabs[0].can_import());
        window.apply(super::super::Action::Add, &ctx);
        let tab = &mut window.tabs[2];
        let id = tab.app.hub.id;
        assert!(tab.can_import());
        let file = Arc::new(Dropped("missing-system.BIN".into())) as egui::DroppedFileHandle;
        tab.drop_system(&[file.clone(), file.clone()]);
        assert!(tab.import.error.as_deref().unwrap().contains("一个"));
        tab.drop_system(&[file]);
        let end = std::time::Instant::now() + Duration::from_secs(5);
        while window.tabs[2].import.busy() && std::time::Instant::now() < end {
            render(&mut window, &ctx, vec![]);
        }
        let tab = &window.tabs[2];
        assert!(tab.import.error.as_deref().unwrap().contains("导入失败"));
        assert_eq!(tab.app.hub.id, id);
        assert!(tab.can_import() && tab.project.source.is_none());
        assert!(window.tabs[0].app.in_session);
    }
}

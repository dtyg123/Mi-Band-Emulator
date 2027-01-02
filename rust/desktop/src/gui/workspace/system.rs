//! System images belong to the launcher. File drops inside a running device
//! still go to the file manager or the watchface installer.
use super::{Image, LogBuffer, Project, Tab, Workspace};
use eframe::egui::{self, Color32, RichText, Ui, ViewportCommand};
use std::{path::PathBuf, sync::mpsc, thread, time::Duration};

type Prepared = (Project, Image, LogBuffer);

#[derive(Default)]
pub(super) struct Import {
    pending: Option<mpsc::Receiver<Result<Prepared, String>>>,
    error: Option<String>,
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
        if self.import.pending.is_some() {
            return;
        }
        match files {
            [file] => self.load_system(Some(file.path().to_owned())),
            _ => self.import.error = Some("请一次只拖入一个系统 .bin 或 .zip 文件".into()),
        }
    }

    fn load_system(&mut self, source: Option<PathBuf>) {
        self.import
            .start(self.project.root.clone(), source, self.app.hub.log.clone());
    }
}

impl Import {
    pub(super) fn busy(&self) -> bool {
        self.pending.is_some()
    }

    fn start(&mut self, root: PathBuf, source: Option<PathBuf>, log: LogBuffer) {
        if let Some(path) = &source {
            if !n67_core::import::is_system_file(path) {
                self.error =
                    Some("请选择系统 .bin 或 .zip 文件。表盘请在开机后按 F10 安装。".into());
                return;
            }
        }
        let (tx, rx) = mpsc::channel();
        self.error = None;
        match thread::Builder::new()
            .name("system-import".into())
            .spawn(move || {
                let result = crate::logged(&log, || Project::load(root, source, false));
                let _ = tx.send(result.map(|(project, image)| (project, image, log)));
            }) {
            Ok(_) => self.pending = Some(rx),
            Err(e) => self.error = Some(format!("无法开始导入：{e}")),
        }
    }

    // Allocate the worker and save picker only after the firmware is validated.
    fn poll(&mut self, id: u64, ctx: &egui::Context) -> Option<Tab> {
        let result = match self.pending.as_ref()?.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Empty) => {
                ctx.request_repaint_after(Duration::from_millis(40));
                return None;
            }
            Err(mpsc::TryRecvError::Disconnected) => Err("系统读取线程已退出".into()),
        };
        self.pending = None;
        ctx.request_repaint();
        match result.and_then(|(project, image, log)| {
            Tab::spawn(&project, id, Some(image), log, ctx)
                .map_err(|e| format!("无法载入系统：{e}"))
        }) {
            Ok(tab) => Some(tab),
            Err(e) => {
                self.error = Some(format!("导入失败：{e}"));
                None
            }
        }
    }
}

impl Workspace {
    pub(super) fn open_firmware(&mut self, selection: Result<Option<PathBuf>, String>) {
        match selection {
            Ok(Some(path)) => {
                let root = self.tabs[self.active].project.root.clone();
                self.new_firmware
                    .start(root, Some(path), LogBuffer::default());
            }
            Ok(None) => (),
            Err(e) => self.new_firmware.error = Some(format!("无法选择固件：{e}")),
        }
    }

    pub(super) fn finish_import(&mut self, ctx: &egui::Context) {
        // Other tabs may have been created or reordered during validation.
        if let Some(tab) = self.new_firmware.poll(self.next_id, ctx) {
            self.insert_tab(tab, ctx);
        }
        if let Some(error) = self.new_firmware.error.take() {
            self.tabs[self.active].app.hub.log.push(true, &error);
            self.show_log = true;
        }
    }
}

impl Tab {
    // Block power-on until the new model, resource paths and save picker all agree.
    pub(super) fn system_bar(&mut self, ui: &mut Ui) -> bool {
        if self.import.busy() {
            if let Some(tab) = self.import.poll(self.app.hub.id, ui.ctx()) {
                *self = tab;
                ui.ctx().send_viewport_cmd(ViewportCommand::Title(format!(
                    "{} · 手环模拟器",
                    self.project.firmware.profile.name
                )));
            } else if self.import.busy() {
                ui.centered_and_justified(|ui| ui.label("正在校验并准备系统镜像…"));
            }
            return true;
        }

        egui::Frame::new()
            .fill(super::BAR_BG)
            .inner_margin(egui::Margin::symmetric(12, 6))
            .show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.horizontal(|ui| {
                    if ui
                        .add_sized(
                            [96., 30.],
                            egui::Button::new(RichText::new("更换固件").color(super::ACCENT)),
                        )
                        .on_hover_text("选择或拖入 .bin 或升级 .zip，自动识别型号，仅更换当前标签的系统")
                        .clicked()
                    {
                        match crate::installer::pick_system() {
                            Ok(Some(file)) => self.load_system(Some(file)),
                            Ok(None) => (),
                            Err(e) => self.import.error = Some(e),
                        }
                    }
                    if self.project.source.is_some() && ui.button("恢复默认").clicked() {
                        self.load_system(None);
                    }
                    let fw = &self.project.firmware;
                    ui.label(format!("{} {} · {}", fw.profile.code, fw.version, fw.support().label()))
                        .on_hover_text(fw.to_string());
                    if let Some(path) = &self.project.source {
                        let name = path.file_name().unwrap_or_default().to_string_lossy();
                        ui.add(egui::Label::new(name.as_ref()).truncate())
                            .on_hover_text(path.display().to_string());
                    } else {
                        ui.add(egui::Label::new("拖入 .bin / .zip 更换本标签固件").truncate());
                    }
                });
                if let Some(error) = &self.import.error {
                    ui.add(
                        egui::Label::new(RichText::new(error).color(Color32::LIGHT_RED)).truncate(),
                    )
                    .on_hover_text(error);
                }
            });
        if self.import.pending.is_some() {
            ui.ctx().request_repaint();
        }
        self.import.pending.is_some()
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
        assert!(window.show_log);
        window.show_log = false;
        window.open_firmware(Ok(Some("missing-system.ZIP".into())));
        let end = std::time::Instant::now() + Duration::from_secs(5);
        while window.new_firmware.busy() && std::time::Instant::now() < end {
            render(&mut window, &ctx, vec![]);
        }
        assert!(window.show_log && !window.new_firmware.busy());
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
        while window.tabs[2].import.pending.is_some() && std::time::Instant::now() < end {
            render(&mut window, &ctx, vec![]);
        }
        let tab = &window.tabs[2];
        assert!(tab.import.error.as_deref().unwrap().contains("导入失败"));
        assert_eq!(tab.app.hub.id, id);
        assert!(tab.can_import() && tab.project.source.is_none());
        assert!(window.tabs[0].app.in_session);
    }
}

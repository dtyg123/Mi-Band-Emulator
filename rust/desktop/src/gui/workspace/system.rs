//! System images belong to the launcher. File drops inside a running device
//! still go to the file manager or the watchface installer.
use super::{Image, Project, Tab};
use eframe::egui::{self, Color32, RichText, Ui, ViewportCommand};
use std::{path::PathBuf, sync::mpsc, thread, time::Duration};

#[derive(Default)]
pub(super) struct Import {
    pending: Option<mpsc::Receiver<Result<(Project, Image), String>>>,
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
        if let Some(path) = &source {
            if !n67_core::import::is_system_file(path) {
                self.import.error =
                    Some("请选择系统 .bin 或 .zip 文件。表盘请在开机后按 F10 安装。".into());
                return;
            }
        }
        let root = self.project.root.clone();
        let log = self.app.hub.log.clone();
        let (tx, rx) = mpsc::channel();
        self.import.error = None;
        match thread::Builder::new()
            .name("system-import".into())
            .spawn(move || {
                let result = crate::logged(&log, || Project::load(root, source, false));
                let _ = tx.send(result);
            }) {
            Ok(_) => self.import.pending = Some(rx),
            Err(e) => self.import.error = Some(format!("无法开始导入：{e}")),
        }
    }

    // Block power-on until the new model, resource paths and save picker all agree.
    pub(super) fn system_bar(&mut self, ui: &mut Ui) -> bool {
        if let Some(rx) = &self.import.pending {
            let result = match rx.try_recv() {
                Ok(result) => result,
                Err(mpsc::TryRecvError::Empty) => {
                    ui.centered_and_justified(|ui| ui.label("正在校验并准备系统镜像…"));
                    ui.ctx().request_repaint_after(Duration::from_millis(40));
                    return true;
                }
                Err(mpsc::TryRecvError::Disconnected) => Err("系统读取线程已退出".into()),
            };
            self.import.pending = None;
            let next = result.and_then(|(project, image)| {
                Self::spawn(
                    &project,
                    self.app.hub.id,
                    Some(image),
                    self.app.hub.log.clone(),
                    ui.ctx(),
                )
                .map_err(|e| format!("无法载入系统：{e}"))
            });
            match next {
                Ok(tab) => {
                    *self = tab;
                    ui.ctx().send_viewport_cmd(ViewportCommand::Title(format!(
                        "{} · 手环模拟器",
                        self.project.firmware.profile.name
                    )));
                }
                Err(e) => self.import.error = Some(format!("导入失败：{e}")),
            }
            ui.ctx().request_repaint();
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
                            egui::Button::new(RichText::new("导入固件").color(super::ACCENT)),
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
                        ui.add(egui::Label::new("可拖入 .bin / .zip").truncate());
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

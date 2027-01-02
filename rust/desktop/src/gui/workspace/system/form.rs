use super::super::ACCENT;
use crate::catalog::{Device, Preview};
use eframe::egui::{
    self, vec2, Align, Align2, Button, Color32, FontId, Frame, Key, Label, Layout, RichText, Sense,
    Stroke, Ui,
};
use std::path::PathBuf;

#[cfg(test)]
mod tests;

pub(super) const MUTED: Color32 = Color32::from_rgb(169, 186, 205);
pub(super) const MINT: Color32 = Color32::from_rgb(127, 224, 182);
const PANEL: Color32 = Color32::from_rgb(26, 32, 42);
const BASE: Color32 = Color32::from_rgb(17, 21, 29);
const WHITE: Color32 = Color32::from_rgb(237, 244, 253);
const WARN: Color32 = Color32::from_rgb(255, 166, 158);

#[derive(Default)]
pub(super) struct Draft {
    pub source: Option<PathBuf>,
    pub preview: Option<Preview>,
    name: String,
}

pub(super) enum Command {
    None,
    Choose,
    Cancel,
    Switch(Device),
    Create(String),
    Repair,
}

pub(super) fn primary(text: &str) -> Button<'_> {
    Button::new(
        RichText::new(text)
            .strong()
            .color(Color32::from_rgb(10, 33, 47)),
    )
    .fill(ACCENT)
    .corner_radius(8)
}

fn step(ui: &mut Ui, index: &str, title: &str) {
    ui.horizontal(|ui| {
        let (r, _) = ui.allocate_exact_size(vec2(22., 22.), Sense::hover());
        ui.painter()
            .circle_filled(r.center(), 10.5, Color32::from_rgb(36, 68, 89));
        ui.painter().text(
            r.center(),
            Align2::CENTER_CENTER,
            index,
            FontId::proportional(13.),
            ACCENT,
        );
        ui.label(RichText::new(title).size(16.).color(WHITE).strong());
    });
}

fn hint(ui: &mut Ui, text: &str) {
    ui.label(RichText::new(text).size(13.).color(MUTED));
}

impl Draft {
    fn file_name(&self) -> String {
        self.source
            .as_deref()
            .and_then(|s| s.file_name())
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned()
    }

    fn drop_zone(&self, ui: &mut Ui, checking: bool, saving: bool, compact: bool) -> bool {
        let (rect, response) = ui.allocate_exact_size(
            vec2(ui.available_width(), if compact { 59. } else { 76. }),
            Sense::click(),
        );
        let active = response.hovered() || ui.input(|i| !i.raw.hovered_files.is_empty());
        let stroke = if active {
            ACCENT
        } else {
            Color32::from_rgb(69, 120, 154)
        };
        let painter = ui.painter_at(rect);
        painter.rect_filled(
            rect,
            9.,
            if active {
                Color32::from_rgb(30, 59, 79)
            } else {
                Color32::from_rgb(23, 45, 61)
            },
        );
        let r = rect.shrink(1.);
        let points = [
            r.left_top(),
            r.right_top(),
            r.right_bottom(),
            r.left_bottom(),
            r.left_top(),
        ];
        painter.extend(egui::Shape::dashed_line(
            &points,
            Stroke::new(1., stroke),
            6.,
            4.,
        ));
        if checking || saving {
            let center = rect.center() - vec2(0., 11.);
            let title = if checking {
                "正在校验固件…"
            } else {
                "正在准备设备…"
            };
            ui.place(
                egui::Rect::from_center_size(center - vec2(80., 0.), vec2(18., 18.)),
                egui::Spinner::new().color(ACCENT),
            );
            painter.text(
                center,
                Align2::CENTER_CENTER,
                title,
                FontId::proportional(16.),
                ACCENT,
            );
            let name = self.file_name();
            let detail = if name.chars().count() > 36 {
                format!("{}…", name.chars().take(35).collect::<String>())
            } else {
                name
            };
            painter.text(
                rect.center() + vec2(0., 12.),
                Align2::CENTER_CENTER,
                detail,
                FontId::proportional(13.),
                MUTED,
            );
            return false;
        }
        let title = if ui.input(|i| !i.raw.hovered_files.is_empty()) {
            "松开鼠标以校验固件"
        } else {
            "点击选择或将固件文件拖放到此处"
        };
        painter.text(
            rect.center() - vec2(0., 11.),
            Align2::CENTER_CENTER,
            title,
            FontId::proportional(17.),
            ACCENT,
        );
        painter.text(
            rect.center() + vec2(0., 13.),
            Align2::CENTER_CENTER,
            "9 Pro 完整系统 .bin    /    10 Pro 升级包 .zip",
            FontId::proportional(13.),
            MUTED,
        );
        response
            .on_hover_cursor(egui::CursorIcon::PointingHand)
            .clicked()
    }

    fn details(&self, ui: &mut Ui, command: &mut Command) {
        Frame::new()
            .inner_margin(11)
            .fill(BASE)
            .corner_radius(9)
            .show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                let Some(p) = &self.preview else {
                    hint(ui, "选择固件后，这里会显示机型、版本和支持程度。");
                    return;
                };
                let fw = &p.firmware;
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(fw.profile.name)
                            .size(18.)
                            .strong()
                            .color(WHITE),
                    );
                    ui.label(
                        RichText::new(format!("{} · {}", fw.profile.code, fw.version)).color(MUTED),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let (fg, bg) = if fw.full_support() {
                            (MINT, Color32::from_rgb(24, 59, 51))
                        } else {
                            (ACCENT, Color32::from_rgb(26, 54, 79))
                        };
                        Frame::new()
                            .inner_margin(egui::Margin::symmetric(7, 3))
                            .fill(bg)
                            .corner_radius(6)
                            .show(ui, |ui| {
                                ui.label(RichText::new(fw.support().label()).size(13.).color(fg));
                            });
                    });
                });
                ui.horizontal(|ui| {
                    let width = (ui.available_width() - 192.).max(80.);
                    ui.add_sized(
                        [width, 20.],
                        Label::new(RichText::new(self.file_name()).size(13.).color(MUTED))
                            .truncate(),
                    )
                    .on_hover_text(p.source.display().to_string());
                    hint(ui, &format!("{:.2} MiB", p.bytes as f64 / 1048576.));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui.link("重新选择固件").clicked() {
                            *command = Command::Choose;
                        }
                    });
                });
            });
    }

    fn existing_device(ui: &mut Ui, device: &Device, repair: bool, command: &mut Command) {
        if repair {
            ui.colored_label(WARN, format!("设备“{}”的固件副本缺失或损坏。", device.name));
            hint(ui, "使用所选文件修复副本，保留设备名称和已有存档。");
            if ui
                .add_sized([190., 35.], primary("修复固件并切换设备"))
                .clicked()
            {
                *command = Command::Repair;
            }
            return;
        }
        let message = format!("已存在相同版本的设备：{}", device.label());
        ui.label(RichText::new(message).color(ACCENT).strong());
        hint(
            ui,
            "在这台设备下新建存档，即可使用独立的测试环境，无需重复导入。",
        );
        ui.horizontal_wrapped(|ui| {
            if ui
                .add_sized([210., 35.], primary("切换到该设备并新建存档"))
                .clicked()
            {
                *command = Command::Switch(device.clone());
            }
            if ui.link("重新选择其他固件").clicked() {
                *command = Command::Choose;
            }
        });
    }

    fn name_field(&mut self, ui: &mut Ui, compact: bool, saving: bool) -> Option<String> {
        step(ui, "3", "设置设备名称");
        let placeholder = self
            .preview
            .as_ref()
            .map(Preview::default_name)
            .unwrap_or_else(|| "识别后自动生成设备名称，也可自行填写".into());
        let field = egui::TextEdit::singleline(&mut self.name)
            .margin(egui::Margin::symmetric(10, 7))
            .hint_text(RichText::new(placeholder).color(MUTED))
            .interactive(!saving);
        ui.add_sized(
            [ui.available_width(), if compact { 32. } else { 38. }],
            field,
        );
        let result = self.preview.as_ref().map(|p| p.name(&self.name));
        if let Some(Err(message)) = &result {
            ui.colored_label(WARN, message);
        }
        hint(ui, "创建后可在该设备下新建多个存档，用于区分不同测试环境。");
        result.and_then(Result::ok)
    }

    pub fn show(
        &mut self,
        ui: &mut Ui,
        checking: bool,
        saving: bool,
        error: Option<&str>,
    ) -> Command {
        if !saving && ui.input(|i| i.key_pressed(Key::Escape)) {
            return Command::Cancel;
        }
        let enter = ui.input(|i| i.key_pressed(Key::Enter));
        let mut command = Command::None;
        let compact = ui.available_height() < 570. || ui.available_width() < 600.;
        let bounds = ui.available_rect_before_wrap();
        ui.painter().rect_filled(bounds, 0., BASE);
        let width = (bounds.width() - 24.).min(638.);
        let x = bounds.center().x - width / 2.;
        let top = ((bounds.height() - if compact { 472. } else { 552. }) / 2.).max(8.);
        let rect =
            egui::Rect::from_min_size(egui::pos2(x, bounds.top()), vec2(width, bounds.height()));
        let mut column = ui.new_child(
            egui::UiBuilder::new()
                .id_salt("create-device")
                .max_rect(rect)
                .layout(Layout::top_down(Align::Min)),
        );
        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(&mut column, |ui| {
                ui.add_space(top);
                let pad = if compact { 14 } else { 21 };
                let card = Frame::new()
                    .fill(PANEL)
                    .corner_radius(15)
                    .inner_margin(pad)
                    .stroke((1., Color32::from_rgb(49, 62, 80)));
                card.show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    ui.spacing_mut().item_spacing = vec2(9., if compact { 5. } else { 8. });
                    ui.label(RichText::new("新建设备").color(WHITE).size(23.).strong());
                    hint(
                        ui,
                        "添加其他机型或固件版本。同一固件下的不同测试环境，请使用存档。",
                    );
                    ui.add_space(2.);
                    step(ui, "1", "选择固件");
                    if self.drop_zone(ui, checking, saving, compact) {
                        command = Command::Choose;
                    }
                    hint(ui, "导入后会复制到启动器目录保存，不会修改或移动原文件。");
                    if let Some(error) = error {
                        ui.colored_label(WARN, error);
                        if ui.link("重新选择").clicked() {
                            command = Command::Choose;
                        }
                    }
                    step(ui, "2", "确认设备信息");
                    self.details(ui, &mut command);
                    let repair = self.preview.as_ref().is_some_and(|p| p.repair);
                    let (duplicate, valid) =
                        if let Some(device) = self.preview.as_ref().and_then(Preview::existing) {
                            Self::existing_device(ui, device, repair, &mut command);
                            (true, None)
                        } else {
                            (false, self.name_field(ui, compact, saving))
                        };
                    ui.separator();
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let reason = if saving {
                            "正在准备设备…"
                        } else if checking {
                            "正在校验固件…"
                        } else if repair {
                            "请先修复已有设备"
                        } else if duplicate {
                            "此版本已存在"
                        } else if self.preview.is_none() {
                            "请先导入有效固件"
                        } else if valid.is_none() {
                            "请检查设备名称"
                        } else {
                            "创建后返回启动器，不会自动开机"
                        };
                        let enabled = valid.is_some() && !saving && !checking;
                        let button = if enabled {
                            primary("创建设备")
                        } else {
                            Button::new("创建设备").corner_radius(8)
                        };
                        let submit = ui
                            .add_enabled(enabled, button.min_size(vec2(105., 36.)))
                            .clicked();
                        let cancel = Button::new("取消")
                            .min_size(vec2(72., 36.))
                            .corner_radius(8);
                        if ui.add_enabled(!saving, cancel).clicked() {
                            command = Command::Cancel;
                        } else if enabled && (submit || enter) && matches!(command, Command::None) {
                            if let Some(name) = valid {
                                command = Command::Create(name);
                            }
                        }
                        ui.add(Label::new(RichText::new(reason).size(13.).color(MUTED)).truncate());
                    });
                });
                ui.add_space(8.);
            });
        if saving {
            Command::None
        } else {
            command
        }
    }
}

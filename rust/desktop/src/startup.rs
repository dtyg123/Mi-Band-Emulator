use eframe::egui::{self, vec2, Align, Button, Color32, Label, Layout, RichText, TextEdit, Ui};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Entry {
    pub id: String,
    pub name: String,
    pub modified: String,
    pub size: String,
}

/// Per-entry rendering strings rebuilt only when the entry slice changes.
#[derive(Default)]
struct EntryCache {
    snapshot: Vec<Entry>,
    name_lower: Vec<String>,
    details: Vec<String>,
    selected_label: Vec<String>,
    matched: Vec<usize>,
}

impl EntryCache {
    fn sync(&mut self, entries: &[Entry]) {
        if self.snapshot.as_slice() == entries {
            return;
        }
        self.snapshot.clear();
        self.snapshot.extend_from_slice(entries);
        self.name_lower.clear();
        self.details.clear();
        self.selected_label.clear();
        for entry in entries {
            self.name_lower.push(entry.name.to_lowercase());
            self.details.push(format!("{}  ·  {}", entry.modified, entry.size));
            self.selected_label.push(format!("已选  {}", entry.name));
        }
    }

    fn filter(&mut self, entries: &[Entry], query_lower: &str) {
        self.matched.clear();
        for index in 0..entries.len() {
            if query_lower.is_empty() || self.name_lower[index].contains(query_lower) {
                self.matched.push(index);
            }
        }
    }
}

#[derive(Debug, PartialEq)]
pub(crate) enum Action {
    New(String),
    Open(String),
    Rename(String, String),
    Delete(String),
    Temporary,
}

enum Edit {
    Rename(String),
    Delete,
}

#[derive(Default)]
pub(crate) struct Startup {
    persistent: bool,
    creating: bool,
    selected: Option<String>,
    new_name: String,
    search: String,
    // Cached trimmed lowercase query, rebuilt only when `search` changes.
    search_lower: Option<(String, String)>,
    entries: EntryCache,
    // Edits always refer to the selected id, never a position in the filtered list.
    edit: Option<Edit>,
}

const BACKGROUND: Color32 = Color32::from_rgb(22, 25, 31);
const CARD: Color32 = Color32::from_rgb(34, 39, 48);
const MUTED: Color32 = Color32::from_rgb(170, 183, 201);
const ACCENT: Color32 = Color32::from_rgb(128, 210, 255);
const SELECTED: Color32 = Color32::from_rgb(29, 66, 92);
const WARNING: Color32 = Color32::from_rgb(255, 154, 151);

fn choice(text: &str, selected: bool) -> Button<'_> {
    let mut button = Button::new(RichText::new(text).size(15.)).corner_radius(8);
    if selected {
        button = button.fill(SELECTED).stroke((1., ACCENT));
    }
    button
}

fn line(ui: &mut Ui, text: &str, color: Color32) {
    let preview = text.trim_start().lines().next().unwrap_or_default();
    ui.add(Label::new(RichText::new(preview).color(color)).truncate())
        .on_hover_text(text);
}

fn band_preview(ui: &mut Ui, height: f32) {
    use egui::{Rect, Stroke};
    let (area, _) = ui.allocate_exact_size(vec2(height, height), egui::Sense::hover());
    let center = area.center();
    let scale = height / 160.;
    let rect = |w, h| Rect::from_center_size(center, vec2(w, h) * scale);
    let painter = ui.painter();
    painter.circle_filled(center, 74. * scale, Color32::from_rgb(35, 48, 62));
    painter.circle_stroke(center, 62. * scale, Stroke::new(1., Color32::from_rgb(46, 69, 86)));
    painter.rect_filled(rect(42., 156.), 12, Color32::from_rgb(53, 88, 116));
    painter.rect_filled(rect(60., 98.), 27, Color32::from_rgb(98, 135, 161));
    painter.rect_filled(rect(56., 94.), 25, BACKGROUND);
    painter.rect_filled(rect(48., 86.), 22, Color32::from_rgb(12, 18, 26));
    let stroke = Stroke::new(2.6 * scale, ACCENT);
    let mut arc = [egui::Pos2::ZERO; 37];
    for (i, point) in arc.iter_mut().enumerate() {
        let angle = (i as f32 * (180.0 / 22.0) - 57.24).to_radians();
        *point = center + egui::Vec2::angled(angle) * (12. * scale);
    }
    painter.add(egui::Shape::line(arc.to_vec(), stroke));
    painter.line_segment([center - vec2(0., 15.) * scale, center], stroke);
}

fn explanation(ui: &mut Ui, title: &str, detail: &str) {
    let area = ui.available_rect_before_wrap();
    ui.painter().rect_filled(area, 12., CARD);
    ui.vertical_centered(|ui| {
        let preview = (area.height() - 104.).clamp(0., 160.);
        if preview >= 90. {
            ui.add_space((area.height() - preview - 84.) / 2.);
            band_preview(ui, preview);
        } else {
            ui.add_space(((area.height() - 56.) / 2.).max(0.));
        }
        ui.label(RichText::new(title).size(19.).strong());
        line(ui, detail, MUTED);
    });
}

impl Startup {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn using_saves(&self) -> bool {
        self.persistent
    }

    pub(crate) fn show(
        &mut self,
        ui: &mut Ui,
        model: &str,
        directory: &str,
        entries: &[Entry],
        error: Option<&str>,
    ) -> Option<Action> {
        let compact = ui.available_height() < 460. || ui.available_width() < 600.;
        let margin = if compact { 12 } else { 24 };
        let mut action = None;
        egui::Frame::new().fill(BACKGROUND).inner_margin(margin).show(ui, |ui| {
            ui.set_min_size(ui.available_size());
            ui.spacing_mut().item_spacing = vec2(8., if compact { 6. } else { 12. });
            ui.spacing_mut().button_padding = vec2(10., 5.);
            ui.visuals_mut().widgets.noninteractive.fg_stroke.color = Color32::from_gray(235);
            ui.visuals_mut().widgets.inactive.weak_bg_fill = CARD;
            ui.visuals_mut().widgets.hovered.weak_bg_fill = Color32::from_rgb(54, 65, 80);
            ui.horizontal(|ui| {
                let (rect, _) = ui.allocate_exact_size(vec2(22., 34.), egui::Sense::hover());
                let band = rect.shrink2(vec2(5., 0.));
                ui.painter().rect_filled(band, 3., SELECTED);
                let face = rect.shrink2(vec2(2., 4.));
                ui.painter().rect_filled(face, 9., ACCENT);
                ui.painter().rect_filled(face.shrink(2.), 7., BACKGROUND);
                ui.painter().circle_filled(face.center() + vec2(0., 5.), 2., ACCENT);
                ui.label(RichText::new("手环模拟器启动器").size(21.).strong());
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.label(RichText::new(model).size(16.).color(ACCENT));
                });
            });

            ui.horizontal(|ui| {
                let size = [(ui.available_width() - 8.) / 2., if compact { 36. } else { 44. }];
                for (saved, title) in [(false, "临时模式"), (true, "使用存档")] {
                    if ui.add_sized(size, choice(title, self.persistent == saved)).clicked() {
                        self.persistent = saved;
                        self.edit = None;
                    }
                }
            });
            if let Some(message) = error {
                line(ui, message, WARNING);
            }

            // Give the footer its own rectangle so scrolling and long names cannot move it.
            let mut body = ui.available_rect_before_wrap();
            let mut footer = body;
            footer.set_top(footer.bottom() - if compact { 44. } else { 52. });
            body.set_bottom(footer.top() - ui.spacing().item_spacing.y);
            let mut content = ui.new_child(egui::UiBuilder::new().max_rect(body));
            content.shrink_clip_rect(body);
            if self.persistent {
                action = self.library(&mut content, entries);
            } else {
                explanation(&mut content, "从初始状态开机", "退出或返回启动器后，本次数据会清空。");
            }

            let mut bar = ui.new_child(egui::UiBuilder::new().max_rect(footer)
                .layout(Layout::right_to_left(Align::Center)));
            let creating = self.creating || entries.is_empty();
            let target = if !self.persistent || creating {
                None
            } else {
                entries.iter().find(|e| Some(&e.id) == self.selected.as_ref())
            };
            let ready = !self.persistent || creating || target.is_some();
            let power = Button::new(RichText::new("开机").size(18.).strong().color(BACKGROUND))
                .fill(ACCENT).corner_radius(10).min_size(vec2(140., footer.height()));
            if bar.add_enabled(ready && self.edit.is_none() && action.is_none(), power).clicked() {
                action = if !self.persistent {
                    Some(Action::Temporary)
                } else if creating {
                    Some(Action::New(self.new_name.trim().to_owned()))
                } else {
                    target.map(|e| Action::Open(e.id.clone()))
                };
            }
            bar.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 2.;
                if !self.persistent {
                    line(ui, "临时模式 · 不读写存档", MUTED);
                    return;
                }
                if creating {
                    line(ui, "新建存档 · 自动保存进度", ACCENT);
                } else if let Some(entry) = target {
                    line(ui, &format!("已选：{}", entry.name), ACCENT);
                } else {
                    line(ui, "请选择存档", ACCENT);
                }
                line(ui, directory, MUTED);
            });
        });
        if let Some(Action::Rename(_, name)) = &action {
            // Do not silently select a different slot when its new name no longer matches.
            if !name.to_lowercase().contains(&self.search.trim().to_lowercase()) {
                self.search.clear();
            }
        }
        if action.is_some() {
            self.edit = None;
        }
        action
    }

    fn library(&mut self, ui: &mut Ui, entries: &[Entry]) -> Option<Action> {
        if entries.is_empty() {
            self.search.clear();
            self.selected = None;
            self.edit = None;
        }
        let mut creating = self.creating || entries.is_empty();
        let mut reset_scroll = false;
        ui.horizontal(|ui| {
            for (new, label) in [(false, "已有存档"), (true, "新建存档")] {
                if ui.add_enabled(new || !entries.is_empty(), choice(label, creating == new)).clicked() {
                    self.creating = new;
                    creating = new;
                    self.edit = None;
                }
            }
            // The library is ordered by last use. Only the power button starts a session.
            if !creating {
                if let Some(last) = entries.first() {
                    if ui.button("继续上次").on_hover_text(format!("选中 {}，再点开机", last.name)).clicked() {
                        self.search.clear();
                        self.selected = Some(last.id.clone());
                        self.edit = None;
                        reset_scroll = true;
                    }
                }
            }
            let field = if creating {
                TextEdit::singleline(&mut self.new_name).id_salt("new-name")
                    .hint_text("存档名称（留空自动命名）")
            } else {
                TextEdit::singleline(&mut self.search).id_salt("search").hint_text("搜索存档名称")
            };
            if ui.add_sized([ui.available_width(), 30.], field).changed() {
                self.edit = None;
                reset_scroll = true;
            }
        });
        if creating {
            let title = if entries.is_empty() { "还没有存档" } else { "创建独立的设备存档" };
            explanation(ui, title, "开机时创建存档，之后会自动保存进度。");
            return None;
        }

        let mut cache = std::mem::take(&mut self.entries);
        cache.sync(entries);
        let stale = match &self.search_lower {
            Some((raw, _)) => raw != &self.search,
            None => true,
        };
        if stale {
            let lower = self.search.trim().to_lowercase();
            self.search_lower = Some((self.search.clone(), lower));
        }
        let query = self
            .search_lower
            .as_ref()
            .map_or("", |(_, lower)| lower.as_str());
        cache.filter(entries, query);
        let selected_visible = self.selected.as_ref().is_some_and(|id| {
            cache.matched.iter().any(|&index| entries[index].id == *id)
        });
        if !selected_visible {
            self.selected = cache.matched.first().map(|&index| entries[index].id.clone());
            self.edit = None;
        }
        if cache.matched.is_empty() {
            self.entries = cache;
            explanation(ui, "没有匹配的存档", "试试其他名称，或清空搜索框。");
            return None;
        }
        let mut action = None;
        let mut list = egui::ScrollArea::vertical().id_salt("startup-list").auto_shrink([false, false]);
        if reset_scroll {
            list = list.vertical_scroll_offset(0.);
        }
        list
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 6.;
                for &index in &cache.matched {
                    let entry = &entries[index];
                    ui.push_id(&entry.id, |ui| {
                        let selected = self.selected.as_ref() == Some(&entry.id);
                        egui::Frame::new().fill(if selected { SELECTED } else { CARD })
                            .corner_radius(9).inner_margin(8).show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                let size = vec2(ui.available_width(), 32.);
                                ui.allocate_ui_with_layout(size, Layout::right_to_left(Align::Center), |ui| {
                                    if selected && self.edit.is_some() {
                                        action = self.editor(ui, entry);
                                        return;
                                    }
                                    if ui.button(RichText::new("删除").color(WARNING)).clicked() {
                                        self.selected = Some(entry.id.clone());
                                        self.edit = Some(Edit::Delete);
                                    }
                                    if ui.button("重命名").clicked() {
                                        self.selected = Some(entry.id.clone());
                                        self.edit = Some(Edit::Rename(entry.name.clone()));
                                    }
                                    let details = &cache.details[index];
                                    let shown = if ui.available_width() < 420. { &entry.modified } else { details };
                                    ui.label(RichText::new(shown).size(12.).color(MUTED)).on_hover_text(details);
                                    let label = if selected { cache.selected_label[index].as_str() }
                                        else { entry.name.as_str() };
                                    let pick = Button::new(RichText::new(label).size(15.))
                                        .frame(false).truncate();
                                    if ui.add_sized([ui.available_width(), 32.], pick)
                                        .on_hover_text(&entry.name).clicked() {
                                        self.selected = Some(entry.id.clone());
                                        self.edit = None;
                                    }
                                });
                            });
                    });
                }
            });
        self.entries = cache;
        action
    }

    fn editor(&mut self, ui: &mut Ui, entry: &Entry) -> Option<Action> {
        if ui.button("取消").clicked() {
            self.edit = None;
            return None;
        }
        match self.edit.as_mut()? {
            Edit::Rename(draft) => {
                let valid = !draft.trim().is_empty() && draft.trim() != entry.name;
                let save = ui.add_enabled(valid, Button::new("保存")).clicked();
                ui.add_sized([ui.available_width(), 32.], TextEdit::singleline(draft));
                save.then(|| Action::Rename(entry.id.clone(), draft.trim().to_owned()))
            }
            Edit::Delete => {
                let confirm = ui.button(RichText::new("确认删除").color(WARNING)).clicked();
                line(ui, &format!("删除后无法恢复：{}", entry.name), WARNING);
                confirm.then(|| Action::Delete(entry.id.clone()))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{Event, Pos2, Rect, Vec2};

    struct Window {
        ctx: egui::Context,
        size: Vec2,
        page: Startup,
        entries: Vec<Entry>,
    }

    impl Window {
        fn new(size: Vec2) -> Self {
            let ctx = egui::Context::default();
            crate::companion::install_test_font(&ctx);
            let entries = (0..24).map(|i| Entry {
                id: i.to_string(),
                name: if i == 0 { "很长的存档名称".repeat(24) } else { format!("slot-{i}") },
                modified: "2026-12-31 12:34:56".into(),
                size: "0.12 MiB".into(),
            }).collect();
            Self { ctx, size, page: Startup::new(), entries }
        }

        fn frame(&mut self, events: Vec<Event>) -> (egui::FullOutput, Option<Action>) {
            let screen = Rect::from_min_size(Pos2::ZERO, self.size);
            let input = egui::RawInput { screen_rect: Some(screen), events, ..Default::default() };
            let mut action = None;
            let output = self.ctx.run_ui(input, |ui| {
                let result = self.page.show(ui, "N67CN", &"目录\\存档".repeat(60), &self.entries,
                    Some(&"目录只读".repeat(60)));
                if result.is_some() {
                    action = result;
                }
                assert!(ui.min_rect().width() <= self.size.x + 1.);
                assert!(ui.min_rect().height() <= self.size.y + 1.);
            });
            (output, action)
        }

        // Hit the actual painted labels so a clipped or off-screen control fails the test.
        fn click(&mut self, label: &str) -> Option<Action> {
            let (output, idle) = self.frame(vec![]);
            assert_eq!(idle, None);
            let pos = output.shapes.iter().find_map(|shape| {
                let egui::Shape::Text(text) = &shape.shape else { return None };
                let center = text.pos + text.galley.size() * 0.5;
                (text.galley.text() == label && shape.clip_rect.contains(center)).then_some(center)
            }).unwrap_or_else(|| panic!("missing visible control: {label}"));
            assert!(Rect::from_min_size(Pos2::ZERO, self.size).contains(pos));
            let button = |pressed| Event::PointerButton {
                pos, button: egui::PointerButton::Primary, pressed, modifiers: Default::default(),
            };
            assert_eq!(self.frame(vec![Event::PointerMoved(pos), button(true)]).1, None);
            self.frame(vec![button(false)]).1
        }
    }

    #[test]
    fn only_power_starts_the_selected_device() {
        for size in [vec2(540., 360.), vec2(720., 600.)] {
            let mut window = Window::new(size);
            assert_eq!(window.click("开机"), Some(Action::Temporary));
            assert_eq!(window.click("使用存档"), None);
            assert_eq!(window.click("slot-1"), None);
            assert_eq!(window.click("开机"), Some(Action::Open("1".into())));
            assert_eq!(window.click("新建存档"), None);
            window.page.new_name = "  测试  ".into();
            assert_eq!(window.click("开机"), Some(Action::New("测试".into())));
            assert_eq!(window.click("已有存档"), None);
            window.page.search = "missing".into();
            assert_eq!(window.click("开机"), None);
            window.page.search = "SLOT-23".into();
            assert_eq!(window.click("开机"), Some(Action::Open("23".into())));
            assert_eq!(window.click("继续上次"), None);
            assert!(window.page.search.is_empty());
            assert_eq!(window.click("开机"), Some(Action::Open("0".into())));
            assert_eq!(window.click("临时模式"), None);
            assert_eq!(window.click("开机"), Some(Action::Temporary));
        }
    }

    #[test]
    fn scrolling_reaches_last_slot_without_hiding_error_or_power() {
        for size in [vec2(540., 360.), vec2(720., 600.)] {
            let mut window = Window::new(size);
            assert_eq!(window.click("使用存档"), None);
            let pos = egui::pos2(size.x * 0.5, size.y * 0.65);
            window.frame(vec![Event::PointerMoved(pos)]);
            window.frame(vec![Event::MouseWheel {
                unit: egui::MouseWheelUnit::Point,
                delta: vec2(0., -6000.),
                phase: egui::TouchPhase::Move,
                source: egui::MouseWheelSource::Unknown,
                modifiers: Default::default(),
            }]);
            for _ in 0..8 {
                window.frame(vec![]);
            }
            let (output, _) = window.frame(vec![]);
            assert!(output.shapes.iter().any(|shape| {
                let egui::Shape::Text(text) = &shape.shape else { return false };
                text.galley.text().starts_with("目录只读")
                    && shape.clip_rect.contains(text.pos + text.galley.size() * 0.5)
            }));
            assert_eq!(window.click("slot-23"), None);
            assert_eq!(window.click("开机"), Some(Action::Open("23".into())));
        }
    }

    #[test]
    fn renaming_a_search_result_keeps_the_same_device_selected() {
        let mut window = Window::new(vec2(540., 360.));
        window.page.search = "slot-23".into();
        assert_eq!(window.click("使用存档"), None);
        assert_eq!(window.click("重命名"), None);
        let Some(Edit::Rename(draft)) = &mut window.page.edit else { panic!() };
        *draft = "旅行".into();
        assert_eq!(window.click("保存"), Some(Action::Rename("23".into(), "旅行".into())));
        window.entries[23].name = "旅行".into();
        assert_eq!(window.click("开机"), Some(Action::Open("23".into())));
    }

    #[test]
    fn edits_block_power_and_deletion_needs_confirmation() {
        let mut window = Window::new(vec2(540., 360.));
        window.entries.truncate(1);
        assert_eq!(window.click("使用存档"), None);
        assert_eq!(window.click("重命名"), None);
        assert_eq!(window.click("开机"), None);
        let Some(Edit::Rename(draft)) = &mut window.page.edit else { panic!() };
        *draft = "  改名  ".into();
        assert_eq!(window.click("保存"), Some(Action::Rename("0".into(), "改名".into())));
        assert_eq!(window.click("删除"), None);
        assert_eq!(window.click("开机"), None);
        assert_eq!(window.click("取消"), None);
        assert_eq!(window.click("删除"), None);
        assert_eq!(window.click("确认删除"), Some(Action::Delete("0".into())));
        window.entries.clear();
        assert_eq!(window.click("开机"), Some(Action::New(String::new())));
    }
}

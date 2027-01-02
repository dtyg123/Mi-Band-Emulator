//! Browser-style tab strip. Geometry is independent of the selected tab, so
//! selecting or hovering never shifts a close target under the pointer.
use super::*;
use egui::{pos2, CornerRadius, FontId, PointerButton, Popup, Response, Stroke};
use std::fmt::Write as _;

const MAX_WIDTH: f32 = 180.;
const MIN_WIDTH: f32 = 104.;
const GAP: f32 = 2.;
const ARROW: f32 = 24.;
const ACTIVE: Color32 = Color32::from_rgb(39, 50, 65);
const TEXT: Color32 = Color32::from_rgb(202, 211, 223);

fn short_model(name: &str) -> &str {
    name.strip_prefix("小米手环 ")
        .or_else(|| name.strip_prefix("小米手环"))
        .map(str::trim_start)
        .filter(|s| !s.is_empty())
        .unwrap_or(name)
}

fn dot_status(
    failure: bool,
    closing: bool,
    pending: bool,
    in_session: bool,
    off: bool,
) -> (Color32, &'static str) {
    if failure {
        (Color32::LIGHT_RED, "异常停止")
    } else if closing {
        (Color32::from_rgb(247, 190, 97), "正在保存并关闭")
    } else if pending {
        (Color32::from_rgb(247, 190, 97), "正在开机")
    } else if in_session && !off {
        (Color32::from_rgb(74, 210, 163), "运行中")
    } else if in_session {
        (Color32::from_rgb(142, 158, 178), "已关机")
    } else {
        (Color32::from_rgb(142, 158, 178), "启动器待机")
    }
}

/// Cached text and colours for one tab slot, indexed like `tabs`. Rebuilt only
/// when the tab's visible state changes, so painting a frame copies strings
/// instead of formatting them and never locks the frame.
#[derive(Default)]
struct TabCache {
    valid: bool,
    id: u64,
    code: &'static str,
    model: &'static str,
    version: String,
    device: Option<String>,
    name: Option<String>,
    failure: bool,
    closing: bool,
    pending: bool,
    in_session: bool,
    off: bool,
    /// "手环 1 · 运动"
    state: String,
    /// "运动" / "临时" / "启动器" / "已关机"
    summary: String,
    /// Multi-line hover tooltip with model, firmware and dot status meaning.
    tooltip: String,
    /// "9 Pro 3.1.175"
    title: String,
    /// "9 Pro #1" or custom device name
    short_title: String,
    dot: Color32,
    /// Cached shaped galleys for the two tab lines, rebuilt only on text/width/selection/DPI change.
    layout: Option<TabLayout>,
}

struct TabLayout {
    width_bits: u32,
    dpi_bits: u32,
    selected: bool,
    top: Arc<egui::Galley>,
    bottom: Arc<egui::Galley>,
}

impl TabCache {
    fn update(&mut self, tab: &Tab) {
        let failure = tab.failure.is_some();
        let closing = tab.app.closing;
        let pending = tab.pending();
        let in_session = tab.app.in_session;
        let id = tab.app.hub.id;
        let name = tab.app.save_name.as_deref();
        let device = tab.project.device.as_ref().map(|d| d.name.as_str());
        let fw = &tab.project.firmware;
        let off = tab.app.hub.power_off();
        if self.valid
            && self.id == id
            && self.code == fw.profile.code
            && self.model == fw.profile.name
            && self.version == fw.version
            && self.device.as_deref() == device
            && self.name.as_deref() == name
            && self.failure == failure
            && self.closing == closing
            && self.pending == pending
            && self.in_session == in_session
            && self.off == off
        {
            return;
        }
        self.valid = true;
        self.id = id;
        self.code = fw.profile.code;
        self.model = fw.profile.name;
        self.version.clear();
        self.version.push_str(&fw.version);
        self.name = name.map(str::to_owned);
        self.device = device.map(str::to_owned);
        self.failure = failure;
        self.closing = closing;
        self.pending = pending;
        self.in_session = in_session;
        self.off = off;
        let summary = state_text(failure, closing, pending, in_session, off, name);
        let short = short_model(fw.profile.name);
        let (dot, dot_desc) = dot_status(failure, closing, pending, in_session, off);
        self.summary.clear();
        self.summary.push_str(summary);
        self.state.clear();
        if let Some(device) = device {
            let _ = write!(self.state, "{device} · {summary}");
        } else {
            let _ = write!(self.state, "手环 {id} · {summary}");
        }
        self.title.clear();
        let _ = write!(self.title, "{short} {}", fw.version);
        self.short_title.clear();
        if let Some(device) = device {
            self.short_title.push_str(device);
        } else {
            let _ = write!(self.short_title, "{short} #{id}");
        }
        self.tooltip.clear();
        let _ = write!(
            self.tooltip,
            "{} ({} {})\n{} · 状态：{}",
            fw.profile.name, fw.profile.code, fw.version, self.state, dot_desc
        );
        self.dot = dot;
        self.layout = None;
    }

    fn galleys(&mut self, ui: &Ui, width: f32, selected: bool) -> (Arc<egui::Galley>, Arc<egui::Galley>) {
        let width_bits = width.to_bits();
        let dpi_bits = ui.pixels_per_point().to_bits();
        if let Some(layout) = &self.layout {
            if layout.width_bits == width_bits
                && layout.dpi_bits == dpi_bits
                && layout.selected == selected
            {
                return (Arc::clone(&layout.top), Arc::clone(&layout.bottom));
            }
        }
        let color = if selected { Color32::WHITE } else { TEXT };
        let p = ui.painter();
        let shape = |label: &str, size, tint| {
            let mut job = egui::text::LayoutJob::simple_singleline(
                label.to_owned(),
                FontId::proportional(size),
                tint,
            );
            job.wrap = egui::text::TextWrapping::truncate_at_width(width);
            p.layout_job(job)
        };
        let (top, bottom) = if width < 102. {
            (shape(&self.short_title, 11., color), shape(&self.summary, 11., TEXT))
        } else {
            (shape(&self.title, 13., color), shape(&self.state, 11., TEXT))
        };
        self.layout = Some(TabLayout {
            width_bits,
            dpi_bits,
            selected,
            top: Arc::clone(&top),
            bottom: Arc::clone(&bottom),
        });
        (top, bottom)
    }
}

#[derive(Default)]
pub(super) struct TabBar {
    pub(super) reveal: bool,
    first: usize,
    visible: usize,
    grab_offset: f32,
    next_scroll: f64,
    wheel: f32,
    caches: Vec<TabCache>,
}

impl TabBar {
    fn fit(&mut self, space: f32, count: usize, active: usize) -> f32 {
        let capacity = |width: f32| (((width + GAP) / (MIN_WIDTH + GAP)) as usize).max(1);
        let overflow = count > capacity(space);
        let available = if overflow { space - 2. * ARROW } else { space };
        let visible = count.min(capacity(available));
        if self.reveal || self.visible != visible {
            self.first = self.first.clamp((active + 1).saturating_sub(visible), active);
            self.reveal = false;
        }
        self.first = self.first.min(count - visible);
        self.visible = visible;
        ((available + GAP) / visible as f32 - GAP).clamp(1., MAX_WIDTH)
    }

    fn scroll(&mut self, ui: &Ui, rect: Rect, count: usize) {
        let max = count - self.visible;
        let prev = Rect::from_min_size(rect.min, vec2(ARROW, rect.height()));
        let next = prev.translate(vec2(rect.width() - ARROW, 0.));
        let left = icon(ui, prev, Icon::Left, self.first > 0).on_hover_text("向左滚动标签");
        let right = icon(ui, next, Icon::Right, self.first < max).on_hover_text("向右滚动标签");
        if left.clicked() { self.first = self.first.saturating_sub(1); }
        if right.clicked() { self.first = (self.first + 1).min(max); }
        if ui.rect_contains_pointer(rect) && !Popup::is_any_open(ui.ctx()) {
            ui.input(|input| {
                for event in &input.events {
                    if let egui::Event::MouseWheel { unit, delta, .. } = event {
                        let d = if delta.x.abs() > delta.y.abs() { delta.x } else { delta.y };
                        self.wheel -= match unit {
                            egui::MouseWheelUnit::Point => d / 40.,
                            _ => d.signum(),
                        };
                    }
                }
            });
            self.first = self.first.saturating_add_signed(self.wheel as isize).min(max);
            self.wheel = self.wheel.fract();
        }
    }

    pub(super) fn show(&mut self, ui: &mut Ui, rect: Rect, tabs: &[Tab], active: usize, logs: bool, importing: bool) -> Option<Action> {
        let mut action = None;
        let mut bar = ui.new_child(UiBuilder::new().id_salt("device-tabs").max_rect(rect));
        bar.painter().rect_filled(rect, 0., BAR_BG);
        bar.visuals_mut().widgets.inactive.weak_bg_fill = Color32::from_rgb(41, 48, 60);
        bar.visuals_mut().selection.bg_fill = Color32::from_rgb(29, 66, 92);
        bar.spacing_mut().button_padding.x = 4.;
        let control = |x, w| Rect::from_min_size(pos2(x, rect.top() + 7.), vec2(w, 32.));
        let open_rect = control(rect.right() - 126., 72.);
        let open = if importing { "校验中…" } else { "打开固件" };
        let response = bar.put(open_rect, Button::new(open).corner_radius(7));
        if !importing && response.on_hover_text("导入 .bin / .zip 并新建手环  Ctrl+O").clicked() {
            action = Some(Action::AddFirmware);
        }
        let log_rect = control(rect.right() - 50., 40.);
        let button = Button::new("日志").selected(logs).corner_radius(7);
        if bar.put(log_rect, button).on_hover_text("运行日志  F11").clicked() { action = Some(Action::Logs); }

        let left = rect.left() + 8.;
        let space = open_rect.left() - 44. - left;
        let width = self.fit(space, tabs.len(), active);
        let overflow = self.visible < tabs.len();
        if overflow { self.scroll(&bar, control(left, space), tabs.len()); }
        let start = left + if overflow { ARROW } else { 0. };
        let stride = width + GAP;
        let end = start + stride * self.visible as f32 - GAP;
        let plus = control(end + 6. + if overflow { ARROW } else { 0. }, 32.);
        if icon(&bar, plus, Icon::Add, true).on_hover_text("沿用当前固件新建手环  Ctrl+T").clicked() {
            action = Some(Action::Add);
        }
        let blank = control(plus.right(), open_rect.left() - plus.right());
        if bar.interact(blank, bar.scope_id().with("blank"), Sense::click()).double_clicked() {
            action = Some(Action::Add);
        }

        // Refresh the per-tab display cache once; the loop below only reads it.
        self.caches.resize_with(tabs.len(), TabCache::default);
        for (cache, tab) in self.caches.iter_mut().zip(tabs) {
            cache.update(tab);
        }

        let mut floating = None;
        for i in self.first..self.first + self.visible {
            let tab = &tabs[i];
            let cache = &mut self.caches[i];
            let id = bar.scope_id().with(("device", tab.app.hub.id));
            let x = start + (i - self.first) as f32 * stride;
            let r = Rect::from_min_size(pos2(x, rect.top() + 5.), vec2(width, BAR - 5.));
            let mut body = r;
            body.set_right(r.right() - 30.);
            let response = bar.interact(body, id, Sense::click_and_drag());
            let close = bar.interact(Rect::from_min_max(body.right_top(), r.max), id.with("close"), Sense::click());
            let enabled = !cache.closing && !cache.pending;
            if enabled && (close.clicked() || close.middle_clicked() || response.middle_clicked()) {
                action = Some(Action::Close(i));
            } else if response.clicked() || (response.is_pointer_button_down_on() && bar.input(|s| s.pointer.primary_pressed())) {
                action = Some(Action::Select(i));
            }
            response.context_menu(|ui| {
                ui.set_min_width(182.);
                if ui.add(Button::new("沿用当前固件新建手环").shortcut_text("Ctrl+T")).clicked() {
                    action = Some(Action::Add);
                }
                if ui.add_enabled(!importing, Button::new("导入固件并新建手环").shortcut_text("Ctrl+O")).clicked() {
                    action = Some(Action::AddFirmware);
                }
                ui.separator();
                if ui.add_enabled(enabled, Button::new("关闭此标签")).clicked() { action = Some(Action::Close(i)); }
                let others = tabs.iter().enumerate().all(|(j,t)| i == j || !t.pending());
                if ui.add_enabled(tabs.len() > 1 && others, Button::new("关闭其他标签")).clicked() {
                    action = Some(Action::CloseOthers(i));
                }
                let right = &tabs[i+1..];
                if ui.add_enabled(!right.is_empty() && !right.iter().any(Tab::pending), Button::new("关闭右侧标签")).clicked() {
                    action = Some(Action::CloseRight(i));
                }
                if action.is_some() { ui.close(); }
            });
            let hovered = response.hovered() || close.hovered();
            if response.dragged_by(PointerButton::Primary) {
                bar.ctx().set_cursor_icon(egui::CursorIcon::Grabbing);
                let (pointer, origin, now) = bar.input(|s| (s.pointer.interact_pos(), s.pointer.press_origin(), s.time));
                if response.drag_started() {
                    self.grab_offset = origin.unwrap_or(r.center()).x - x;
                    self.next_scroll = now;
                }
                let cursor = pointer.unwrap_or(r.center()).x;
                let drag_x = (cursor - self.grab_offset).clamp(start, (end - width).max(start));
                let mut target = self.first + ((drag_x - start) / stride).round() as usize;
                // Dragging past the visible strip advances one slot at a time.
                let last = self.first + self.visible - 1;
                if overflow && (cursor < start || cursor > end) {
                    if now >= self.next_scroll {
                        target = if cursor < start { self.first.saturating_sub(1) } else { (last + 1).min(tabs.len()-1) };
                        self.next_scroll = now + 0.28;
                    }
                    bar.ctx().request_repaint_after(Duration::from_millis(60));
                }
                if target != i { action = Some(Action::Move(i, target)); }
                floating = Some((i, r.translate(vec2(drag_x - x, -2.))));
            } else {
                paint(&bar, cache, r, i == active, hovered, close.hovered() && enabled);
                response.on_hover_text(cache.tooltip.as_str());
                close.on_hover_text(if !enabled { "请等待手环完成当前操作" }
                    else if i == active { "关闭手环  Ctrl+W" } else { "关闭手环" });
            }
        }
        if let Some((i, r)) = floating { paint(&bar, &mut self.caches[i], r, true, true, false); }
        action
    }
}

fn paint(ui: &Ui, tab: &mut TabCache, rect: Rect, selected: bool, hovered: bool, close_hovered: bool) {
    let p = ui.painter();
    let y = rect.center().y - 1.;
    if selected {
        p.rect_filled(rect, CornerRadius { nw: 9, ne: 9, sw: 0, se: 0 }, ACTIVE);
        p.rect_filled(Rect::from_min_size(rect.left_bottom() - vec2(0., 2.), vec2(rect.width(), 2.)), 1., ACCENT);
    } else if hovered {
        p.rect_filled(rect.shrink2(vec2(0., 3.)), 7., Color32::from_rgb(33, 39, 49));
    } else {
        p.vline(rect.right(), y-9. ..= y+9., Stroke::new(1., Color32::from_gray(58)));
    }
    p.circle_filled(pos2(rect.left() + 13., y), 3.5, tab.dot);
    let color = if selected { Color32::WHITE } else { TEXT };
    let width = (rect.width() - 50.).max(0.);
    let (top, bottom) = tab.galleys(ui, width, selected);
    p.galley(pos2(rect.left() + 21., (y - 8.) - top.size().y / 2.), top, color);
    p.galley(pos2(rect.left() + 21., (y + 8.) - bottom.size().y / 2.), bottom, TEXT);
    let c = pos2(rect.right() - 16., y);
    if close_hovered { p.circle_filled(c, 10., Color32::from_white_alpha(35)); }
    let stroke = Stroke::new(1.5, if tab.pending || tab.closing { Color32::DARK_GRAY } else { color });
    for d in [vec2(3.6, 3.6), vec2(3.6, -3.6)] { p.line_segment([c - d, c + d], stroke); }
}

#[derive(Clone, Copy, Hash, Debug)]
enum Icon { Left, Right, Add }

fn icon(ui: &Ui, rect: Rect, kind: Icon, enabled: bool) -> Response {
    let response = ui.interact(rect, ui.scope_id().with(("control", kind)), Sense::click());
    let p = ui.painter();
    if response.hovered() && enabled { p.rect_filled(rect, 7., ACTIVE); }
    let c = rect.center();
    let stroke = Stroke::new(1.8, if enabled { TEXT } else { Color32::DARK_GRAY });
    let (a,b) = match kind {
        Icon::Add => {
            for d in [vec2(6., 0.), vec2(0., 6.)] { p.line_segment([c - d, c + d], stroke); }
            return response;
        }
        Icon::Left => (vec2(-2., 0.), vec2(0., 5.)),
        Icon::Right => (vec2(2., 0.), vec2(0., 5.)),
    };
    p.line_segment([c - a - b, c + a], stroke);
    p.line_segment([c + a, c - a + b], stroke);
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resize_and_selection_always_reveal_a_whole_tab() {
        let mut strip = TabBar::default();
        for space in [504., 324., 840., 324., 1300.] {
            for active in [0, 1, 8, 5, 9, 0] {
                strip.reveal = true;
                let width = strip.fit(space, 10, active);
                assert!((MIN_WIDTH..=MAX_WIDTH).contains(&width));
                assert!((strip.first..strip.first + strip.visible).contains(&active));
                let arrows = if strip.visible < 10 { 2. * ARROW } else { 0. };
                assert!((width + GAP) * strip.visible as f32 - GAP + arrows <= space + 0.01);
            }
        }
    }

    #[test]
    fn selecting_does_not_shift_neighbors_and_closing_removes_overflow() {
        let mut strip = TabBar::default();
        assert_eq!(strip.fit(504., 2, 0), MAX_WIDTH);
        assert_eq!(strip.fit(504., 2, 1), MAX_WIDTH);
        strip.fit(504., 9, 8);
        assert_eq!((strip.first, strip.visible), (5, 4));
        strip.fit(504., 4, 3);
        assert_eq!((strip.first, strip.visible), (0, 4));
    }

    #[test]
    fn short_model_strips_xiaomi_prefix() {
        assert_eq!(short_model("小米手环 9 Pro"), "9 Pro");
        assert_eq!(short_model("小米手环 10 Pro"), "10 Pro");
        assert_eq!(short_model("小米手环9"), "9");
        assert_eq!(short_model("小米手环"), "小米手环");
        assert_eq!(short_model("Custom Band"), "Custom Band");
    }

    #[test]
    fn tab_cache_builds_friendly_wide_narrow_and_tooltip_labels() {
        let (mut ws, _rx) = crate::gui::workspace::tests::boards();
        let tab = &mut ws.tabs[0];
        tab.app.save_name = Some("运动".into());

        let mut cache = TabCache::default();
        cache.update(tab);
        assert_eq!(cache.title, "9 Pro 3.1.175");
        assert_eq!(cache.state, "手环 1 · 运动");
        assert_eq!(cache.short_title, "9 Pro #1");
        assert_eq!(cache.summary, "运动");
        assert_eq!(
            cache.tooltip,
            "小米手环 9 Pro (N67CN 3.1.175)\n手环 1 · 运动 · 状态：运行中"
        );
        assert_eq!(cache.dot, Color32::from_rgb(74, 210, 163));

        // Custom device name replaces the narrow-tab "#id" prefix too.
        tab.project.device = Some(
            serde_json::from_value(serde_json::json!({
                "id": "d1",
                "name": "主力手环",
                "model": "N67CN",
                "version": "3.1.175",
                "fingerprint": [0, 0],
                "zip": false
            }))
            .unwrap(),
        );
        tab.failure = Some("boom".into());
        cache.update(tab);
        assert_eq!(cache.short_title, "主力手环");
        assert_eq!(cache.summary, "已停止");
        assert_eq!(cache.state, "主力手环 · 已停止");
        assert!(cache.tooltip.contains("状态：异常停止"));
        assert_eq!(cache.dot, Color32::LIGHT_RED);
    }

    #[test]
    fn narrow_tab_paints_short_title_and_summary_instead_of_version() {
        let (mut ws, _rx) = crate::gui::workspace::tests::boards();
        ws.tabs[0].app.save_name = Some("运动".into());
        let mut cache = TabCache::default();
        cache.update(&ws.tabs[0]);
        let ctx = crate::gui::workspace::tests::context();
        let rect = Rect::from_min_size(pos2(0., 0.), vec2(120., BAR - 5.));
        let out = ctx.run_ui(egui::RawInput::default(), |ui| {
            paint(ui, &mut cache, rect, true, false, false);
        });
        let texts: Vec<_> = out
            .shapes
            .iter()
            .filter_map(|s| match &s.shape {
                egui::Shape::Text(t) => Some(t.galley.text().to_owned()),
                _ => None,
            })
            .collect();
        assert!(texts.iter().any(|t| t == "9 Pro #1"));
        assert!(texts.iter().any(|t| t == "运动"));
        assert!(!texts.iter().any(|t| t == "3.1.175"));
    }

    #[test]
    fn wide_tab_paints_model_version_and_state() {
        let (mut ws, _rx) = crate::gui::workspace::tests::boards();
        ws.tabs[0].app.save_name = Some("运动".into());
        let mut cache = TabCache::default();
        cache.update(&ws.tabs[0]);
        let ctx = crate::gui::workspace::tests::context();
        let rect = Rect::from_min_size(pos2(0., 0.), vec2(MAX_WIDTH, BAR - 5.));
        let out = ctx.run_ui(egui::RawInput::default(), |ui| {
            paint(ui, &mut cache, rect, true, false, false);
        });
        let texts: Vec<_> = out
            .shapes
            .iter()
            .filter_map(|s| match &s.shape {
                egui::Shape::Text(t) => Some(t.galley.text().to_owned()),
                _ => None,
            })
            .collect();
        assert!(texts.iter().any(|t| t == "9 Pro 3.1.175"));
        assert!(texts.iter().any(|t| t == "手环 1 · 运动"));
    }

    #[test]
    fn dot_status_covers_all_lifecycle_states() {
        assert_eq!(dot_status(true, false, false, true, false), (Color32::LIGHT_RED, "异常停止"));
        assert_eq!(
            dot_status(false, true, false, true, false),
            (Color32::from_rgb(247, 190, 97), "正在保存并关闭")
        );
        assert_eq!(
            dot_status(false, false, true, false, false),
            (Color32::from_rgb(247, 190, 97), "正在开机")
        );
        assert_eq!(
            dot_status(false, false, false, true, false),
            (Color32::from_rgb(74, 210, 163), "运行中")
        );
        assert_eq!(
            dot_status(false, false, false, true, true),
            (Color32::from_rgb(142, 158, 178), "已关机")
        );
        assert_eq!(
            dot_status(false, false, false, false, false),
            (Color32::from_rgb(142, 158, 178), "启动器待机")
        );
    }
}

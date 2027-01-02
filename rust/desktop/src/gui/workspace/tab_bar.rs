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

/// Cached text and colours for one tab slot, indexed like `tabs`. Rebuilt only
/// when the tab's visible state changes, so painting a frame copies strings
/// instead of formatting them and never locks the frame.
#[derive(Default)]
struct TabCache {
    valid: bool,
    id: u64,
    code: &'static str,
    version: String,
    name: Option<String>,
    failure: bool,
    closing: bool,
    pending: bool,
    in_session: bool,
    off: bool,
    /// "手环 1 · 运动"
    state: String,
    /// "N67CN 3.1.175 · 手环 1 · 运动"
    label: String,
    /// "N67CN 3.1.175"
    title: String,
    /// "N67CN #1"
    short_title: String,
    dot: Color32,
}

impl TabCache {
    fn update(&mut self, tab: &Tab) {
        let failure = tab.failure.is_some();
        let closing = tab.app.closing;
        let pending = tab.pending();
        let in_session = tab.app.in_session;
        let id = tab.app.hub.id;
        let name = tab.app.save_name.as_deref();
        let fw = &tab.project.firmware;
        let off = tab.app.hub.power_off();
        if self.valid
            && self.id == id
            && self.code == fw.profile.code
            && self.version == fw.version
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
        self.version.clear();
        self.version.push_str(&fw.version);
        self.name = name.map(str::to_owned);
        self.failure = failure;
        self.closing = closing;
        self.pending = pending;
        self.in_session = in_session;
        self.off = off;
        let summary = state_text(failure, closing, pending, in_session, off, name);
        self.state.clear();
        let _ = write!(self.state, "手环 {id} · {summary}");
        self.title.clear();
        let _ = write!(self.title, "{} {}", fw.profile.code, fw.version);
        self.short_title.clear();
        let _ = write!(self.short_title, "{} #{id}", fw.profile.code);
        self.label.clear();
        let _ = write!(self.label, "{} {} · {}", fw.profile.code, fw.version, self.state);
        self.dot = if failure {
            Color32::LIGHT_RED
        } else if pending || closing {
            Color32::from_rgb(247, 190, 97)
        } else if in_session && !off {
            Color32::from_rgb(74, 210, 163)
        } else {
            Color32::from_rgb(142, 158, 178)
        };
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
            let cache = &self.caches[i];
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
                response.on_hover_text(cache.label.as_str());
                close.on_hover_text(if !enabled { "请等待手环完成当前操作" }
                    else if i == active { "关闭手环  Ctrl+W" } else { "关闭手环" });
            }
        }
        if let Some((i, r)) = floating { paint(&bar, &self.caches[i], r, true, true, false); }
        action
    }
}

fn paint(ui: &Ui, tab: &TabCache, rect: Rect, selected: bool, hovered: bool, close_hovered: bool) {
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
    let line = |label: String, size, center, tint| {
        let mut job = egui::text::LayoutJob::simple_singleline(label, FontId::proportional(size), tint);
        job.wrap = egui::text::TextWrapping::truncate_at_width(width);
        let text = p.layout_job(job);
        p.galley(pos2(rect.left() + 21., center - text.size().y / 2.), text, tint);
    };
    if width < 102. {
        line(tab.short_title.clone(), 11., y - 8., color);
        line(tab.version.clone(), 11., y + 8., TEXT);
    } else {
        line(tab.title.clone(), 13., y - 8., color);
        line(tab.state.clone(), 11., y + 8., TEXT);
    }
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
}

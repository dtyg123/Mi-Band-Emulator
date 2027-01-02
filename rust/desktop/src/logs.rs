use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, Instant},
};

use eframe::egui::{self, Color32, FontFamily, FontId, Galley, ScrollArea, Sense, TextEdit, TextStyle, Ui};

const SIMULATOR_ROWS: usize = 160;
const FIRMWARE_ROWS: usize = 480;
/// Byte budget per history so short lines still fill the row window and
/// long lines cannot retain megabytes of text.
const HISTORY_BYTES: usize = 256 * 1024;
const LINE_BYTES: usize = 2048;
const REFRESH_INTERVAL: Duration = Duration::from_millis(80);
const COPY_FEEDBACK_DURATION: Duration = Duration::from_millis(1800);

/// Clones share one device's history; each default value starts a new history.
#[derive(Clone, Default)]
pub(crate) struct LogBuffer(Arc<Mutex<History>>);

struct History {
    simulator: Queue,
    firmware: Queue,
    input: FirmwareInput,
    next_sequence: u64,
    version: u64,
    /// One-shot wakeup for a visible live LogPanel; cleared when triggered so
    /// log bursts coalesce into a single repaint after `REFRESH_INTERVAL`.
    watcher: Option<egui::Context>,
}

impl Default for History {
    fn default() -> Self {
        Self {
            simulator: Queue::new(SIMULATOR_ROWS),
            firmware: Queue::new(FIRMWARE_ROWS),
            input: FirmwareInput::default(),
            next_sequence: 0,
            version: 0,
            watcher: None,
        }
    }
}

/// One bounded log stream: row cap plus a byte budget shared by its rows.
struct Queue {
    rows: VecDeque<Row>,
    bytes: usize,
    limit: usize,
}

impl Queue {
    fn new(limit: usize) -> Self {
        Self {
            rows: VecDeque::new(),
            bytes: 0,
            limit,
        }
    }

    fn len(&self) -> usize {
        self.rows.len()
    }

    fn iter(&self) -> impl Iterator<Item = &Row> {
        self.rows.iter()
    }

    fn clear(&mut self) {
        self.rows.clear();
        self.bytes = 0;
    }

    fn push(&mut self, kind: Kind, bytes: &[u8], already_clipped: bool, next_sequence: &mut u64) {
        let clipped = already_clipped || bytes.len() > LINE_BYTES;
        let mut bytes = &bytes[..bytes.len().min(LINE_BYTES)];
        if clipped {
            // Only the final UTF-8 code point may have been split by the limit.
            let tail = bytes.len().saturating_sub(4);
            if let Some(start) = bytes[tail..].iter().rposition(|byte| *byte & 0xc0 != 0x80) {
                let start = tail + start;
                if std::str::from_utf8(&bytes[start..])
                    .is_err_and(|error| error.error_len().is_none())
                {
                    bytes = &bytes[..start];
                }
            }
        }

        let message = String::from_utf8_lossy(bytes);
        let prefix = kind.prefix();
        let mut text =
            String::with_capacity(prefix.len() + message.len() + if clipped { 3 } else { 0 });
        text.push_str(prefix);
        if message.chars().any(|c| c != '\t' && c.is_control()) {
            text.extend(message.chars().map(|c| {
                if c != '\t' && c.is_control() {
                    '�'
                } else {
                    c
                }
            }));
        } else {
            text.push_str(&message);
        }
        if clipped {
            text.push('…');
        }

        let size = text.len();
        while !self.rows.is_empty() && (self.rows.len() >= self.limit || self.bytes + size > HISTORY_BYTES)
        {
            let Some(old) = self.rows.pop_front() else { break };
            self.bytes = self.bytes.saturating_sub(old.text.len());
        }
        self.rows.push_back(Row {
            sequence: *next_sequence,
            kind,
            text: Arc::new(text),
        });
        self.bytes += size;
        *next_sequence += 1;
    }
}

#[derive(Default)]
struct FirmwareInput {
    pending: Vec<u8>,
    clipped: bool,
    after_cr: bool,
}

#[derive(Clone, Copy)]
enum Kind {
    Simulator,
    Error,
    Firmware,
}

impl Kind {
    fn prefix(self) -> &'static str {
        match self {
            Self::Simulator => "[模拟器] ",
            Self::Error => "[模拟器错误] ",
            Self::Firmware => "[固件] ",
        }
    }

    fn color(self) -> Color32 {
        match self {
            Self::Simulator => Color32::from_gray(224),
            Self::Error => Color32::from_rgb(255, 140, 140),
            Self::Firmware => Color32::from_rgb(163, 190, 213),
        }
    }
}

#[derive(Clone)]
struct Row {
    sequence: u64,
    kind: Kind,
    text: Arc<String>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
enum Source {
    #[default]
    All,
    Simulator,
    Firmware,
}

impl Source {
    fn includes(self, kind: Kind) -> bool {
        match self {
            Self::All => true,
            Self::Simulator => !matches!(kind, Kind::Firmware),
            Self::Firmware => matches!(kind, Kind::Firmware),
        }
    }
}

impl LogBuffer {
    fn lock(&self) -> MutexGuard<'_, History> {
        self.0.lock().unwrap_or_else(|error| error.into_inner())
    }

    /// Add a console message. A final line separator is optional.
    pub(crate) fn push(&self, error: bool, text: &str) {
        if text.is_empty() {
            return;
        }
        let kind = if error { Kind::Error } else { Kind::Simulator };
        let mut after_cr = false;
        let wakeup = {
            let mut history = self.lock();
            let before = history.next_sequence;
            let History {
                simulator,
                next_sequence,
                ..
            } = &mut *history;
            for part in text.as_bytes().split_inclusive(is_line_break) {
                if let Some((bytes, _)) = line_part(part, &mut after_cr) {
                    simulator.push(kind, bytes, false, next_sequence);
                }
            }
            if history.next_sequence != before {
                history.version = history.version.wrapping_add(1);
                history.watcher.take()
            } else {
                None
            }
        };
        if let Some(ctx) = wakeup {
            ctx.request_repaint_after(REFRESH_INTERVAL);
        }
    }

    /// Add a stream fragment. Only finished lines enter the history.
    pub(crate) fn firmware(&self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        let wakeup = {
            let mut history = self.lock();
            let before = history.next_sequence;
            let History {
                firmware,
                input,
                next_sequence,
                ..
            } = &mut *history;
            for part in bytes.split_inclusive(is_line_break) {
                let Some((fragment, finished)) = line_part(part, &mut input.after_cr) else {
                    continue;
                };
                if finished && input.pending.is_empty() && !input.clipped {
                    // A complete line in one callback can be decoded directly.
                    firmware.push(Kind::Firmware, fragment, false, next_sequence);
                    continue;
                }
                let take = fragment.len().min(LINE_BYTES - input.pending.len());
                input.pending.extend_from_slice(&fragment[..take]);
                input.clipped |= take < fragment.len();
                if finished {
                    firmware.push(Kind::Firmware, &input.pending, input.clipped, next_sequence);
                    input.pending.clear();
                    input.clipped = false;
                }
            }
            if history.next_sequence != before {
                history.version = history.version.wrapping_add(1);
                history.watcher.take()
            } else {
                None
            }
        };
        if let Some(ctx) = wakeup {
            ctx.request_repaint_after(REFRESH_INTERVAL);
        }
    }

    /// Start parsing a new firmware stream while retaining completed messages.
    pub(crate) fn reset_firmware(&self) {
        self.lock().input.reset();
    }

    fn watch(&self, ctx: &egui::Context, seen_version: u64) {
        let mut history = self.lock();
        if history.version != seen_version {
            history.watcher = None;
            drop(history);
            ctx.request_repaint_after(REFRESH_INTERVAL);
        } else {
            history.watcher = Some(ctx.clone());
        }
    }

    pub(crate) fn unwatch(&self) {
        self.lock().watcher = None;
    }
}

impl FirmwareInput {
    fn reset(&mut self) {
        self.pending.clear();
        self.clipped = false;
        self.after_cr = false;
    }
}

fn is_line_break(byte: &u8) -> bool {
    matches!(*byte, b'\n' | b'\r')
}

fn line_part<'a>(part: &'a [u8], after_cr: &mut bool) -> Option<(&'a [u8], bool)> {
    if std::mem::take(after_cr) && part == b"\n" {
        return None;
    }
    if let Some((last, rest)) = part.split_last() {
        if is_line_break(last) {
            *after_cr = *last == b'\r';
            return Some((rest, true));
        }
    }
    Some((part, false))
}

impl History {
    fn len(&self, source: Source) -> usize {
        match source {
            Source::All => self.simulator.len() + self.firmware.len(),
            Source::Simulator => self.simulator.len(),
            Source::Firmware => self.firmware.len(),
        }
    }

    fn rows(&self, source: Source) -> impl Iterator<Item = &Row> {
        let simulator_count = if source == Source::Firmware {
            0
        } else {
            self.simulator.len()
        };
        let firmware_count = if source == Source::Simulator {
            0
        } else {
            self.firmware.len()
        };
        let mut simulator = self.simulator.iter().take(simulator_count).peekable();
        let mut firmware = self.firmware.iter().take(firmware_count).peekable();
        std::iter::from_fn(move || match (simulator.peek(), firmware.peek()) {
            (Some(a), Some(b)) if a.sequence < b.sequence => simulator.next(),
            (Some(_), Some(_)) | (None, Some(_)) => firmware.next(),
            _ => simulator.next(),
        })
    }

    fn clear(&mut self) {
        self.simulator.clear();
        self.firmware.clear();
        self.input.reset();
        self.version = self.version.wrapping_add(1);
    }
}

/// Caches laid-out rows for the visible window so live repaints only shape new lines.
#[derive(Default)]
struct GalleyCache {
    entries: HashMap<u64, Arc<Galley>>,
    width: u32,
    wrap: bool,
    font_size: u32,
    family: Option<FontFamily>,
}

impl GalleyCache {
    fn galley(
        &mut self,
        ui: &Ui,
        row: &Row,
        width: f32,
        wrap: bool,
        font: &FontId,
    ) -> Arc<Galley> {
        let cache_width = if wrap { width.to_bits() } else { 0 };
        let font_size = font.size.to_bits();
        // A width, wrap, font or scale change invalidates every cached layout.
        if self.family.as_ref() != Some(&font.family)
            || self.width != cache_width
            || self.wrap != wrap
            || self.font_size != font_size
        {
            self.entries.clear();
            self.family = Some(font.family.clone());
            self.width = cache_width;
            self.wrap = wrap;
            self.font_size = font_size;
        }
        if let Some(galley) = self.entries.get(&row.sequence) {
            return Arc::clone(galley);
        }
        let galley = if wrap {
            ui.painter().layout(
                row.text.as_ref().clone(),
                font.clone(),
                row.kind.color(),
                width.max(1.0),
            )
        } else {
            ui.painter().layout_no_wrap(
                row.text.as_ref().clone(),
                font.clone(),
                row.kind.color(),
            )
        };
        self.entries.insert(row.sequence, Arc::clone(&galley));
        galley
    }

    fn retain_rows(&mut self, rows: &[Row]) {
        self.entries
            .retain(|seq, _| rows.iter().any(|row| row.sequence == *seq));
    }

    fn clear(&mut self) {
        self.entries.clear();
    }

    fn release(&mut self) {
        self.entries.clear();
        self.entries.shrink_to_fit();
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.entries.len()
    }
}

fn matches_filter(text: &str, filter_lower: &str) -> bool {
    if filter_lower.is_empty() {
        return true;
    }
    if filter_lower.is_ascii() {
        let needle = filter_lower.as_bytes();
        text.as_bytes()
            .windows(needle.len())
            .any(|window| window.eq_ignore_ascii_case(needle))
    } else {
        text.to_lowercase().contains(filter_lower)
    }
}

/// A panel can freeze a snapshot for reading while the live history keeps receiving logs.
#[derive(Default)]
pub(crate) struct LogPanel {
    source: Source,
    filter: String,
    filter_raw: String,
    filter_lower: String,
    wrap: bool,
    paused: Option<Vec<Row>>,
    visible: Vec<Row>,
    known_width: f32,
    pixels_per_point: f32,
    galleys: GalleyCache,
    copied_until: Option<(Instant, &'static str)>,
}

impl LogPanel {
    /// Frees shaped text layouts and unregisters live repaint wakeup when the
    /// log drawer is hidden, closed, or switched to a background tab.
    pub(crate) fn release_caches(&mut self, log: &LogBuffer) {
        self.galleys.release();
        self.visible.clear();
        self.visible.shrink_to_fit();
        log.unwatch();
    }

    pub(crate) fn show(&mut self, ui: &mut Ui, log: &LogBuffer) {
        let previous_source = self.source;
        let previous_wrap = self.wrap;
        let was_live = self.paused.is_none();
        let mut live = was_live;
        let mut clear = false;
        let mut copy = false;
        let now = Instant::now();
        let copy_feedback = match self.copied_until {
            Some((until, label)) if now < until => Some(label),
            Some(_) => {
                self.copied_until = None;
                None
            }
            None => None,
        };

        ui.horizontal_wrapped(|ui| {
            ui.selectable_value(&mut self.source, Source::All, "全部");
            ui.selectable_value(&mut self.source, Source::Simulator, "模拟器");
            ui.selectable_value(&mut self.source, Source::Firmware, "固件");
            ui.separator();
            ui.add(
                TextEdit::singleline(&mut self.filter)
                    .desired_width(116.0)
                    .hint_text("过滤关键词"),
            );
            if !self.filter.is_empty()
                && ui
                    .small_button("×")
                    .on_hover_text("清除关键词过滤")
                    .clicked()
            {
                self.filter.clear();
            }
            ui.separator();
            ui.checkbox(&mut live, "实时跟随")
                .on_hover_text("关闭后保留当前日志快照，便于查看；后台仍会接收日志");
            ui.checkbox(&mut self.wrap, "自动换行")
                .on_hover_text("按面板宽度自动折行显示长日志");
            ui.separator();
            clear = ui
                .small_button("清空")
                .on_hover_text("清空此设备的全部日志")
                .clicked();
            copy = ui
                .small_button("复制")
                .on_hover_text("复制当前筛选下的全部保留日志")
                .clicked();
            if let Some(label) = copy_feedback {
                ui.colored_label(Color32::from_rgb(104, 214, 146), label);
            }
        });

        let filter_changed = if self.filter == self.filter_raw {
            false
        } else {
            self.filter_raw.clear();
            self.filter_raw.push_str(&self.filter);
            if self.filter.is_empty() {
                let changed = !self.filter_lower.is_empty();
                self.filter_lower.clear();
                changed
            } else {
                let next = self.filter.to_lowercase();
                if next != self.filter_lower {
                    self.filter_lower = next;
                    true
                } else {
                    false
                }
            }
        };

        if live && !was_live {
            self.paused = None;
        } else if !live && was_live {
            self.paused = Some(log.lock().rows(Source::All).cloned().collect());
        }
        if clear {
            log.lock().clear();
            if let Some(paused) = &mut self.paused {
                paused.clear();
            }
        }
        let source = self.source;
        if copy {
            let mut text = String::new();
            let filter_lower = self.filter_lower.as_str();
            if let Some(paused) = &self.paused {
                copy_rows(
                    &mut text,
                    paused.iter().filter(|row| {
                        source.includes(row.kind) && matches_filter(row.text.as_str(), filter_lower)
                    }),
                );
            } else {
                // Build the clipboard text outside the producer lock.
                let rows: Vec<_> = log
                    .lock()
                    .rows(source)
                    .filter(|row| matches_filter(row.text.as_str(), filter_lower))
                    .cloned()
                    .collect();
                copy_rows(&mut text, rows.iter());
            }
            if !text.is_empty() {
                ui.ctx().copy_text(text);
                self.copied_until = Some((Instant::now() + COPY_FEEDBACK_DURATION, "已复制"));
                ui.ctx().request_repaint();
            }
        }
        let scale = ui.pixels_per_point();
        if clear
            || previous_source != source
            || previous_wrap != self.wrap
            || self.pixels_per_point != scale
        {
            self.known_width = 0.0;
            self.pixels_per_point = scale;
            self.galleys.clear();
        } else if filter_changed {
            self.known_width = 0.0;
        }

        let (seen_version, row_count) = match &self.paused {
            Some(rows) => (
                0,
                rows.iter()
                    .filter(|row| {
                        source.includes(row.kind)
                            && matches_filter(row.text.as_str(), self.filter_lower.as_str())
                    })
                    .count(),
            ),
            None => {
                let history = log.lock();
                let count = if self.filter_lower.is_empty() {
                    history.len(source)
                } else {
                    history
                        .rows(source)
                        .filter(|row| matches_filter(row.text.as_str(), self.filter_lower.as_str()))
                        .count()
                };
                (history.version, count)
            }
        };
        let font = TextStyle::Monospace.resolve(ui.style());
        let row_height = ui.text_style_height(&TextStyle::Monospace).ceil() + 2.0;
        let jump_to_latest =
            live && (!was_live || previous_source != source || filter_changed || previous_wrap != self.wrap);
        let mut clicked_text = None;

        egui::Frame::new()
            .fill(Color32::from_rgb(24, 26, 30))
            .corner_radius(4)
            .inner_margin(egui::Margin::same(6))
            .show(ui, |ui| {
                self.visible.clear();
                if row_count == 0 {
                    self.galleys.clear();
                    let empty = if self.filter_lower.is_empty() {
                        "暂无运行日志"
                    } else {
                        "无匹配的日志"
                    };
                    ScrollArea::vertical()
                        .id_salt(("runtime_logs", source, self.wrap))
                        .auto_shrink([false, false])
                        .min_scrolled_height(0.0)
                        .show(ui, |ui| {
                            ui.colored_label(Color32::from_gray(155), empty);
                        });
                    return;
                }
                let filter_lower = self.filter_lower.as_str();
                if self.wrap {
                    let scroll = ScrollArea::vertical()
                        .id_salt(("runtime_logs", source, true))
                        .auto_shrink([false, false])
                        .min_scrolled_height(0.0)
                        .stick_to_bottom(live);
                    let scroll = if !live && filter_changed {
                        scroll.vertical_scroll_offset(0.0)
                    } else {
                        scroll
                    };
                    scroll.show(ui, |ui| {
                        let wrap_width = ui.available_width().floor().max(40.0);
                        let mut visible = std::mem::take(&mut self.visible);
                        visible.clear();
                        if let Some(rows) = &self.paused {
                            visible.extend(
                                rows.iter()
                                    .filter(|row| {
                                        source.includes(row.kind)
                                            && matches_filter(row.text.as_str(), filter_lower)
                                    })
                                    .cloned(),
                            );
                        } else {
                            visible.extend(
                                log.lock()
                                    .rows(source)
                                    .filter(|row| matches_filter(row.text.as_str(), filter_lower))
                                    .cloned(),
                            );
                        }
                        for row in &visible {
                            let galley = self.galleys.galley(ui, row, wrap_width, true, &font);
                            let height = (galley.size().y + 2.0).max(row_height);
                            let (_, rect) = ui.allocate_space(egui::vec2(wrap_width, height));
                            if ui.is_rect_visible(rect) {
                                let response = ui
                                    .interact(
                                        rect,
                                        ui.scope_id().with(("log_row", row.sequence)),
                                        Sense::click(),
                                    )
                                    .on_hover_text("点击复制此行");
                                if response.hovered() {
                                    ui.painter().rect_filled(
                                        rect,
                                        2.0,
                                        Color32::from_white_alpha(14),
                                    );
                                }
                                ui.painter().galley(
                                    rect.min + egui::vec2(0.0, 1.0),
                                    galley,
                                    row.kind.color(),
                                );
                                if response.clicked() {
                                    clicked_text = Some(row.text.as_ref().clone());
                                }
                            }
                        }
                        if jump_to_latest {
                            ui.scroll_to_cursor(Some(egui::Align::BOTTOM));
                        }
                        self.galleys.retain_rows(&visible);
                        self.visible = visible;
                    });
                } else {
                    let layout_width = ui.available_width();
                    let scroll = ScrollArea::both()
                        .id_salt(("runtime_logs", source, false))
                        .auto_shrink([false, false])
                        .min_scrolled_height(0.0)
                        .min_scrolled_width(0.0)
                        .stick_to_bottom(live);
                    let scroll = if jump_to_latest {
                        let spacing = ui.spacing().item_spacing.y;
                        let content_height = row_count as f32 * (row_height + spacing) - spacing;
                        scroll
                            .vertical_scroll_offset((content_height - ui.available_height()).max(0.0))
                    } else if !live && filter_changed {
                        scroll.vertical_scroll_offset(0.0)
                    } else {
                        scroll
                    };
                    scroll.show_rows(ui, row_height, row_count, |ui, range| {
                        let start = range.start;
                        let count = range.len();
                        let mut visible = std::mem::take(&mut self.visible);
                        visible.clear();
                        if let Some(rows) = &self.paused {
                            visible.extend(
                                rows.iter()
                                    .filter(|row| {
                                        source.includes(row.kind)
                                            && matches_filter(row.text.as_str(), filter_lower)
                                    })
                                    .skip(start)
                                    .take(count)
                                    .cloned(),
                            );
                        } else {
                            visible.extend(
                                log.lock()
                                    .rows(source)
                                    .filter(|row| matches_filter(row.text.as_str(), filter_lower))
                                    .skip(start)
                                    .take(count)
                                    .cloned(),
                            );
                        }
                        // Keep horizontal scrolling stable when the longest visible line scrolls out.
                        for row in &visible {
                            let galley = self.galleys.galley(ui, row, layout_width, false, &font);
                            self.known_width = self.known_width.max(galley.size().x + 2.0);
                            let (_, rect) =
                                ui.allocate_space(egui::vec2(self.known_width, row_height));
                            let hit_rect = egui::Rect::from_min_max(
                                rect.min,
                                egui::pos2(rect.max.x.max(ui.clip_rect().right()), rect.max.y),
                            );
                            let response = ui
                                .interact(
                                    hit_rect,
                                    ui.scope_id().with(("log_row", row.sequence)),
                                    Sense::click(),
                                )
                                .on_hover_text("点击复制此行");
                            if response.hovered() {
                                ui.painter().rect_filled(
                                    hit_rect,
                                    2.0,
                                    Color32::from_white_alpha(14),
                                );
                            }
                            ui.painter().galley(
                                rect.min + egui::vec2(0.0, 1.0),
                                galley,
                                row.kind.color(),
                            );
                            if response.clicked() {
                                clicked_text = Some(row.text.as_ref().clone());
                            }
                        }
                        self.galleys.retain_rows(&visible);
                        self.visible = visible;
                        ui.set_min_width(self.known_width);
                    });
                }
            });

        if live {
            // Event-driven wakeup: sleep completely when idle, and coalesce log
            // bursts into a single repaint after REFRESH_INTERVAL.
            log.watch(ui.ctx(), seen_version);
        } else {
            log.unwatch();
        }
        if let Some(text) = clicked_text {
            ui.ctx().copy_text(text);
            self.copied_until = Some((Instant::now() + COPY_FEEDBACK_DURATION, "已复制单行"));
            ui.ctx().request_repaint();
        }
        if let Some((until, _)) = self.copied_until {
            let remaining = until.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                self.copied_until = None;
            } else {
                ui.ctx().request_repaint_after(remaining);
            }
        }
    }
}

fn copy_rows<'a>(text: &mut String, rows: impl Iterator<Item = &'a Row>) {
    for row in rows {
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(row.text.as_str());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn messages(log: &LogBuffer) -> Vec<String> {
        log.lock()
            .rows(Source::All)
            .map(|row| row.text.as_ref().clone())
            .collect()
    }

    #[test]
    fn history_is_shared_only_by_clones_and_firmware_cannot_evict_simulator_rows() {
        let log = LogBuffer::default();
        log.clone().push(true, "一\r\n二");
        log.firmware("刷屏\n".repeat(FIRMWARE_ROWS + 8).as_bytes());
        assert!(messages(&LogBuffer::default()).is_empty());
        let rows = messages(&log);
        assert_eq!(rows.len(), FIRMWARE_ROWS + 2);
        assert_eq!(rows[0], "[模拟器错误] 一");
        assert_eq!(rows[1], "[模拟器错误] 二");
    }

    #[test]
    fn firmware_handles_split_utf8_and_crlf_then_resets_partial_line() {
        let log = LogBuffer::default();
        let chinese = "固".as_bytes();
        log.firmware(&chinese[..1]);
        assert!(messages(&log).is_empty());
        log.firmware(&chinese[1..]);
        log.firmware(b"\r");
        log.firmware(b"\n\xff\npartial");
        log.push(false, "console");
        log.reset_firmware();
        log.firmware(b"fresh\rnext\n");
        assert_eq!(
            messages(&log),
            [
                "[固件] 固",
                "[固件] �",
                "[模拟器] console",
                "[固件] fresh",
                "[固件] next"
            ]
        );
    }

    #[test]
    fn byte_budget_evicts_oldest_long_lines() {
        let log = LogBuffer::default();
        let line = "x".repeat(LINE_BYTES);
        for _ in 0..120 {
            log.firmware(format!("{line}\n").as_bytes());
        }
        let rows = messages(&log);
        assert!(rows.len() < 200, "long lines must be evicted earlier than row limit");
        assert!(rows.len() * (LINE_BYTES + 9) <= HISTORY_BYTES);
        assert_eq!(rows.last().unwrap().len(), "[固件] ".len() + LINE_BYTES);
    }

    #[test]
    fn truncation_keeps_a_valid_utf8_boundary_and_recovers_at_next_line() {
        let log = LogBuffer::default();
        let start = "x".repeat(LINE_BYTES - 1);
        log.push(false, &format!("{start}字"));
        log.firmware(start.as_bytes());
        log.firmware("字丢弃\nnext\n".as_bytes());
        let rows = messages(&log);
        assert_eq!(rows[0], format!("[模拟器] {start}…"));
        assert_eq!(rows[1], format!("[固件] {start}…"));
        assert_eq!(rows[2], "[固件] next");
    }

    #[test]
    fn galley_cache_reuses_rows_and_invalidates_on_width_or_font_change() {
        let ctx = egui::Context::default();
        crate::companion::install_test_font(&ctx);
        let row = Row {
            sequence: 7,
            kind: Kind::Simulator,
            text: Arc::new("[模拟器] cache long wrapped message content for layout test".to_owned()),
        };
        let mut cache = GalleyCache::default();
        let _ = ctx.run_ui(egui::RawInput::default(), |ui| {
            let font = TextStyle::Monospace.resolve(ui.style());
            let first = cache.galley(ui, &row, 200.0, false, &font);
            let second = cache.galley(ui, &row, 200.0, false, &font);
            assert!(Arc::ptr_eq(&first, &second));
            assert_eq!(cache.len(), 1);

            let wrapped = cache.galley(ui, &row, 120.0, true, &font);
            assert!(!Arc::ptr_eq(&first, &wrapped));
            assert!(wrapped.rows.len() > 1, "wrap mode should break long lines");
            assert_eq!(cache.len(), 1, "wrap change replaces stale layouts");

            let wider_wrapped = cache.galley(ui, &row, 260.0, true, &font);
            assert!(!Arc::ptr_eq(&wrapped, &wider_wrapped));
            assert!(
                wider_wrapped.rows.len() < wrapped.rows.len(),
                "wider wrap width should re-layout without reusing stale cache"
            );
            assert_eq!(cache.len(), 1, "width change in wrap mode replaces stale layouts");

            let unwrapped_same_width = cache.galley(ui, &row, 260.0, false, &font);
            assert!(!Arc::ptr_eq(&wider_wrapped, &unwrapped_same_width));
            assert_eq!(unwrapped_same_width.rows.len(), 1);
            assert_eq!(cache.len(), 1, "switching wrap off at same width replaces stale layouts");

            let unwrapped_wider = cache.galley(ui, &row, 320.0, false, &font);
            assert!(Arc::ptr_eq(&unwrapped_same_width, &unwrapped_wider));
            assert_eq!(cache.len(), 1, "no-wrap layout does not churn on width changes");

            let resized = FontId::new(font.size + 1.0, font.family.clone());
            let layout = cache.galley(ui, &row, 320.0, false, &resized);
            assert!(!Arc::ptr_eq(&first, &layout));
            assert_eq!(cache.len(), 1, "font change replaces stale layouts");

            let other = Row {
                sequence: 8,
                ..row.clone()
            };
            cache.galley(ui, &other, 320.0, false, &resized);
            assert_eq!(cache.len(), 2);
            cache.retain_rows(std::slice::from_ref(&row));
            assert_eq!(cache.len(), 1, "cache only keeps the visible window");
        });
    }

    fn run_panel(
        ctx: &egui::Context,
        panel: &mut LogPanel,
        log: &LogBuffer,
        size: egui::Vec2,
        events: Vec<egui::Event>,
    ) -> egui::FullOutput {
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, size)),
            events,
            ..Default::default()
        };
        ctx.run_ui(raw, |ui| panel.show(ui, log))
    }

    fn find_text_center(out: &egui::FullOutput, pred: impl Fn(&str) -> bool) -> egui::Pos2 {
        out.shapes
            .iter()
            .find_map(|shape| {
                let egui::Shape::Text(text) = &shape.shape else {
                    return None;
                };
                pred(text.galley.text()).then(|| text.pos + text.galley.size() * 0.5)
            })
            .expect("expected visible text shape")
    }

    fn copied_texts(out: &egui::FullOutput) -> Vec<String> {
        out.platform_output
            .commands
            .iter()
            .filter_map(|cmd| match cmd {
                egui::OutputCommand::CopyText(text) => Some(text.clone()),
                _ => None,
            })
            .collect()
    }

    fn click_panel(
        ctx: &egui::Context,
        panel: &mut LogPanel,
        log: &LogBuffer,
        size: egui::Vec2,
        pos: egui::Pos2,
    ) -> egui::FullOutput {
        let _ = run_panel(ctx, panel, log, size, vec![egui::Event::PointerMoved(pos)]);
        let _ = run_panel(
            ctx,
            panel,
            log,
            size,
            vec![egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: Default::default(),
            }],
        );
        run_panel(
            ctx,
            panel,
            log,
            size,
            vec![egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: Default::default(),
            }],
        )
    }

    #[test]
    fn keyword_filter_applies_to_live_paused_and_copy() {
        let ctx = egui::Context::default();
        crate::companion::install_test_font(&ctx);
        let log = LogBuffer::default();
        log.firmware(b"LVGL ready\nBLE paired\n");
        log.push(false, "模拟器启动");

        let mut panel = LogPanel::default();
        let size = egui::vec2(680.0, 220.0);
        panel.filter = "lvgl".into();
        let out = run_panel(&ctx, &mut panel, &log, size, vec![]);
        assert_eq!(panel.visible.len(), 1);
        assert_eq!(panel.visible[0].text.as_str(), "[固件] LVGL ready");

        // Copy button only copies rows matching the keyword filter and shows feedback.
        let copy_pos = find_text_center(&out, |t| t == "复制");
        let out = click_panel(&ctx, &mut panel, &log, size, copy_pos);
        assert_eq!(copied_texts(&out), vec!["[固件] LVGL ready"]);
        assert_eq!(panel.copied_until.map(|(_, label)| label), Some("已复制"));

        // Pause freezes snapshot while still applying keyword filtering.
        panel.paused = Some(log.lock().rows(Source::All).cloned().collect());
        log.firmware(b"LVGL second\n");
        let _ = run_panel(&ctx, &mut panel, &log, size, vec![]);
        assert_eq!(panel.visible.len(), 1);
        assert_eq!(panel.visible[0].text.as_str(), "[固件] LVGL ready");

        // Clicking the clear button removes the filter and shows all snapshot rows.
        let out = run_panel(&ctx, &mut panel, &log, size, vec![]);
        let clear_pos = find_text_center(&out, |t| t == "×");
        let _ = click_panel(&ctx, &mut panel, &log, size, clear_pos);
        let _ = run_panel(&ctx, &mut panel, &log, size, vec![]);
        assert!(panel.filter.is_empty());
        assert_eq!(panel.visible.len(), 3);
    }

    #[test]
    fn wrap_mode_and_click_to_copy_single_row_with_feedback() {
        let ctx = egui::Context::default();
        crate::companion::install_test_font(&ctx);
        let log = LogBuffer::default();
        let long_line = "wrap-segment-".repeat(12);
        log.firmware(format!("{long_line}\nshort-line\n").as_bytes());

        let mut panel = LogPanel {
            wrap: true,
            ..LogPanel::default()
        };
        let size = egui::vec2(280.0, 260.0);
        let out = run_panel(&ctx, &mut panel, &log, size, vec![]);
        let wrapped_rows = out
            .shapes
            .iter()
            .find_map(|shape| {
                let egui::Shape::Text(text) = &shape.shape else {
                    return None;
                };
                text.galley
                    .text()
                    .contains("wrap-segment")
                    .then_some(text.galley.rows.len())
            })
            .expect("wrapped row should be painted");
        assert!(wrapped_rows > 1, "long log line should wrap across rows");

        // Pause so no 80ms live refresh masks the copy-feedback repaint timer.
        panel.paused = Some(log.lock().rows(Source::All).cloned().collect());
        let out = run_panel(&ctx, &mut panel, &log, size, vec![]);

        // Clicking a log row copies only that row and activates single-row feedback.
        let row_pos = find_text_center(&out, |t| t.contains("short-line"));
        let out = click_panel(&ctx, &mut panel, &log, size, row_pos);
        assert_eq!(copied_texts(&out), vec!["[固件] short-line"]);
        assert_eq!(panel.copied_until.map(|(_, label)| label), Some("已复制单行"));

        // Next frame renders the green feedback and schedules a timed repaint to clear it.
        let out = run_panel(&ctx, &mut panel, &log, size, vec![]);
        let _ = find_text_center(&out, |t| t == "已复制单行");
        let repaint_delay = out
            .viewport_output
            .get(&egui::ViewportId::ROOT)
            .map(|vp| vp.repaint_delay)
            .unwrap_or(Duration::MAX);
        assert!(
            repaint_delay <= COPY_FEEDBACK_DURATION,
            "paused log panel must schedule timed repaint to dismiss copy feedback, got {repaint_delay:?}"
        );

        // Expired feedback is cleared on the next frame.
        panel.copied_until = Some((Instant::now() - Duration::from_secs(1), "已复制单行"));
        let _ = run_panel(&ctx, &mut panel, &log, size, vec![]);
        assert!(panel.copied_until.is_none());

        // Single-row click copy also works in no-wrap mode.
        panel.wrap = false;
        let out = run_panel(&ctx, &mut panel, &log, size, vec![]);
        let row_pos = find_text_center(&out, |t| t.contains("short-line"));
        let out = click_panel(&ctx, &mut panel, &log, size, row_pos);
        assert_eq!(copied_texts(&out), vec!["[固件] short-line"]);
        assert_eq!(panel.copied_until.map(|(_, label)| label), Some("已复制单行"));
    }

    #[test]
    fn paused_keyword_filter_resets_scroll_and_handles_empty_match() {
        let ctx = egui::Context::default();
        crate::companion::install_test_font(&ctx);
        let log = LogBuffer::default();
        for i in 0..80 {
            log.firmware(format!("line-{i:03}\n").as_bytes());
        }
        log.firmware(b"unique-target-entry\n");

        let mut panel = LogPanel::default();
        let size = egui::vec2(520.0, 180.0);
        // Live mode scrolls near the bottom first, then pause at the bottom.
        let _ = run_panel(&ctx, &mut panel, &log, size, vec![]);
        panel.paused = Some(log.lock().rows(Source::All).cloned().collect());
        let _ = run_panel(&ctx, &mut panel, &log, size, vec![]);

        // Narrowing filter in paused mode resets scroll so the sole match is visible immediately.
        panel.filter = "line-000".into();
        let out = run_panel(&ctx, &mut panel, &log, size, vec![]);
        assert_eq!(panel.visible.len(), 1);
        assert_eq!(panel.visible[0].text.as_str(), "[固件] line-000");
        let _ = find_text_center(&out, |t| t.contains("line-000"));

        // Non-matching filter shows the empty-match placeholder and clears visible rows.
        panel.filter = "no-such-keyword".into();
        let out = run_panel(&ctx, &mut panel, &log, size, vec![]);
        assert!(panel.visible.is_empty());
        let _ = find_text_center(&out, |t| t == "无匹配的日志");
    }

    #[test]
    fn live_log_panel_sleeps_when_idle_and_wakes_on_new_rows() {
        let ctx = egui::Context::default();
        crate::companion::install_test_font(&ctx);
        let log = LogBuffer::default();
        log.firmware(b"initial line\n");
        let mut panel = LogPanel::default();
        let size = egui::vec2(520.0, 180.0);

        // Settle initial ScrollArea layout, then confirm an idle live panel schedules no repaint.
        for _ in 0..4 {
            let _ = run_panel(&ctx, &mut panel, &log, size, vec![]);
        }
        let out = run_panel(&ctx, &mut panel, &log, size, vec![]);
        let idle_delay = out
            .viewport_output
            .get(&egui::ViewportId::ROOT)
            .map(|vp| vp.repaint_delay)
            .unwrap_or(Duration::MAX);
        assert_eq!(idle_delay, Duration::MAX);
        assert!(!ctx.has_requested_repaint());

        // Appending a new log row wakes the watching context via coalesced repaint.
        log.firmware(b"new line\n");
        assert!(ctx.has_requested_repaint());

        // Releasing caches drops shaped galleys and unregisters the watcher.
        let _ = run_panel(&ctx, &mut panel, &log, size, vec![]);
        assert!(panel.galleys.len() > 0);
        panel.release_caches(&log);
        assert_eq!(panel.galleys.len(), 0);
        assert!(panel.visible.is_empty());
        for _ in 0..4 {
            let _ = run_panel(
                &ctx,
                &mut LogPanel {
                    paused: Some(vec![]),
                    ..Default::default()
                },
                &log,
                size,
                vec![],
            );
        }
        log.push(false, "background line");
        assert!(!ctx.has_requested_repaint());
    }
}

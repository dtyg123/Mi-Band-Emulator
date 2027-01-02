use std::{
    collections::VecDeque,
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};

use eframe::egui::{self, Color32, ScrollArea, TextStyle, Ui};

const SIMULATOR_ROWS: usize = 160;
const FIRMWARE_ROWS: usize = 480;
/// Byte budget per history so short lines still fill the row window and
/// long lines cannot retain megabytes of text.
const HISTORY_BYTES: usize = 256 * 1024;
const LINE_BYTES: usize = 2048;
const REFRESH_INTERVAL: Duration = Duration::from_millis(80);

/// Clones share one device's history; each default value starts a new history.
#[derive(Clone, Default)]
pub(crate) struct LogBuffer(Arc<Mutex<History>>);

#[derive(Default)]
struct History {
    simulator: VecDeque<Row>,
    simulator_bytes: usize,
    firmware: VecDeque<Row>,
    firmware_bytes: usize,
    input: FirmwareInput,
    next_sequence: u64,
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
        let mut history = self.lock();
        let History {
            simulator,
            simulator_bytes,
            next_sequence,
            ..
        } = &mut *history;
        for part in text.as_bytes().split_inclusive(is_line_break) {
            if let Some((bytes, _)) = line_part(part, &mut after_cr) {
                store(
                    simulator,
                    simulator_bytes,
                    SIMULATOR_ROWS,
                    next_sequence,
                    kind,
                    bytes,
                    false,
                );
            }
        }
    }

    /// Add a stream fragment. Only finished lines enter the history.
    pub(crate) fn firmware(&self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        let mut history = self.lock();
        let History {
            firmware,
            firmware_bytes,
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
                store(
                    firmware,
                    firmware_bytes,
                    FIRMWARE_ROWS,
                    next_sequence,
                    Kind::Firmware,
                    fragment,
                    false,
                );
                continue;
            }
            let take = fragment.len().min(LINE_BYTES - input.pending.len());
            input.pending.extend_from_slice(&fragment[..take]);
            input.clipped |= take < fragment.len();
            if finished {
                store(
                    firmware,
                    firmware_bytes,
                    FIRMWARE_ROWS,
                    next_sequence,
                    Kind::Firmware,
                    &input.pending,
                    input.clipped,
                );
                input.pending.clear();
                input.clipped = false;
            }
        }
    }

    /// Start parsing a new firmware stream while retaining completed messages.
    pub(crate) fn reset_firmware(&self) {
        self.lock().input.reset();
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

fn store(
    queue: &mut VecDeque<Row>,
    bytes_used: &mut usize,
    limit: usize,
    next_sequence: &mut u64,
    kind: Kind,
    bytes: &[u8],
    already_clipped: bool,
) {
    let clipped = already_clipped || bytes.len() > LINE_BYTES;
    let mut bytes = &bytes[..bytes.len().min(LINE_BYTES)];
    if clipped {
        // Only the final UTF-8 code point may have been split by the limit.
        let tail = bytes.len().saturating_sub(4);
        if let Some(start) = bytes[tail..].iter().rposition(|byte| *byte & 0xc0 != 0x80) {
            let start = tail + start;
            if std::str::from_utf8(&bytes[start..]).is_err_and(|error| error.error_len().is_none())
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
    while !queue.is_empty() && (queue.len() >= limit || *bytes_used + size > HISTORY_BYTES) {
        let Some(old) = queue.pop_front() else { break };
        *bytes_used = bytes_used.saturating_sub(old.text.len());
    }
    queue.push_back(Row {
        sequence: *next_sequence,
        kind,
        text: Arc::new(text),
    });
    *bytes_used += size;
    *next_sequence += 1;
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
        self.simulator_bytes = 0;
        self.firmware.clear();
        self.firmware_bytes = 0;
        self.input.reset();
    }
}

/// A panel can freeze a snapshot for reading while the live history keeps receiving logs.
#[derive(Default)]
pub(crate) struct LogPanel {
    source: Source,
    paused: Option<Vec<Row>>,
    visible: Vec<Row>,
    known_width: f32,
    pixels_per_point: f32,
}

impl LogPanel {
    pub(crate) fn show(&mut self, ui: &mut Ui, log: &LogBuffer) {
        let previous_source = self.source;
        let was_live = self.paused.is_none();
        let mut live = was_live;
        let mut clear = false;
        let mut copy = false;

        ui.horizontal(|ui| {
            ui.selectable_value(&mut self.source, Source::All, "全部");
            ui.selectable_value(&mut self.source, Source::Simulator, "模拟器");
            ui.selectable_value(&mut self.source, Source::Firmware, "固件");
            ui.separator();
            ui.checkbox(&mut live, "实时跟随")
                .on_hover_text("关闭后保留当前日志快照，便于查看；后台仍会接收日志");
            ui.separator();
            clear = ui
                .small_button("清空")
                .on_hover_text("清空此设备的全部日志")
                .clicked();
            copy = ui
                .small_button("复制")
                .on_hover_text("复制当前筛选下的全部保留日志")
                .clicked();
        });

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
            if let Some(paused) = &self.paused {
                copy_rows(
                    &mut text,
                    paused.iter().filter(|row| source.includes(row.kind)),
                );
            } else {
                // Build the clipboard text outside the producer lock.
                let rows: Vec<_> = log.lock().rows(source).cloned().collect();
                copy_rows(&mut text, rows.iter());
            }
            if !text.is_empty() {
                ui.ctx().copy_text(text);
            }
        }
        if live {
            // Keep this local to visible panels and avoid scheduling a frame per firmware callback.
            ui.ctx().request_repaint_after(REFRESH_INTERVAL);
        }
        let scale = ui.pixels_per_point();
        if clear || previous_source != source || self.pixels_per_point != scale {
            self.known_width = 0.0;
            self.pixels_per_point = scale;
        }

        let row_count = match &self.paused {
            Some(rows) => rows.iter().filter(|row| source.includes(row.kind)).count(),
            None => log.lock().len(source),
        };
        let font = TextStyle::Monospace.resolve(ui.style());
        let row_height = ui.text_style_height(&TextStyle::Monospace).ceil() + 2.0;
        let jump_to_latest = live && (!was_live || previous_source != source);
        let scroll = ScrollArea::both()
            .id_salt(("runtime_logs", source))
            .auto_shrink([false, false])
            .min_scrolled_height(0.0)
            .min_scrolled_width(0.0)
            .stick_to_bottom(live);
        egui::Frame::new()
            .fill(Color32::from_rgb(24, 26, 30))
            .corner_radius(4)
            .inner_margin(egui::Margin::same(6))
            .show(ui, |ui| {
                let scroll = if jump_to_latest {
                    let spacing = ui.spacing().item_spacing.y;
                    let content_height = row_count as f32 * (row_height + spacing) - spacing;
                    scroll.vertical_scroll_offset((content_height - ui.available_height()).max(0.0))
                } else {
                    scroll
                };
                self.visible.clear();
                if row_count == 0 {
                    scroll.show(ui, |ui| {
                        ui.colored_label(Color32::from_gray(155), "暂无运行日志");
                    });
                    return;
                }
                scroll.show_rows(ui, row_height, row_count, |ui, range| {
                    let start = range.start;
                    let count = range.len();
                    if let Some(rows) = &self.paused {
                        self.visible.extend(
                            rows.iter()
                                .filter(|row| source.includes(row.kind))
                                .skip(start)
                                .take(count)
                                .cloned(),
                        );
                    } else {
                        self.visible
                            .extend(log.lock().rows(source).skip(start).take(count).cloned());
                    }
                    // Keep horizontal scrolling stable when the longest visible line scrolls out.
                    for row in &self.visible {
                        let galley = ui.painter().layout_no_wrap(
                            row.text.as_ref().clone(),
                            font.clone(),
                            row.kind.color(),
                        );
                        self.known_width = self.known_width.max(galley.size().x + 2.0);
                        let (_, rect) = ui.allocate_space(egui::vec2(self.known_width, row_height));
                        ui.painter().galley(
                            rect.min + egui::vec2(0.0, 1.0),
                            galley,
                            row.kind.color(),
                        );
                    }
                    ui.set_min_width(self.known_width);
                });
            });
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
}

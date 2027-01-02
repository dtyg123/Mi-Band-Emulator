use crate::firmware::{self, Board, Firmware};
use crate::cpu::{reg, Cpu, CpuHandle, CpuOps, Hook};
use crate::font::{FontLine, GlyphCapture, FRAME_BYTES, FRAME_HEIGHT, FRAME_WIDTH};
use crate::nand::{DATA, PAGE, SYSTEM_PAGES};
use ab_glyph::{point, Font, FontRef, PxScale, ScaleFont};
use std::any::Any;
use std::borrow::Cow;
use std::cell::OnceCell;
use std::collections::{BTreeSet, HashMap, VecDeque};
use std::ffi::c_void;
use std::fmt::Write as _;
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::marker::PhantomPinned;
use std::num::NonZeroU16;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const NOR_SIZE: usize = 0x0200_0000;
/// Bus page granularity (must match `cpu::bus::PAGE`).
const BUS_PAGE: usize = 4096;
const BT_SIZE: usize = 0x0020_0000;
const PSRAM_SIZE: usize = 0x0200_0000;
const RAM_SIZE: usize = 0x0020_0000;
const TOUCH_SENTINEL: u64 = 0x200e_f000;
/// PSRAM full-screen RGB888 display buffer painted by the boot animation
/// (`/system/image/startup/*.bin`) before LVGL installs its own flush path.
const BOOT_DISPLAY_BASE: u64 = 0x3cd7_1c80;
// Count translated blocks instead of instrumenting every guest instruction.
// Explicit N67_SLICE values retain instruction-level stepping for diagnostics.
const SLICE_BLOCKS: u32 = 16_384;
// Atomic display commit: once the guest has painted at least this many bytes
// into the SRAM draw buffer and then gone idle for this many emulation slices,
// snapshot the whole buffer at once. Publishing only complete frames avoids
// exposing the guest's top-to-bottom progressive paints.
const ATOMIC_COMMIT_BYTES: u64 = 200_000;
const ATOMIC_IDLE_SLICES: u64 = 2;
// In-memory boot log ceiling: emit output drains its front half when full.
const LOG_CAP: usize = 1 << 20;
// On-disk boot log ceiling: the file restarts once it grows past this.
const LOG_ROTATE_BYTES: u64 = 8 << 20;

fn trace_cycle_enabled() -> bool {
    static FLAG: OnceLock<bool> = OnceLock::new();
    *FLAG.get_or_init(|| std::env::var_os("N67_TRACE_CYCLE").is_some())
}

fn publish_interval() -> Duration {
    static INTERVAL: OnceLock<Duration> = OnceLock::new();
    *INTERVAL.get_or_init(|| {
        let ms = std::env::var("N67_PUBLISH_MS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(10);
        Duration::from_millis(ms)
    })
}

mod p67;
mod power;
pub use power::{PowerAction, PowerState};
mod companion;
pub use companion::CompanionLink;
mod install;
pub mod files;
pub mod snapshot;
mod zoom;
pub use install::InstallStatus;
/// Maximum bytes copied from one HCI TX buffer. R3 may be larger; payloads
/// larger than this cap are truncated to keep the hook bounded.
const HCI_CAPTURE_LIMIT: usize = 4096;
const HCI_HISTORY_LIMIT: usize = 4096;

pub struct EngineConfig {
    pub imported_ap: Option<Vec<u8>>,
    pub firmware_bin: PathBuf,
    pub nand_image: NandSource,
    pub font_ttf: PathBuf,
    pub log_path: Option<PathBuf>,
}

const NAND_CACHE_PAGES: usize = 256;
static NEXT_NAND_FILE: AtomicU64 = AtomicU64::new(0);

/// NAND backing storage. The file variant keeps only recently accessed pages
/// in the process and leaves the rest to the operating-system file cache.
/// Writes are kept separately in EngineState::data_pages, so the base image
/// can remain read-only and file-backed.
pub struct NandSource(NandBacking);

enum NandBacking {
    Memory(Vec<u8>),
    File {
        file: Option<fs::File>,
        len: u64,
        prefix: [u8; 8],
        prefix_len: usize,
        cache: Vec<Option<(u64, Box<[u8; PAGE]>)>>,
        cleanup: Option<PathBuf>,
    },
}

impl NandSource {
    pub fn from_bytes(bytes: Vec<u8>) -> Self {
        Self(NandBacking::Memory(bytes))
    }

    pub(crate) fn from_validated_file(file: fs::File) -> Result<Self, String> {
        Self::from_open_file(file, None)
    }

    pub(crate) fn generate_in(
        dir: &Path,
        generate: impl FnOnce(&mut fs::File) -> Result<(), String>,
    ) -> Result<Self, String> {
        let (mut file, path) = loop {
            let id = NEXT_NAND_FILE.fetch_add(1, Ordering::Relaxed);
            let path = dir.join(format!(".n67sim-nand-{}-{id}.bin", std::process::id()));
            match fs::OpenOptions::new().read(true).write(true).create_new(true).open(&path) {
                Ok(file) => break (file, path),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(format!("create NAND image {}: {e}", path.display())),
            }
        };
        if let Err(e) = generate(&mut file) {
            drop(file);
            let _ = fs::remove_file(&path);
            return Err(e);
        }
        Self::from_open_file(file, Some(path))
    }

    fn from_open_file(file: fs::File, cleanup: Option<PathBuf>) -> Result<Self, String> {
        let mut source = Self(NandBacking::File {
            file: Some(file),
            len: 0,
            prefix: [0; 8],
            prefix_len: 0,
            cache: (0..NAND_CACHE_PAGES).map(|_| None).collect(),
            cleanup,
        });
        if let NandBacking::File { file, len, prefix, prefix_len, .. } = &mut source.0 {
            let file = file.as_mut().unwrap();
            *len = file.metadata().map_err(|e| format!("stat NAND image: {e}"))?.len();
            *prefix_len = (*len).min(prefix.len() as u64) as usize;
            file.rewind().and_then(|_| file.read_exact(&mut prefix[..*prefix_len]))
                .map_err(|e| format!("read NAND image header: {e}"))?;
        }
        Ok(source)
    }

    pub fn len(&self) -> u64 {
        match &self.0 {
            NandBacking::Memory(bytes) => bytes.len() as u64,
            NandBacking::File { len, .. } => *len,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn clear_cache(&mut self) {
        if let NandBacking::File { cache, .. } = &mut self.0 {
            cache.fill(None);
        }
    }

    fn starts_with(&self, needle: &[u8]) -> bool {
        match &self.0 {
            NandBacking::Memory(bytes) => bytes.starts_with(needle),
            NandBacking::File {
                prefix,
                prefix_len,
                ..
            } => needle.len() <= *prefix_len && prefix[..needle.len()] == *needle,
        }
    }

    fn read_at(&mut self, offset: u64, output: &mut [u8]) -> Result<usize, String> {
        if offset >= self.len() || output.is_empty() {
            return Ok(0);
        }
        let available = (self.len() - offset).min(output.len() as u64) as usize;
        match &mut self.0 {
            NandBacking::Memory(bytes) => {
                let start = offset as usize;
                output[..available].copy_from_slice(&bytes[start..start + available]);
                Ok(available)
            }
            NandBacking::File {
                file,
                len,
                cache,
                ..
            } => {
                let file = file
                    .as_mut()
                    .ok_or_else(|| "NAND image file is closed".to_string())?;
                let mut done = 0usize;
                while done < available {
                    let position = offset + done as u64;
                    let page_number = position / PAGE as u64;
                    let page_offset = (position % PAGE as u64) as usize;
                    let count = (PAGE - page_offset).min(available - done);
                    let slot = &mut cache[(page_number % NAND_CACHE_PAGES as u64) as usize];
                    if !slot.as_ref().is_some_and(|(number, _)| *number == page_number) {
                        let mut data = slot.take().map_or_else(|| Box::new([0; PAGE]), |(_, data)| data);
                        let page_start = page_number * PAGE as u64;
                        let page_len = (*len - page_start).min(PAGE as u64) as usize;
                        file.seek(SeekFrom::Start(page_start))
                            .and_then(|_| file.read_exact(&mut data[..page_len]))
                            .map_err(|e| format!("read NAND page {page_number}: {e}"))?;
                        *slot = Some((page_number, data));
                    }
                    let (_, data) = slot.as_ref().unwrap();
                    output[done..done + count].copy_from_slice(&data[page_offset..page_offset + count]);
                    done += count;
                }
                Ok(available)
            }
        }
    }
}

impl Drop for NandSource {
    fn drop(&mut self) {
        if let NandBacking::File { file, cleanup, .. } = &mut self.0 {
            // Windows cannot remove an open file. Close the handle before
            // deleting the per-session temporary NAND image.
            file.take();
            if let Some(path) = cleanup.take() {
                let _ = fs::remove_file(path);
            }
        }
    }
}

// The same NAND payload often occurs with different page tags. Only the
// payload is shared; programming a page always replaces the complete entry.
#[derive(Clone, Debug, PartialEq)]
struct NandPage {
    data: Arc<Vec<u8>>,
    spare: [u8; PAGE - DATA],
}

impl From<Vec<u8>> for NandPage {
    fn from(mut bytes: Vec<u8>) -> Self {
        let spare = bytes[DATA..].try_into().expect("full NAND page");
        bytes.truncate(DATA);
        Self { data: Arc::new(bytes), spare }
    }
}

impl NandPage {
    fn read(&self, column: usize, dest: &mut [u8]) {
        let n = DATA.saturating_sub(column).min(dest.len());
        if n != 0 {
            dest[..n].copy_from_slice(&self.data[column..column + n]);
        }
        if n < dest.len() {
            let start = column + n - DATA;
            let tail = &mut dest[n..];
            tail.copy_from_slice(&self.spare[start..start + tail.len()]);
        }
    }
}

type Pages = HashMap<u64, NandPage>;

fn read_nand(
    source: &mut NandSource,
    data_pages: &Pages,
    offset: u64,
    output: &mut [u8],
) -> Result<(), String> {
    let mut done = 0;
    while done < output.len() {
        let position = offset + done as u64;
        let page = position / PAGE as u64;
        let column = (position % PAGE as u64) as usize;
        let count = (PAGE - column).min(output.len() - done);
        let dest = &mut output[done..done + count];
        if let Some(data) = data_pages.get(&page) {
            data.read(column, dest);
        } else {
            let count = source.read_at(position, dest)?;
            dest[count..].fill(0xff);
        }
        done += count;
    }
    Ok(())
}

fn erase_nand_overlays(data_pages: &mut Pages, block: u64) {
    for page in block * 64..block * 64 + 64 {
        data_pages.remove(&page);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ActiveState {
    Idle,
    Scheduled(u64),
    Finished,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PointerState {
    x: i32,
    y: i32,
    pressed: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct TouchReport {
    event: u8,
    x: i32,
    y: i32,
}

#[derive(Debug, Default)]
struct TouchQueue {
    reports: VecDeque<TouchReport>,
}

impl TouchQueue {
    const CAPACITY: usize = 64;

    fn push(&mut self, report: TouchReport) {
        if !matches!(report.event, 0x02 | 0x04 | 0x08) {
            return;
        }
        if self.reports.len() >= Self::CAPACITY {
            if let Some(index) = self.reports.iter().position(|item| item.event == 0x04) {
                self.reports.remove(index);
            } else {
                // Keep an already queued press/release pair intact.
                return;
            }
        }
        self.reports.push_back(report);
    }

    fn front(&self) -> Option<TouchReport> {
        self.reports.front().copied()
    }

    fn pop_front(&mut self) -> Option<TouchReport> {
        self.reports.pop_front()
    }

    // Keep turning points and the exact last point before UP.
    fn sample_drag(&mut self, previous: Option<(i32, i32)>) {
        let Some((x, y)) = previous else { return };
        // Subpixel motion can map multiple host samples to one device pixel.
        while self.front() == Some(TouchReport { x, y, event: 4 })
            && self.reports.get(1).is_some_and(|r| r.event == 4)
        {
            self.reports.pop_front();
        }
        let Some(first) = self.front().filter(|r| r.event == 4) else {
            return;
        };
        let axis = |r: TouchReport| {
            if (first.y - y).abs() >= (first.x - x).abs() {
                r.y - y
            } else {
                r.x - x
            }
        };
        let direction = axis(first).signum();
        let mut last = axis(first);
        while let Some(&next) = self.reports.get(1).filter(|r| r.event == 4) {
            if direction == 0 || (axis(next) - last) * direction < 0 {
                break;
            }
            last = axis(next);
            self.reports.pop_front();
        }
    }

    fn is_empty(&self) -> bool {
        self.reports.is_empty()
    }
}

fn touch_payload(report: TouchReport) -> [u8; 10] {
    [
        0x01,
        0x00,
        0x01,
        0x00,
        report.x as u8,
        (report.x >> 8) as u8,
        report.y as u8,
        (report.y >> 8) as u8,
        0,
        report.event,
    ]
}

fn parse_enabled(value: &str) -> bool {
    matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}

fn env_enabled(name: &str) -> bool {
    std::env::var(name)
        .map(|value| parse_enabled(&value))
        .unwrap_or(false)
}

/// Cached lookup for the hot-path trace switch (per-rectangle / per-line hooks).
fn trace_fast() -> bool {
    static TRACE: OnceLock<bool> = OnceLock::new();
    *TRACE.get_or_init(|| std::env::var_os("N67_TRACE_FAST").is_some())
}

/// Cached `N67_TRACE_DMA` lookup for the flush / DMA hooks.
fn trace_dma() -> bool {
    static TRACE: OnceLock<bool> = OnceLock::new();
    *TRACE.get_or_init(|| std::env::var_os("N67_TRACE_DMA").is_some())
}

/// Cached `N67_SKIP_REPAIR` lookup, evaluated once per process.
fn skip_repair() -> bool {
    static SKIP: OnceLock<bool> = OnceLock::new();
    *SKIP.get_or_init(|| std::env::var("N67_SKIP_REPAIR").as_deref() == Ok("1"))
}

// MMIO invokes these callbacks with a byte offset in one 4 KiB page and
// at most 32 data bits. Preserve distinct unaligned offsets as well.
struct TimerRegisters(Box<[u32]>);

impl TimerRegisters {
    fn new() -> Self {
        Self(vec![0; 4096].into_boxed_slice())
    }

    fn read(&mut self, offset: usize, step: u32) -> u32 {
        let value = &mut self.0[offset];
        if matches!(offset, 4 | 36) {
            *value = value.wrapping_sub(step);
        }
        *value
    }

    fn write(&mut self, offset: usize, value: u32) {
        self.0[offset] = value;
        if matches!(offset, 0 | 32) {
            self.0[offset + 4] = value;
        }
    }

    fn interrupt(&mut self) {
        self.0[52] = 1;
        self.0[36] = 0;
    }
}

struct TimerContext {
    state: *mut EngineState,
    index: usize,
}

#[derive(Default)]
enum LastTransfer {
    #[default]
    Idle,
    Nand(u64),
    Hci(Vec<u8>),
}

impl LastTransfer {
    fn display(&self) -> Cow<'static, str> {
        match self {
            Self::Idle => Cow::Borrowed("idle"),
            Self::Nand(value) => Cow::Owned(format!("{value:#x}")),
            Self::Hci(bytes) => Cow::Owned(hex_string(bytes)),
        }
    }
}

struct EngineInit {
    ops: CpuOps,
    nor: Box<[u8]>,
    bt: Box<[u8]>,
    psram: Box<[u8]>,
    ram: Box<[u8]>,
    nand_image: NandSource,
    data_pages: Pages,
    font_path: PathBuf,
    log_path: Option<PathBuf>,
    emit_enabled: bool,
    firmware: Firmware,
}

#[derive(Default)]
struct ControllerState {
    ctrl: HashMap<u64, u64>,
    // The controller only returns zeroes; its status reports availability.
    pending_reads: usize,
}

struct EngineState {
    ops: CpuOps,
    nor: Box<[u8]>,
    bt: Box<[u8]>,
    psram: Box<[u8]>,
    ram: Box<[u8]>,
    nand_image: NandSource,
    data_pages: Pages,
    firmware: Firmware,
    storage_revision: u64,
    font_path: PathBuf,
    log_path: Option<PathBuf>,
    diagnostic_files: bool,
    emit_enabled: bool,
    pc: u64,
    booted: bool,
    stopped: bool,
    power: PowerState,
    power_request: Option<PowerAction>,
    error: Option<String>,
    steps: u64,
    instruction_limit: usize,
    saved_log_len: usize,
    last_log_write: Instant,
    log_dropped: usize,

    clocks: [TimerRegisters; 2],
    timer_step: u32,
    system_regs: [u8; 4096],
    timer_ctx: [TimerContext; 2],
    spi: HashMap<u64, u64>,
    packets: VecDeque<u64>,
    analog: HashMap<u8, u64>,
    queue: VecDeque<u64>,
    flash: HashMap<u64, u64>,
    rx: VecDeque<u8>,
    ps: HashMap<u64, u64>,
    reads: u64,
    last_transfer: LastTransfer,
    nand: HashMap<u64, u64>,
    fifo: VecDeque<u8>,
    controllers: [ControllerState; 2],

    lines: VecDeque<Vec<u8>>,
    framebuf_base: Option<u64>,
    frame_ready: bool,
    /// Keep presenting the last complete DMA transfer during redraws.
    atomic_swap: bool,
    lcd: LcdTransfer,
    committed_frame: Option<Arc<Vec<u8>>>,
    commits: u64,
    /// Optional SRAM write diagnostics, never a display completion signal.
    sram_writes: u64,
    sram_last_step: u64,
    sram_min_addr: u64,
    sram_max_addr: u64,
    /// Optional PSRAM front-buffer mode selected by FBIOPAN_DISPLAY.
    vsync_swap: bool,
    /// Continuous display sampling: publish_frame polls the live guest
    /// framebuffer at display rate instead of waiting for a flush event.
    /// Repairs run only when the guest pixels actually changed; unchanged
    /// frames reuse cached_frame after a checksum of the guest pixels.
    native_mode: bool,
    native_repairs: u64,
    native_flushes: u64,
    last_fb_hash: u64,
    cached_frame: Option<Arc<Vec<u8>>>,
    profile_copy_us: u64,
    profile_repair_us: u64,
    last_publish: Instant,
    screen_frames: u64,
    publish_calls: u64,
    publish_window_start: Instant,
    publish_window_frames: u64,
    publish_fps: f64,
    font_fallback_active: bool,
    cached_font: Option<FontRef<'static>>,
    font_load_attempted: bool,
    /// Glyph lines captured from the firmware rasteriser, keyed by
    /// (LVGL draw context, layout y origin).
    font_lines: HashMap<(u64, i16), FontLine>,
    last_glyph_step: u64,
    glyph_active: Option<GlyphCapture>,
    clut_palette: OnceCell<[u32; 256]>,
    setup_icon: OnceCell<Option<Vec<u8>>>,

    ticks: u64,
    idle_pause: Option<Duration>,
    last_activity: Instant,
    paired_idle: bool,
    switches: u64,
    active: ActiveState,
    touch_seen: Option<PointerState>,
    touch_saved: Option<[u32; 54]>,
    setup_request: Option<u8>,
    companion: companion::Bridge,
    installer: install::Installer,
    setup_saved: Option<[u32; 54]>,
    panel_lock: bool,
    ui_clock: Option<(Instant, u32)>,
    battery_sent: Option<u8>,
    touch_work_pending: bool,
    wake_pending: bool,
    pointer: PointerState,
    touch_queue: TouchQueue,
    touch_position: Option<(i32, i32)>,
    drag_started: bool,
    touch_reports: u64,
    last_reg: u64,
    tp: HashMap<u64, Vec<u8>>,

    page_reads: u64,
    hci_count: u64,
    hci_history_len: usize,
    hci_unread: VecDeque<(u64, u64, Vec<u8>)>,
    log: Vec<u8>,
    touch_debug: bool,
    lvgl_indev: Option<u64>,
    lvgl_target: Option<u64>,
    force_indev_pending: bool,
    force_release_pending: bool,
    force_click_pending: bool,
    custom_time: Option<(i64, Instant)>,
    qr_canvas: Option<Vec<u8>>,
    battery_custom_percent: Option<u8>,
    battery_charging: bool,
    battery_charge_started: Instant,
    battery_cached_percent: u8,
    battery_sampled_at: Instant,
}

/// Board emulator for a recognized wearable firmware image.
///
/// The CPU and its callbacks share single-threaded state. Moving the outer
/// Engine keeps the boxed board at its original address. Reset must discard
/// all callbacks and mappings before replacing the board or its buffers.
pub struct Engine {
    cpu: Cpu,
    state: Box<EngineState>,
    // Append-only boot log file handle. Only newly emitted bytes hit the
    // disk, instead of rewriting the whole log every 250 ms.
    log_file: Option<fs::File>,
    log_written: usize,
    log_file_size: u64,
    _pin: PhantomPinned,
}

impl Engine {
    pub fn new(cfg: EngineConfig) -> Result<Engine, String> {
        let firmware = match cfg.imported_ap {
            Some(bytes) => bytes,
            None => fs::read(&cfg.firmware_bin)
                .map_err(|e| format!("read firmware {}: {}", cfg.firmware_bin.display(), e))?,
        };
        let info = firmware::identify_with_layout(&firmware, std::env::var_os("N67_SKIP_LAYOUT").is_some())?;
        if let Some((size, _)) = info.profile.romfs {
            if cfg.nand_image.len() != size || !cfg.nand_image.starts_with(b"-rom1fs-") {
                return Err(format!("{} 需要匹配的 AP 和 ROMFS", info.profile.name));
            }
        }
        let nor = load_nor(&cfg.firmware_bin, &firmware, info.profile.board)?;
        drop(firmware);
        let bt = vec![0u8; BT_SIZE].into_boxed_slice();
        let psram = vec![0u8; PSRAM_SIZE].into_boxed_slice();
        let ram = vec![0u8; RAM_SIZE].into_boxed_slice();

        let cpu = Cpu::new();
        let mut data_pages = HashMap::new();
        if let Some(seed_root) = find_seed_root(&cfg.firmware_bin).filter(|_| info.profile.board == Board::N67) {
            if seed_root.exists() {
                let seed_disk = build_nand(&seed_root)
                    .map_err(|e| format!("build seed NAND {}: {}", seed_root.display(), e))?;
                let pages = seed_disk.len().div_ceil(PAGE);
                for page in 0..pages {
                    let start = page * PAGE;
                    let end = (start + PAGE).min(seed_disk.len());
                    let mut data = vec![0xff; PAGE];
                    data[..end - start].copy_from_slice(&seed_disk[start..end]);
                    data_pages.insert(info.profile.blocks.start * 64 + page as u64, data.into());
                }
            }
        }

        let ops = cpu.ops();
        let is_ap = cfg
            .firmware_bin
            .file_name()
            .map(|name| name == "vela_ap.bin")
            .unwrap_or(false);
        let state = Box::new(EngineState::new(EngineInit {
            ops,
            nor,
            bt,
            psram,
            ram,
            nand_image: cfg.nand_image,
            data_pages,
            font_path: cfg.font_ttf,
            log_path: cfg.log_path,
            emit_enabled: is_ap,
            firmware: info,
        }));
        let mut engine = Engine {
        cpu,
        state,
        log_file: None,
        log_written: 0,
        log_file_size: 0,
        _pin: PhantomPinned,
    };
        engine.attach()?;
        Ok(engine)
    }

    fn attach(&mut self) -> Result<(), String> {
        let state_ptr = &mut *self.state as *mut EngineState;
        unsafe {
            (*state_ptr).timer_ctx[0].state = state_ptr;
            (*state_ptr).timer_ctx[0].index = 0;
            (*state_ptr).timer_ctx[1].state = state_ptr;
            (*state_ptr).timer_ctx[1].index = 1;
        }

        catch_unwind(AssertUnwindSafe(|| unsafe { configure(&mut self.cpu, state_ptr) }))
            .map_err(|payload| format!("configuring emulator: {}", panic_message(payload)))
    }

    /// Start firmware execution. This performs the first emulation slice;
    /// call `step` repeatedly until `publish_frame` yields a framebuffer.
    pub fn boot(&mut self) -> Result<(), String> {
        if self.state.booted {
            return Err("boot() already called".into());
        }
        self.state.booted = true;
        self.step()
    }

    pub fn firmware(&self) -> &Firmware {
        &self.state.firmware
    }

    /// Counts flash and device changes, independent of repaint and clock ticks.
    pub fn storage_revision(&self) -> u64 { self.state.storage_revision }

    pub fn storage_ready(&self) -> bool {
        let s = &self.state;
        s.installer.can_save() && s.error.is_none() && match s.power {
            PowerState::Off | PowerState::Restarting => true,
            PowerState::ShuttingDown => false,
            PowerState::Running if s.firmware.full_support() => self.install_ready(),
            PowerState::Running => s.screen_frames != 0,
        }
    }

    pub fn simulate_pairing(&mut self, paired: bool) {
        self.set_companion_link(if paired { CompanionLink::Connected } else { CompanionLink::Unpaired });
    }

    pub fn set_companion_link(&mut self, link: CompanionLink) {
        self.state.storage_revision += 1;
        let paired = link != CompanionLink::Unpaired;
        let was_paired = self.state.companion.link != CompanionLink::Unpaired;
        self.state.companion.set_link(link);
        if paired == was_paired { return; }
        self.state.setup_request = Some(if paired { 6 } else { 1 });
        // The guidance and success screens have no controls in the rounded corner.
        // A release alone is filtered out by the touch driver while asleep.
        if !self.state.pointer.pressed
            && self.state.touch_queue.is_empty()
            && self
                .state
                .read_array::<1>(self.state.wizard_address())
                .is_some_and(|[v]| matches!((v, paired), (1, true) | (6, false)))
        {
            self.push_touch(1, 1, 0x02);
            self.push_touch(1, 1, 0x08);
        }
    }

    pub fn set_companion_steps(&mut self, steps: u32) {
        self.state.storage_revision += 1;
        self.state.companion.set_steps(steps);
    }

    pub fn sync_companion_goal(&mut self, goal: u16) {
        self.state.storage_revision += 1;
        self.state.companion.set_goal(goal);
    }

    pub fn find_band(&mut self, active: bool) {
        self.state.companion.find(active);
    }

    /// Use the host wall clock when `custom_epoch_seconds` is `None`; otherwise
    /// advance continuously from the supplied Unix timestamp. The value is
    /// applied on the next firmware CLOCK_REALTIME read.
    pub fn set_time_bridge(&mut self, custom_epoch_seconds: Option<i64>) {
        self.state.last_activity = Instant::now();
        self.state.storage_revision += 1;
        self.state.custom_time = custom_epoch_seconds.map(|seconds| (seconds, Instant::now()));
    }

    /// Use the Windows host battery percentage when `custom_percent` is
    /// `None`; otherwise expose the requested percentage to the battery HAL.
    pub fn set_battery_bridge(&mut self, custom_percent: Option<u8>) {
        self.set_battery(custom_percent, false);
    }

    /// Set the battery source and optional simulated charger. Charging is only
    /// meaningful for a custom percentage; the host battery remains read-only.
    pub fn set_battery(&mut self, custom_percent: Option<u8>, charging: bool) {
        self.state.last_activity = Instant::now();
        self.state.storage_revision += 1;
        let custom_percent = custom_percent.map(|percent| percent.min(100));
        self.state.battery_custom_percent = custom_percent;
        self.state.battery_charging =
            charging && custom_percent.is_some_and(|percent| percent < 100);
        self.state.battery_charge_started = Instant::now();
        self.state.battery_sent = None;
        self.state.battery_sampled_at = Instant::now() - Duration::from_secs(1);
    }

    pub fn battery_state(&self) -> Option<(u8, bool)> {
        let percent = self.state.battery_custom_percent?;
        let current = self.state.projected_battery_percent();
        Some((current, self.state.battery_charging && current < 100 && percent < 100))
    }
    /// Queue a touch report. Events are 0x02 press, 0x04 move and 0x08 release.
    pub fn push_touch(&mut self, x: i32, y: i32, event: u8) {
        if self.state.power != PowerState::Running { return; }
        self.state.last_activity = Instant::now();
        let report = TouchReport {
            event,
            x: x.clamp(0, FRAME_WIDTH as i32 - 1),
            y: y.clamp(0, FRAME_HEIGHT as i32 - 1),
        };
        self.state.pointer = PointerState {
            x: report.x,
            y: report.y,
            pressed: matches!(event, 0x02 | 0x04),
        };
        self.state.touch_queue.push(report);
    }

    /// Run one bounded CPU emulation slice.
    pub fn step(&mut self) -> Result<(), String> {
        self.state.installer.check_timeout();
        if let Some(error) = &self.state.error {
            return Err(error.clone());
        }
        if self.state.power == PowerState::Off || self.state.stopped {
            return Ok(());
        }
        match catch_unwind(AssertUnwindSafe(|| self.step_inner())) {
            Ok(result) => result,
            Err(payload) => {
                let message = format!("emulator panic: {}", panic_message(payload));
                self.state.error = Some(message.clone());
                Err(message)
            }
        }
    }

    fn step_inner(&mut self) -> Result<(), String> {
        if self.state.power == PowerState::Restarting {
            self.reset_board()?;
        }
        // Decide once per slice, outside the IRQ callback. The callback still
        // checks for a new display transfer or input before stopping the CPU.
        self.state.paired_idle = self.state.companion.link != CompanionLink::Unpaired
            && self.state.atomic_swap && self.install_ready()
            && self.state.last_activity.elapsed() >= Duration::from_millis(180)
            && self.state.setup_request.is_none() && self.companion_applied()
            && !self.finding_band() && self.state.installer.can_save()
            && !self.state.installer.files.busy();
        let pc = self.state.pc;
        // An explicit instruction budget replaces the normal board time slice.
        let limit = self.state.instruction_limit;
        let budget = if limit == 0 { SLICE_BLOCKS as usize } else { usize::MAX };
        let err = self.cpu.run_slice(pc | 1, limit, budget);
        self.state.steps += 1;
        if err != 0 {
            let message = format!(
                "Thumb execution failed: {} ({}) at pc={:#x} lr={:#x}",
                err,
                self.cpu.strerror(err),
                self.cpu.reg_read(reg::PC),
                self.cpu.reg_read(reg::LR)
            );
            self.state.error = Some(message.clone());
            return Err(message);
        }
        if let Some(error) = &self.state.error {
            return Err(error.clone());
        }

        // Yield outside the interpreter, so input is polled between idle IRQs.
        if let Some(delay) = self.state.idle_pause.take() {
            std::thread::sleep(delay);
        }
        if matches!(self.state.power, PowerState::Off | PowerState::Restarting) {
            if self.state.power == PowerState::Off {
                self.release_caches_on_power_off();
            }
            return self.persist_log();
        }
        let next_pc = self.cpu.reg_read(reg::PC);
        if next_pc == 0 {
            self.state.stopped = true;
        } else {
            self.state.pc = next_pc | 1;
        }
        if self.state.steps == 1
            || (self.state.log.len() != self.state.saved_log_len
                && self.state.last_log_write.elapsed() >= Duration::from_millis(250))
        {
            self.persist_log()?;
            self.state.saved_log_len = self.state.log.len();
            self.state.last_log_write = Instant::now();
        }
        if self.state.diagnostic_files {
            static DUMP_AT: OnceLock<Option<(Vec<u64>, String)>> = OnceLock::new();
            let target = DUMP_AT.get_or_init(|| {
                let steps: Vec<u64> = std::env::var("N67_DUMP_MEM_AT_STEP")
                    .ok()?
                    .split(',')
                    .filter_map(|v| v.trim().parse::<u64>().ok())
                    .collect();
                if steps.is_empty() {
                    return None;
                }
                let dir = std::env::var("N67_DUMP_MEM_DIR").unwrap_or_else(|_| ".".into());
                Some((steps, dir))
            });
            if let Some((steps, dir)) = target {
                let t = self.state.steps;
                if steps.contains(&t) {
                    let _ = fs::write(format!("{dir}/mem_ram_{t}.bin"), &self.state.ram[..]);
                    let _ = fs::write(format!("{dir}/mem_psram_{t}.bin"), &self.state.psram[..]);
                    eprintln!("[memdump] dumped ram/psram at step {t}");
                }
            }
        }
        Ok(())
    }

    fn release_caches_on_power_off(&mut self) {
        self.cpu.release_caches();
        let s = &mut self.state;
        s.committed_frame = None;
        s.cached_frame = None;
        s.lcd.upper = None;
        s.nand_image.clear_cache();
        s.font_lines.clear();
        s.font_lines.shrink_to_fit();
        s.setup_icon = OnceCell::new();
        s.qr_canvas = None;
    }

    /// Publish the current SRAM framebuffer, in 336*480*3 BGR byte order.
    ///
    /// Firmware capture hooks only discover the active framebuffer address. The
    /// emulation loop calls this method continuously; it copies the live SRAM
    /// buffer at up to 30 FPS (or immediately after a buffer switch). This keeps
    /// rendering independent of the firmware screenshot routine.
    pub fn publish_frame(&mut self) -> Option<Arc<Vec<u8>>> {
        if matches!(self.state.power, PowerState::Off | PowerState::Restarting) { return None; }
        if self.state.firmware.profile.board == Board::P67 { return p67::publish(&mut self.state).map(Arc::new); }
        self.state.publish_calls += 1;
        if trace_cycle_enabled() && self.state.sram_writes > 0 {
            eprintln!(
                "[cycle] step={} writes={} min={:#x} max={:#x} last_step={} commits={}",
                self.state.steps,
                self.state.sram_writes,
                self.state.sram_min_addr,
                self.state.sram_max_addr,
                self.state.sram_last_step,
                self.state.commits
            );
        }
        let buffer_switched = self.state.frame_ready;
        self.state.frame_ready = false;
        if !buffer_switched && self.state.last_publish.elapsed() < publish_interval() {
            return None;
        }

        // The boot logo is drawn directly into PSRAM. Once LVGL starts
        // flushing, never fall through to sampling its live draw buffer.
        if self.state.atomic_swap {
            if self.state.lcd.started
                && self.state.sram_writes >= ATOMIC_COMMIT_BYTES
                && self.state.steps > self.state.sram_last_step + ATOMIC_IDLE_SLICES
            {
                // LVGL paints both halves into the contiguous SRAM draw
                // buffer at 0x2000_0000; snapshot it at the idle boundary.
                let frame = framebuffer_ram_offset(0x2000_0000)
                    .and_then(|off| self.state.ram.get(off..off + FRAME_BYTES))
                    .map(|pixels| pixels.to_vec());
                if let Some(frame) = frame {
                    atomic_commit(&mut self.state, frame);
                }
            }
            if self.state.lcd.started && self.state.committed_frame.is_none() {
                return None;
            }
            if let Some(committed) = self.state.committed_frame.clone() {
                self.state.installer.observe_ui(&committed);
                self.state.last_publish = Instant::now();
                self.state.screen_frames += 1;
                self.state.publish_window_frames += 1;
                let elapsed = self.state.publish_window_start.elapsed();
                if elapsed >= Duration::from_secs(1) {
                    self.state.publish_fps =
                        self.state.publish_window_frames as f64 / elapsed.as_secs_f64();
                    self.state.publish_window_frames = 0;
                    self.state.publish_window_start = Instant::now();
                }
                return Some(committed);
            }
        }

        let base = match self.state.framebuf_base {
            Some(base) => base,
            None => {
                // Before LVGL registers its flush path the HyperOS startup
                // animation paints the mi logo straight into the PSRAM
                // display buffer. Surface it once it actually has pixels.
                let base = BOOT_DISPLAY_BASE;
                let offset = framebuffer_psram_offset(base)?;
                let pixels = self.state.psram.get(offset..offset + FRAME_BYTES)?;
                if !pixels.iter().any(|&byte| byte != 0) {
                    return None;
                }
                base
            }
        };
        // Only RAM and PSRAM can host a live display buffer. Borrow the source
        // for the checksum and copy only when the repair pass needs new pixels.
        let source = if let Some(offset) = framebuffer_ram_offset(base) {
            &self.state.ram[offset..offset + FRAME_BYTES]
        } else {
            let offset = framebuffer_psram_offset(base)?;
            &self.state.psram[offset..offset + FRAME_BYTES]
        };
        let hash = crc32fast::hash(source) as u64;
        self.state.native_flushes += 1;
        let cached = self.state.cached_frame.as_ref().filter(|_| hash == self.state.last_fb_hash);
        let frame = if let Some(frame) = cached {
            Arc::clone(frame)
        } else {
            let copy_started = Instant::now();
            let mut frame = source.to_vec();
            self.state.profile_copy_us += copy_started.elapsed().as_micros() as u64;
            repair_frame(&mut self.state, &mut frame);
            self.state.last_fb_hash = hash;
            let frame = Arc::new(frame);
            if self.state.native_mode {
                self.state.cached_frame = Some(Arc::clone(&frame));
            }
            frame
        };
        if !self.state.atomic_swap && self.state.framebuf_base.is_some() && self.state.panel_lock {
            self.state.installer.observe_ui(&frame);
        }
        self.state.last_publish = Instant::now();
        self.state.screen_frames += 1;
        self.state.publish_window_frames += 1;
        if self.state.diagnostic_files {
            static DUMP_F: OnceLock<Option<(Vec<u64>, String)>> = OnceLock::new();
            let target = DUMP_F.get_or_init(|| {
                let frames: Vec<u64> = std::env::var("N67_DUMP_MEM_AT_FRAME")
                    .ok()?
                    .split(',')
                    .filter_map(|v| v.trim().parse::<u64>().ok())
                    .collect();
                if frames.is_empty() {
                    return None;
                }
                let dir = std::env::var("N67_DUMP_MEM_DIR").unwrap_or_else(|_| ".".into());
                Some((frames, dir))
            });
            if let Some((frames, dir)) = target {
                let f = self.state.screen_frames;
                if frames.contains(&f) {
                    let _ = fs::write(format!("{dir}/framedump_ram_{f}.bin"), &self.state.ram[..]);
                    let _ = fs::write(
                        format!("{dir}/framedump_psram_{f}.bin"),
                        &self.state.psram[..],
                    );
                    let _ = fs::write(format!("{dir}/framedump_frame_{f}.bin"), &frame[..]);
                    let _ = fs::write(format!("{dir}/framedump_log_{f}.bin"), &self.state.log[..]);
                    eprintln!("[framedump] dumped at frame {f}");
                }
            }
            static DUMP_DARK: OnceLock<bool> = OnceLock::new();
            if *DUMP_DARK.get_or_init(|| std::env::var_os("N67_DUMP_DARK").is_some()) {
                let f = self.state.screen_frames;
                let nz = frame.iter().filter(|&&b| b != 0).count();
                if f > 350 && nz < 40000 {
                    let dir = std::env::var("N67_DUMP_MEM_DIR").unwrap_or_else(|_| ".".into());
                    let _ = fs::write(format!("{dir}/dark_frame_{f}.bin"), &frame[..]);
                    let _ = fs::write(format!("{dir}/dark_log_{f}.bin"), &self.state.log[..]);
                    let mut bufs = Vec::with_capacity(3 * FRAME_BYTES);
                    bufs.extend_from_slice(&self.state.ram[..FRAME_BYTES]);
                    if let Some(off) = framebuffer_psram_offset(0x3cd7_1c80) {
                        bufs.extend_from_slice(&self.state.psram[off..off + FRAME_BYTES]);
                    }
                    if let Some(off) = framebuffer_psram_offset(0x3cde_7e80) {
                        bufs.extend_from_slice(&self.state.psram[off..off + FRAME_BYTES]);
                    }
                    let _ = fs::write(format!("{dir}/dark_bufs_{f}.bin"), &bufs);
                    eprintln!("[darkdump] frame {f} nz={nz}");
                }
            }
        }

        let elapsed = self.state.publish_window_start.elapsed();
        if elapsed >= Duration::from_secs(1) {
            self.state.publish_fps =
                self.state.publish_window_frames as f64 / elapsed.as_secs_f64();
            self.state.publish_window_frames = 0;
            self.state.publish_window_start = Instant::now();
        }
        Some(frame)
    }

    /// Drain all vendor-transport packets captured since the previous call.
    /// Tuple fields are `(sequence, guest_source_address, payload)`.
    pub fn take_hci_packets(&mut self) -> Vec<(u64, u64, Vec<u8>)> {
        self.state.hci_unread.drain(..).collect()
    }

    /// Firmware log bytes captured by this engine since its current boot.
    /// A board reset clears the buffer, and unsupported firmware may leave it empty.
    pub fn boot_log(&self) -> &[u8] {
        &self.state.log
    }

    /// Diagnostic dumps use process-wide file names. Secondary devices must
    /// not overwrite the primary device's captures.
    pub fn set_diagnostic_files(&mut self, enabled: bool) {
        self.state.diagnostic_files = enabled;
    }

    pub fn stats(&self) -> String {
        let s = &self.state;
        let mut out = String::new();
        let _ = writeln!(out, "boot_completed {}", s.booted);
        let _ = writeln!(
            out,
            "steps {} pc {:#x} base {:#x}",
            s.steps,
            s.ops.reg_read(reg::PC),
            s.firmware.profile.base
        );
        let _ = writeln!(
            out,
            "LR {:#x} R0..R7 {:?}",
            s.ops.reg_read(reg::LR),
            (0..8)
                .map(|i| format!("{:#x}", s.ops.reg_read(reg::R0 + i)))
                .collect::<Vec<_>>()
        );
        let _ = writeln!(out, "NAND page reads {}", s.page_reads);
        let _ = writeln!(out, "{}", self.companion_stats());
        let nsh = s
            .lines
            .iter()
            .map(|line| String::from_utf8_lossy(line).trim().to_string())
            .collect::<Vec<_>>()
            .join(" | ");
        let _ = writeln!(out, "NSH {}", nsh);
        let last_transfer = s.last_transfer.display();
        let _ = writeln!(
            out,
            "HCI TX {} history {} unread {} NAND {}",
            s.hci_count,
            s.hci_history_len,
            s.hci_unread.len(),
            last_transfer
        );
        let framebuf_base = s
            .framebuf_base
            .map(|base| format!("{base:#x}"))
            .unwrap_or_else(|| "none".to_string());
        let _ = writeln!(
            out,
            "Framebuffer base {} frames {} publish calls {} fps {:.1} pending {}",
            framebuf_base,
            s.screen_frames,
            s.publish_calls,
            s.publish_fps,
            if s.frame_ready { FRAME_BYTES } else { 0 }
        );
        let _ = writeln!(
            out,
            "fb polls {} repairs {} commits {} copy_us {} repair_us {}",
            s.native_flushes, s.native_repairs, s.commits, s.profile_copy_us, s.profile_repair_us
        );
        let _ = writeln!(
            out,
            "timer IRQs {} PSRAM reads {} switches {} touch reports {}",
            s.ticks, s.reads, s.switches, s.touch_reports
        );
        let _ = writeln!(
            out,
            "font fallback {} cached {} log bytes {}",
            s.font_fallback_active,
            s.cached_font.is_some(),
            s.log.len()
        );
        if !s.packets.is_empty() {
            let last = s.packets.iter().rev()
                .map(|v| format!("{v:#x}"))
                .collect::<Vec<_>>();
            let _ = writeln!(out, "SPI packets {:?}", last);
        }
        let tail = &s.log[s.log.len().saturating_sub(160)..];
        let _ = writeln!(out, "log tail {}", String::from_utf8_lossy(tail));
        if let Some(error) = &s.error {
            let _ = writeln!(out, "error {}", error);
        }
        out
    }

    fn persist_log(&mut self) -> Result<(), String> {
        let Some(path) = self.state.log_path.clone() else {
            return Ok(());
        };
        if self.log_file_size >= LOG_ROTATE_BYTES {
            // Keep only the live tail in the fresh file.
            let mut file = fs::File::create(&path)
                .map_err(|e| format!("write boot log {}: {}", path.display(), e))?;
            let bytes = &self.state.log;
            std::io::Write::write_all(&mut file, bytes)
                .map_err(|e| format!("write boot log {}: {}", path.display(), e))?;
            self.log_file = Some(file);
            self.log_file_size = bytes.len() as u64;
            self.log_written = self.state.log_dropped + bytes.len();
            return Ok(());
        }
        if self.log_file.is_none() {
            self.log_file = Some(
                fs::OpenOptions::new()
                    .create(true)
                    .truncate(true)
                    .write(true)
                    .open(&path)
                    .map_err(|e| format!("write boot log {}: {}", path.display(), e))?,
            );
            self.log_file_size = 0;
            self.log_written = self.state.log_dropped;
        }
        let available = self.state.log_dropped + self.state.log.len();
        if available > self.log_written {
            let skip = (self.log_written - self.state.log_dropped).min(self.state.log.len());
            let bytes = &self.state.log[skip..];
            let file = self.log_file.as_mut().expect("log file opened above");
            std::io::Write::write_all(file, bytes)
                .and_then(|_| std::io::Write::flush(file))
                .map_err(|e| format!("write boot log {}: {}", path.display(), e))?;
            self.log_written = available;
            self.log_file_size += bytes.len() as u64;
        }
        Ok(())
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        if self.state.log_path.is_some() {
            let _ = self.persist_log();
        }
    }
}

/// Validate the captured framebuffer base address. The framebuffer must lie
/// inside the valid RAM range (0x20000000..0x20200000).
fn framebuffer_range_valid(base: u64) -> bool {
    framebuffer_ram_offset(base).is_some()
}

/// Return the offset of `base` inside RAM, if it maps to RAM.
fn framebuffer_ram_offset(base: u64) -> Option<usize> {
    let offset = base.checked_sub(0x2000_0000)?;
    (offset <= (RAM_SIZE - FRAME_BYTES) as u64).then_some(offset as usize)
}

/// Return the offset of `base` inside PSRAM, if it maps to PSRAM.
fn framebuffer_psram_offset(base: u64) -> Option<usize> {
    let offset = base.checked_sub(0x3c00_0000)?;
    (offset <= (PSRAM_SIZE - FRAME_BYTES) as u64).then_some(offset as usize)
}

/// Borrow a slice directly from PSRAM across any of its 4 guest aliases,
/// avoiding a temporary allocation and copy when the read stays inside PSRAM.
#[inline]
fn psram_slice(psram: &[u8], addr: u64, len: usize) -> Option<&[u8]> {
    let base = match addr >> 24 {
        0x18 | 0x19 => 0x1800_0000,
        0x1c | 0x1d => 0x1c00_0000,
        0x38 | 0x39 => 0x3800_0000,
        0x3c | 0x3d => 0x3c00_0000,
        _ => return None,
    };
    let start = (addr - base) as usize;
    let end = start.checked_add(len)?;
    psram.get(start..end)
}

/// Leak each guest font file once per process and share the static bytes
/// between the display repair (ab_glyph) and the egui text renderer, so the
/// 7 MB TTF lives in memory exactly once regardless of engine count.
pub fn static_font(path: &Path) -> Option<&'static [u8]> {
    type FontCache = Mutex<HashMap<PathBuf, Option<&'static [u8]>>>;
    static CACHE: OnceLock<FontCache> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = cache.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(hit) = guard.get(path) {
        return *hit;
    }
    let leaked = fs::read(path).ok().map(|bytes| {
        let leaked: &'static [u8] = Box::leak(bytes.into_boxed_slice());
        leaked
    });
    guard.insert(path.to_path_buf(), leaked);
    leaked
}

/// Load and parse the TTF once per process. On failure, mark the attempt as
/// complete without retrying on every frame.
fn load_cached_font(s: &mut EngineState) {
    if s.font_load_attempted {
        return;
    }
    s.font_load_attempted = true;
    s.cached_font = static_font(&s.font_path)
        .and_then(|bytes| FontRef::try_from_slice(bytes).ok());
}

fn pixel_rgb(frame: &[u8], x: usize, y: usize) -> [u8; 3] {
    let i = (y * FRAME_WIDTH + x) * 3;
    [frame[i + 2], frame[i + 1], frame[i]]
}

fn fill_rgb(frame: &mut [u8], x: usize, y: usize, rgb: [u8; 3]) {
    let i = (y * FRAME_WIDTH + x) * 3;
    frame[i] = rgb[2];
    frame[i + 1] = rgb[1];
    frame[i + 2] = rgb[0];
}

/// Restore the "Xiaomi HyperOS" logo on the startup page after the mi-logo
/// animation (setupwizard.res asset1: 336x74, 8bpp indexed + 1024-byte BGRA
/// palette). The guest's indexed-image path loses the CLUT lookup, so the only
/// surviving ink on screen is a thin white/grey/blue ramp at y=221 -- that is
/// literally the raw palette drawn as one row of pixels. Detect the ramp and
/// composite the correctly decoded asset at (0,203), the rect the guest's blit
/// reports (0,203,335,276).
fn repair_setup_icon(s: &EngineState, frame: &mut [u8]) -> bool {
    if frame.len() != FRAME_BYTES {
        return false;
    }
    let white = pixel_rgb(frame, 216, 221);
    let blue = pixel_rgb(frame, 239, 221);
    if white.iter().copied().min().unwrap_or(0) < 240 || blue[2] < 200 || blue[0] > 90 {
        return false;
    }
    // Reject any page that already has real content in the logo band.
    let mut bright = 0usize;
    for y in 203..=276 {
        let row = &frame[y * FRAME_WIDTH * 3..(y + 1) * FRAME_WIDTH * 3];
        for px in row.as_chunks::<3>().0 {
            if px[0].max(px[1]).max(px[2]) > 60 {
                bright += 1;
                if bright > 200 {
                    return false;
                }
            }
        }
    }

    let icon = s.setup_icon.get_or_init(|| {
        let system = s.font_path.parent()?.parent()?; // guest/system
        let res = fs::read(system.join("image").join("setupwizard.res")).ok()?;
        const ASSET: usize = 0x4f8;
        const W: usize = 336;
        const H: usize = 74;
        if res.len() < ASSET + 4 + 1024 + W * H || res[ASSET] != 0x0a {
            return None;
        }
        let pal = &res[ASSET + 4..ASSET + 4 + 1024];
        let idx = &res[ASSET + 4 + 1024..ASSET + 4 + 1024 + W * H];
        let mut out = vec![0u8; W * H * 3];
        for i in 0..W * H {
            let k = idx[i] as usize;
            out[i * 3..i * 3 + 3].copy_from_slice(&pal[k * 4..k * 4 + 3]);
        }
        Some(out)
    });
    let Some(icon) = icon else {
        return false;
    };
    let off = 203 * FRAME_WIDTH * 3;
    frame[off..off + icon.len()].copy_from_slice(icon);
    true
}

// A damaged indexed pairing card is almost blank, with grey dither stripes
// or a band of saturated palette bytes. Only inspect the card's visible spans:
// a watchface gradient or a nearby icon has the same colour distribution.
fn noisy_qr_card(frame: &[u8], top: usize, spans: &[(usize, usize)]) -> bool {
    let (mut pixels, mut pale, mut colors, mut stripes) = (0, 0, 0, 0);
    for (dy, &(left, right)) in spans.iter().enumerate() {
        pixels += right - left + 1;
        for x in left..=right {
            let [r, g, b] = pixel_rgb(frame, x, top + dy);
            let lo = b.min(g).min(r);
            let hi = b.max(g).max(r);
            pale += usize::from(lo >= 190);
            colors += usize::from(hi > 80 && hi - lo > 30);
            stripes += usize::from((190..=250).contains(&lo) && hi - lo <= 10);
        }
    }
    // Preserve the dark modules of a real firmware QR, even during scrolling.
    pale * 10 >= pixels * 9 && (colors >= 100 || stripes >= 600)
}

// The N67 pairing card has a 206px square interior. Anchor to its visible
// edge while scrolling, including when its centre is outside the viewport.
fn card_top(first: usize, last: usize) -> Option<isize> {
    let height = last.checked_sub(first)? + 1;
    match height {
        203..=209 => Some(first as isize),
        22..=202 if first == 0 => Some(height as isize - 206),
        22..=202 if last == FRAME_HEIGHT - 1 => Some(first as isize),
        _ => None,
    }
}

/// Repair a damaged card only with this device's own firmware matrix.
fn repair_qrcode(frame: &mut [u8], bits: &[u8]) -> bool {
    if frame.len() != FRAME_BYTES {
        return false;
    }
    // Reserve a quiet zone of at least four modules on all sides.
    let Some(&modules) = bits.first() else { return false };
    let modules = modules as usize;
    let width = modules * (196 / (modules + 8));
    // Locate horizontal bands that are part of a large white card.
    let mut spans = [(0, 0); FRAME_HEIGHT];
    for (y, span) in spans.iter_mut().enumerate() {
        let mut count = 0usize;
        let mut x0 = FRAME_WIDTH;
        let mut x1 = 0usize;
        let row = &frame[(y * FRAME_WIDTH + 40) * 3..(y * FRAME_WIDTH + 296) * 3];
        for (dx, px) in row.as_chunks::<3>().0.iter().enumerate() {
            if px[0].min(px[1]).min(px[2]) >= 190 {
                let x = 40 + dx;
                count += 1;
                x0 = x0.min(x);
                x1 = x1.max(x);
            }
        }
        // Five noisy palette rows near the rounded edge may have only
        // ~100 white pixels. Keep the band contiguous through those rows.
        if count > 80 && x0 >= 63 && x1 <= 272 {
            *span = (x0, x1);
        }
    }
    let mut drew = false;
    let mut y = 0usize;
    while y < FRAME_HEIGHT {
        if spans[y].0 == 0 {
            y += 1;
            continue;
        }
        let y0 = y;
        while y < FRAME_HEIGHT && spans[y].0 != 0 {
            y += 1;
        }
        let y1 = y - 1;
        let Some(top) = card_top(y0, y1) else {
            continue;
        };
        let card = &spans[y0..=y1];
        let x0 = card.iter().map(|r| r.0).min().unwrap_or(FRAME_WIDTH);
        let x1 = card.iter().map(|r| r.1).max().unwrap_or(0);
        if x0.abs_diff(65) > 3 || x1.abs_diff(270) > 3 || !noisy_qr_card(frame, y0, card) {
            continue;
        }
        let Some(qr) = qr_pixels(bits, width) else { return false };
        // Flush any remaining pale stripes and the sparse dark palette bytes
        // (0x00/0x0f) that show up as a dotted line along the card edge. The
        // QR modules are drawn afterwards, so they are never erased here.
        for (dy, &(rx0, rx1)) in card.iter().enumerate() {
            // Only touch this row's own white span, otherwise the black
            // background outside the rounded corners would be painted white.
            for xx in rx0..=rx1 {
                fill_rgb(frame, xx, y0 + dy, [255, 255, 255]);
            }
        }
        let ox = (x0 + x1 + 1 - width) / 2;
        let oy = top + (206 - width as isize) / 2;
        for dy in 0..width {
            let yy = (oy + dy as isize) as usize;
            if !(y0..=y1).contains(&yy) {
                continue;
            }
            for dx in 0..width {
                let xx = ox + dx;
                // Never paint outside the card (rounded corners / background).
                if !(spans[yy].0..=spans[yy].1).contains(&xx) {
                    continue;
                }
                let i = (dy * width + dx) * 4;
                fill_rgb(frame, xx, yy, [qr[i], qr[i + 1], qr[i + 2]]);
            }
        }
        drew = true;
    }
    drew
}

/// Existing home-font repair, using the cached ab_glyph `FontArc`.
fn repair_home_font_cached(s: &EngineState, frame: &mut [u8]) -> bool {
    if frame.len() != FRAME_BYTES || s.font_lines.is_empty() {
        return false;
    }

    let cards = [
        pixel_rgb(frame, 200, 120),
        pixel_rgb(frame, 200, 240),
        pixel_rgb(frame, 200, 360),
    ];
    let gaps = [pixel_rgb(frame, 200, 180), pixel_rgb(frame, 200, 300)];
    if !cards
        .iter()
        .all(|p| (18..=55).contains(&p[0]) && p[0] == p[1] && p[0] == p[2])
        || gaps
            .iter()
            .any(|p| p.iter().copied().max().unwrap_or(0) > 8)
    {
        return false;
    }

    let Some(font) = s.cached_font.clone() else {
        return false;
    };

    let rows = [(64i32, 175i32), (184, 295), (304, 415)];
    let mut selected: Vec<(usize, &FontLine)> = Vec::new();
    for line in s.font_lines.values() {
        if line.chars.is_empty() {
            continue;
        }
        let center_y = (line.bbox[1] + line.bbox[3]) as f32 / 2.0;
        if let Some(card) = rows
            .iter()
            .position(|(top, bottom)| *top as f32 <= center_y && center_y <= *bottom as f32)
        {
            selected.push((card, line));
        }
    }
    let mut seen = [false; 3];
    for (card, _) in &selected {
        seen[*card] = true;
    }
    if seen != [true, true, true] {
        return false;
    }

    let scale = PxScale { x: 36.0, y: 36.0 };
    let scaled = font.as_scaled(scale);
    selected.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.oy.cmp(&b.1.oy)));

    for (card, line) in selected {
        let (card_top, card_bottom) = rows[card];
        let fill = pixel_rgb(frame, 200, ((card_top + card_bottom) / 2) as usize);
        let x0 = 8usize;
        let x1 = 190usize;
        let y0 = (card_top + 6).max(line.bbox[1] - 8).max(0) as usize;
        let y1 = (card_bottom - 6)
            .min(line.bbox[3] + 8)
            .min(FRAME_HEIGHT as i32 - 1) as usize;
        for y in y0..=y1 {
            for x in x0..=x1 {
                fill_rgb(frame, x, y, fill);
            }
        }

        let mut pen_x = line.ox as f32 + line.dx as f32;
        let baseline = (line.oy as f32 - 1.0 + line.dy as f32) + scaled.ascent();
        for cp in line.chars.values() {
            let Some(ch) = char::from_u32(*cp) else {
                continue;
            };
            let gid = font.glyph_id(ch);
            let glyph = gid.with_scale_and_position(scale, point(pen_x, baseline));
            if let Some(outline) = font.outline_glyph(glyph) {
                let bounds = outline.px_bounds();
                outline.draw(|dx, dy, coverage| {
                    let x = bounds.min.x as i32 + dx as i32;
                    let y = bounds.min.y as i32 + dy as i32;
                    if x < 0 || y < 0 || x >= FRAME_WIDTH as i32 || y >= FRAME_HEIGHT as i32 {
                        return;
                    }
                    let alpha = coverage.clamp(0.0, 1.0);
                    if alpha <= 0.0 {
                        return;
                    }
                    let x = x as usize;
                    let y = y as usize;
                    let i = (y * FRAME_WIDTH + x) * 3;
                    for channel in 0..3 {
                        let old = frame[i + channel] as f32;
                        frame[i + channel] = (old * (1.0 - alpha) + 255.0 * alpha).round() as u8;
                    }
                });
            }
            pen_x += scaled.h_advance(gid);
        }
    }
    true
}

/// Generic screen font repair for pages other than the home language cards.
/// Uses glyph metadata captured from the firmware rasteriser and redraws every
/// visible line with MiSans at its real on-screen position.
fn repair_screen_font_cached(s: &EngineState, frame: &mut [u8]) -> bool {
    if frame.len() != FRAME_BYTES || s.font_lines.is_empty() {
        return false;
    }
    let Some(font) = s.cached_font.clone() else {
        return false;
    };

    let mut lines: Vec<&FontLine> = s.font_lines.values().collect();
    lines.sort_by_key(|l| (l.oy, l.ox));
    let mut repaired = false;

    for line in lines {
        if line.chars.is_empty() {
            continue;
        }
        let bx0 = line.bbox[0].clamp(0, FRAME_WIDTH as i32 - 1);
        let by0 = line.bbox[1].clamp(0, FRAME_HEIGHT as i32 - 1);
        let bx1 = line.bbox[2].clamp(0, FRAME_WIDTH as i32 - 1);
        let by1 = line.bbox[3].clamp(0, FRAME_HEIGHT as i32 - 1);
        if bx1 <= bx0 || by1 <= by0 {
            continue;
        }
        let (x0, y0, x1, y1) = (bx0 as usize, by0 as usize, bx1 as usize, by1 as usize);

        // Only repair lines that actually have rendered ink on this frame.
        let total = (x1 - x0 + 1) * (y1 - y0 + 1);
        let mut bright = 0usize;
        for y in y0..=y1 {
            for x in x0..=x1 {
                let p = pixel_rgb(frame, x, y);
                if p[0].max(p[1]).max(p[2]) >= 80 {
                    bright += 1;
                }
            }
        }
        if bright * 200 < total {
            continue;
        }

        // Pick the dominant dark background color around/inside the line box.
        let px0 = (x0 as i32 - 3).clamp(0, FRAME_WIDTH as i32 - 1) as usize;
        let py0 = (y0 as i32 - 3).clamp(0, FRAME_HEIGHT as i32 - 1) as usize;
        let px1 = (x1 as i32 + 3).clamp(0, FRAME_WIDTH as i32 - 1) as usize;
        let py1 = (y1 as i32 + 3).clamp(0, FRAME_HEIGHT as i32 - 1) as usize;
        let mut counts: Vec<([u8; 3], usize)> = Vec::new();
        for y in py0..=py1 {
            for x in px0..=px1 {
                let p = pixel_rgb(frame, x, y);
                if p[0].max(p[1]).max(p[2]) < 120 {
                    if let Some(entry) = counts.iter_mut().find(|(c, _)| *c == p) {
                        entry.1 += 1;
                    } else {
                        counts.push((p, 1));
                    }
                }
            }
        }
        let bg = counts
            .into_iter()
            .max_by_key(|(_, n)| *n)
            .map(|(c, _)| c)
            .unwrap_or([0, 0, 0]);

        // Estimate font size from CJK advance if available, else box height.
        // `line.chars` is a BTreeMap keyed by `ox`, so keys are already sorted.
        let mut size = 0i32;
        let mut prev_ox = None;
        for (&ox, &cp) in &line.chars {
            if !(0x2e80u32..=0x9fffu32).contains(&cp) {
                continue;
            }
            if let Some(prev) = prev_ox {
                let d = ox as i32 - prev as i32;
                if d >= 8 && (size == 0 || d < size) {
                    size = d;
                }
            }
            prev_ox = Some(ox);
        }
        let size = if size == 0 {
            ((line.bbox[3] - line.bbox[1] + 1) as f32).max(10.0)
        } else {
            size as f32
        };
        let scale = PxScale { x: size, y: size };

        // Erase the whole line's damaged glyph pixels, not just the subset
        // re-rasterised on this frame. The vertical band stays within the
        // measured ink box so the button/card background is never painted
        // outside its rounded edge.
        let min_ox = line
            .chars
            .first_key_value()
            .map_or(line.ox, |(&ox, _)| ox) as i32
            + line.dx;
        let max_ox = line
            .chars
            .last_key_value()
            .map_or(line.ox, |(&ox, _)| ox) as i32
            + line.dx;
        let ex0 = (min_ox - 3).clamp(0, FRAME_WIDTH as i32 - 1) as usize;
        let ex1 = (max_ox + size as i32 + 4).clamp(ex0 as i32, FRAME_WIDTH as i32 - 1) as usize;
        let ey0 = (y0 as i32 - 3).clamp(0, FRAME_HEIGHT as i32 - 1) as usize;
        let ey1 = (y1 as i32 + 3).clamp(0, FRAME_HEIGHT as i32 - 1) as usize;
        for y in ey0..=ey1 {
            for x in ex0..=ex1 {
                fill_rgb(frame, x, y, bg);
            }
        }

        // Draw the entire line at the guest's real per-frame screen offset.
        // Guest glyph-cache hits never invoke the rasteriser hook, so only
        // keeping glyphs captured this frame would leave half the line as
        // guest noise. Shifting every cached glyph by the measured scroll
        // delta keeps all text locked to the animation.
        let ascent = font.as_scaled(scale).ascent();
        for (&ox, &cp) in line.chars.iter() {
            let Some(ch) = char::from_u32(cp) else {
                continue;
            };
            let (odx, ody) = line.offs.get(&ox).copied().unwrap_or((line.dx, line.dy));
            let gid = font.glyph_id(ch);
            let glyph = gid.with_scale_and_position(
                scale,
                point(
                    ox as f32 + odx as f32,
                    line.oy as f32 - 1.0 + ody as f32 + ascent,
                ),
            );
            if let Some(outline) = font.outline_glyph(glyph) {
                let bounds = outline.px_bounds();
                outline.draw(|dx, dy, coverage| {
                    let x = bounds.min.x as i32 + dx as i32;
                    let y = bounds.min.y as i32 + dy as i32;
                    if x < 0 || y < 0 || x >= FRAME_WIDTH as i32 || y >= FRAME_HEIGHT as i32 {
                        return;
                    }
                    let alpha = coverage.clamp(0.0, 1.0);
                    if alpha <= 0.0 {
                        return;
                    }
                    let x = x as usize;
                    let y = y as usize;
                    let i = (y * FRAME_WIDTH + x) * 3;
                    for channel in 0..3 {
                        let old = frame[i + channel] as f32;
                        frame[i + channel] = (old * (1.0 - alpha) + 255.0 * alpha).round() as u8;
                    }
                });
            }
        }
        repaired = true;
    }
    repaired
}

impl EngineState {
    fn new(init: EngineInit) -> Self {
        let EngineInit {
            ops,
            nor,
            bt,
            psram,
            ram,
            nand_image,
            data_pages,
            font_path,
            log_path,
            emit_enabled,
            firmware,
        } = init;
        let mut flash = HashMap::new();
        flash.insert(12, 16 << 9);
        let mut ps = HashMap::new();
        ps.insert(0x404, 8 << 7);
        let pointer = PointerState {
            x: 168,
            y: 240,
            pressed: false,
        };
        Self {
            ops,
            nor,
            bt,
            psram,
            ram,
            nand_image,
            data_pages,
            storage_revision: 0,
            font_path,
            log_path,
            diagnostic_files: true,
            emit_enabled,
            pc: firmware.profile.base + 17,
            booted: false,
            stopped: false,
            power: PowerState::Running,
            power_request: None,
            error: None,
            steps: 0,
            instruction_limit: std::env::var("N67_SLICE")
                .ok()
                .and_then(|s| s.parse().ok())
                .unwrap_or(0),
            saved_log_len: 0,
            last_log_write: Instant::now(),
            log_dropped: 0,
            clocks: std::array::from_fn(|_| TimerRegisters::new()),
            // P67 advances to the scheduled deadline in idle(). Charging 32
            // more ticks per read made even short IRQ handlers look overdue.
            timer_step: std::env::var("N67_TIMER_STEP")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(firmware.profile.timer_step),
            firmware,
            system_regs: [0; 4096],
            timer_ctx: [
                TimerContext {
                    state: std::ptr::null_mut(),
                    index: 0,
                },
                TimerContext {
                    state: std::ptr::null_mut(),
                    index: 1,
                },
            ],
            spi: HashMap::new(),
            packets: VecDeque::new(),
            analog: HashMap::new(),
            queue: VecDeque::new(),
            flash,
            rx: VecDeque::new(),
            ps,
            reads: 0,
            last_transfer: LastTransfer::Idle,
            nand: HashMap::new(),
            fifo: VecDeque::new(),
            controllers: [ControllerState::default(), ControllerState::default()],
            lines: VecDeque::new(),
            framebuf_base: std::env::var("N67_FB_BASE")
                .ok()
                .and_then(|v| u64::from_str_radix(v.trim().trim_start_matches("0x"), 16).ok()),
            frame_ready: false,
            atomic_swap: std::env::var("N67_ATOMIC_SWAP").as_deref() != Ok("0"),
            lcd: LcdTransfer::default(),
            committed_frame: None,
            sram_writes: 0,
            sram_last_step: 0,
            sram_min_addr: u64::MAX,
            sram_max_addr: 0,
            commits: 0,
            vsync_swap: std::env::var("N67_VSYNC_SWAP").as_deref() == Ok("1"),
            native_mode: std::env::var("N67_NATIVE").as_deref() != Ok("0"),
            native_repairs: 0,
            native_flushes: 0,
            last_fb_hash: u64::MAX,
            cached_frame: None,
            profile_copy_us: 0,
            profile_repair_us: 0,
            last_publish: Instant::now(),
            screen_frames: 0,
            publish_calls: 0,
            publish_window_start: Instant::now(),
            publish_window_frames: 0,
            publish_fps: 0.0,
            font_fallback_active: false,
            cached_font: None,
            font_load_attempted: false,
            font_lines: HashMap::new(),
            last_glyph_step: 0,
            glyph_active: None,
            clut_palette: OnceCell::new(),
            setup_icon: OnceCell::new(),
            ticks: 0,
            idle_pause: None,
            last_activity: Instant::now(),
            paired_idle: false,
            switches: 0,
            active: ActiveState::Idle,
            touch_seen: Some(pointer),
            touch_saved: None,
            setup_saved: None,
            panel_lock: false,
            ui_clock: None,
            battery_sent: None,
            setup_request: None,
            companion: companion::Bridge::default(),
            installer: install::Installer::default(),
            touch_work_pending: false,
            wake_pending: false,
            pointer,
            touch_queue: TouchQueue::default(),
            touch_position: None,
            drag_started: false,
            touch_reports: 0,
            last_reg: 0,
            tp: HashMap::new(),
            page_reads: 0,
            hci_count: 0,
            hci_history_len: 0,
            hci_unread: VecDeque::new(),
            log: Vec::new(),
            touch_debug: env_enabled("N67_TOUCH_DEBUG"),
            lvgl_indev: None,
            lvgl_target: None,
            force_indev_pending: std::env::var_os("N67_TEST_FORCE_INDEV").is_some(),
            force_release_pending: std::env::var_os("N67_TEST_FORCE_RELEASE").is_some(),
            force_click_pending: std::env::var_os("N67_TEST_FORCE_CLICK").is_some(),
            custom_time: None,
            qr_canvas: None,
            battery_custom_percent: None,
            battery_charging: false,
            battery_charge_started: Instant::now(),
            battery_cached_percent: 100,
            battery_sampled_at: Instant::now() - Duration::from_secs(1),
        }
    }

    fn projected_battery_percent(&self) -> u8 {
        let Some(percent) = self.battery_custom_percent else {
            return self.battery_cached_percent;
        };
        if !self.battery_charging {
            return percent;
        }
        simulated_charge_percent(percent, self.battery_charge_started.elapsed())
    }

    fn battery_percent(&mut self) -> u8 {
        if let Some(percent) = self.battery_custom_percent {
            let current = if self.battery_charging {
                simulated_charge_percent(percent, self.battery_charge_started.elapsed())
            } else {
                percent
            };
            if current != percent {
                self.battery_custom_percent = Some(current);
                self.battery_charge_started = Instant::now();
                if current >= 100 {
                    self.battery_charging = false;
                }
                self.state_revision();
            }
            return current;
        }
        if self.battery_sampled_at.elapsed() >= Duration::from_millis(500) {
            self.battery_cached_percent = host_battery_percent();
            self.battery_sampled_at = Instant::now();
        }
        self.battery_cached_percent
    }

    fn state_revision(&mut self) {
        self.storage_revision = self.storage_revision.wrapping_add(1);
    }

    #[inline]
    fn read_array<const N: usize>(&self, address: u64) -> Option<[u8; N]> {
        let mut bytes = [0u8; N];
        self.ops.mem_read(address, &mut bytes).ok()?;
        Some(bytes)
    }

    fn read_bytes(&self, address: u64, size: usize) -> Option<Vec<u8>> {
        let mut bytes = vec![0u8; size];
        self.ops.mem_read(address, &mut bytes).ok().map(|_| bytes)
    }

    fn write_bytes(&self, address: u64, bytes: &[u8]) -> bool {
        self.ops.mem_write(address, bytes).is_ok()
    }

    fn write_u32(&self, address: u64, value: u32) -> bool {
        self.write_bytes(address, &value.to_le_bytes())
    }

    fn read_regs(&self) -> [u32; 54] {
        let mut frame = [0u32; 54];
        for (slot, reg_id) in frame.iter_mut().zip(REGS.iter()) {
            if let Some(reg_id) = reg_id {
                *slot = self.ops.reg_read(*reg_id) as u32;
            }
        }
        frame
    }

    fn write_regs(&self, frame: &[u32; 54]) {
        for (reg_id, value) in REGS.iter().zip(frame.iter()) {
            if let Some(reg_id) = reg_id {
                let value = if *reg_id == reg::PC {
                    (*value | 1) as u64
                } else {
                    *value as u64
                };
                self.ops.reg_write(*reg_id, value);
            }
        }
    }

    fn write_reg_frame(&self, address: u64, frame: &[u32; 54]) -> bool {
        let mut bytes = [0; 54 * 4];
        for (chunk, value) in bytes.as_chunks_mut::<4>().0.iter_mut().zip(frame) {
            *chunk = value.to_le_bytes();
        }
        self.write_bytes(address, &bytes)
    }

    fn read_reg_frame(&self, address: u64) -> Option<[u32; 54]> {
        let mut bytes = [0; 54 * 4];
        self.ops.mem_read(address, &mut bytes).ok()?;
        let mut frame = [0u32; 54];
        for (slot, chunk) in frame.iter_mut().zip(bytes.as_chunks::<4>().0) {
            *slot = u32::from_le_bytes(*chunk);
        }
        Some(frame)
    }

    fn read_c_string(&self, address: u64, max_len: usize) -> Vec<u8> {
        if address == 0 {
            return Vec::new();
        }
        let Some(mut bytes) = self.read_bytes(address, max_len) else {
            return Vec::new();
        };
        if let Some(end) = bytes.iter().position(|&b| b == 0) {
            bytes.truncate(end);
        }
        bytes
    }

    fn idle_irq(&mut self) {
        self.ticks += 1;
        // With synchronous HCI the unpaired board can otherwise sleep through
        // its entire 15/20-minute pairing window in seconds of host time.
        // Only yield at guest idle, never during input, boot or a display flush.
        if !self.lcd.started {
            return;
        }
        if self.firmware.profile.board == Board::P67 {
            if self.frame_ready
                || self.pointer.pressed
                || !self.touch_queue.is_empty()
                || self.touch_work_pending
                || self.instruction_limit != 0
            {
                return;
            }
            self.idle_pause = Some(Duration::from_millis(8));
            self.ops.emu_stop();
            return;
        }
        // A paired watchface can poll thousands of times per second between
        // actual redraws. Yield at the guest's own interrupt boundary only.
        if self.companion.link != CompanionLink::Unpaired {
            if !self.paired_idle || self.lcd.upper.is_some() || self.setup_saved.is_some()
                || self.sram_writes >= ATOMIC_COMMIT_BYTES || self.power != PowerState::Running
            {
                return;
            }
            let remaining = publish_interval().saturating_sub(self.last_publish.elapsed());
            self.idle_pause = Some(remaining.min(Duration::from_millis(3)));
            self.ops.emu_stop();
            return;
        }
        if self.frame_ready || self.pointer.pressed || !self.touch_queue.is_empty()
            || self.touch_work_pending || self.instruction_limit != 0
        {
            return;
        }
        // N67 polls several times per tick.
        if self.ticks.is_multiple_of(4) {
            self.idle_pause = Some(Duration::from_millis(4));
        }
    }

    fn set_error(&mut self, message: String) {
        if self.error.is_none() {
            self.error = Some(message);
        }
        self.ops.emu_stop();
    }
}

const REGS: [Option<i32>; 54] = [
    Some(reg::SP),
    Some(reg::BASEPRI),
    Some(reg::R4),
    Some(reg::R5),
    Some(reg::R6),
    Some(reg::R7),
    Some(reg::R8),
    Some(reg::R9),
    Some(reg::R10),
    Some(reg::R11),
    None,
    Some(reg::S16),
    Some(reg::S17),
    Some(reg::S18),
    Some(reg::S19),
    Some(reg::S20),
    Some(reg::S21),
    Some(reg::S22),
    Some(reg::S23),
    Some(reg::S24),
    Some(reg::S25),
    Some(reg::S26),
    Some(reg::S27),
    Some(reg::S28),
    Some(reg::S29),
    Some(reg::S30),
    Some(reg::S31),
    None,
    Some(reg::R0),
    Some(reg::R1),
    Some(reg::R2),
    Some(reg::R3),
    Some(reg::R12),
    Some(reg::LR),
    Some(reg::PC),
    Some(reg::XPSR),
    Some(reg::S0),
    Some(reg::S1),
    Some(reg::S2),
    Some(reg::S3),
    Some(reg::S4),
    Some(reg::S5),
    Some(reg::S6),
    Some(reg::S7),
    Some(reg::S8),
    Some(reg::S9),
    Some(reg::S10),
    Some(reg::S11),
    Some(reg::S12),
    Some(reg::S13),
    Some(reg::S14),
    Some(reg::S15),
    Some(reg::FPSCR),
    None,
];

unsafe fn configure(uc: &mut Cpu, state_ptr: *mut EngineState) {
    let s = &mut *state_ptr;
    uc.map_flash(
        &[0x08000000, 0x0c000000, 0x28000000, 0x2c000000],
        &mut s.nor,
        NOR_SIZE as u64,
    );
    for alias in [0xa0000000u64, 0xc0000000] {
        uc.mem_map_ptr(
            alias,
            BT_SIZE as u64,
            s.bt.as_mut_ptr() as *mut c_void,
        );
    }
    uc.mem_map(0xd0000000, 0x1000000);
    uc.mem_map(0x07ff0000, 0x10000);
    // Only this peripheral page needs read side effects. A global memory
    // read hook also instruments every pixel read in the software renderer.
    uc.mem_map(0x40001000, 0x00fff000);
    uc.mmio_map(
        0x40000000,
        4096,
        system_read,
        state_ptr.cast(),
        system_write,
        state_ptr.cast(),
    );
    must_write_u32(uc, 0x400000c0, 1);
    must_write_u32(uc, 0x400000c4, 1);
    must_write_u32(uc, 0x400000c8, 1);
    must_write_u32(uc, 0x400000cc, 1);
    must_write_u32(uc, 0x40080024, 1);
    must_write_u32(uc, 0x40080028, 1);
    must_write_u32(uc, 0x4008002c, 1);
    must_write_u32(uc, 0x40080030, 1);

    uc.mem_unmap(0x40084000, 4096);
    uc.mmio_map(
        0x40084000,
        4096,
        timer_read,
        &mut s.timer_ctx[0] as *mut TimerContext as *mut c_void,
        timer_write,
        &mut s.timer_ctx[0] as *mut TimerContext as *mut c_void,
    );
    uc.mem_unmap(0x40003000, 4096);
    uc.mmio_map(
        0x40003000,
        4096,
        timer_read,
        &mut s.timer_ctx[1] as *mut TimerContext as *mut c_void,
        timer_write,
        &mut s.timer_ctx[1] as *mut TimerContext as *mut c_void,
    );

    uc.mem_unmap(0x40009000, 4096);
    uc.mmio_map(
        0x40009000,
        4096,
        spi_read,
        state_ptr as *mut c_void,
        spi_write,
        state_ptr as *mut c_void,
    );

    uc.mem_unmap(0x40140000, 4096);
    uc.mmio_map(
        0x40140000,
        4096,
        flash_read,
        state_ptr as *mut c_void,
        flash_write,
        state_ptr as *mut c_void,
    );
    must_write_u32(uc, 0x40168058, 0x50);

    uc.mem_unmap(0x40160000, 4096);
    uc.mmio_map(
        0x40160000,
        4096,
        ps_read,
        state_ptr as *mut c_void,
        ps_write,
        state_ptr as *mut c_void,
    );
    uc.mem_map(0x50000000, 0x01000000);
    for alias in [0x38000000u64, 0x18000000, 0x3c000000, 0x1c000000] {
        uc.mem_map_ptr(
            alias,
            PSRAM_SIZE as u64,
            s.psram.as_mut_ptr() as *mut c_void,
        );
    }
    for alias in [0x20000000u64, 0x200000] {
        uc.mem_map_ptr(
            alias,
            RAM_SIZE as u64,
            s.ram.as_mut_ptr() as *mut c_void,
        );
    }
    uc.mem_map(0xe0000000, 0x100000);
    must_write_u32(uc, 0xe000ed90, 0x1000);
    must_write_u32(uc, 0xe000ed00, 0x410f_d213);
    uc.reg_write(reg::SP, 0x2015fe60);

    let ud = state_ptr as *mut c_void;
    uc.hook_add(
        Hook::Fault(mem_fault),
        ud,
        1,
        0,
    );
    uc.hook_add(
        Hook::Interrupt(intr_hook),
        ud,
        1,
        0,
    );
    add_code(uc, floor_hook, ud, s.firmware.profile.base + 0x20);
    if s.firmware.profile.board == Board::N67 {
    add_code(uc, report_hook, ud, 0xc0e55d6);
    if s.emit_enabled {
        add_code(uc, emit_hook, ud, 0xc0e5afc);
    }
    add_code(uc, send_hook, ud, 0xc528390);
    add_code(uc, send_hook, ud, 0xc0f402e);
    }
    must_write_u32(uc, 0x40080000, 10 << 16);
    if let Ok(spec) = std::env::var("N67_TRACE_FB") {
        let mut parts = spec.split(',');
        let start = parts
            .next()
            .and_then(|v| u64::from_str_radix(v.trim().trim_start_matches("0x"), 16).ok());
        let len = parts
            .next()
            .and_then(|v| u64::from_str_radix(v.trim().trim_start_matches("0x"), 16).ok());
        if let (Some(start), Some(len)) = (start, len) {
            uc.hook_add(
                Hook::Write(trace_fb_hook),
                ud,
                start,
                start + len,
            );
        }
    }
    if std::env::var_os("N67_TEST_UI").is_some() {
        for (b, e) in [(0x2011_0a58u64, 0x2011_0a98u64), (0x2011_5a68, 0x2011_5aa8)] {
            uc.hook_add(
                Hook::Read(ringbuf_hook),
                ud,
                b,
                e,
            );
        }
        if std::env::var_os("N67_TEST_RINGW").is_some() {
            for (b, e) in [(0x2011_0a33u64, 0x2011_0a47u64), (0x2011_5a43, 0x2011_5a57)] {
                uc.hook_add(
                    Hook::Write(ringw_hook),
                    ud,
                    b,
                    e,
                );
            }
        }
    }

    uc.mem_unmap(0x40500000, 4096);
    uc.mmio_map(
        0x40500000,
        4096,
        nand_read_mmio,
        ud,
        nand_write_mmio,
        ud,
    );
    for (index, address) in [0x40007000u64, 0x40068000].into_iter().enumerate() {
        uc.mem_unmap(address, 4096);
        uc.mmio_map(
            address,
            4096,
            controller_read,
            &mut s.controllers[index] as *mut ControllerState as *mut c_void,
            controller_write,
            &mut s.controllers[index] as *mut ControllerState as *mut c_void,
        );
    }
    uc.mem_map(0x30000000, 0x10000);
    must_write(uc, 0x30000000, &vec![0xff; 0x10000]);
    power::configure(uc, ud, s.firmware.profile.board);
    if s.firmware.profile.board == Board::P67 {
        p67::configure(uc, ud, &mut s.tp);
        must_write(uc, SETUP_SUCCESS_FLAG, &[1]);
        companion::configure_p67(uc, ud);
        install::configure(uc, ud, Board::P67);
        if std::env::var("N67_TIME_BRIDGE").as_deref() != Ok("0") {
            add_code(uc, rtc_hook, ud, 0xc201fe0);
        }
        return;
    }
    add_code(uc, nsh_hook, ud, 0xc101434);
    // Voltage and the battery_state percentage are separate in this firmware.
    add_code(uc, voltage_hook, ud, 0xc0e3bb0);
    add_code(uc, temperature_hook, ud, 0xc0dd2b0);
    add_code(uc, capacity_hook, ud, 0xc0dcfb8);
    add_code(uc, capacity_hook, ud, 0xc3cbd36);
    add_code(uc, capacity_hook, ud, 0xc44cd48);
    add_code(uc, nand_read_hook, ud, 0xc51ab30);
    add_code(uc, modify_page_hook, ud, 0xc51aab0);
    add_code(uc, modify_page_hook, ud, 0xc51ac04);
    add_code(uc, zinitix_hook, ud, 0xc0dd244);
    add_code(uc, zinitix_hook, ud, 0xc0dd44c);
    add_code(uc, panel_hook, ud, 0xc521f46);
    add_code(uc, software_draw_hook, ud, 0xc269bda);
    add_code(uc, lcd_copy_hook, ud, 0xc5186c8);
    if !skip_repair() {
        add_code(uc, capture_glyph_hook, ud, 0xc24c64c);
        add_code(uc, capture_glyph_pixel_hook, ud, 0xc2614fc);
        add_code(uc, capture_glyph_end_hook, ud, 0xc24c6f4);
        uc.mem_map(MASK_BASE, 0x4000);
        add_code(uc, glyph_bitmap_hook, ud, 0xc24c794);
        uc.mem_map(ICON_BASE, ICON_BYTES);
        add_code(uc, qr_matrix_hook, ud, 0xc256182);
        add_code(uc, indexed_icon_hook, ud, 0xc24f1f4);
    }
    add_code(uc, capture_screen_hook, ud, 0xc26391c);
    add_code(uc, stop_vertical_throw, ud, 0xc23cf4e);
    if std::env::var_os("N67_TRACE_BLT").is_some() {
        add_code(uc, trace_pixcall_hook, ud, 0xc2614fc);
    } else {
        if std::env::var("N67_FAST_DMA").as_deref() != Ok("0")
            && std::env::var("N67_FAST_BLEND").as_deref() != Ok("0")
        {
            add_code(uc, fast_blend_hook, ud, 0xc24e42e);
            add_code(uc, fast_surface_hook, ud, 0xc24e3c8);
            add_code(uc, split_alpha_hook, ud, 0xc24f4fa);
        }
        if std::env::var("N67_FAST_DMA").as_deref() != Ok("0")
            && std::env::var("N67_FAST_ARGB").as_deref() != Ok("0")
        {
            add_code(uc, fast_argb_bgr_hook, ud, 0xc16c9fa);
        }
    }
    let trace_cycle = std::env::var_os("N67_TRACE_CYCLE").is_some();
    if s.atomic_swap || trace_cycle {
        track_fb_writes(uc, ud);
    }
    if std::env::var("N67_FIX_PAN").as_deref() != Ok("0") {
        add_code(uc, pan_display_hook, ud, 0xc263898);
    }
    must_write(uc, TOUCH_SENTINEL, &0x4770u16.to_le_bytes());
    add_code(uc, touch_return_hook, ud, TOUCH_SENTINEL);
    add_code(uc, setup_page_hook, ud, 0xc25c9ec);
    add_code(uc, setup_page_hook, ud, 0xc2de9ee);
    companion::configure(uc, ud);
    if s.firmware.full_support() {
        install::configure(uc, ud, Board::N67);
        if std::env::var("N67_FAST_DMA").as_deref() != Ok("0")
            && std::env::var("N67_FAST_ZOOM").as_deref() != Ok("0")
        {
            zoom::configure(uc, ud);
        }
    }
    must_write(uc, SETUP_SUCCESS_FLAG, &[1]);
    add_code(uc, finish_hook, ud, 0xc504314);
    add_code(uc, tick_hook, ud, 0xc0bb39c);
    add_code(uc, ui_clock_hook, ud, 0xc15fa9e);
    if std::env::var("N67_TIME_BRIDGE").as_deref() != Ok("0")
        || std::env::var_os("N67_TEST_RTC").is_some()
    {
        // clock_gettime: leave the scheduler's 10 kHz counter untouched.
        add_code(uc, rtc_hook, ud, 0xc0bbb10);
    }
    if std::env::var_os("N67_TEST_QMEM").is_some() {
        for (begin, end) in [
            (0x200f_79b0u64, 0x200f_7a40u64),
            (0x2011_0a00u64, 0x2011_0a80u64),
            (0x2011_5a00u64, 0x2011_5a80u64),
        ] {
            uc.hook_add(
                Hook::Read(qmem_hook),
                ud,
                begin,
                end,
            );
        }
    }
    if std::env::var_os("N67_TEST_QRECV").is_some() {
        for &address in QUEUE_PROBES {
            add_code(uc, probe_hook, ud, address);
        }
    }
    if let Ok(spec) = std::env::var("N67_TRACE_DRAW") {
        for part in spec.split(',') {
            let part = part.trim().trim_start_matches("0x");
            if let Ok(addr) = u64::from_str_radix(part, 16) {
                add_code(uc, trace_draw_hook, ud, addr);
            }
        }
    }
    if std::env::var_os("N67_TRACE_ICON").is_some() {
        add_code(uc, trace_icon_hook, ud, 0xc24e2a4);
    }
    if std::env::var_os("N67_TRACE_PIX").is_some() {
        add_code(uc, trace_pix_hook, ud, 0xc2614fc);
    }
    if std::env::var_os("N67_TRACE_BLIT").is_some() {
        add_code(uc, trace_blit_hook, ud, 0xc24f1f4);
    }
    // Optional deep-emulation experiment: CLUT substitution inside the guest's
    // software rasteriser. Off by default; the display-side repair below is
    // what actually restores the logo without perturbing guest timing.
    if std::env::var("N67_CLUT_FIX").as_deref() == Ok("1") {
        add_code(uc, clut_fix_hook, ud, 0xc24f62a);
        add_code(uc, clut_source_hook, ud, 0xc24e4e6);
        add_code(uc, clut_source_hook, ud, 0xc24e53c);
    }
    if let Ok(spec) = std::env::var("N67_TRACE_WR") {
        let parts: Vec<&str> = spec.split(',').collect();
        if parts.len() >= 5 {
            let addr =
                u64::from_str_radix(parts[0].trim().trim_start_matches("0x"), 16).unwrap_or(0);
            let len =
                u64::from_str_radix(parts[4].trim().trim_start_matches("0x"), 16).unwrap_or(0x200);
            if len > 0 {
                uc.hook_add(
                    Hook::Write(trace_memw_hook),
                    ud,
                    addr,
                    addr + len - 1,
                );
            }
        }
    }
    if std::env::var_os("N67_TEST_UI").is_some() {
        for address in ui_probes() {
            add_code(uc, probe_hook, ud, address);
        }
    }
    if let Ok(spec) = std::env::var("N67_TEST_EXTRA") {
        for part in spec.split(',') {
            let part = part.trim().trim_start_matches("0x");
            if let Ok(addr) = u64::from_str_radix(part, 16) {
                add_code(uc, probe_extra_hook, ud, addr);
            }
        }
    }
    if std::env::var_os("N67_TEST_QTRACE").is_some() {
        add_code(uc, probe_hook, ud, 0xc0e26b8); // parser entry
        add_code(uc, probe_hook, ud, 0xc0e27ce); // after zinitix read
        add_code(uc, probe_hook, ud, 0xc0e2840); // message build path
        add_code(uc, probe_hook, ud, 0xc0e28a4); // event decode (data branch)
        add_code(uc, probe_hook, ud, 0xc0e28b4); // DOWN branch
        add_code(uc, probe_hook, ud, 0xc0e28dc); // event bit1==0
        add_code(uc, probe_hook, ud, 0xc0e28ea); // event bit3 check
        add_code(uc, probe_hook, ud, 0xc0e28f0); // UP branch
        add_code(uc, probe_hook, ud, 0xc0e28d2); // common tail
        add_code(uc, probe_hook, ud, 0xc0e2934); // queue push call
        add_code(uc, probe_hook, ud, 0xc0c175a); // queue push fn
        add_code(uc, probe_hook, ud, 0xc0e2998); // touch work
        add_code(uc, probe_hook, ud, 0xc0dd44c); // zinitix read
    }
}

fn add_code(
    uc: &mut Cpu,
    callback: unsafe extern "C" fn(CpuHandle, u64, u32, *mut c_void),
    user_data: *mut c_void,
    address: u64,
) {
    static HOOK_MASK: OnceLock<u32> = OnceLock::new();
    let mask = *HOOK_MASK.get_or_init(|| {
        std::env::var("N67_HOOK_MASK")
            .ok()
            .and_then(|v| u32::from_str_radix(v.trim().trim_start_matches("0x"), 16).ok())
            .unwrap_or(0)
    });
    let skip = match address {
        0xc24c794 => mask & 1 != 0,
        0xc5186c8 => mask & 2 != 0,
        0xc269bda => mask & 4 != 0,
        0xc0bb39c => mask & 8 != 0,
        0xc26391c => mask & 16 != 0,
        _ => mask & 32 != 0,
    };
    if skip {
        return;
    }
    uc.hook_add(
        Hook::Code(callback),
        user_data,
        address,
        address,
    );
}

fn must_write(uc: &Cpu, address: u64, bytes: &[u8]) {
    if let Err(error) = uc.mem_write(address, bytes) {
        panic!("mem_write({:#x}) failed: {}", address, error);
    }
}

fn must_write_u32(uc: &Cpu, address: u64, value: u32) {
    must_write(uc, address, &value.to_le_bytes());
}

// ---- ARM execution hooks -------------------------------------------------

unsafe extern "C" fn mem_fault(
    _uc: CpuHandle,
    access: i32,
    address: u64,
    _size: u32,
    _value: i64,
    user_data: *mut c_void,
) -> bool {
    if !user_data.is_null() {
        let s = &mut *(user_data as *mut EngineState);
        s.set_error(format!("unmapped {:#x} access {}", address, access));
    }
    false
}

unsafe extern "C" fn intr_hook(_uc: CpuHandle, number: u32, user_data: *mut c_void) {
    if user_data.is_null() {
        return;
    }
    let s = &mut *(user_data as *mut EngineState);
    let op = s.ops.reg_read(reg::R0) as u32;
    let save = s.ops.reg_read(reg::R1);
    let restore = s.ops.reg_read(reg::R2);
    if number != 2 || !matches!(op, 1 | 2) {
        let pc = s.ops.reg_read(reg::PC);
        let lr = s.ops.reg_read(reg::LR);
        let bytes = s.read_bytes(pc.saturating_sub(4), 8).unwrap_or_default();
        s.set_error(format!("unhandled interrupt {number} op {op:#x} pc={pc:#x} lr={lr:#x} pc-4..pc+4={bytes:02x?}"));
        return;
    }
    if s.firmware.profile.board == Board::P67 {
        p67::switch(s, op, save, restore);
        return;
    }
    if op == 2 {
        let mut frame = s.read_regs();
        frame[10] = 0xffff_ffe9;
        let address = frame[0].wrapping_sub(216) as u64;
        if !s.write_reg_frame(address, &frame) || !s.write_u32(save, address as u32) {
            s.set_error("failed to save task context".into());
            return;
        }
    }
    let restore = if op == 2 { restore } else { save };
    let Some(frame) = s.read_reg_frame(restore) else {
        s.set_error(format!("failed to restore task context at {:#x}", restore));
        return;
    };
    s.switches += 1;
    s.write_regs(&frame);
}

unsafe extern "C" fn floor_hook(_uc: CpuHandle, _address: u64, _size: u32, user_data: *mut c_void) {
    if !user_data.is_null() {
        (&mut *(user_data as *mut EngineState))
            .ops
            .reg_write(reg::R0, 0x20000000);
    }
}

unsafe extern "C" fn report_hook(_uc: CpuHandle, _address: u64, _size: u32, user_data: *mut c_void) {
    if user_data.is_null() {
        return;
    }
    let s = &mut *(user_data as *mut EngineState);
    let r0 = s.ops.reg_read(reg::R0);
    let r1 = s.ops.reg_read(reg::R1);
    let r2 = s.ops.reg_read(reg::R2);
    let source = s.read_c_string(r0, 128);
    let detail = s.read_c_string(r2, 128);
    let message = format!(
        "ASSERT {} {} {} LR {:#x}",
        String::from_utf8_lossy(&source),
        r1,
        String::from_utf8_lossy(&detail),
        s.ops.reg_read(reg::LR)
    );
    s.set_error(message);
}

unsafe extern "C" fn emit_hook(_uc: CpuHandle, _address: u64, _size: u32, user_data: *mut c_void) {
    if user_data.is_null() {
        return;
    }
    let s = &mut *(user_data as *mut EngineState);
    let pointer = s.ops.reg_read(reg::R1);
    if let Some([byte]) = s.read_array::<1>(pointer) {
        s.log.push(byte);
        if s.log.len() >= LOG_CAP {
            // Ring behaviour: drop the oldest quarter so the newest output
            // (the part diagnostics read) always survives.
            let cut = LOG_CAP / 4;
            s.log.drain(..cut);
            s.log_dropped += cut;
        }
    }
}

unsafe extern "C" fn system_read(_: CpuHandle, offset: u64, size: u32, data: *mut c_void) -> u64 {
    let regs = &mut (*(data as *mut EngineState)).system_regs;
    if offset == 0xa0 {
        regs[0xa0] &= !8; // Bluetooth wake request acknowledged on read.
    }
    let mut bytes = [0; 8];
    let start = offset as usize;
    let end = start + size as usize;
    if let (Some(src), Some(dst)) = (regs.get(start..end), bytes.get_mut(..size as usize)) {
        dst.copy_from_slice(src);
    }
    u64::from_le_bytes(bytes)
}

unsafe extern "C" fn system_write(
    _: CpuHandle,
    offset: u64,
    size: u32,
    value: u64,
    data: *mut c_void,
) {
    let regs = &mut (*(data as *mut EngineState)).system_regs;
    let start = offset as usize;
    let end = start + size as usize;
    if let (Some(dst), Some(src)) = (
        regs.get_mut(start..end),
        value.to_le_bytes().get(..size as usize),
    ) {
        dst.copy_from_slice(src);
    }
}

// The serial driver waits on its own TX semaphore after bootstrap. Model a
// synchronous controller: signal TX done once, then acknowledge the sleep
// setup requested by HCI Reset. Leave the rest of the semaphore untouched.
fn complete_serial_tx(s: &EngineState, p67: bool) -> bool {
    let (port, tx, sleep) = if p67 { (0x200e_e804, 0x24, 0x30) } else { (0x200b_02e4, 0x20, 0x2c) };
    if s.ops.reg_read(reg::R4) != port || !s.write_bytes(port + tx, &1u16.to_le_bytes()) {
        return false;
    }
    match s.read_array::<2>(port + sleep) {
        Some([1, 0]) => s.write_bytes(port + sleep + 1, &[1]),
        Some(_) => true,
        None => false,
    }
}

unsafe extern "C" fn send_hook(_uc: CpuHandle, address: u64, _size: u32, user_data: *mut c_void) {
    if user_data.is_null() {
        return;
    }
    let s = &mut *(user_data as *mut EngineState);
    s.hci_count += 1;
    let pointer = s.ops.reg_read(reg::R2);
    // This is a vendor-private BES transport payload, not a decoded standard
    // HCI packet. Preserve normal frames in full and bound pathological reads.
    let length = s.ops.reg_read(reg::R3).min(HCI_CAPTURE_LIMIT as u64) as usize;
    if let Some(bytes) = s.read_bytes(pointer, length) {
        s.last_transfer = LastTransfer::Hci(bytes.clone());
        // Only the unread queue is consumed. Keep the bounded diagnostic
        // count without retaining a second copy of every payload.
        s.hci_history_len = (s.hci_history_len + 1).min(HCI_HISTORY_LIMIT);
        s.hci_unread.push_back((s.hci_count, pointer, bytes));
        if s.hci_unread.len() > HCI_HISTORY_LIMIT {
            s.hci_unread.pop_front();
        }
    }
    let p67 = s.firmware.profile.board == Board::P67;
    let lr = s.ops.reg_read(reg::LR);
    // N67 hooks the BL instruction; P67 hooks the shared transmit function.
    // Keep the controller bootstrap callbacks separate from the serial port.
    if address == 0xc0f402e || (p67 && lr == 0xc19eceb) {
        if !complete_serial_tx(s, p67) {
            s.set_error("Unexpected Bluetooth serial port state".into());
            return;
        }
        s.ops.reg_write(reg::R0, 0);
        s.ops.reg_write(reg::PC, if p67 { lr } else { (address + 4) | 1 });
        return;
    }
    if p67 {
        s.write_u32(0x200c9674, 1);
        s.ops.reg_write(reg::R0, 0);
        s.ops.reg_write(reg::PC, s.ops.reg_read(reg::LR));
        return;
    }
    let result_pointer = s.ops.reg_read(reg::R4);
    let _ = s.write_bytes(result_pointer, &[1]);
}

unsafe extern "C" fn nsh_hook(_uc: CpuHandle, _address: u64, _size: u32, user_data: *mut c_void) {
    if user_data.is_null() {
        return;
    }
    let s = &mut *(user_data as *mut EngineState);
    let pointer = s.ops.reg_read(reg::R1);
    let line = s.read_c_string(pointer, 90);
    s.lines.push_back(line);
    if s.lines.len() > 64 {
        s.lines.pop_front();
    }
}

fn realtime_spec(custom: Option<(i64, Instant)>) -> [u8; 12] {
    let (base, elapsed) = match custom {
        Some((seconds, anchor)) => (seconds, anchor.elapsed()),
        None => (0, SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default()),
    };
    let mut spec = [0; 12];
    spec[..8].copy_from_slice(&base.saturating_add(elapsed.as_secs() as i64).to_le_bytes());
    spec[8..].copy_from_slice(&elapsed.subsec_nanos().to_le_bytes());
    spec
}

#[cfg(windows)]
#[repr(C)]
struct SystemPowerStatus {
    ac_line_status: u8,
    battery_flag: u8,
    battery_life_percent: u8,
    reserved: u8,
    battery_life_time: u32,
    battery_full_life_time: u32,
}

#[cfg(windows)]
#[link(name = "kernel32")]
extern "system" {
    fn GetSystemPowerStatus(status: *mut SystemPowerStatus) -> i32;
}

#[cfg(windows)]
fn host_battery_percent() -> u8 {
    let mut status = SystemPowerStatus {
        ac_line_status: 0,
        battery_flag: 0,
        battery_life_percent: 255,
        reserved: 0,
        battery_life_time: 0,
        battery_full_life_time: 0,
    };
    let ok = unsafe { GetSystemPowerStatus(&mut status) } != 0;
    if ok && status.battery_life_percent <= 100 {
        status.battery_life_percent
    } else {
        100
    }
}

#[cfg(not(windows))]
fn host_battery_percent() -> u8 {
    100
}

unsafe extern "C" fn voltage_hook(
    _uc: CpuHandle,
    _address: u64,
    _size: u32,
    user_data: *mut c_void,
) {
    if user_data.is_null() {
        return;
    }
    let s = &mut *(user_data as *mut EngineState);
    // Avoid the bootloader's physical undervoltage cutoff for simulated low levels.
    let voltage = battery_voltage_uv(s.battery_percent()).max(3_650_000);
    s.ops.reg_write(reg::R0, voltage);
    let lr = s.ops.reg_read(reg::LR);
    s.ops.reg_write(reg::PC, lr);
}

fn battery_voltage_uv(percent: u8) -> u64 {
    3_300_000 + u64::from(percent.min(100)) * 900_000 / 100
}

const CHARGE_STEP_SECONDS: u64 = 5;

fn simulated_charge_percent(percent: u8, elapsed: Duration) -> u8 {
    let steps = elapsed.as_secs() / CHARGE_STEP_SECONDS;
    percent.saturating_add(steps.min(u64::from(100 - percent)) as u8)
}

// N67's board thermistors have no analog input in the emulator. Feed the two
// conversions in get_temperature_finally, leaving its calibration and thermal
// policy intact. The skin reading is corrected by -1 °C in the firmware.
const TEMPERATURE_C: i32 = 25;

unsafe extern "C" fn temperature_hook(_: CpuHandle, _: u64, _: u32, data: *mut c_void) {
    let Some(s) = data.cast::<EngineState>().as_mut() else { return };
    let lr = s.ops.reg_read(reg::LR);
    let celsius = match lr {
        0xc301373 => TEMPERATURE_C + 1,
        0xc301387 => TEMPERATURE_C,
        _ => return,
    };
    s.ops.reg_write(reg::S0, (celsius as f32).to_bits().into());
    s.ops.reg_write(reg::PC, lr);
}

// The gauge and healthd are optional at runtime. Keep their original reads
// consistent with the value published by the simulator when they are present.
unsafe extern "C" fn capacity_hook(_: CpuHandle, address: u64, _: u32, data: *mut c_void) {
    let s = &mut *(data as *mut EngineState);
    if address == 0xc44cd48 {
        // The low-battery reminder requests physical power-off at 0%. Let
        // simulated empty batteries remain visible and adjustable instead.
        let resume = s.ops.reg_read(reg::LR);
        if s.battery_sent == Some(0) && matches!(resume, 0xc309e01 | 0xc30a039) {
            s.ops.reg_write(reg::R0, 0);
            s.ops.reg_write(reg::PC, resume);
        }
        return;
    }
    let level = u32::from(s.battery_percent());
    if address == 0xc0dcfb8 {
        s.write_u32(0x2009_86a4, level);
    } else if s.ops.reg_read(reg::R0) == BATTERY_TOPIC {
        let message = s.ops.reg_read(reg::R1);
        s.write_u32(message + 16, level);
        s.write_u32(message + 20, TEMPERATURE_C as u32);
    }
}

const BATTERY_TOPIC: u64 = 0x2c63_f57c;
const BATTERY_MESSAGE: u64 = 0x3000_ff80;
const PANEL_TAG: u64 = 0x3000_ffc0;

fn battery_message(percent: u8, charging: bool) -> [u8; 32] {
    let mut msg = [0; 32];
    msg[8] = u8::from(charging);
    msg[12] = 1;
    msg[16] = percent.min(100);
    // battery_power_reflush compares this directly with 57 and -17 °C.
    msg[20..24].copy_from_slice(&TEMPERATURE_C.to_le_bytes());
    msg
}

unsafe extern "C" fn nand_read_hook(
    _uc: CpuHandle,
    _address: u64,
    _size: u32,
    user_data: *mut c_void,
) {
    if user_data.is_null() {
        return;
    }
    let s = &mut *(user_data as *mut EngineState);
    let block = s.ops.reg_read(reg::R1);
    let page = s.ops.reg_read(reg::R2);
    let column = s.ops.reg_read(reg::R3);
    let sp = s.ops.reg_read(reg::SP);
    let mut args = [0; 8];
    if s.ops.mem_read(sp, &mut args).is_err() {
        s.set_error("NAND read: failed to read stack arguments".into());
        return;
    }
    let pointer = u32::from_le_bytes(args[0..4].try_into().unwrap()) as u64;
    let size = u32::from_le_bytes(args[4..8].try_into().unwrap()) as usize;
    let offset = (block * 64 + page) * PAGE as u64 + column;
    let mut output = [0; PAGE];
    for done in (0..size).step_by(PAGE) {
        let chunk = &mut output[..(size - done).min(PAGE)];
        if let Err(error) = read_nand(&mut s.nand_image, &s.data_pages, offset + done as u64, chunk) {
            s.set_error(format!("NAND read: {error}"));
            return;
        }
        if !s.write_bytes(pointer + done as u64, chunk) {
            s.set_error("NAND read: failed to write destination".into());
            return;
        }
    }
    s.ops.reg_write(reg::R0, 0);
    let lr = s.ops.reg_read(reg::LR);
    s.ops.reg_write(reg::PC, lr);
}

unsafe extern "C" fn modify_page_hook(
    _uc: CpuHandle,
    address: u64,
    _size: u32,
    user_data: *mut c_void,
) {
    if user_data.is_null() {
        return;
    }
    let s = &mut *(user_data as *mut EngineState);
    let block = s.ops.reg_read(reg::R1);
    let mut status = 0u64;
    if !s.firmware.profile.blocks.contains(&block) {
        status = 1;
    } else if address == 0xc51aab0 || address == p67::PROGRAM {
        let page = s.ops.reg_read(reg::R2);
        let pointer = s.ops.reg_read(reg::R3);
        if page >= 64 {
            status = 1;
        } else if let Some(data) = s.read_bytes(pointer, PAGE) {
            s.data_pages.insert(block * 64 + page, data.into());
            s.storage_revision += 1;
        } else {
            status = 1;
        }
    } else {
        erase_nand_overlays(&mut s.data_pages, block);
        s.storage_revision += 1;
    }
    s.ops.reg_write(reg::R0, status);
    let lr = s.ops.reg_read(reg::LR);
    s.ops.reg_write(reg::PC, lr);
}

unsafe extern "C" fn zinitix_hook(_uc: CpuHandle, address: u64, _size: u32, user_data: *mut c_void) {
    if user_data.is_null() {
        return;
    }
    let s = &mut *(user_data as *mut EngineState);
    let count = s.ops.reg_read(reg::R2) as usize;
    zinitix_transfer(s, address == 0xc0dd244, s.ops.reg_read(reg::R1), count);
}

fn zinitix_transfer(s: &mut EngineState, write: bool, pointer: u64, count: usize) {
    // Most touch controller I2C transfers are 2 or 10 bytes (<= 258 bytes).
    // Keep them on the stack instead of heap-allocating on every poll.
    const STACK_MAX: usize = 258;
    if write {
        let mut stack_buf = [0u8; STACK_MAX];
        let mut heap_buf = Vec::new();
        let bytes: Option<&[u8]> = if count <= STACK_MAX {
            s.ops
                .mem_read(pointer, &mut stack_buf[..count])
                .ok()
                .map(|()| &stack_buf[..count])
        } else {
            heap_buf.resize(count, 0);
            s.ops
                .mem_read(pointer, &mut heap_buf)
                .ok()
                .map(|()| heap_buf.as_slice())
        };
        if let Some(bytes) = bytes {
            if bytes.len() >= 2 {
                let written_reg = u16::from_le_bytes([bytes[0], bytes[1]]) as u64;
                if s.touch_debug {
                    let hex = bytes
                        .iter()
                        .map(|b| format!("{b:02x}"))
                        .collect::<Vec<String>>()
                        .join(" ");
                    eprintln!(
                        "[zinitix] W reg={:#06x} n={} bytes={}",
                        written_reg, count, hex
                    );
                }
                s.last_reg = written_reg;
                if count > 2 {
                    s.tp.insert(s.last_reg, bytes[2..].to_vec());
                }
            }
        }
    } else {
        let mut stack_buf = [1u8; STACK_MAX];
        let mut heap_buf = Vec::new();
        let payload: &mut [u8] = if count <= STACK_MAX {
            let buf = &mut stack_buf[..count];
            if let Some(saved) = s.tp.get(&s.last_reg) {
                let copy = saved.len().min(count);
                buf[..copy].copy_from_slice(&saved[..copy]);
            }
            buf
        } else {
            heap_buf.resize(count, 1);
            if let Some(saved) = s.tp.get(&s.last_reg) {
                let copy = saved.len().min(count);
                heap_buf[..copy].copy_from_slice(&saved[..copy]);
            }
            heap_buf.as_mut_slice()
        };
        if s.last_reg == 0x126 && count == 2 && !s.touch_queue.is_empty() {
            // In gesture mode the controller reports wake first. Keep the actual
            // tap queued until the driver switches back to coordinate reports.
            payload.copy_from_slice(&1u16.to_le_bytes());
            s.wake_pending = true;
        }
        if s.last_reg == 0x80 && count == 10 {
            if s.drag_started {
                s.touch_queue.sample_drag(s.touch_position);
            }
            if let Some(report) = s.touch_queue.front() {
                payload.copy_from_slice(&touch_payload(report));
            }
            if s.write_bytes(pointer, payload) {
                if let Some(report) = s.touch_queue.pop_front() {
                    s.touch_reports += 1;
                    s.touch_work_pending = false;
                    s.drag_started = report.event == 0x04;
                    s.touch_position = matches!(report.event, 0x02 | 0x04)
                        .then_some((report.x, report.y));
                    if s.touch_debug {
                        eprintln!(
                            "[zinitix] R reg=0x80 n=10 inject event={:#04x} x={} y={} frame={} pending={}",
                            report.event, report.x, report.y, s.screen_frames, s.touch_queue.reports.len()
                        );
                    }
                }
            } else if s.touch_debug {
                eprintln!("[zinitix] R reg=0x80 n=10 payload write failed");
            }
            if s.touch_queue.is_empty() && s.touch_debug {
                let hex = payload
                    .iter()
                    .map(|b| format!("{b:02x}"))
                    .collect::<Vec<String>>()
                    .join(" ");
                eprintln!("[zinitix] R reg=0x80 n=10 idle payload={}", hex);
            }
        } else {
            let _ = s.write_bytes(pointer, payload);
        }
    }
    s.ops.reg_write(reg::R0, 0);
    let lr = s.ops.reg_read(reg::LR);
    s.ops.reg_write(reg::PC, lr);
}

unsafe extern "C" fn panel_hook(_uc: CpuHandle, _address: u64, _size: u32, user_data: *mut c_void) {
    if user_data.is_null() {
        return;
    }
    let s = &*(user_data as *mut EngineState);
    let pointer = s.ops.reg_read(reg::R3);
    if s.ops.reg_read(reg::R4) == 4 {
        let _ = s.write_u32(pointer + 4, 0xb05);
    }
}

unsafe extern "C" fn software_draw_hook(
    _uc: CpuHandle,
    _address: u64,
    _size: u32,
    user_data: *mut c_void,
) {
    if user_data.is_null() {
        return;
    }
    let s = &*(user_data as *mut EngineState);
    let context = s.ops.reg_read(reg::R4);
    let Some(table_bytes) = s.read_array::<60>(0xc247064) else {
        return;
    };
    let offsets = [
        20u64, 16, 48, 32, 24, 36, 40, 44, 52, 56, 60, 64, 68, 72, 84,
    ];
    for (offset, chunk) in offsets.iter().zip(table_bytes.as_chunks::<4>().0) {
        let value = u32::from_le_bytes(*chunk);
        let _ = s.write_u32(context + *offset, value);
    }
    let _ = s.write_u32(context + 76, 44);
}

unsafe extern "C" fn lcd_copy_hook(
    _uc: CpuHandle,
    _address: u64,
    _size: u32,
    user_data: *mut c_void,
) {
    if user_data.is_null() {
        return;
    }
    let s = &mut *(user_data as *mut EngineState);
    if s.ops.reg_read(reg::LR) != 0xc263a67 {
        return;
    }
    let destination = s.ops.reg_read(reg::R0);
    let source = s.ops.reg_read(reg::R1);
    let size = s.ops.reg_read(reg::R2) as usize;
    let callback = s.ops.reg_read(reg::R3);
    if trace_dma() {
        eprintln!(
            "[dma] step={} dst={destination:#x} src={source:#x} size={size:#x} cb={callback:#x}",
            s.steps
        );
    }
    // A full-frame LCD copy is a stronger refresh signal than the optional
    // firmware screenshot hook. Track its destination for live publishing.
    if !s.vsync_swap && size == FRAME_BYTES && framebuffer_range_valid(destination) {
        s.framebuf_base = Some(destination);
        s.frame_ready = true;
    }
    // The half-frame commit passes r0 = 0 (the panel/DMA target handle, not a
    // memory address) and r1 = one half of the SRAM framebuffer. On real
    // hardware a DMA worker copies that half into the PSRAM display buffers;
    // without it the guest's snapshot/scroll layers keep reading stale pixel
    // data and show garbled stripes while scrolling.
    // Fast path when `source` lies directly inside SRAM (all normal half-frame
    // and full-frame flushes): mirror into PSRAM and assemble the atomic frame
    // without allocating a temporary half-frame Vec or reallocating on the lower half.
    if let Some(ram_off) = source
        .checked_sub(0x2000_0000)
        .and_then(|off| usize::try_from(off).ok())
        .filter(|&off| off.checked_add(size).is_some_and(|end| end <= s.ram.len()))
    {
        if destination != 0 {
            let _ = s.write_bytes(destination, &s.ram[ram_off..ram_off + size]);
        } else if size == FRAME_BYTES / 2 {
            if let Some(off) = lcd_half_offset(source) {
                let off = off as usize;
                for base in [BOOT_DISPLAY_BASE, BOOT_DISPLAY_BASE + FRAME_BYTES as u64] {
                    if let Some(psram_off) = framebuffer_psram_offset(base) {
                        s.psram[psram_off + off..psram_off + off + size]
                            .copy_from_slice(&s.ram[ram_off..ram_off + size]);
                    }
                }
                s.frame_ready = true;
            }
        }
        if s.atomic_swap {
            if let Some(frame) = s.lcd.accept_slice(destination, source, &s.ram[ram_off..ram_off + size]) {
                atomic_commit(s, frame);
            }
        }
    } else if let Some(bytes) = s.read_bytes(source, size) {
        if destination != 0 {
            let _ = s.write_bytes(destination, &bytes);
        } else if size == FRAME_BYTES / 2 {
            if let Some(off) = lcd_half_offset(source) {
                for base in [BOOT_DISPLAY_BASE, BOOT_DISPLAY_BASE + FRAME_BYTES as u64] {
                    let _ = s.write_bytes(base + off, &bytes);
                }
                s.frame_ready = true;
            }
        }
        if s.atomic_swap {
            if let Some(frame) = s.lcd.accept(destination, source, bytes) {
                atomic_commit(s, frame);
            }
        }
    }
    // The real 0xc5186c8 queues the frame to the display/DMA worker
    // (0xc522974), whose completion path (0xc523cac) returns a frame token on
    // the wait semaphore referenced by [0x200aee58]. The hook performs the
    // pixel copy synchronously, so emulate that completion token. Otherwise
    // the next 0x26391c display wait (0xc5230e0 -> 0xc0bcaf0) blocks forever
    // after the initial token is consumed, stalling the UI task.
    if let Some(ptr_bytes) = s.read_array::<4>(0x200a_ee58) {
        let sem = u32::from_le_bytes(ptr_bytes) as u64;
        if sem != 0 {
            if let Some(count_bytes) = s.read_array::<2>(sem) {
                let count = i16::from_le_bytes(count_bytes);
                if count <= 0 {
                    let _ = s.write_bytes(sem, &1i16.to_le_bytes());
                }
            }
        }
    }
    s.ops.reg_write(reg::R0, 0);
    s.ops.reg_write(reg::PC, callback);
}

// The N67 cache prepends a surface descriptor. LVGL expects a raw BGRA
// pointer for direct colour and expanded BGRA pixels for indexed images.
const ICON_BASE: u64 = 0x3002_0000;
const ICON_MAX_W: usize = FRAME_WIDTH;
const ICON_MAX_H: usize = FRAME_HEIGHT;
const ICON_BYTES: u64 = ((ICON_MAX_W * ICON_MAX_H * 4 + 0xfff) & !0xfff) as u64;

// The LVGL encoder has completed masking here. Its matrix is LSB first,
// before the canvas writer mixes packed rows and aligned surface strides.
unsafe extern "C" fn qr_matrix_hook(_: CpuHandle, _: u64, _: u32, data: *mut c_void) {
    let Some(s) = (data as *mut EngineState).as_mut() else { return };
    s.qr_canvas = None;
    let word = |a| s.read_array::<4>(a).map(|b| u32::from_le_bytes(b) as u64);
    let Some(obj) = word(s.ops.reg_read(reg::R7) + 0x1c) else { return };
    if word(obj + 0x44).is_none() { return; }
    let matrix = s.ops.reg_read(reg::R11);
    let n = s.ops.reg_read(reg::R0) as usize;
    if !(21..=177).contains(&n) || n % 4 != 1 { return; }
    if let Some(bits) = s.read_bytes(matrix, 1 + (n*n).div_ceil(8)) {
        if bits[0] as usize == n {
            s.qr_canvas = Some(bits);
        }
    }
}

fn qr_pixels(bits: &[u8], width: usize) -> Option<Vec<u8>> {
    let n = *bits.first()? as usize;
    if !(21..=177).contains(&n) || n % 4 != 1 || !(n..=ICON_MAX_W).contains(&width)
        || bits.len() != 1 + (n*n).div_ceil(8) { return None; }
    let scale = width / n;
    let margin = (width - scale * n) / 2;
    let mut pixels = vec![255; width * width * 4];
    for i in 0..n*n {
        if bits[1 + i / 8] & (1 << (i % 8)) == 0 { continue; }
        let x = margin + i % n * scale;
        let y = margin + i / n * scale;
        for row in y..y + scale {
            for col in x..x + scale {
                let offset = (row * width + col) * 4;
                pixels[offset..offset+3].fill(0);
            }
        }
    }
    Some(pixels)
}

unsafe extern "C" fn indexed_icon_hook(_: CpuHandle, _: u64, _: u32, data: *mut c_void) {
    let Some(s) = (data as *mut EngineState).as_mut() else {
        return;
    };
    let mut format = [0];
    if s.ops
        .mem_read(s.ops.reg_read(reg::SP), &mut format)
        .is_err()
        || !matches!(format[0], 4 | 5 | 7 | 10)
    {
        return;
    }
    let src = s.ops.reg_read(reg::R3);
    let Some(desc) = s.read_array::<32>(src) else {
        return;
    };
    let word = |i: usize| u32::from_le_bytes(desc[i..i + 4].try_into().unwrap()) as usize;
    if word(0) != 0x7615600d || word(24) as u64 != src + 192 || word(28) != word(24) {
        return;
    }
    let Some(rect) = s.read_array::<8>(s.ops.reg_read(reg::R2)) else {
        return;
    };
    let coord = |i: usize| i16::from_le_bytes([rect[i], rect[i + 1]]) as i32;
    let w = (coord(4) - coord(0) + 1) as usize;
    let h = (coord(6) - coord(2) + 1) as usize;
    let stride = word(12);
    let ptr = word(24) as u64;
    if format[0] == 7 {
        if w == h && word(8) == h && stride * 8 == word(4) && w <= word(4) {
            if let Some(bits) = &s.qr_canvas {
                static QR_TRACE: OnceLock<bool> = OnceLock::new();
                if *QR_TRACE.get_or_init(|| env_enabled("N67_QR_TRACE")) {
                    eprintln!("QR canvas src {src:x} ptr {ptr:x} w {w} n {}", bits[0]);
                }
                // The QR encoder buffer and the LVGL image descriptor are
                // separate allocations. Match the 1bpp square dimensions;
                // pointer equality would reject the valid QR image.
                if let Some(pixels) = qr_pixels(bits, w) {
                    if s.write_bytes(ICON_BASE, &pixels) { s.ops.reg_write(reg::R3, ICON_BASE); }
                }
            }
        }
        return;
    }
    if matches!(format[0], 4 | 5) {
        // N67 watch-face snapshots declare BGR888 but the software renderer
        // stores opaque BGRA rows at the aligned surface width.
        let Some(pitch) = snapshot_pitch(format[0], word(16), word(4), stride, w) else {
            return;
        };
        if word(8) != h || !(1..=ICON_MAX_H).contains(&h) {
            return;
        }
        if pitch == w {
            s.ops.reg_write(reg::R3, ptr);
        } else if let Some(mut pixels) = s.read_bytes(ptr, pitch * h * 4) {
            if compact_snapshot(&mut pixels, w, pitch) && s.write_bytes(ICON_BASE, &pixels) {
                s.ops.reg_write(reg::R3, ICON_BASE);
            }
        }
        return;
    }
    if word(16) != 0x670000
        || !(1..=ICON_MAX_W).contains(&w)
        || !(1..=ICON_MAX_H).contains(&h)
        || !(w..=ICON_MAX_W).contains(&stride)
        || word(8) != h
        || word(4) != stride
    {
        return;
    }
    // N67 linear surfaces store padded rows followed by 256 BGRA entries.
    let Some(surface) = s.read_bytes(ptr, stride * h + 1024) else {
        return;
    };
    let (indices, palette) = surface.split_at(stride * h);
    if let Some(pixels) = expand_indexed_icon(indices, palette, w, h, stride) {
        if s.write_bytes(ICON_BASE, &pixels) {
            s.ops.reg_write(reg::R3, ICON_BASE);
        }
    }
}

fn snapshot_pitch(fmt: u8, tag: usize, stored: usize, stride: usize, width: usize) -> Option<usize> {
    if width == 0 || !(width..=ICON_MAX_W).contains(&stored) {
        return None;
    }
    match (fmt, tag) {
        (4, 0x770000) if stride == stored * 3 => Some(stored),
        (5, 0x10000) if stride.is_multiple_of(4) && (stored..=ICON_MAX_W).contains(&(stride / 4)) => {
            Some(stride / 4)
        }
        _ => None,
    }
}

fn compact_snapshot(pixels: &mut Vec<u8>, width: usize, pitch: usize) -> bool {
    if width == 0
        || !(width..=ICON_MAX_W).contains(&pitch)
        || pixels.is_empty()
        || !pixels.len().is_multiple_of(pitch * 4)
    {
        return false;
    }
    let height = pixels.len() / (pitch * 4);
    for y in 1..height {
        let start = y * pitch * 4;
        pixels.copy_within(start..start + width * 4, y * width * 4);
    }
    pixels.truncate(width * height * 4);
    true
}

fn expand_indexed_icon(
    indices: &[u8],
    palette: &[u8],
    width: usize,
    height: usize,
    stride: usize,
) -> Option<Vec<u8>> {
    if !(1..=ICON_MAX_W).contains(&width)
        || !(1..=ICON_MAX_H).contains(&height)
        || !(width..=ICON_MAX_W).contains(&stride)
        || indices.len() != stride * height
        || palette.len() != 1024
    {
        return None;
    }
    // The cached palette is premultiplied; LVGL applies alpha while blending.
    let mut colors = [[0u8; 4]; 256];
    for (color, entry) in colors.iter_mut().zip(palette.as_chunks::<4>().0) {
        if let Some(alpha) = NonZeroU16::new(u16::from(entry[3])) {
            let a = alpha.get();
            color[3] = entry[3];
            for c in 0..3 {
                color[c] = ((u16::from(entry[c]) * 255 + a / 2) / alpha).min(255) as u8;
            }
        }
    }
    let mut pixels = Vec::with_capacity(width * height * 4);
    for row in indices.chunks_exact(stride) {
        for &index in &row[..width] {
            pixels.extend_from_slice(&colors[usize::from(index)]);
        }
    }
    Some(pixels)
}

const MASK_BASE: u64 = 0x3001_0000;
unsafe extern "C" fn glyph_bitmap_hook(_: CpuHandle, _: u64, _: u32, data: *mut c_void) {
    let Some(s) = (data as *mut EngineState).as_mut() else {
        return;
    };
    let Some(ch) = char::from_u32(s.ops.reg_read(reg::R5) as u32) else {
        return;
    };
    let desc = s.ops.reg_read(reg::R7) + 0x48;
    let mut d = [0u8; 15];
    if s.ops.mem_read(desc, &mut d).is_err() {
        return;
    }
    let w = u16::from_le_bytes([d[6], d[7]]) as usize;
    let h = u16::from_le_bytes([d[8], d[9]]) as usize;
    if !(1..=128).contains(&w) || !(1..=128).contains(&h) || !matches!(d[14] & 15, 1 | 2 | 4 | 8) {
        return;
    }
    load_cached_font(s);
    let Some(font) = s.cached_font.as_ref() else {
        return;
    };
    let Some(mask) = crate::font::glyph_mask(font, ch, w, h) else {
        return;
    };
    if s.write_bytes(MASK_BASE, &mask) && s.write_bytes(desc + 14, &[(d[14] & 0xf0) | 8]) {
        s.ops.reg_write(reg::R0, MASK_BASE);
        s.font_fallback_active = true;
    }
}

// Glyph capture: the firmware enters the glyph rasteriser with the glyph
// origin (R2 -> i16 x,y) and codepoint (R3) at 0xc24c64c, calls the pixel
// callback once per covered pixel, and exits at 0xc24c6f4. Recording the
// measured ink box lets the display repair redraw each text line with MiSans
// and follow scroll animations without tearing.
unsafe extern "C" fn capture_glyph_hook(
    _uc: CpuHandle,
    _address: u64,
    _size: u32,
    user_data: *mut c_void,
) {
    if user_data.is_null() {
        return;
    }
    let s = &mut *(user_data as *mut EngineState);
    let position = s.ops.reg_read(reg::R2);
    let codepoint = s.ops.reg_read(reg::R3) as u32;
    let Some(bytes) = s.read_array::<4>(position) else {
        return;
    };
    let ox = i16::from_le_bytes([bytes[0], bytes[1]]);
    let oy = i16::from_le_bytes([bytes[2], bytes[3]]);
    s.glyph_active = Some(GlyphCapture {
        codepoint,
        ox,
        oy,
        context: s.ops.reg_read(reg::R0),
        x0: FRAME_WIDTH as i32,
        y0: FRAME_HEIGHT as i32,
        x1: -1,
        y1: -1,
        pixels: 0,
    });
}

unsafe extern "C" fn capture_glyph_pixel_hook(
    _uc: CpuHandle,
    _address: u64,
    _size: u32,
    user_data: *mut c_void,
) {
    if user_data.is_null() {
        return;
    }
    let s = &mut *(user_data as *mut EngineState);
    let Some(glyph) = s.glyph_active.as_mut() else {
        return;
    };
    let x = s.ops.reg_read(reg::R3) as i64;
    let sp = s.ops.reg_read(reg::SP);
    let mut stack = [0u8; 4];
    if s.ops.mem_read(sp, &mut stack).is_err() {
        return;
    }
    let y = i32::from_le_bytes(stack) as i64;
    if !(0..FRAME_WIDTH as i64).contains(&x) || !(0..FRAME_HEIGHT as i64).contains(&y) {
        return;
    }
    let x = x as i32;
    let y = y as i32;
    glyph.x0 = glyph.x0.min(x);
    glyph.y0 = glyph.y0.min(y);
    glyph.x1 = glyph.x1.max(x);
    glyph.y1 = glyph.y1.max(y);
    glyph.pixels += 1;
}

unsafe extern "C" fn capture_glyph_end_hook(
    _uc: CpuHandle,
    _address: u64,
    _size: u32,
    user_data: *mut c_void,
) {
    if user_data.is_null() {
        return;
    }
    let s = &mut *(user_data as *mut EngineState);
    let Some(glyph) = s.glyph_active.take() else {
        return;
    };
    if glyph.pixels == 0
        || !(32..=0x10ffff).contains(&glyph.codepoint)
        || (0xd800..=0xdfff).contains(&glyph.codepoint)
    {
        return;
    }
    // Guest frame boundaries are measured in emulated slices, not host publish
    // frames: the host repaints at ~60 FPS while the guest needs ~100 slices to
    // finish a single UI pass. Using screen_frames here used to reset bbox and
    // scroll deltas mid-line, leaving half the cached glyphs un-repaired.
    if !s.font_lines.is_empty() && s.steps > s.last_glyph_step + 2000 {
        s.font_lines.clear();
    }
    let new_frame = !s.font_lines.is_empty() && s.steps > s.last_glyph_step + 20;
    s.last_glyph_step = s.steps;
    let key = (glyph.context, glyph.oy);
    let new_dx = glyph.x0 - glyph.ox as i32;
    let new_dy = glyph.y0 - glyph.oy as i32;
    let fresh = new_frame || !s.font_lines.contains_key(&key);
    if new_frame {
        // Propagate the frame-to-frame scroll delta to every cached glyph on
        // this line and its vertically adjacent lines, including glyphs served
        // from the guest's cache that never invoke this hook again.
        let (ddx, ddy) = s
            .font_lines
            .get(&key)
            .map(|l| (new_dx - l.dx, new_dy - l.dy))
            .unwrap_or((0, 0));
        if ddx != 0 || ddy != 0 {
            let ctx = glyph.context;
            let oy = glyph.oy;
            for (k, l) in s.font_lines.iter_mut() {
                if k.0 == ctx && (l.oy - oy).abs() <= 4 {
                    l.dx += ddx;
                    l.dy += ddy;
                    for off in l.offs.values_mut() {
                        off.0 += ddx;
                        off.1 += ddy;
                    }
                }
            }
        }
    }
    let line = s.font_lines.entry(key).or_insert_with(|| FontLine {
        ox: glyph.ox,
        oy: glyph.oy,
        chars: std::collections::BTreeMap::new(),
        bbox: [glyph.x0, glyph.y0, glyph.x1, glyph.y1],
        dx: new_dx,
        dy: new_dy,
        offs: std::collections::BTreeMap::new(),
    });
    if fresh {
        line.ox = glyph.ox;
        line.oy = glyph.oy;
        line.bbox = [glyph.x0, glyph.y0, glyph.x1, glyph.y1];
        line.dx = new_dx;
        line.dy = new_dy;
    } else {
        line.ox = line.ox.min(glyph.ox);
        line.bbox[0] = line.bbox[0].min(glyph.x0);
        line.bbox[1] = line.bbox[1].min(glyph.y0);
        line.bbox[2] = line.bbox[2].max(glyph.x1);
        line.bbox[3] = line.bbox[3].max(glyph.y1);
    }
    line.chars.insert(glyph.ox, glyph.codepoint);
    line.offs.insert(
        glyph.ox,
        (glyph.x0 - glyph.ox as i32, glyph.y0 - glyph.oy as i32),
    );
}

fn repair_frame(s: &mut EngineState, frame: &mut [u8]) {
    if frame.len() != FRAME_BYTES || skip_repair() {
        return;
    }
    let started = Instant::now();
    load_cached_font(s);
    let home_repaired = repair_home_font_cached(s, frame);
    let fallback = if home_repaired {
        true
    } else {
        repair_screen_font_cached(s, frame)
    };
    repair_setup_icon(s, frame);
    if let Some(bits) = s.qr_canvas.as_deref() {
        repair_qrcode(frame, bits);
    }
    s.font_fallback_active = fallback;
    s.native_repairs += 1;
    s.profile_repair_us += started.elapsed().as_micros() as u64;
}

unsafe extern "C" fn trace_pixcall_hook(
    _uc: CpuHandle,
    _address: u64,
    _size: u32,
    user_data: *mut c_void,
) {
    if user_data.is_null() {
        return;
    }
    let s = &*(user_data as *const EngineState);
    static N: AtomicU64 = AtomicU64::new(0);
    let n = N.fetch_add(1, Ordering::Relaxed);
    if n.is_multiple_of(2000) {
        eprintln!(
            "[pixcall] #{n} step={} lr={:#x} r0={:#x} r1={:#x} r2={:#x} r3={:#x}",
            s.steps,
            s.ops.reg_read(reg::LR),
            s.ops.reg_read(reg::R0),
            s.ops.reg_read(reg::R1),
            s.ops.reg_read(reg::R2),
            s.ops.reg_read(reg::R3),
        );
    }
}

/// The firmware's LVGL draw unit calls 0xc2614fc once per pixel from the
/// nested fill loop at 0xc24e42e (blx sl). On real hardware this is offloaded
/// to a 2D DMA/GPU engine; under emulation ~6M guest instructions per frame
/// go into this single loop. Execute the exact same BGR888 fill / alpha blend
/// algorithm in host code for the whole clipped rectangle, then return from
/// the draw-unit function at 0xc24e3ea.
unsafe extern "C" fn fast_blend_hook(
    _uc: CpuHandle,
    _address: u64,
    _size: u32,
    user_data: *mut c_void,
) {
    if user_data.is_null() {
        return;
    }
    let s = &mut *(user_data as *mut EngineState);
    if trace_fast() {
        static HIT: AtomicU64 = AtomicU64::new(0);
        let n = HIT.fetch_add(1, Ordering::Relaxed);
        if n.is_multiple_of(500) {
            eprintln!(
                "[fblend-hit] #{n} step={} sl={:#x} dest={:#x} r2={:#x} r5={:#x} r6={:#x} r8={:#x} r7={:#x}",
                s.steps,
                s.ops.reg_read(reg::R10),
                s.ops.reg_read(reg::R11),
                s.ops.reg_read(reg::R2),
                s.ops.reg_read(reg::R5),
                s.ops.reg_read(reg::R6),
                s.ops.reg_read(reg::R8),
                s.ops.reg_read(reg::R7),
            );
        }
    }
    if s.ops.reg_read(reg::R10) != 0xc2614fd {
        return;
    }
    let dest = s.ops.reg_read(reg::R11);
    let stride = s.ops.reg_read(reg::R2) as usize;
    let x0 = s.ops.reg_read(reg::R8) as usize;
    let y0 = s.ops.reg_read(reg::R6) as usize;
    let y1 = s.ops.reg_read(reg::R5) as usize;
    let sp = s.ops.reg_read(reg::R7);
    if dest != 0x2000_0000 && dest != 0x2003_b100 {
        return;
    }
    let mut x1_bytes = [0u8; 2];
    let mut color_bytes = [0u8; 4];
    let mut opa_bytes = [0u8; 4];
    if s.ops.mem_read(sp.wrapping_add(0x3c), &mut x1_bytes).is_err()
        || s.ops.mem_read(sp.wrapping_add(0x18), &mut color_bytes).is_err()
        || s.ops.mem_read(sp.wrapping_add(0x20), &mut opa_bytes).is_err()
    {
        return;
    }
    let x1 = i16::from_le_bytes(x1_bytes) as isize;
    if x1 < 0 || x1 as usize >= FRAME_WIDTH {
        return;
    }
    let x1 = x1 as usize;
    let color = u32::from_le_bytes(color_bytes);
    let opacity = u32::from_le_bytes(opa_bytes);
    if stride != FRAME_WIDTH
        || x0 > x1
        || y0 > y1
        || y1 >= FRAME_HEIGHT
        || (dest - 0x2000_0000) as usize + (y1 + 1) * FRAME_WIDTH * 3 > FRAME_BYTES
    {
        return;
    }
    let width = (x1 - x0 + 1) * 3;
    let color = color.to_le_bytes();
    for y in y0..=y1 {
        let base = dest + ((stride * y + x0) * 3) as u64;
        let offset = (base - 0x2000_0000) as usize;
        for px in s.ram[offset..offset + width].as_chunks_mut::<3>().0 {
            blend_pixel(px, &color, opacity & 0xff, None);
        }
        atomic_note_write(s, base, width as u64);
    }
    if trace_fast() {
        static N: AtomicU64 = AtomicU64::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        if n.is_multiple_of(100) || n < 10 {
            eprintln!(
                "[fastblend] #{n} step={} y={y0}..{y1} x={x0}..{x1} opa={opacity:#x}",
                s.steps
            );
        }
    }
    s.ops.reg_write(reg::PC, 0xc24e3eb);
}

// LVGL's ARGB path splits the alpha channel into a mask before compositing.
// Run the clipped rows on the host, leaving transforms and clipping to LVGL.
unsafe extern "C" fn split_alpha_hook(_: CpuHandle, _: u64, _: u32, data: *mut c_void) {
    let s = &*(data as *const EngineState);
    let width = s.ops.reg_read(reg::R2) as usize;
    let height = s.ops.reg_read(reg::R1) as usize;
    if s.ops.reg_read(reg::R9) != 0
        || !(1..=FRAME_WIDTH).contains(&width)
        || !(1..=FRAME_HEIGHT).contains(&height)
        || s.ops.reg_read(reg::R10) != (width * 4) as u64
    {
        return;
    }
    let Some(bytes) = s.read_array::<4>(s.ops.reg_read(reg::R7) + 4) else {
        return;
    };
    let stride = u32::from_le_bytes(bytes) as usize;
    if !(width * 4..=FRAME_WIDTH * 4).contains(&stride) {
        return;
    }
    let src_addr = s.ops.reg_read(reg::R0);
    let src_len = (height - 1) * stride + width * 4;
    let src = if let Some(slice) = psram_slice(&s.psram, src_addr, src_len) {
        Cow::Borrowed(slice)
    } else if let Some(buf) = s.read_bytes(src_addr, src_len) {
        Cow::Owned(buf)
    } else {
        return;
    };
    let mut pixels = Vec::with_capacity(width * height * 4);
    let mut mask = Vec::with_capacity(width * height);
    for row in src.chunks(stride) {
        for px in row[..width * 4].as_chunks::<4>().0 {
            mask.push(px[3]);
            pixels.extend_from_slice(&[px[0], px[1], px[2], 255]);
        }
    }
    if s.write_bytes(s.ops.reg_read(reg::R12), &pixels)
        && s.write_bytes(s.ops.reg_read(reg::R8), &mask)
    {
        s.ops.reg_write(reg::PC, 0xc24f417);
    }
}

fn mix_channel(src: u8, dst: u8, alpha: u32) -> u8 {
    let v = u32::from(src) * alpha + u32::from(dst) * (255 - alpha) + 128;
    ((v * 0x8081) >> 23) as u8
}

fn blend_pixel(dst: &mut [u8], src: &[u8], opacity: u32, mask: Option<u8>) {
    if mask == Some(0) {
        return;
    }
    let a = mask.map_or(opacity, |m| (opacity * u32::from(m)) >> 8);
    if a > 252 {
        dst.copy_from_slice(&src[..3]);
    } else {
        for (d, &c) in dst.iter_mut().zip(src) {
            *d = mix_channel(c, *d, a);
        }
    }
}

// At this branch R6 is the display's set_px_cb, R10 the clipped source.
// Only accelerate the known BGR888 callback with a fully bounded SRAM target.
unsafe extern "C" fn fast_surface_hook(_: CpuHandle, _: u64, _: u32, data: *mut c_void) {
    let s = &mut *(data as *mut EngineState);
    let dest = s.ops.reg_read(reg::R11);
    if s.ops.reg_read(reg::R6) != 0xc2614fd
        || s.ops.reg_read(reg::R4) != FRAME_WIDTH as u64
        || !matches!(dest, 0x2000_0000 | 0x2003_b100)
    {
        return;
    }
    let mut stack = [0u8; 64];
    if s.ops.mem_read(s.ops.reg_read(reg::R7), &mut stack).is_err() {
        return;
    }
    let word = |i: usize| u32::from_le_bytes(stack[i..i + 4].try_into().unwrap()) as usize;
    let x = word(0x38) & 0xffff;
    let y = word(0x38) >> 16;
    let right = word(0x3c) & 0xffff;
    let bottom = word(0x3c) >> 16;
    let base = (dest - 0x2000_0000) as usize;
    if right >= FRAME_WIDTH
        || bottom >= FRAME_HEIGHT
        || x > right
        || y > bottom
        || base + (bottom + 1) * FRAME_WIDTH * 3 > FRAME_BYTES
    {
        return;
    }
    let w = right - x + 1;
    let h = bottom - y + 1;
    let psram = &s.psram;
    let ops = &s.ops;
    let read_plane = |ptr, stride, bpp| -> Option<Cow<'_, [u8]>> {
        if !(w..=FRAME_WIDTH).contains(&stride) {
            return None;
        }
        let len = ((h - 1) * stride + w) * bpp;
        if let Some(slice) = psram_slice(psram, ptr, len) {
            Some(Cow::Borrowed(slice))
        } else {
            let mut buf = vec![0u8; len];
            ops.mem_read(ptr, &mut buf).ok()?;
            Some(Cow::Owned(buf))
        }
    };
    let src_stride = word(0x14);
    let mask_stride = word(0x10);
    let src = if ops.reg_read(reg::R8) != 0 {
        let Some(buf) = read_plane(ops.reg_read(reg::R10), src_stride, 4) else {
            return;
        };
        Some(buf)
    } else {
        None
    };
    let mask = if word(0x24) != 0 {
        let Some(buf) = read_plane(word(0x24) as u64, mask_stride, 1) else {
            return;
        };
        Some(buf)
    } else {
        None
    };
    if src.is_none() && mask.is_none() {
        return;
    }
    let color = ops.reg_read(reg::R9) + 8;
    let mut fill = [0u8; 4];
    if ops.mem_read(color, &mut fill).is_err() {
        return;
    }
    let opacity = u32::from(stack[0x20]);
    let start = base + (y * FRAME_WIDTH + x) * 3;
    for row in 0..h {
        let offset = start + row * FRAME_WIDTH * 3;
        let target = &mut s.ram[offset..offset + w * 3];
        let src_row = src.as_deref().map(|buf| &buf[row * src_stride * 4..]);
        let mask_row = mask.as_deref().map(|buf| &buf[row * mask_stride..]);
        for (col, px) in target.as_chunks_mut::<3>().0.iter_mut().enumerate() {
            let rgb = src_row.map_or(&fill[..], |buf| &buf[col * 4..]);
            blend_pixel(px, rgb, opacity, mask_row.map(|buf| buf[col]));
        }
    }
    drop((src, mask));
    for row in 0..h {
        let offset = start + row * FRAME_WIDTH * 3;
        atomic_note_write(s, 0x2000_0000 + offset as u64, (w * 3) as u64);
    }
    s.ops.reg_write(reg::PC, 0xc24e3eb);
}

/// The firmware's fbdev format bridge converts ARGB8888 lines into the PSRAM
/// BGR888 framebuffer one byte at a time at 0xc16c9fa..0xc16ca2c. Perform the
/// same conversion for an entire line in host code, then jump to the row
/// advance at 0xc16ca06.
unsafe extern "C" fn fast_argb_bgr_hook(
    _uc: CpuHandle,
    _address: u64,
    _size: u32,
    user_data: *mut c_void,
) {
    if user_data.is_null() {
        return;
    }
    let s = &mut *(user_data as *mut EngineState);
    if s.ops.reg_read(reg::R6) != 0 {
        return;
    }
    let width = s.ops.reg_read(reg::R3) as usize;
    let src = s.ops.reg_read(reg::R0);
    let dst = s.ops.reg_read(reg::R2);
    if width == 0 || width > 1024 {
        return;
    }
    let mut src_buf = [0u8; 4 * 1024];
    let mut out_buf = [0u8; 3 * 1024];
    let src_bytes = &mut src_buf[..width * 4];
    let out = &mut out_buf[..width * 3];
    if s.ops.mem_read(src, src_bytes).is_err() {
        return;
    }
    for (src_px, out_px) in src_bytes
        .as_chunks::<4>()
        .0
        .iter()
        .zip(out.as_chunks_mut::<3>().0)
    {
        out_px[0] = src_px[0];
        out_px[1] = src_px[1];
        out_px[2] = src_px[2];
    }
    if s.ops.mem_write(dst, out).is_err() {
        return;
    }
    atomic_note_write(s, dst, out.len() as u64);
    if trace_fast() {
        static N: AtomicU64 = AtomicU64::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        if n.is_multiple_of(500) || n < 10 {
            eprintln!(
                "[fastargb] #{n} step={} src={src:#x} dst={dst:#x} w={width}",
                s.steps
            );
        }
    }
    s.ops.reg_write(reg::PC, 0xc16ca07);
}

unsafe extern "C" fn capture_screen_hook(
    _uc: CpuHandle,
    _address: u64,
    _size: u32,
    user_data: *mut c_void,
) {
    if user_data.is_null() {
        return;
    }
    let s = &mut *(user_data as *mut EngineState);
    let pixels = s.ops.reg_read(reg::R2);
    if s.atomic_swap {
        s.lcd.started = true;
    }
    if trace_dma() {
        eprintln!(
            "[flush] step={} drv={:#x} area={:#x} color_p={pixels:#x}",
            s.steps,
            s.ops.reg_read(reg::R0),
            s.ops.reg_read(reg::R1)
        );
    }
    if s.vsync_swap {
        // 0xc26391c receives LVGL's SRAM draw buffer (0x20000000 / 0x2003b100),
        // which the firmware paints progressively from top to bottom. Publishing
        // from it produces the scanline-style refresh; the displayed surface is
        // the PSRAM front buffer selected in pan_display_hook instead.
        return;
    }
    if !framebuffer_range_valid(pixels) {
        return;
    }
    // Live sampling reads a whole frame even when LVGL flushes the lower half.
    s.framebuf_base = Some(pixels - lcd_half_offset(pixels).unwrap_or(0));
    s.frame_ready = true;
}

fn lcd_half_offset(source: u64) -> Option<u64> {
    let offset = source.checked_sub(0x2000_0000)?;
    (offset == 0 || offset == (FRAME_BYTES / 2) as u64).then_some(offset)
}

#[derive(Default)]
struct LcdTransfer {
    started: bool,
    upper: Option<(u64, Vec<u8>)>,
    p67_startup: Option<(u64, Instant)>,
}

impl LcdTransfer {
    // Two 240-row transfers form one screen. A new upper half supersedes
    // any unfinished frame, even when the firmware switches PSRAM pages.
    fn accept(&mut self, dst: u64, src: u64, mut bytes: Vec<u8>) -> Option<Vec<u8>> {
        self.started = true;
        let pending = self.upper.take();
        if bytes.len() == FRAME_BYTES {
            return Some(bytes);
        }
        const HALF: u64 = (FRAME_BYTES / 2) as u64;
        if bytes.len() != HALF as usize {
            return None;
        }
        if lcd_half_offset(src)? == 0 {
            bytes.reserve_exact(HALF as usize);
            self.upper = Some((if dst == 0 { 0 } else { dst + HALF }, bytes));
            return None;
        }
        let (expected, mut frame) = pending?;
        if dst != expected {
            return None;
        }
        frame.extend_from_slice(&bytes);
        Some(frame)
    }

    // Borrowed-slice variant for SRAM sources: allocates once with full-frame
    // capacity on the upper half and appends the lower half with zero reallocation.
    fn accept_slice(&mut self, dst: u64, src: u64, bytes: &[u8]) -> Option<Vec<u8>> {
        self.started = true;
        let pending = self.upper.take();
        if bytes.len() == FRAME_BYTES {
            return Some(bytes.to_vec());
        }
        const HALF: u64 = (FRAME_BYTES / 2) as u64;
        if bytes.len() != HALF as usize {
            return None;
        }
        if lcd_half_offset(src)? == 0 {
            let mut frame = Vec::with_capacity(FRAME_BYTES);
            frame.extend_from_slice(bytes);
            self.upper = Some((if dst == 0 { 0 } else { dst + HALF }, frame));
            return None;
        }
        let (expected, mut frame) = pending?;
        if dst != expected {
            return None;
        }
        frame.extend_from_slice(bytes);
        Some(frame)
    }
}

fn atomic_commit(s: &mut EngineState, mut frame: Vec<u8>) {
    // Once the LCD owns presentation, release the last sampled boot frame.
    s.cached_frame = None;
    s.last_activity = Instant::now();
    s.paired_idle = false;
    repair_frame(s, &mut frame);
    s.committed_frame = Some(Arc::new(frame));
    s.commits += 1;
    s.frame_ready = true;
    s.sram_writes = 0;
    s.sram_last_step = s.steps;
    s.sram_min_addr = u64::MAX;
    s.sram_max_addr = 0;
}

/// Track SRAM draw volume for N67_TRACE_CYCLE.
fn atomic_note_write(s: &mut EngineState, address: u64, size: u64) {
    if !s.atomic_swap || address < 0x2000_0000 || address + size > 0x2000_0000 + FRAME_BYTES as u64
    {
        return;
    }
    s.sram_writes += size;
    s.sram_last_step = s.steps;
    if address < s.sram_min_addr {
        s.sram_min_addr = address;
    }
    if address + size > s.sram_max_addr {
        s.sram_max_addr = address + size;
    }
}

fn track_fb_writes(uc: &mut Cpu, ud: *mut c_void) {
    uc.hook_add(
        Hook::ObserveWrite(fb_write_hook),
        ud,
        0x2000_0000,
        0x2000_0000 + FRAME_BYTES as u64 - 1,
    );
}

/// Fires before each guest write into the SRAM draw buffer.
unsafe fn fb_write_hook(address: u32, size: usize, user_data: *mut c_void) {
    if user_data.is_null() {
        return;
    }
    let s = &mut *(user_data as *mut EngineState);
    atomic_note_write(s, u64::from(address), size as u64);
}

unsafe extern "C" fn pan_display_hook(
    _uc: CpuHandle,
    _address: u64,
    _size: u32,
    user_data: *mut c_void,
) {
    if user_data.is_null() {
        return;
    }
    let s = &mut *(user_data as *mut EngineState);
    // FBIOPAN_DISPLAY committed the back PSRAM buffer to the panel. Selecting
    // that buffer as the published front buffer gives a whole-screen atomic
    // swap at vsync: no half-frame or line-by-line tearing is ever exposed.
    if s.vsync_swap {
        let state_ptr = s.ops.reg_read(reg::R3);
        let var_ptr = s.ops.reg_read(reg::R2);
        let read_word = |addr: u64| -> Option<u32> {
            s.read_array::<4>(addr).map(u32::from_le_bytes)
        };
        let yoffset = read_word(state_ptr.wrapping_add(0x1d8))
            .or_else(|| read_word(var_ptr.wrapping_add(0x14)));
        if let Some(0) | Some(480) = yoffset {
            let front = 0x3cd7_1c80u64 + (yoffset.unwrap() as u64) * (336 * 3);
            s.framebuf_base = Some(front);
            s.frame_ready = true;
        }
    }
    s.ops.reg_write(reg::R0, 0);
}

// N67CN LVGL release: after the release event, just before creating the
// throw animation. Coalesced mouse reports can make the final sample span
// an entire drag. Clear vertical velocity, leaving scroll-end and snap logic
// to LVGL. R4 points to lv_indev_t at this instruction.
unsafe extern "C" fn stop_vertical_throw(_: CpuHandle, _: u64, _: u32, data: *mut c_void) {
    let Some(s) = (data as *const EngineState).as_ref() else {
        return;
    };
    let indev = s.ops.reg_read(reg::R4);
    if !matches!(s.read_array::<1>(indev + 0x40), Some([dir]) if dir & 15 == 12) {
        return;
    }
    if s.touch_debug {
        eprintln!(
            "[release] vertical velocity {:?}",
            s.read_array::<2>(indev + 0x1e).map(i16::from_le_bytes)
        );
    }
    s.write_bytes(indev + 0x1e, &[0; 2]);
    s.write_bytes(indev + 0x22, &[0; 2]);
}

const SETUP_RETURN: u64 = 0x3000_fff0;
// The page callback dereferences its argument as a one-byte success flag.
const SETUP_SUCCESS_FLAG: u64 = 0x3000_fff4;
// Run the setup wizard's page dispatcher on the LVGL thread between redraws.
unsafe extern "C" fn setup_page_hook(_: CpuHandle, address: u64, _: u32, data: *mut c_void) {
    let Some(s) = (data as *mut EngineState).as_mut() else {
        return;
    };
    if address == 0xc2de9ee {
        // Keep the wizard's screen lock until the native success button
        // releases it. Otherwise the emulated panel sleeps before the tap.
        if s.setup_saved.is_some() {
            s.ops.reg_write(reg::PC, 0xc2de9f3);
        }
        return;
    }
    if address == SETUP_RETURN {
        if let Some(saved) = s.setup_saved.take() {
            install::returned(s);
            s.write_regs(&saved);
        }
        return;
    }
    if s.setup_saved.is_some() {
        return;
    }
    if power::dispatch(s) || s.power != PowerState::Running {
        return;
    }
    // Serialize these calls with wizard dispatch on the UI thread. Take one
    // independent stay_normal reference before the wizard releases its own;
    // otherwise the visible panel sleeps and treats each MOVE as a wake tap.
    if s.firmware.profile.board == Board::P67 {
        if s.screen_frames != 0 && !companion::dispatch_p67(s) && !install::dispatch(s) {
            dispatch_wizard(s, 0x201136d8, 0xc574834);
        }
        return;
    }
    if s.lcd.started || s.framebuf_base.is_some() {
        if !s.panel_lock {
            s.panel_lock = true;
            s.setup_saved = Some(s.read_regs());
            s.ops.reg_write(reg::R0, PANEL_TAG);
            s.ops.reg_write(reg::LR, SETUP_RETURN | 1);
            s.ops.reg_write(reg::PC, 0xc44cff9);
            return;
        }
        let percent = s.battery_percent();
        if s.battery_sent != Some(percent) {
            let charging = if s.battery_custom_percent.is_some() {
                s.battery_charging && percent < 100
            } else {
                s.read_array::<1>(0x200b_e26c) == Some([1])
            };
            if s.write_bytes(BATTERY_MESSAGE, &battery_message(percent, charging)) {
                s.battery_sent = Some(percent);
                s.setup_saved = Some(s.read_regs());
                s.ops.reg_write(reg::R0, BATTERY_TOPIC);
                s.ops.reg_write(reg::R1, BATTERY_MESSAGE);
                s.ops.reg_write(reg::R2, 0);
                s.ops.reg_write(reg::LR, SETUP_RETURN | 1);
                s.ops.reg_write(reg::PC, 0xc4dc695);
                return;
            }
        }
        if companion::dispatch(s) || install::dispatch(s) {
            return;
        }
    }
    dispatch_wizard(s, 0x200ce038, 0xc2d5fa8);
}

impl EngineState {
    fn wizard_address(&self) -> u64 {
        match self.firmware.profile.board {
            Board::N67 => 0x200cdbb0,
            Board::P67 => 0x201137b9,
        }
    }
}

fn dispatch_wizard(s: &mut EngineState, views: u64, switch: u64) {
    let Some(page) = s.setup_request else { return };
    let current = s.read_array::<1>(s.wizard_address()).map(|[b]| b);
    // The wizard destroys its controls on entering the watchface, but keeps
    // page 6 as the last page. A later re-pair must not block pending finds.
    if current == Some(page) {
        s.setup_request = None;
        return;
    }
    if !matches!(current, Some(1 | 6))
        || s.read_array::<8>(views)
            .is_none_or(|v| v.as_chunks::<4>().0.contains(&[0; 4]))
    {
        return;
    }
    s.setup_request = None;
    if s.touch_debug {
        eprintln!("[setup] {current:?} -> {page}");
    }
    s.setup_saved = Some(s.read_regs());
    s.ops.reg_write(reg::R0, page as u64);
    s.ops
        .reg_write(reg::R1, if page == 6 { SETUP_SUCCESS_FLAG } else { 0 });
    s.ops.reg_write(reg::LR, SETUP_RETURN | 1);
    s.ops.reg_write(reg::PC, switch | 1);
}

unsafe extern "C" fn touch_return_hook(
    _uc: CpuHandle,
    _address: u64,
    _size: u32,
    user_data: *mut c_void,
) {
    if user_data.is_null() {
        return;
    }
    let s = &mut *(user_data as *mut EngineState);
    // Keep touch_work_pending set until the firmware actually reads the queued
    // report. Returning from the injected function is not proof of consumption.
    if let Some(frame) = s.touch_saved.take() {
        if s.touch_debug {
            eprintln!("[touch_return] sentinel hit; restoring firmware context");
        }
        s.write_regs(&frame);
    }
}

unsafe extern "C" fn finish_hook(_uc: CpuHandle, _address: u64, _size: u32, user_data: *mut c_void) {
    if user_data.is_null() {
        return;
    }
    let s = &mut *(user_data as *mut EngineState);
    let ActiveState::Scheduled(active_address) = s.active else {
        return;
    };
    let address = s.ops.reg_read(reg::R0);
    if address != active_address {
        s.switches += 1;
    }
    s.active = ActiveState::Finished;
    if let Some(frame) = s.read_reg_frame(address) {
        s.write_regs(&frame);
    }
}

/// Free-form extra probe: N67_TEST_EXTRA="0xaddr,0xaddr,...".
unsafe extern "C" fn probe_extra_hook(
    _uc: CpuHandle,
    address: u64,
    _size: u32,
    user_data: *mut c_void,
) {
    if user_data.is_null() {
        return;
    }
    let s = &mut *(user_data as *mut EngineState);
    if s.screen_frames < 60 {
        return;
    }
    use std::sync::Mutex;
    static COUNTS: OnceLock<Mutex<HashMap<u64, u32>>> = OnceLock::new();
    let key = address & !1;
    let n = {
        let m = COUNTS.get_or_init(|| Mutex::new(HashMap::new()));
        let mut g = m.lock().unwrap();
        let e = g.entry(key).or_insert(0);
        let v = *e;
        *e += 1;
        v
    };
    if n < 400 {
        eprintln!(
            "[x] {address:#x} n={n} f={} sp={:#x} r0={:#x} r1={:#x} r2={:#x} r3={:#x} lr={:#x}",
            s.screen_frames,
            s.ops.reg_read(reg::SP),
            s.ops.reg_read(reg::R0),
            s.ops.reg_read(reg::R1),
            s.ops.reg_read(reg::R2),
            s.ops.reg_read(reg::R3),
            s.ops.reg_read(reg::LR),
        );
        if address == 0xc2431f0 {
            let r0 = s.ops.reg_read(reg::R0);
            let r1 = s.ops.reg_read(reg::R1);
            let cb = s
                .read_bytes(r0.wrapping_add(0x14), 4)
                .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
                .unwrap_or(0);
            let rect = s
                .read_bytes(r1, 8)
                .map(|b| {
                    (0..4)
                        .map(|i| i16::from_le_bytes([b[i * 2], b[i * 2 + 1]]) as i32)
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            eprintln!("[x] blend r0={r0:#x} cb={cb:#x} rect={rect:?}");
        }
    }
}

// LVGL reads CLOCK_MONOTONIC in milliseconds. The guest timer advances with
// emulated CPU work, so an idle screen can otherwise turn a tap into a hold.
// Anchor at the first visible UI tick to preserve timers created during boot.
unsafe extern "C" fn ui_clock_hook(_: CpuHandle, _: u64, _: u32, data: *mut c_void) {
    let s = &mut *(data as *mut EngineState);
    if !s.panel_lock {
        return;
    }
    let (start, base) = *s
        .ui_clock
        .get_or_insert_with(|| (Instant::now(), s.ops.reg_read(reg::R0) as u32));
    let ms = base.wrapping_add(start.elapsed().as_millis() as u32);
    s.ops.reg_write(reg::R0, u64::from(ms));
}

unsafe extern "C" fn rtc_hook(_uc: CpuHandle, _address: u64, _size: u32, user_data: *mut c_void) {
    if user_data.is_null() {
        return;
    }
    let s = &mut *(user_data as *mut EngineState);
    // P67 also uses realtime deadlines for scheduling. Bridge only libc time()
    // and the watchface's calendar reads; keep kernel time in its own epoch.
    if s.firmware.profile.board == Board::P67 && !matches!(s.ops.reg_read(reg::LR),
        0xc1f1675 | 0xca80877 | 0xca82039 | 0xca8241d | 0xca82eb5) {
        return;
    }
    if s.ops.reg_read(reg::R0) != 0 {
        return; // CLOCK_MONOTONIC and other clock IDs belong to the firmware.
    }
    let dest = s.ops.reg_read(reg::R1);
    if dest == 0 || !s.write_bytes(dest, &realtime_spec(s.custom_time)) {
        return;
    }
    s.ops.reg_write(reg::R0, 0);
    let lr = s.ops.reg_read(reg::LR);
    s.ops.reg_write(reg::PC, lr);
}

const QUEUE_PROBES: &[u64] = &[
    0xc0c17cc, 0xc0c17bd, 0xc0c17bc, // mq receive and push wrappers
    0xc0c156c, 0xc0c15fc, 0xc0c1648, 0xc0c16bc, 0xc0c16fa, // input object vtable
    0xc37ce6c, 0xc37ce70, 0xc37ce94, // dispatcher entry, body and return
    0xc37f9ea, 0xc37fa0a, // wrapper entry and return
    0xc439278, 0xc2425f8, 0xc23cea0, 0xc244040, 0xc242980, // touch, press, release, send, read
];

const UI_PROBES: &[u64] = &[
    0xc436668, 0xc112fe0, 0xc115574, 0xc0c175a, 0xc37ca70, 0xc0c16fa, 0xc37cbb4,
    0xc242980, 0xc439278, 0xc4392a0, 0xc2425f8, 0xc23ce40, 0xc439306, 0xc114306,
    0xc2495c4, 0xc24963c, 0xc0cac2c, 0xc37ae08,
];

// Start logging these probes at frame 80 and cap them at 60 hits each.
const LATE_UI_PROBES: &[u64] = &[
    0xc2495d0, 0xc2495f0, 0xc24961c, 0xc249648, 0xc24964e, 0xc2496dc, 0xc2496f2,
    0xc2496fa, 0xc249716, 0xc249744, 0xc24975e, 0xc2497ae, 0xc249866, 0xc249872,
    0xc245f74, 0xc25a71c, 0xc25c0f0,
];

fn ui_probes() -> impl Iterator<Item = u64> {
    UI_PROBES.iter().chain(LATE_UI_PROBES).copied()
}

/// Generic execution probe: log that a specific firmware address was reached.
unsafe extern "C" fn probe_hook(_uc: CpuHandle, address: u64, _size: u32, user_data: *mut c_void) {
    if user_data.is_null() {
        return;
    }
    let s = &mut *(user_data as *mut EngineState);
    if std::env::var_os("N67_TEST_UI").is_some() {
        if let Some(idx) = ui_probes().position(|a| (a & !1) == (address & !1)) {
            const COUNT: usize = UI_PROBES.len() + LATE_UI_PROBES.len();
            static CNT: [AtomicU32; COUNT] = [const { AtomicU32::new(0) }; COUNT];
            let fp = s.screen_frames;
            let r0v = s.ops.reg_read(reg::R0);
            let late = LATE_UI_PROBES.contains(&address);
            let relevant = if address == 0xc37ca70 {
                fp >= 60 && matches!(r0v, 0x2011_0a34 | 0x2011_5a44)
            } else if address == 0xc37cbb4 {
                fp >= 60 && (r0v == 0x2011_17e8 || s.ops.reg_read(reg::R1) == 0x2010_3b98)
            } else if late {
                fp >= 80
            } else {
                fp >= 60
            };
            let n = if relevant {
                CNT[idx].fetch_add(1, Ordering::Relaxed)
            } else {
                0
            };
            let cap = if late { 60 } else { 300 };
            if relevant && n < cap {
                let mut b = [0u8; 0x20];
                let fields: Vec<u32> = if s.ops.mem_read(0x200b_6680 + 0x1b8, &mut b).is_ok() {
                    (0..8)
                        .map(|j| u32::from_le_bytes(b[j * 4..j * 4 + 4].try_into().unwrap()))
                        .collect()
                } else {
                    Vec::new()
                };
                eprintln!(
                    "[ui] hit {address:#x} n={n} frame={} s1b8={fields:08x?} r0={:#x} r1={:#x} r2={:#x} r3={:#x} lr={:#x}",
                    s.screen_frames,
                    s.ops.reg_read(reg::R0),
                    s.ops.reg_read(reg::R1),
                    s.ops.reg_read(reg::R2),
                    s.ops.reg_read(reg::R3),
                    s.ops.reg_read(reg::LR),
                );
                if address == 0xc4392a0 {
                    let r7 = s.ops.reg_read(reg::R7);
                    if let Some(bytes) = s.read_bytes(r7.wrapping_add(8), 0x20) {
                        let w: Vec<u32> = (0..8)
                            .map(|i| {
                                u32::from_le_bytes(bytes[i * 4..i * 4 + 4].try_into().unwrap())
                            })
                            .collect();
                        eprintln!(
                            "[ui] touch msg words={w:08x?} ret={:#x}",
                            s.ops.reg_read(reg::R0)
                        );
                    }
                }
                if address == 0xc0c175a {
                    let r1 = s.ops.reg_read(reg::R1);
                    if let Some(bytes) = s.read_bytes(r1, 0x20) {
                        let w: Vec<u32> = (0..8)
                            .map(|i| {
                                u32::from_le_bytes(bytes[i * 4..i * 4 + 4].try_into().unwrap())
                            })
                            .collect();
                        eprintln!("[ui] push src msg words={w:08x?}");
                    }
                }
                if address == 0xc37ca70 {
                    let r0 = s.ops.reg_read(reg::R0);
                    let r1 = s.ops.reg_read(reg::R1);
                    let r2 = s.ops.reg_read(reg::R2);
                    let mut hdr = String::new();
                    if let Some(v) = s.read_bytes(r0, 8) {
                        let w0 = u32::from_le_bytes(v[0..4].try_into().unwrap());
                        let w1 = u32::from_le_bytes(v[4..8].try_into().unwrap());
                        hdr = format!("w0={w0:#x} w1={w1:#x}");
                        if w0 >= 0x2000_0000 {
                            if let Some(l) = s.read_bytes(w0 as u64, 0x14) {
                                let f: Vec<u32> = (0..5)
                                    .map(|i| {
                                        u32::from_le_bytes(l[i * 4..i * 4 + 4].try_into().unwrap())
                                    })
                                    .collect();
                                hdr += &format!(" listener={f:08x?}");
                            }
                        }
                    }
                    eprintln!("[ui] notify r0={r0:#x} r1={r1:#x} r2={r2:#x} {hdr}");
                }
            }
        }
    }
    if s.touch_debug {
        if address == 0xc242980 {
            s.lvgl_indev = Some(s.ops.reg_read(reg::R0));
        }
        if QUEUE_PROBES.contains(&address) {
            let lr = s.ops.reg_read(reg::LR);
            let r0 = s.ops.reg_read(reg::R0);
            let r1 = s.ops.reg_read(reg::R1);
            if address == 0xc244040 && lr == 0xc2426e3 && r1 == 2 {
                s.lvgl_target = Some(r0);
            }
            let r2 = s.ops.reg_read(reg::R2);
            let r3 = s.ops.reg_read(reg::R3);
            let caller = s
                .read_bytes(lr.saturating_sub(4), 4)
                .map(|b| {
                    (0..2)
                        .map(|i| u16::from_le_bytes([b[i * 2], b[i * 2 + 1]]))
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            eprintln!(
                "[qtrace] hit {address:#x} lr={lr:#x} caller={caller:04x?} args=({r0:#x},{r1:#x},{r2:#x},{r3:#x})"
            );
            if address == 0xc37fa0a {
                let r5 = s.ops.reg_read(reg::R5);
                if (r5 >> 24) == 0x20 || (r5 >> 24) == 0x3d {
                    if let Some(bytes) = s.read_bytes(r5, 0x20) {
                        let w: Vec<u32> = (0..8)
                            .map(|i| {
                                u32::from_le_bytes(bytes[i * 4..i * 4 + 4].try_into().unwrap())
                            })
                            .collect();
                        eprintln!("[qtrace] wrapper return r0={r0:#x} buf words={w:?}");
                    }
                }
            } else if address == 0xc37ce94 {
                if r0 == 0x20 {
                    if let Some(bytes) = s.read_bytes(0x3d00_fd00, 0x20) {
                        let w: Vec<u32> = (0..8)
                            .map(|i| {
                                u32::from_le_bytes(bytes[i * 4..i * 4 + 4].try_into().unwrap())
                            })
                            .collect();
                        eprintln!("[qtrace] dispatcher return r0={r0:#x} buf words={w:?}");
                    }
                }
            } else if address == 0xc0c17cc || address == 0xc0c1648 {
                if let Some(bytes) = s.read_bytes(r1, 0x20) {
                    let w: Vec<u32> = (0..8)
                        .map(|i| u32::from_le_bytes(bytes[i * 4..i * 4 + 4].try_into().unwrap()))
                        .collect();
                    eprintln!("[qtrace] msg buf words={w:?}");
                }
            }
        } else if address == 0xc0c175a {
            let queue = s.ops.reg_read(reg::R0);
            let msg = s.ops.reg_read(reg::R1);
            let lr = s.ops.reg_read(reg::LR);
            if let Some(bytes) = s.read_bytes(msg, 0x28) {
                let w: Vec<u32> = (0..10)
                    .map(|i| u32::from_le_bytes(bytes[i * 4..i * 4 + 4].try_into().unwrap()))
                    .collect();
                eprintln!("[probe] hit {address:#x} queue={queue:#x} lr={lr:#x} msg words={w:?}");
            }
        } else {
            eprintln!("[probe] hit {address:#x}");
        }
    }
}

unsafe extern "C" fn ringw_hook(
    _uc: CpuHandle,
    _access: i32,
    address: u64,
    size: u32,
    value: i64,
    user_data: *mut c_void,
) {
    if user_data.is_null() {
        return;
    }
    let s = &*(user_data as *const EngineState);
    if s.screen_frames < 60 {
        return;
    }
    let pc = s.ops.reg_read(reg::PC);
    let lr = s.ops.reg_read(reg::LR);
    eprintln!(
        "[ringw] f={} write {address:#x} sz={size} val={value:#x} pc={pc:#x} lr={lr:#x}",
        s.screen_frames
    );
}

unsafe extern "C" fn ringbuf_hook(
    _uc: CpuHandle,
    _access: i32,
    address: u64,
    size: u32,
    value: i64,
    user_data: *mut c_void,
) {
    if user_data.is_null() {
        return;
    }
    let s = &*(user_data as *const EngineState);
    if s.screen_frames < 60 {
        return;
    }
    static N: AtomicU32 = AtomicU32::new(0);
    let n = N.fetch_add(1, Ordering::Relaxed);
    if n >= 400 {
        return;
    }
    let pc = s.ops.reg_read(reg::PC);
    let lr = s.ops.reg_read(reg::LR);
    eprintln!(
        "[ring] n={n} f={} read {address:#x} sz={size} val={value:#x} pc={pc:#x} lr={lr:#x}",
        s.screen_frames
    );
}

unsafe extern "C" fn trace_fb_hook(
    _uc: CpuHandle,
    _access: i32,
    address: u64,
    size: u32,
    value: i64,
    user_data: *mut c_void,
) {
    if user_data.is_null() {
        return;
    }
    let s = &*(user_data as *const EngineState);
    let pc = s.ops.reg_read(reg::PC);
    let lr = s.ops.reg_read(reg::LR);
    eprintln!(
        "[fbw] f={} addr={address:#x} size={size} val={value:#x} pc={pc:#x} lr={lr:#x} r0={:#x} r1={:#x} r2={:#x} r3={:#x} r4={:#x} r5={:#x}",
        s.screen_frames,
        s.ops.reg_read(reg::R0),
        s.ops.reg_read(reg::R1),
        s.ops.reg_read(reg::R2),
        s.ops.reg_read(reg::R3),
        s.ops.reg_read(reg::R4),
        s.ops.reg_read(reg::R5),
    );
}

unsafe extern "C" fn trace_memw_hook(
    _uc: CpuHandle,
    _access: i32,
    address: u64,
    size: u32,
    value: i64,
    user_data: *mut c_void,
) {
    if user_data.is_null() {
        return;
    }
    let s = &*(user_data as *const EngineState);
    static SPEC: OnceLock<Option<(u64, u64, u64)>> = OnceLock::new();
    let spec = SPEC.get_or_init(|| {
        let raw = std::env::var("N67_TRACE_WR").ok()?;
        // configure() already applied the address and length to the hook.
        let mut it = raw.split(',').skip(1);
        let start = it.next()?.trim().parse::<u64>().ok()?;
        let end = it.next()?.trim().parse::<u64>().ok()?;
        let cap = it
            .next()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(200);
        Some((start, end, cap))
    });
    let Some((start, end, cap)) = spec else {
        return;
    };
    let f = s.screen_frames;
    if f < *start || f > *end {
        return;
    }
    if value == 0 && std::env::var_os("N67_TRACE_WR_NZ").is_some() {
        return;
    }
    static N: AtomicU64 = AtomicU64::new(0);
    let n = N.fetch_add(1, Ordering::Relaxed);
    if n >= *cap {
        return;
    }
    let pc = s.ops.reg_read(reg::PC);
    let lr = s.ops.reg_read(reg::LR);
    eprintln!(
        "[memw] f={f} n={n} addr={address:#x} sz={size} val={value:#x} pc={pc:#x} lr={lr:#x} r0={:#x} r1={:#x} r2={:#x} r3={:#x} r4={:#x} r5={:#x}",
        s.ops.reg_read(reg::R0),
        s.ops.reg_read(reg::R1),
        s.ops.reg_read(reg::R2),
        s.ops.reg_read(reg::R3),
        s.ops.reg_read(reg::R4),
        s.ops.reg_read(reg::R5),
    );
}

unsafe extern "C" fn trace_icon_hook(
    _uc: CpuHandle,
    address: u64,
    _size: u32,
    user_data: *mut c_void,
) {
    if user_data.is_null() {
        return;
    }
    let s = &mut *(user_data as *mut EngineState);
    if !s.diagnostic_files { return; }
    static SPEC: OnceLock<Option<(u64, u64, u64, String)>> = OnceLock::new();
    let spec = SPEC.get_or_init(|| {
        let raw = std::env::var("N67_TRACE_ICON").ok()?;
        let mut it = raw.split(',');
        let start = it.next()?.trim().parse::<u64>().ok()?;
        let end = it.next()?.trim().parse::<u64>().ok()?;
        let cap = it
            .next()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(64);
        let dir = std::env::var("N67_DUMP_MEM_DIR").unwrap_or_else(|_| ".".into());
        Some((start, end, cap, dir))
    });
    let Some((start, end, cap, dir)) = spec else {
        return;
    };
    let f = s.screen_frames;
    if f < *start || f > *end {
        return;
    }
    static N: AtomicU64 = AtomicU64::new(0);
    let n = N.fetch_add(1, Ordering::Relaxed);
    if n >= *cap {
        return;
    }
    let r0 = s.ops.reg_read(reg::R0);
    let r1 = s.ops.reg_read(reg::R1);
    let r2 = s.ops.reg_read(reg::R2);
    let r3 = s.ops.reg_read(reg::R3);
    let sp = s.ops.reg_read(reg::SP);
    let mut out = Vec::new();
    for v in [0x4e363544u64, f, r0, r1, r2, r3, sp, address] {
        out.extend_from_slice(&v.to_le_bytes());
    }
    let desc = s.read_bytes(r1, 0x40).unwrap_or_default();
    out.extend_from_slice(&(desc.len() as u32).to_le_bytes());
    out.extend_from_slice(&desc);
    let ctx = s.read_bytes(r0, 0x60).unwrap_or_default();
    out.extend_from_slice(&(ctx.len() as u32).to_le_bytes());
    out.extend_from_slice(&ctx);
    let mut ptrs: Vec<u64> = Vec::new();
    for off in [0usize, 4, 8, 12, 20] {
        if desc.len() >= off + 4 {
            let v = u32::from_le_bytes(desc[off..off + 4].try_into().unwrap()) as u64;
            ptrs.push(v);
        }
    }
    for i in 0..8usize {
        if ctx.len() >= i * 4 + 4 {
            let v = u32::from_le_bytes(ctx[i * 4..i * 4 + 4].try_into().unwrap()) as u64;
            if v >= 0x20000000 {
                ptrs.push(v);
            }
        }
    }
    for ptr in ptrs {
        let mem = s.read_bytes(ptr, 0x800).unwrap_or_default();
        out.extend_from_slice(&ptr.to_le_bytes());
        out.extend_from_slice(&(mem.len() as u32).to_le_bytes());
        out.extend_from_slice(&mem);
    }
    let path = format!("{dir}/ic_{f}_{n}.bin");
    let _ = std::fs::write(&path, &out);
    let lr = s.ops.reg_read(reg::LR);
    eprintln!(
        "[icon] f={f} n={n} r0={r0:#x} r1={r1:#x} r2={r2:#x} r3={r3:#x} sp={sp:#x} lr={lr:#x}"
    );
    if n < 6 {
        let mut rets = Vec::new();
        if let Some(st) = s.read_bytes(sp, 0x140) {
            for off in (0..st.len() - 3).step_by(4) {
                let v = u32::from_le_bytes([st[off], st[off + 1], st[off + 2], st[off + 3]]) as u64;
                if (0xc08_0000..0xc7e_a1e8).contains(&v) {
                    rets.push(format!("{v:#x}"));
                }
            }
        }
        eprintln!("[iconstk] f={f} n={n} rets=[{}]", rets.join(","));
    }
}

unsafe extern "C" fn trace_blit_hook(
    _uc: CpuHandle,
    _address: u64,
    _size: u32,
    user_data: *mut c_void,
) {
    if user_data.is_null() {
        return;
    }
    let s = &mut *(user_data as *mut EngineState);
    static SPEC: OnceLock<Option<(u64, u64, u64, u64)>> = OnceLock::new();
    let spec = SPEC.get_or_init(|| {
        let raw = std::env::var("N67_TRACE_BLIT").ok()?;
        let mut it = raw.split(',');
        let start = it.next()?.trim().parse::<u64>().ok()?;
        let end = it.next()?.trim().parse::<u64>().ok()?;
        let cap = it
            .next()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(400);
        let ptr = it
            .next()
            .and_then(|v| u64::from_str_radix(v.trim().trim_start_matches("0x"), 16).ok())
            .unwrap_or(0);
        Some((start, end, cap, ptr))
    });
    let Some((start, end, cap, ptr)) = spec else {
        return;
    };
    let f = s.screen_frames;
    if f < *start || f > *end {
        return;
    }
    if *ptr != 0 && s.ops.reg_read(reg::R3) != *ptr {
        return;
    }
    static N: AtomicU64 = AtomicU64::new(0);
    let n = N.fetch_add(1, Ordering::Relaxed);
    if n >= *cap {
        return;
    }
    let r0 = s.ops.reg_read(reg::R0);
    let r1 = s.ops.reg_read(reg::R1);
    let r2 = s.ops.reg_read(reg::R2);
    let r3 = s.ops.reg_read(reg::R3);
    let sp = s.ops.reg_read(reg::SP);
    let lr = s.ops.reg_read(reg::LR);
    let fmt = s.read_bytes(sp, 1).map(|b| b[0]).unwrap_or(0);
    let obj = s
        .read_bytes(r3, 0x20)
        .map(|b| {
            (0..8)
                .map(|i| {
                    format!(
                        "{:08x}",
                        u32::from_le_bytes([b[i * 4], b[i * 4 + 1], b[i * 4 + 2], b[i * 4 + 3]])
                    )
                })
                .collect::<Vec<_>>()
                .join(",")
        })
        .unwrap_or_default();
    let d1 = s
        .read_bytes(r1, 0x40)
        .map(|b| {
            (0..16)
                .map(|i| {
                    format!(
                        "{:08x}",
                        u32::from_le_bytes([b[i * 4], b[i * 4 + 1], b[i * 4 + 2], b[i * 4 + 3]])
                    )
                })
                .collect::<Vec<_>>()
                .join(",")
        })
        .unwrap_or_default();
    let rect = s
        .read_bytes(r2, 8)
        .map(|b| {
            (0..4)
                .map(|i| i16::from_le_bytes([b[i * 2], b[i * 2 + 1]]).to_string())
                .collect::<Vec<_>>()
                .join(",")
        })
        .unwrap_or_default();
    eprintln!("[blit] f={f} n={n} sp={sp:#x} r0={r0:#x} r1={r1:#x} r2={r2:#x} r3={r3:#x} lr={lr:#x} fmt={fmt} rect=[{rect}] obj=[{obj}] d1=[{d1}]");
}

/// Emulate the 2D engine's colour lookup table (CLUT) for 8bpp indexed
/// images. The guest's software blitter expands each palette index into a
/// 32bpp row as `idx * 0x01010101` (grey), because the emulated hardware does
/// not expose the CLUT the real SoC uses when sampling indexed layers. The
/// guest does load the real 256-entry BGRA palette into PSRAM at
/// 0x3c250ae0 (immediately after the 336*74 index bytes at 0x3c24a9c0).
fn clut_palette(s: &EngineState) -> Option<&[u32; 256]> {
    const PALETTE: u64 = 0x3c25_0ae0;
    // Do not cache a failed lookup: the palette may not be loaded yet on the
    // first hit of the generic blit loops (they already run at frame 265).
    s.clut_palette.get().or_else(|| {
        if std::env::var("N67_CLUT_FIX").as_deref() == Ok("0") {
            return None;
        }
        let raw = s.read_bytes(PALETTE, 1024)?;
        let entry = |k: usize| -> Option<u32> {
            Some(u32::from_le_bytes(raw[k * 4..k * 4 + 4].try_into().ok()?))
        };
        // Signature of the setupwizard.res asset1 palette (little-endian BGRA):
        // white / grey ramp / black / blue ramp.
        if entry(0)? != 0xffff_ffff
            || entry(22)? != 0xff00_0000
            || entry(23)? != 0xff26_55ff
            || entry(47)? != 0xff02_0510
        {
            return None;
        }
        let table = std::array::from_fn(|k| entry(k).unwrap_or(0));
        let _ = s.clut_palette.set(table);
        s.clut_palette.get()
    })
}

fn clut_debug(f: u64, idx: usize, grey: u32, value: u32, dst: u64, src: u64) {
    if std::env::var_os("N67_CLUT_DEBUG").is_some() {
        static HITS: AtomicU64 = AtomicU64::new(0);
        let n = HITS.fetch_add(1, Ordering::Relaxed);
        if n < 12 {
            eprintln!(
                "[clut] f={f} idx={idx:#x} grey={grey:#x} -> {value:#x} dst={dst:#x} src={src:#x}"
            );
        }
    }
}

/// Repair the source row at the two `ldr.w r2,[sl,r5,lsl #2]` sites in the
/// software rasteriser (0xc24e2a4). `sl` (r10) points at the decoded 32bpp
/// row; the loaded word is handed to the pixel-mix callback 0xc2614fc as the
/// BGRA colour. Replacing the grey placeholder in place makes both this
/// path and the big-blit path (0xc24f1f4) paint the real logo.
unsafe extern "C" fn clut_source_hook(
    _uc: CpuHandle,
    _address: u64,
    _size: u32,
    user_data: *mut c_void,
) {
    if user_data.is_null() {
        return;
    }
    let s = &mut *(user_data as *mut EngineState);
    let Some(pal) = clut_palette(s) else {
        return;
    };
    let sl = s.ops.reg_read(reg::R10);
    let col = s.ops.reg_read(reg::R5) as u32 & 0xffff;
    let addr = sl.wrapping_add((col * 4) as u64);
    // Only decoded index rows in the image heap, never the index bytes or
    // unrelated surface headers.
    if !(0x3c24_b000..0x3c3c_0000).contains(&addr) {
        return;
    }
    let Some(raw) = s.read_array::<4>(addr) else {
        return;
    };
    let grey = u32::from_le_bytes(raw);
    let idx = (grey & 0xff) as usize;
    if grey != (idx as u32) * 0x0101_0101 || idx >= pal.len() {
        return;
    }
    let value = pal[idx];
    if value != grey {
        let _ = s.write_u32(addr, value);
        clut_debug(s.screen_frames, idx, grey, value, addr, sl);
    }
}

/// 0xc24f62a is `str r3,[r6,#4]!` inside the imode=5 per-pixel loop of the
/// big blit function: r3 is the 4-byte source pixel and r6 is the destination
/// row buffer (0x3d3670e8, 336*4 bytes, alpha forced to 0xff by 0xc24f632).
/// Same CLUT substitution as clut_source_hook, for the other blit path.
unsafe extern "C" fn clut_fix_hook(
    _uc: CpuHandle,
    _address: u64,
    _size: u32,
    user_data: *mut c_void,
) {
    if user_data.is_null() {
        return;
    }
    let s = &mut *(user_data as *mut EngineState);
    let Some(pal) = clut_palette(s) else {
        return;
    };
    const ROW_BUF: u64 = 0x3d36_70e8;
    const ROW_LEN: u64 = 336 * 4;
    let r3 = s.ops.reg_read(reg::R3) as u32;
    let idx = (r3 & 0xff) as usize;
    // Only touch "index copied to all four bytes" grey placeholders.
    if r3 != (idx as u32) * 0x0101_0101 || idx >= pal.len() {
        return;
    }
    let r6 = s.ops.reg_read(reg::R6);
    let dst = r6.wrapping_add(4);
    if !(ROW_BUF..ROW_BUF + ROW_LEN).contains(&dst) {
        return;
    }
    let lr = s.ops.reg_read(reg::LR);
    if !(0x3c24_0000..0x3c3c_0000).contains(&lr) {
        return;
    }
    let value = pal[idx];
    if value != r3 {
        s.ops.reg_write(reg::R3, value as u64);
        clut_debug(s.screen_frames, idx, r3, value, dst, lr);
    }
}

unsafe extern "C" fn trace_pix_hook(
    _uc: CpuHandle,
    _address: u64,
    _size: u32,
    user_data: *mut c_void,
) {
    if user_data.is_null() {
        return;
    }
    let s = &mut *(user_data as *mut EngineState);
    static SPEC: OnceLock<Option<(u64, u64, u64)>> = OnceLock::new();
    let spec = SPEC.get_or_init(|| {
        let raw = std::env::var("N67_TRACE_PIX").ok()?;
        let mut it = raw.split(',');
        let start = it.next()?.trim().parse::<u64>().ok()?;
        let end = it.next()?.trim().parse::<u64>().ok()?;
        let cap = it
            .next()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(2000);
        Some((start, end, cap))
    });
    let Some((start, end, cap)) = spec else {
        return;
    };
    let f = s.screen_frames;
    if f < *start || f > *end {
        return;
    }
    let r0 = s.ops.reg_read(reg::R0);
    let r1 = s.ops.reg_read(reg::R1);
    let r2 = s.ops.reg_read(reg::R2);
    let r3 = s.ops.reg_read(reg::R3);
    let sp = s.ops.reg_read(reg::SP);
    let args = s.read_bytes(sp, 12).unwrap_or_default();
    let y = if args.len() == 12 {
        u32::from_le_bytes(args[0..4].try_into().unwrap())
    } else {
        0
    };
    let y_lo = std::env::var("N67_PIX_Y_LO")
        .ok()
        .and_then(|v| v.parse::<u32>().ok())
        .unwrap_or(195);
    let y_hi = std::env::var("N67_PIX_Y_HI")
        .ok()
        .and_then(|v| v.parse::<u32>().ok())
        .unwrap_or(285);
    if !(y_lo..=y_hi).contains(&y)
        || (r0 == 0x3d0cc1c4 && std::env::var_os("N67_PIX_ANY").is_none())
    {
        return;
    }
    let (color, alpha) = if args.len() == 12 {
        (u32::from_le_bytes(args[4..8].try_into().unwrap()), args[8])
    } else {
        (0, 0)
    };
    if std::env::var_os("N67_PIX_NONBLACK").is_some() && color == 0xff00_0000 {
        return;
    }
    static N: AtomicU64 = AtomicU64::new(0);
    let n = N.fetch_add(1, Ordering::Relaxed);
    if n >= *cap {
        return;
    }
    eprintln!(
        "[pix] f={f} n={n} r0={r0:#x} base={r1:#x} stride={r2} x={r3} y={y} color={color:#010x} alpha={alpha}"
    );
}

unsafe extern "C" fn trace_draw_hook(
    _uc: CpuHandle,
    address: u64,
    _size: u32,
    user_data: *mut c_void,
) {
    if user_data.is_null() {
        return;
    }
    let s = &mut *(user_data as *mut EngineState);
    if s.screen_frames < 60 {
        return;
    }
    static N: AtomicU64 = AtomicU64::new(0);
    let n = N.fetch_add(1, Ordering::Relaxed);
    if n >= 30000 {
        return;
    }
    let r0 = s.ops.reg_read(reg::R0);
    let r1 = s.ops.reg_read(reg::R1);
    let r2 = s.ops.reg_read(reg::R2);
    let r3 = s.ops.reg_read(reg::R3);
    let sp = s.ops.reg_read(reg::SP);
    let d1 = s
        .read_bytes(r1, 0x20)
        .map(|b| {
            (0..8)
                .map(|i| {
                    format!(
                        "{:08x}",
                        u32::from_le_bytes([b[i * 4], b[i * 4 + 1], b[i * 4 + 2], b[i * 4 + 3]])
                    )
                })
                .collect::<Vec<_>>()
                .join(",")
        })
        .unwrap_or_default();
    let st = s
        .read_bytes(sp, 0x20)
        .map(|b| {
            (0..8)
                .map(|i| {
                    format!(
                        "{:08x}",
                        u32::from_le_bytes([b[i * 4], b[i * 4 + 1], b[i * 4 + 2], b[i * 4 + 3]])
                    )
                })
                .collect::<Vec<_>>()
                .join(",")
        })
        .unwrap_or_default();
    eprintln!(
        "[draw] f={} a={:#x} n={} r0={:#x} r1={:#x} r2={:#x} r3={:#x} sp={:#x} d1=[{}] st=[{}]",
        s.screen_frames, address, n, r0, r1, r2, r3, sp, d1, st
    );
}

unsafe extern "C" fn qmem_hook(
    _uc: CpuHandle,
    _access: i32,
    address: u64,
    size: u32,
    value: i64,
    user_data: *mut c_void,
) {
    if user_data.is_null() {
        return;
    }
    let s = &*(user_data as *const EngineState);
    if !s.touch_debug || s.screen_frames < 60 {
        return;
    }
    let pc = s.ops.reg_read(reg::PC);
    let lr = s.ops.reg_read(reg::LR);
    eprintln!("[qmem] read {address:#010x} size={size} value={value:#x} pc={pc:#x} lr={lr:#x}");
}

unsafe extern "C" fn tick_hook(_uc: CpuHandle, _address: u64, _size: u32, user_data: *mut c_void) {
    if user_data.is_null() {
        return;
    }
    let s = &mut *(user_data as *mut EngineState);
    static TEST_MEM: OnceLock<Option<String>> = OnceLock::new();
    static TEST_FINDQ: OnceLock<bool> = OnceLock::new();
    if let Some(spec) = TEST_MEM.get_or_init(|| std::env::var("N67_TEST_MEM").ok()) {
        static LASTF: AtomicU64 = AtomicU64::new(u64::MAX);
        let f = s.screen_frames;
        if f >= 60 && LASTF.swap(f, Ordering::Relaxed) != f {
            for part in spec.split(',') {
                let mut it = part.split(':');
                let addr = it
                    .next()
                    .and_then(|v| u64::from_str_radix(v.trim().trim_start_matches("0x"), 16).ok());
                let sel = it
                    .next()
                    .and_then(|v| v.trim().parse::<u64>().ok())
                    .unwrap_or(0);
                if let Some(addr) = addr {
                    if f == sel || (sel > 0 && f.is_multiple_of(sel)) {
                        let mut buf = [0u8; 0x40];
                        if s.ops.mem_read(addr, &mut buf).is_ok() {
                            let w: Vec<u32> = (0..0x40 / 4)
                                .map(|i| {
                                    u32::from_le_bytes(buf[i * 4..i * 4 + 4].try_into().unwrap())
                                })
                                .collect();
                            eprintln!("[mem] f={f} addr={addr:#x} words={w:08x?}");
                        }
                    }
                }
            }
        }
    }
    static QPTR_SCANNED: AtomicBool = AtomicBool::new(false);
    static QDUMPED: AtomicBool = AtomicBool::new(false);
    static STATE_DUMPED: AtomicU8 = AtomicU8::new(0);
    if *TEST_FINDQ.get_or_init(|| std::env::var_os("N67_TEST_FINDQ").is_some()) {
        let stage = STATE_DUMPED.load(Ordering::Relaxed);
        if (stage == 0 && s.screen_frames >= 60) || (stage == 1 && s.screen_frames >= 100) {
            STATE_DUMPED.store(stage + 1, Ordering::Relaxed);
            let mut st = [0u8; 0x20];
            if s.ops.mem_read(0x200b_6680 + 0x1b0, &mut st).is_ok() {
                let words: Vec<u32> = (0..0x20 / 4)
                    .map(|j| u32::from_le_bytes(st[j * 4..j * 4 + 4].try_into().unwrap()))
                    .collect();
                eprintln!("[findq] state stage={stage} words={words:08x?}");
            }
            let mut q = [0u8; 0x40];
            if s.ops.mem_read(0x200f_79b0, &mut q).is_ok() {
                let words: Vec<u32> = (0..0x40 / 4)
                    .map(|j| u32::from_le_bytes(q[j * 4..j * 4 + 4].try_into().unwrap()))
                    .collect();
                eprintln!("[findq] queue stage={stage} words={words:08x?}");
            }
            let mut tgt = [0u8; 8];
            if s.ops.mem_read(0x200c_02ec, &mut tgt).is_ok() {
                let p = u32::from_le_bytes(tgt[..4].try_into().unwrap());
                eprintln!("[findq] press target stage={stage} ptr={p:#x}");
                let mut indev = [0u8; 0x40];
                if s.ops
                    .mem_read(s.lvgl_indev.unwrap_or(0x3d00_dfd8), &mut indev)
                    .is_ok()
                {
                    let words: Vec<u32> = (0..0x40 / 4)
                        .map(|j| u32::from_le_bytes(indev[j * 4..j * 4 + 4].try_into().unwrap()))
                        .collect();
                    eprintln!("[findq] indev stage={stage} words={words:08x?}");
                }
            }
        }
    }
    if *TEST_FINDQ.get_or_init(|| std::env::var_os("N67_TEST_FINDQ").is_some())
        && s.screen_frames >= 100
        && !QDUMPED.swap(true, Ordering::Relaxed)
    {
        let mut q = [0u8; 0x80];
        if s.ops.mem_read(0x200f_79b0, &mut q).is_ok() {
            let words: Vec<u32> = (0..0x80 / 4)
                .map(|j| u32::from_le_bytes(q[j * 4..j * 4 + 4].try_into().unwrap()))
                .collect();
            eprintln!("[findq] queue obj: {words:08x?}");
        }
    }
    if *TEST_FINDQ.get_or_init(|| std::env::var_os("N67_TEST_FINDQ").is_some())
        && s.screen_frames >= 100
        && !QPTR_SCANNED.swap(true, Ordering::Relaxed)
    {
        let target = 0x200f_79b0u32;
        for chunk in (0x2000_0000u64..0x2020_0000u64).step_by(0x1_0000) {
            let mut buf = [0u8; 0x1_0000];
            if s.ops.mem_read(chunk, &mut buf).is_err() {
                continue;
            }
            for i in (0..buf.len() - 3).step_by(4) {
                let v = u32::from_le_bytes([buf[i], buf[i + 1], buf[i + 2], buf[i + 3]]);
                if v == target {
                    let at = chunk + i as u64;
                    eprintln!("[findq] pointer to queue at {at:#010x}");
                    let start = at.saturating_sub(0x40);
                    let mut ctx = [0u8; 0xc0];
                    if s.ops.mem_read(start, &mut ctx).is_ok() {
                        let words: Vec<u32> = (0..0xc0 / 4)
                            .map(|j| u32::from_le_bytes(ctx[j * 4..j * 4 + 4].try_into().unwrap()))
                            .collect();
                        eprintln!("[findq] ctx {start:#x}: {words:08x?}");
                    }
                }
            }
        }
    }
    if s.active == ActiveState::Finished {
        s.active = ActiveState::Idle;
        return;
    }
    if s.active != ActiveState::Idle || s.switches < 4 || s.ops.reg_read(reg::PRIMASK) != 0 {
        return;
    }
    if s.force_click_pending
        && s.screen_frames >= 76
        && s.touch_queue.is_empty()
        && !s.touch_work_pending
    {
        s.force_click_pending = false;
        if let Some(target) = s.lvgl_target {
            s.touch_saved = Some(s.read_regs());
            s.touch_work_pending = true;
            let event = std::env::var("N67_FORCE_EVENT")
                .ok()
                .and_then(|v| v.parse::<u64>().ok())
                .unwrap_or(6);
            s.ops.reg_write(reg::R0, target);
            s.ops.reg_write(reg::R1, event);
            s.ops.reg_write(reg::R2, 0);
            s.ops.reg_write(reg::R3, 0);
            s.ops.reg_write(reg::LR, TOUCH_SENTINEL | 1);
            s.ops.reg_write(reg::IPSR, 0);
            s.ops.reg_write(reg::PC, 0xc244041);
            if s.touch_debug {
                eprintln!("[tick] force LVGL event {event} to {target:#x}");
            }
            return;
        }
    }
    if s.force_release_pending
        && s.screen_frames >= 76
        && s.touch_queue.is_empty()
        && !s.touch_work_pending
    {
        s.force_release_pending = false;
        s.touch_saved = Some(s.read_regs());
        s.touch_work_pending = true;
        let indev = s.lvgl_indev.unwrap_or(0);
        s.ops.reg_write(reg::R0, indev);
        s.ops.reg_write(reg::LR, TOUCH_SENTINEL | 1);
        s.ops.reg_write(reg::IPSR, 0);
        s.ops.reg_write(reg::PC, 0xc23cea1);
        if s.touch_debug {
            eprintln!("[tick] force LVGL release handler");
        }
        return;
    }
    if s.force_indev_pending
        && s.screen_frames >= 100
        && s.touch_queue.is_empty()
        && !s.touch_work_pending
    {
        s.force_indev_pending = false;
        s.touch_saved = Some(s.read_regs());
        s.touch_work_pending = true;
        s.ops.reg_write(reg::R0, 0);
        // Keep the current SP: LVGL indev callback uses stack-local buffers.
        s.ops.reg_write(reg::LR, TOUCH_SENTINEL | 1);
        s.ops.reg_write(reg::IPSR, 0);
        s.ops.reg_write(reg::PC, 0xc436669);
        if s.touch_debug {
            eprintln!("[tick] force LVGL indev callback");
        }
        return;
    }
    if s.wake_pending && s.read_array::<1>(0x200b7229) == Some([0]) {
        s.wake_pending = false;
        s.touch_work_pending = false;
    }
    if s.screen_frames >= 4 && !s.touch_queue.is_empty() && !s.touch_work_pending {
        if s.touch_debug {
            let return_pc = s
                .read_array::<4>(0x2008_29e4)
                .map(u32::from_le_bytes)
                .unwrap_or(0);
            eprintln!(
                "[tick] inject work pointer=({},{},{}) seen={:?} stack_return_pc={:#010x}",
                s.pointer.x, s.pointer.y, s.pointer.pressed, s.touch_seen, return_pc
            );
        }
        s.touch_seen = Some(s.pointer);
        s.touch_work_pending = true;
        s.touch_saved = Some(s.read_regs());
        static DIRECT_PARSER: OnceLock<bool> = OnceLock::new();
        let direct_parser =
            *DIRECT_PARSER.get_or_init(|| std::env::var_os("N67_TEST_DIRECT_PARSER").is_some());
        if direct_parser {
            // Call the touch parser directly instead of the work-function
            // dispatch chain (which never reached the parser in probing).
            s.ops.reg_write(reg::R0, 0x200b7110);
            s.ops.reg_write(reg::SP, 0x200829e8);
            s.ops.reg_write(reg::LR, TOUCH_SENTINEL | 1);
            s.ops.reg_write(reg::IPSR, 0);
            s.ops.reg_write(reg::PC, 0xc0e26b9);
        } else {
            s.ops.reg_write(reg::R0, 0);
            s.ops.reg_write(reg::SP, 0x200829e8);
            s.ops.reg_write(reg::LR, TOUCH_SENTINEL | 1);
            s.ops.reg_write(reg::IPSR, 0);
            s.ops.reg_write(reg::PC, 0xc0e2999);
        }
        return;
    }
    s.clocks[0].interrupt();
    let mut frame = s.read_regs();
    frame[10] = 0xffff_ffe9;
    let address = frame[0].wrapping_sub(216) as u64;
    s.active = ActiveState::Scheduled(address);
    s.idle_irq();
    let _ = s.write_reg_frame(address, &frame);
    s.ops.reg_write(reg::R0, 62);
    s.ops.reg_write(reg::R1, address);
    s.ops.reg_write(reg::SP, 0x200829e8);
    s.ops.reg_write(reg::LR, 0xc504315);
    s.ops.reg_write(reg::IPSR, 62);
    s.ops.reg_write(reg::PC, 0xc0f1ccd);
}

// ---- MMIO callbacks ------------------------------------------------------

unsafe extern "C" fn timer_read(
    _uc: CpuHandle,
    offset: u64,
    _size: u32,
    user_data: *mut c_void,
) -> u64 {
    if user_data.is_null() {
        return 0;
    }
    let context = &*(user_data as *const TimerContext);
    let s = &mut *context.state;
    u64::from(s.clocks[context.index].read(offset as usize, s.timer_step))
}

unsafe extern "C" fn timer_write(
    _uc: CpuHandle,
    offset: u64,
    _size: u32,
    value: u64,
    user_data: *mut c_void,
) {
    if user_data.is_null() {
        return;
    }
    let context = &*(user_data as *const TimerContext);
    let s = &mut *context.state;
    s.clocks[context.index].write(offset as usize, value as u32);
}

unsafe extern "C" fn spi_read(
    _uc: CpuHandle,
    offset: u64,
    _size: u32,
    user_data: *mut c_void,
) -> u64 {
    if user_data.is_null() {
        return 0;
    }
    let s = &mut *(user_data as *mut EngineState);
    if offset == 12 {
        if s.queue.is_empty() {
            3
        } else {
            7
        }
    } else if offset == 8 {
        s.queue.pop_front().unwrap_or(0)
    } else {
        s.spi.get(&offset).copied().unwrap_or(0)
    }
}

unsafe extern "C" fn spi_write(
    _uc: CpuHandle,
    offset: u64,
    _size: u32,
    value: u64,
    user_data: *mut c_void,
) {
    if user_data.is_null() {
        return;
    }
    let s = &mut *(user_data as *mut EngineState);
    if offset == 8 {
        s.packets.push_back(value);
        if s.packets.len() > 3 {
            s.packets.pop_front();
        }
        let index = ((value >> 18) & 0xff) as u8;
        if value & (1 << 26) != 0 {
            let mut analog = s.analog.get(&index).copied().unwrap_or(0);
            if index == 0xfc {
                analog |= 0x800;
            }
            s.queue.push_back(analog << 2);
        } else {
            s.analog.insert(index, (value >> 2) & 0xffff);
        }
    }
    s.spi.insert(offset, value);
}

unsafe extern "C" fn flash_read(
    _uc: CpuHandle,
    offset: u64,
    _size: u32,
    user_data: *mut c_void,
) -> u64 {
    if user_data.is_null() {
        return 0;
    }
    let s = &mut *(user_data as *mut EngineState);
    if offset == 12 {
        (16 << 9) | ((s.rx.len() as u64) << 4)
    } else if offset == 16 && !s.rx.is_empty() {
        s.rx.pop_front().unwrap_or(0) as u64
    } else {
        s.flash.get(&offset).copied().unwrap_or(0)
    }
}

unsafe extern "C" fn flash_write(
    _uc: CpuHandle,
    offset: u64,
    _size: u32,
    value: u64,
    user_data: *mut c_void,
) {
    if user_data.is_null() {
        return;
    }
    let s = &mut *(user_data as *mut EngineState);
    s.flash.insert(offset, value);
    if offset == 0 {
        s.rx.clear();
        if value & 0xff == 159 {
            if value >> 13 == 6 {
                s.rx.extend([0xcc, 0x88, 0x66, 0x00, 0x11, 0x88]);
            } else {
                s.rx.extend([0xc8, 0x60, 0x18]);
            }
        } else if value >> 8 != 0 {
            let count = ((value >> 8) & 31).min(16) as usize;
            s.rx.extend(std::iter::repeat_n(0, count));
        }
    }
}

unsafe extern "C" fn ps_read(
    _uc: CpuHandle,
    offset: u64,
    _size: u32,
    user_data: *mut c_void,
) -> u64 {
    if user_data.is_null() {
        return 0;
    }
    let s = &mut *(user_data as *mut EngineState);
    if offset == 0x18 && s.ps.get(&4).copied().unwrap_or(0) == 2 {
        s.reads += 1;
        let address = s.ps.get(&8).copied().unwrap_or(0) as usize;
        if let Some(bytes) = s.psram.get(address..address + 4) {
            return u32::from_le_bytes(bytes.try_into().unwrap()) as u64;
        }
        return 0;
    }
    s.ps.get(&offset).copied().unwrap_or(0)
}

unsafe extern "C" fn ps_write(
    _uc: CpuHandle,
    offset: u64,
    _size: u32,
    value: u64,
    user_data: *mut c_void,
) {
    if !user_data.is_null() {
        (&mut *(user_data as *mut EngineState))
            .ps
            .insert(offset, value);
    }
}

unsafe extern "C" fn nand_read_mmio(
    _uc: CpuHandle,
    offset: u64,
    _size: u32,
    user_data: *mut c_void,
) -> u64 {
    if user_data.is_null() {
        return 0;
    }
    let s = &mut *(user_data as *mut EngineState);
    if offset == 12 {
        (16 << 9) | ((s.fifo.len() as u64) << 4)
    } else if offset == 16 && !s.fifo.is_empty() {
        s.fifo.pop_front().unwrap_or(0) as u64
    } else {
        s.nand.get(&offset).copied().unwrap_or(0)
    }
}

unsafe extern "C" fn nand_write_mmio(
    _uc: CpuHandle,
    offset: u64,
    _size: u32,
    value: u64,
    user_data: *mut c_void,
) {
    if user_data.is_null() {
        return;
    }
    let s = &mut *(user_data as *mut EngineState);
    s.nand.insert(offset, value);
    if offset == 0 {
        if value & 0xff == 19 {
            s.page_reads += 1;
        }
        s.last_transfer = LastTransfer::Nand(value);
        s.fifo.clear();
        if value & 0xff == 159 {
            let id = s.firmware.profile.nand_id;
            s.fifo.extend([0xc8, id, 0xc8]);
        } else {
            let count = ((value >> 13) & 31).min(16) as usize;
            s.fifo.extend(std::iter::repeat_n(0, count));
        }
    }
}

unsafe extern "C" fn controller_read(
    _uc: CpuHandle,
    offset: u64,
    _size: u32,
    user_data: *mut c_void,
) -> u64 {
    if user_data.is_null() {
        return 0;
    }
    let controller = &mut *(user_data as *mut ControllerState);
    if offset == 12 {
        if controller.pending_reads == 0 { 3 } else { 7 }
    } else if offset == 8 {
        controller.pending_reads = controller.pending_reads.saturating_sub(1);
        0
    } else {
        controller.ctrl.get(&offset).copied().unwrap_or(0)
    }
}

unsafe extern "C" fn controller_write(
    _uc: CpuHandle,
    offset: u64,
    _size: u32,
    value: u64,
    user_data: *mut c_void,
) {
    if user_data.is_null() {
        return;
    }
    let controller = &mut *(user_data as *mut ControllerState);
    if offset == 8 {
        controller.pending_reads += 1;
    }
    controller.ctrl.insert(offset, value);
}

// ---- Image construction helpers -----------------------------------------

fn load_nor(firmware_path: &Path, firmware: &[u8], board: Board) -> Result<Box<[u8]>, String> {
    use std::borrow::Cow;

    let mut chips = BTreeSet::new();
    chips.insert(firmware_path.to_path_buf());
    if let Some(parent) = firmware_path.parent().filter(|_| board == Board::N67) {
        collect_vela_chips(parent, &mut chips);
    }
    let mut placements = Vec::new();
    for path in chips {
        let raw = if path == firmware_path {
            Cow::Borrowed(firmware)
        } else {
            let bytes = fs::read(&path)
                .map_err(|error| format!("read chip {}: {}", path.display(), error))?;
            Cow::Owned(bytes)
        };
        if raw.len() < 104 {
            continue;
        }
        let entry = u32::from_le_bytes(raw[100..104].try_into().unwrap()) as i64;
        let offset = entry - 21 - 0xc000000i64;
        if offset < 0 || offset as usize >= NOR_SIZE {
            continue;
        }
        let start = offset as usize;
        let count = raw.len().min(NOR_SIZE - start);
        placements.push((start..start + count, raw));
    }
    // The resident allocation only covers written bytes; the erased tail is
    // served from shared 0xff pages by map_flash, saving ~20 MB of RAM.
    let extent = placements
        .iter()
        .map(|(range, _)| range.end)
        .max()
        .unwrap_or(0);
    let resident = extent.next_multiple_of(BUS_PAGE).clamp(BUS_PAGE, NOR_SIZE);
    let mut nor = vec![0xffu8; resident].into_boxed_slice();
    for (range, raw) in placements {
        nor[range.clone()].copy_from_slice(&raw[..range.len()]);
    }
    Ok(nor)
}

fn collect_vela_chips(directory: &Path, output: &mut BTreeSet<PathBuf>) {
    let Ok(entries) = fs::read_dir(directory) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_vela_chips(&path, output);
        } else if path
            .file_name()
            .and_then(|name| name.to_str())
            .map(|name| name.starts_with("vela") && name.ends_with(".bin"))
            .unwrap_or(false)
        {
            output.insert(path);
        }
    }
}

fn find_seed_root(firmware_path: &Path) -> Option<PathBuf> {
    let mut current = firmware_path.parent();
    for _ in 0..3 {
        current = current.and_then(Path::parent);
    }
    current.map(|guest| guest.join("data_seed"))
}

fn build_nand(root: &Path) -> Result<Vec<u8>, String> {
    let mut paths = Vec::new();
    collect_all_paths(root, &mut paths)?;
    paths.sort();
    let mut image = Vec::new();
    let mut parents = HashMap::new();
    parents.insert(root.to_path_buf(), 1u32);

    for (index, path) in paths.into_iter().enumerate() {
        let oid = 257u32 + index as u32;
        let directory = path.is_dir();
        let parent = path
            .parent()
            .and_then(|parent| parents.get(parent))
            .copied()
            .ok_or_else(|| format!("missing NAND parent for {}", path.display()))?;
        let mut header = [0u8; 512];
        header[0..4].copy_from_slice(&(if directory { 3u32 } else { 1u32 }).to_le_bytes());
        header[4..8].copy_from_slice(&parent.to_le_bytes());
        header[8..10].copy_from_slice(&0xffffu16.to_le_bytes());
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        let name_bytes = name.as_bytes();
        let name_len = name_bytes.len().min(502);
        header[10..10 + name_len].copy_from_slice(&name_bytes[..name_len]);
        let mode = if directory { 0o40755u32 } else { 0o100644u32 };
        header[268..272].copy_from_slice(&mode.to_le_bytes());
        let size = if directory {
            0u64
        } else {
            fs::metadata(&path)
                .map_err(|e| format!("metadata {}: {}", path.display(), e))?
                .len()
        };
        header[292..296].copy_from_slice(&(size as u32).to_le_bytes());
        nand_put(&mut image, oid, &header, 0)?;
        if directory {
            parents.insert(path, oid);
        } else {
            let mut file =
                fs::File::open(&path).map_err(|e| format!("open {}: {}", path.display(), e))?;
            let mut buffer = [0u8; DATA];
            let mut chunk_index = 1u32;
            loop {
                let read = file
                    .read(&mut buffer)
                    .map_err(|e| format!("read {}: {}", path.display(), e))?;
                if read == 0 {
                    break;
                }
                nand_put(&mut image, oid, &buffer[..read], chunk_index)?;
                chunk_index += 1;
            }
        }
    }
    if image.len() > SYSTEM_PAGES * PAGE {
        return Err("system partition overflow".into());
    }
    Ok(image)
}

fn collect_all_paths(root: &Path, output: &mut Vec<PathBuf>) -> Result<(), String> {
    let entries =
        fs::read_dir(root).map_err(|e| format!("read directory {}: {}", root.display(), e))?;
    for entry in entries {
        let entry = entry.map_err(|e| format!("read directory entry: {}", e))?;
        let path = entry.path();
        if path.is_dir() {
            output.push(path.clone());
            collect_all_paths(&path, output)?;
        } else {
            output.push(path);
        }
    }
    Ok(())
}

fn nand_put(image: &mut Vec<u8>, oid: u32, data: &[u8], chunk: u32) -> Result<(), String> {
    let sequence = 0x1000u32 + (image.len() / (64 * PAGE)) as u32;
    let count = data.len().min(DATA);
    image.reserve(PAGE);
    image.extend_from_slice(&data[..count]);
    image.extend(std::iter::repeat_n(0xffu8, DATA - count));
    image.extend_from_slice(&sequence.to_le_bytes());
    image.extend_from_slice(&oid.to_le_bytes());
    image.extend_from_slice(&chunk.to_le_bytes());
    let length = if chunk == 0 {
        0xffffu32
    } else {
        data.len() as u32
    };
    image.extend_from_slice(&length.to_le_bytes());
    if image.len() > SYSTEM_PAGES * PAGE {
        return Err("system partition overflow".into());
    }
    Ok(())
}

fn hex_string(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        output.push(HEX[(byte >> 4) as usize] as char);
        output.push(HEX[(byte & 0x0f) as usize] as char);
    }
    output
}

fn panic_message(payload: Box<dyn Any + Send>) -> String {
    if let Some(message) = payload.downcast_ref::<String>() {
        message.clone()
    } else if let Some(message) = payload.downcast_ref::<&str>() {
        (*message).to_string()
    } else {
        "unknown panic".into()
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn display_buffers_must_fit_entirely_in_one_region() {
        use super::*;
        for (base, size, offset) in [
            (0x2000_0000u64, RAM_SIZE, framebuffer_ram_offset as fn(u64) -> Option<usize>),
            (0x3c00_0000, PSRAM_SIZE, framebuffer_psram_offset),
        ] {
            let last = size - FRAME_BYTES;
            assert_eq!(offset(base - 1), None);
            assert_eq!(offset(base), Some(0));
            assert_eq!(offset(base + last as u64), Some(last));
            assert_eq!(offset(base + last as u64 + 1), None);
            assert_eq!(offset(u64::MAX), None);
        }
    }

    #[test]
    fn file_nand_source_reads_across_pages_and_removes_temp_file() {
        use std::io::Write;
        let collision = super::NAND_CACHE_PAGES * super::PAGE;
        let mut bytes = vec![0xff; collision + 17];
        bytes[..8].copy_from_slice(b"-rom1fs-");
        bytes[collision..].fill(0x42);
        for (index, byte) in bytes.iter_mut().enumerate().skip(super::PAGE - 4).take(12) {
            *byte = index as u8;
        }
        let mut source = super::NandSource::generate_in(&std::env::temp_dir(), |file| {
            file.write_all(&bytes).map_err(|e| e.to_string())
        }).unwrap();
        let super::NandBacking::File { cleanup: Some(path), .. } = &source.0 else { unreachable!() };
        let path = path.clone();
        assert_eq!(source.len(), bytes.len() as u64);
        assert!(source.starts_with(b"-rom1fs-"));
        let mut output = [0; 20];
        assert_eq!(source.read_at((super::PAGE - 4) as u64, &mut output[..12]).unwrap(), 12);
        assert_eq!(&output[..12], &bytes[super::PAGE - 4..super::PAGE + 8]);
        assert_eq!(source.read_at(0, &mut output[..8]).unwrap(), 8);
        assert_eq!(&output[..8], b"-rom1fs-");
        output.fill(0);
        assert_eq!(source.read_at(collision as u64, &mut output).unwrap(), 17);
        assert_eq!(&output[..17], &[0x42; 17]);
        assert_eq!(&output[17..], &[0; 3]);
        assert_eq!(source.read_at(0, &mut output[..8]).unwrap(), 8);
        assert_eq!(&output[..8], b"-rom1fs-");
        drop(source);
        assert!(!path.exists());
    }

    #[test]
    fn timer_channels_reload_wrap_and_preserve_other_offsets() {
        let mut timer = TimerRegisters::new();
        timer.write(0, 3);
        timer.write(32, 128);
        timer.write(5, 7);
        timer.write(4095, 42);
        assert_eq!(timer.read(4, 4), u32::MAX);
        assert_eq!(timer.read(36, 32), 96);
        timer.interrupt();
        assert_eq!(timer.read(36, 1), u32::MAX);
        assert_eq!(timer.read(52, 32), 1);
        assert_eq!(timer.read(32, 32), 128);
        assert_eq!(timer.read(4, 2), u32::MAX - 2);
        assert_eq!(timer.read(5, 1), 7);
        assert_eq!(timer.read(4095, 32), 42);
    }

    #[test]
    fn nand_write_overlay_and_block_erase_preserve_backing() {
        let mut source = NandSource::from_bytes(vec![0x31; PAGE]);
        let mut data_pages = HashMap::new();
        let mut output = [0; 4];
        data_pages.insert(1, vec![0x72; PAGE].into());
        data_pages.insert(64, vec![0x19; PAGE].into());
        read_nand(&mut source, &data_pages, (PAGE - 2) as u64, &mut output).unwrap();
        assert_eq!(output, [0x31, 0x31, 0x72, 0x72]);
        erase_nand_overlays(&mut data_pages, 0);
        read_nand(&mut source, &data_pages, (PAGE - 2) as u64, &mut output).unwrap();
        assert_eq!(output, [0x31, 0x31, 0xff, 0xff]);
        assert_eq!(data_pages[&64].data[0], 0x19);
    }

    #[test]
    fn snapshot_pitch_accounts_for_descriptor_format_and_padding() {
        assert_eq!(snapshot_pitch(4, 0x770000, 240, 720, 230), Some(240));
        assert_eq!(snapshot_pitch(5, 0x10000, 230, 960, 230), Some(240));
        assert_eq!(snapshot_pitch(5, 0x10000, 240, 960, 230), Some(240));
        assert_eq!(snapshot_pitch(5, 0x10000, 96, 384, 96), Some(96));
        for stride in [916, 959, (ICON_MAX_W + 1) * 4] {
            assert_eq!(snapshot_pitch(5, 0x10000, 230, stride, 230), None);
        }
    }

    #[test]
    fn lcd_halves_share_one_live_frame_base() {
        let base = 0x2000_0000;
        let lower = base + (FRAME_BYTES / 2) as u64;
        assert_eq!(lcd_half_offset(base), Some(0));
        assert_eq!(lower - lcd_half_offset(lower).unwrap(), base);
        for src in [0, base + 1, lower + 1] {
            assert_eq!(lcd_half_offset(src), None);
        }
    }

    #[test]
    fn snapshot_removes_alignment_without_shifting_rows() {
        let mut pixels = vec![0; 240 * 328 * 4];
        for (y, row) in pixels.as_chunks_mut::<{ 240 * 4 }>().0.iter_mut().enumerate() {
            row[..230 * 4].fill((y % 255 + 1) as u8);
        }
        assert!(compact_snapshot(&mut pixels, 230, 240));
        assert_eq!(pixels.len(), 230 * 328 * 4);
        for (y, row) in pixels.as_chunks::<{ 230 * 4 }>().0.iter().enumerate() {
            assert!(row.iter().all(|&v| v == (y % 255 + 1) as u8));
        }
        assert!(!compact_snapshot(&mut pixels, 230, 229));
    }

    #[test]
    fn indexed_icons_preserve_alpha_and_ignore_row_padding() {
        let mut palette = [0; 1024];
        palette[4..8].copy_from_slice(&[95, 95, 95, 95]);
        palette[1020..].copy_from_slice(&[17, 34, 51, 255]);
        let image = super::expand_indexed_icon(&[0, 1, 255, 255, 0, 1], &palette, 2, 2, 3).unwrap();
        assert_eq!(
            image,
            [0, 0, 0, 0, 255, 255, 255, 95, 17, 34, 51, 255, 0, 0, 0, 0]
        );
    }

    #[test]
    fn indexed_surfaces_cover_full_watchface_layers() {
        let width = 336;
        let height = 210;
        let stride = 336;
        let mut palette = [0; 1024];
        palette[4..8].copy_from_slice(&[7, 19, 31, 255]);
        let mut indices = vec![0; stride * height];
        indices[1] = 1;
        let image = super::expand_indexed_icon(&indices, &palette, width, height, stride).unwrap();
        assert_eq!(image.len(), width * height * 4);
        assert_eq!(&image[..8], &[0, 0, 0, 0, 7, 19, 31, 255]);
    }

    #[test]
    fn indexed_icons_reject_truncated_or_invalid_surfaces() {
        let palette = [0; 1024];
        for (w, h, stride) in [(2, 2, 1), (0, 2, 2), (1, 0, 1), (2, 3, 2), (1, 1, 129)] {
            assert!(super::expand_indexed_icon(&[0; 4], &palette, w, h, stride).is_none());
        }
        assert!(super::expand_indexed_icon(&[0; 4], &palette[..1023], 2, 2, 2).is_none());
    }

    #[test]
    fn custom_realtime_advances_at_wall_speed_across_minute_boundary() {
        let start = Instant::now() - Duration::from_millis(3250);
        let spec = realtime_spec(Some((1_767_225_657, start)));
        let seconds = i64::from_le_bytes(spec[..8].try_into().unwrap());
        let nanos = u32::from_le_bytes(spec[8..].try_into().unwrap());
        assert_eq!(seconds, 1_767_225_660);
        assert!((250_000_000..1_000_000_000).contains(&nanos));
    }

    #[test]
    fn host_realtime_returns_current_unix_time_in_guest_layout() {
        let before = SystemTime::now();
        let spec = realtime_spec(None);
        let seconds = u64::from_le_bytes(spec[..8].try_into().unwrap());
        let nanos = u32::from_le_bytes(spec[8..].try_into().unwrap());
        let actual = UNIX_EPOCH + Duration::new(seconds, nanos);
        assert!(actual >= before && actual <= SystemTime::now());
    }

    #[test]
    fn battery_topic_uses_native_level_and_preserves_charge_state() {
        for (input, expected) in [(0, 0), (37, 37), (100, 100), (255, 100)] {
            let msg = battery_message(input, false);
            assert_eq!(msg.len(), 32);
            assert_eq!(msg[8..12], [0; 4]);
            assert_eq!(msg[16..20], [expected, 0, 0, 0]);
            assert_eq!(msg[20..24], 25_i32.to_le_bytes());
        }
        assert_eq!(battery_message(80, true)[8..12], [1, 0, 0, 0]);
    }

    #[test]
    fn bgr_surface_blend_matches_guest_opacity_and_mask() {
        let mut pixel = [10, 20, 30];
        let src = [210, 120, 230, 255];
        blend_pixel(&mut pixel, &src, 255, Some(0));
        assert_eq!(pixel, [10, 20, 30]);
        blend_pixel(&mut pixel, &src, 255, Some(129));
        assert_eq!(pixel, [110, 70, 130]);
        blend_pixel(&mut pixel, &src, 255, None);
        assert_eq!(pixel, [210, 120, 230]);
    }

    #[test]
    fn battery_percentage_maps_to_a_clamped_li_ion_voltage() {
        assert_eq!(super::battery_voltage_uv(0), 3_300_000);
        assert_eq!(super::battery_voltage_uv(50), 3_750_000);
        assert_eq!(super::battery_voltage_uv(100), 4_200_000);
        assert_eq!(super::battery_voltage_uv(255), 4_200_000);
    }

    #[test]
    fn simulated_charging_advances_once_per_interval_and_stops_at_full() {
        assert_eq!(super::simulated_charge_percent(40, Duration::from_secs(4)), 40);
        assert_eq!(super::simulated_charge_percent(40, Duration::from_secs(14)), 42);
        assert_eq!(super::simulated_charge_percent(99, Duration::from_secs(30)), 100);
        assert_eq!(super::simulated_charge_percent(100, Duration::from_secs(30)), 100);
    }

    #[test]
    fn lcd_never_combines_different_pages_or_orphan_halves() {
        let mut lcd = super::LcdTransfer::default();
        let half = super::FRAME_BYTES / 2;
        let src = 0x2000_0000;
        let a = super::BOOT_DISPLAY_BASE;
        let b = a + super::FRAME_BYTES as u64;
        let h = half as u64;
        assert!(lcd.accept(a, src, vec![1; half]).is_none());
        assert!(lcd.accept(b + h, src + h, vec![2; half]).is_none());
        assert!(lcd.accept(a, src, vec![3; half]).is_none());
        assert!(lcd.accept(b, src, vec![4; half]).is_none());
        let frame = lcd.accept(b + h, src + h, vec![5; half]).unwrap();
        assert_eq!(frame.len(), super::FRAME_BYTES);
        assert!(frame[..half].iter().all(|v| *v == 4));
        assert!(frame[half..].iter().all(|v| *v == 5));
        assert!(lcd.accept(b + h, src + h, vec![6; half]).is_none());
        assert!(lcd.accept_slice(b, src, &vec![7; half]).is_none());
        let frame = lcd.accept_slice(b + h, src + h, &vec![8; half]).unwrap();
        assert_eq!(frame.len(), super::FRAME_BYTES);
        assert!(frame[..half].iter().all(|v| *v == 7));
        assert!(frame[half..].iter().all(|v| *v == 8));
    }

    #[test]
    fn psram_slice_borrows_all_four_aliases_and_rejects_out_of_range() {
        let psram = vec![0x5au8; 64];
        for alias in [0x1800_0000u64, 0x1c00_0000, 0x3800_0000, 0x3c00_0000] {
            assert_eq!(super::psram_slice(&psram, alias + 8, 16), Some(&psram[8..24]));
            assert_eq!(super::psram_slice(&psram, alias + 60, 8), None);
        }
        assert_eq!(super::psram_slice(&psram, 0x2000_0000, 4), None);
    }
    fn test_matrix() -> Vec<u8> {
        let mut bits = vec![0; 1 + (41usize * 41).div_ceil(8)];
        bits[0] = 41;
        for i in 0..41 * 41 {
            if i < 41 || i % 3 == 0 {
                bits[1 + i / 8] |= 1 << (i % 8);
            }
        }
        bits
    }

    #[test]
    fn qr_repair_preserves_watchface_gradients_and_app_icons() {
        let mut frame = vec![0; super::FRAME_BYTES];
        // Bright strokes on black and a saturated icon also match the old
        // whole-frame palette statistics, including during a horizontal swipe.
        for y in 8..472 {
            for x in 8..32 {
                super::fill_rgb(&mut frame, x, y, [255, 210 + (y / 11) as u8, 220]);
            }
        }
        for y in 100..145 {
            for x in 260..305 {
                super::fill_rgb(&mut frame, x, y, [39, 122, 247]);
            }
        }
        let before = frame.clone();
        assert!(!super::repair_qrcode(&mut frame, &test_matrix()));
        assert!(frame == before, "non-card pixels changed");
    }

    #[test]
    fn qr_repair_only_changes_the_corrupted_card() {
        let mut frame = vec![0; super::FRAME_BYTES];
        for y in 40..246 {
            for x in 65..=270 {
                let color = if y == 48 && x % 2 == 0 { [36, 125, 240] } else { [255; 3] };
                super::fill_rgb(&mut frame, x, y, color);
            }
        }
        super::fill_rgb(&mut frame, 30, 120, [39, 122, 247]);
        super::fill_rgb(&mut frame, 160, 310, [210; 3]);
        let original = frame.clone();
        assert!(!super::repair_qrcode(&mut frame, &[]));
        assert!(!super::repair_qrcode(&mut frame, &[41, 0]));
        assert_eq!(frame, original);
        assert!(super::repair_qrcode(&mut frame, &test_matrix()));
        assert_eq!(super::pixel_rgb(&frame, 86, 61), [0; 3]);
        assert_eq!(super::pixel_rgb(&frame, 86, 65), [255; 3]);
        assert_eq!(super::pixel_rgb(&frame, 100, 48), [255; 3]);
        assert_eq!(super::pixel_rgb(&frame, 65, 120), [255; 3]);
        assert_eq!(super::pixel_rgb(&frame, 30, 120), [39, 122, 247]);
        assert_eq!(super::pixel_rgb(&frame, 160, 310), [210; 3]);
    }

    #[test]
    fn qr_repair_ignores_an_intact_matrix_beside_colored_content() {
        let mut frame = vec![0; super::FRAME_BYTES];
        for y in 40..246 {
            for x in 65..=270 {
                if !(80..=255).contains(&x) || (x / 4 + y / 4) % 2 == 0 {
                    let gray = if x < 70 { 240 } else { 255 };
                    super::fill_rgb(&mut frame, x, y, [gray; 3]);
                }
            }
        }
        for y in 300..340 {
            for x in 100..140 {
                super::fill_rgb(&mut frame, x, y, [254, 209, 210]);
            }
        }
        let before = frame.clone();
        assert!(!super::repair_qrcode(&mut frame, &test_matrix()));
        assert!(frame == before, "intact matrix or adjacent content changed");
    }

    #[test]
    fn noisy_qr_card_stays_aligned_when_clipped() {
        let render = |top: isize| {
            let mut frame = vec![0; super::FRAME_BYTES];
            for row in 0..206 {
                let y = (top + row) as usize;
                if y >= super::FRAME_HEIGHT {
                    continue;
                }
                for x in 65..=270 {
                    if !(10..15).contains(&row) || x % 2 == 0 {
                        super::fill_rgb(&mut frame, x, y, [230; 3]);
                    }
                }
            }
            assert!(super::repair_qrcode(&mut frame, &test_matrix()));
            frame
        };
        let stride = super::FRAME_WIDTH * 3;
        let full = render(0);
        // 164px of ink centered in a 206px card with 21px clear on each side.
        for x in 65..271 {
            let p = super::pixel_rgb(&full, x, 21);
            if !(86..250).contains(&x) {
                assert_eq!(p, [255; 3]);
            } else if !(114..222).contains(&x) {
                assert_eq!(p, [0; 3]);
            }
        }
        assert_eq!(
            &render(-12)[..194 * stride],
            &full[12 * stride..206 * stride]
        );
        assert_eq!(&render(400)[400 * stride..], &full[..80 * stride]);
    }
    use super::*;

    fn report(event: u8, x: i32, y: i32) -> TouchReport {
        TouchReport { event, x, y }
    }

    #[test]
    fn burst_down_move_up_is_preserved_in_order() {
        let mut queue = TouchQueue::default();
        queue.push(report(0x02, 10, 20));
        queue.push(report(0x04, 30, 40));
        queue.push(report(0x08, 50, 60));

        assert_eq!(queue.pop_front(), Some(report(0x02, 10, 20)));
        assert_eq!(queue.pop_front(), Some(report(0x04, 30, 40)));
        assert_eq!(queue.pop_front(), Some(report(0x08, 50, 60)));
        assert!(queue.is_empty());
    }

    #[test]
    fn consecutive_moves_are_preserved_for_scroll_gestures() {
        let mut queue = TouchQueue::default();
        queue.push(report(0x02, 10, 20));
        queue.push(report(0x04, 30, 40));
        queue.push(report(0x04, 50, 60));
        queue.push(report(0x08, 50, 60));

        assert_eq!(queue.pop_front(), Some(report(0x02, 10, 20)));
        assert_eq!(queue.pop_front(), Some(report(0x04, 30, 40)));
        assert_eq!(queue.pop_front(), Some(report(0x04, 50, 60)));
        assert_eq!(queue.pop_front(), Some(report(0x08, 50, 60)));
        assert!(queue.is_empty());
    }

    #[test]
    fn repeated_pixel_does_not_delay_drag_or_hide_reversal() {
        let mut queue = TouchQueue::default();
        for x in [20, 20, 20, 40, 100, 60] {
            queue.push(report(4, x, 120));
        }
        queue.sample_drag(Some((20, 120)));
        assert_eq!(queue.pop_front(), Some(report(4, 100, 120)));
        assert_eq!(queue.pop_front(), Some(report(4, 60, 120)));
    }

    #[test]
    fn slow_controller_catches_up_without_losing_reversals_or_next_press() {
        let mut queue = TouchQueue::default();
        for y in [350, 300, 200, 100, 140, 180] {
            queue.push(report(4, 168, y));
        }
        queue.push(report(8, 168, 180));
        queue.push(report(2, 168, 300));
        queue.sample_drag(Some((168, 370)));
        assert_eq!(queue.pop_front(), Some(report(4, 168, 100)));
        queue.sample_drag(Some((168, 100)));
        assert_eq!(queue.pop_front(), Some(report(4, 168, 180)));
        assert_eq!(queue.pop_front(), Some(report(8, 168, 180)));
        assert_eq!(queue.pop_front(), Some(report(2, 168, 300)));
    }

    #[test]
    fn overflow_evicts_move_before_press_or_release() {
        let mut queue = TouchQueue::default();
        // 交替 down/move：相邻事件必不相同，不会触发 MOVE 合并，可真正填满容量。
        for index in 0..TouchQueue::CAPACITY {
            let event = if index % 2 == 0 { 0x02 } else { 0x04 };
            queue.push(report(event, index as i32, index as i32));
        }
        assert_eq!(queue.reports.len(), TouchQueue::CAPACITY);
        let downs_before = queue.reports.iter().filter(|r| r.event == 0x02).count();
        assert_eq!(downs_before, TouchQueue::CAPACITY / 2);

        // 队列已满时再压入一个 MOVE：应淘汰一个 MOVE，而不是 down。
        queue.push(report(0x04, 999, 999));

        assert_eq!(queue.reports.len(), TouchQueue::CAPACITY);
        let downs_after = queue.reports.iter().filter(|r| r.event == 0x02).count();
        assert_eq!(downs_after, downs_before, "a DOWN must not be evicted");
        assert_eq!(
            queue.reports.back().copied(),
            Some(report(0x04, 999, 999)),
            "the new MOVE is appended"
        );
        assert!(queue
            .reports
            .iter()
            .all(|item| matches!(item.event, 0x02 | 0x04)));
    }
    #[test]
    fn touch_debug_flag_parsing_accepts_only_truthy_values() {
        for value in ["1", "true", "TRUE", " yes ", "on"] {
            assert!(parse_enabled(value), "{value:?} should enable");
        }
        for value in ["0", "false", "", "no", "off", "2", "enabled"] {
            assert!(!parse_enabled(value), "{value:?} should not enable");
        }
    }

    #[test]
    fn invalid_events_are_ignored() {
        let mut queue = TouchQueue::default();
        queue.push(report(0x01, 1, 1));
        assert!(queue.is_empty());
    }

    #[test]
    fn payload_uses_little_endian_coordinates_and_event() {
        assert_eq!(
            touch_payload(report(0x08, 0x1234, 0x0567)),
            [0x01, 0x00, 0x01, 0x00, 0x34, 0x12, 0x67, 0x05, 0x00, 0x08]
        );
    }
}

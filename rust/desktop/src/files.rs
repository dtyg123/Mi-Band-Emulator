//! Per-tab file browser. Only the engine speaks to NuttX. Host file dialogs
//! select explicit paths. A guest filename never becomes a host path.
use crate::gui::{action, GuiHub};
use eframe::egui::{self, Button, Color32, DroppedFileHandle, RichText, Ui};
use n67_core::engine::files::{child, Entry, Reply, Request, Upload, USER};
use std::{
    collections::VecDeque,
    fs::File,
    io::Write,
    path::{Path, PathBuf},
    sync::mpsc,
    time::Duration,
};

enum HostResult {
    Cancelled,
    Import(String, Upload),
    Selection(VecDeque<PathBuf>),
    Exported(PathBuf),
    ExportTarget(PathBuf),
    Opened(PathBuf),
}

#[derive(Default)]
enum Form {
    #[default]
    Browse,
    Folder,
    Rename,
    Delete,
    Import(Upload),
}

#[derive(Default)]
pub(super) struct Manager {
    path: String,
    entries: Vec<Entry>,
    selected: Option<usize>,
    form: Form,
    name: String,
    filter: String,
    matches: Vec<usize>,
    reset_scroll: bool,
    message: String,
    error: String,
    queued: VecDeque<PathBuf>,
    pending: Option<Request>,
    host: Option<mpsc::Receiver<Result<HostResult, String>>>,
    attempted: bool,
    offer_user_dir: bool,
    opened_files: Vec<PathBuf>,
    export_target: Option<PathBuf>,
}

impl Manager {
    fn busy(&self) -> bool {
        self.host.is_some() || self.pending.is_some()
    }

    fn clear_selection(&mut self) {
        self.form = Form::Browse;
        self.selected = None;
        self.name.clear();
        self.error.clear();
        self.export_target = None;
    }

    fn send(&mut self, hub: &GuiHub, request: Request) {
        if self.busy() {
            return;
        }
        self.error.clear();
        self.message.clear();
        self.attempted = true;
        self.offer_user_dir = false;
        self.pending = Some(request.clone());
        hub.submit_files(request);
    }

    fn poll(&mut self, hub: &GuiHub) {
        if let Some(rx) = &self.host {
            let result = match rx.try_recv() {
                Ok(r) => r,
                Err(mpsc::TryRecvError::Empty) => return,
                Err(_) => Err("文件选择器意外退出".into()),
            };
            self.host = None;
            match result {
                Ok(HostResult::Cancelled) => (),
                Ok(HostResult::Selection(paths)) => self.queued = paths,
                Ok(HostResult::ExportTarget(path)) => {
                    let guest_path = self
                        .selected
                        .and_then(|index| self.entries.get(index))
                        .and_then(|entry| child(&self.path, &entry.name).ok());
                    match guest_path {
                        Some(guest_path) => {
                            self.export_target = Some(path);
                            self.send(hub, Request::Read(guest_path));
                        }
                        None => self.error = "无法定位要导出的手环文件".into(),
                    }
                }
                Ok(HostResult::Import(name, bytes)) => {
                    self.clear_selection();
                    self.name = name;
                    self.form = Form::Import(bytes);
                }
                Ok(HostResult::Exported(p)) => self.message = format!("已导出到 {}", p.display()),
                Ok(HostResult::Opened(path)) => {
                    self.opened_files.push(path);
                    self.message = "已使用系统默认应用打开文件".into();
                }
                Err(error) => {
                    self.queued.clear();
                    self.error = error;
                }
            }
        }
        if self.pending.is_none() {
            if matches!(self.form, Form::Browse) {
                self.next_import();
            }
            return;
        }
        let Some(reply) = hub.take_files() else {
            return;
        };
        let request = self.pending.take().unwrap();
        match reply {
            Ok(Reply::Entries(entries)) => {
                let Request::List(path) = request else { return };
                self.clear_selection();
                if self.path != path {
                    self.filter.clear();
                    self.reset_scroll = true;
                }
                self.path = path;
                self.entries = entries;
                self.update_filter();
                self.next_import();
            }
            Ok(Reply::Data(bytes)) => {
                let Request::Read(path) = request else { return };
                if let Some(target) = self.export_target.take() {
                    self.host_task(move || export(&target, &bytes));
                    return;
                }
                let name = Path::new(&path)
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "手环文件".into());
                self.host_task(move || open_guest_file(&name, &bytes));
            }
            Ok(Reply::Changed) => {
                let path = if matches!(&request, Request::CreateDir(p) if p == USER) {
                    USER.to_owned()
                } else {
                    self.path.clone()
                };
                self.clear_selection();
                self.entries.clear();
                self.filter.clear();
                self.matches.clear();
                self.send(hub, Request::List(path));
                self.message = match request {
                    Request::Import(..) | Request::Upload { .. } => "已导入手环",
                    Request::CreateDir(_) => "已新建文件夹",
                    Request::Delete(..) => "已删除",
                    _ => "已重命名",
                }
                .into();
            }
            Err(error) => {
                if matches!(&request, Request::Read(_)) {
                    self.export_target = None;
                }
                if let Request::List(path) = request {
                    self.queued.clear();
                    self.offer_user_dir = path == USER;
                }
                self.error = error;
            }
        }
    }

    fn host_task(&mut self, task: impl FnOnce() -> Result<HostResult, String> + Send + 'static) {
        self.error.clear();
        self.message.clear();
        let (tx, rx) = mpsc::channel();
        match std::thread::Builder::new()
            .name("band-files".into())
            .spawn(move || {
                let _ = tx.send(task());
            }) {
            Ok(_) => self.host = Some(rx),
            Err(e) => self.error = e.to_string(),
        }
    }

    fn next_import(&mut self) {
        if let Some(path) = self.queued.pop_front() {
            self.host_task(move || read_host(&path));
        }
    }

    pub(super) fn drop_files(&mut self, files: &[DroppedFileHandle]) {
        if self.busy() {
            return;
        }
        if !matches!(self.form, Form::Browse) {
            self.error = "请先完成或取消当前操作".into();
        } else if self.path.is_empty() {
            self.error = "请先打开手环目录".into();
        } else {
            self.queued
                .extend(files.iter().map(|f| f.path().to_owned()));
            self.next_import();
        }
    }

    /// Returns true when the user wants to see the other simulator tools.
    pub(super) fn show(
        &mut self,
        ui: &mut Ui,
        hub: &GuiHub,
        board: n67_core::firmware::Board,
    ) -> bool {
        let system = match board {
            n67_core::firmware::Board::N67 => "/system",
            n67_core::firmware::Board::P67 => "/resource",
        };
        ui.spacing_mut().item_spacing = egui::vec2(5., 6.);
        ui.spacing_mut().button_padding = egui::vec2(7., 5.);
        self.poll(hub);
        if !self.attempted {
            self.send(hub, Request::List("/".into()));
        }
        let browsing = matches!(self.form, Form::Browse) && self.selected.is_none();
        let back = ui
            .horizontal(|ui| {
                let back = ui.button("返回工具").clicked();
                ui.strong("手环文件");
                if browsing && !self.busy() {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.button("刷新").clicked() {
                            let path = if self.path.is_empty() {
                                "/"
                            } else {
                                &self.path
                            };
                            self.send(hub, Request::List(path.into()));
                        }
                        ui.menu_button("常用目录", |ui| {
                            for (name, path) in [
                                ("用户", USER),
                                ("数据", "/data"),
                                ("系统", system),
                                ("临时", "/tmp"),
                            ] {
                                if ui.button(format!("{name}   {path}")).clicked() {
                                    ui.close();
                                    self.send(hub, Request::List(path.into()));
                                }
                            }
                        });
                    });
                }
                back
            })
            .inner;
        if self.busy() {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(match &self.pending {
                    Some(Request::List(_)) => "正在读取目录…",
                    Some(Request::Read(_)) => "正在打开文件…",
                    Some(Request::Import(..) | Request::Upload { .. }) => "正在写入手环…",
                    Some(_) => "正在更新手环文件…",
                    None => "正在处理电脑文件…",
                });
                if matches!(
                    self.pending,
                    Some(
                        Request::List(_)
                            | Request::Read(_)
                            | Request::Upload { .. }
                            | Request::Import(..)
                    )
                ) && ui.button("取消传输").clicked()
                {
                    self.queued.clear();
                    hub.cancel_file_transfer();
                }
            });
            ui.ctx().request_repaint_after(Duration::from_millis(100));
            return back;
        }
        if !self.error.is_empty() {
            ui.add(
                egui::Label::new(RichText::new(&self.error).color(Color32::LIGHT_RED)).truncate(),
            )
            .on_hover_text(&self.error);
            if self.offer_user_dir && ui.button("创建用户目录 /data/user").clicked() {
                self.send(hub, Request::CreateDir(USER.into()));
                return back;
            }
        } else if !self.message.is_empty() {
            ui.add(
                egui::Label::new(RichText::new(&self.message).color(Color32::LIGHT_GREEN))
                    .truncate(),
            )
            .on_hover_text(&self.message);
        }
        if browsing {
            self.browse(ui, hub);
        } else {
            let view = (
                "file-details",
                &self.path,
                self.selected,
                std::mem::discriminant(&self.form),
            );
            egui::ScrollArea::vertical().id_salt(view).show(ui, |ui| {
                if !matches!(self.form, Form::Browse) {
                    self.edit(ui, hub);
                } else if let Some(index) = self.selected {
                    self.details(ui, index);
                }
            });
        }
        back
    }

    fn update_filter(&mut self) {
        self.matches.clear();
        if !self.filter.is_empty() {
            let needle = self.filter.to_lowercase();
            self.matches.extend(
                self.entries.iter().enumerate().filter_map(|(i, entry)| {
                    entry.name.to_lowercase().contains(&needle).then_some(i)
                }),
            );
        }
    }

    fn browse(&mut self, ui: &mut Ui, hub: &GuiHub) {
        if self.path.is_empty() {
            ui.weak("目录未打开，请刷新或从常用目录进入。");
            return;
        }
        if let Some(path) = breadcrumbs(ui, &self.path) {
            self.send(hub, Request::List(path));
            return;
        }
        ui.horizontal(|ui| {
            let clear_space = if self.filter.is_empty() { 0. } else { 50. };
            let search = egui::TextEdit::singleline(&mut self.filter)
                .desired_width((ui.available_width() - clear_space).max(40.))
                .margin(egui::Margin::symmetric(7, 5))
                .hint_text("搜索当前目录");
            let changed = ui.add(search).changed();
            if clear_space > 0. && ui.button("清空").clicked() {
                self.filter.clear();
            } else if !changed {
                return;
            }
            self.update_filter();
            self.reset_scroll = true;
        });
        let filtered = !self.filter.is_empty();
        let count = if filtered {
            self.matches.len()
        } else {
            self.entries.len()
        };
        ui.horizontal(|ui| {
            if ui.button("导入文件").clicked() {
                self.host_task(|| choose(None).map(HostResult::Selection));
            }
            if ui.button("新建文件夹").clicked() {
                self.clear_selection();
                self.message.clear();
                self.form = Form::Folder;
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.weak(format!("{count} 项"));
            });
        });
        if count == 0 {
            ui.add_space(14.);
            ui.vertical_centered(|ui| {
                ui.weak(if filtered {
                    "没有匹配的文件或文件夹"
                } else {
                    "此文件夹为空"
                });
            });
            return;
        }
        let mut list = egui::ScrollArea::vertical()
            .id_salt("file-list")
            .auto_shrink([false, false]);
        if std::mem::take(&mut self.reset_scroll) {
            list = list.vertical_scroll_offset(0.);
        }
        ui.spacing_mut().item_spacing.y = 0.;
        list.show_rows(ui, ROW_HEIGHT, count, |ui, rows| {
            for row in rows {
                let index = if filtered { self.matches[row] } else { row };
                let entry = &self.entries[index];
                match file_row(ui, entry) {
                    Some(RowAction::Open) if entry.directory => {
                        match child(&self.path, &entry.name) {
                            Ok(path) => self.send(hub, Request::List(path)),
                            Err(e) => self.error = e,
                        }
                    }
                    Some(RowAction::Open) => match child(&self.path, &entry.name) {
                        Ok(path) => self.send(hub, Request::Read(path)),
                        Err(e) => self.error = e,
                    },
                    Some(RowAction::Manage) => {
                        self.clear_selection();
                        self.message.clear();
                        self.selected = Some(index);
                    }
                    None => (),
                }
            }
        });
    }

    fn details(&mut self, ui: &mut Ui, index: usize) {
        if ui.button("返回目录").clicked() {
            self.clear_selection();
            return;
        }
        let entry = &self.entries[index];
        ui.strong(&entry.name);
        ui.weak(&self.path);
        ui.horizontal(|ui| {
            if ui.button("重命名").clicked() {
                self.name = entry.name.clone();
                self.form = Form::Rename;
            }
            if ui.button("删除").clicked() {
                self.form = Form::Delete;
            }
        });
        if entry.directory {
            return;
        }
        let name = entry.name.clone();
        if action(ui, "导出到电脑…") {
            self.host_task(move || match choose(Some(&name))?.pop_front() {
                Some(path) => Ok(HostResult::ExportTarget(path)),
                None => Ok(HostResult::Cancelled),
            });
            return;
        }
        ui.weak("左键点击文件即可使用系统默认应用打开。");
    }

    fn edit(&mut self, ui: &mut Ui, hub: &GuiHub) {
        let selected = self.selected.map(|i| &self.entries[i]);
        let title = match &self.form {
            Form::Import(data) => format!("导入文件 · {} 字节", data.size()),
            Form::Rename => "重命名".into(),
            Form::Folder => "新建文件夹".into(),
            Form::Delete => "确认删除？此操作无法撤销。".into(),
            Form::Browse => return,
        };
        ui.strong(title);
        ui.label(&self.path);
        if let Some(entry) = selected {
            ui.label(&entry.name);
        }
        let deleting = matches!(self.form, Form::Delete);
        let mut replace = false;
        if deleting {
            if selected.is_some_and(|e| e.directory) {
                ui.weak("将请求固件删除目录。非空目录可能被拒绝。");
            }
        } else {
            ui.add(egui::TextEdit::singleline(&mut self.name).hint_text("名称"));
            replace = matches!(self.form, Form::Import(_) | Form::Rename)
                && selected.is_none_or(|e| e.name != self.name)
                && self.entries.iter().any(|e| e.name == self.name);
            if replace {
                ui.colored_label(Color32::YELLOW, "已存在同名项，替换后无法撤销。");
            } else if !self.queued.is_empty() {
                ui.weak(format!("还有 {} 个文件待确认", self.queued.len()));
            } else {
                ui.weak("请核对目标路径及名称。");
            }
        }
        if action(
            ui,
            if deleting {
                "确认删除"
            } else if replace {
                "确认替换"
            } else {
                "确定"
            },
        ) {
            let request = (|| {
                let target = |name: &str| child(&self.path, name);
                Ok::<_, String>(match &self.form {
                    Form::Folder => Request::CreateDir(target(&self.name)?),
                    Form::Import(source) => Request::Upload {
                        path: target(&self.name)?,
                        source: source.clone(),
                        replace,
                    },
                    Form::Rename if replace => Request::ReplaceByRename(
                        target(&selected.unwrap().name)?,
                        self.name.clone(),
                    ),
                    Form::Rename => {
                        Request::Rename(target(&selected.unwrap().name)?, self.name.clone())
                    }
                    Form::Delete => {
                        let entry = selected.unwrap();
                        Request::Delete(target(&entry.name)?, entry.directory)
                    }
                    Form::Browse => unreachable!(),
                })
            })();
            match request {
                Ok(req) => self.send(hub, req),
                Err(e) => self.error = e,
            }
        } else if action(ui, "取消") {
            self.form = Form::Browse;
            self.queued.clear();
            self.error.clear();
        }
    }
}

impl Drop for Manager {
    fn drop(&mut self) {
        for path in self.opened_files.drain(..) {
            let _ = std::fs::remove_file(path);
        }
    }
}

fn parent_dir(path: &str) -> &str {
    match path.rsplit_once('/') {
        Some((parent, _)) if !parent.is_empty() => parent,
        _ => "/",
    }
}

// Keep both ends of the path visible even in the 300-point sidebar. Deep ancestors
// stay reachable through the middle menu without scrolling away from the list.
fn breadcrumbs(ui: &mut Ui, path: &str) -> Option<String> {
    let mut open = None;
    ui.horizontal(|ui| {
        if ui.add_enabled(path != "/", Button::new("上级")).clicked() {
            open = Some(parent_dir(path).to_owned());
        }
        if path == "/" {
            ui.strong("根目录  /");
            return;
        }
        if ui.link("根目录").clicked() {
            open = Some("/".into());
        }
        ui.weak("/");
        let parent = parent_dir(path);
        if parent != "/" {
            let name = parent.trim_start_matches('/');
            if !name.contains('/') && name.len() <= 8 {
                if ui.link(name).clicked() {
                    open = Some(parent.to_owned());
                }
            } else {
                ui.menu_button("…", |ui| {
                    for (end, _) in path.match_indices('/').skip(1) {
                        let ancestor = &path[..end];
                        if ui.button(ancestor).clicked() {
                            ui.close();
                            open = Some(ancestor.to_owned());
                        }
                    }
                });
            }
            ui.weak("/");
        }
        ui.add(
            egui::Label::new(RichText::new(path.rsplit('/').next().unwrap()).strong()).truncate(),
        )
        .on_hover_text(path);
    });
    open
}

const ROW_HEIGHT: f32 = 42.;

enum RowAction {
    Open,
    Manage,
}

fn file_row(ui: &mut Ui, entry: &Entry) -> Option<RowAction> {
    use egui::{pos2, vec2, Align2, FontId, Rect, Sense};
    let (row, response) =
        ui.allocate_exact_size(vec2(ui.available_width(), ROW_HEIGHT), Sense::click());
    let response = response
        .on_hover_text(&entry.name)
        .on_hover_cursor(egui::CursorIcon::PointingHand);
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, &entry.name));
    let painter = ui.painter();
    if response.hovered() || response.has_focus() {
        painter.rect_filled(row.shrink(1.), 6, ui.visuals().widgets.hovered.weak_bg_fill);
    }
    let center = pos2(row.left() + 17., row.center().y);
    let secondary = Color32::from_rgb(161, 175, 193);
    let kind = if entry.directory {
        let gold = Color32::from_rgb(245, 184, 78);
        painter.rect_filled(
            Rect::from_center_size(center + vec2(-5., -7.), vec2(12., 6.)),
            2,
            gold,
        );
        painter.rect_filled(Rect::from_center_size(center, vec2(23., 15.)), 3, gold);
        painter.rect_filled(
            Rect::from_center_size(center + vec2(0., 2.), vec2(23., 13.)),
            3,
            Color32::from_rgb(255, 208, 110),
        );
        "文件夹".to_owned()
    } else {
        painter.rect_filled(
            Rect::from_center_size(center, vec2(17., 22.)),
            3,
            Color32::LIGHT_BLUE,
        );
        for y in [-4., 0., 4.] {
            painter.line_segment(
                [center + vec2(-5., y), center + vec2(4., y)],
                (1.5, Color32::from_rgb(52, 111, 161)),
            );
        }
        match entry.name.rsplit_once('.') {
            Some((base, ext)) if !base.is_empty() && (1..=8).contains(&ext.len()) => {
                format!("{} 文件", ext.to_uppercase())
            }
            _ => "文件".to_owned(),
        }
    };
    let left = row.left() + 38.;
    let color = ui.visuals().text_color();
    let mut job = egui::text::LayoutJob::simple_singleline(
        entry.name.clone(),
        FontId::proportional(14.),
        color,
    );
    job.wrap = egui::text::TextWrapping::truncate_at_width(row.right() - left - 6.);
    painter.galley(pos2(left, row.top() + 3.), painter.layout_job(job), color);
    painter.text(
        pos2(left, row.bottom() - 4.),
        Align2::LEFT_BOTTOM,
        kind,
        FontId::proportional(11.),
        secondary,
    );
    painter.line_segment(
        [pos2(left, row.bottom()), row.right_bottom()],
        (1., Color32::from_gray(48)),
    );
    if response.secondary_clicked() {
        Some(RowAction::Manage)
    } else if response.clicked() {
        Some(RowAction::Open)
    } else {
        None
    }
}

fn read_host(path: &Path) -> Result<HostResult, String> {
    let file = File::open(path).map_err(|e| format!("无法读取文件：{e}"))?;
    Ok(HostResult::Import(
        path.file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned(),
        Upload::new(file)?,
    ))
}

// The Windows save dialog confirms replacements. Keep the old file until flush succeeds.
fn export(path: &Path, bytes: &[u8]) -> Result<HostResult, String> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let temp = path.with_file_name(format!(
        ".n67-export-{}-{}.tmp",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let mut file = File::create_new(&temp).map_err(|e| format!("无法新建文件：{e}"))?;
    let result = file.write_all(bytes).and_then(|_| file.sync_all());
    drop(file);
    if let Err(error) = result.and_then(|_| std::fs::rename(&temp, path)) {
        let _ = std::fs::remove_file(&temp);
        return Err(format!("导出失败：{error}"));
    }
    Ok(HostResult::Exported(path.into()))
}

fn host_file_name(name: &str) -> String {
    let mut safe: String = name
        .chars()
        .map(|ch| {
            if ch.is_control() || matches!(ch, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|')
            {
                '_'
            } else {
                ch
            }
        })
        .collect();
    while safe.ends_with(' ') || safe.ends_with('.') {
        safe.pop();
    }
    if safe.is_empty() || safe == "." || safe == ".." {
        "band-file".into()
    } else {
        safe
    }
}

fn open_guest_file(name: &str, bytes: &[u8]) -> Result<HostResult, String> {
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT: AtomicU64 = AtomicU64::new(1);
    let path = std::env::temp_dir().join(format!(
        "n67sim-open-{}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed),
        host_file_name(name)
    ));
    let mut file = File::create_new(&path).map_err(|e| format!("无法创建临时文件：{e}"))?;
    let result = file.write_all(bytes).and_then(|_| file.sync_all());
    drop(file);
    if let Err(error) = result {
        let _ = std::fs::remove_file(&path);
        return Err(format!("无法准备打开文件：{error}"));
    }
    if let Err(error) = open_default(&path) {
        let _ = std::fs::remove_file(&path);
        return Err(error);
    }
    Ok(HostResult::Opened(path))
}

#[cfg(windows)]
fn open_default(path: &Path) -> Result<(), String> {
    use std::{os::windows::ffi::OsStrExt, ptr};
    use windows_sys::Win32::UI::{Shell::ShellExecuteW, WindowsAndMessaging::SW_SHOWNORMAL};
    let operation: Vec<u16> = "open".encode_utf16().chain([0]).collect();
    let file: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    let result = unsafe {
        ShellExecuteW(
            ptr::null_mut(),
            operation.as_ptr(),
            file.as_ptr(),
            ptr::null(),
            ptr::null(),
            SW_SHOWNORMAL,
        )
    };
    if (result as usize) <= 32 {
        Err("系统没有可用于打开此文件的默认应用".into())
    } else {
        Ok(())
    }
}

#[cfg(target_os = "macos")]
fn open_default(path: &Path) -> Result<(), String> {
    std::process::Command::new("open")
        .arg(path)
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("无法调用系统默认应用：{e}"))
}

#[cfg(target_os = "linux")]
fn open_default(path: &Path) -> Result<(), String> {
    std::process::Command::new("xdg-open")
        .arg(path)
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("无法调用系统默认应用：{e}"))
}

#[cfg(all(not(windows), not(target_os = "macos"), not(target_os = "linux")))]
fn open_default(_: &Path) -> Result<(), String> {
    Err("当前平台不支持调用系统默认应用".into())
}

#[cfg(windows)]
fn choose(save: Option<&str>) -> Result<VecDeque<PathBuf>, String> {
    use std::{ffi::OsString, os::windows::ffi::OsStringExt};
    use windows_sys::Win32::UI::Controls::Dialogs::*;
    let mut buf = vec![0u16; 32768];
    if let Some(name) = save {
        let safe = name.replace(['/', '\\', ':', '*', '?', '"', '<', '>', '|'], "_");
        for (dst, unit) in buf.iter_mut().zip(safe.encode_utf16()) {
            *dst = unit;
        }
    }
    let mut dialog = OPENFILENAMEW {
        lStructSize: std::mem::size_of::<OPENFILENAMEW>() as u32,
        lpstrTitle: if save.is_some() {
            windows_sys::w!("导出手环文件")
        } else {
            windows_sys::w!("选择导入手环的文件")
        },
        lpstrFilter: windows_sys::w!("所有文件\0*.*\0"),
        nFilterIndex: 1,
        lpstrFile: buf.as_mut_ptr(),
        nMaxFile: buf.len() as u32,
        Flags: OFN_EXPLORER
            | OFN_PATHMUSTEXIST
            | OFN_NOCHANGEDIR
            | if save.is_none() {
                OFN_FILEMUSTEXIST | OFN_ALLOWMULTISELECT
            } else {
                OFN_OVERWRITEPROMPT
            },
        ..Default::default()
    };
    // The UTF-16 strings and the output buffer outlive both synchronous calls.
    let ok = unsafe {
        if save.is_some() {
            GetSaveFileNameW(&mut dialog)
        } else {
            GetOpenFileNameW(&mut dialog)
        }
    };
    if ok == 0 {
        return match unsafe { CommDlgExtendedError() } {
            0 => Ok(VecDeque::new()),
            code => Err(format!("文件选择器错误（0x{code:04X}）")),
        };
    }
    let mut parts = buf
        .split(|&c| c == 0)
        .take_while(|part| !part.is_empty())
        .map(OsString::from_wide);
    let first = PathBuf::from(parts.next().ok_or("未选择文件")?);
    if save.is_none()
        && usize::from(dialog.nFileOffset) > buf.iter().position(|&c| c == 0).unwrap_or(buf.len())
    {
        Ok(parts.map(|name| first.join(name)).collect())
    } else {
        Ok(VecDeque::from([first]))
    }
}

#[cfg(not(windows))]
fn choose(save: Option<&str>) -> Result<VecDeque<PathBuf>, String> {
    if let Some(name) = save {
        Ok(rfd::FileDialog::new()
            .add_filter("所有文件", &["*"])
            .set_file_name(name)
            .save_file()
            .into_iter()
            .collect())
    } else {
        Ok(rfd::FileDialog::new()
            .add_filter("所有文件", &["*"])
            .pick_files()
            .unwrap_or_default()
            .into_iter()
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gui::GuiEvent;
    use std::sync::Arc;

    #[test]
    fn root_list_renders_real_names_in_a_narrow_panel_and_filters_by_original_index() {
        let (hub, events) = GuiHub::new();
        let mut manager = Manager::default();
        let ctx = egui::Context::default();
        crate::companion::install_test_font(&ctx);
        let draw = |manager: &mut Manager| {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(272., 280.),
                )),
                ..Default::default()
            };
            let output = ctx.run_ui(input, |ui| {
                manager.show(ui, &hub, n67_core::firmware::Board::P67);
            });
            output
                .shapes
                .into_iter()
                .filter_map(|shape| {
                    let egui::Shape::Text(t) = shape.shape else {
                        return None;
                    };
                    let rect = t.galley.rect.translate(t.pos.to_vec2());
                    assert!(
                        rect.left() >= 0. && rect.right() <= 272.,
                        "{}: {rect:?}",
                        t.galley.text()
                    );
                    Some(t.galley.text().to_owned())
                })
                .collect::<Vec<_>>()
        };
        draw(&mut manager);
        assert_eq!(
            events.try_recv().unwrap(),
            GuiEvent::Files(Request::List("/".into()))
        );
        let mut entries = vec![Entry {
            name: "data".into(),
            directory: true,
        }];
        entries.extend((0..2051).map(|n| Entry {
            name: format!("记录{n}.TXT"),
            directory: false,
        }));
        hub.finish_files(Ok(Reply::Entries(entries)));
        let labels = draw(&mut manager);
        for expected in ["根目录  /", "data", "文件夹", "记录0.TXT", "TXT 文件"] {
            assert!(
                labels.iter().any(|s| s == expected),
                "{expected}: {labels:?}"
            );
        }
        assert!(!labels.iter().any(|s| s == "管理"));
        assert!(labels.len() < 50, "only visible rows should be painted");
        manager.filter = "2050.txt".into();
        manager.update_filter();
        assert_eq!(manager.matches, [2051]);
        assert!(draw(&mut manager).iter().any(|s| s == "记录2050.TXT"));
        assert!(events.try_recv().is_err());
    }

    #[test]
    fn navigation_clears_search_only_after_opening_a_different_directory() {
        assert_eq!(parent_dir("/"), "/");
        assert_eq!(parent_dir("/data"), "/");
        assert_eq!(parent_dir("/data/用户/目录"), "/data/用户");
        let (hub, _events) = GuiHub::new();
        let mut manager = Manager::default();
        manager.path = "/data".into();
        manager.filter = "abc".into();
        manager.send(&hub, Request::List("/data/locked".into()));
        hub.finish_files(Err("无法访问".into()));
        manager.poll(&hub);
        assert_eq!(manager.path, "/data");
        assert_eq!(manager.filter, "abc");
        manager.send(&hub, Request::List("/data".into()));
        hub.finish_files(Ok(Reply::Entries(vec![Entry {
            name: "ABC".into(),
            directory: true,
        }])));
        manager.poll(&hub);
        assert_eq!(manager.matches, [0]);
        manager.send(&hub, Request::List("/data/ABC".into()));
        hub.finish_files(Ok(Reply::Entries(vec![])));
        manager.poll(&hub);
        assert!(manager.filter.is_empty() && manager.matches.is_empty() && manager.reset_scroll);
    }

    #[test]
    fn each_tab_owns_its_pending_request_directory_and_reply() {
        let (left, l) = GuiHub::new();
        let (right, r) = GuiHub::new();
        let mut a = Manager::default();
        let mut b = Manager::default();
        a.send(&left, Request::List(USER.into()));
        a.send(&left, Request::List("/system".into()));
        b.send(&right, Request::List("/data".into()));
        assert_eq!(
            l.recv().unwrap(),
            GuiEvent::Files(Request::List(USER.into()))
        );
        assert!(l.try_recv().is_err());
        assert_eq!(
            r.recv().unwrap(),
            GuiEvent::Files(Request::List("/data".into()))
        );
        right.finish_files(Ok(Reply::Entries(vec![])));
        a.poll(&left);
        b.poll(&right);
        assert!(a.busy());
        assert_eq!(b.path, "/data");
        left.finish_files(Ok(Reply::Entries(vec![Entry {
            name: "当前手环.txt".into(),
            directory: false,
        }])));
        a.poll(&left);
        assert_eq!(a.entries.len(), 1);
        assert!(b.entries.is_empty());
        assert_eq!(a.path, USER);
    }

    #[test]
    fn multiple_drops_in_any_folder_wait_for_confirmation_before_sending() {
        #[derive(Debug)]
        struct LocalFile;
        impl egui::DroppedFile for LocalFile {
            fn path(&self) -> &Path {
                Path::new("Cargo.toml")
            }
            fn bytes(&self) -> Result<Vec<u8>, String> {
                unreachable!()
            }
        }
        let files: [DroppedFileHandle; 2] = [Arc::new(LocalFile), Arc::new(LocalFile)];
        let (hub, events) = GuiHub::new();
        let mut manager = Manager::default();
        manager.path = "/system".into();
        manager.drop_files(&files);
        assert!(manager.busy());
        assert_eq!(manager.queued.len(), 1);
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while manager.host.is_some() {
            assert!(std::time::Instant::now() < deadline);
            manager.poll(&hub);
            std::thread::yield_now();
        }
        assert_eq!(manager.name, "Cargo.toml");
        assert!(matches!(&manager.form, Form::Import(data) if data.size() > 0));
        manager.drop_files(&files);
        assert!(!manager.busy() && !manager.error.is_empty());
        assert!(events.try_recv().is_err());
    }

    #[test]
    fn failed_import_keeps_confirmation_and_success_refreshes_only_its_directory() {
        let (hub, events) = GuiHub::new();
        let data = Upload::new(File::open("Cargo.toml").unwrap()).unwrap();
        let mut m = Manager::default();
        m.path = USER.into();
        m.name = "test".into();
        m.form = Form::Import(data.clone());
        for success in [false, true] {
            m.send(
                &hub,
                Request::Upload {
                    path: child(USER, &m.name).unwrap(),
                    source: data.clone(),
                    replace: false,
                },
            );
            assert!(matches!(
                events.try_recv(),
                Ok(GuiEvent::Files(Request::Upload { .. }))
            ));
            hub.finish_files(if success {
                Ok(Reply::Changed)
            } else {
                Err("同名文件".into())
            });
            m.poll(&hub);
            if !success {
                assert!(matches!(m.form, Form::Import(_)) && !m.error.is_empty());
                assert!(events.try_recv().is_err());
                m.name = "other".into();
            }
        }
        assert!(matches!(m.form, Form::Browse));
        assert_eq!(
            events.try_recv().unwrap(),
            GuiEvent::Files(Request::List(USER.into()))
        );
    }

    #[test]
    fn confirmed_export_replaces_and_large_import_does_not_buffer_the_whole_file() {
        let dir = std::env::temp_dir().join(format!("n67-files-test-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let file = dir.join("测试 1.bin");
        let bytes = [0, 255, 65, 0, 1];
        export(&file, &bytes).unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), bytes);
        export(&file, &[0]).unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), [0]);
        let size = 16 * 1024 * 1024 + 1;
        File::create(&file).unwrap().set_len(size).unwrap();
        let HostResult::Import(name, read) = read_host(&file).unwrap() else {
            panic!()
        };
        assert_eq!(name, "测试 1.bin");
        assert_eq!(read.size(), size);
        drop(read);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn host_file_name_keeps_extension_and_removes_path_separators() {
        assert_eq!(host_file_name("目录/报告 1.txt"), "目录_报告 1.txt");
        assert_eq!(host_file_name("..."), "band-file");
    }
}

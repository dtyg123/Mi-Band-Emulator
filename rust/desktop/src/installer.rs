//! File selection and preview stay local until the user confirms the exact bytes.
use std::{
    path::PathBuf,
    sync::{mpsc, Arc},
};

use eframe::egui::{Color32, DroppedFileHandle, ProgressBar, Ui};
use n67_core::{
    engine::InstallStatus,
    package::{Package, PackageKind},
};

use crate::gui::{action, section, GuiHub};

struct Preview {
    filename: String,
    package: Arc<Package>,
}

type Selection = Result<Option<Preview>, String>;

fn read_selection(path: Option<PathBuf>) -> Selection {
    let path = match path {
        Some(path) => path,
        None => match pick_file()? {
            Some(path) => path,
            None => return Ok(None),
        },
    };
    let filename = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
    let package = Arc::new(Package::read(&path)?);
    Ok(Some(Preview { filename, package }))
}

#[derive(Default)]
pub(super) struct Installer {
    preview: Option<Preview>,
    pending: Option<mpsc::Receiver<Selection>>,
}

impl Installer {
    fn busy(&self, status: &InstallStatus) -> bool {
        self.pending.is_some() || matches!(status, InstallStatus::Working { .. })
    }

    pub(super) fn drop_files(&mut self, files: &[DroppedFileHandle], hub: &GuiHub) {
        self.poll(hub);
        // Read the shared status once after poll instead of locking per helper.
        let status = hub.install_status();
        if self.busy(&status) {
            return;
        }
        match files {
            [file] => self.select(Some(file.path().to_owned()), hub),
            _ => self.finish(Err("请一次只拖入一个安装包".into()), hub),
        }
    }

    fn select(&mut self, path: Option<PathBuf>, hub: &GuiHub) {
        let (tx, rx) = mpsc::channel();
        let task = std::thread::Builder::new()
            .name("package-preview".into())
            .spawn(move || {
                let _ = tx.send(read_selection(path));
            });
        match task {
            Ok(_) => self.pending = Some(rx),
            Err(e) => self.finish(Err(format!("无法启动文件读取线程：{e}")), hub),
        }
    }

    fn finish(&mut self, result: Selection, hub: &GuiHub) {
        self.pending = None;
        match result {
            Ok(None) => {} // Cancellation preserves both the preview and the last result.
            Ok(Some(preview)) => {
                self.preview = Some(preview);
                hub.set_install_status(InstallStatus::Idle);
            }
            Err(error) => {
                self.preview = None;
                hub.set_install_status(InstallStatus::Failed(error));
            }
        }
    }

    fn poll(&mut self, hub: &GuiHub) {
        if let Some(rx) = &self.pending {
            match rx.try_recv() {
                Ok(result) => self.finish(result, hub),
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.finish(Err("读取线程意外退出".into()), hub);
                }
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
    }

    pub(super) fn show(&mut self, ui: &mut Ui, hub: &GuiHub, ready: bool) {
        self.poll(hub);
        // poll() may have submitted a preview result; clone the shared status
        // once for this frame and reuse it for every button and label below.
        let mut status = hub.install_status();
        section(ui, "安装预览", |ui| {
            ui.spacing_mut().item_spacing.y = 6.;
            ui.label("仅选择可信安装包。安装期间请勿关机。");
            ui.add_enabled_ui(!self.busy(&status), |ui| {
                if action(ui, "选择文件") {
                    self.select(None, hub);
                }
            });
            if self.pending.is_some() {
                // The file picker replies on a channel without waking egui.
                ui.ctx().request_repaint_after(std::time::Duration::from_millis(33));
                ui.label("正在选择或读取安装包…");
                return;
            }
            if let Some(preview) = &self.preview {
                let package = &preview.package;
                let kind = match package.kind {
                    PackageKind::QuickApp => "快应用",
                    PackageKind::Watchface => "表盘",
                };
                ui.label(format!("文件：{}", preview.filename));
                ui.label(format!("{kind}名称：{}", package.name));
                ui.label(format!("ID：{}", package.id));
                if package.version.is_empty() {
                    ui.label("版本：未提供");
                } else {
                    ui.label(format!("版本：{} ({})", package.version, package.version_code));
                }
                ui.label(format!("大小：{} 字节", package.bytes.len()));
                ui.add_enabled_ui(ready && !self.busy(&status), |ui| {
                    if action(ui, "安装") {
                        hub.submit_install(Arc::clone(package));
                        // Submit changes the shared status in this frame.
                        status = hub.install_status();
                    }
                });
            } else {
                ui.weak("也可将一个安装包拖入模拟器窗口。");
            }
            if !ready {
                ui.weak("请等待手环启动完成后再安装。");
            }
            match &status {
                InstallStatus::Idle => {}
                InstallStatus::Working { percent, message } => {
                    ui.add(ProgressBar::new(f32::from((*percent).min(100)) / 100.).show_percentage());
                    ui.label(message.as_str());
                }
                InstallStatus::Success(msg) => {
                    ui.colored_label(Color32::LIGHT_GREEN, format!("安装成功：{msg}"));
                }
                InstallStatus::Failed(msg) => {
                    ui.colored_label(Color32::LIGHT_RED, format!("失败：{msg}"));
                }
            }
        });
    }
}

#[cfg(windows)]
fn pick_file() -> Result<Option<PathBuf>, String> {
    pick_windows(false)
}

pub(crate) fn pick_system() -> Result<Option<PathBuf>, String> {
    #[cfg(windows)]
    { pick_windows(true) }
    #[cfg(not(windows))]
    {
        Ok(rfd::FileDialog::new()
            .set_title("导入手环固件 .bin / .zip")
            .add_filter("手环系统", &["bin", "BIN", "zip", "ZIP"])
            .pick_file())
    }
}

#[cfg(windows)]
fn pick_windows(system: bool) -> Result<Option<PathBuf>, String> {
    use std::{ffi::OsString, os::windows::ffi::OsStringExt};
    use windows_sys::Win32::UI::Controls::Dialogs::{
        CommDlgExtendedError, GetOpenFileNameW, OFN_EXPLORER, OFN_FILEMUSTEXIST,
        OFN_NOCHANGEDIR, OFN_PATHMUSTEXIST, OPENFILENAMEW,
    };
    let mut buffer = vec![0u16; 32768];
    let mut dialog = OPENFILENAMEW {
        lStructSize: std::mem::size_of::<OPENFILENAMEW>() as u32,
        lpstrTitle: if system { windows_sys::w!("导入手环固件 .bin / .zip") }
            else { windows_sys::w!("选择快应用或表盘安装包") },
        lpstrFilter: if system { windows_sys::w!("手环固件 (*.bin;*.zip)\0*.bin;*.zip\0") }
            else { windows_sys::w!("快应用与表盘 (*.rpk;*.face;*.bin)\0*.rpk;*.face;*.bin\0所有文件 (*.*)\0*.*\0") },
        nFilterIndex: 1,
        lpstrFile: buffer.as_mut_ptr(),
        nMaxFile: buffer.len() as u32,
        Flags: OFN_EXPLORER | OFN_FILEMUSTEXIST | OFN_PATHMUSTEXIST | OFN_NOCHANGEDIR,
        ..Default::default()
    };
    // SAFETY: static UTF-16 strings and the writable buffer outlive the synchronous call.
    if unsafe { GetOpenFileNameW(&mut dialog) } == 0 {
        return match unsafe { CommDlgExtendedError() } {
            0 => Ok(None),
            code => Err(format!("无法打开文件选择器（0x{code:04X}）")),
        };
    }
    let end = buffer.iter().position(|&c| c == 0).ok_or("文件路径过长")?;
    Ok(Some(OsString::from_wide(&buffer[..end]).into()))
}

#[cfg(not(windows))]
fn pick_file() -> Result<Option<PathBuf>, String> {
    Ok(rfd::FileDialog::new()
        .add_filter("快应用与表盘", &["rpk", "face", "bin"])
        .pick_file())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gui::GuiEvent;

    #[test]
    #[ignore = "requires the N67CN 3.1.175 guest watchface resource"]
    fn dropping_one_watchface_reads_a_preview_without_installing() {
        #[derive(Debug)]
        struct LocalFace;
        impl eframe::egui::DroppedFile for LocalFace {
            fn path(&self) -> &std::path::Path {
                std::path::Path::new("../../guest/system/watchface/120917345001/resource.bin")
            }
            fn bytes(&self) -> Result<Vec<u8>, String> { unreachable!() }
        }
        let (hub, events) = GuiHub::new();
        let mut installer = Installer::default();
        installer.drop_files(&[Arc::new(LocalFace)], &hub);
        let result = installer.pending.take().unwrap()
            .recv_timeout(std::time::Duration::from_secs(5)).unwrap();
        installer.finish(result, &hub);
        let preview = installer.preview.unwrap();
        assert_eq!(preview.package.kind, PackageKind::Watchface);
        assert_eq!(preview.package.id, "120917345001");
        assert_eq!(hub.install_status(), InstallStatus::Idle);
        assert!(events.try_recv().is_err());
    }

    #[test]
    fn preview_cancel_submit_and_retry_keep_the_same_bytes() {
        let (hub, events) = GuiHub::new();
        let mut installer = Installer::default();
        let package = Arc::new(Package {
            kind: PackageKind::QuickApp,
            id: "example.app".into(),
            name: "示例".into(),
            version: "1.0".into(),
            version_code: 1,
            bytes: Arc::from([1, 2, 3]),
        });
        installer.finish(Ok(Some(Preview {
            filename: "示例.rpk".into(),
            package: package.clone(),
        })), &hub);
        let failure = InstallStatus::Failed("手环未就绪".into());
        hub.set_install_status(failure.clone());
        installer.finish(Ok(None), &hub);
        assert_eq!(hub.install_status(), failure);
        hub.submit_install(package.clone());
        assert!(events.try_recv().is_err());
        hub.offer_frame(Arc::new(vec![1; crate::gui::FRAME_BYTES]), true);
        hub.submit_install(installer.preview.as_ref().unwrap().package.clone());
        hub.submit_install(package.clone());
        installer.drop_files(&[], &hub);
        assert!(installer.busy(&hub.install_status()));
        assert!(matches!(events.try_recv(), Ok(GuiEvent::Install(p)) if Arc::ptr_eq(&p, &package)));
        assert!(events.try_recv().is_err());
        hub.set_install_status(failure);
        assert!(!installer.busy(&hub.install_status()));
        hub.set_power(n67_core::engine::PowerState::Restarting);
        hub.set_power(n67_core::engine::PowerState::Running);
        hub.submit_install(package.clone());
        assert!(events.try_recv().is_err());
        hub.offer_frame(Arc::new(vec![1; crate::gui::FRAME_BYTES]), true);
        drop(events);
        hub.submit_install(package);
        assert!(matches!(hub.install_status(), InstallStatus::Failed(msg) if msg.contains("断开")));
        installer.finish(Err("无效文件".into()), &hub);
        assert!(installer.preview.is_none());
    }
}

//! F12 hands the live guest filesystem to the desktop's native file manager.
mod server;

use crate::Engine;
use n67_core::engine::files::{
    bridge::{self, VfsHost},
    Response,
};
use server::Server;
use std::{sync::mpsc, thread};

#[derive(Default, Debug, PartialEq, Eq)]
pub(super) struct PollOutcome {
    /// Completed result of an asynchronous F12 open attempt.
    pub open_done: Option<Result<(), String>>,
    /// Runtime error from the background VFS server.
    pub error: Option<String>,
}

/// Owned by run_engine, never shared across tabs, reboots or save slots.
#[derive(Default)]
pub(super) struct Manager {
    vfs: Option<VfsHost>,
    server: Option<Server>,
    shell: Option<Shell>,
}

impl Manager {
    pub fn open(&mut self, engine: &Engine) -> Result<(), String> {
        if !engine.install_ready() {
            return Err("请等待手环启动完成后再按 F12。".into());
        }
        if self.server.is_none() || self.vfs.is_none() {
            let (client, host) = bridge::channel();
            let server = Server::start(client).map_err(|e| format!("无法连接手环文件系统：{e}"))?;
            self.vfs = Some(host);
            self.server = Some(server);
            self.shell = None;
        }
        if self.shell.is_none() {
            let server = self.server.as_ref().unwrap();
            self.shell = Some(Shell::start(server.port, server.share.clone())?);
        }
        if let Some(shell) = &self.shell {
            match shell.open.try_send(()) {
                Ok(()) | Err(mpsc::TrySendError::Full(())) => {}
                Err(mpsc::TrySendError::Disconnected(())) => {
                    let server = self.server.as_ref().unwrap();
                    let fresh = Shell::start(server.port, server.share.clone())?;
                    let _ = fresh.open.try_send(());
                    self.shell = Some(fresh);
                }
            }
        }
        Ok(())
    }

    pub fn poll(&mut self, engine: &mut Engine) -> PollOutcome {
        let mut outcome = PollOutcome::default();
        if let Some(shell) = &self.shell {
            match shell.results.try_recv() {
                Ok(Ok(())) => outcome.open_done = Some(Ok(())),
                Ok(Err(err)) => {
                    self.shell = None;
                    outcome.open_done = Some(Err(err));
                }
                Err(mpsc::TryRecvError::Empty) => {}
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.shell = None;
                    outcome.open_done = Some(Err("系统文件管理器未响应".into()));
                }
            }
        }
        if let Some(vfs) = &mut self.vfs {
            if let Err(err) = vfs.poll(engine) {
                self.vfs = None;
                self.server = None;
                self.shell = None;
                outcome.error = Some(err.into());
            }
        }
        outcome
    }

    pub fn finish(&mut self, result: Response) {
        if let Some(vfs) = &mut self.vfs {
            vfs.finish(result);
        }
    }
}

struct Shell {
    open: mpsc::SyncSender<()>,
    results: mpsc::Receiver<Result<(), String>>,
}

impl Shell {
    fn start(port: u16, share: String) -> Result<Self, String> {
        let (open, requests) = mpsc::sync_channel(1);
        let (tx, results) = mpsc::channel();
        // Connecting and opening can synchronously request metadata from the guest.
        thread::Builder::new()
            .name("band-open".into())
            .spawn(move || run_shell_loop(port, &share, requests, tx))
            .map_err(|e| format!("无法打开系统文件管理器：{e}"))?;
        Ok(Self { open, results })
    }
}

fn target_location(port: u16, share: &str) -> String {
    #[cfg(windows)]
    {
        format!(r"\\127.0.0.1@{port}\DavWWWRoot\{share}")
    }
    #[cfg(target_os = "macos")]
    {
        format!("http://127.0.0.1:{port}/{share}/")
    }
    #[cfg(all(not(windows), not(target_os = "macos")))]
    {
        format!("dav://127.0.0.1:{port}/{share}/")
    }
}

fn run_shell_loop(
    port: u16,
    share: &str,
    requests: mpsc::Receiver<()>,
    results: mpsc::Sender<Result<(), String>>,
) {
    let target = target_location(port, share);
    #[cfg(windows)]
    let _mount = match WindowsMount::connect(&target) {
        Ok(mount) => mount,
        Err(err) => {
            let _ = results.send(Err(err));
            return;
        }
    };
    while requests.recv().is_ok() {
        let res = open_in_file_manager(&target, share);
        // Drain clicks that piled up while the OS file manager was launching.
        while requests.try_recv().is_ok() {}
        let failed = res.is_err();
        let _ = results.send(res);
        if failed {
            break;
        }
    }
}

#[cfg(windows)]
struct WindowsMount {
    wide: Vec<u16>,
}

#[cfg(windows)]
impl WindowsMount {
    fn connect(target: &str) -> Result<Self, String> {
        use windows_sys::Win32::NetworkManagement::WNet::{
            WNetAddConnection2W, CONNECT_TEMPORARY, NETRESOURCEW, RESOURCETYPE_DISK,
        };
        let mut wide: Vec<u16> = target.encode_utf16().chain([0]).collect();
        let resource = NETRESOURCEW {
            dwType: RESOURCETYPE_DISK,
            lpRemoteName: wide.as_mut_ptr(),
            ..Default::default()
        };
        let status = unsafe {
            WNetAddConnection2W(&resource, std::ptr::null(), std::ptr::null(), CONNECT_TEMPORARY)
        };
        if status != 0 {
            return Err(windows_wnet_error(status));
        }
        Ok(Self { wide })
    }
}

#[cfg(windows)]
impl Drop for WindowsMount {
    fn drop(&mut self) {
        use windows_sys::Win32::NetworkManagement::WNet::WNetCancelConnection2W;
        unsafe {
            WNetCancelConnection2W(self.wide.as_ptr(), 0, 0);
        }
    }
}

#[cfg(any(windows, test))]
fn windows_wnet_error(status: u32) -> String {
    match status {
        1062 | 1058 => format!(
            "无法打开手环目录：Windows WebClient 服务未启动或被禁用（错误码 {status}）。请在「服务 (services.msc)」中启动 WebClient 后重试。"
        ),
        67 | 1203 | 1222 => format!(
            "无法打开手环目录：Windows WebDAV 网络提供程序不可用（错误码 {status}）。请确认 WebClient 服务正常并重试。"
        ),
        5 => "无法打开手环目录：系统拒绝访问本地 WebDAV 共享（错误码 5），请检查安全软件或网络策略。".into(),
        _ => format!(
            "无法打开手环目录，请检查 Windows WebClient 服务（错误码 {status}：{}）。",
            std::io::Error::from_raw_os_error(status as i32)
        ),
    }
}

#[cfg(windows)]
fn focus_explorer_window(share: &str) -> bool {
    use windows_sys::core::BOOL;
    use windows_sys::Win32::Foundation::{HWND, LPARAM};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        EnumChildWindows, EnumWindows, GetClassNameW, GetWindowTextW, IsIconic,
        SetForegroundWindow, ShowWindow, SW_RESTORE, SW_SHOW,
    };

    fn window_text(hwnd: HWND) -> String {
        let mut buf = [0u16; 512];
        let len = unsafe { GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32) };
        if len > 0 { String::from_utf16_lossy(&buf[..len as usize]) } else { String::new() }
    }

    struct Search<'a> {
        share: &'a str,
        found: HWND,
    }

    unsafe extern "system" fn check_child(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let state = &mut *(lparam as *mut Search<'_>);
        if window_text(hwnd).contains(state.share) {
            state.found = hwnd;
            return 0;
        }
        1
    }

    unsafe extern "system" fn check_top(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let state = &mut *(lparam as *mut Search<'_>);
        let mut class = [0u16; 64];
        let len = GetClassNameW(hwnd, class.as_mut_ptr(), class.len() as i32);
        if len <= 0 || String::from_utf16_lossy(&class[..len as usize]) != "CabinetWClass" {
            return 1;
        }
        if window_text(hwnd).contains(state.share) {
            state.found = hwnd;
            return 0;
        }
        let mut child = Search { share: state.share, found: std::ptr::null_mut() };
        EnumChildWindows(hwnd, Some(check_child), &mut child as *mut Search<'_> as LPARAM);
        if !child.found.is_null() {
            state.found = hwnd;
            return 0;
        }
        1
    }

    let mut search = Search { share, found: std::ptr::null_mut() };
    unsafe {
        EnumWindows(Some(check_top), &mut search as *mut Search<'_> as LPARAM);
        if !search.found.is_null() {
            ShowWindow(
                search.found,
                if IsIconic(search.found) != 0 { SW_RESTORE } else { SW_SHOW },
            );
            SetForegroundWindow(search.found);
            return true;
        }
    }
    false
}

fn open_in_file_manager(target: &str, share: &str) -> Result<(), String> {
    #[cfg(windows)]
    {
        if focus_explorer_window(share) {
            return Ok(());
        }
        use windows_sys::Win32::UI::{Shell::ShellExecuteW, WindowsAndMessaging::SW_SHOWNORMAL};
        let wide: Vec<u16> = target.encode_utf16().chain([0]).collect();
        let handle = unsafe {
            ShellExecuteW(
                std::ptr::null_mut(),
                windows_sys::w!("open"),
                wide.as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                SW_SHOWNORMAL,
            )
        };
        if handle as usize <= 32 {
            return Err("无法打开 Windows 文件资源管理器。".into());
        }
        Ok(())
    }
    #[cfg(target_os = "macos")]
    {
        let _ = share;
        let script = format!(r#"tell application "Finder" to open (mount volume "{target}")"#);
        let ok = std::process::Command::new("/usr/bin/osascript")
            .args(["-e", &script])
            .status()
            .is_ok_and(|s| s.success());
        if !ok {
            return Err("无法打开 Finder，请确认系统允许挂载本地 WebDAV 卷。".into());
        }
        Ok(())
    }
    #[cfg(all(not(windows), not(target_os = "macos")))]
    {
        let _ = share;
        let ok = std::process::Command::new("gio")
            .args(["open", target])
            .status()
            .is_ok_and(|s| s.success())
            || std::process::Command::new("xdg-open")
                .arg(target)
                .status()
                .is_ok_and(|s| s.success());
        if !ok {
            return Err("无法打开系统文件管理器，请确认已安装 gvfs/gio 或 xdg-open 且支持 WebDAV。".into());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_error_messages_explain_common_webclient_failures() {
        assert!(windows_wnet_error(1062).contains("WebClient"));
        assert!(windows_wnet_error(67).contains("WebDAV"));
        assert!(windows_wnet_error(1203).contains("1203"));
        assert!(windows_wnet_error(5).contains("拒绝"));
    }

    #[test]
    fn target_location_uses_platform_webdav_scheme() {
        let loc = target_location(12345, "Band-abc");
        #[cfg(windows)]
        assert_eq!(loc, r"\\127.0.0.1@12345\DavWWWRoot\Band-abc");
        #[cfg(target_os = "macos")]
        assert_eq!(loc, "http://127.0.0.1:12345/Band-abc/");
        #[cfg(all(not(windows), not(target_os = "macos")))]
        assert_eq!(loc, "dav://127.0.0.1:12345/Band-abc/");
    }
}

//! F12 hands the live guest filesystem to the desktop's file manager.
mod server;
mod vfs;

use crate::Engine;
use n67_core::engine::files::Response;
use server::Server;
use std::{sync::mpsc, thread};
use vfs::Reply;

/// Owned by run_engine, never shared across tabs, reboots or save slots.
#[derive(Default)]
pub(super) struct Manager {
    server: Option<Server>,
    shell: Option<Shell>,
    pending: Option<Reply>,
}

impl Manager {
    pub fn open(&mut self, engine: &Engine) -> Result<(), String> {
        if !engine.install_ready() {
            return Err("请等待手环启动完成后再按 F12。".into());
        }
        if self.shell.is_none() {
            let server = match &self.server {
                Some(server) => server,
                None => self
                    .server
                    .insert(Server::start().map_err(|e| format!("无法连接手环文件系统：{e}"))?),
            };
            self.shell = Some(Shell::start(server)?);
        }
        // Coalesce repeated clicks while the OS is still opening this share.
        // poll() reports the shell thread's error if it has disconnected.
        if let Some(shell) = &self.shell {
            let _ = shell.open.try_send(());
        }
        Ok(())
    }

    pub fn poll(&mut self, engine: &mut Engine) -> Result<(), String> {
        if self.server.is_none() {
            return Ok(());
        }
        if let Some(shell) = &self.shell {
            match shell.errors.try_recv() {
                Err(mpsc::TryRecvError::Empty) => (),
                error => {
                    self.shell = None;
                    return Err(error.unwrap_or_else(|_| "系统文件管理器未响应".into()));
                }
            }
        }
        // The guest UI thread has a single syscall slot. Match each reply to
        // its own request even when Explorer has several connections open.
        if let Some(reply) = &self.pending {
            if reply.is_closed() {
                engine.cancel_file_transfer();
            }
            return Ok(());
        }
        let received = self.server.as_ref().map(|server| server.requests.try_recv());
        match received {
            Some(Ok((request, reply))) => {
                if !reply.is_closed() {
                    match engine.request_files(request) {
                        Ok(()) => self.pending = Some(reply),
                        Err(e) => {
                            let _ = reply.send(Err(e));
                        }
                    }
                }
            }
            Some(Err(mpsc::TryRecvError::Empty)) | None => {}
            Some(Err(mpsc::TryRecvError::Disconnected)) => {
                self.server = None;
                self.shell = None;
                return Err("手环文件连接已断开，请重新按 F12。".into());
            }
        }
        Ok(())
    }

    pub fn finish(&mut self, result: Response) {
        if let Some(reply) = self.pending.take() {
            let _ = reply.send(result);
        }
    }
}

struct Shell {
    open: mpsc::SyncSender<()>,
    errors: mpsc::Receiver<String>,
}

impl Shell {
    fn start(server: &Server) -> Result<Self, String> {
        let (port, share) = (server.port, server.share.clone());
        let (open, requests) = mpsc::sync_channel(1);
        let (tx, errors) = mpsc::channel();
        // Connecting and opening can synchronously request metadata from the guest.
        thread::Builder::new()
            .name("band-open".into())
            .spawn(move || {
                if let Err(error) = open_folder(port, &share, requests) {
                    let _ = tx.send(error);
                }
            })
            .map_err(|e| format!("无法打开系统文件管理器：{e}"))?;
        Ok(Self { open, errors })
    }
}

#[cfg(windows)]
fn open_folder(port: u16, share: &str, requests: mpsc::Receiver<()>) -> Result<(), String> {
    use windows_sys::Win32::NetworkManagement::WNet::{
        WNetAddConnection2W, WNetCancelConnection2W, CONNECT_TEMPORARY, NETRESOURCEW,
        RESOURCETYPE_DISK,
    };
    use windows_sys::Win32::UI::{Shell::ShellExecuteW, WindowsAndMessaging::SW_SHOWNORMAL};
    let path = format!(r"\\127.0.0.1@{port}\DavWWWRoot\{share}");
    let mut wide: Vec<u16> = path.encode_utf16().chain([0]).collect();
    // Let Windows activate its WebDAV provider on demand. No drive letter or persistent mapping.
    let resource = NETRESOURCEW {
        dwType: RESOURCETYPE_DISK,
        lpRemoteName: wide.as_mut_ptr(),
        ..Default::default()
    };
    let status = unsafe {
        WNetAddConnection2W(
            &resource,
            std::ptr::null(),
            std::ptr::null(),
            CONNECT_TEMPORARY,
        )
    };
    if status != 0 {
        return Err(format!(
            "无法打开手环目录，请检查 Windows WebClient 服务：{}",
            std::io::Error::from_raw_os_error(status as i32)
        ));
    }
    let mut result = Ok(());
    for () in requests {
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
            result = Err("无法打开 Windows 文件资源管理器。".into());
            break;
        }
    }
    unsafe {
        WNetCancelConnection2W(wide.as_ptr(), 0, 0);
    }
    result
}

#[cfg(not(windows))]
fn open_folder(port: u16, share: &str, requests: mpsc::Receiver<()>) -> Result<(), String> {
    use std::process::Command;
    for () in requests {
        #[cfg(target_os = "macos")]
    let result = Command::new("/usr/bin/osascript").arg("-e")
        .arg(format!(r#"tell application "Finder" to open (mount volume "http://127.0.0.1:{port}/{share}/")"#)).status();
        #[cfg(not(target_os = "macos"))]
        let result = Command::new("xdg-open")
            .arg(format!("dav://127.0.0.1:{port}/{share}/"))
            .status();
        if !result.is_ok_and(|status| status.success()) {
            return Err("无法打开系统文件管理器，请确认系统支持 WebDAV。".into());
        }
    }
    Ok(())
}

//! Platform-neutral synchronous VFS bridge between any host file frontend
//! (Windows/macOS/Linux WebDAV or Android DocumentsProvider) and the running guest Engine.
use super::{child as guest_child, Entry, Reply as ReplyMsg, Request, Response, Upload};
use crate::engine::Engine;
use std::{
    fs::File,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc, Condvar, Mutex,
    },
    thread,
    time::Duration,
};

pub type Call = (Request, Reply);
pub type FsResult<T> = Result<T, FsError>;
pub type Guest = VfsClient;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FsError {
    Forbidden,
    NotFound,
    Exists,
    TooLarge,
    InsufficientStorage,
    PathTooLong,
    GeneralFailure,
}

impl FsError {
    pub fn message(self) -> &'static str {
        match self {
            Self::Forbidden => "权限不足或路径只读",
            Self::NotFound => "路径不存在",
            Self::Exists => "目标已存在",
            Self::TooLarge => "文件过大",
            Self::InsufficientStorage => "手环存储空间不足",
            Self::PathTooLong => "路径或文件名过长",
            Self::GeneralFailure => "手环文件系统操作失败",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Meta {
    pub directory: bool,
    pub size: u64,
    pub modified: u64,
}

enum ReplyState {
    Pending,
    Done(Response),
    Closed,
}

/// Standard-library oneshot between a frontend thread and the engine loop.
#[derive(Clone)]
pub struct Reply(Arc<(Mutex<ReplyState>, Condvar)>);

impl Reply {
    fn new() -> Self {
        Self(Arc::new((Mutex::new(ReplyState::Pending), Condvar::new())))
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, ReplyState> {
        self.0 .0.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn is_closed(&self) -> bool {
        matches!(*self.lock(), ReplyState::Closed)
    }

    pub fn send(&self, result: Response) -> bool {
        let mut state = self.lock();
        if matches!(*state, ReplyState::Pending) {
            *state = ReplyState::Done(result);
            self.0 .1.notify_all();
            true
        } else {
            false
        }
    }

    pub fn close(&self) {
        let mut state = self.lock();
        if matches!(*state, ReplyState::Pending) {
            *state = ReplyState::Closed;
            self.0 .1.notify_all();
        }
    }

    /// Wait for the engine reply while `alive` stays true. Giving up marks the reply closed
    /// so `VfsHost::poll` cancels the in-flight guest transfer.
    fn wait(&self, alive: &mut dyn FnMut() -> bool) -> Option<Response> {
        let mut state = self.lock();
        loop {
            match std::mem::replace(&mut *state, ReplyState::Closed) {
                ReplyState::Done(result) => return Some(result),
                ReplyState::Closed => return None,
                ReplyState::Pending => *state = ReplyState::Pending,
            }
            if !alive() {
                *state = ReplyState::Closed;
                return None;
            }
            let (guard, _) = self
                .0
                 .1
                .wait_timeout(state, Duration::from_millis(50))
                .unwrap_or_else(|e| e.into_inner());
            state = guard;
        }
    }
}

/// Create a matched `(VfsClient, VfsHost)` pair backed only by stdlib channels and atomics.
pub fn channel() -> (VfsClient, VfsHost) {
    let (sender, requests) = mpsc::sync_channel(1);
    let stopped = Arc::new(AtomicBool::new(false));
    (
        VfsClient { sender, stopped: stopped.clone() },
        VfsHost { requests, pending: None, stopped },
    )
}

/// Engine-side dispatcher polled from the simulation loop on every platform.
pub struct VfsHost {
    requests: mpsc::Receiver<Call>,
    pending: Option<Reply>,
    stopped: Arc<AtomicBool>,
}

impl VfsHost {
    pub fn poll(&mut self, engine: &mut Engine) -> Result<(), &'static str> {
        if let Some(reply) = &self.pending {
            if reply.is_closed() {
                engine.cancel_file_transfer();
            }
            return Ok(());
        }
        match self.requests.try_recv() {
            Ok((request, reply)) => {
                if !reply.is_closed() {
                    match engine.request_files(request) {
                        Ok(()) => self.pending = Some(reply),
                        Err(e) => {
                            let _ = reply.send(Err(e));
                        }
                    }
                }
                Ok(())
            }
            Err(mpsc::TryRecvError::Empty) => Ok(()),
            Err(mpsc::TryRecvError::Disconnected) => Err("手环文件连接已断开，请重新打开。"),
        }
    }

    pub fn finish(&mut self, result: Response) {
        if let Some(reply) = self.pending.take() {
            let _ = reply.send(result);
        }
    }

    /// Pull a completed guest result if any, deliver it to the waiting client,
    /// and report whether the guest filesystem was modified.
    pub fn finish_from_engine(&mut self, engine: &mut Engine) -> Option<bool> {
        let result = engine.take_file_result()?;
        let changed = matches!(result, Ok(ReplyMsg::Changed));
        self.finish(result);
        Some(changed)
    }

    /// Cancel any in-flight reply (for example on guest power off or restart).
    pub fn cancel_pending(&mut self) {
        if let Some(reply) = self.pending.take() {
            reply.close();
        }
    }

    pub fn try_recv(&self) -> Result<Call, mpsc::TryRecvError> {
        self.requests.try_recv()
    }

    pub fn recv(&self) -> Result<Call, mpsc::RecvError> {
        self.requests.recv()
    }

    pub fn recv_timeout(&self, timeout: Duration) -> Result<Call, mpsc::RecvTimeoutError> {
        self.requests.recv_timeout(timeout)
    }
}

impl Drop for VfsHost {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::SeqCst);
        self.cancel_pending();
    }
}

/// Cloneable frontend handle used by WebDAV workers or Android DocumentsProvider.
#[derive(Clone)]
pub struct VfsClient {
    sender: mpsc::SyncSender<Call>,
    stopped: Arc<AtomicBool>,
}

impl VfsClient {
    pub fn stop(&self) {
        self.stopped.store(true, Ordering::SeqCst);
    }

    pub fn stopped(&self) -> bool {
        self.stopped.load(Ordering::Acquire)
    }

    pub fn call(&self, request: Request, alive: &mut dyn FnMut() -> bool) -> FsResult<ReplyMsg> {
        if self.stopped() || !alive() {
            return Err(FsError::GeneralFailure);
        }
        let reply = Reply::new();
        let mut item = Some((request, reply.clone()));
        loop {
            match self.sender.try_send(item.take().unwrap()) {
                Ok(()) => break,
                Err(mpsc::TrySendError::Full(returned)) => {
                    item = Some(returned);
                    if self.stopped() || !alive() {
                        if let Some((_, reply)) = item.take() {
                            reply.close();
                        }
                        return Err(FsError::GeneralFailure);
                    }
                    thread::sleep(Duration::from_millis(50));
                }
                Err(mpsc::TrySendError::Disconnected(returned)) => {
                    returned.1.close();
                    return Err(FsError::GeneralFailure);
                }
            }
        }
        match reply.wait(alive) {
            Some(Ok(reply)) => Ok(reply),
            Some(Err(error)) => Err(map_error(&error)),
            None => Err(FsError::GeneralFailure),
        }
    }

    pub fn stat(&self, path: String, alive: &mut dyn FnMut() -> bool) -> FsResult<Meta> {
        match self.call(Request::Stat { path, follow: true }, alive)? {
            ReplyMsg::Metadata { directory, size, modified, .. } => {
                Ok(Meta { directory, size, modified })
            }
            ReplyMsg::Missing => Err(FsError::NotFound),
            _ => Err(FsError::GeneralFailure),
        }
    }

    pub fn list(&self, path: String, alive: &mut dyn FnMut() -> bool) -> FsResult<Vec<Entry>> {
        match self.call(Request::List(path), alive)? {
            ReplyMsg::Entries(entries) => Ok(entries),
            _ => Err(FsError::GeneralFailure),
        }
    }

    pub fn read(&self, path: String, alive: &mut dyn FnMut() -> bool) -> FsResult<Vec<u8>> {
        match self.call(Request::Read(path), alive)? {
            ReplyMsg::Data(data) => Ok(data),
            _ => Err(FsError::GeneralFailure),
        }
    }

    pub fn change(&self, request: Request, alive: &mut dyn FnMut() -> bool) -> FsResult<()> {
        match self.call(request, alive)? {
            ReplyMsg::Changed => Ok(()),
            _ => Err(FsError::GeneralFailure),
        }
    }

    pub fn upload(
        &self,
        path: String,
        file: File,
        replace: bool,
        alive: &mut dyn FnMut() -> bool,
    ) -> FsResult<()> {
        let source = Upload::new(file).map_err(|_| FsError::GeneralFailure)?;
        self.change(Request::Upload { path, source, replace }, alive)
    }

    pub fn write_bytes(
        &self,
        path: String,
        data: Vec<u8>,
        replace: bool,
        alive: &mut dyn FnMut() -> bool,
    ) -> FsResult<()> {
        let source = Upload::from_bytes(data);
        self.change(Request::Upload { path, source, replace }, alive)
    }

    pub fn delete_tree(
        &self,
        path: &str,
        directory: bool,
        alive: &mut dyn FnMut() -> bool,
    ) -> FsResult<()> {
        if directory {
            for entry in self.list(path.to_owned(), alive)? {
                let child = guest_child(path, &entry.name).map_err(|_| FsError::PathTooLong)?;
                self.delete_tree(&child, entry.directory, alive)?;
            }
        }
        self.change(Request::Delete(path.to_owned(), directory), alive)
    }
}

fn map_error(error: &str) -> FsError {
    let errno = error.split_once("errno ").and_then(|(_, tail)| {
        tail.split(|c: char| !c.is_ascii_digit()).next()?.parse::<u32>().ok()
    });
    match errno {
        Some(1 | 13 | 30) => FsError::Forbidden,
        Some(2) => FsError::NotFound,
        Some(17) => FsError::Exists,
        Some(27) => FsError::TooLarge,
        Some(28) => FsError::InsufficientStorage,
        Some(36) => FsError::PathTooLong,
        _ if error.contains("已存在同名") => FsError::Exists,
        _ => FsError::GeneralFailure,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_drop_unblocks_waiting_client_and_marks_stopped() {
        let (client, host) = channel();
        let worker = thread::spawn(move || {
            let mut alive = || !client.stopped();
            client.stat("/data".into(), &mut alive)
        });
        let (_req, reply) = host.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(!reply.is_closed());
        drop(host);
        assert_eq!(worker.join().unwrap(), Err(FsError::GeneralFailure));
    }

    #[test]
    fn map_error_translates_guest_errnos() {
        assert_eq!(map_error("手环打开失败：权限不足（errno 13）"), FsError::Forbidden);
        assert_eq!(map_error("手环打开失败：路径不存在（errno 2）"), FsError::NotFound);
        assert_eq!(map_error("已存在同名文件或目录，请换个名称"), FsError::Exists);
        assert_eq!(map_error("手环写入失败：空间不足（errno 28）"), FsError::InsufficientStorage);
        assert_eq!(map_error("手环修改失败：名称过长（errno 36）"), FsError::PathTooLong);
    }
}

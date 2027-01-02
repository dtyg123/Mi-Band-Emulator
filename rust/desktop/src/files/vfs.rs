//! Translate blocking WebDAV calls to the running firmware. Guest names never become host paths.
use n67_core::engine::files::{Entry, Reply as ReplyMsg, Request, Response, Upload};
use std::{
    fs::File,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc, Condvar, Mutex,
    },
    thread,
    time::Duration,
};

pub(super) type Call = (Request, Reply);

pub(super) type FsResult<T> = Result<T, FsError>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum FsError {
    Forbidden,
    NotFound,
    Exists,
    TooLarge,
    InsufficientStorage,
    PathTooLong,
    GeneralFailure,
}

#[derive(Clone, Debug)]
pub(super) struct Meta {
    pub directory: bool,
    pub size: u64,
    pub modified: u64,
}

enum ReplyState {
    Pending,
    Done(Response),
    Closed,
}

/// Standard-library oneshot between a connection thread and the engine loop.
#[derive(Clone)]
pub(super) struct Reply(Arc<(Mutex<ReplyState>, Condvar)>);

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

    fn close(&self) {
        let mut state = self.lock();
        if matches!(*state, ReplyState::Pending) {
            *state = ReplyState::Closed;
            self.0 .1.notify_all();
        }
    }

    /// Wait for the engine reply while `alive` stays true. Giving up marks the reply closed
    /// so `Manager::poll` cancels the in-flight guest transfer.
    fn wait(&self, alive: &mut dyn FnMut() -> bool) -> Option<Response> {
        let mut state = self.lock();
        loop {
            let current = std::mem::replace(&mut *state, ReplyState::Closed);
            match current {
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

#[derive(Clone)]
pub(super) struct Guest {
    sender: mpsc::SyncSender<Call>,
    stopped: Arc<AtomicBool>,
}

impl Guest {
    pub fn new(sender: mpsc::SyncSender<Call>, stopped: Arc<AtomicBool>) -> Self {
        Self { sender, stopped }
    }

    pub fn stopped(&self) -> bool {
        self.stopped.load(Ordering::Relaxed)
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
            ReplyMsg::Metadata {
                directory,
                size,
                modified,
                ..
            } => Ok(Meta {
                directory,
                size,
                modified,
            }),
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
}

// Map guest errno strings the same way the old DAV filesystem adapter did.
fn map_error(error: &str) -> FsError {
    let errno = error.split_once("errno ").and_then(|(_, tail)| {
        tail.split(|c: char| !c.is_ascii_digit())
            .next()?
            .parse::<u32>()
            .ok()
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

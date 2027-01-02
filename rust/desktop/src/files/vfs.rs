//! Translate WebDAV calls to the running firmware. Guest names never become host paths.
use bytes::{Buf, Bytes};
use dav_server::{davpath::DavPath, fs::*};
use n67_core::engine::files::{child, Entry, Reply, Request, Response, Upload};
use std::{
    fs::File,
    io::{Cursor, Seek, SeekFrom, Write},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::sync::{mpsc, oneshot};

pub(super) type Call = (Request, oneshot::Sender<Response>);

#[derive(Clone, Debug)]
pub(super) struct Guest(pub mpsc::Sender<Call>);

fn host_error(error: std::io::Error) -> FsError {
    match error.kind() {
        std::io::ErrorKind::StorageFull => FsError::InsufficientStorage,
        _ => FsError::GeneralFailure,
    }
}

fn name(path: &DavPath) -> FsResult<String> {
    let path = std::str::from_utf8(path.as_bytes()).map_err(|_| FsError::Forbidden)?;
    Ok(path
        .strip_suffix('/')
        .filter(|s| !s.is_empty())
        .unwrap_or(path)
        .to_owned())
}

impl Guest {
    async fn call(&self, request: Request) -> FsResult<Reply> {
        let (send, receive) = oneshot::channel();
        self.0
            .send((request, send))
            .await
            .map_err(|_| FsError::GeneralFailure)?;
        receive
            .await
            .map_err(|_| FsError::GeneralFailure)?
            .map_err(|error| {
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
            })
    }

    async fn stat(&self, path: String, follow: bool) -> FsResult<Meta> {
        match self.call(Request::Stat { path, follow }).await? {
            Reply::Metadata {
                directory,
                link,
                size,
                modified,
            } => Ok(Meta {
                directory,
                link,
                size,
                modified: UNIX_EPOCH
                    .checked_add(Duration::from_secs(modified))
                    .unwrap_or(UNIX_EPOCH),
            }),
            Reply::Missing => Err(FsError::NotFound),
            _ => Err(FsError::GeneralFailure),
        }
    }

    async fn read(&self, path: String) -> FsResult<Vec<u8>> {
        match self.call(Request::Read(path)).await? {
            Reply::Data(data) => Ok(data),
            _ => Err(FsError::GeneralFailure),
        }
    }

    async fn change(&self, request: Request) -> FsResult<()> {
        match self.call(request).await? {
            Reply::Changed => Ok(()),
            _ => Err(FsError::GeneralFailure),
        }
    }

    async fn upload(&self, path: String, file: File, replace: bool) -> FsResult<()> {
        let source = Upload::new(file).map_err(|_| FsError::GeneralFailure)?;
        self.change(Request::Upload {
            path,
            source,
            replace,
        })
        .await
    }

    fn move_to<'a>(
        &'a self,
        from: &'a DavPath,
        to: &'a DavPath,
        replace: bool,
    ) -> FsFuture<'a, ()> {
        Box::pin(async move {
            self.change(Request::Move {
                from: name(from)?,
                to: name(to)?,
                replace,
            })
            .await
        })
    }
}

#[derive(Clone, Debug)]
struct Meta {
    directory: bool,
    link: bool,
    size: u64,
    modified: SystemTime,
}

impl DavMetaData for Meta {
    fn len(&self) -> u64 {
        self.size
    }
    fn modified(&self) -> FsResult<SystemTime> {
        Ok(self.modified)
    }
    fn is_dir(&self) -> bool {
        self.directory
    }
    fn is_symlink(&self) -> bool {
        self.link
    }
}

struct Item {
    guest: Guest,
    parent: String,
    entry: Entry,
    follow: bool,
}

impl DavDirEntry for Item {
    fn name(&self) -> Vec<u8> {
        self.entry.name.as_bytes().to_vec()
    }

    fn metadata(&self) -> FsFuture<'_, Box<dyn DavMetaData>> {
        Box::pin(async move {
            let path = child(&self.parent, &self.entry.name).map_err(|_| FsError::PathTooLong)?;
            Ok(Box::new(self.guest.stat(path, self.follow).await?) as Box<dyn DavMetaData>)
        })
    }
}

impl DavFileSystem for Guest {
    fn metadata<'a>(&'a self, path: &'a DavPath) -> FsFuture<'a, Box<dyn DavMetaData>> {
        Box::pin(async move {
            Ok(Box::new(self.stat(name(path)?, true).await?) as Box<dyn DavMetaData>)
        })
    }

    fn symlink_metadata<'a>(&'a self, path: &'a DavPath) -> FsFuture<'a, Box<dyn DavMetaData>> {
        Box::pin(async move {
            Ok(Box::new(self.stat(name(path)?, false).await?) as Box<dyn DavMetaData>)
        })
    }

    fn read_dir<'a>(
        &'a self,
        path: &'a DavPath,
        meta: ReadDirMeta,
    ) -> FsFuture<'a, FsStream<Box<dyn DavDirEntry>>> {
        Box::pin(async move {
            let parent = name(path)?;
            let Reply::Entries(entries) = self.call(Request::List(parent.clone())).await? else {
                return Err(FsError::GeneralFailure);
            };
            let guest = self.clone();
            let follow = meta == ReadDirMeta::Data;
            let items = entries.into_iter().map(move |entry| {
                Ok(Box::new(Item {
                    guest: guest.clone(),
                    parent: parent.clone(),
                    entry,
                    follow,
                }) as Box<dyn DavDirEntry>)
            });
            Ok(Box::pin(futures_util::stream::iter(items)) as FsStream<Box<dyn DavDirEntry>>)
        })
    }

    fn create_dir<'a>(&'a self, path: &'a DavPath) -> FsFuture<'a, ()> {
        Box::pin(async move { self.change(Request::CreateDir(name(path)?)).await })
    }

    fn remove_file<'a>(&'a self, path: &'a DavPath) -> FsFuture<'a, ()> {
        Box::pin(async move { self.change(Request::Delete(name(path)?, false)).await })
    }

    fn remove_dir<'a>(&'a self, path: &'a DavPath) -> FsFuture<'a, ()> {
        Box::pin(async move { self.change(Request::Delete(name(path)?, true)).await })
    }

    fn rename<'a>(&'a self, from: &'a DavPath, to: &'a DavPath) -> FsFuture<'a, ()> {
        self.move_to(from, to, false)
    }

    fn rename_replace<'a>(&'a self, from: &'a DavPath, to: &'a DavPath) -> FsFuture<'a, ()> {
        self.move_to(from, to, true)
    }

    fn copy<'a>(&'a self, from: &'a DavPath, to: &'a DavPath) -> FsFuture<'a, ()> {
        Box::pin(async move {
            let data = self.read(name(from)?).await?;
            self.change(Request::Import(name(to)?, data.into())).await
        })
    }

    fn open<'a>(
        &'a self,
        path: &'a DavPath,
        options: OpenOptions,
    ) -> FsFuture<'a, Box<dyn DavFile>> {
        Box::pin(async move {
            let path = name(path)?;
            let mut meta = match self.stat(path.clone(), true).await {
                Ok(_) if options.create_new => return Err(FsError::Exists),
                Ok(m) if m.directory => return Err(FsError::Forbidden),
                Ok(m) => m,
                Err(FsError::NotFound) if options.create || options.create_new => Meta {
                    directory: false,
                    link: false,
                    size: 0,
                    modified: SystemTime::now(),
                },
                Err(e) => return Err(e),
            };
            let data = if options.write {
                // Publish only on flush. A cancelled HTTP body drops the anonymous file.
                let mut file = tempfile::tempfile().map_err(host_error)?;
                if !options.truncate && meta.size > 0 {
                    file.write_all(&self.read(path.clone()).await?)
                        .map_err(host_error)?;
                    if !options.append {
                        file.rewind().map_err(host_error)?;
                    }
                }
                Contents::Write {
                    file,
                    expected: options.size,
                    received: 0,
                    replace: !options.create_new,
                }
            } else {
                let bytes = self.read(path.clone()).await?;
                meta.size = bytes.len() as u64;
                Contents::Read(Cursor::new(Bytes::from(bytes)))
            };
            Ok(Box::new(Handle {
                guest: self.clone(),
                path,
                meta,
                data,
            }) as Box<dyn DavFile>)
        })
    }
}

#[derive(Debug)]
enum Contents {
    Read(Cursor<Bytes>),
    Write {
        file: File,
        expected: Option<u64>,
        received: u64,
        replace: bool,
    },
}

#[derive(Debug)]
struct Handle {
    guest: Guest,
    path: String,
    meta: Meta,
    data: Contents,
}

impl DavFile for Handle {
    fn metadata(&mut self) -> FsFuture<'_, Box<dyn DavMetaData>> {
        Box::pin(async { Ok(Box::new(self.meta.clone()) as Box<dyn DavMetaData>) })
    }

    fn read_bytes(&mut self, count: usize) -> FsFuture<'_, Bytes> {
        Box::pin(async move {
            let Contents::Read(cursor) = &mut self.data else {
                return Err(FsError::Forbidden);
            };
            let len = cursor.remaining().min(count);
            let start = cursor.position() as usize;
            if len == 0 {
                return Ok(Bytes::new());
            }
            cursor.advance(len);
            Ok(cursor.get_ref().slice(start..start + len))
        })
    }

    fn write_bytes(&mut self, bytes: Bytes) -> FsFuture<'_, ()> {
        self.write_buf(Box::new(bytes))
    }

    fn write_buf(&mut self, mut buf: Box<dyn Buf + Send>) -> FsFuture<'_, ()> {
        Box::pin(async move {
            let Contents::Write { file, received, .. } = &mut self.data else {
                return Err(FsError::Forbidden);
            };
            while buf.has_remaining() {
                let chunk = buf.chunk();
                file.write_all(chunk).map_err(host_error)?;
                *received += chunk.len() as u64;
                buf.advance(chunk.len());
            }
            Ok(())
        })
    }

    fn seek(&mut self, pos: SeekFrom) -> FsFuture<'_, u64> {
        Box::pin(async move {
            Ok(match &mut self.data {
                Contents::Read(cursor) => cursor.seek(pos).map_err(host_error)?,
                Contents::Write { file, .. } => file.seek(pos).map_err(host_error)?,
            })
        })
    }

    fn flush(&mut self) -> FsFuture<'_, ()> {
        Box::pin(async move {
            if let Contents::Write {
                file,
                expected,
                received,
                replace,
            } = &mut self.data
            {
                if expected.is_some_and(|size| size != *received) {
                    return Err(FsError::GeneralFailure);
                }
                file.flush().map_err(host_error)?;
                self.guest
                    .upload(
                        self.path.clone(),
                        file.try_clone().map_err(host_error)?,
                        *replace,
                    )
                    .await?;
            }
            Ok(())
        })
    }
}

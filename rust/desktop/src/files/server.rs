//! One loopback listener per booted device. Only the opaque share path exposes the VFS.
use super::vfs::{Call, FsError, FsResult, Guest, Meta};
use n67_core::engine::files::{child as guest_child, Entry, Request};
use std::{
    fs::File,
    io::{self, BufRead, BufReader, Read, Write},
    net::{Ipv4Addr, TcpListener, TcpStream},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc,
    },
    thread::{self, JoinHandle},
    time::Duration,
};

const READ_TIMEOUT: Duration = Duration::from_secs(30);
const WRITE_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_HEAD_BYTES: usize = 32 * 1024;
const MAX_LINE_BYTES: usize = 8 * 1024;
const MAX_XML_BODY: usize = 256 * 1024;
const DAV_NS: &str = "DAV:";
const MS_NS: &str = "urn:schemas-microsoft-com:";
const ALLOW_METHODS: &str =
    "OPTIONS, GET, HEAD, PROPFIND, PUT, DELETE, MKCOL, MOVE, COPY, PROPPATCH";

pub(super) struct Server {
    pub port: u16,
    pub share: String,
    pub requests: mpsc::Receiver<Call>,
    stopped: Arc<AtomicBool>,
    accept: Option<JoinHandle<()>>,
}

struct Ctx {
    host: String,
    share: String,
    guest: Guest,
    stopped: Arc<AtomicBool>,
}

impl Server {
    pub fn start() -> io::Result<Self> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        listener.set_nonblocking(true)?;
        let port = listener.local_addr()?.port();
        let mut nonce = [0u8; 16];
        getrandom::fill(&mut nonce).map_err(|e| io::Error::other(e.to_string()))?;
        let share = format!("Band-{:032x}", u128::from_le_bytes(nonce));
        let (sender, requests) = mpsc::sync_channel(1);
        let stopped = Arc::new(AtomicBool::new(false));
        let ctx = Arc::new(Ctx {
            host: format!("127.0.0.1:{port}"),
            share: share.clone(),
            guest: Guest::new(sender, stopped.clone()),
            stopped: stopped.clone(),
        });
        let accept_ctx = ctx.clone();
        let accept = thread::Builder::new()
            .name("band-files".into())
            .spawn(move || {
                while !accept_ctx.stopped.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            if accept_ctx.stopped.load(Ordering::Relaxed) {
                                break;
                            }
                            let ctx = accept_ctx.clone();
                            let _ = thread::Builder::new()
                                .name("band-files-conn".into())
                                .spawn(move || {
                                    let _ = handle_connection(stream, ctx);
                                });
                        }
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(10));
                        }
                        Err(e)
                            if matches!(
                                e.kind(),
                                io::ErrorKind::Interrupted
                                    | io::ErrorKind::ConnectionAborted
                                    | io::ErrorKind::ConnectionReset
                            ) =>
                        {
                            thread::sleep(Duration::from_millis(10));
                        }
                        Err(_) => break,
                    }
                }
            })?;
        Ok(Self {
            port,
            share,
            requests,
            stopped,
            accept: Some(accept),
        })
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::SeqCst);
        if let Some(handle) = self.accept.take() {
            let _ = handle.join();
        }
    }
}

fn handle_connection(stream: TcpStream, ctx: Arc<Ctx>) -> io::Result<()> {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(READ_TIMEOUT));
    let _ = stream.set_write_timeout(Some(WRITE_TIMEOUT));
    let mut reader = BufReader::with_capacity(16 * 1024, stream);
    if ctx.stopped.load(Ordering::Relaxed) {
        return Ok(());
    }
    let head = match read_head(&mut reader) {
        Ok(Some(head)) => head,
        Ok(None) => return Ok(()),
        Err(code) => {
            write_response(reader.get_mut(), &error_response(code), false);
            return Ok(());
        }
    };
    let host_ok = {
        let mut hosts = head.header_values("host");
        matches!((hosts.next(), hosts.next()), (Some(host), None) if host == ctx.host)
    };
    if !host_ok || head.has("origin") || head.has("sec-fetch-site") {
        write_response(reader.get_mut(), &error_response(403), false);
        return Ok(());
    }
    let framing = match parse_framing(&head) {
        Ok(framing) => framing,
        Err(code) => {
            write_response(reader.get_mut(), &error_response(code), false);
            return Ok(());
        }
    };
    if head.target == "*" {
        let response = if head.method == "OPTIONS" {
            options_response()
        } else {
            error_response(400)
        };
        write_response(reader.get_mut(), &response, false);
        return Ok(());
    }
    let raw_path = match request_path(&head.target) {
        Ok(path) => path.to_owned(),
        Err(()) => {
            write_response(reader.get_mut(), &error_response(400), false);
            return Ok(());
        }
    };
    if raw_path == "/" && head.method == "OPTIONS" {
        write_response(reader.get_mut(), &options_response(), false);
        return Ok(());
    }
    let path = match parse_path(&raw_path, &ctx.share) {
        Ok(path) => path,
        Err(PathError::Bad) => {
            write_response(reader.get_mut(), &error_response(400), false);
            return Ok(());
        }
        Err(PathError::NotFound) => {
            write_response(reader.get_mut(), &error_response(404), false);
            return Ok(());
        }
    };
    // The collection root is read-only from the web view.
    if path.guest == "/" && !matches!(head.method.as_str(), "OPTIONS" | "PROPFIND" | "HEAD" | "GET")
    {
        write_response(reader.get_mut(), &error_response(404), false);
        return Ok(());
    }
    let guest = ctx.guest.clone();
    let head_only = head.method == "HEAD";
    let mut conn = Conn {
        reader: &mut reader,
        ctx: &ctx,
        guest,
        head,
        body: BodyState::from_framing(framing),
    };
    let response = dispatch(&mut conn, &path);
    write_response(conn.reader.get_mut(), &response, head_only);
    drain_small_body(&mut conn);
    Ok(())
}

struct Head {
    method: String,
    target: String,
    headers: Vec<(String, String)>,
}

impl Head {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }

    fn header_values<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a str> + 'a {
        self.headers
            .iter()
            .filter(move |(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }

    fn has(&self, name: &str) -> bool {
        self.headers.iter().any(|(key, _)| key == name)
    }
}

fn is_token_char(b: u8) -> bool {
    b.is_ascii_alphanumeric()
        || matches!(
            b,
            b'!' | b'#'
                | b'$'
                | b'%'
                | b'&'
                | b'\''
                | b'*'
                | b'+'
                | b'-'
                | b'.'
                | b'^'
                | b'_'
                | b'`'
                | b'|'
                | b'~'
        )
}

fn is_scheme_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.')
}

enum LineError {
    TooLong,
    Io,
}

fn read_line(reader: &mut BufReader<TcpStream>, max: usize) -> Result<Option<Vec<u8>>, LineError> {
    let mut out = Vec::new();
    loop {
        let buf = reader.fill_buf().map_err(|_| LineError::Io)?;
        if buf.is_empty() {
            return if out.is_empty() {
                Ok(None)
            } else {
                Err(LineError::Io)
            };
        }
        if let Some(pos) = buf.iter().position(|&b| b == b'\n') {
            if out.len() + pos > max {
                return Err(LineError::TooLong);
            }
            out.extend_from_slice(&buf[..pos]);
            reader.consume(pos + 1);
            if out.last() == Some(&b'\r') {
                out.pop();
            }
            return Ok(Some(out));
        }
        let len = buf.len();
        if out.len() + len > max {
            return Err(LineError::TooLong);
        }
        out.extend_from_slice(buf);
        reader.consume(len);
    }
}

fn read_head(reader: &mut BufReader<TcpStream>) -> Result<Option<Head>, u16> {
    let line = match read_line(reader, MAX_LINE_BYTES) {
        Ok(Some(line)) => line,
        Ok(None) => return Ok(None),
        Err(LineError::TooLong) => return Err(414),
        Err(LineError::Io) => return Ok(None),
    };
    let mut total = line.len();
    let text = std::str::from_utf8(&line).map_err(|_| 400u16)?;
    let mut parts = text.split(' ');
    let method = parts.next().ok_or(400u16)?;
    let target = parts.next().ok_or(400u16)?;
    let version = parts.next().ok_or(400u16)?;
    if parts.next().is_some() || method.is_empty() || target.is_empty() {
        return Err(400);
    }
    if !method.bytes().all(is_token_char) {
        return Err(400);
    }
    if version != "HTTP/1.1" && version != "HTTP/1.0" {
        return Err(400);
    }
    if !target.bytes().all(|b| (0x21..=0x7e).contains(&b)) {
        return Err(400);
    }
    let mut headers: Vec<(String, String)> = Vec::new();
    loop {
        let line = match read_line(reader, MAX_HEAD_BYTES) {
            Ok(Some(line)) => line,
            Ok(None) => return Err(400),
            Err(LineError::TooLong) => return Err(431),
            Err(LineError::Io) => return Err(400),
        };
        total += line.len() + 2;
        if total > MAX_HEAD_BYTES {
            return Err(431);
        }
        if line.is_empty() {
            break;
        }
        if headers.len() >= 128 {
            return Err(431);
        }
        if line[0] == b' ' || line[0] == b'\t' {
            return Err(400);
        }
        let colon = line.iter().position(|&b| b == b':').ok_or(400u16)?;
        let name = &line[..colon];
        if name.is_empty() || !name.iter().all(|&b| is_token_char(b)) {
            return Err(400);
        }
        let mut value = &line[colon + 1..];
        while let Some((&b, rest)) = value.split_first() {
            if b == b' ' || b == b'\t' {
                value = rest;
            } else {
                break;
            }
        }
        while let Some((&b, rest)) = value.split_last() {
            if b == b' ' || b == b'\t' {
                value = rest;
            } else {
                break;
            }
        }
        if value.iter().any(|&b| (b < 0x20 && b != b'\t') || b == 0x7f) {
            return Err(400);
        }
        let name = std::str::from_utf8(name)
            .map_err(|_| 400u16)?
            .to_ascii_lowercase();
        let value = std::str::from_utf8(value)
            .map_err(|_| 400u16)?
            .to_owned();
        headers.push((name, value));
    }
    Ok(Some(Head {
        method: method.to_owned(),
        target: target.to_owned(),
        headers,
    }))
}

#[derive(Clone, Copy)]
enum Framing {
    None,
    Length(u64),
    Chunked,
}

fn parse_framing(head: &Head) -> Result<Framing, u16> {
    let te: Vec<&str> = head
        .header_values("transfer-encoding")
        .flat_map(|value| value.split(','))
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .collect();
    let cl: Vec<&str> = head
        .header_values("content-length")
        .map(str::trim)
        .collect();
    if !te.is_empty() {
        if !cl.is_empty() {
            return Err(400);
        }
        if te.len() == 1 && te[0].eq_ignore_ascii_case("chunked") {
            return Ok(Framing::Chunked);
        }
        return Err(400);
    }
    if !cl.is_empty() {
        let mut value: Option<u64> = None;
        for raw in cl {
            if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
                return Err(400);
            }
            let n = raw.parse::<u64>().map_err(|_| 400u16)?;
            if let Some(prev) = value {
                if prev != n {
                    return Err(400);
                }
            } else {
                value = Some(n);
            }
        }
        return Ok(Framing::Length(value.unwrap_or(0)));
    }
    Ok(Framing::None)
}

fn request_path(target: &str) -> Result<&str, ()> {
    let raw = if target.starts_with('/') {
        target
    } else if let Some(pos) = target.find("://") {
        let scheme = &target[..pos];
        if scheme.is_empty() || !scheme.bytes().all(is_scheme_char) {
            return Err(());
        }
        let rest = &target[pos + 3..];
        match rest.find('/') {
            Some(slash) => &rest[slash..],
            None => "/",
        }
    } else {
        return Err(());
    };
    strip_query(raw)
}

fn strip_query(path: &str) -> Result<&str, ()> {
    if path.contains('#') {
        return Err(());
    }
    let path = match path.find('?') {
        Some(pos) => &path[..pos],
        None => path,
    };
    if !path.starts_with('/') {
        return Err(());
    }
    Ok(path)
}

fn destination_path<'a>(raw: &'a str, host: &str) -> Result<&'a str, ()> {
    let raw = raw.trim();
    let path = if raw.starts_with("//") {
        let rest = &raw[2..];
        let (authority, path) = match rest.find('/') {
            Some(pos) => (&rest[..pos], &rest[pos..]),
            None => (rest, "/"),
        };
        if authority != host {
            return Err(());
        }
        path
    } else if raw.starts_with('/') {
        raw
    } else if let Some(pos) = raw.find("://") {
        let scheme = &raw[..pos];
        if scheme.is_empty() || !scheme.bytes().all(is_scheme_char) {
            return Err(());
        }
        let rest = &raw[pos + 3..];
        let (authority, path) = match rest.find('/') {
            Some(pos) => (&rest[..pos], &rest[pos..]),
            None => (rest, "/"),
        };
        if authority != host {
            return Err(());
        }
        path
    } else {
        return Err(());
    };
    strip_query(path)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PathError {
    Bad,
    NotFound,
}

#[derive(Debug)]
struct PathInfo {
    guest: String,
}

fn percent_decode(segment: &str) -> Result<Vec<u8>, PathError> {
    let bytes = segment.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return Err(PathError::Bad);
            }
            let hi = hex_val(bytes[i + 1]).ok_or(PathError::Bad)?;
            let lo = hex_val(bytes[i + 2]).ok_or(PathError::Bad)?;
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    Ok(out)
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn parse_path(raw: &str, share: &str) -> Result<PathInfo, PathError> {
    if !raw.starts_with('/') {
        return Err(PathError::Bad);
    }
    if raw.bytes().any(|b| !(0x21..=0x7e).contains(&b)) {
        return Err(PathError::Bad);
    }
    let mut parts: Vec<String> = Vec::new();
    for segment in raw[1..].split('/') {
        if segment.is_empty() {
            continue;
        }
        let decoded = percent_decode(segment)?;
        let text = String::from_utf8(decoded).map_err(|_| PathError::Bad)?;
        match text.as_str() {
            "." => {}
            ".." => {
                if parts.pop().is_none() {
                    return Err(PathError::Bad);
                }
            }
            _ => {
                if text.contains('\0') || text.contains('/') || text.contains('\\') {
                    return Err(PathError::Bad);
                }
                parts.push(text);
            }
        }
    }
    let Some((first, rest)) = parts.split_first() else {
        return Err(PathError::NotFound);
    };
    if first != share {
        return Err(PathError::NotFound);
    }
    let guest = if rest.is_empty() {
        "/".to_owned()
    } else {
        format!("/{}", rest.join("/"))
    };
    Ok(PathInfo { guest })
}

// Compare decoded guest paths on component boundaries, ignoring a trailing slash.
fn disjoint(source: &str, target: &str) -> bool {
    fn contains(parent: &[u8], child: &[u8]) -> bool {
        child
            .strip_prefix(parent)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with(b"/"))
    }
    let source = source
        .strip_suffix('/')
        .unwrap_or(source)
        .as_bytes();
    let target = target
        .strip_suffix('/')
        .unwrap_or(target)
        .as_bytes();
    !contains(source, target) && !contains(target, source)
}

fn client_alive(stream: &TcpStream) -> bool {
    if stream.set_nonblocking(true).is_err() {
        return false;
    }
    let mut byte = [0u8; 1];
    let alive = match stream.peek(&mut byte) {
        Ok(0) => false,
        Ok(_) => true,
        Err(e) if e.kind() == io::ErrorKind::WouldBlock => true,
        Err(_) => false,
    };
    let _ = stream.set_nonblocking(false);
    alive
}

struct Conn<'a> {
    reader: &'a mut BufReader<TcpStream>,
    ctx: &'a Ctx,
    guest: Guest,
    head: Head,
    body: BodyState,
}

impl<'a> Conn<'a> {
    fn with_guest<T>(&self, call: impl FnOnce(&Guest, &mut dyn FnMut() -> bool) -> T) -> T {
        let stream = self.reader.get_ref();
        let guest = &self.guest;
        let mut alive = || !guest.stopped() && client_alive(stream);
        call(guest, &mut alive)
    }

    fn stat(&self, path: &str) -> FsResult<Meta> {
        let path = path.to_owned();
        self.with_guest(|guest, alive| guest.stat(path, alive))
    }

    fn list(&self, path: &str) -> FsResult<Vec<Entry>> {
        let path = path.to_owned();
        self.with_guest(|guest, alive| guest.list(path, alive))
    }

    fn read_file(&self, path: &str) -> FsResult<Vec<u8>> {
        let path = path.to_owned();
        self.with_guest(|guest, alive| guest.read(path, alive))
    }

    fn change(&self, request: Request) -> FsResult<()> {
        self.with_guest(|guest, alive| guest.change(request, alive))
    }

    fn upload(&self, path: String, file: File, replace: bool) -> FsResult<()> {
        self.with_guest(|guest, alive| guest.upload(path, file, replace, alive))
    }

    fn begin_body(&mut self) -> Result<(), Response> {
        if let Some(expect) = self.head.header("expect") {
            let asks = expect
                .split(',')
                .any(|value| value.trim().eq_ignore_ascii_case("100-continue"));
            if !asks {
                return Err(error_response(417));
            }
            if self.body.wants_continue() {
                let stream = self.reader.get_mut();
                if stream
                    .write_all(b"HTTP/1.1 100 Continue\r\n\r\n")
                    .and_then(|_| stream.flush())
                    .is_err()
                {
                    return Err(error_response(400));
                }
            }
        }
        Ok(())
    }

    fn read_body_limited(&mut self, limit: usize) -> Result<Vec<u8>, Response> {
        self.begin_body()?;
        let mut out = Vec::new();
        let mut buf = [0u8; 8192];
        loop {
            let n = body_read(&mut *self.reader, &mut self.body, &mut buf)
                .map_err(body_error_response)?;
            if n == 0 {
                break;
            }
            if out.len() + n > limit {
                return Err(error_response(413));
            }
            out.extend_from_slice(&buf[..n]);
        }
        Ok(out)
    }

    fn stream_body_to(&mut self, file: &mut File) -> Result<u64, Response> {
        self.begin_body()?;
        let mut total = 0u64;
        let mut buf = [0u8; 64 * 1024];
        loop {
            let n = body_read(&mut *self.reader, &mut self.body, &mut buf)
                .map_err(body_error_response)?;
            if n == 0 {
                break;
            }
            file.write_all(&buf[..n]).map_err(|_| error_response(500))?;
            total += n as u64;
        }
        Ok(total)
    }
}

enum ChunkState {
    Size,
    Data,
    DataCrlf,
    Trailers,
    Done,
}

enum BodyState {
    None,
    Length { remaining: u64 },
    Chunked {
        state: ChunkState,
        remaining: u64,
        trailer_bytes: usize,
    },
}

impl BodyState {
    fn from_framing(framing: Framing) -> Self {
        match framing {
            Framing::None => BodyState::None,
            Framing::Length(remaining) if remaining == 0 => BodyState::None,
            Framing::Length(remaining) => BodyState::Length { remaining },
            Framing::Chunked => BodyState::Chunked {
                state: ChunkState::Size,
                remaining: 0,
                trailer_bytes: 0,
            },
        }
    }

    fn wants_continue(&self) -> bool {
        match self {
            BodyState::None => false,
            BodyState::Length { remaining } => *remaining > 0,
            BodyState::Chunked { .. } => true,
        }
    }
}

enum BodyError {
    Incomplete,
    Invalid,
    Io,
}

fn body_error_response(error: BodyError) -> Response {
    match error {
        BodyError::Incomplete | BodyError::Invalid | BodyError::Io => error_response(400),
    }
}

fn map_line_error(error: LineError) -> BodyError {
    match error {
        LineError::TooLong => BodyError::Invalid,
        LineError::Io => BodyError::Io,
    }
}

fn body_read(
    reader: &mut BufReader<TcpStream>,
    state: &mut BodyState,
    buf: &mut [u8],
) -> Result<usize, BodyError> {
    match state {
        BodyState::None => Ok(0),
        BodyState::Length { remaining } => {
            if *remaining == 0 {
                return Ok(0);
            }
            let want = if *remaining < buf.len() as u64 {
                *remaining as usize
            } else {
                buf.len()
            };
            let n = reader.read(&mut buf[..want]).map_err(|_| BodyError::Io)?;
            if n == 0 {
                return Err(BodyError::Incomplete);
            }
            *remaining -= n as u64;
            Ok(n)
        }
        BodyState::Chunked {
            state,
            remaining,
            trailer_bytes,
        } => loop {
            match *state {
                ChunkState::Done => return Ok(0),
                ChunkState::Size => {
                    let line = read_line(reader, 1024)
                        .map_err(map_line_error)?
                        .ok_or(BodyError::Incomplete)?;
                    let text = std::str::from_utf8(&line).map_err(|_| BodyError::Invalid)?;
                    let size_part = text.split(';').next().unwrap_or("").trim();
                    if size_part.is_empty()
                        || !size_part.bytes().all(|b| b.is_ascii_hexdigit())
                    {
                        return Err(BodyError::Invalid);
                    }
                    let size =
                        u64::from_str_radix(size_part, 16).map_err(|_| BodyError::Invalid)?;
                    if size == 0 {
                        *state = ChunkState::Trailers;
                        *trailer_bytes = 0;
                    } else {
                        *remaining = size;
                        *state = ChunkState::Data;
                    }
                }
                ChunkState::Data => {
                    if *remaining == 0 {
                        *state = ChunkState::DataCrlf;
                        continue;
                    }
                    let want = if *remaining < buf.len() as u64 {
                        *remaining as usize
                    } else {
                        buf.len()
                    };
                    let n = reader.read(&mut buf[..want]).map_err(|_| BodyError::Io)?;
                    if n == 0 {
                        return Err(BodyError::Incomplete);
                    }
                    *remaining -= n as u64;
                    if *remaining == 0 {
                        *state = ChunkState::DataCrlf;
                    }
                    return Ok(n);
                }
                ChunkState::DataCrlf => {
                    let line = read_line(reader, 2)
                        .map_err(map_line_error)?
                        .ok_or(BodyError::Incomplete)?;
                    if !line.is_empty() {
                        return Err(BodyError::Invalid);
                    }
                    *state = ChunkState::Size;
                }
                ChunkState::Trailers => {
                    let line = read_line(reader, 4096)
                        .map_err(map_line_error)?
                        .ok_or(BodyError::Incomplete)?;
                    if line.is_empty() {
                        *state = ChunkState::Done;
                        return Ok(0);
                    }
                    *trailer_bytes += line.len();
                    if *trailer_bytes > 8192 {
                        return Err(BodyError::Invalid);
                    }
                }
            }
        },
    }
}

fn drain_small_body(conn: &mut Conn) {
    let remaining = match &conn.body {
        BodyState::Length { remaining } => *remaining,
        _ => return,
    };
    if remaining == 0 || remaining > 1024 * 1024 || conn.head.has("expect") {
        return;
    }
    let _ = conn
        .reader
        .get_ref()
        .set_read_timeout(Some(Duration::from_millis(500)));
    let mut buf = [0u8; 8192];
    loop {
        match body_read(&mut *conn.reader, &mut conn.body, &mut buf) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
    }
}

struct Response {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

fn error_response(status: u16) -> Response {
    Response {
        status,
        headers: Vec::new(),
        body: Vec::new(),
    }
}

fn created_or_updated(existed: bool) -> Response {
    Response {
        status: if existed { 204 } else { 201 },
        headers: Vec::new(),
        body: Vec::new(),
    }
}

fn method_not_allowed() -> Response {
    let mut response = error_response(405);
    response
        .headers
        .push(("Allow".to_owned(), ALLOW_METHODS.to_owned()));
    response
}

fn options_response() -> Response {
    Response {
        status: 200,
        headers: vec![
            ("DAV".to_owned(), "1".to_owned()),
            ("MS-Author-Via".to_owned(), "DAV".to_owned()),
            ("Allow".to_owned(), ALLOW_METHODS.to_owned()),
        ],
        body: Vec::new(),
    }
}

fn xml_response(status: u16, xml: String) -> Response {
    Response {
        status,
        headers: vec![(
            "Content-Type".to_owned(),
            "application/xml; charset=utf-8".to_owned(),
        )],
        body: xml.into_bytes(),
    }
}

fn reason(status: u16) -> &'static str {
    match status {
        100 => "Continue",
        200 => "OK",
        201 => "Created",
        204 => "No Content",
        207 => "Multi-Status",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        409 => "Conflict",
        411 => "Length Required",
        412 => "Precondition Failed",
        413 => "Payload Too Large",
        414 => "URI Too Long",
        415 => "Unsupported Media Type",
        417 => "Expectation Failed",
        431 => "Request Header Fields Too Large",
        500 => "Internal Server Error",
        501 => "Not Implemented",
        507 => "Insufficient Storage",
        _ => "Error",
    }
}

fn write_response(stream: &mut TcpStream, response: &Response, head_only: bool) {
    let no_body = response.status == 204
        || response.status == 304
        || (100..200).contains(&response.status);
    let mut out = Vec::with_capacity(256 + if head_only || no_body { 0 } else { response.body.len() });
    out.extend_from_slice(
        format!("HTTP/1.1 {} {}\r\n", response.status, reason(response.status)).as_bytes(),
    );
    let mut has_length = false;
    let mut has_cache = false;
    for (name, value) in &response.headers {
        if name.eq_ignore_ascii_case("content-length") {
            has_length = true;
        }
        if name.eq_ignore_ascii_case("cache-control") {
            has_cache = true;
        }
        out.extend_from_slice(format!("{name}: {value}\r\n").as_bytes());
    }
    if !no_body && !has_length {
        out.extend_from_slice(format!("Content-Length: {}\r\n", response.body.len()).as_bytes());
    }
    if !has_cache {
        out.extend_from_slice(b"Cache-Control: no-store\r\n");
    }
    out.extend_from_slice(b"Connection: close\r\n\r\n");
    if !no_body && !head_only {
        out.extend_from_slice(&response.body);
    }
    let _ = stream.write_all(&out);
    let _ = stream.flush();
}

fn status_for(error: FsError) -> u16 {
    match error {
        FsError::Forbidden => 403,
        FsError::NotFound => 404,
        FsError::Exists => 409,
        FsError::TooLarge => 413,
        FsError::InsufficientStorage => 507,
        FsError::PathTooLong => 414,
        FsError::GeneralFailure => 500,
    }
}

fn fs_error(error: FsError) -> Response {
    error_response(status_for(error))
}

fn path_child(parent: &str, name: &str) -> FsResult<String> {
    guest_child(parent, name).map_err(|_| FsError::PathTooLong)
}

fn percent_encode(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn href(share: &str, guest: &str, directory: bool) -> String {
    let mut out = String::from("/");
    out.push_str(&percent_encode(share));
    if guest == "/" {
        out.push('/');
    } else {
        for part in guest.trim_start_matches('/').split('/') {
            out.push('/');
            out.push_str(&percent_encode(part));
        }
        if directory {
            out.push('/');
        }
    }
    out
}

fn xml_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            c if (c as u32) < 0x20 && !matches!(c, '\t' | '\n' | '\r') => {}
            c if matches!(c as u32, 0xfffe | 0xffff) => {}
            c => out.push(c),
        }
    }
    out
}

fn date_parts(secs: u64) -> (i64, u32, u32, u32, u32, u32, u32) {
    let secs = secs.min(253_402_300_799);
    let days = (secs / 86_400) as i64;
    let rem = (secs % 86_400) as u32;
    let hour = rem / 3600;
    let minute = (rem % 3600) / 60;
    let second = rem % 60;
    let weekday = ((days + 4).rem_euclid(7)) as u32;
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let year = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = (if mp < 10 { mp + 3 } else { mp - 9 }) as u32;
    let year = if month <= 2 { year + 1 } else { year };
    (year, month, day, hour, minute, second, weekday)
}

fn http_date(secs: u64) -> String {
    const DAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let (year, month, day, hour, minute, second, weekday) = date_parts(secs);
    format!(
        "{}, {:02} {} {:04} {:02}:{:02}:{:02} GMT",
        DAYS[weekday as usize], day, MONTHS[month as usize - 1], year, hour, minute, second
    )
}

fn iso_date(secs: u64) -> String {
    let (year, month, day, hour, minute, second, _) = date_parts(secs);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
}

fn etag(meta: &Meta) -> String {
    if meta.directory {
        format!("\"{:x}\"", meta.modified)
    } else {
        format!("\"{:x}-{:x}\"", meta.size, meta.modified)
    }
}

fn display_name(share: &str, guest: &str) -> String {
    if guest == "/" {
        share.to_owned()
    } else {
        guest.rsplit('/').next().unwrap_or(guest).to_owned()
    }
}

// ---------------------------------------------------------------------------
// WebDAV methods
// ---------------------------------------------------------------------------

fn dispatch(conn: &mut Conn, path: &PathInfo) -> Response {
    match conn.head.method.as_str() {
        "OPTIONS" => options_response(),
        "PROPFIND" => propfind(conn, path),
        "GET" => get(conn, path, false),
        "HEAD" => get(conn, path, true),
        "PUT" => put(conn, path),
        "DELETE" => delete(conn, path),
        "MKCOL" => mkcol(conn, path),
        "MOVE" => move_copy(conn, path, true),
        "COPY" => move_copy(conn, path, false),
        "PROPPATCH" => proppatch(conn, path),
        _ => method_not_allowed(),
    }
}

fn base_file_headers(len: u64, etag: &str, modified: &str) -> Vec<(String, String)> {
    vec![
        (
            "Content-Type".to_owned(),
            "application/octet-stream".to_owned(),
        ),
        ("Content-Length".to_owned(), len.to_string()),
        ("ETag".to_owned(), etag.to_owned()),
        ("Last-Modified".to_owned(), modified.to_owned()),
    ]
}

fn get(conn: &mut Conn, path: &PathInfo, head: bool) -> Response {
    let meta = match conn.stat(&path.guest) {
        Ok(meta) => meta,
        Err(error) => return fs_error(error),
    };
    if meta.directory {
        return method_not_allowed();
    }
    let tag = etag(&meta);
    let modified = http_date(meta.modified);
    if head {
        return Response {
            status: 200,
            headers: base_file_headers(meta.size, &tag, &modified),
            body: Vec::new(),
        };
    }
    let data = match conn.read_file(&path.guest) {
        Ok(data) => data,
        Err(error) => return fs_error(error),
    };
    Response {
        status: 200,
        headers: base_file_headers(data.len() as u64, &tag, &modified),
        body: data,
    }
}

fn put(conn: &mut Conn, path: &PathInfo) -> Response {
    if path.guest == "/" {
        return method_not_allowed();
    }
    if conn.head.has("content-range") {
        return error_response(400);
    }
    // Consume the body before any guest call: a client that half-closes while
    // sending a short body must get 400 rather than a canceled transfer.
    let mut file = match tempfile::tempfile() {
        Ok(file) => file,
        Err(_) => return error_response(500),
    };
    if let Err(response) = conn.stream_body_to(&mut file) {
        return response;
    }
    if file.flush().is_err() {
        return error_response(500);
    }
    let existed = match conn.stat(&path.guest) {
        Ok(meta) => {
            if meta.directory {
                return method_not_allowed();
            }
            true
        }
        Err(FsError::NotFound) => false,
        Err(error) => return fs_error(error),
    };
    match conn.upload(path.guest.clone(), file, true) {
        Ok(()) => created_or_updated(existed),
        Err(error) => fs_error(error),
    }
}

fn delete_tree(conn: &Conn, guest: &str, directory: bool) -> FsResult<()> {
    if directory {
        let entries = conn.list(guest)?;
        for entry in entries {
            let child = path_child(guest, &entry.name)?;
            delete_tree(conn, &child, entry.directory)?;
        }
        conn.change(Request::Delete(guest.to_owned(), true))
    } else {
        conn.change(Request::Delete(guest.to_owned(), false))
    }
}

fn delete(conn: &mut Conn, path: &PathInfo) -> Response {
    let meta = match conn.stat(&path.guest) {
        Ok(meta) => meta,
        Err(error) => return fs_error(error),
    };
    match delete_tree(conn, &path.guest, meta.directory) {
        Ok(()) => Response {
            status: 204,
            headers: Vec::new(),
            body: Vec::new(),
        },
        Err(error) => fs_error(error),
    }
}

fn mkcol(conn: &mut Conn, path: &PathInfo) -> Response {
    if path.guest == "/" {
        return method_not_allowed();
    }
    let declared_body = conn
        .head
        .header_values("content-length")
        .any(|value| value.trim().parse::<u64>().unwrap_or(0) > 0);
    if declared_body {
        return error_response(415);
    }
    if matches!(&conn.body, BodyState::Chunked { .. }) {
        match conn.read_body_limited(64 * 1024) {
            Ok(body) if body.is_empty() => {}
            Ok(_) => return error_response(415),
            Err(response) => return response,
        }
    }
    match conn.stat(&path.guest) {
        Ok(_) => return method_not_allowed(),
        Err(FsError::NotFound) => {}
        Err(error) => return fs_error(error),
    }
    match conn.change(Request::CreateDir(path.guest.clone())) {
        Ok(()) => created_or_updated(false),
        Err(FsError::Exists) => method_not_allowed(),
        Err(error) => fs_error(error),
    }
}

fn copy_dir(conn: &Conn, from: &str, to: &str, recurse: bool) -> FsResult<()> {
    conn.change(Request::CreateDir(to.to_owned()))?;
    if !recurse {
        return Ok(());
    }
    let entries = conn.list(from)?;
    for entry in entries {
        let source = path_child(from, &entry.name)?;
        let target = path_child(to, &entry.name)?;
        if entry.directory {
            copy_dir(conn, &source, &target, true)?;
        } else {
            let data = conn.read_file(&source)?;
            conn.change(Request::Import(target, Arc::from(data)))?;
        }
    }
    Ok(())
}

fn move_copy(conn: &mut Conn, source: &PathInfo, is_move: bool) -> Response {
    // Destination checks must precede any guest request.
    let Some(destination) = conn.head.header("destination") else {
        return error_response(400);
    };
    let destination = match destination_path(destination, &conn.ctx.host) {
        Ok(path) => path,
        Err(()) => return error_response(403),
    };
    let target = match parse_path(destination, &conn.ctx.share) {
        Ok(target) => target,
        Err(_) => return error_response(403),
    };
    if !disjoint(&source.guest, &target.guest) {
        return error_response(403);
    }
    let overwrite = match conn.head.header("overwrite").map(str::trim) {
        None => true,
        Some(value) if value.eq_ignore_ascii_case("T") => true,
        Some(value) if value.eq_ignore_ascii_case("F") => false,
        Some(_) => return error_response(400),
    };
    let depth_zero = match conn.head.header("depth").map(str::trim) {
        None => false,
        Some(value) if value.eq_ignore_ascii_case("0") => true,
        Some(value) if value.eq_ignore_ascii_case("infinity") || value == "1" => false,
        Some(_) => return error_response(400),
    };
    let source_meta = match conn.stat(&source.guest) {
        Ok(meta) => meta,
        Err(error) => return fs_error(error),
    };
    let target_meta = match conn.stat(&target.guest) {
        Ok(meta) => Some(meta),
        Err(FsError::NotFound) => None,
        Err(error) => return fs_error(error),
    };
    if target_meta.is_some() && !overwrite {
        return error_response(412);
    }
    let existed = target_meta.is_some();
    if let Some(meta) = target_meta {
        if let Err(error) = delete_tree(conn, &target.guest, meta.directory) {
            return fs_error(error);
        }
    }
    let result = if is_move {
        conn.change(Request::Move {
            from: source.guest.clone(),
            to: target.guest.clone(),
            replace: overwrite,
        })
    } else if source_meta.directory {
        copy_dir(conn, &source.guest, &target.guest, !depth_zero)
    } else {
        match conn.read_file(&source.guest) {
            Ok(data) => conn.change(Request::Import(target.guest.clone(), Arc::from(data))),
            Err(error) => Err(error),
        }
    };
    match result {
        Ok(()) => created_or_updated(existed),
        Err(error) => fs_error(error),
    }
}

fn proppatch(conn: &mut Conn, path: &PathInfo) -> Response {
    // Attribute writes are not persisted; acknowledge with an empty success
    // propstat, which keeps Windows Explorer's copy dialogs happy.
    if let Err(response) = conn.read_body_limited(MAX_XML_BODY) {
        return response;
    }
    let meta = match conn.stat(&path.guest) {
        Ok(meta) => meta,
        Err(error) => return fs_error(error),
    };
    let href = href(&conn.ctx.share, &path.guest, meta.directory);
    let mut xml = String::from(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\
         <D:multistatus xmlns:D=\"DAV:\" xmlns:Z=\"urn:schemas-microsoft-com:\">\
         <D:response><D:href>",
    );
    xml.push_str(&xml_escape(&href));
    xml.push_str("</D:href><D:propstat><D:prop/><D:status>HTTP/1.1 200 OK</D:status></D:propstat></D:response></D:multistatus>");
    xml_response(207, xml)
}

// ---------------------------------------------------------------------------
// PROPFIND / XML helpers
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
struct PropName {
    ns: String,
    local: String,
}

fn standard_props(ms: bool) -> Vec<PropName> {
    let mut props: Vec<PropName> = [
        "creationdate",
        "displayname",
        "getcontentlength",
        "getcontenttype",
        "getetag",
        "getlastmodified",
        "resourcetype",
    ]
    .iter()
    .map(|local| PropName {
        ns: DAV_NS.to_owned(),
        local: (*local).to_owned(),
    })
    .collect();
    if ms {
        props.extend(
            [
                "Win32CreationTime",
                "Win32FileAttributes",
                "Win32LastAccessTime",
                "Win32LastModifiedTime",
            ]
            .iter()
            .map(|local| PropName {
                ns: MS_NS.to_owned(),
                local: (*local).to_owned(),
            }),
        );
    }
    props
}

fn wrap_prop(key: &PropName, inner: Option<&str>) -> String {
    let prefix = if key.ns == DAV_NS || key.ns.is_empty() {
        Some("D")
    } else if key.ns == MS_NS {
        Some("Z")
    } else {
        None
    };
    let local = &key.local;
    match prefix {
        Some(prefix) => match inner {
            Some(value) if !value.is_empty() => {
                format!("<{prefix}:{local}>{value}</{prefix}:{local}>")
            }
            _ => format!("<{prefix}:{local}/>"),
        },
        None => {
            let ns = xml_escape(&key.ns);
            match inner {
                Some(value) if !value.is_empty() => {
                    format!("<{local} xmlns=\"{ns}\">{value}</{local}>")
                }
                _ => format!("<{local} xmlns=\"{ns}\"/>"),
            }
        }
    }
}

fn prop_value(display: &str, meta: &Meta, key: &PropName) -> Option<String> {
    if key.ns == DAV_NS || key.ns.is_empty() {
        Some(match key.local.as_str() {
            "creationdate" => xml_escape(&iso_date(meta.modified)),
            "displayname" => xml_escape(display),
            "getcontentlength" => meta.size.to_string(),
            "getcontenttype" => {
                if meta.directory {
                    "httpd/unix-directory".to_owned()
                } else {
                    "application/octet-stream".to_owned()
                }
            }
            "getetag" => xml_escape(&etag(meta)),
            "getlastmodified" => http_date(meta.modified),
            "resourcetype" => {
                if meta.directory {
                    "<D:collection/>".to_owned()
                } else {
                    String::new()
                }
            }
            _ => return None,
        })
    } else if key.ns == MS_NS {
        let value = match key.local.as_str() {
            "Win32CreationTime" | "Win32LastAccessTime" | "Win32LastModifiedTime" => {
                http_date(meta.modified)
            }
            "Win32FileAttributes" => {
                if meta.directory {
                    "00000010".to_owned()
                } else {
                    "00000020".to_owned()
                }
            }
            _ => return None,
        };
        Some(value)
    } else {
        None
    }
}

fn append_prop_response(
    out: &mut String,
    href: &str,
    ok: &[(PropName, Option<String>)],
    missing: &[PropName],
) {
    out.push_str("<D:response><D:href>");
    out.push_str(&xml_escape(href));
    out.push_str("</D:href>");
    if !ok.is_empty() {
        out.push_str("<D:propstat><D:prop>");
        for (key, value) in ok {
            out.push_str(&wrap_prop(key, value.as_deref()));
        }
        out.push_str("</D:prop><D:status>HTTP/1.1 200 OK</D:status></D:propstat>");
    }
    if !missing.is_empty() {
        out.push_str("<D:propstat><D:prop>");
        for key in missing {
            out.push_str(&wrap_prop(key, None));
        }
        out.push_str("</D:prop><D:status>HTTP/1.1 404 Not Found</D:status></D:propstat>");
    }
    out.push_str("</D:response>");
}

fn append_resource(
    conn: &Conn,
    out: &mut String,
    guest: &str,
    display: &str,
    meta: &Meta,
    ms_ua: bool,
) {
    let href = href(&conn.ctx.share, guest, meta.directory);
    let mut ok = Vec::new();
    let mut missing = Vec::new();
    for key in standard_props(ms_ua) {
        match prop_value(display, meta, &key) {
            Some(value) => ok.push((key, Some(value))),
            None => missing.push(key),
        }
    }
    append_prop_response(out, &href, &ok, &missing);
}

fn propfind(conn: &mut Conn, path: &PathInfo) -> Response {
    let depth = match conn.head.header("depth").map(str::trim) {
        None => 1,
        Some(value) if value == "0" => 0,
        Some(value) if value == "1" || value.eq_ignore_ascii_case("infinity") => 1,
        Some(_) => return error_response(400),
    };
    // Request bodies are ignored: returning every known property is always
    // protocol-legal, even when the client asked for a subset.
    if let Err(response) = conn.read_body_limited(MAX_XML_BODY) {
        return response;
    }
    let meta = match conn.stat(&path.guest) {
        Ok(meta) => meta,
        Err(error) => return fs_error(error),
    };
    let ms_ua = conn
        .head
        .header("user-agent")
        .is_some_and(|ua| ua.contains("Microsoft") || ua.contains("MiniRedir"));
    let mut xml = String::from(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?><D:multistatus xmlns:D=\"DAV:\" xmlns:Z=\"urn:schemas-microsoft-com:\">",
    );
    let display = display_name(&conn.ctx.share, &path.guest);
    append_resource(conn, &mut xml, &path.guest, &display, &meta, ms_ua);
    if meta.directory && depth > 0 {
        if let Ok(entries) = conn.list(&path.guest) {
            for entry in entries {
                let Ok(child) = guest_child(&path.guest, &entry.name) else {
                    continue;
                };
                let Ok(child_meta) = conn.stat(&child) else {
                    continue;
                };
                append_resource(conn, &mut xml, &child, &entry.name, &child_meta, ms_ua);
            }
        }
    }
    xml.push_str("</D:multistatus>");
    xml_response(207, xml)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{BTreeMap, BTreeSet};
    use std::sync::Mutex;
    use std::time::Instant;

    struct Res {
        status: u16,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
    }

    impl Res {
        fn header(&self, name: &str) -> Option<&str> {
            self.headers
                .iter()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.as_str())
        }

        fn text(&self) -> String {
            String::from_utf8_lossy(&self.body).into_owned()
        }
    }

    fn parse_response(buf: &[u8]) -> Res {
        let mut offset = 0;
        loop {
            let slice = &buf[offset..];
            let end = slice
                .windows(4)
                .position(|window| window == b"\r\n\r\n")
                .expect("response head");
            let head = std::str::from_utf8(&slice[..end]).expect("ascii head");
            let mut lines = head.split("\r\n");
            let status_line = lines.next().unwrap();
            let status: u16 = status_line
                .split_whitespace()
                .nth(1)
                .unwrap()
                .parse()
                .unwrap();
            let mut headers = Vec::new();
            for line in lines {
                let (name, value) = line.split_once(':').expect("header");
                headers.push((name.trim().to_ascii_lowercase(), value.trim().to_owned()));
            }
            let body = &slice[end + 4..];
            if status == 100 {
                offset += end + 4;
                continue;
            }
            return Res {
                status,
                headers,
                body: body.to_vec(),
            };
        }
    }

    fn send_raw(port: u16, raw: &[u8]) -> Res {
        let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        stream
            .set_write_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        stream.write_all(raw).unwrap();
        let mut buf = Vec::new();
        let mut chunk = [0u8; 8192];
        loop {
            match stream.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => buf.extend_from_slice(&chunk[..n]),
                Err(e) if e.kind() == io::ErrorKind::ConnectionReset && !buf.is_empty() => break,
                Err(e) => panic!("read response failed: {e}"),
            }
        }
        parse_response(&buf)
    }

    fn status(server: &Server, method: &str, path: &str, extra: &str) -> u16 {
        let raw = format!(
            "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n{extra}Connection: close\r\n\r\n",
            server.port
        );
        send_raw(server.port, raw.as_bytes()).status
    }

    #[derive(Default)]
    struct MockState {
        files: BTreeMap<String, Vec<u8>>,
        dirs: BTreeSet<String>,
        modified: u64,
    }

    #[derive(Clone)]
    struct Mock {
        inner: Arc<Mutex<MockState>>,
    }

    impl Mock {
        fn new() -> Self {
            let mock = Self {
                inner: Arc::new(Mutex::new(MockState::default())),
            };
            mock.dir("/");
            mock
        }

        fn dir(&self, path: &str) {
            self.inner
                .lock()
                .unwrap()
                .dirs
                .insert(path.to_owned());
        }

        fn file(&self, path: &str, data: &[u8]) {
            self.inner
                .lock()
                .unwrap()
                .files
                .insert(path.to_owned(), data.to_vec());
        }

        fn set_modified(&self, secs: u64) {
            self.inner.lock().unwrap().modified = secs;
        }

        fn exists(&self, path: &str) -> bool {
            let state = self.inner.lock().unwrap();
            state.dirs.contains(path) || state.files.contains_key(path)
        }

        fn is_dir(&self, path: &str) -> bool {
            self.inner.lock().unwrap().dirs.contains(path)
        }

        fn read(&self, path: &str) -> Option<Vec<u8>> {
            self.inner.lock().unwrap().files.get(path).cloned()
        }

        fn handle(&self, request: Request) -> Result<n67_core::engine::files::Reply, String> {
            use n67_core::engine::files::{Reply as CoreReply, Request as CoreRequest};
            let mut state = self.inner.lock().unwrap();
            match request {
                CoreRequest::Stat { path, .. } => {
                    if state.dirs.contains(&path) {
                        Ok(CoreReply::Metadata {
                            directory: true,
                            link: false,
                            size: 0,
                            modified: state.modified,
                        })
                    } else if let Some(data) = state.files.get(&path) {
                        Ok(CoreReply::Metadata {
                            directory: false,
                            link: false,
                            size: data.len() as u64,
                            modified: state.modified,
                        })
                    } else {
                        Ok(CoreReply::Missing)
                    }
                }
                CoreRequest::List(path) => Ok(CoreReply::Entries(mock_entries(&state, &path)?)),
                CoreRequest::Read(path) => match state.files.get(&path) {
                    Some(data) => Ok(CoreReply::Data(data.clone())),
                    None => Err("手环打开失败：路径不存在（errno 2）".into()),
                },
                CoreRequest::CreateDir(path) => {
                    if state.dirs.contains(&path) || state.files.contains_key(&path) {
                        return Err("已存在同名文件或目录，请换个名称".into());
                    }
                    state.dirs.insert(path);
                    Ok(CoreReply::Changed)
                }
                CoreRequest::Import(path, data) => {
                    if state.dirs.contains(&path) || state.files.contains_key(&path) {
                        return Err("已存在同名文件或目录，请换个名称".into());
                    }
                    state.files.insert(path, data.to_vec());
                    Ok(CoreReply::Changed)
                }
                CoreRequest::Upload {
                    path,
                    source,
                    replace,
                } => {
                    if state.dirs.contains(&path) {
                        return Err("目标是目录，请在目录内导入文件".into());
                    }
                    if state.files.contains_key(&path) && !replace {
                        return Err("目标已存在（errno 17）".into());
                    }
                    state.files.insert(path, vec![0u8; source.size() as usize]);
                    Ok(CoreReply::Changed)
                }
                CoreRequest::Move { from, to, replace } => {
                    if !state.dirs.contains(&from) && !state.files.contains_key(&from) {
                        return Err("手环路径不存在（errno 2）".into());
                    }
                    if state.dirs.contains(&to) || state.files.contains_key(&to) {
                        if !replace {
                            return Err("目标已存在（errno 17）".into());
                        }
                        mock_remove_tree(&mut state, &to);
                    }
                    mock_move_tree(&mut state, &from, &to);
                    Ok(CoreReply::Changed)
                }
                CoreRequest::Delete(path, directory) => {
                    if directory {
                        if !state.dirs.contains(&path) {
                            return Err("手环路径不存在（errno 2）".into());
                        }
                        let prefix = format!("{path}/");
                        if state.files.keys().any(|key| key.starts_with(&prefix))
                            || state
                                .dirs
                                .iter()
                                .any(|key| key != &path && key.starts_with(&prefix))
                        {
                            return Err("目录非空（errno 39）".into());
                        }
                        state.dirs.remove(&path);
                    } else if state.files.remove(&path).is_none() {
                        return Err("手环路径不存在（errno 2）".into());
                    }
                    Ok(CoreReply::Changed)
                }
                CoreRequest::Rename(_, _) | CoreRequest::ReplaceByRename(_, _) => {
                    Err("unexpected request".into())
                }
            }
        }
    }

    fn mock_entries(state: &MockState, path: &str) -> Result<Vec<Entry>, String> {
        if !state.dirs.contains(path) {
            return Err("手环打开失败：路径不存在（errno 2）".into());
        }
        let prefix = if path == "/" {
            "/".to_owned()
        } else {
            format!("{path}/")
        };
        let mut entries = Vec::new();
        for dir in &state.dirs {
            if dir != path && dir.starts_with(&prefix) {
                let rest = &dir[prefix.len()..];
                if !rest.contains('/') {
                    entries.push(Entry {
                        name: rest.to_owned(),
                        directory: true,
                    });
                }
            }
        }
        for file in state.files.keys() {
            if file.starts_with(&prefix) {
                let rest = &file[prefix.len()..];
                if !rest.contains('/') {
                    entries.push(Entry {
                        name: rest.to_owned(),
                        directory: false,
                    });
                }
            }
        }
        Ok(entries)
    }

    fn mock_remove_tree(state: &mut MockState, path: &str) {
        let prefix = format!("{path}/");
        state.files.remove(path);
        state.dirs.remove(path);
        state.files.retain(|key, _| !key.starts_with(&prefix));
        state.dirs.retain(|key| !key.starts_with(&prefix));
    }

    fn mock_move_tree(state: &mut MockState, from: &str, to: &str) {
        let prefix = format!("{from}/");
        if let Some(data) = state.files.remove(from) {
            state.files.insert(to.to_owned(), data);
        }
        if state.dirs.remove(from) {
            state.dirs.insert(to.to_owned());
        }
        let keys: Vec<String> = state
            .files
            .keys()
            .filter(|key| key.starts_with(&prefix))
            .cloned()
            .collect();
        for key in keys {
            if let Some(data) = state.files.remove(&key) {
                state
                    .files
                    .insert(format!("{to}/{}", &key[prefix.len()..]), data);
            }
        }
        let dirs: Vec<String> = state
            .dirs
            .iter()
            .filter(|key| key.starts_with(&prefix))
            .cloned()
            .collect();
        for key in dirs {
            state.dirs.remove(&key);
            state
                .dirs
                .insert(format!("{to}/{}", &key[prefix.len()..]));
        }
    }

    struct TestServer {
        server: Option<Server>,
        mock: Mock,
        mock_thread: Option<thread::JoinHandle<()>>,
    }

    impl TestServer {
        fn start() -> Self {
            let mut server = Server::start().unwrap();
            let mock = Mock::new();
            let dummy = mpsc::sync_channel::<Call>(1).1;
            let requests = std::mem::replace(&mut server.requests, dummy);
            let mock_thread = {
                let mock = mock.clone();
                thread::spawn(move || {
                    while let Ok((request, reply)) = requests.recv() {
                        let _ = reply.send(mock.handle(request));
                    }
                })
            };
            Self {
                server: Some(server),
                mock,
                mock_thread: Some(mock_thread),
            }
        }

        fn server(&self) -> &Server {
            self.server.as_ref().unwrap()
        }

        fn port(&self) -> u16 {
            self.server().port
        }

        fn share(&self) -> &str {
            &self.server().share
        }

        fn root(&self, sub: &str) -> String {
            format!("/{}/{}", self.share(), sub)
        }

        fn call(&self, method: &str, path: &str, extra: &str, body: &[u8]) -> Res {
            let port = self.port();
            let mut raw = format!("{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n{extra}");
            let lower = extra.to_ascii_lowercase();
            if !lower.contains("content-length") && !lower.contains("transfer-encoding") {
                raw.push_str(&format!("Content-Length: {}\r\n", body.len()));
            }
            raw.push_str("Connection: close\r\n\r\n");
            let mut bytes = raw.into_bytes();
            bytes.extend_from_slice(body);
            send_raw(port, &bytes)
        }
    }

    impl Drop for TestServer {
        fn drop(&mut self) {
            self.server.take();
            if let Some(handle) = self.mock_thread.take() {
                let _ = handle.join();
            }
        }
    }

    #[test]
    fn only_the_current_share_can_reach_the_guest() {
        let first = Server::start().unwrap();
        let second = Server::start().unwrap();
        let root = format!("/{}/", first.share);
        let other = format!("/{}/", second.share);
        assert_eq!(status(&first, "OPTIONS", "/", ""), 200);
        assert_eq!(status(&first, "PROPFIND", &other, ""), 404);
        assert_eq!(status(&first, "DELETE", &root, ""), 404);
        assert_eq!(status(&first, "GET", &root, "Origin: null\r\n"), 403);
        let file = format!("{root}data/file");
        for target in [
            other,
            root.clone(),
            format!("{root}%64ata/"),
            format!("{file}/child"),
            format!("http://localhost/{}/other", first.share),
        ] {
            let destination = format!("Destination: {target}\r\n");
            for method in ["MOVE", "COPY"] {
                assert_eq!(status(&first, method, &file, &destination), 403);
            }
        }
        assert!(first.requests.try_recv().is_err());
    }

    #[test]
    fn sibling_names_and_encoded_guest_paths_are_distinct() {
        let path = |s: &str| parse_path(s, "share").unwrap();
        let from = path("/share/data/%E6%96%87/");
        assert_eq!(from.guest, "/data/文");
        assert!(!disjoint(
            &from.guest,
            &path("/share/data/%E6%96%87").guest
        ));
        assert!(disjoint(
            &from.guest,
            &path("/share/data/%E6%96%872").guest
        ));
        assert!(disjoint(
            &from.guest,
            &path("/share/other/%E6%96%87").guest
        ));
    }

    #[test]
    fn host_origin_and_fetch_site_are_enforced() {
        let ts = TestServer::start();
        let port = ts.port();
        ts.mock.dir("/data");
        ts.mock.file("/data/a.txt", b"x");
        let path = ts.root("data/a.txt");
        for raw in [
            format!("GET {path} HTTP/1.1\r\nHost: localhost:{port}\r\nConnection: close\r\n\r\n"),
            format!("GET {path} HTTP/1.1\r\nConnection: close\r\n\r\n"),
            format!(
                "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
            ),
            format!(
                "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nSec-Fetch-Site: same-origin\r\nConnection: close\r\n\r\n"
            ),
            format!(
                "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: http://127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
            ),
        ] {
            assert_eq!(send_raw(port, raw.as_bytes()).status, 403, "{raw}");
        }
    }

    #[test]
    fn malformed_and_escaping_paths_are_rejected() {
        let ts = TestServer::start();
        let port = ts.port();
        let share = ts.share().to_owned();
        let cases = [
            (format!("/{share}/%zz"), 400),
            (format!("/{share}/%FF"), 400),
            (format!("/{share}/%2e%2e/other"), 404),
            (format!("/../{share}/a"), 400),
            (format!("/{share}/a%2Fb"), 400),
            (format!("/{share}/a%00b"), 400),
            (format!("/{share}/a\\b"), 400),
            (format!("/Band-deadbeef/x"), 404),
            ("/".to_owned(), 404),
        ];
        for (path, expected) in cases {
            let raw = format!(
                "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
            );
            assert_eq!(send_raw(port, raw.as_bytes()).status, expected, "{path}");
        }
    }

    #[test]
    fn malformed_requests_and_header_limits() {
        let ts = TestServer::start();
        let port = ts.port();
        assert_eq!(send_raw(port, b"BROKEN\r\n\r\n").status, 400);
        let bad_version = format!("GET / HTTP/9.9\r\nHost: 127.0.0.1:{port}\r\n\r\n");
        assert_eq!(send_raw(port, bad_version.as_bytes()).status, 400);
        let big_header = format!(
            "GET / HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nX-Pad: {}\r\n\r\n",
            "a".repeat(40 * 1024)
        );
        assert_eq!(send_raw(port, big_header.as_bytes()).status, 431);
        let bad_cl = format!(
            "PUT {} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Length: nope\r\nConnection: close\r\n\r\n",
            ts.root("x")
        );
        assert_eq!(send_raw(port, bad_cl.as_bytes()).status, 400);
        let both = format!(
            "PUT {} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Length: 3\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
            ts.root("x")
        );
        assert_eq!(send_raw(port, both.as_bytes()).status, 400);
        let long_target = format!("/{}/{}", ts.share(), "a".repeat(9000));
        let raw = format!("GET {long_target} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n");
        assert_eq!(send_raw(port, raw.as_bytes()).status, 414);
    }

    #[test]
    fn options_advertises_dav_and_headers() {
        let ts = TestServer::start();
        let res = ts.call("OPTIONS", "/", "", b"");
        assert_eq!(res.status, 200);
        assert_eq!(res.header("dav"), Some("1"));
        assert_eq!(res.header("ms-author-via"), Some("DAV"));
        assert_eq!(res.header("allow"), Some(ALLOW_METHODS));
        assert_eq!(res.header("cache-control"), Some("no-store"));
        let res = ts.call("OPTIONS", &ts.root(""), "", b"");
        assert_eq!(res.status, 200);
        assert_eq!(res.header("dav"), Some("1"));
        let res = ts.call("OPTIONS", &ts.root("data"), "", b"");
        assert_eq!(res.status, 200);
        let res = ts.call("REPORT", &ts.root("data"), "", b"");
        assert_eq!(res.status, 405);
        let res = ts.call("DELETE", "/", "", b"");
        assert_eq!(res.status, 404);
    }

    #[test]
    fn propfind_lists_directories_and_encodes_hrefs() {
        let ts = TestServer::start();
        let mock = &ts.mock;
        mock.set_modified(784_111_777);
        mock.dir("/data");
        mock.file("/data/a&b 文<c>.txt", b"hello");
        mock.file("/data/plain.txt", b"plain");
        let res = ts.call("PROPFIND", &ts.root("data/"), "Depth: 1\r\n", b"");
        assert_eq!(res.status, 207);
        assert_eq!(
            res.header("content-type"),
            Some("application/xml; charset=utf-8")
        );
        assert_eq!(res.header("cache-control"), Some("no-store"));
        let text = res.text();
        assert_eq!(text.matches("<D:response>").count(), 3, "{text}");
        let root_href = format!("/{}/data/", ts.share());
        assert!(
            text.contains(&format!("<D:href>{root_href}</D:href>")),
            "{text}"
        );
        assert!(text.contains("<D:displayname>data</D:displayname>"), "{text}");
        assert!(
            text.contains("<D:resourcetype><D:collection/></D:resourcetype>"),
            "{text}"
        );
        let encoded_href = format!("/{}/data/a%26b%20%E6%96%87%3Cc%3E.txt", ts.share());
        assert!(
            text.contains(&format!("<D:href>{encoded_href}</D:href>")),
            "{text}"
        );
        assert!(
            text.contains("<D:displayname>a&amp;b 文&lt;c&gt;.txt</D:displayname>"),
            "{text}"
        );
        assert!(
            text.contains("<D:getlastmodified>Sun, 06 Nov 1994 08:49:37 GMT</D:getlastmodified>"),
            "{text}"
        );
        assert!(
            text.contains("<D:creationdate>1994-11-06T08:49:37Z</D:creationdate>"),
            "{text}"
        );
        assert!(
            text.contains("<D:getcontentlength>5</D:getcontentlength>"),
            "{text}"
        );
        let expected_etag = xml_escape(&etag(&Meta {
            directory: false,
            size: 5,
            modified: 784_111_777,
        }));
        assert!(
            text.contains(&format!("<D:getetag>{expected_etag}</D:getetag>")),
            "{text}"
        );

        let res = ts.call("PROPFIND", &ts.root("data/"), "Depth: 0\r\n", b"");
        assert_eq!(res.status, 207);
        assert_eq!(res.text().matches("<D:response>").count(), 1);

        let res = ts.call("PROPFIND", &ts.root(""), "Depth: 1\r\n", b"");
        assert_eq!(res.status, 207);
        let text = res.text();
        assert!(
            text.contains(&format!("<D:href>/{}/</D:href>", ts.share())),
            "{text}"
        );
        assert!(
            text.contains(&format!("<D:href>/{}/data/</D:href>", ts.share())),
            "{text}"
        );

        let res = ts.call("PROPFIND", &ts.root("missing"), "Depth: 0\r\n", b"");
        assert_eq!(res.status, 404);
    }

    #[test]
    fn propfind_ignores_body_and_returns_full_properties() {
        let ts = TestServer::start();
        ts.mock.file("/file.txt", b"abc");
        let body = br#"<D:propfind xmlns:D=\"DAV://"><D:prop><D:getetag/></D:prop></D:propfind>"#;
        let res = ts.call("PROPFIND", &ts.root("file.txt"), "Depth: 0\r\n", body);
        assert_eq!(res.status, 207);
        let text = res.text();
        assert!(
            text.contains("<D:getetag>&quot;3-0&quot;</D:getetag>"),
            "{text}"
        );
        assert!(text.contains("<D:displayname>file.txt</D:displayname>"), "{text}");

        let res = ts.call("PROPFIND", &ts.root("file.txt"), "Depth: 0\r\n", b"<broken");
        assert_eq!(res.status, 207);

        let res = ts.call(
            "PROPFIND",
            &ts.root("file.txt"),
            "Depth: 0\r\nUser-Agent: Microsoft-WebDAV-MiniRedir/10.0.19045\r\n",
            b"",
        );
        assert_eq!(res.status, 207);
        assert!(res.text().contains("<Z:Win32FileAttributes>00000020</Z:Win32FileAttributes>"));
    }

    #[test]
    fn put_creates_and_overwrites() {
        let ts = TestServer::start();
        ts.mock.dir("/upload");
        let path = ts.root("upload/fresh.txt");
        let res = ts.call("PUT", &path, "", b"hello");
        assert_eq!(res.status, 201);
        assert_eq!(ts.mock.read("/upload/fresh.txt").unwrap().len(), 5);
        let res = ts.call("PUT", &path, "", b"replaced-content");
        assert_eq!(res.status, 204);
        assert_eq!(ts.mock.read("/upload/fresh.txt").unwrap().len(), 16);
        let res = ts.call("PUT", &ts.root("upload"), "", b"x");
        assert_eq!(res.status, 405);
    }

    #[test]
    fn put_expect_continue_and_chunked_body() {
        let ts = TestServer::start();
        let port = ts.port();
        let path = ts.root("expect.txt");
        let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let head = format!(
            "PUT {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Length: 5\r\nExpect: 100-continue\r\nConnection: close\r\n\r\n"
        );
        stream.write_all(head.as_bytes()).unwrap();
        let mut buf = Vec::new();
        let mut byte = [0u8; 1];
        while !buf.ends_with(b"\r\n\r\n") {
            let n = stream.read(&mut byte).unwrap();
            assert!(n > 0);
            buf.extend_from_slice(&byte[..n]);
        }
        assert!(
            String::from_utf8_lossy(&buf).starts_with("HTTP/1.1 100 Continue\r\n\r\n"),
            "{:?}",
            String::from_utf8_lossy(&buf)
        );
        stream.write_all(b"hello").unwrap();
        let mut rest = Vec::new();
        stream.read_to_end(&mut rest).unwrap();
        let res = parse_response(&rest);
        assert_eq!(res.status, 201);
        assert_eq!(ts.mock.read("/expect.txt").unwrap().len(), 5);

        let res = ts.call(
            "PUT",
            &ts.root("chunked.bin"),
            "Transfer-Encoding: chunked\r\n",
            b"5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n",
        );
        assert_eq!(res.status, 201);
        assert_eq!(ts.mock.read("/chunked.bin").unwrap().len(), 11);

        let res = ts.call(
            "PUT",
            &ts.root("range.txt"),
            "Content-Range: bytes 0-4/5\r\n",
            b"hello",
        );
        assert_eq!(res.status, 400);
        assert!(!ts.mock.exists("/range.txt"));

        let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let head = format!(
            "PUT {} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Length: 10\r\nConnection: close\r\n\r\nhello",
            ts.root("short.txt")
        );
        stream.write_all(head.as_bytes()).unwrap();
        stream.shutdown(std::net::Shutdown::Write).unwrap();
        let mut buf = Vec::new();
        stream.read_to_end(&mut buf).unwrap();
        assert_eq!(
            parse_response(&buf).status,
            400,
            "{:?}",
            String::from_utf8_lossy(&buf)
        );
        assert!(!ts.mock.exists("/short.txt"));

        let res = ts.call(
            "PUT",
            &ts.root("badchunk.txt"),
            "Transfer-Encoding: chunked\r\n",
            b"zz\r\nhello\r\n0\r\n\r\n",
        );
        assert_eq!(res.status, 400);
        assert!(!ts.mock.exists("/badchunk.txt"));
    }

    #[test]
    fn get_and_head() {
        let ts = TestServer::start();
        let port = ts.port();
        ts.mock.dir("/data");
        ts.mock.file("/data/a.txt", b"hello world");
        let path = ts.root("data/a.txt");
        let res = ts.call("GET", &path, "", b"");
        assert_eq!(res.status, 200);
        assert_eq!(res.body, b"hello world");
        assert_eq!(res.header("content-length"), Some("11"));
        assert_eq!(res.header("content-type"), Some("application/octet-stream"));
        assert_eq!(res.header("cache-control"), Some("no-store"));
        assert!(res.header("etag").is_some());

        let res = ts.call("HEAD", &path, "", b"");
        assert_eq!(res.status, 200);
        assert!(res.body.is_empty());
        assert_eq!(res.header("content-length"), Some("11"));

        assert_eq!(ts.call("GET", &ts.root("data/"), "", b"").status, 405);
        assert_eq!(ts.call("GET", &ts.root("data/missing.txt"), "", b"").status, 404);

        let raw = format!(
            "GET http://127.0.0.1:{port}{path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
        );
        let res = send_raw(port, raw.as_bytes());
        assert_eq!(res.status, 200);
        assert_eq!(res.body, b"hello world");
    }

    #[test]
    fn mkcol_creates_and_checks_conditions() {
        let ts = TestServer::start();
        ts.mock.dir("/data");
        let res = ts.call("MKCOL", &ts.root("newdir"), "", b"");
        assert_eq!(res.status, 201);
        assert!(ts.mock.is_dir("/newdir"));
        let res = ts.call("MKCOL", &ts.root("data"), "", b"");
        assert_eq!(res.status, 405);
        let res = ts.call("MKCOL", &ts.root("withbody"), "", b"x");
        assert_eq!(res.status, 415);
        assert!(!ts.mock.exists("/withbody"));
    }

    #[test]
    fn delete_removes_files_and_directories_recursively() {
        let ts = TestServer::start();
        ts.mock.dir("/tree");
        ts.mock.dir("/tree/sub");
        ts.mock.file("/tree/a.txt", b"a");
        ts.mock.file("/tree/sub/b.txt", b"b");
        let res = ts.call("DELETE", &ts.root("tree/a.txt"), "", b"");
        assert_eq!(res.status, 204);
        assert!(!ts.mock.exists("/tree/a.txt"));
        let res = ts.call("DELETE", &ts.root("tree"), "", b"");
        assert_eq!(res.status, 204);
        assert!(!ts.mock.exists("/tree"));
        assert!(!ts.mock.exists("/tree/sub/b.txt"));
        let res = ts.call("DELETE", &ts.root("tree"), "", b"");
        assert_eq!(res.status, 404);
    }

    #[test]
    fn move_and_copy_respect_overwrite_and_depth() {
        let ts = TestServer::start();
        let port = ts.port();
        let share = ts.share().to_owned();
        ts.mock.dir("/data");
        ts.mock.file("/data/src.txt", b"source");
        ts.mock.file("/data/other.txt", b"other");
        ts.mock.dir("/data/dir");
        ts.mock.dir("/data/dir/sub");
        ts.mock.file("/data/dir/main.txt", b"main");
        ts.mock.file("/data/dir/sub/deep.txt", b"deep");

        let dest = format!("http://127.0.0.1:{port}/{share}/data/moved.txt");
        let res = ts.call(
            "MOVE",
            &ts.root("data/src.txt"),
            &format!("Destination: {dest}\r\n"),
            b"",
        );
        assert_eq!(res.status, 201);
        assert!(!ts.mock.exists("/data/src.txt"));
        assert_eq!(ts.mock.read("/data/moved.txt").unwrap(), b"source");

        let dest = format!("http://127.0.0.1:{port}/{share}/data/other.txt");
        let res = ts.call(
            "MOVE",
            &ts.root("data/moved.txt"),
            &format!("Destination: {dest}\r\nOverwrite: F\r\n"),
            b"",
        );
        assert_eq!(res.status, 412);
        assert_eq!(ts.mock.read("/data/other.txt").unwrap(), b"other");
        assert!(ts.mock.exists("/data/moved.txt"));

        let res = ts.call(
            "MOVE",
            &ts.root("data/moved.txt"),
            &format!("Destination: {dest}\r\nOverwrite: T\r\n"),
            b"",
        );
        assert_eq!(res.status, 204);
        assert_eq!(ts.mock.read("/data/other.txt").unwrap(), b"source");
        assert!(!ts.mock.exists("/data/moved.txt"));

        let dest = format!("http://127.0.0.1:{port}/{share}/data/copy.txt");
        let res = ts.call(
            "COPY",
            &ts.root("data/other.txt"),
            &format!("Destination: {dest}\r\n"),
            b"",
        );
        assert_eq!(res.status, 201);
        assert_eq!(ts.mock.read("/data/copy.txt").unwrap(), b"source");
        assert_eq!(ts.mock.read("/data/other.txt").unwrap(), b"source");

        let dest = format!("http://127.0.0.1:{port}/{share}/data/other.txt");
        let res = ts.call(
            "COPY",
            &ts.root("data/copy.txt"),
            &format!("Destination: {dest}\r\nOverwrite: F\r\n"),
            b"",
        );
        assert_eq!(res.status, 412);
        ts.mock.file("/data/other.txt", b"changed");
        let res = ts.call(
            "COPY",
            &ts.root("data/copy.txt"),
            &format!("Destination: {dest}\r\nOverwrite: T\r\n"),
            b"",
        );
        assert_eq!(res.status, 204);
        assert_eq!(ts.mock.read("/data/other.txt").unwrap(), b"source");

        let dest = format!("http://127.0.0.1:{port}/{share}/mirror");
        let res = ts.call(
            "COPY",
            &ts.root("data/dir"),
            &format!("Destination: {dest}\r\nDepth: infinity\r\n"),
            b"",
        );
        assert_eq!(res.status, 201);
        assert!(ts.mock.is_dir("/mirror"));
        assert_eq!(ts.mock.read("/mirror/main.txt").unwrap(), b"main");
        assert_eq!(ts.mock.read("/mirror/sub/deep.txt").unwrap(), b"deep");

        let dest = format!("http://127.0.0.1:{port}/{share}/empty-copy");
        let res = ts.call(
            "COPY",
            &ts.root("data/dir"),
            &format!("Destination: {dest}\r\nDepth: 0\r\n"),
            b"",
        );
        assert_eq!(res.status, 201);
        assert!(ts.mock.is_dir("/empty-copy"));
        assert!(!ts.mock.exists("/empty-copy/main.txt"));

        let res = ts.call("MOVE", &ts.root("data/copy.txt"), "", b"");
        assert_eq!(res.status, 400);
        let res = ts.call(
            "COPY",
            &ts.root("data/copy.txt"),
            "Destination: http://127.0.0.1:1/other\r\n",
            b"",
        );
        assert_eq!(res.status, 403);
    }

    #[test]
    fn proppatch_acknowledges_attributes() {
        let ts = TestServer::start();
        ts.mock.file("/prop.txt", b"x");
        let body = br#"<?xml version=\"1.0\" encoding=\"utf-8\"?>
<D:propertyupdate xmlns:D=\"DAV://" xmlns:Z=\"urn:schemas-microsoft-com://">
  <D:set><D:prop><Z:Win32CreationTime>Sun, 06 Nov 1994 08:49:37 GMT</Z:Win32CreationTime></D:prop></D:set>
</D:propertyupdate>"#;
        let res = ts.call(
            "PROPPATCH",
            &ts.root("prop.txt"),
            "Content-Type: application/xml\r\n",
            body,
        );
        assert_eq!(res.status, 207);
        let text = res.text();
        assert!(
            text.contains("<D:propstat><D:prop/><D:status>HTTP/1.1 200 OK</D:status></D:propstat>"),
            "{text}"
        );
        assert!(!text.contains("500"), "{text}");
        let res = ts.call("PROPPATCH", &ts.root("missing.txt"), "", body);
        assert_eq!(res.status, 404);
    }

    #[test]
    fn dropping_server_closes_pending_reply_and_unblocks_client() {
        let server = Server::start().unwrap();
        let port = server.port;
        let share = server.share.clone();
        let client = thread::spawn(move || {
            let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let req = format!(
                "PROPFIND /{share}/ HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nDepth: 0\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
            stream.write_all(req.as_bytes()).unwrap();
            let mut buf = Vec::new();
            let mut chunk = [0u8; 1024];
            loop {
                match stream.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(n) => buf.extend_from_slice(&chunk[..n]),
                    Err(_) => break,
                }
            }
            buf
        });
        let (_, reply) = server
            .requests
            .recv_timeout(Duration::from_secs(5))
            .unwrap();
        drop(server);
        let deadline = Instant::now() + Duration::from_secs(2);
        while !reply.is_closed() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(reply.is_closed());
        let response = client.join().unwrap();
        assert!(!response.is_empty());
    }
}

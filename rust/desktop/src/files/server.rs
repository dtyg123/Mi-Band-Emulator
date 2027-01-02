//! One loopback listener per booted device. Only the opaque share path exposes the VFS.
use super::vfs::{Call, FsError, FsResult, Guest, Meta};
use n67_core::engine::files::{child as guest_child, Entry, Request};
use std::{
    fs::File,
    io::{self, BufRead, BufReader, Read, Write},
    net::{Ipv4Addr, TcpListener, TcpStream},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc, Mutex,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

const READ_TIMEOUT: Duration = Duration::from_secs(30);
const WRITE_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_HEAD_BYTES: usize = 32 * 1024;
const MAX_LINE_BYTES: usize = 8 * 1024;
const MAX_XML_BODY: usize = 256 * 1024;
const MAX_LOCKS: usize = 64;
const DAV_NS: &str = "DAV:";
const MS_NS: &str = "urn:schemas-microsoft-com:";
const ALLOW_METHODS: &str =
    "OPTIONS, GET, HEAD, PROPFIND, PUT, DELETE, MKCOL, MOVE, COPY, LOCK, UNLOCK, PROPPATCH";
const SUPPORTED_LOCK: &str = "<D:lockentry><D:lockscope><D:exclusive/></D:lockscope><D:locktype><D:write/></D:locktype></D:lockentry><D:lockentry><D:lockscope><D:shared/></D:lockscope><D:locktype><D:write/></D:locktype></D:lockentry>";

pub(super) struct Server {
    pub port: u16,
    pub share: String,
    pub requests: mpsc::Receiver<Call>,
    state: Arc<State>,
    accept: Option<JoinHandle<()>>,
}

struct State {
    stopped: Arc<AtomicBool>,
    locks: Mutex<Vec<LockEntry>>,
}

struct Ctx {
    host: String,
    share: String,
    guest: Guest,
    state: Arc<State>,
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
        let state = Arc::new(State {
            stopped: stopped.clone(),
            locks: Mutex::new(Vec::new()),
        });
        let ctx = Arc::new(Ctx {
            host: format!("127.0.0.1:{port}"),
            share: share.clone(),
            guest: Guest::new(sender, stopped),
            state: state.clone(),
        });
        let accept_ctx = ctx.clone();
        let accept = thread::Builder::new()
            .name("band-files".into())
            .spawn(move || {
                while !accept_ctx.state.stopped.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            if accept_ctx.state.stopped.load(Ordering::Relaxed) {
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
            state,
            accept: Some(accept),
        })
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.state.stopped.store(true, Ordering::SeqCst);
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
    if ctx.state.stopped.load(Ordering::Relaxed) {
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

#[derive(Debug, Clone)]
struct PathInfo {
    guest: String,
    collection: bool,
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
    let collection = raw.ends_with('/');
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
    Ok(PathInfo { guest, collection })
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
            ("DAV".to_owned(), "1, 2".to_owned()),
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
        206 => "Partial Content",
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
        416 => "Range Not Satisfiable",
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
        "LOCK" => lock(conn, path),
        "UNLOCK" => unlock(conn, path),
        _ => method_not_allowed(),
    }
}

enum RangeResult {
    Ignore,
    Unsatisfiable,
    Satisfiable(u64, u64),
}

fn parse_range(header: &str, len: u64) -> RangeResult {
    let header = header.trim();
    let bytes = header.as_bytes();
    if bytes.len() < 6 || !bytes[..6].eq_ignore_ascii_case(b"bytes=") {
        return RangeResult::Ignore;
    }
    let spec = header[6..].trim();
    if spec.contains(',') {
        return RangeResult::Ignore;
    }
    let Some((start, end)) = spec.split_once('-') else {
        return RangeResult::Ignore;
    };
    let start = start.trim();
    let end = end.trim();
    if start.is_empty() && end.is_empty() {
        return RangeResult::Ignore;
    }
    if len == 0 {
        return RangeResult::Unsatisfiable;
    }
    if start.is_empty() {
        let Ok(suffix) = end.parse::<u64>() else {
            return RangeResult::Ignore;
        };
        if suffix == 0 {
            return RangeResult::Unsatisfiable;
        }
        RangeResult::Satisfiable(len.saturating_sub(suffix), len - 1)
    } else {
        let Ok(first) = start.parse::<u64>() else {
            return RangeResult::Ignore;
        };
        if first >= len {
            return RangeResult::Unsatisfiable;
        }
        let last = if end.is_empty() {
            len - 1
        } else {
            match end.parse::<u64>() {
                Ok(value) => value.min(len - 1),
                Err(_) => return RangeResult::Ignore,
            }
        };
        if last < first {
            return RangeResult::Unsatisfiable;
        }
        RangeResult::Satisfiable(first, last)
    }
}

fn base_file_headers(len: u64, etag: &str, modified: &str) -> Vec<(String, String)> {
    vec![
        (
            "Content-Type".to_owned(),
            "application/octet-stream".to_owned(),
        ),
        ("Content-Length".to_owned(), len.to_string()),
        ("Accept-Ranges".to_owned(), "bytes".to_owned()),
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
    let total = data.len() as u64;
    let mut status = 200;
    let mut body = data;
    let mut extra: Vec<(String, String)> = Vec::new();
    if let Some(range) = conn.head.header("range") {
        match parse_range(range, total) {
            RangeResult::Ignore => {}
            RangeResult::Unsatisfiable => {
                let mut response = error_response(416);
                response
                    .headers
                    .push(("Content-Range".to_owned(), format!("bytes */{total}")));
                response.headers.push(("ETag".to_owned(), tag));
                return response;
            }
            RangeResult::Satisfiable(first, last) => {
                status = 206;
                extra.push((
                    "Content-Range".to_owned(),
                    format!("bytes {first}-{last}/{total}"),
                ));
                body = body[first as usize..=last as usize].to_vec();
            }
        }
    }
    let mut headers = base_file_headers(body.len() as u64, &tag, &modified);
    headers.extend(extra);
    Response {
        status,
        headers,
        body,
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
    let body = match conn.read_body_limited(MAX_XML_BODY) {
        Ok(body) => body,
        Err(response) => return response,
    };
    let root = match XmlParser::new(&body).parse_document() {
        Ok(root) => root,
        Err(()) => return error_response(400),
    };
    if root.local != "propertyupdate" || !(root.ns.is_empty() || root.ns == DAV_NS) {
        return error_response(400);
    }
    let meta = match conn.stat(&path.guest) {
        Ok(meta) => meta,
        Err(error) => return fs_error(error),
    };
    let mut ok: Vec<PropName> = Vec::new();
    let mut forbidden: Vec<PropName> = Vec::new();
    for action in &root.children {
        if action.local != "set" && action.local != "remove" {
            continue;
        }
        for prop in &action.children {
            if prop.local != "prop" {
                continue;
            }
            for item in &prop.children {
                let key = PropName {
                    ns: item.ns.clone(),
                    local: item.local.clone(),
                };
                let writable = if key.ns == MS_NS {
                    key.local.starts_with("Win32")
                } else if key.ns == DAV_NS || key.ns.is_empty() {
                    matches!(key.local.as_str(), "displayname" | "getcontentlanguage")
                } else {
                    true
                };
                if writable {
                    ok.push(key);
                } else {
                    forbidden.push(key);
                }
            }
        }
    }
    let href = href(&conn.ctx.share, &path.guest, meta.directory);
    let mut xml = String::from(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?><D:multistatus xmlns:D=\"DAV:\" xmlns:Z=\"urn:schemas-microsoft-com:\"><D:response><D:href>",
    );
    xml.push_str(&xml_escape(&href));
    xml.push_str("</D:href>");
    if !ok.is_empty() {
        xml.push_str("<D:propstat><D:prop>");
        for key in &ok {
            xml.push_str(&wrap_prop(key, None));
        }
        xml.push_str("</D:prop><D:status>HTTP/1.1 200 OK</D:status></D:propstat>");
    }
    if !forbidden.is_empty() {
        xml.push_str("<D:propstat><D:prop>");
        for key in &forbidden {
            xml.push_str(&wrap_prop(key, None));
        }
        xml.push_str("</D:prop><D:status>HTTP/1.1 403 Forbidden</D:status></D:propstat>");
    }
    if ok.is_empty() && forbidden.is_empty() {
        xml.push_str("<D:propstat><D:prop/><D:status>HTTP/1.1 200 OK</D:status></D:propstat>");
    }
    xml.push_str("</D:response></D:multistatus>");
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

enum PropfindRequest {
    AllProp,
    PropName,
    Props(Vec<PropName>),
}

fn parse_propfind(body: &[u8]) -> Result<PropfindRequest, ()> {
    if body.is_empty() || body.iter().all(|b| b.is_ascii_whitespace()) {
        return Ok(PropfindRequest::AllProp);
    }
    let root = XmlParser::new(body).parse_document()?;
    if root.local != "propfind" || !(root.ns.is_empty() || root.ns == DAV_NS) {
        return Err(());
    }
    for child in &root.children {
        if child.local == "propname" {
            return Ok(PropfindRequest::PropName);
        }
        if child.local == "allprop" {
            return Ok(PropfindRequest::AllProp);
        }
        if child.local == "prop" {
            let props = child
                .children
                .iter()
                .map(|item| PropName {
                    ns: item.ns.clone(),
                    local: item.local.clone(),
                })
                .collect();
            return Ok(PropfindRequest::Props(props));
        }
    }
    Err(())
}

fn standard_props(ms: bool) -> Vec<PropName> {
    let mut props: Vec<PropName> = [
        "creationdate",
        "displayname",
        "getcontentlength",
        "getcontenttype",
        "getetag",
        "getlastmodified",
        "lockdiscovery",
        "resourcetype",
        "supportedlock",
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

fn prop_value(
    conn: &Conn,
    guest: &str,
    display: &str,
    meta: &Meta,
    key: &PropName,
) -> Option<String> {
    if key.ns == DAV_NS || key.ns.is_empty() {
        Some(match key.local.as_str() {
            "creationdate" => xml_escape(&iso_date(meta.modified)),
            "displayname" => xml_escape(display),
            "getcontentlanguage" => "en".to_owned(),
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
            "lockdiscovery" => lockdiscovery_inner(conn, guest),
            "resourcetype" => {
                if meta.directory {
                    "<D:collection/>".to_owned()
                } else {
                    String::new()
                }
            }
            "supportedlock" => SUPPORTED_LOCK.to_owned(),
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
    request: &PropfindRequest,
    ms_ua: bool,
) {
    let href = href(&conn.ctx.share, guest, meta.directory);
    match request {
        PropfindRequest::AllProp => {
            let mut ok = Vec::new();
            let mut missing = Vec::new();
            for key in standard_props(ms_ua) {
                match prop_value(conn, guest, display, meta, &key) {
                    Some(value) => ok.push((key, Some(value))),
                    None => missing.push(key),
                }
            }
            append_prop_response(out, &href, &ok, &missing);
        }
        PropfindRequest::PropName => {
            let ok: Vec<(PropName, Option<String>)> = standard_props(ms_ua)
                .into_iter()
                .map(|key| (key, None))
                .collect();
            append_prop_response(out, &href, &ok, &[]);
        }
        PropfindRequest::Props(requested) => {
            let mut ok = Vec::new();
            let mut missing = Vec::new();
            for key in requested {
                match prop_value(conn, guest, display, meta, key) {
                    Some(value) => ok.push((key.clone(), Some(value))),
                    None => missing.push(key.clone()),
                }
            }
            append_prop_response(out, &href, &ok, &missing);
        }
    }
}

fn propfind(conn: &mut Conn, path: &PathInfo) -> Response {
    let depth = match conn.head.header("depth").map(str::trim) {
        None => 1,
        Some(value) if value == "0" => 0,
        Some(value) if value == "1" || value.eq_ignore_ascii_case("infinity") => 1,
        Some(_) => return error_response(400),
    };
    let body = match conn.read_body_limited(MAX_XML_BODY) {
        Ok(body) => body,
        Err(response) => return response,
    };
    let request = match parse_propfind(&body) {
        Ok(request) => request,
        Err(()) => return error_response(400),
    };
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
    append_resource(conn, &mut xml, &path.guest, &display, &meta, &request, ms_ua);
    if meta.directory && depth > 0 {
        if let Ok(entries) = conn.list(&path.guest) {
            for entry in entries {
                let Ok(child) = guest_child(&path.guest, &entry.name) else {
                    continue;
                };
                let Ok(child_meta) = conn.stat(&child) else {
                    continue;
                };
                append_resource(
                    conn,
                    &mut xml,
                    &child,
                    &entry.name,
                    &child_meta,
                    &request,
                    ms_ua,
                );
            }
        }
    }
    xml.push_str("</D:multistatus>");
    xml_response(207, xml)
}

// ---------------------------------------------------------------------------
// Locks
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct LockEntry {
    path: String,
    href: String,
    token: String,
    shared: bool,
    depth_infinity: bool,
    timeout: u64,
    expires: Instant,
    owner: Option<String>,
}

fn lock_applies(lock_path: &str, guest: &str) -> bool {
    lock_path == guest
        || lock_path == "/"
        || guest
            .strip_prefix(lock_path)
            .is_some_and(|rest| rest.starts_with('/'))
}

fn locks_for(state: &State, guest: &str) -> Vec<LockEntry> {
    let now = Instant::now();
    let mut locks = state.locks.lock().unwrap_or_else(|e| e.into_inner());
    locks.retain(|lock| lock.expires > now);
    locks
        .iter()
        .filter(|lock| lock_applies(&lock.path, guest))
        .cloned()
        .collect()
}

fn store_lock(state: &State, entry: LockEntry) {
    let now = Instant::now();
    let mut locks = state.locks.lock().unwrap_or_else(|e| e.into_inner());
    locks.retain(|lock| lock.expires > now);
    while locks.len() >= MAX_LOCKS {
        locks.remove(0);
    }
    locks.push(entry);
}

fn activelock_xml(entry: &LockEntry) -> String {
    let mut out = String::from("<D:activelock>");
    out.push_str(if entry.shared {
        "<D:lockscope><D:shared/></D:lockscope>"
    } else {
        "<D:lockscope><D:exclusive/></D:lockscope>"
    });
    out.push_str("<D:locktype><D:write/></D:locktype><D:depth>");
    out.push_str(if entry.depth_infinity {
        "Infinity"
    } else {
        "0"
    });
    out.push_str("</D:depth><D:timeout>");
    out.push_str(&format!("Second-{}", entry.timeout));
    out.push_str("</D:timeout><D:locktoken><D:href>");
    out.push_str(&xml_escape(&entry.token));
    out.push_str("</D:href></D:locktoken><D:lockroot><D:href>");
    out.push_str(&xml_escape(&entry.href));
    out.push_str("</D:href></D:lockroot>");
    if let Some(owner) = &entry.owner {
        out.push_str("<D:owner>");
        out.push_str(&xml_escape(owner));
        out.push_str("</D:owner>");
    }
    out.push_str("</D:activelock>");
    out
}

fn lockdiscovery_inner(conn: &Conn, guest: &str) -> String {
    let mut out = String::new();
    for entry in locks_for(&conn.ctx.state, guest) {
        out.push_str(&activelock_xml(&entry));
    }
    out
}

fn lock_prop_xml(entry: &LockEntry) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?><D:prop xmlns:D=\"DAV:\"><D:lockdiscovery>{}</D:lockdiscovery></D:prop>",
        activelock_xml(entry)
    )
}

fn parse_timeout(header: Option<&str>) -> u64 {
    const DEFAULT: u64 = 3600;
    let Some(header) = header else {
        return DEFAULT;
    };
    for part in header.split(',') {
        let part = part.trim();
        if part.eq_ignore_ascii_case("infinite") {
            return 86_400;
        }
        let bytes = part.as_bytes();
        if bytes.len() > 7 && bytes[..7].eq_ignore_ascii_case(b"second-") {
            if let Ok(text) = std::str::from_utf8(&bytes[7..]) {
                if let Ok(seconds) = text.trim().parse::<u64>() {
                    return seconds.clamp(1, 86_400);
                }
            }
        }
    }
    DEFAULT
}

fn token_from_if(header: Option<&str>) -> Option<String> {
    let header = header?;
    let start = header.find("opaquelocktoken:")?;
    let tail = &header[start..];
    let end = tail
        .bytes()
        .position(|b| !(b.is_ascii_alphanumeric() || matches!(b, b':' | b'-' | b'.' | b'_')))
        .unwrap_or(tail.len());
    let token = &tail[..end];
    if token.len() > "opaquelocktoken:".len() {
        Some(token.to_owned())
    } else {
        None
    }
}

fn collect_text(elem: &XmlElem) -> String {
    let mut out = elem.text.clone();
    for child in &elem.children {
        out.push_str(&collect_text(child));
    }
    out
}

fn lock(conn: &mut Conn, path: &PathInfo) -> Response {
    let body = match conn.read_body_limited(MAX_XML_BODY) {
        Ok(body) => body,
        Err(response) => return response,
    };
    let timeout = parse_timeout(conn.head.header("timeout"));
    let depth_infinity = match conn.head.header("depth").map(str::trim) {
        Some(value) if value == "0" => false,
        Some(value) if value.eq_ignore_ascii_case("infinity") || value == "1" || value.is_empty() => {
            true
        }
        None => true,
        Some(_) => return error_response(400),
    };
    let refresh = body.iter().all(|b| b.is_ascii_whitespace());
    if refresh {
        if let Some(token) = token_from_if(conn.head.header("if")) {
            let now = Instant::now();
            let mut locks = conn
                .ctx
                .state
                .locks
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = locks
                .iter_mut()
                .find(|entry| entry.token == token && entry.expires > now)
            {
                entry.timeout = timeout;
                entry.expires = now + Duration::from_secs(timeout);
                let entry = entry.clone();
                drop(locks);
                let body = lock_prop_xml(&entry);
                return Response {
                    status: 200,
                    headers: vec![
                        (
                            "Content-Type".to_owned(),
                            "application/xml; charset=utf-8".to_owned(),
                        ),
                        ("Lock-Token".to_owned(), format!("<{}>", entry.token)),
                    ],
                    body: body.into_bytes(),
                };
            }
        }
        return error_response(400);
    }
    let root = match XmlParser::new(&body).parse_document() {
        Ok(root) => root,
        Err(()) => return error_response(400),
    };
    if root.local != "lockinfo" || !(root.ns.is_empty() || root.ns == DAV_NS) {
        return error_response(400);
    }
    let mut shared = false;
    let mut owner: Option<String> = None;
    let mut saw_scope = false;
    let mut saw_type = false;
    for child in &root.children {
        if child.local == "lockscope" {
            saw_scope = true;
            shared = child.children.iter().any(|item| item.local == "shared");
            if !shared && !child.children.iter().any(|item| item.local == "exclusive") {
                return error_response(400);
            }
        } else if child.local == "locktype" {
            saw_type = true;
            if !child.children.iter().any(|item| item.local == "write") {
                return error_response(400);
            }
        } else if child.local == "owner" {
            let text = collect_text(child);
            let text = text.trim();
            if !text.is_empty() {
                owner = Some(text.to_owned());
            }
        }
    }
    if !saw_scope || !saw_type {
        return error_response(400);
    }
    let mut nonce = [0u8; 16];
    if getrandom::fill(&mut nonce).is_err() {
        return error_response(500);
    }
    let token = format!("opaquelocktoken:{:032x}", u128::from_be_bytes(nonce));
    let entry = LockEntry {
        path: path.guest.clone(),
        href: href(&conn.ctx.share, &path.guest, path.collection),
        token: token.clone(),
        shared,
        depth_infinity,
        timeout,
        expires: Instant::now() + Duration::from_secs(timeout),
        owner,
    };
    store_lock(&conn.ctx.state, entry.clone());
    let body = lock_prop_xml(&entry);
    Response {
        status: 200,
        headers: vec![
            (
                "Content-Type".to_owned(),
                "application/xml; charset=utf-8".to_owned(),
            ),
            ("Lock-Token".to_owned(), format!("<{token}>")),
        ],
        body: body.into_bytes(),
    }
}

fn unlock(conn: &mut Conn, _path: &PathInfo) -> Response {
    if let Some(token) = conn.head.header("lock-token") {
        let token = token.trim().trim_matches(['<', '>']).trim();
        let mut locks = conn
            .ctx
            .state
            .locks
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        locks.retain(|entry| entry.token != token);
    }
    Response {
        status: 204,
        headers: Vec::new(),
        body: Vec::new(),
    }
}

// ---------------------------------------------------------------------------
// Minimal XML tree parser for WebDAV request bodies
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct XmlElem {
    local: String,
    ns: String,
    children: Vec<XmlElem>,
    text: String,
}

struct XmlParser<'a> {
    src: &'a [u8],
    pos: usize,
    scopes: Vec<Vec<(String, String)>>,
    count: usize,
}

impl<'a> XmlParser<'a> {
    fn new(src: &'a [u8]) -> Self {
        let pos = if src.starts_with(&[0xef, 0xbb, 0xbf]) { 3 } else { 0 };
        Self {
            src,
            pos,
            scopes: Vec::new(),
            count: 0,
        }
    }

    fn peek(&self) -> Option<u8> {
        self.src.get(self.pos).copied()
    }

    fn starts_with(&self, needle: &[u8]) -> bool {
        self.src[self.pos..].starts_with(needle)
    }

    fn skip_ws(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\r' | b'\n')) {
            self.pos += 1;
        }
    }

    fn find(&self, from: usize, needle: &[u8]) -> Option<usize> {
        if from > self.src.len() || needle.is_empty() {
            return None;
        }
        self.src[from..]
            .windows(needle.len())
            .position(|window| window == needle)
            .map(|index| from + index)
    }

    fn skip_misc(&mut self) -> Result<(), ()> {
        loop {
            self.skip_ws();
            if self.starts_with(b"<?") {
                let end = self.find(self.pos + 2, b"?>").ok_or(())?;
                self.pos = end + 2;
            } else if self.starts_with(b"<!--") {
                let end = self.find(self.pos + 4, b"-->").ok_or(())?;
                self.pos = end + 3;
            } else if self.starts_with(b"<!") {
                let end = self.find(self.pos + 2, b">").ok_or(())?;
                self.pos = end + 1;
            } else {
                return Ok(());
            }
        }
    }

    fn parse_document(&mut self) -> Result<XmlElem, ()> {
        self.skip_misc()?;
        if self.peek() != Some(b'<') {
            return Err(());
        }
        let root = self.parse_element(0)?;
        self.skip_misc()?;
        if self.pos != self.src.len() {
            return Err(());
        }
        Ok(root)
    }

    fn parse_name(&mut self) -> Result<&'a str, ()> {
        let start = self.pos;
        while let Some(b) = self.peek() {
            if b.is_ascii_alphanumeric() || matches!(b, b':' | b'_' | b'-' | b'.') {
                self.pos += 1;
            } else {
                break;
            }
        }
        if start == self.pos {
            return Err(());
        }
        std::str::from_utf8(&self.src[start..self.pos]).map_err(|_| ())
    }

    fn parse_attr_value(&mut self) -> Result<String, ()> {
        let quote = match self.peek() {
            Some(b @ (b'"' | b'\'')) => b,
            _ => return Err(()),
        };
        self.pos += 1;
        let start = self.pos;
        let end = loop {
            match self.peek() {
                Some(b) if b == quote => break self.pos,
                Some(_) => self.pos += 1,
                None => return Err(()),
            }
        };
        let value = {
            let raw = std::str::from_utf8(&self.src[start..end]).map_err(|_| ())?;
            decode_entities(raw)
        };
        self.pos += 1;
        Ok(value)
    }

    fn resolve_ns(&self, prefix: Option<&str>, bindings: &[(String, String)]) -> Result<String, ()> {
        let key = prefix.unwrap_or("");
        if let Some((_, uri)) = bindings.iter().rev().find(|(name, _)| name == key) {
            return Ok(uri.clone());
        }
        for scope in self.scopes.iter().rev() {
            if let Some((_, uri)) = scope.iter().rev().find(|(name, _)| name == key) {
                return Ok(uri.clone());
            }
        }
        if prefix.is_none() {
            return Ok(String::new());
        }
        if prefix == Some("xml") {
            return Ok("http://www.w3.org/XML/1998/namespace".to_owned());
        }
        Err(())
    }

    fn parse_element(&mut self, depth: usize) -> Result<XmlElem, ()> {
        if depth > 64 {
            return Err(());
        }
        self.count += 1;
        if self.count > 4096 {
            return Err(());
        }
        if self.peek() != Some(b'<') {
            return Err(());
        }
        self.pos += 1;
        if matches!(self.peek(), Some(b'/' | b'!' | b'?')) {
            return Err(());
        }
        let raw_name = self.parse_name()?;
        let mut bindings: Vec<(String, String)> = Vec::new();
        let mut self_closing = false;
        let mut attr_count = 0;
        loop {
            self.skip_ws();
            match self.peek() {
                Some(b'>') => {
                    self.pos += 1;
                    break;
                }
                Some(b'/') => {
                    self.pos += 1;
                    if self.peek() != Some(b'>') {
                        return Err(());
                    }
                    self.pos += 1;
                    self_closing = true;
                    break;
                }
                Some(_) => {
                    attr_count += 1;
                    if attr_count > 128 {
                        return Err(());
                    }
                    let attr = self.parse_name()?;
                    self.skip_ws();
                    if self.peek() != Some(b'=') {
                        return Err(());
                    }
                    self.pos += 1;
                    self.skip_ws();
                    let value = self.parse_attr_value()?;
                    if attr == "xmlns" {
                        bindings.push((String::new(), value));
                    } else if let Some(prefix) = attr.strip_prefix("xmlns:") {
                        bindings.push((prefix.to_owned(), value));
                    }
                }
                None => return Err(()),
            }
        }
        let (prefix, local) = match raw_name.split_once(':') {
            Some((prefix, local)) => (Some(prefix), local),
            None => (None, raw_name),
        };
        let ns = self.resolve_ns(prefix, &bindings)?;
        self.scopes.push(bindings);
        let mut elem = XmlElem {
            local: local.to_owned(),
            ns,
            children: Vec::new(),
            text: String::new(),
        };
        if self_closing {
            self.scopes.pop();
            return Ok(elem);
        }
        loop {
            if self.pos >= self.src.len() {
                self.scopes.pop();
                return Err(());
            }
            if self.starts_with(b"</") {
                self.pos += 2;
                let close_name = match self.parse_name() {
                    Ok(name) => name,
                    Err(()) => {
                        self.scopes.pop();
                        return Err(());
                    }
                };
                self.skip_ws();
                if self.peek() != Some(b'>') {
                    self.scopes.pop();
                    return Err(());
                }
                self.pos += 1;
                self.scopes.pop();
                if close_name != raw_name {
                    return Err(());
                }
                break;
            } else if self.starts_with(b"<!--") {
                let end = self.find(self.pos + 4, b"-->").ok_or(())?;
                self.pos = end + 3;
            } else if self.starts_with(b"<![CDATA[") {
                let start = self.pos + 9;
                let end = match self.find(start, b"]]>") {
                    Some(end) => end,
                    None => {
                        self.scopes.pop();
                        return Err(());
                    }
                };
                let text = match std::str::from_utf8(&self.src[start..end]) {
                    Ok(text) => text,
                    Err(_) => {
                        self.scopes.pop();
                        return Err(());
                    }
                };
                elem.text.push_str(text);
                self.pos = end + 3;
            } else if self.starts_with(b"<?") {
                let end = match self.find(self.pos + 2, b"?>") {
                    Some(end) => end,
                    None => {
                        self.scopes.pop();
                        return Err(());
                    }
                };
                self.pos = end + 2;
            } else if self.peek() == Some(b'<') {
                match self.parse_element(depth + 1) {
                    Ok(child) => elem.children.push(child),
                    Err(()) => {
                        self.scopes.pop();
                        return Err(());
                    }
                }
            } else {
                let start = self.pos;
                while self.pos < self.src.len() && self.src[self.pos] != b'<' {
                    self.pos += 1;
                }
                let text = match std::str::from_utf8(&self.src[start..self.pos]) {
                    Ok(text) => decode_entities(text),
                    Err(_) => {
                        self.scopes.pop();
                        return Err(());
                    }
                };
                elem.text.push_str(&text);
            }
        }
        Ok(elem)
    }
}

fn decode_entities(text: &str) -> String {
    if !text.contains('&') {
        return text.to_owned();
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(index) = rest.find('&') {
        out.push_str(&rest[..index]);
        let after = &rest[index + 1..];
        if let Some(end) = after.find(';') {
            let entity = &after[..end];
            let replacement = match entity {
                "amp" => Some('&'),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" => Some('\''),
                _ => entity
                    .strip_prefix("#x")
                    .or_else(|| entity.strip_prefix("#X"))
                    .and_then(|hex| u32::from_str_radix(hex, 16).ok())
                    .or_else(|| {
                        entity
                            .strip_prefix('#')
                            .and_then(|dec| dec.parse::<u32>().ok())
                    })
                    .and_then(char::from_u32),
            };
            if let Some(ch) = replacement {
                out.push(ch);
                rest = &after[end + 1..];
                continue;
            }
        }
        out.push('&');
        rest = after;
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{BTreeMap, BTreeSet};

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
        assert_eq!(res.header("dav"), Some("1, 2"));
        assert_eq!(res.header("ms-author-via"), Some("DAV"));
        assert_eq!(res.header("allow"), Some(ALLOW_METHODS));
        assert_eq!(res.header("cache-control"), Some("no-store"));
        let res = ts.call("OPTIONS", &ts.root(""), "", b"");
        assert_eq!(res.status, 200);
        assert_eq!(res.header("dav"), Some("1, 2"));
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
        assert!(text.contains("<D:supportedlock><D:lockentry>"), "{text}");
        assert!(text.contains("<D:lockdiscovery"), "{text}");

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
    fn propfind_supports_prop_selection_propname_and_microsoft_props() {
        let ts = TestServer::start();
        ts.mock.file("/file.txt", b"abc");
        let body = br#"<?xml version="1.0" encoding="utf-8"?>
<D:propfind xmlns:D="DAV:" xmlns:Z="urn:schemas-microsoft-com:">
  <D:prop>
    <D:getetag/>
    <D:getcontentlength/>
    <Z:Win32FileAttributes/>
    <D:unknown-prop/>
  </D:prop>
</D:propfind>"#;
        let res = ts.call(
            "PROPFIND",
            &ts.root("file.txt"),
            "Depth: 0\r\nContent-Type: application/xml\r\n",
            body,
        );
        assert_eq!(res.status, 207);
        let text = res.text();
        assert!(
            text.contains("<D:propstat><D:prop><D:getetag>&quot;3-0&quot;</D:getetag><D:getcontentlength>3</D:getcontentlength><Z:Win32FileAttributes>00000020</Z:Win32FileAttributes></D:prop><D:status>HTTP/1.1 200 OK</D:status></D:propstat>"),
            "{text}"
        );
        assert!(
            text.contains("<D:propstat><D:prop><D:unknown-prop/></D:prop><D:status>HTTP/1.1 404 Not Found</D:status></D:propstat>"),
            "{text}"
        );

        let body = br#"<propfind xmlns="DAV:"><propname/></propfind>"#;
        let res = ts.call("PROPFIND", &ts.root("file.txt"), "Depth: 0\r\n", body);
        assert_eq!(res.status, 207);
        let text = res.text();
        assert!(text.contains("<D:displayname/>"), "{text}");
        assert!(text.contains("<D:resourcetype/>"), "{text}");
        assert!(text.contains("<D:supportedlock/>"), "{text}");

        let res = ts.call(
            "PROPFIND",
            &ts.root("file.txt"),
            "Depth: 0\r\nUser-Agent: Microsoft-WebDAV-MiniRedir/10.0.19045\r\n",
            b"",
        );
        assert_eq!(res.status, 207);
        assert!(res.text().contains("<Z:Win32FileAttributes>00000020</Z:Win32FileAttributes>"));

        let res = ts.call("PROPFIND", &ts.root("file.txt"), "Depth: 0\r\n", b"<broken");
        assert_eq!(res.status, 400);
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
    fn get_head_and_range() {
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

        let res = ts.call("GET", &path, "Range: bytes=0-4\r\n", b"");
        assert_eq!(res.status, 206);
        assert_eq!(res.body, b"hello");
        assert_eq!(res.header("content-range"), Some("bytes 0-4/11"));
        assert_eq!(res.header("content-length"), Some("5"));

        let res = ts.call("GET", &path, "Range: bytes=6-\r\n", b"");
        assert_eq!(res.status, 206);
        assert_eq!(res.body, b"world");

        let res = ts.call("GET", &path, "Range: bytes=-5\r\n", b"");
        assert_eq!(res.status, 206);
        assert_eq!(res.body, b"world");

        let res = ts.call("GET", &path, "Range: bytes=50-\r\n", b"");
        assert_eq!(res.status, 416);
        assert_eq!(res.header("content-range"), Some("bytes */11"));

        let res = ts.call("GET", &path, "Range: bytes=0-1,3-4\r\n", b"");
        assert_eq!(res.status, 200);
        assert_eq!(res.body, b"hello world");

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
    fn proppatch_accepts_win32_and_rejects_protected_props() {
        let ts = TestServer::start();
        ts.mock.file("/prop.txt", b"x");
        let body = br#"<?xml version="1.0" encoding="utf-8"?>
<D:propertyupdate xmlns:D="DAV:" xmlns:Z="urn:schemas-microsoft-com:">
  <D:set><D:prop>
    <Z:Win32CreationTime>Sun, 06 Nov 1994 08:49:37 GMT</Z:Win32CreationTime>
    <Z:Win32FileAttributes>00000020</Z:Win32FileAttributes>
    <D:getlastmodified>Sun, 06 Nov 1994 08:49:37 GMT</D:getlastmodified>
  </D:prop></D:set>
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
            text.contains("<D:propstat><D:prop><Z:Win32CreationTime/><Z:Win32FileAttributes/></D:prop><D:status>HTTP/1.1 200 OK</D:status></D:propstat>"),
            "{text}"
        );
        assert!(
            text.contains("<D:propstat><D:prop><D:getlastmodified/></D:prop><D:status>HTTP/1.1 403 Forbidden</D:status></D:propstat>"),
            "{text}"
        );
        assert!(!text.contains("500"), "{text}");
        let res = ts.call("PROPPATCH", &ts.root("missing.txt"), "", body);
        assert_eq!(res.status, 404);
    }

    #[test]
    fn lock_and_unlock() {
        let ts = TestServer::start();
        let share = ts.share().to_owned();
        let path = ts.root("lockme.txt");
        let body = br#"<?xml version="1.0" encoding="utf-8"?>
<D:lockinfo xmlns:D="DAV:">
  <D:lockscope><D:exclusive/></D:lockscope>
  <D:locktype><D:write/></D:locktype>
  <D:owner><D:href>http://example.org/~ejw/contact.html</D:href></D:owner>
</D:lockinfo>"#;
        let res = ts.call(
            "LOCK",
            &path,
            "Content-Type: application/xml\r\nTimeout: Second-600\r\nDepth: 0\r\n",
            body,
        );
        assert_eq!(res.status, 200);
        let token = res
            .header("lock-token")
            .expect("Lock-Token")
            .trim_matches(['<', '>'])
            .to_owned();
        assert!(token.starts_with("opaquelocktoken:"), "{token}");
        assert_eq!(token.len(), "opaquelocktoken:".len() + 32);
        let text = res.text();
        assert!(text.contains("<D:activelock>"), "{text}");
        assert!(
            text.contains(&format!("<D:locktoken><D:href>{token}</D:href></D:locktoken>")),
            "{text}"
        );
        assert!(text.contains("<D:timeout>Second-600</D:timeout>"), "{text}");
        assert!(
            text.contains(&format!(
                "<D:lockroot><D:href>/{share}/lockme.txt</D:href></D:lockroot>"
            )),
            "{text}"
        );
        assert!(!ts.mock.exists("/lockme.txt"));

        ts.mock.file("/locked-exists.txt", b"x");
        let body = br#"<D:lockinfo xmlns:D="DAV:"><D:lockscope><D:exclusive/></D:lockscope><D:locktype><D:write/></D:locktype></D:lockinfo>"#;
        let res = ts.call(
            "LOCK",
            &ts.root("locked-exists.txt"),
            "Content-Type: application/xml\r\n",
            body,
        );
        assert_eq!(res.status, 200);
        let body = br#"<D:propfind xmlns:D="DAV:"><D:prop><D:lockdiscovery/></D:prop></D:propfind>"#;
        let res = ts.call("PROPFIND", &ts.root("locked-exists.txt"), "Depth: 0\r\n", body);
        assert_eq!(res.status, 207);
        assert!(res.text().contains("<D:activelock>"), "{}", res.text());

        let res = ts.call("UNLOCK", &path, &format!("Lock-Token: <{token}>\r\n"), b"");
        assert_eq!(res.status, 204);
        let locks: Vec<String> = ts
            .server()
            .state
            .locks
            .lock()
            .unwrap()
            .iter()
            .map(|lock| lock.token.clone())
            .collect();
        assert!(!locks.contains(&token));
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

//! One loopback WebDAV listener per booted device. Only the opaque share path exposes the VFS.
use n67_core::engine::files::{
    bridge::{FsError, FsResult, Guest, Meta},
    child as guest_child, Entry, Request,
};
use std::{
    fmt::Write as _,
    io::{self, BufRead, BufReader, Read, Write},
    net::{Ipv4Addr, TcpListener, TcpStream},
    sync::Arc,
    thread::{self, JoinHandle},
    time::Duration,
};

const IO_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_HEAD_BYTES: usize = 32 * 1024;
const MAX_LINE_BYTES: usize = 8 * 1024;
const MAX_XML_BODY: usize = 256 * 1024;
const ALLOW_METHODS: &str =
    "OPTIONS, GET, HEAD, PROPFIND, PUT, DELETE, MKCOL, MOVE, COPY, PROPPATCH";

pub(super) struct Server {
    pub port: u16,
    pub share: String,
    guest: Guest,
    accept: Option<JoinHandle<()>>,
}

struct Ctx {
    host: String,
    share: String,
    guest: Guest,
}

impl Server {
    pub fn start(guest: Guest) -> io::Result<Self> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let port = listener.local_addr()?.port();
        let mut nonce = [0u8; 16];
        getrandom::fill(&mut nonce).map_err(|e| io::Error::other(e.to_string()))?;
        let share = format!("Band-{:032x}", u128::from_le_bytes(nonce));
        let ctx = Arc::new(Ctx {
            host: format!("127.0.0.1:{port}"),
            share: share.clone(),
            guest: guest.clone(),
        });
        let accept = thread::Builder::new().name("band-files".into()).spawn(move || {
            loop {
                match listener.accept() {
                    Ok((stream, _)) => {
                        if ctx.guest.stopped() {
                            break;
                        }
                        let ctx = ctx.clone();
                        let _ = thread::Builder::new()
                            .name("band-files-conn".into())
                            .spawn(move || handle_connection(stream, ctx));
                    }
                    Err(e)
                        if matches!(
                            e.kind(),
                            io::ErrorKind::Interrupted
                                | io::ErrorKind::ConnectionAborted
                                | io::ErrorKind::ConnectionReset
                        ) =>
                    {
                        if ctx.guest.stopped() {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
        })?;
        Ok(Self { port, share, guest, accept: Some(accept) })
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.guest.stop();
        // Wake the blocking accept() call immediately without polling.
        let _ = TcpStream::connect((Ipv4Addr::LOCALHOST, self.port));
        if let Some(handle) = self.accept.take() {
            let _ = handle.join();
        }
    }
}

fn handle_connection(stream: TcpStream, ctx: Arc<Ctx>) {
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
    let _ = stream.set_write_timeout(Some(IO_TIMEOUT));
    let mut reader = BufReader::with_capacity(16 * 1024, stream);
    if ctx.guest.stopped() {
        return;
    }
    let head = match read_head(&mut reader) {
        Ok(Some(head)) => head,
        Ok(None) => return,
        Err(code) => return write_response(reader.get_mut(), &Response::status(code), false),
    };
    let (guest_path, body) = match validate_request(&head, &ctx) {
        Ok(Early::Respond(resp)) => return write_response(reader.get_mut(), &resp, false),
        Ok(Early::Dispatch(path, body)) => (path, body),
        Err(code) => return write_response(reader.get_mut(), &Response::status(code), false),
    };
    let head_only = head.method == "HEAD";
    let mut conn = Conn { reader: &mut reader, ctx: &ctx, head, body };
    let resp = dispatch(&mut conn, &guest_path).unwrap_or_else(|e| e);
    write_response(conn.reader.get_mut(), &resp, head_only);
    if let BodyState::Length(mut rem) = conn.body {
        if rem > 0 && rem <= 1024 * 1024 && !conn.head.has("expect") {
            let _ = conn.reader.get_ref().set_read_timeout(Some(Duration::from_millis(500)));
            let _ = copy_exact(conn.reader, &mut rem, None, &mut 0, &mut |_| Ok(()));
        }
    }
}

enum Early {
    Respond(Response),
    Dispatch(String, BodyState),
}

fn validate_request(head: &Head, ctx: &Ctx) -> Result<Early, u16> {
    let mut hosts = head.header_values("host");
    let host_ok = matches!((hosts.next(), hosts.next()), (Some(h), None) if h == ctx.host);
    if !host_ok || head.has("origin") || head.has("sec-fetch-site") {
        return Err(403);
    }
    let body = parse_body(head)?;
    if head.target == "*" {
        return if head.method == "OPTIONS" { Ok(Early::Respond(options_response())) } else { Err(400) };
    }
    let raw_path = extract_uri_path(&head.target, None, false).map_err(|()| 400u16)?;
    if raw_path == "/" && head.method == "OPTIONS" {
        return Ok(Early::Respond(options_response()));
    }
    let guest_path = parse_path(raw_path, &ctx.share)?;
    // The collection root is read-only from the web view.
    if guest_path == "/" && !matches!(head.method.as_str(), "OPTIONS" | "PROPFIND" | "HEAD" | "GET") {
        return Err(404);
    }
    Ok(Early::Dispatch(guest_path, body))
}

// ---------------------------------------------------------------------------
// HTTP/1.1 request parsing and body streaming
// ---------------------------------------------------------------------------

struct Head {
    method: String,
    target: String,
    headers: Vec<(String, String)>,
}

impl Head {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str())
    }
    fn header_values<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a str> + 'a {
        self.headers.iter().filter(move |(k, _)| k == name).map(|(_, v)| v.as_str())
    }
    fn has(&self, name: &str) -> bool {
        self.headers.iter().any(|(k, _)| k == name)
    }
}

fn is_token(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b)
}

fn trim_ows(mut s: &[u8]) -> &[u8] {
    while let Some((&b, rest)) = s.split_first() { if matches!(b, b' ' | b'\t') { s = rest; } else { break; } }
    while let Some((&b, rest)) = s.split_last() { if matches!(b, b' ' | b'\t') { s = rest; } else { break; } }
    s
}

/// `Err(true)` = line exceeded `max`, `Err(false)` = I/O error or truncated EOF.
fn read_line(reader: &mut BufReader<TcpStream>, max: usize) -> Result<Option<Vec<u8>>, bool> {
    let mut out = Vec::new();
    loop {
        let buf = reader.fill_buf().map_err(|_| false)?;
        if buf.is_empty() {
            return if out.is_empty() { Ok(None) } else { Err(false) };
        }
        if let Some(pos) = buf.iter().position(|&b| b == b'\n') {
            if out.len() + pos > max { return Err(true); }
            out.extend_from_slice(&buf[..pos]);
            reader.consume(pos + 1);
            if out.last() == Some(&b'\r') { out.pop(); }
            return Ok(Some(out));
        }
        let len = buf.len();
        if out.len() + len > max { return Err(true); }
        out.extend_from_slice(buf);
        reader.consume(len);
    }
}

fn read_head(reader: &mut BufReader<TcpStream>) -> Result<Option<Head>, u16> {
    let line = match read_line(reader, MAX_LINE_BYTES) {
        Ok(Some(line)) => line,
        Ok(None) | Err(false) => return Ok(None),
        Err(true) => return Err(414),
    };
    let mut total = line.len();
    let text = std::str::from_utf8(&line).map_err(|_| 400u16)?;
    let mut parts = text.split(' ');
    let (Some(method), Some(target), Some(version), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else { return Err(400); };
    if method.is_empty()
        || target.is_empty()
        || !method.bytes().all(is_token)
        || !matches!(version, "HTTP/1.1" | "HTTP/1.0")
        || !target.bytes().all(|b| (0x21..=0x7e).contains(&b))
    {
        return Err(400);
    }
    let mut headers = Vec::new();
    loop {
        let line = match read_line(reader, MAX_HEAD_BYTES) {
            Ok(Some(line)) => line,
            Ok(None) | Err(false) => return Err(400),
            Err(true) => return Err(431),
        };
        total += line.len() + 2;
        if total > MAX_HEAD_BYTES { return Err(431); }
        if line.is_empty() { break; }
        if headers.len() >= 128 { return Err(431); }
        if matches!(line[0], b' ' | b'\t') { return Err(400); }
        let colon = line.iter().position(|&b| b == b':').ok_or(400u16)?;
        let (name, value) = (&line[..colon], trim_ows(&line[colon + 1..]));
        if name.is_empty()
            || !name.iter().all(|&b| is_token(b))
            || value.iter().any(|&b| (b < 0x20 && b != b'\t') || b == 0x7f)
        {
            return Err(400);
        }
        headers.push((
            std::str::from_utf8(name).map_err(|_| 400u16)?.to_ascii_lowercase(),
            std::str::from_utf8(value).map_err(|_| 400u16)?.to_owned(),
        ));
    }
    Ok(Some(Head { method: method.to_owned(), target: target.to_owned(), headers }))
}

fn parse_body(head: &Head) -> Result<BodyState, u16> {
    let te: Vec<&str> = head
        .header_values("transfer-encoding")
        .flat_map(|v| v.split(','))
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .collect();
    let cl: Vec<&str> = head.header_values("content-length").map(str::trim).collect();
    if !te.is_empty() {
        return if cl.is_empty() && te.len() == 1 && te[0].eq_ignore_ascii_case("chunked") {
            Ok(BodyState::Chunked)
        } else {
            Err(400)
        };
    }
    let mut len: Option<u64> = None;
    for raw in cl {
        if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) { return Err(400); }
        let n = raw.parse::<u64>().map_err(|_| 400u16)?;
        if len.is_some_and(|prev| prev != n) { return Err(400); }
        len = Some(n);
    }
    Ok(match len {
        Some(n) if n > 0 => BodyState::Length(n),
        _ => BodyState::None,
    })
}

fn extract_uri_path<'a>(raw: &'a str, host: Option<&str>, scheme_rel: bool) -> Result<&'a str, ()> {
    let raw = raw.trim();
    let split = |s: &'a str| s.find('/').map_or((s, "/"), |i| (&s[..i], &s[i..]));
    let path = if scheme_rel && raw.starts_with("//") {
        let (auth, path) = split(&raw[2..]);
        if host.is_some_and(|h| auth != h) { return Err(()); }
        path
    } else if raw.starts_with('/') {
        raw
    } else if let Some(pos) = raw.find("://") {
        let scheme = &raw[..pos];
        if scheme.is_empty() || !scheme.bytes().all(|b| b.is_ascii_alphanumeric() || b"+-.".contains(&b)) {
            return Err(());
        }
        let (auth, path) = split(&raw[pos + 3..]);
        if host.is_some_and(|h| auth != h) { return Err(()); }
        path
    } else {
        return Err(());
    };
    if path.contains('#') { return Err(()); }
    let path = path.split_once('?').map_or(path, |(p, _)| p);
    path.starts_with('/').then_some(path).ok_or(())
}

fn percent_decode(segment: &str) -> Result<Vec<u8>, u16> {
    let (b, mut out, mut i) = (segment.as_bytes(), Vec::with_capacity(segment.len()), 0);
    while i < b.len() {
        if b[i] == b'%' {
            if i + 2 >= b.len() { return Err(400); }
            let hi = (b[i + 1] as char).to_digit(16).ok_or(400u16)? as u8;
            let lo = (b[i + 2] as char).to_digit(16).ok_or(400u16)? as u8;
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    Ok(out)
}

fn parse_path(raw: &str, share: &str) -> Result<String, u16> {
    if !raw.starts_with('/') || raw.bytes().any(|b| !(0x21..=0x7e).contains(&b)) { return Err(400); }
    let mut parts: Vec<String> = Vec::new();
    for segment in raw[1..].split('/').filter(|s| !s.is_empty()) {
        let text = String::from_utf8(percent_decode(segment)?).map_err(|_| 400u16)?;
        match text.as_str() {
            "." => {}
            ".." => { parts.pop().ok_or(400u16)?; }
            _ if text.contains(['\0', '/', '\\']) => return Err(400),
            _ => parts.push(text),
        }
    }
    let Some((first, rest)) = parts.split_first() else { return Err(404); };
    if first != share { return Err(404); }
    Ok(if rest.is_empty() { "/".to_owned() } else { format!("/{}", rest.join("/")) })
}

// Compare decoded guest paths on component boundaries, ignoring a trailing slash.
fn disjoint(source: &str, target: &str) -> bool {
    let contains = |p: &[u8], c: &[u8]| c.strip_prefix(p).is_some_and(|r| r.is_empty() || r.starts_with(b"/"));
    let (s, t) = (source.strip_suffix('/').unwrap_or(source).as_bytes(), target.strip_suffix('/').unwrap_or(target).as_bytes());
    !contains(s, t) && !contains(t, s)
}

fn client_alive(stream: &TcpStream) -> bool {
    if stream.set_nonblocking(true).is_err() { return false; }
    let alive = match stream.peek(&mut [0u8; 1]) {
        Ok(0) => false,
        Ok(_) => true,
        Err(e) if e.kind() == io::ErrorKind::WouldBlock => true,
        Err(_) => false,
    };
    let _ = stream.set_nonblocking(false);
    alive
}

enum BodyState {
    None,
    Length(u64),
    Chunked,
}

fn copy_exact(
    reader: &mut BufReader<TcpStream>,
    remaining: &mut u64,
    limit: Option<usize>,
    seen: &mut usize,
    sink: &mut impl FnMut(&[u8]) -> Result<(), u16>,
) -> Result<(), u16> {
    let mut buf = [0u8; 16 * 1024];
    while *remaining > 0 {
        let want = (*remaining).min(buf.len() as u64) as usize;
        let n = reader.read(&mut buf[..want]).map_err(|_| 400u16)?;
        if n == 0 { return Err(400); }
        *remaining -= n as u64;
        *seen = seen.saturating_add(n);
        if limit.is_some_and(|max| *seen > max) { return Err(413); }
        sink(&buf[..n])?;
    }
    Ok(())
}

struct Conn<'a> {
    reader: &'a mut BufReader<TcpStream>,
    ctx: &'a Ctx,
    head: Head,
    body: BodyState,
}

impl Conn<'_> {
    fn guest<T>(&self, call: impl FnOnce(&Guest, &mut dyn FnMut() -> bool) -> T) -> T {
        let (stream, guest) = (self.reader.get_ref(), &self.ctx.guest);
        let mut alive = || !guest.stopped() && client_alive(stream);
        call(guest, &mut alive)
    }
    fn stat(&self, p: &str) -> FsResult<Meta> { self.guest(|g, a| g.stat(p.to_owned(), a)) }
    fn list(&self, p: &str) -> FsResult<Vec<Entry>> { self.guest(|g, a| g.list(p.to_owned(), a)) }
    fn read_file(&self, p: &str) -> FsResult<Vec<u8>> { self.guest(|g, a| g.read(p.to_owned(), a)) }
    fn change(&self, r: Request) -> FsResult<()> { self.guest(|g, a| g.change(r, a)) }

    fn consume_body(
        &mut self,
        limit: Option<usize>,
        mut sink: impl FnMut(&[u8]) -> Result<(), u16>,
    ) -> Result<(), Response> {
        if let Some(expect) = self.head.header("expect") {
            if !expect.split(',').any(|v| v.trim().eq_ignore_ascii_case("100-continue")) {
                return Err(Response::status(417));
            }
            if !matches!(self.body, BodyState::None) {
                let s = self.reader.get_mut();
                if s.write_all(b"HTTP/1.1 100 Continue\r\n\r\n").and_then(|_| s.flush()).is_err() {
                    return Err(Response::status(400));
                }
            }
        }
        let mut seen = 0usize;
        match self.body {
            BodyState::None => Ok(()),
            BodyState::Length(ref mut rem) => {
                copy_exact(self.reader, rem, limit, &mut seen, &mut sink).map_err(Response::status)?;
                self.body = BodyState::None;
                Ok(())
            }
            BodyState::Chunked => {
                loop {
                    let line = read_line(self.reader, 1024).map_err(|_| 400u16)?.ok_or(400u16)?;
                    let part = std::str::from_utf8(&line).map_err(|_| 400u16)?.split(';').next().unwrap_or("").trim();
                    if part.is_empty() || !part.bytes().all(|b| b.is_ascii_hexdigit()) {
                        return Err(Response::status(400));
                    }
                    let mut size = u64::from_str_radix(part, 16).map_err(|_| 400u16)?;
                    if size == 0 {
                        let mut trailers = 0usize;
                        loop {
                            let line = read_line(self.reader, 4096).map_err(|_| 400u16)?.ok_or(400u16)?;
                            if line.is_empty() {
                                self.body = BodyState::None;
                                return Ok(());
                            }
                            trailers += line.len();
                            if trailers > 8192 { return Err(Response::status(400)); }
                        }
                    }
                    copy_exact(self.reader, &mut size, limit, &mut seen, &mut sink).map_err(Response::status)?;
                    let crlf = read_line(self.reader, 2).map_err(|_| 400u16)?.ok_or(400u16)?;
                    if !crlf.is_empty() { return Err(Response::status(400)); }
                }
            }
        }
    }

    fn read_body_limited(&mut self, limit: usize) -> Result<Vec<u8>, Response> {
        let mut out = Vec::new();
        self.consume_body(Some(limit), |chunk| { out.extend_from_slice(chunk); Ok(()) })?;
        Ok(out)
    }
}

// ---------------------------------------------------------------------------
// HTTP response writing and formatting helpers
// ---------------------------------------------------------------------------

struct Response {
    status: u16,
    headers: Vec<(&'static str, String)>,
    body: Vec<u8>,
}

impl Response {
    fn status(status: u16) -> Self {
        Self { status, headers: Vec::new(), body: Vec::new() }
    }
    fn created(existed: bool) -> Self { Self::status(if existed { 204 } else { 201 }) }
    fn method_not_allowed() -> Self {
        Self { status: 405, headers: vec![("Allow", ALLOW_METHODS.to_owned())], body: Vec::new() }
    }
    fn xml(status: u16, xml: String) -> Self {
        Self {
            status,
            headers: vec![("Content-Type", "application/xml; charset=utf-8".to_owned())],
            body: xml.into_bytes(),
        }
    }
}

impl From<u16> for Response {
    fn from(code: u16) -> Self { Self::status(code) }
}

impl From<FsError> for Response {
    fn from(error: FsError) -> Self {
        Self::status(match error {
            FsError::Forbidden => 403,
            FsError::NotFound => 404,
            FsError::Exists => 409,
            FsError::TooLarge => 413,
            FsError::InsufficientStorage => 507,
            FsError::PathTooLong => 414,
            FsError::GeneralFailure => 500,
        })
    }
}

fn options_response() -> Response {
    Response {
        status: 200,
        headers: vec![
            ("DAV", "1".to_owned()),
            ("MS-Author-Via", "DAV".to_owned()),
            ("Allow", ALLOW_METHODS.to_owned()),
        ],
        body: Vec::new(),
    }
}

fn reason(status: u16) -> &'static str {
    match status {
        100 => "Continue", 200 => "OK", 201 => "Created", 204 => "No Content",
        207 => "Multi-Status", 400 => "Bad Request", 403 => "Forbidden", 404 => "Not Found",
        405 => "Method Not Allowed", 409 => "Conflict", 412 => "Precondition Failed",
        413 => "Payload Too Large", 414 => "URI Too Long", 415 => "Unsupported Media Type",
        417 => "Expectation Failed", 431 => "Request Header Fields Too Large",
        500 => "Internal Server Error", 507 => "Insufficient Storage", _ => "Error",
    }
}

fn write_response(stream: &mut TcpStream, resp: &Response, head_only: bool) {
    let no_body = matches!(resp.status, 100..=199 | 204 | 304);
    let mut head = format!("HTTP/1.1 {} {}\r\n", resp.status, reason(resp.status));
    let (mut has_len, mut has_cache) = (false, false);
    for (name, value) in &resp.headers {
        has_len |= name.eq_ignore_ascii_case("content-length");
        has_cache |= name.eq_ignore_ascii_case("cache-control");
        let _ = write!(head, "{name}: {value}\r\n");
    }
    if !no_body && !has_len { let _ = write!(head, "Content-Length: {}\r\n", resp.body.len()); }
    if !has_cache { head.push_str("Cache-Control: no-store\r\n"); }
    head.push_str("Connection: close\r\n\r\n");
    let mut bytes = head.into_bytes();
    if !no_body && !head_only { bytes.extend_from_slice(&resp.body); }
    let _ = stream.write_all(&bytes);
    let _ = stream.flush();
}

fn percent_encode(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.~".contains(&byte) {
            out.push(byte as char);
        } else {
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

fn href(share: &str, guest: &str, directory: bool) -> String {
    let mut out = format!("/{}", percent_encode(share));
    if guest == "/" {
        out.push('/');
    } else {
        for part in guest.trim_start_matches('/').split('/') {
            let _ = write!(out, "/{}", percent_encode(part));
        }
        if directory { out.push('/'); }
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
            c if ((c as u32) < 0x20 && !matches!(c, '\t' | '\n' | '\r'))
                || matches!(c as u32, 0xfffe | 0xffff) => {}
            c => out.push(c),
        }
    }
    out
}

fn date_parts(secs: u64) -> (i64, u32, u32, u32, u32, u32, u32) {
    let secs = secs.min(253_402_300_799);
    let (days, rem) = ((secs / 86_400) as i64, (secs % 86_400) as u32);
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = (if mp < 10 { mp + 3 } else { mp - 9 }) as u32;
    (yoe as i64 + era * 400 + i64::from(month <= 2), month, day, rem / 3600, (rem % 3600) / 60, rem % 60, (days + 4).rem_euclid(7) as u32)
}

fn http_date(secs: u64) -> String {
    const D: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
    const M: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
    let (y, m, d, h, min, s, wd) = date_parts(secs);
    format!("{}, {:02} {} {:04} {:02}:{:02}:{:02} GMT", D[wd as usize], d, M[m as usize - 1], y, h, min, s)
}

fn iso_date(secs: u64) -> String {
    let (y, m, d, h, min, s, _) = date_parts(secs);
    format!("{y:04}-{m:02}-{d:02}T{h:02}:{min:02}:{s:02}Z")
}

fn etag(meta: &Meta) -> String {
    if meta.directory { format!("\"{:x}\"", meta.modified) } else { format!("\"{:x}-{:x}\"", meta.size, meta.modified) }
}

// ---------------------------------------------------------------------------
// WebDAV methods
// ---------------------------------------------------------------------------

fn dispatch(conn: &mut Conn, guest: &str) -> Result<Response, Response> {
    match conn.head.method.as_str() {
        "OPTIONS" => Ok(options_response()),
        "PROPFIND" => propfind(conn, guest),
        "GET" => get(conn, guest, false),
        "HEAD" => get(conn, guest, true),
        "PUT" => put(conn, guest),
        "DELETE" => delete(conn, guest),
        "MKCOL" => mkcol(conn, guest),
        "MOVE" => move_copy(conn, guest, true),
        "COPY" => move_copy(conn, guest, false),
        "PROPPATCH" => proppatch(conn, guest),
        _ => Ok(Response::method_not_allowed()),
    }
}

fn get(conn: &mut Conn, guest: &str, head: bool) -> Result<Response, Response> {
    let meta = conn.stat(guest)?;
    if meta.directory { return Ok(Response::method_not_allowed()); }
    let body = if head { Vec::new() } else { conn.read_file(guest)? };
    let len = if head { meta.size } else { body.len() as u64 };
    Ok(Response {
        status: 200,
        headers: vec![
            ("Content-Type", "application/octet-stream".to_owned()),
            ("Content-Length", len.to_string()),
            ("ETag", etag(&meta)),
            ("Last-Modified", http_date(meta.modified)),
        ],
        body,
    })
}

fn put(conn: &mut Conn, guest: &str) -> Result<Response, Response> {
    if guest == "/" { return Ok(Response::method_not_allowed()); }
    if conn.head.has("content-range") { return Err(Response::status(400)); }
    // Consume the body before any guest call so truncated uploads fail with 400.
    let mut file = tempfile::tempfile().map_err(|_| Response::status(500))?;
    conn.consume_body(None, |chunk| file.write_all(chunk).map_err(|_| 500u16))?;
    file.flush().map_err(|_| Response::status(500))?;
    let existed = match conn.stat(guest) {
        Ok(m) if m.directory => return Ok(Response::method_not_allowed()),
        Ok(_) => true,
        Err(FsError::NotFound) => false,
        Err(e) => return Err(e.into()),
    };
    conn.guest(|g, a| g.upload(guest.to_owned(), file, true, a))?;
    Ok(Response::created(existed))
}

fn delete(conn: &mut Conn, guest: &str) -> Result<Response, Response> {
    let meta = conn.stat(guest)?;
    conn.guest(|g, a| g.delete_tree(guest, meta.directory, a))?;
    Ok(Response::status(204))
}

fn mkcol(conn: &mut Conn, guest: &str) -> Result<Response, Response> {
    if guest == "/" { return Ok(Response::method_not_allowed()); }
    if conn.head.header_values("content-length").any(|v| v.trim().parse::<u64>().unwrap_or(0) > 0) {
        return Err(Response::status(415));
    }
    if matches!(conn.body, BodyState::Chunked) && !conn.read_body_limited(64 * 1024)?.is_empty() {
        return Err(Response::status(415));
    }
    match conn.stat(guest) {
        Ok(_) => return Ok(Response::method_not_allowed()),
        Err(FsError::NotFound) => {}
        Err(e) => return Err(e.into()),
    }
    match conn.change(Request::CreateDir(guest.to_owned())) {
        Ok(()) => Ok(Response::created(false)),
        Err(FsError::Exists) => Ok(Response::method_not_allowed()),
        Err(e) => Err(e.into()),
    }
}

fn copy_dir(conn: &Conn, from: &str, to: &str, recurse: bool) -> FsResult<()> {
    conn.change(Request::CreateDir(to.to_owned()))?;
    if !recurse { return Ok(()); }
    for entry in conn.list(from)? {
        let src = guest_child(from, &entry.name).map_err(|_| FsError::PathTooLong)?;
        let dst = guest_child(to, &entry.name).map_err(|_| FsError::PathTooLong)?;
        if entry.directory {
            copy_dir(conn, &src, &dst, true)?;
        } else {
            let data = conn.read_file(&src)?;
            conn.change(Request::Import(dst, Arc::from(data)))?;
        }
    }
    Ok(())
}

fn move_copy(conn: &mut Conn, source: &str, is_move: bool) -> Result<Response, Response> {
    // Destination checks must precede any guest request.
    let raw_dest = conn.head.header("destination").ok_or(400u16)?;
    let dest_path = extract_uri_path(raw_dest, Some(&conn.ctx.host), true).map_err(|()| 403u16)?;
    let target = parse_path(dest_path, &conn.ctx.share).map_err(|_| 403u16)?;
    if !disjoint(source, &target) { return Err(Response::status(403)); }
    let overwrite = match conn.head.header("overwrite").map(str::trim) {
        None => true,
        Some(v) if v.eq_ignore_ascii_case("T") => true,
        Some(v) if v.eq_ignore_ascii_case("F") => false,
        Some(_) => return Err(Response::status(400)),
    };
    let depth_zero = match conn.head.header("depth").map(str::trim) {
        None => false,
        Some("0") => true,
        Some(v) if v.eq_ignore_ascii_case("infinity") || v == "1" => false,
        Some(_) => return Err(Response::status(400)),
    };
    let source_meta = conn.stat(source)?;
    let target_meta = match conn.stat(&target) {
        Ok(m) => Some(m),
        Err(FsError::NotFound) => None,
        Err(e) => return Err(e.into()),
    };
    if target_meta.is_some() && !overwrite { return Err(Response::status(412)); }
    let existed = target_meta.is_some();
    if let Some(meta) = target_meta {
        conn.guest(|g, a| g.delete_tree(&target, meta.directory, a))?;
    }
    if is_move {
        conn.change(Request::Move { from: source.to_owned(), to: target, replace: overwrite })?;
    } else if source_meta.directory {
        copy_dir(conn, source, &target, !depth_zero)?;
    } else {
        let data = conn.read_file(source)?;
        conn.change(Request::Import(target, Arc::from(data)))?;
    }
    Ok(Response::created(existed))
}

fn proppatch(conn: &mut Conn, guest: &str) -> Result<Response, Response> {
    conn.read_body_limited(MAX_XML_BODY)?;
    let meta = conn.stat(guest)?;
    let href = xml_escape(&href(&conn.ctx.share, guest, meta.directory));
    Ok(Response::xml(
        207,
        format!(
            "<?xml version=\"1.0\" encoding=\"utf-8\"?>\
             <D:multistatus xmlns:D=\"DAV:\" xmlns:Z=\"urn:schemas-microsoft-com:\">\
             <D:response><D:href>{href}</D:href>\
             <D:propstat><D:prop/><D:status>HTTP/1.1 200 OK</D:status></D:propstat>\
             </D:response></D:multistatus>"
        ),
    ))
}

fn append_propfind_entry(out: &mut String, share: &str, guest: &str, display: &str, meta: &Meta, ms_ua: bool) {
    let (href, iso, http, tag, name) = (
        xml_escape(&href(share, guest, meta.directory)),
        iso_date(meta.modified),
        http_date(meta.modified),
        xml_escape(&etag(meta)),
        xml_escape(display),
    );
    let ctype = if meta.directory { "httpd/unix-directory" } else { "application/octet-stream" };
    let rtype = if meta.directory { "<D:resourcetype><D:collection/></D:resourcetype>" } else { "<D:resourcetype/>" };
    let _ = write!(
        out,
        "<D:response><D:href>{href}</D:href><D:propstat><D:prop>\
         <D:creationdate>{iso}</D:creationdate><D:displayname>{name}</D:displayname>\
         <D:getcontentlength>{}</D:getcontentlength><D:getcontenttype>{ctype}</D:getcontenttype>\
         <D:getetag>{tag}</D:getetag><D:getlastmodified>{http}</D:getlastmodified>{rtype}",
        meta.size
    );
    if ms_ua {
        let attrs = if meta.directory { "00000010" } else { "00000020" };
        let _ = write!(
            out,
            "<Z:Win32CreationTime>{http}</Z:Win32CreationTime>\
             <Z:Win32FileAttributes>{attrs}</Z:Win32FileAttributes>\
             <Z:Win32LastAccessTime>{http}</Z:Win32LastAccessTime>\
             <Z:Win32LastModifiedTime>{http}</Z:Win32LastModifiedTime>"
        );
    }
    out.push_str("</D:prop><D:status>HTTP/1.1 200 OK</D:status></D:propstat></D:response>");
}

fn propfind(conn: &mut Conn, guest: &str) -> Result<Response, Response> {
    let depth = match conn.head.header("depth").map(str::trim) {
        None => 1,
        Some("0") => 0,
        Some(v) if v == "1" || v.eq_ignore_ascii_case("infinity") => 1,
        Some(_) => return Err(Response::status(400)),
    };
    conn.read_body_limited(MAX_XML_BODY)?;
    let meta = conn.stat(guest)?;
    let ms_ua = conn.head.header("user-agent").is_some_and(|ua| ua.contains("Microsoft") || ua.contains("MiniRedir"));
    let mut xml = String::from(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\
         <D:multistatus xmlns:D=\"DAV:\" xmlns:Z=\"urn:schemas-microsoft-com:\">",
    );
    let display = if guest == "/" { conn.ctx.share.as_str() } else { guest.rsplit('/').next().unwrap_or(guest) };
    append_propfind_entry(&mut xml, &conn.ctx.share, guest, display, &meta, ms_ua);
    if meta.directory && depth > 0 {
        if let Ok(entries) = conn.list(guest) {
            for entry in entries {
                let Ok(child) = guest_child(guest, &entry.name) else { continue };
                let Ok(child_meta) = conn.stat(&child) else { continue };
                append_propfind_entry(&mut xml, &conn.ctx.share, &child, &entry.name, &child_meta, ms_ua);
            }
        }
    }
    xml.push_str("</D:multistatus>");
    Ok(Response::xml(207, xml))
}

#[cfg(test)]
mod tests {
    use super::*;
    use n67_core::engine::files::bridge::{self, VfsHost};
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
            return Res { status, headers, body: body.to_vec() };
        }
    }

    fn send_raw(port: u16, raw: &[u8]) -> Res {
        let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        stream.set_write_timeout(Some(Duration::from_secs(5))).unwrap();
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

    fn start_bare() -> (Server, VfsHost) {
        let (client, host) = bridge::channel();
        (Server::start(client).unwrap(), host)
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
            let mock = Self { inner: Arc::new(Mutex::new(MockState::default())) };
            mock.dir("/");
            mock
        }
        fn dir(&self, path: &str) {
            self.inner.lock().unwrap().dirs.insert(path.to_owned());
        }
        fn file(&self, path: &str, data: &[u8]) {
            self.inner.lock().unwrap().files.insert(path.to_owned(), data.to_vec());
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
                CoreRequest::Upload { path, source, replace } => {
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
                        if state.files.keys().any(|k| k.starts_with(&prefix))
                            || state.dirs.iter().any(|k| k != &path && k.starts_with(&prefix))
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
        let prefix = if path == "/" { "/".to_owned() } else { format!("{path}/") };
        let mut entries = Vec::new();
        for dir in &state.dirs {
            if dir != path && dir.starts_with(&prefix) {
                let rest = &dir[prefix.len()..];
                if !rest.contains('/') {
                    entries.push(Entry { name: rest.to_owned(), directory: true });
                }
            }
        }
        for file in state.files.keys() {
            if file.starts_with(&prefix) {
                let rest = &file[prefix.len()..];
                if !rest.contains('/') {
                    entries.push(Entry { name: rest.to_owned(), directory: false });
                }
            }
        }
        Ok(entries)
    }

    fn mock_remove_tree(state: &mut MockState, path: &str) {
        let prefix = format!("{path}/");
        state.files.remove(path);
        state.dirs.remove(path);
        state.files.retain(|k, _| !k.starts_with(&prefix));
        state.dirs.retain(|k| !k.starts_with(&prefix));
    }

    fn mock_move_tree(state: &mut MockState, from: &str, to: &str) {
        let prefix = format!("{from}/");
        if let Some(data) = state.files.remove(from) {
            state.files.insert(to.to_owned(), data);
        }
        if state.dirs.remove(from) {
            state.dirs.insert(to.to_owned());
        }
        let keys: Vec<String> = state.files.keys().filter(|k| k.starts_with(&prefix)).cloned().collect();
        for key in keys {
            if let Some(data) = state.files.remove(&key) {
                state.files.insert(format!("{to}/{}", &key[prefix.len()..]), data);
            }
        }
        let dirs: Vec<String> = state.dirs.iter().filter(|k| k.starts_with(&prefix)).cloned().collect();
        for key in dirs {
            state.dirs.remove(&key);
            state.dirs.insert(format!("{to}/{}", &key[prefix.len()..]));
        }
    }

    struct TestServer {
        server: Option<Server>,
        mock: Mock,
        mock_thread: Option<thread::JoinHandle<()>>,
    }

    impl TestServer {
        fn start() -> Self {
            let (server, host) = start_bare();
            let mock = Mock::new();
            let mock_thread = {
                let mock = mock.clone();
                thread::spawn(move || {
                    while let Ok((request, reply)) = host.recv() {
                        let _ = reply.send(mock.handle(request));
                    }
                })
            };
            Self { server: Some(server), mock, mock_thread: Some(mock_thread) }
        }
        fn server(&self) -> &Server { self.server.as_ref().unwrap() }
        fn port(&self) -> u16 { self.server().port }
        fn share(&self) -> &str { &self.server().share }
        fn root(&self, sub: &str) -> String { format!("/{}/{sub}", self.share()) }

        fn call(&self, method: &str, path: &str, extra: &str, body: &[u8]) -> Res {
            let port = self.port();
            let mut raw = format!("{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n{extra}");
            let lower = extra.to_ascii_lowercase();
            if !lower.contains("content-length") && !lower.contains("transfer-encoding") {
                let _ = write!(raw, "Content-Length: {}\r\n", body.len());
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
        let (first, first_host) = start_bare();
        let (second, _second_host) = start_bare();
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
        assert!(first_host.try_recv().is_err());
    }

    #[test]
    fn sibling_names_and_encoded_guest_paths_are_distinct() {
        let path = |s: &str| parse_path(s, "share").unwrap();
        let from = path("/share/data/%E6%96%87/");
        assert_eq!(from, "/data/文");
        assert!(!disjoint(&from, &path("/share/data/%E6%96%87")));
        assert!(disjoint(&from, &path("/share/data/%E6%96%872")));
        assert!(disjoint(&from, &path("/share/other/%E6%96%87")));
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
            format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"),
            format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nSec-Fetch-Site: same-origin\r\nConnection: close\r\n\r\n"),
            format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: http://127.0.0.1:{port}\r\nConnection: close\r\n\r\n"),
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
            ("/Band-deadbeef/x".to_owned(), 404),
            ("/".to_owned(), 404),
        ];
        for (path, expected) in cases {
            let raw = format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n");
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
        let big_header = format!("GET / HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nX-Pad: {}\r\n\r\n", "a".repeat(40 * 1024));
        assert_eq!(send_raw(port, big_header.as_bytes()).status, 431);
        let bad_cl = format!("PUT {} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Length: nope\r\nConnection: close\r\n\r\n", ts.root("x"));
        assert_eq!(send_raw(port, bad_cl.as_bytes()).status, 400);
        let both = format!("PUT {} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Length: 3\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n", ts.root("x"));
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
        assert_eq!(ts.call("OPTIONS", &ts.root("data"), "", b"").status, 200);
        assert_eq!(ts.call("REPORT", &ts.root("data"), "", b"").status, 405);
        assert_eq!(ts.call("DELETE", "/", "", b"").status, 404);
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
        assert_eq!(res.header("content-type"), Some("application/xml; charset=utf-8"));
        assert_eq!(res.header("cache-control"), Some("no-store"));
        let text = res.text();
        assert_eq!(text.matches("<D:response>").count(), 3, "{text}");
        let root_href = format!("/{}/data/", ts.share());
        assert!(text.contains(&format!("<D:href>{root_href}</D:href>")), "{text}");
        assert!(text.contains("<D:displayname>data</D:displayname>"), "{text}");
        assert!(text.contains("<D:resourcetype><D:collection/></D:resourcetype>"), "{text}");
        let encoded_href = format!("/{}/data/a%26b%20%E6%96%87%3Cc%3E.txt", ts.share());
        assert!(text.contains(&format!("<D:href>{encoded_href}</D:href>")), "{text}");
        assert!(text.contains("<D:displayname>a&amp;b 文&lt;c&gt;.txt</D:displayname>"), "{text}");
        assert!(text.contains("<D:getlastmodified>Sun, 06 Nov 1994 08:49:37 GMT</D:getlastmodified>"), "{text}");
        assert!(text.contains("<D:creationdate>1994-11-06T08:49:37Z</D:creationdate>"), "{text}");
        assert!(text.contains("<D:getcontentlength>5</D:getcontentlength>"), "{text}");
        let expected_etag = xml_escape(&etag(&Meta { directory: false, size: 5, modified: 784_111_777 }));
        assert!(text.contains(&format!("<D:getetag>{expected_etag}</D:getetag>")), "{text}");

        let res = ts.call("PROPFIND", &ts.root("data/"), "Depth: 0\r\n", b"");
        assert_eq!(res.status, 207);
        assert_eq!(res.text().matches("<D:response>").count(), 1);

        let res = ts.call("PROPFIND", &ts.root(""), "Depth: 1\r\n", b"");
        assert_eq!(res.status, 207);
        let text = res.text();
        assert!(text.contains(&format!("<D:href>/{}/</D:href>", ts.share())), "{text}");
        assert!(text.contains(&format!("<D:href>/{}/data/</D:href>", ts.share())), "{text}");

        assert_eq!(ts.call("PROPFIND", &ts.root("missing"), "Depth: 0\r\n", b"").status, 404);
    }

    #[test]
    fn propfind_ignores_body_and_returns_full_properties() {
        let ts = TestServer::start();
        ts.mock.file("/file.txt", b"abc");
        let body = br#"<D:propfind xmlns:D="DAV:"><D:prop><D:getetag/></D:prop></D:propfind>"#;
        let res = ts.call("PROPFIND", &ts.root("file.txt"), "Depth: 0\r\n", body);
        assert_eq!(res.status, 207);
        let text = res.text();
        assert!(text.contains("<D:getetag>&quot;3-0&quot;</D:getetag>"), "{text}");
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
        assert_eq!(ts.call("PUT", &path, "", b"hello").status, 201);
        assert_eq!(ts.mock.read("/upload/fresh.txt").unwrap().len(), 5);
        assert_eq!(ts.call("PUT", &path, "", b"replaced-content").status, 204);
        assert_eq!(ts.mock.read("/upload/fresh.txt").unwrap().len(), 16);
        assert_eq!(ts.call("PUT", &ts.root("upload"), "", b"x").status, 405);
    }

    #[test]
    fn put_expect_continue_and_chunked_body() {
        let ts = TestServer::start();
        let port = ts.port();
        let path = ts.root("expect.txt");
        let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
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
        assert!(String::from_utf8_lossy(&buf).starts_with("HTTP/1.1 100 Continue\r\n\r\n"));
        stream.write_all(b"hello").unwrap();
        let mut rest = Vec::new();
        stream.read_to_end(&mut rest).unwrap();
        assert_eq!(parse_response(&rest).status, 201);
        assert_eq!(ts.mock.read("/expect.txt").unwrap().len(), 5);

        let res = ts.call(
            "PUT",
            &ts.root("chunked.bin"),
            "Transfer-Encoding: chunked\r\n",
            b"5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n",
        );
        assert_eq!(res.status, 201);
        assert_eq!(ts.mock.read("/chunked.bin").unwrap().len(), 11);

        let res = ts.call("PUT", &ts.root("range.txt"), "Content-Range: bytes 0-4/5\r\n", b"hello");
        assert_eq!(res.status, 400);
        assert!(!ts.mock.exists("/range.txt"));

        let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let head = format!(
            "PUT {} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Length: 10\r\nConnection: close\r\n\r\nhello",
            ts.root("short.txt")
        );
        stream.write_all(head.as_bytes()).unwrap();
        stream.shutdown(std::net::Shutdown::Write).unwrap();
        let mut buf = Vec::new();
        stream.read_to_end(&mut buf).unwrap();
        assert_eq!(parse_response(&buf).status, 400);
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
        assert_eq!(ts.call("MKCOL", &ts.root("newdir"), "", b"").status, 201);
        assert!(ts.mock.is_dir("/newdir"));
        assert_eq!(ts.call("MKCOL", &ts.root("data"), "", b"").status, 405);
        assert_eq!(ts.call("MKCOL", &ts.root("withbody"), "", b"x").status, 415);
        assert!(!ts.mock.exists("/withbody"));
    }

    #[test]
    fn delete_removes_files_and_directories_recursively() {
        let ts = TestServer::start();
        ts.mock.dir("/tree");
        ts.mock.dir("/tree/sub");
        ts.mock.file("/tree/a.txt", b"a");
        ts.mock.file("/tree/sub/b.txt", b"b");
        assert_eq!(ts.call("DELETE", &ts.root("tree/a.txt"), "", b"").status, 204);
        assert!(!ts.mock.exists("/tree/a.txt"));
        assert_eq!(ts.call("DELETE", &ts.root("tree"), "", b"").status, 204);
        assert!(!ts.mock.exists("/tree"));
        assert!(!ts.mock.exists("/tree/sub/b.txt"));
        assert_eq!(ts.call("DELETE", &ts.root("tree"), "", b"").status, 404);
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
        assert_eq!(ts.call("MOVE", &ts.root("data/src.txt"), &format!("Destination: {dest}\r\n"), b"").status, 201);
        assert!(!ts.mock.exists("/data/src.txt"));
        assert_eq!(ts.mock.read("/data/moved.txt").unwrap(), b"source");

        let dest = format!("http://127.0.0.1:{port}/{share}/data/other.txt");
        assert_eq!(ts.call("MOVE", &ts.root("data/moved.txt"), &format!("Destination: {dest}\r\nOverwrite: F\r\n"), b"").status, 412);
        assert_eq!(ts.mock.read("/data/other.txt").unwrap(), b"other");
        assert!(ts.mock.exists("/data/moved.txt"));

        assert_eq!(ts.call("MOVE", &ts.root("data/moved.txt"), &format!("Destination: {dest}\r\nOverwrite: T\r\n"), b"").status, 204);
        assert_eq!(ts.mock.read("/data/other.txt").unwrap(), b"source");
        assert!(!ts.mock.exists("/data/moved.txt"));

        let dest = format!("http://127.0.0.1:{port}/{share}/data/copy.txt");
        assert_eq!(ts.call("COPY", &ts.root("data/other.txt"), &format!("Destination: {dest}\r\n"), b"").status, 201);
        assert_eq!(ts.mock.read("/data/copy.txt").unwrap(), b"source");
        assert_eq!(ts.mock.read("/data/other.txt").unwrap(), b"source");

        let dest = format!("http://127.0.0.1:{port}/{share}/data/other.txt");
        assert_eq!(ts.call("COPY", &ts.root("data/copy.txt"), &format!("Destination: {dest}\r\nOverwrite: F\r\n"), b"").status, 412);
        ts.mock.file("/data/other.txt", b"changed");
        assert_eq!(ts.call("COPY", &ts.root("data/copy.txt"), &format!("Destination: {dest}\r\nOverwrite: T\r\n"), b"").status, 204);
        assert_eq!(ts.mock.read("/data/other.txt").unwrap(), b"source");

        let dest = format!("http://127.0.0.1:{port}/{share}/mirror");
        assert_eq!(ts.call("COPY", &ts.root("data/dir"), &format!("Destination: {dest}\r\nDepth: infinity\r\n"), b"").status, 201);
        assert!(ts.mock.is_dir("/mirror"));
        assert_eq!(ts.mock.read("/mirror/main.txt").unwrap(), b"main");
        assert_eq!(ts.mock.read("/mirror/sub/deep.txt").unwrap(), b"deep");

        let dest = format!("http://127.0.0.1:{port}/{share}/empty-copy");
        assert_eq!(ts.call("COPY", &ts.root("data/dir"), &format!("Destination: {dest}\r\nDepth: 0\r\n"), b"").status, 201);
        assert!(ts.mock.is_dir("/empty-copy"));
        assert!(!ts.mock.exists("/empty-copy/main.txt"));

        assert_eq!(ts.call("MOVE", &ts.root("data/copy.txt"), "", b"").status, 400);
        assert_eq!(ts.call("COPY", &ts.root("data/copy.txt"), "Destination: http://127.0.0.1:1/other\r\n", b"").status, 403);
    }

    #[test]
    fn proppatch_acknowledges_attributes() {
        let ts = TestServer::start();
        ts.mock.file("/prop.txt", b"x");
        let body = br#"<?xml version="1.0" encoding="utf-8"?>
<D:propertyupdate xmlns:D="DAV:" xmlns:Z="urn:schemas-microsoft-com:">
  <D:set><D:prop><Z:Win32CreationTime>Sun, 06 Nov 1994 08:49:37 GMT</Z:Win32CreationTime></D:prop></D:set>
</D:propertyupdate>"#;
        let res = ts.call("PROPPATCH", &ts.root("prop.txt"), "Content-Type: application/xml\r\n", body);
        assert_eq!(res.status, 207);
        let text = res.text();
        assert!(text.contains("<D:propstat><D:prop/><D:status>HTTP/1.1 200 OK</D:status></D:propstat>"), "{text}");
        assert!(!text.contains("500"), "{text}");
        assert_eq!(ts.call("PROPPATCH", &ts.root("missing.txt"), "", body).status, 404);
    }

    #[test]
    fn dropping_server_closes_pending_reply_and_unblocks_client() {
        let (server, host) = start_bare();
        let port = server.port;
        let share = server.share.clone();
        let client = thread::spawn(move || {
            let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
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
        let (_, reply) = host.recv_timeout(Duration::from_secs(5)).unwrap();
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

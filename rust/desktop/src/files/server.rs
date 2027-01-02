//! One loopback listener per booted device. Only the opaque share path exposes the VFS.
use super::vfs::{Call, Guest};
use dav_server::{body::Body, davpath::DavPath, memls::MemLs, DavHandler};
use hyper::{
    body::Incoming, server::conn::http1, service::service_fn, Request, Response, StatusCode, Uri,
};
use hyper_util::rt::TokioIo;
use std::{convert::Infallible, io, net::TcpListener, sync::Arc, thread};
use tokio::sync::{mpsc, oneshot};

pub(super) struct Server {
    pub port: u16,
    pub share: String,
    pub requests: mpsc::Receiver<Call>,
    // Dropping the sender also closes keep-alive connections via runtime shutdown.
    _stop: oneshot::Sender<()>,
}

impl Server {
    pub fn start() -> io::Result<Self> {
        let port_listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))?;
        port_listener.set_nonblocking(true)?;
        let port = port_listener.local_addr()?.port();
        let mut nonce = [0u8; 16];
        getrandom::fill(&mut nonce).map_err(|e| io::Error::other(e.to_string()))?;
        let share = format!("Band-{:032x}", u128::from_le_bytes(nonce));
        let (sender, requests) = mpsc::channel(1);
        let (stop, mut shutdown) = oneshot::channel();
        let prefix = format!("/{share}");
        let service = Arc::new(Service {
            host: format!("127.0.0.1:{port}"),
            dav: DavHandler::builder()
                .strip_prefix(&prefix)
                .filesystem(Box::new(Guest(sender)))
                .locksystem(MemLs::new())
                .autoindex(false)
                .build_handler(),
            prefix,
        });
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let listener = {
            let _guard = rt.enter();
            tokio::net::TcpListener::from_std(port_listener)?
        };
        thread::Builder::new()
            .name("band-files".into())
            .spawn(move || {
                rt.block_on(async move {
                    loop {
                        let accepted = tokio::select! {
                            _ = &mut shutdown => break,
                            result = listener.accept() => result,
                        };
                        let Ok((socket, _)) = accepted else { break };
                        let service = service.clone();
                        tokio::spawn(async move {
                            let handler = service_fn(|req| service.handle(req));
                            let _ = http1::Builder::new()
                                .serve_connection(TokioIo::new(socket), handler)
                                .await;
                        });
                    }
                });
            })?;
        Ok(Self {
            port,
            share,
            requests,
            _stop: stop,
        })
    }
}

struct Service {
    host: String,
    prefix: String,
    dav: DavHandler,
}

fn guest_path(uri: &Uri, prefix: &str) -> Option<DavPath> {
    let mut path = DavPath::from_uri(uri).ok()?;
    path.set_prefix(prefix).ok()?;
    Some(path)
}

// DAV may recursively delete an existing COPY destination before calling the
// guest. Check both directions on decoded component boundaries first.
fn disjoint(source: &DavPath, target: &DavPath) -> bool {
    fn contains(parent: &[u8], child: &[u8]) -> bool {
        child
            .strip_prefix(parent)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with(b"/"))
    }
    let source = source
        .as_bytes()
        .strip_suffix(b"/")
        .unwrap_or(source.as_bytes());
    let target = target
        .as_bytes()
        .strip_suffix(b"/")
        .unwrap_or(target.as_bytes());
    !contains(source, target) && !contains(target, source)
}

impl Service {
    async fn handle(&self, req: Request<Incoming>) -> Result<Response<Body>, Infallible> {
        let headers = req.headers();
        let method = req.method().as_str();
        let error = |code| {
            Response::builder()
                .status(code)
                .body(Body::empty())
                .unwrap()
        };
        if headers.get("host").and_then(|h| h.to_str().ok()) != Some(&self.host)
            || headers.contains_key("origin")
            || headers.contains_key("sec-fetch-site")
        {
            return Ok(error(StatusCode::FORBIDDEN));
        }
        // Windows discovers DAV support at the server root before opening the share.
        if req.uri().path() == "/" && method == "OPTIONS" {
            return Ok(Response::builder()
                .header("DAV", "1, 2")
                .header("MS-Author-Via", "DAV")
                .header("Allow", "OPTIONS, PROPFIND")
                .body(Body::empty())
                .unwrap());
        }
        // Reject recursive operations at the virtual root before the DAV handler walks children.
        let allow_root = matches!(method, "OPTIONS" | "PROPFIND" | "HEAD" | "GET");
        let Some(source) = guest_path(req.uri(), &self.prefix) else {
            return Ok(error(StatusCode::NOT_FOUND));
        };
        if !allow_root && source.as_bytes() == b"/" {
            return Ok(error(StatusCode::NOT_FOUND));
        }
        if matches!(method, "MOVE" | "COPY") {
            let dest = headers
                .get("destination")
                .and_then(|h| h.to_str().ok())
                .and_then(|s| s.parse::<Uri>().ok());
            if !dest.is_some_and(|uri| {
                uri.authority().is_none_or(|a| a.as_str() == self.host)
                    && guest_path(&uri, &self.prefix)
                        .is_some_and(|target| disjoint(&source, &target))
            }) {
                return Ok(error(StatusCode::FORBIDDEN));
            }
        }
        let mut result = self.dav.handle(req).await;
        result.headers_mut().insert(
            "Cache-Control",
            hyper::header::HeaderValue::from_static("no-store"),
        );
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{BufRead, BufReader, Write},
        net::TcpStream,
        time::Duration,
    };

    fn status(server: &Server, method: &str, path: &str, extra: &str) -> u16 {
        let mut client = TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, server.port)).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        write!(
            client,
            "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n{extra}Connection: close\r\n\r\n",
            server.port
        )
        .unwrap();
        let mut line = String::new();
        BufReader::new(client).read_line(&mut line).unwrap();
        line.split_whitespace().nth(1).unwrap().parse().unwrap()
    }

    #[test]
    fn only_the_current_share_can_reach_the_guest() {
        let mut first = Server::start().unwrap();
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
        let path = |s: &str| guest_path(&s.parse().unwrap(), "/share").unwrap();
        let from = path("/share/data/%E6%96%87/");
        assert_eq!(from.as_bytes(), "/data/文/".as_bytes());
        assert!(!disjoint(&from, &path("/share/data/%E6%96%87")));
        assert!(disjoint(&from, &path("/share/data/%E6%96%872")));
        assert!(disjoint(&from, &path("/share/other/%E6%96%87")));
    }
}

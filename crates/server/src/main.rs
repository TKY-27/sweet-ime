//! sweet-server: kana-kanji conversion over HTTP, with the API of
//! karukan-server (https://github.com/togatoga/karukan), for programs that
//! are not input methods (SKK clients asking for the readings their
//! dictionaries lack, for one).
//!
//!   sweet-server [DICT] [--listen ADDR] [--zenz MODEL]
//!
//! DICT is the system dictionary. Without it, the server checks $SWEET_IME_DICT,
//! the per-user data directory, its bundled dictionary and the system data directories.
//! It listens on 127.0.0.1:3000 by default. The zenz model is MODEL,
//! $SWEET_ZENZ, or the one installed for
//! Sweet IME (paths::zenz_file()); without one it converts with the
//! dictionary only. Nothing is learned and nothing it is sent is logged.
//!
//!   POST /api/kanji/convert
//!   {"hiragana": "かんじ", "context": "text before it", "num_candidates": 3}
//!   -> {"candidates": ["漢字", "感じ", "幹事"]}
//!
//!   GET /api/health -> {"status": "ok", "server": "sweet-server"}
//!
//! It is no general HTTP server: a request with an Origin (a page in a
//! browser: CSRF), or whose Host is not the loopback while it listens there
//! (DNS rebinding), is refused, and the sizes, the time and the connections
//! are bounded.

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use sweet_engine::{Converter, Dictionary};

/// The default and the bounds of num_candidates, as karukan-server's.
const DEFAULT_CANDIDATES: usize = 1;
const MAX_CANDIDATES: usize = 20;
/// The longest reading, in characters.
const MAX_READING: usize = 256;
/// The end of the context used, in characters.
const MAX_CONTEXT: usize = 256;
/// The largest body and head of a request, in bytes.
const MAX_BODY: usize = 64 << 10;
const MAX_HEAD: usize = 8 << 10;
/// How long to receive a request (including idle time), or write a response.
const TIMEOUT: Duration = Duration::from_secs(10);
/// The answer to `GET /api/health`.
const HEALTH: &str = r#"{"status":"ok","server":"sweet-server"}"#;
/// The most connections served at once.
const MAX_CONNECTIONS: usize = 16;
/// How long, and how much, the rest of a refused request is read before
/// the connection is closed.
const LINGER: Duration = Duration::from_secs(2);
const LINGER_BYTES: usize = 4 * MAX_BODY;

const USAGE: &str = "usage: sweet-server [DICT] [--listen ADDR] [--zenz MODEL]";

#[derive(Deserialize)]
struct Request {
    hiragana: String,
    #[serde(default)]
    context: String,
    #[serde(default)]
    num_candidates: Option<usize>,
}

#[derive(Serialize)]
struct Response {
    candidates: Vec<String>,
}

/// What converts: the converter, or another one in the tests.
trait Convert: Send + Sync {
    fn candidates(&self, reading: &str, context: &str, n: usize) -> Vec<String>;
}

/// The candidates of the converter: the best ones (reranked by the model),
/// then the N-best of the lattice, as `sweet-cli eval` lists them.
impl Convert for Converter {
    fn candidates(&self, reading: &str, context: &str, n: usize) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        let best = self.convert_best(reading, &[], context);
        let more = std::iter::once_with(|| self.convert(reading, &[], n)).flatten();
        for c in best.into_iter().chain(more) {
            let s = c.surface();
            if !out.contains(&s) {
                out.push(s);
            }
            if out.len() == n {
                break;
            }
        }
        out
    }
}

/// The server: what converts, whether it listens on the loopback only
/// (then the Host of a request must be the loopback too), and the
/// connections served.
struct Server {
    conv: Box<dyn Convert>,
    loopback: bool,
    connections: AtomicUsize,
}

fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let mut dict = None;
    let mut listen = "127.0.0.1:3000".to_string();
    let mut zenz = std::env::var_os("SWEET_ZENZ").map(PathBuf::from);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--listen" => listen = args.next().context(USAGE)?,
            "--zenz" => zenz = Some(PathBuf::from(args.next().context(USAGE)?)),
            "-h" | "--help" => {
                println!("{USAGE}");
                return Ok(());
            }
            _ if a.starts_with('-') => bail!(USAGE),
            _ => dict = Some(PathBuf::from(a)),
        }
    }
    let zenz = zenz.or_else(|| sweet_engine::paths::zenz_file().filter(|p| p.is_file()));
    let dict = match dict {
        Some(d) => d,
        None => dictionary_paths()
            .into_iter()
            .find(|p| p.is_file())
            .context("no system.dict found: give its path")?,
    };

    let t = Instant::now();
    let mut conv =
        Converter::new(Dictionary::open(&dict).with_context(|| dict.display().to_string())?);
    if let Some(path) = &zenz {
        let model = sweet_zenz::Zenz::load(path).with_context(|| path.display().to_string())?;
        conv = conv.with_reranker(Box::new(sweet_zenz::ZenzReranker::new(model)));
    }
    // Reranked with the model (when there is one), and nothing learned.
    conv.configure(true, false);
    eprintln!(
        "sweet-server: {} ({} entries), model {}, in {:.2?}",
        dict.display(),
        conv.dictionary().entry_count(),
        zenz.as_ref()
            .map_or("none".into(), |p| p.display().to_string()),
        t.elapsed()
    );

    let listener = TcpListener::bind(&listen).with_context(|| listen.clone())?;
    let addr = listener.local_addr()?;
    let loopback = addr.ip().is_loopback();
    if !loopback {
        eprintln!(
            "sweet-server: warning: listening on {addr}, not the loopback: anyone who can reach it can convert, and the text before each reading comes with it"
        );
    }
    eprintln!("sweet-server: listening on {addr}");
    run(
        listener,
        Arc::new(Server {
            conv: Box::new(conv),
            loopback,
            connections: AtomicUsize::new(0),
        }),
    );
    Ok(())
}

/// Prefer the installed package's dictionary over other system-wide copies.
fn dictionary_paths() -> Vec<PathBuf> {
    let mut v = Vec::new();
    if let Some(p) = std::env::var_os("SWEET_IME_DICT") {
        v.push(PathBuf::from(p));
    }
    if let Some(d) = sweet_engine::paths::data_dir() {
        v.push(d.join("system.dict"));
    }
    if let Some(dir) = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(PathBuf::from))
    {
        v.push(dir.join("system.dict"));
        #[cfg(target_os = "linux")]
        v.push(dir.join("../share/sweet-ime/system.dict"));
        #[cfg(target_os = "macos")]
        v.push(dir.join("../../../system.dict"));
    }
    #[cfg(unix)]
    {
        let dirs =
            std::env::var("XDG_DATA_DIRS").unwrap_or_else(|_| "/usr/local/share:/usr/share".into());
        for d in dirs.split(':').filter(|d| !d.is_empty()) {
            v.push(PathBuf::from(d).join("sweet-ime").join("system.dict"));
        }
    }
    v
}

/// Serves the connections of listener, each in a thread, MAX_CONNECTIONS
/// at once. As many more are answered 503; past them, they are closed.
fn run(listener: TcpListener, server: Arc<Server>) {
    for stream in listener.incoming() {
        let Ok(mut stream) = stream else { continue };
        let n = server.connections.fetch_add(1, Ordering::SeqCst);
        if n >= 2 * MAX_CONNECTIONS {
            // Not even told that it is busy.
            server.connections.fetch_sub(1, Ordering::SeqCst);
            continue;
        }
        let server = Arc::clone(&server);
        std::thread::spawn(move || {
            if n >= MAX_CONNECTIONS {
                let _ = stream.set_write_timeout(Some(TIMEOUT));
                if respond(&mut stream, 503, r#"{"error":"busy"}"#, true).is_ok() {
                    if let Ok(input) = stream.try_clone() {
                        linger(&stream, &mut TimedReader::new(input, LINGER));
                    }
                }
            } else if let Err(e) = serve(&server, stream) {
                // Only that the connection failed, not what it was sent.
                eprintln!("sweet-server: a connection: {}", e.kind());
            }
            server.connections.fetch_sub(1, Ordering::SeqCst);
        });
    }
}

/// The head of a request.
struct Head {
    method: String,
    path: String,
    host: Option<String>,
    origin: bool,
    length: Option<usize>,
    chunked: bool,
    close: bool,
}

struct TimedReader {
    stream: TcpStream,
    deadline: Instant,
}

impl TimedReader {
    fn new(stream: TcpStream, timeout: Duration) -> Self {
        Self {
            stream,
            deadline: Instant::now() + timeout,
        }
    }

    fn reset(&mut self, timeout: Duration) {
        self.deadline = Instant::now() + timeout;
    }
}

impl Read for TimedReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let remaining = self.deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        // Windows rounds sub-millisecond socket timeouts down to zero.
        self.stream
            .set_read_timeout(Some(remaining.max(Duration::from_millis(1))))?;
        self.stream.read(buf)
    }
}

/// Serves the requests of one connection, kept alive as HTTP/1.1 does,
/// until it is closed, silent for TIMEOUT, or a request is refused.
fn serve(server: &Server, stream: TcpStream) -> std::io::Result<()> {
    stream.set_write_timeout(Some(TIMEOUT))?;
    // Each answer is one write: not held back for the ACK of the last one
    // (Nagle), which the client delays when it keeps the connection.
    stream.set_nodelay(true)?;
    let mut out = stream.try_clone()?;
    let mut r = BufReader::new(TimedReader::new(stream, TIMEOUT));
    loop {
        r.get_mut().reset(TIMEOUT);
        let (status, error) = match refusal(server, &mut r) {
            Ok(Some(head)) => {
                let length = head.length.unwrap_or(0);
                let mut body = vec![0; length];
                match r.read_exact(&mut body) {
                    Ok(()) => {
                        let (status, text) =
                            route(server.conv.as_ref(), &head.method, &head.path, &body);
                        respond(&mut out, status, &text, head.close)?;
                        if head.close {
                            return Ok(());
                        }
                        continue;
                    }
                    Err(e)
                        if matches!(
                            e.kind(),
                            io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                        ) =>
                    {
                        (408, "request timed out")
                    }
                    Err(e) => return Err(e),
                }
            }
            Ok(None) => return Ok(()),
            Err(refused) => refused,
        };
        respond(&mut out, status, &format!(r#"{{"error":"{error}"}}"#), true)?;
        r.get_mut().reset(LINGER);
        linger(&out, &mut r);
        return Ok(());
    }
}

/// Reads the head of the next request: None at the end of the
/// connection, the status and the error to refuse it with.
fn refusal(server: &Server, r: &mut impl BufRead) -> Result<Option<Head>, (u16, &'static str)> {
    let head = match read_head(r) {
        Ok(Some(h)) => h,
        Ok(None) => return Ok(None),
        Err(status) => return Err((status, "bad request")),
    };
    if head.chunked {
        return Err((501, "no chunked bodies"));
    }
    let host_ok = match &head.host {
        Some(h) => !server.loopback || is_loopback_host(h),
        None => false,
    };
    if head.origin || !host_ok {
        return Err((403, "forbidden"));
    }
    match (head.method.as_str(), head.length) {
        ("POST", None) => Err((411, "no Content-Length")),
        (_, Some(n)) if n > MAX_BODY => Err((413, "too large")),
        _ => Ok(Some(head)),
    }
}

/// Closes a connection whose request was not read to its end. Closed with
/// data unread, the connection is reset, and the client may lose the
/// answer before it reads it, as it does on Windows. So it stops writing,
/// and reads what is still sent for a moment, as long as LINGER_BYTES.
fn linger(stream: &TcpStream, r: &mut impl Read) {
    let _ = stream.shutdown(Shutdown::Write);
    let end = Instant::now() + LINGER;
    let mut buf = [0; 4096];
    let mut left = LINGER_BYTES;
    while left > 0 && Instant::now() < end {
        let len = left.min(buf.len());
        match r.read(&mut buf[..len]) {
            Ok(0) | Err(_) => break,
            Ok(n) => left -= n,
        }
    }
}

/// Reads the head of a request: None at the end of the connection, the
/// status to refuse it with when it is none or too large.
fn read_head(r: &mut impl BufRead) -> Result<Option<Head>, u16> {
    let mut size = 0;
    let mut line = || -> Result<Option<String>, u16> {
        let mut buf = Vec::new();
        // One more than what is left: past it, the head is too large.
        let n = r
            .take((MAX_HEAD - size + 1) as u64)
            .read_until(b'\n', &mut buf)
            .map_err(|_| 408u16)?;
        size += n;
        if size > MAX_HEAD {
            return Err(431);
        }
        if n == 0 {
            return Ok(None);
        }
        let s = String::from_utf8(buf).map_err(|_| 400u16)?;
        Ok(Some(s.trim_end().to_string()))
    };
    let mut first = String::new();
    while first.is_empty() {
        match line()? {
            Some(l) => first = l,
            None => return Ok(None),
        }
    }
    let mut parts = first.split(' ');
    let mut head = Head {
        method: parts.next().unwrap_or("").to_string(),
        path: parts.next().unwrap_or("").to_string(),
        host: None,
        origin: false,
        length: None,
        chunked: false,
        close: parts.next() == Some("HTTP/1.0"),
    };
    loop {
        let Some(h) = line()? else { return Err(400) };
        if h.is_empty() {
            return Ok(Some(head));
        }
        let Some((name, value)) = h.split_once(':') else {
            return Err(400);
        };
        let value = value.trim();
        match name.to_ascii_lowercase().as_str() {
            "host" => head.host = Some(value.to_string()),
            "origin" => head.origin = true,
            "content-length" => head.length = Some(value.parse().map_err(|_| 400u16)?),
            "transfer-encoding" => head.chunked = true,
            "connection" => head.close = value.eq_ignore_ascii_case("close"),
            _ => {}
        }
    }
}

/// Is host (of the Host header) the loopback: localhost, 127.0.0.1 or
/// [::1], with a port or not?
fn is_loopback_host(host: &str) -> bool {
    let name = match host.strip_prefix('[') {
        Some(rest) => rest.split(']').next().unwrap_or(""),
        None => host.rsplit_once(':').map_or(host, |(n, _)| n),
    };
    name.eq_ignore_ascii_case("localhost")
        || name
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

/// The status and the JSON of a request.
fn route(conv: &dyn Convert, method: &str, path: &str, body: &[u8]) -> (u16, String) {
    match (method, path) {
        ("POST", "/api/kanji/convert") => match serde_json::from_slice::<Request>(body) {
            Ok(req) => match candidates(conv, &req) {
                Some(candidates) => (
                    200,
                    serde_json::to_string(&Response { candidates }).unwrap_or_default(),
                ),
                None => (400, r#"{"error":"the reading is too long"}"#.to_string()),
            },
            // Not the error of serde: it may quote the request.
            Err(_) => (400, r#"{"error":"not a request of the API"}"#.to_string()),
        },
        // `server` tells this server from others with the same API.
        ("GET", "/api/health") => (200, HEALTH.to_string()),
        _ => (404, r#"{"error":"not found"}"#.to_string()),
    }
}

/// The candidates of a request, None for a reading too long.
fn candidates(conv: &dyn Convert, req: &Request) -> Option<Vec<String>> {
    if req.hiragana.chars().count() > MAX_READING {
        return None;
    }
    if req.hiragana.is_empty() {
        return Some(Vec::new());
    }
    let n = req
        .num_candidates
        .unwrap_or(DEFAULT_CANDIDATES)
        .clamp(1, MAX_CANDIDATES);
    let skip = req.context.chars().count().saturating_sub(MAX_CONTEXT);
    let context = req
        .context
        .char_indices()
        .nth(skip)
        .map_or("", |(i, _)| &req.context[i..]);
    let mut cs = conv.candidates(&req.hiragana, context, n);
    cs.truncate(n);
    Some(cs)
}

fn respond(out: &mut TcpStream, status: u16, body: &str, close: bool) -> std::io::Result<()> {
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        408 => "Request Timeout",
        411 => "Length Required",
        413 => "Payload Too Large",
        431 => "Request Header Fields Too Large",
        501 => "Not Implemented",
        503 => "Service Unavailable",
        _ => "Error",
    };
    // In one write: the head and the body.
    let answer = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n{}\r\n{body}",
        body.len(),
        if close { "Connection: close\r\n" } else { "" }
    );
    out.write_all(answer.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// A converter that gives "候補1".."候補n" and keeps what it was asked.
    #[derive(Default)]
    struct Fake {
        asked: Mutex<Vec<(String, String, usize)>>,
    }

    impl Convert for Fake {
        fn candidates(&self, reading: &str, context: &str, n: usize) -> Vec<String> {
            self.asked
                .lock()
                .unwrap()
                .push((reading.to_string(), context.to_string(), n));
            (1..=n + 5).map(|i| format!("候補{i}")).collect()
        }
    }

    /// A server of a Fake on the loopback (or another one), and its port.
    fn start(loopback: bool) -> (Arc<Server>, u16) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = Arc::new(Server {
            conv: Box::new(Fake::default()),
            loopback,
            connections: AtomicUsize::new(0),
        });
        let s = Arc::clone(&server);
        std::thread::spawn(move || run(listener, s));
        (server, port)
    }

    /// Sends the requests on one connection, and gives the status and the
    /// body of each answer, until the server closes it.
    fn ask(port: u16, requests: &[String]) -> Vec<(u16, String)> {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut r = BufReader::new(stream.try_clone().unwrap());
        let mut out = Vec::new();
        for req in requests {
            // Not reset when it is refused: the answer could be lost.
            stream.write_all(req.as_bytes()).unwrap();
            let mut line = String::new();
            if r.read_line(&mut line).unwrap() == 0 {
                break;
            }
            let status = line.split(' ').nth(1).unwrap().parse().unwrap();
            let mut length = 0;
            loop {
                let mut h = String::new();
                r.read_line(&mut h).unwrap();
                if h.trim_end().is_empty() {
                    break;
                }
                if let Some(v) = h.to_ascii_lowercase().strip_prefix("content-length:") {
                    length = v.trim().parse().unwrap();
                }
            }
            let mut body = vec![0; length];
            r.read_exact(&mut body).unwrap();
            out.push((status, String::from_utf8(body).unwrap()));
        }
        out
    }

    fn post(body: &str, headers: &str) -> String {
        format!(
            "POST /api/kanji/convert HTTP/1.1\r\nHost: 127.0.0.1\r\n{headers}Content-Length: {}\r\n\r\n{body}",
            body.len()
        )
    }

    fn get(path: &str, host: &str) -> String {
        format!("GET {path} HTTP/1.1\r\nHost: {host}\r\n\r\n")
    }

    fn statuses(answers: &[(u16, String)]) -> Vec<u16> {
        answers.iter().map(|a| a.0).collect()
    }

    #[test]
    fn expired_request_deadline_can_be_reset_for_the_next_request() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (stream, _) = listener.accept().unwrap();
        let mut reader = TimedReader::new(stream, Duration::ZERO);
        client.write_all(b"x").unwrap();
        let mut byte = [0];
        assert_eq!(
            reader.read(&mut byte).unwrap_err().kind(),
            io::ErrorKind::TimedOut
        );
        reader.reset(TIMEOUT);
        reader.read_exact(&mut byte).unwrap();
        assert_eq!(&byte, b"x");
    }

    #[test]
    fn serves_the_api_of_karukan_server_on_a_kept_connection() {
        let (_, port) = start(true);
        let answers = ask(
            port,
            &[
                post(r#"{"hiragana":"かんじ","num_candidates":3}"#, ""),
                // Its fields that it does not use are taken.
                post(
                    r#"{"hiragana":"かんじ","model":"x","beam_search_type":"d1_greedy"}"#,
                    "",
                ),
                get("/api/health", "localhost:3000"),
                get("/nothing", "[::1]:3000"),
                post("{bad", ""),
                post(r#"{"hiragana":"かんじ"}"#, ""),
            ],
        );
        assert_eq!(
            statuses(&answers),
            [200, 200, 200, 404, 400, 200],
            "{answers:?}"
        );
        assert_eq!(answers[0].1, r#"{"candidates":["候補1","候補2","候補3"]}"#);
        // One by default, as karukan-server.
        assert_eq!(answers[1].1, r#"{"candidates":["候補1"]}"#);
        assert_eq!(answers[2].1, r#"{"status":"ok","server":"sweet-server"}"#);
        // The error does not quote the request.
        assert!(!answers[4].1.contains("bad"), "{}", answers[4].1);
    }

    #[test]
    fn bounds_the_candidates_the_reading_and_the_context() {
        let fake = Fake::default();
        let req = |hiragana: &str, context: &str, n: Option<usize>| Request {
            hiragana: hiragana.to_string(),
            context: context.to_string(),
            num_candidates: n,
        };
        assert_eq!(candidates(&fake, &req("あ", "", Some(0))).unwrap().len(), 1);
        assert_eq!(
            candidates(&fake, &req("あ", "", Some(1000))).unwrap().len(),
            MAX_CANDIDATES
        );
        assert!(candidates(&fake, &req("", "", Some(3))).unwrap().is_empty());
        assert!(candidates(&fake, &req(&"あ".repeat(MAX_READING + 1), "", None)).is_none());
        let long = format!("{}末尾", "前".repeat(MAX_CONTEXT));
        candidates(&fake, &req("あ", &long, None)).unwrap();
        let asked = fake.asked.lock().unwrap();
        let context = &asked.last().unwrap().1;
        assert_eq!(context.chars().count(), MAX_CONTEXT);
        assert!(context.ends_with("末尾"));
    }

    #[test]
    fn refuses_browsers_other_hosts_and_large_requests() {
        let (_, port) = start(true);
        let cases = [
            // A page in a browser (CSRF).
            post(r#"{"hiragana":"かんじ"}"#, "Origin: https://example.com\r\n"),
            // DNS rebinding: a name that is not the loopback.
            get("/api/health", "evil.example:3000"),
            get("/api/health", "127.0.0.1.evil.example"),
            // No Host.
            "GET /api/health HTTP/1.1\r\n\r\n".to_string(),
            // No length, chunked, too large.
            "POST /api/kanji/convert HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n".to_string(),
            "POST /api/kanji/convert HTTP/1.1\r\nHost: 127.0.0.1\r\nTransfer-Encoding: chunked\r\n\r\n".to_string(),
            format!("POST /api/kanji/convert HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: {}\r\n\r\n", MAX_BODY + 1),
            format!("GET /api/health HTTP/1.1\r\nHost: 127.0.0.1\r\nX: {}\r\n\r\n", "x".repeat(MAX_HEAD)),
        ];
        let want = [403, 403, 403, 403, 411, 501, 413, 431];
        for (req, want) in cases.iter().zip(want) {
            // Each refused, and the connection closed: nothing more is
            // answered on it.
            let answers = ask(port, &[req.clone(), get("/api/health", "127.0.0.1")]);
            assert_eq!(statuses(&answers), [want], "{req:?}");
        }
        // Another Host is taken when it listens on another address.
        let (_, port) = start(false);
        assert_eq!(
            statuses(&ask(port, &[get("/api/health", "192.0.2.1:3000")])),
            [200]
        );
        assert_eq!(
            statuses(&ask(
                port,
                &[post(r#"{"hiragana":"か"}"#, "Origin: null\r\n")]
            )),
            [403]
        );
    }

    #[test]
    fn answers_busy_past_the_connections() {
        let (server, port) = start(true);
        server.connections.store(MAX_CONNECTIONS, Ordering::SeqCst);
        assert_eq!(
            statuses(&ask(port, &[get("/api/health", "127.0.0.1")])),
            [503]
        );
        // Not store(0): the busy connection may not have ended yet.
        server
            .connections
            .fetch_sub(MAX_CONNECTIONS, Ordering::SeqCst);
        assert_eq!(
            statuses(&ask(port, &[get("/api/health", "127.0.0.1")])),
            [200]
        );
    }

    #[test]
    fn loopback_hosts() {
        for h in [
            "localhost",
            "LOCALHOST:3000",
            "127.0.0.1",
            "127.0.0.1:3000",
            "[::1]",
            "[::1]:3000",
            "127.1.2.3",
        ] {
            assert!(is_loopback_host(h), "{h}");
        }
        for h in [
            "",
            "example.com",
            "192.168.0.1:3000",
            "localhost.example",
            "[::2]:3000",
        ] {
            assert!(!is_loopback_host(h), "{h}");
        }
    }

    /// The converter of data/system.dict, or None (the test is skipped)
    /// without it.
    fn converter() -> Option<Converter> {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../data/system.dict");
        if !path.is_file() {
            eprintln!("skipped: no {}", path.display());
            return None;
        }
        let conv = Converter::new(Dictionary::open(&path).ok()?);
        conv.configure(true, false);
        Some(conv)
    }

    #[test]
    fn converter_gives_distinct_candidates() {
        let Some(conv) = converter() else { return };
        let cs = conv.candidates("かんじ", "", 5);
        assert!(cs.len() <= 5 && cs.contains(&"漢字".to_string()), "{cs:?}");
        let distinct: std::collections::HashSet<_> = cs.iter().collect();
        assert_eq!(distinct.len(), cs.len(), "{cs:?}");
    }
}

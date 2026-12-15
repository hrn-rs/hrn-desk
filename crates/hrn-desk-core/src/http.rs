//! Minimal HTTP/1.1 client for the daemon's loopback socket: one request per connection,
//! `Content-Length` and chunked bodies, and an incremental SSE reader for event streams.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

#[derive(Debug)]
pub struct HttpResponse {
    pub status: u16,
    pub body: Vec<u8>,
    pub content_type: Option<String>,
    /// The body was cut at the caller's byte limit.
    pub truncated: bool,
}

#[derive(Debug)]
pub enum HttpError {
    Io(std::io::Error),
    Protocol(String),
    /// Non-2xx with a body the daemon did not type (0.1.0, or not JSON).
    Status(u16, String),
    /// Non-2xx with a `typed_errors` body: `{"error": message, "code": code}`.
    Api {
        status: u16,
        code: String,
        message: String,
    },
}

impl HttpError {
    pub fn status(&self) -> Option<u16> {
        match self {
            Self::Status(status, _) | Self::Api { status, .. } => Some(*status),
            Self::Io(_) | Self::Protocol(_) => None,
        }
    }

    /// The daemon's error `code`, when it sent one.
    pub fn code(&self) -> Option<&str> {
        match self {
            Self::Api { code, .. } => Some(code),
            _ => None,
        }
    }
}

impl std::fmt::Display for HttpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(err) => write!(f, "io: {err}"),
            Self::Protocol(msg) => write!(f, "protocol: {msg}"),
            Self::Status(code, body) => write!(f, "HTTP {code}: {body}"),
            Self::Api {
                status,
                code,
                message,
            } => write!(f, "{message} (HTTP {status} {code})"),
        }
    }
}

#[derive(serde::Deserialize)]
struct TypedErrorBody {
    error: String,
    code: String,
}

/// Error for a non-2xx response: typed when the body carries a `code`, raw text otherwise.
pub fn status_error(status: u16, body: &[u8]) -> HttpError {
    match serde_json::from_slice::<TypedErrorBody>(body) {
        Ok(typed) => HttpError::Api {
            status,
            code: typed.code,
            message: typed.error,
        },
        Err(_) => HttpError::Status(
            status,
            String::from_utf8_lossy(body).chars().take(300).collect(),
        ),
    }
}

impl std::error::Error for HttpError {}

impl From<std::io::Error> for HttpError {
    fn from(err: std::io::Error) -> Self {
        Self::Io(err)
    }
}

pub struct Head {
    pub status: u16,
    pub chunked: bool,
    pub content_length: Option<usize>,
    pub content_type: Option<String>,
}

/// The daemon only listens on loopback, and every request carries its bearer token, so an
/// address from a run file or `--addr` that points anywhere else is refused before connecting.
pub fn loopback_addr(addr: &str) -> Result<SocketAddr, String> {
    let parsed: SocketAddr = addr
        .parse()
        .map_err(|_| format!("daemon address {addr:?} is not an IP:port"))?;
    if !parsed.ip().to_canonical().is_loopback() {
        return Err(format!(
            "daemon address {addr} is not a loopback address; refusing to send the daemon token there"
        ));
    }
    Ok(parsed)
}

fn connect(addr: &str, timeout: Option<Duration>) -> Result<TcpStream, HttpError> {
    let addr = loopback_addr(addr).map_err(HttpError::Protocol)?;
    let stream = TcpStream::connect(addr)?;
    stream.set_nodelay(true)?;
    stream.set_read_timeout(timeout)?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;
    Ok(stream)
}

fn write_request(
    stream: &mut TcpStream,
    method: &str,
    addr: &str,
    path: &str,
    token: &str,
    accept: &str,
    body: Option<&[u8]>,
) -> Result<(), HttpError> {
    let mut req = format!(
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\nAccept: {accept}\r\nConnection: close\r\n"
    );
    if let Some(body) = body {
        req.push_str(&format!(
            "Content-Type: application/json\r\nContent-Length: {}\r\n",
            body.len()
        ));
    }
    req.push_str("\r\n");
    stream.write_all(req.as_bytes())?;
    if let Some(body) = body {
        stream.write_all(body)?;
    }
    stream.flush()?;
    Ok(())
}

pub fn read_head(reader: &mut impl BufRead) -> Result<Head, HttpError> {
    let mut line = String::new();
    reader.read_line(&mut line)?;
    let status = line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or_else(|| HttpError::Protocol(format!("bad status line {line:?}")))?;
    let mut chunked = false;
    let mut content_length = None;
    let mut content_type = None;
    loop {
        line.clear();
        if reader.read_line(&mut line)? == 0 {
            return Err(HttpError::Protocol("eof in headers".into()));
        }
        let trimmed = line.trim_end();
        if trimmed.is_empty() {
            break;
        }
        if let Some((name, value)) = trimmed.split_once(':') {
            let value = value.trim();
            if name.eq_ignore_ascii_case("transfer-encoding") {
                chunked = value.to_ascii_lowercase().contains("chunked");
            } else if name.eq_ignore_ascii_case("content-length") {
                content_length = value.parse().ok();
            } else if name.eq_ignore_ascii_case("content-type") {
                content_type = Some(value.to_owned());
            }
        }
    }
    Ok(Head {
        status,
        chunked,
        content_length,
        content_type,
    })
}

/// A [`BufRead`] that can expose bytes already buffered in memory without issuing
/// a blocking read on the underlying transport.
pub trait BufferedRead: BufRead {
    fn buffered(&self) -> &[u8];
}

impl<R: Read> BufferedRead for BufReader<R> {
    fn buffered(&self) -> &[u8] {
        self.buffer()
    }
}

impl BufferedRead for &[u8] {
    fn buffered(&self) -> &[u8] {
        self
    }
}

impl<T: AsRef<[u8]>> BufferedRead for std::io::Cursor<T> {
    fn buffered(&self) -> &[u8] {
        let slice = self.get_ref().as_ref();
        let pos = (self.position() as usize).min(slice.len());
        &slice[pos..]
    }
}

impl<R: BufferedRead + ?Sized> BufferedRead for &mut R {
    fn buffered(&self) -> &[u8] {
        (**self).buffered()
    }
}

/// Decodes a chunked body as it arrives, coalescing consecutive chunks that are already
/// buffered in memory without ever blocking once at least one byte has been read.
pub struct ChunkedReader<R> {
    inner: R,
    remaining: usize,
    done: bool,
}

impl<R: BufferedRead> ChunkedReader<R> {
    pub fn new(inner: R) -> Self {
        Self {
            inner,
            remaining: 0,
            done: false,
        }
    }

    fn read_next_chunk_size_blocking(&mut self) -> std::io::Result<Option<usize>> {
        let mut line = String::new();
        loop {
            line.clear();
            if self.inner.read_line(&mut line)? == 0 {
                self.done = true;
                return Ok(None);
            }
            let size_text = line.trim().split(';').next().unwrap_or("");
            if size_text.is_empty() {
                // CRLF that terminates the previous chunk.
                continue;
            }
            let size = usize::from_str_radix(size_text, 16)
                .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
            if size == 0 {
                self.done = true;
                return Ok(None);
            }
            return Ok(Some(size));
        }
    }
}

impl<R: BufferedRead> Read for ChunkedReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.done || buf.is_empty() {
            return Ok(0);
        }
        if self.remaining == 0 {
            let Some(size) = self.read_next_chunk_size_blocking()? else {
                return Ok(0);
            };
            self.remaining = size;
        }
        let max = buf.len().min(self.remaining);
        let first = self.inner.read(&mut buf[..max])?;
        if first == 0 {
            self.done = true;
            return Ok(0);
        }
        self.remaining -= first;
        let mut total_read = first;

        // Drain any additional chunks already sitting in `inner`'s buffer without
        // issuing another blocking read on the underlying socket.
        while total_read < buf.len() && !self.done {
            if self.remaining == 0 {
                let avail = self.inner.buffered();
                let Some(nl) = avail.iter().position(|&b| b == b'\n') else {
                    break;
                };
                let Ok(line) = std::str::from_utf8(&avail[..=nl]) else {
                    // Defer framing error to the next read() so already-read bytes are delivered.
                    break;
                };
                let size_text = line.trim().split(';').next().unwrap_or("");
                let parsed = if size_text.is_empty() {
                    None
                } else {
                    let Ok(size) = usize::from_str_radix(size_text, 16) else {
                        break;
                    };
                    Some(size)
                };
                self.inner.consume(nl + 1);
                match parsed {
                    None => continue,
                    Some(0) => {
                        self.done = true;
                        break;
                    }
                    Some(size) => self.remaining = size,
                }
            }
            let avail = self.inner.buffered();
            if avail.is_empty() {
                break;
            }
            let n = avail.len().min(self.remaining).min(buf.len() - total_read);
            buf[total_read..total_read + n].copy_from_slice(&avail[..n]);
            self.inner.consume(n);
            self.remaining -= n;
            total_read += n;
        }

        Ok(total_read)
    }
}

const READ_TIMEOUT: Duration = Duration::from_secs(10);

pub fn request(
    addr: &str,
    token: &str,
    method: &str,
    path: &str,
    body: Option<&[u8]>,
) -> Result<HttpResponse, HttpError> {
    request_with_timeout(addr, token, method, path, body, READ_TIMEOUT)
}

/// [`request`] for a long-poll, which may hold the answer back for up to `read_timeout`.
pub fn request_with_timeout(
    addr: &str,
    token: &str,
    method: &str,
    path: &str,
    body: Option<&[u8]>,
    read_timeout: Duration,
) -> Result<HttpResponse, HttpError> {
    send(
        addr,
        token,
        method,
        path,
        "application/json",
        body,
        usize::MAX,
        read_timeout,
    )
}

/// GET that keeps at most `max_bytes` of the body and drops the connection after that.
pub fn get_bounded(
    addr: &str,
    token: &str,
    path: &str,
    accept: &str,
    max_bytes: usize,
) -> Result<HttpResponse, HttpError> {
    send(
        addr,
        token,
        "GET",
        path,
        accept,
        None,
        max_bytes,
        READ_TIMEOUT,
    )
}

#[allow(clippy::too_many_arguments)]
fn send(
    addr: &str,
    token: &str,
    method: &str,
    path: &str,
    accept: &str,
    body: Option<&[u8]>,
    max_bytes: usize,
    read_timeout: Duration,
) -> Result<HttpResponse, HttpError> {
    let mut stream = connect(addr, Some(read_timeout))?;
    write_request(&mut stream, method, addr, path, token, accept, body)?;
    let mut reader = BufReader::new(stream);
    let head = read_head(&mut reader)?;
    let limit = max_bytes.saturating_add(1) as u64;
    let mut body = Vec::new();
    if head.chunked {
        ChunkedReader::new(reader)
            .take(limit)
            .read_to_end(&mut body)?;
    } else if let Some(len) = head.content_length {
        reader.take(limit.min(len as u64)).read_to_end(&mut body)?;
        if body.len() < len.min(max_bytes) {
            return Err(HttpError::Protocol("short body".into()));
        }
    } else {
        reader.take(limit).read_to_end(&mut body)?;
    }
    let truncated =
        body.len() > max_bytes || head.content_length.is_some_and(|len| len > max_bytes);
    body.truncate(max_bytes);
    if !(200..300).contains(&head.status) {
        return Err(status_error(head.status, &body));
    }
    Ok(HttpResponse {
        status: head.status,
        body,
        content_type: head.content_type,
        truncated,
    })
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SseEvent {
    pub id: Option<String>,
    pub event: Option<String>,
    pub data: String,
}

/// Incremental `text/event-stream` parser.
#[derive(Default)]
pub struct SseParser {
    line: Vec<u8>,
    current: SseEvent,
    has_data: bool,
}

impl SseParser {
    pub fn feed(&mut self, mut bytes: &[u8], out: &mut Vec<SseEvent>) {
        while let Some(nl) = bytes.iter().position(|&b| b == b'\n') {
            let chunk = &bytes[..nl];
            bytes = &bytes[nl + 1..];
            if self.line.is_empty() {
                let trimmed = chunk.strip_suffix(b"\r").unwrap_or(chunk);
                let line = String::from_utf8_lossy(trimmed);
                self.line_done(&line, out);
            } else {
                self.line.extend_from_slice(chunk);
                let raw = self.line.strip_suffix(b"\r").unwrap_or(&self.line);
                let line = String::from_utf8_lossy(raw).into_owned();
                self.line.clear();
                self.line_done(&line, out);
            }
        }
        if !bytes.is_empty() {
            self.line.extend_from_slice(bytes);
        }
    }

    fn line_done(&mut self, line: &str, out: &mut Vec<SseEvent>) {
        if line.is_empty() {
            if self.has_data {
                out.push(std::mem::take(&mut self.current));
            } else {
                self.current = SseEvent::default();
            }
            self.has_data = false;
            return;
        }
        if line.starts_with(':') {
            return;
        }
        let (field, value) = match line.split_once(':') {
            Some((f, v)) => (f, v.strip_prefix(' ').unwrap_or(v)),
            None => (line, ""),
        };
        match field {
            "id" => self.current.id = Some(value.to_owned()),
            "event" => self.current.event = Some(value.to_owned()),
            "data" => {
                if self.has_data {
                    self.current.data.push('\n');
                }
                self.current.data.push_str(value);
                self.has_data = true;
            }
            _ => {}
        }
    }
}

/// Opens an SSE stream and calls `on_event` for every event until the stream ends, the
/// callback returns `false`, or an error occurs. `socket_slot` receives a clone of the socket
/// so another thread can shut it down.
pub fn stream_sse(
    addr: &str,
    token: &str,
    path: &str,
    socket_slot: Option<&std::sync::Mutex<Option<TcpStream>>>,
    mut on_event: impl FnMut(SseEvent) -> bool,
) -> Result<(), HttpError> {
    stream_sse_batches(addr, token, path, socket_slot, |events| {
        events.into_iter().all(&mut on_event)
    })
}

const SSE_BUF_BYTES: usize = 64 * 1024;

/// Like [`stream_sse`], but hands over every event decoded from one socket read at once, so
/// a caller can batch without ever holding an event back until the next read.
pub fn stream_sse_batches(
    addr: &str,
    token: &str,
    path: &str,
    socket_slot: Option<&std::sync::Mutex<Option<TcpStream>>>,
    mut on_batch: impl FnMut(Vec<SseEvent>) -> bool,
) -> Result<(), HttpError> {
    let mut stream = connect(addr, Some(Duration::from_secs(45)))?;
    if let Some(slot) = socket_slot
        && let Ok(mut guard) = slot.lock()
    {
        *guard = stream.try_clone().ok();
    }
    write_request(
        &mut stream,
        "GET",
        addr,
        path,
        token,
        "text/event-stream",
        None,
    )?;
    let mut reader = BufReader::with_capacity(SSE_BUF_BYTES, stream);
    let head = read_head(&mut reader)?;
    if !(200..300).contains(&head.status) {
        return Err(HttpError::Status(head.status, path.to_owned()));
    }
    let mut body: Box<dyn Read> = if head.chunked {
        Box::new(ChunkedReader::new(reader))
    } else {
        Box::new(reader)
    };
    let mut parser = SseParser::default();
    let mut buf = vec![0u8; SSE_BUF_BYTES];
    let mut events = Vec::new();
    loop {
        let n = body.read(&mut buf)?;
        if n == 0 {
            return Ok(());
        }
        parser.feed(&buf[..n], &mut events);
        if !events.is_empty() && !on_batch(std::mem::take(&mut events)) {
            return Ok(());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunked_body_decodes_across_chunks() {
        let raw = b"4\r\nWiki\r\n6\r\npedia \r\nE\r\nin \r\n\r\nchunks.\r\n0\r\n\r\n";
        let mut out = String::new();
        ChunkedReader::new(&raw[..])
            .read_to_string(&mut out)
            .unwrap();
        assert_eq!(out, "Wikipedia in \r\n\r\nchunks.");
    }

    #[test]
    fn sse_parser_handles_split_frames_and_comments() {
        let mut parser = SseParser::default();
        let mut out = Vec::new();
        parser.feed(b": keepalive\n\nid: 7\nevent: tab\nda", &mut out);
        assert!(out.is_empty());
        parser.feed(
            b"ta: {\"a\":1}\r\n\r\nevent: mux\ndata: x\ndata: y\n\n",
            &mut out,
        );
        assert_eq!(
            out,
            vec![
                SseEvent {
                    id: Some("7".into()),
                    event: Some("tab".into()),
                    data: "{\"a\":1}".into()
                },
                SseEvent {
                    id: None,
                    event: Some("mux".into()),
                    data: "x\ny".into()
                }
            ]
        );
    }

    #[test]
    fn only_loopback_addresses_are_accepted() {
        for ok in [
            "127.0.0.1:11399",
            "127.8.9.10:1",
            "[::1]:11399",
            "[::ffff:127.0.0.1]:1",
        ] {
            assert!(loopback_addr(ok).is_ok(), "{ok}");
        }
        for bad in [
            "10.0.0.5:11399",
            "0.0.0.0:11399",
            "[::]:11399",
            "[2001:db8::1]:11399",
            "[::ffff:10.0.0.5]:1",
            "localhost:11399",
            "evil.example:80",
            "127.0.0.1",
            "",
        ] {
            assert!(loopback_addr(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_remote_address_never_gets_the_token() {
        let err = request("192.0.2.1:11399", "secret", "GET", "/v1/health", None).unwrap_err();
        assert!(
            matches!(&err, HttpError::Protocol(msg) if msg.contains("not a loopback address")),
            "{err}"
        );
        let err = stream_sse_batches("192.0.2.1:11399", "secret", "/v1/events", None, |_| true)
            .unwrap_err();
        assert!(matches!(err, HttpError::Protocol(_)), "{err}");
    }

    fn serve_once(response: &'static [u8]) -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        std::thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let mut seen = Vec::new();
            let mut buf = [0u8; 1024];
            while !seen.windows(4).any(|w| w == b"\r\n\r\n") {
                match sock.read(&mut buf) {
                    Ok(0) | Err(_) => return,
                    Ok(n) => seen.extend_from_slice(&buf[..n]),
                }
            }
            let _ = sock.write_all(response);
            // Closing with unread input resets the connection on Windows; let the client hang up.
            let _ = sock.shutdown(std::net::Shutdown::Write);
            let _ = sock.read(&mut buf);
        });
        addr
    }

    #[test]
    fn bounded_get_cuts_the_body_and_keeps_the_mime() {
        let addr = serve_once(
            b"HTTP/1.1 200 OK\r\nContent-Type: text/x-diff; charset=utf-8\r\nContent-Length: 10\r\n\r\n0123456789",
        );
        let resp = get_bounded(&addr, "t", "/a", "*/*", 4).unwrap();
        assert_eq!(resp.body, b"0123");
        assert!(resp.truncated);
        assert_eq!(
            resp.content_type.as_deref(),
            Some("text/x-diff; charset=utf-8")
        );
        let addr = serve_once(b"HTTP/1.1 404 Not Found\r\nContent-Length: 7\r\n\r\nunknown");
        assert!(matches!(
            get_bounded(&addr, "t", "/a", "*/*", 4),
            Err(HttpError::Status(404, _))
        ));
    }

    #[test]
    fn a_typed_error_body_reads_as_its_message_and_code() {
        let addr = serve_once(
            b"HTTP/1.1 409 Conflict\r\nContent-Type: application/json\r\nContent-Length: 76\r\n\r\n{\"error\":\"invalid state: tab `t` has already exited\",\"code\":\"invalid_state\"}",
        );
        let err = request(&addr, "t", "POST", "/v1/mux/tabs/t/prompt", Some(b"{}")).unwrap_err();
        assert_eq!(err.status(), Some(409));
        assert_eq!(err.code(), Some("invalid_state"));
        assert_eq!(
            err.to_string(),
            "invalid state: tab `t` has already exited (HTTP 409 invalid_state)"
        );
    }

    #[test]
    fn an_untyped_error_body_keeps_the_old_text() {
        let addr = serve_once(
            b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 48\r\n\r\n{\"error\":\"io error: tab `t` has already exited\"}",
        );
        let err = request(&addr, "t", "POST", "/v1/mux/tabs/t/prompt", Some(b"{}")).unwrap_err();
        assert_eq!(err.code(), None);
        assert_eq!(
            err.to_string(),
            "HTTP 500: {\"error\":\"io error: tab `t` has already exited\"}"
        );
    }

    #[test]
    fn head_parses_status_and_framing() {
        let raw = b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n";
        let head = read_head(&mut &raw[..]).unwrap();
        assert_eq!(head.status, 200);
        assert!(head.chunked);
    }

    struct ScriptedReader {
        chunks: std::collections::VecDeque<std::io::Result<Vec<u8>>>,
        reads: usize,
    }

    impl ScriptedReader {
        fn new(chunks: Vec<std::io::Result<Vec<u8>>>) -> Self {
            Self {
                chunks: chunks.into(),
                reads: 0,
            }
        }
    }

    impl Read for ScriptedReader {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            self.reads += 1;
            match self.chunks.pop_front() {
                Some(Ok(data)) => {
                    let n = data.len().min(buf.len());
                    buf[..n].copy_from_slice(&data[..n]);
                    if n < data.len() {
                        self.chunks.push_front(Ok(data[n..].to_vec()));
                    }
                    Ok(n)
                }
                Some(Err(err)) => Err(err),
                None => Ok(0),
            }
        }
    }

    #[test]
    fn chunked_reader_coalesces_buffered_chunks_without_blocking() {
        // First underlying read delivers 4 HTTP chunks at once; a second read would fail,
        // proving ChunkedReader drains all already-buffered chunks in one read() and never
        // blocks waiting for more data once bytes have been produced.
        let inner = ScriptedReader::new(vec![
            Ok(b"5\r\nhello\r\n1\r\n \r\n5\r\nworld\r\n1\r\n!\r\n".to_vec()),
            Err(std::io::Error::new(
                std::io::ErrorKind::WouldBlock,
                "must not block after coalescing buffered chunks",
            )),
        ]);
        let mut reader = ChunkedReader::new(BufReader::with_capacity(1024, inner));
        let mut buf = [0u8; 256];
        let n = reader.read(&mut buf).unwrap();
        assert_eq!(&buf[..n], b"hello world!");
        assert_eq!(reader.inner.get_ref().reads, 1);
    }

    #[test]
    fn chunked_reader_does_not_block_on_single_chunk_or_partial_next_header() {
        // First read has 1 complete chunk plus an incomplete next chunk size ("3", no LF);
        // ChunkedReader must return the first chunk immediately without issuing a second read.
        let inner = ScriptedReader::new(vec![
            Ok(b"5\r\nhello\r\n3".to_vec()),
            Ok(b"\r\nabc\r\n0\r\n\r\n".to_vec()),
        ]);
        let mut reader = ChunkedReader::new(BufReader::with_capacity(1024, inner));
        let mut buf = [0u8; 256];

        let n1 = reader.read(&mut buf).unwrap();
        assert_eq!(&buf[..n1], b"hello");
        assert_eq!(reader.inner.get_ref().reads, 1);

        let n2 = reader.read(&mut buf).unwrap();
        assert_eq!(&buf[..n2], b"abc");
        assert_eq!(reader.inner.get_ref().reads, 2);
        assert_eq!(reader.read(&mut buf).unwrap(), 0);
    }

    #[test]
    fn chunked_sse_stream_coalesces_burst_and_flushes_live_event_immediately() {
        use std::sync::mpsc;

        fn chunk(payload: &[u8]) -> Vec<u8> {
            let mut out = format!("{:x}\r\n", payload.len()).into_bytes();
            out.extend_from_slice(payload);
            out.extend_from_slice(b"\r\n");
            out
        }

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let (send_live_tx, send_live_rx) = mpsc::channel::<()>();
        let (stop_tx, stop_rx) = mpsc::channel::<()>();

        let server = std::thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let mut req = Vec::new();
            let mut tmp = [0u8; 1024];
            while !req.windows(4).any(|w| w == b"\r\n\r\n") {
                let n = sock.read(&mut tmp).unwrap();
                req.extend_from_slice(&tmp[..n]);
            }
            // Send headers + a 100-chunk replay burst in one write.
            let mut burst = b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n".to_vec();
            for seq in 1..=100u64 {
                let frame = format!("id: {seq}\nevent: tab\ndata: {seq}\n\n");
                burst.extend_from_slice(&chunk(frame.as_bytes()));
            }
            sock.write_all(&burst).unwrap();
            sock.flush().unwrap();

            // Wait until the client observed the replay, then send 1 live chunk and keep
            // the connection open until the test finishes.
            send_live_rx.recv().unwrap();
            let live = "id: 101\nevent: tab\ndata: 101\n\n";
            sock.write_all(&chunk(live.as_bytes())).unwrap();
            sock.flush().unwrap();

            let _ = stop_rx.recv();
            let _ = sock.write_all(b"0\r\n\r\n");
        });

        let (batch_tx, batch_rx) = mpsc::channel::<Vec<SseEvent>>();
        let client_addr = addr.clone();
        let reader_thread = std::thread::spawn(move || {
            stream_sse_batches(&client_addr, "t", "/v1/events", None, |batch| {
                let done = batch.iter().any(|e| e.data == "101");
                let _ = batch_tx.send(batch);
                !done
            })
            .unwrap();
        });

        let mut replay_events = Vec::new();
        let mut replay_batches = 0usize;
        while replay_events.len() < 100 {
            let batch = batch_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            replay_batches += 1;
            replay_events.extend(batch);
        }
        assert_eq!(replay_events.len(), 100);
        assert!(
            replay_batches < 20,
            "expected 100 buffered chunks to coalesce, got {replay_batches} batches"
        );

        // Now trigger 1 live event while the socket stays open: must arrive immediately.
        send_live_tx.send(()).unwrap();
        let live_batch = batch_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(live_batch.len(), 1);
        assert_eq!(live_batch[0].data, "101");

        let _ = stop_tx.send(());
        reader_thread.join().unwrap();
        server.join().unwrap();
    }
}

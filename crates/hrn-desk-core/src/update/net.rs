//! One-shot HTTPS/1.1 requests for the updater over rustls with the OS root store. Redirects
//! are never followed here: the caller validates every `Location` before the next hop.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use crate::http::ChunkedReader;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const IO_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_HEADER_LINE: usize = 16 * 1024;
const MAX_HEADERS: usize = 200;

#[derive(Debug)]
pub struct Response {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    /// The body went past the caller's cap and was cut.
    pub truncated: bool,
}

impl Response {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

trait Stream: Read + Write {}
impl<T: Read + Write> Stream for T {}

struct Target<'a> {
    tls: bool,
    host: &'a str,
    port: u16,
    path: &'a str,
}

fn split_url(url: &str) -> Result<Target<'_>, String> {
    let (tls, rest) = if let Some(rest) = url.strip_prefix("https://") {
        (true, rest)
    } else if let Some(rest) = url.strip_prefix("http://") {
        (false, rest)
    } else {
        return Err(format!("unsupported URL `{url}`"));
    };
    let cut = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (authority, path) = rest.split_at(cut);
    let path = path.split('#').next().unwrap_or_default();
    let path = if path.is_empty() { "/" } else { path };
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) => (h, p.parse().map_err(|_| format!("bad port in `{url}`"))?),
        None => (authority, if tls { 443 } else { 80 }),
    };
    if host.is_empty() {
        return Err(format!("no host in `{url}`"));
    }
    Ok(Target {
        tls,
        host,
        port,
        path,
    })
}

fn tls_config() -> Result<Arc<rustls::ClientConfig>, String> {
    static CONFIG: OnceLock<Result<Arc<rustls::ClientConfig>, String>> = OnceLock::new();
    CONFIG
        .get_or_init(|| {
            let mut roots = rustls::RootCertStore::empty();
            let found = rustls_native_certs::load_native_certs();
            for cert in found.certs {
                let _ = roots.add(cert);
            }
            if roots.is_empty() {
                return Err("no trusted root certificates found on this system".into());
            }
            let provider = Arc::new(rustls::crypto::ring::default_provider());
            let config = rustls::ClientConfig::builder_with_provider(provider)
                .with_safe_default_protocol_versions()
                .map_err(|e| format!("TLS setup: {e}"))?
                .with_root_certificates(roots)
                .with_no_client_auth();
            Ok(Arc::new(config))
        })
        .clone()
}

/// A socket whose every read and write is cut off at `deadline`, so a peer that drips bytes
/// cannot stretch one request past it.
struct DeadlineTcp {
    tcp: TcpStream,
    deadline: Instant,
}

impl DeadlineTcp {
    fn remaining(&self) -> std::io::Result<Duration> {
        let left = self.deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(deadline_passed());
        }
        Ok(left.min(IO_TIMEOUT))
    }

    /// The socket timeout that ends the last wait reads as the deadline.
    fn check<T>(&self, res: std::io::Result<T>) -> std::io::Result<T> {
        match res {
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) && Instant::now() >= self.deadline =>
            {
                Err(deadline_passed())
            }
            other => other,
        }
    }
}

fn deadline_passed() -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::TimedOut, "request deadline passed")
}

impl Read for DeadlineTcp {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let left = self.remaining()?;
        self.tcp.set_read_timeout(Some(left))?;
        let res = self.tcp.read(buf);
        self.check(res)
    }
}

impl Write for DeadlineTcp {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let left = self.remaining()?;
        self.tcp.set_write_timeout(Some(left))?;
        let res = self.tcp.write(buf);
        self.check(res)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.tcp.flush()
    }
}

fn open(target: &Target<'_>, deadline: Instant) -> Result<Box<dyn Stream>, String> {
    let addr = (target.host, target.port)
        .to_socket_addrs()
        .map_err(|e| format!("cannot resolve {}: {e}", target.host))?
        .next()
        .ok_or_else(|| format!("{} has no address", target.host))?;
    let connect = deadline
        .saturating_duration_since(Instant::now())
        .min(CONNECT_TIMEOUT);
    if connect.is_zero() {
        return Err(format!("request to {} ran out of time", target.host));
    }
    let tcp = TcpStream::connect_timeout(&addr, connect)
        .map_err(|e| format!("cannot connect to {}: {e}", target.host))?;
    let tcp = DeadlineTcp { tcp, deadline };
    if !target.tls {
        return Ok(Box::new(tcp));
    }
    let name = rustls::pki_types::ServerName::try_from(target.host.to_owned())
        .map_err(|e| format!("bad server name {}: {e}", target.host))?;
    let conn = rustls::ClientConnection::new(tls_config()?, name)
        .map_err(|e| format!("TLS setup: {e}"))?;
    Ok(Box::new(rustls::StreamOwned::new(conn, tcp)))
}

/// Sends one request and reads at most `max_bytes` of the body, all before `deadline`.
/// Plain `http://` is only reachable when the caller's URL policy allowed it (loopback tests).
pub fn send(
    method: &str,
    url: &str,
    headers: &[(&str, String)],
    max_bytes: usize,
    deadline: Instant,
) -> Result<Response, String> {
    let target = split_url(url)?;
    let mut stream = open(&target, deadline)?;
    let host = if (target.tls && target.port == 443) || (!target.tls && target.port == 80) {
        target.host.to_owned()
    } else {
        format!("{}:{}", target.host, target.port)
    };
    let mut req = format!(
        "{method} {} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\nAccept-Encoding: identity\r\n",
        target.path
    );
    for (name, value) in headers {
        if value.contains(['\r', '\n']) {
            return Err(format!("header {name} contains a line break"));
        }
        req.push_str(&format!("{name}: {value}\r\n"));
    }
    req.push_str("\r\n");
    stream
        .write_all(req.as_bytes())
        .and_then(|()| stream.flush())
        .map_err(|e| format!("request to {}: {e}", target.host))?;

    let mut reader = BufReader::new(stream);
    let (status, headers) = read_head(&mut reader)?;
    let mut resp = Response {
        status,
        headers,
        body: Vec::new(),
        truncated: false,
    };
    if method == "HEAD" || status == 304 || (300..400).contains(&status) {
        return Ok(resp);
    }
    let limit = max_bytes as u64 + 1;
    let chunked = resp
        .header("transfer-encoding")
        .is_some_and(|v| v.to_ascii_lowercase().contains("chunked"));
    let length = resp
        .header("content-length")
        .and_then(|v| v.trim().parse::<u64>().ok());
    let read = if chunked {
        ChunkedReader::new(reader)
            .take(limit)
            .read_to_end(&mut resp.body)
    } else if let Some(len) = length {
        if len > max_bytes as u64 {
            resp.truncated = true;
            return Ok(resp);
        }
        let read = reader.take(len).read_to_end(&mut resp.body);
        if read.is_ok() && (resp.body.len() as u64) < len {
            return Err("connection closed before the body ended".into());
        }
        read
    } else {
        reader.take(limit).read_to_end(&mut resp.body)
    };
    read.map_err(|e| format!("reading the response: {e}"))?;
    if resp.body.len() > max_bytes {
        resp.body.truncate(max_bytes);
        resp.truncated = true;
    }
    Ok(resp)
}

fn read_line_capped(reader: &mut impl BufRead, line: &mut String) -> Result<usize, String> {
    line.clear();
    let n = Read::take(&mut *reader, MAX_HEADER_LINE as u64 + 1)
        .read_line(line)
        .map_err(|e| format!("reading the response head: {e}"))?;
    if n > MAX_HEADER_LINE {
        return Err("response headers too large".into());
    }
    Ok(n)
}

fn read_head(reader: &mut impl BufRead) -> Result<(u16, Vec<(String, String)>), String> {
    let mut line = String::new();
    read_line_capped(reader, &mut line)?;
    let status = line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or_else(|| format!("bad status line {:?}", line.trim_end()))?;
    let mut headers = Vec::new();
    loop {
        let n = read_line_capped(reader, &mut line)?;
        if n == 0 {
            return Err("connection closed in the headers".into());
        }
        if headers.len() > MAX_HEADERS {
            return Err("response headers too large".into());
        }
        let trimmed = line.trim_end();
        if trimmed.is_empty() {
            break;
        }
        if let Some((name, value)) = trimmed.split_once(':') {
            headers.push((name.trim().to_owned(), value.trim().to_owned()));
        }
    }
    Ok((status, headers))
}

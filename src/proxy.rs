//! A local byte-range proxy for the signed googlevideo URLs.
//!
//! The glasses' libavformat has no TLS ("https protocol not found"), so the player
//! can only read plain HTTP. This proxy fetches the upstream HTTPS URL itself
//! and forwards Range requests so the player can still seek.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant};

const USER_AGENT: &str = "Mozilla/5.0 (ChromiumStylePlatform) Cobalt/25.lts.30.1034943-gold (not Gecko), Unknown_TV_Unknown_0/Unknown (Unknown, Unknown)";
const CHUNK_BYTES: usize = 64 * 1024;
pub(crate) const STARTUP_BYTES: usize = 256 * 1024;
pub(crate) const STARTUP_TIMEOUT: Duration = Duration::from_millis(500);
const READ_AHEAD_CHUNKS: usize = 32;

pub(crate) fn build_agent() -> ureq::Agent {
    let mut config = ureq::Agent::config_builder().http_status_as_error(false);
    if let Ok(url) = std::env::var("XREAL_YT_PROXY") {
        if !url.is_empty() {
            if let Ok(proxy) = ureq::Proxy::new(&url) {
                config = config.proxy(Some(proxy));
            }
        }
    }
    config.build().new_agent()
}

pub struct Proxy {
    pub video: String,
    pub audio: Option<String>,
    startup: Arc<AtomicBool>,
}

impl Proxy {
    pub fn playback_started(&self) {
        self.startup.store(false, Ordering::Relaxed);
    }
}

struct Request {
    method: String,
    path: String,
    range: Option<String>,
}

fn parse_request(reader: &mut impl BufRead) -> io::Result<Option<Request>> {
    let mut line = String::new();
    if reader.read_line(&mut line)? == 0 {
        return Ok(None);
    }
    let mut parts = line.split_whitespace();
    let method = parts.next().unwrap_or_default().to_string();
    let path = parts.next().unwrap_or_default().to_string();
    let mut range = None;
    loop {
        line.clear();
        if reader.read_line(&mut line)? == 0 {
            break;
        }
        let line = line.trim_end();
        if line.is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            if name.eq_ignore_ascii_case("range") {
                range = Some(value.trim().to_string());
            }
        }
    }
    Ok(Some(Request { method, path, range }))
}

/// Serves /v (video) and /a (audio) until the process exits.
pub fn start(video: &str, audio: Option<&str>, prebuffer: bool) -> io::Result<Proxy> {
    /* No loopback on the glasses: listen everywhere and hand out our real address. */
    let listener = TcpListener::bind(("0.0.0.0", 0))?;
    let port = listener.local_addr()?.port();
    let video_url = video.to_string();
    let audio_url = audio.map(|value| value.to_string());
    let startup = Arc::new(AtomicBool::new(prebuffer));
    let startup_flag = Arc::clone(&startup);
    let agent = Arc::new(build_agent());
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { continue };
            let video = video_url.clone();
            let audio = audio_url.clone();
            let startup = Arc::clone(&startup_flag);
            let agent = Arc::clone(&agent);
            thread::spawn(move || {
                let _ = serve(stream, &agent, &video, audio.as_deref(), &startup);
            });
        }
    });
    Ok(Proxy {
        video: format!("http://{}:{port}/v", crate::local_ip()),
        audio: audio.map(|_| format!("http://{}:{port}/a", crate::local_ip())),
        startup,
    })
}

fn serve(
    stream: TcpStream,
    agent: &ureq::Agent,
    video: &str,
    audio: Option<&str>,
    startup: &AtomicBool,
) -> io::Result<()> {
    stream.set_read_timeout(Some(std::time::Duration::from_secs(30)))?;
    let mut reader = BufReader::new(stream.try_clone()?);
    let Some(request) = parse_request(&mut reader)? else {
        return Ok(());
    };
    let upstream = match request.path.as_str() {
        "/v" => video,
        "/a" => audio.unwrap_or(video),
        _ => {
            let mut stream = stream;
            let _ = stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n");
            return Ok(());
        }
    };
    let mut call = agent
        .get(upstream)
        .header("User-Agent", USER_AGENT)
        .header("Accept-Encoding", "identity");
    if let Some(range) = &request.range {
        call = call.header("Range", range);
    } else if request.method == "HEAD" {
        call = call.header("Range", "bytes=0-0");
    }
    let response = match call.call() {
        Ok(response) => response,
        Err(error) => {
            let mut stream = stream;
            let body = format!("upstream: {error}");
            let _ = write!(
                stream,
                "HTTP/1.1 502 Bad Gateway\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            return Ok(());
        }
    };
    let status = response.status();
    let reason = status.canonical_reason().unwrap_or("Unknown");
    let mut head = format!("HTTP/1.1 {} {reason}\r\n", status.as_u16());
    for name in ["content-type", "content-length", "content-range"] {
        if let Some(value) = response.headers().get(name).and_then(|v| v.to_str().ok()) {
            head.push_str(&format!("{}: {}\r\n", title(name), value));
        }
    }
    head.push_str("Accept-Ranges: bytes\r\nConnection: close\r\n\r\n");
    let mut stream = stream;
    stream.write_all(head.as_bytes())?;
    if request.method == "HEAD" || status.as_u16() == 416 {
        return Ok(());
    }
    let open_range = request.range.as_deref().is_none_or(|range| range.ends_with('-'));
    let length = response
        .headers()
        .get("content-length")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok());
    let prebuffer = startup.load(Ordering::Relaxed)
        && request.method == "GET"
        && request.path == "/v"
        && open_range
        && matches!(status.as_u16(), 200 | 206)
        && length.is_none_or(|length| length >= STARTUP_BYTES as u64);
    let mut body = response.into_body().into_reader();
    if prebuffer {
        buffered_body(body, &mut stream, STARTUP_BYTES, STARTUP_TIMEOUT)
    } else {
        let mut buffer = vec![0; CHUNK_BYTES];
        loop {
            let read = body.read(&mut buffer)?;
            if read == 0 {
                return Ok(());
            }
            stream.write_all(&buffer[..read])?;
        }
    }
}

pub(crate) fn buffered_body(
    mut body: impl Read + Send + 'static,
    stream: &mut impl Write,
    target: usize,
    timeout: Duration,
) -> io::Result<()> {
    // Keep reading even when the player is busy. The bounded queue applies
    // backpressure. A failed socket write drops the receiver and ends the pump.
    let (sender, receiver) = mpsc::sync_channel(READ_AHEAD_CHUNKS);
    thread::Builder::new().spawn(move || {
        let mut buffer = vec![0; CHUNK_BYTES];
        loop {
            match body.read(&mut buffer) {
                Ok(0) => break,
                Ok(read) => {
                    if sender.send(Ok(buffer[..read].to_vec())).is_err() {
                        break;
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => {
                    let _ = sender.send(Err(error));
                    break;
                }
            }
        }
    })?;

    let start = Instant::now();
    let mut prefix = Vec::with_capacity(target + CHUNK_BYTES);
    while prefix.len() < target {
        let Some(remaining) = timeout.checked_sub(start.elapsed()) else { break };
        match receiver.recv_timeout(remaining) {
            Ok(Ok(chunk)) => prefix.extend_from_slice(&chunk),
            Ok(Err(error)) => {
                stream.write_all(&prefix)?;
                return Err(error);
            }
            Err(_) => break,
        }
    }
    if target > 0 {
        eprintln!(
            "[yt-proxy] video prebuffer: {} KiB in {} ms",
            prefix.len() / 1024,
            start.elapsed().as_millis()
        );
        stream.write_all(&prefix)?;
    }
    drop(prefix);
    for chunk in receiver {
        stream.write_all(&chunk?)?;
    }
    Ok(())
}

fn title(name: &str) -> &'static str {
    match name {
        "content-type" => "Content-Type",
        "content-length" => "Content-Length",
        _ => "Content-Range",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_a_range_request() {
        let raw = b"GET /v HTTP/1.1\r\nHost: x\r\nRange: bytes=100-200\r\n\r\n";
        let request = parse_request(&mut BufReader::new(&raw[..])).unwrap().unwrap();
        assert_eq!(request.method, "GET");
        assert_eq!(request.path, "/v");
        assert_eq!(request.range.as_deref(), Some("bytes=100-200"));
    }

    #[test]
    fn a_request_without_a_range_is_whole_file() {
        let raw = b"HEAD /a HTTP/1.1\r\n\r\n";
        let request = parse_request(&mut BufReader::new(&raw[..])).unwrap().unwrap();
        assert_eq!(request.method, "HEAD");
        assert_eq!(request.path, "/a");
        assert_eq!(request.range, None);
    }

    #[test]
    fn prebuffer_preserves_the_body_when_it_reaches_the_target() {
        let body: Vec<_> = (0..=255_u8).cycle().take(CHUNK_BYTES * 3).collect();
        let mut output = Vec::new();
        buffered_body(
            io::Cursor::new(body.clone()),
            &mut output,
            CHUNK_BYTES + 1,
            Duration::from_secs(2),
        )
        .unwrap();
        assert_eq!(output, body);
    }

    #[test]
    fn a_stalled_upstream_releases_its_prefix_at_the_deadline() {
        use std::os::unix::net::UnixStream;

        let (mut upstream, body) = UnixStream::pair().unwrap();
        let (mut output, mut downstream) = UnixStream::pair().unwrap();
        downstream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        upstream.write_all(b"before").unwrap();
        let proxy = thread::spawn(move || {
            buffered_body(body, &mut output, 1024, Duration::from_millis(50)).unwrap();
        });

        let mut prefix = [0; 6];
        downstream.read_exact(&mut prefix).unwrap();
        assert_eq!(&prefix, b"before");
        upstream.write_all(b"after").unwrap();
        drop(upstream);
        let mut rest = Vec::new();
        downstream.read_to_end(&mut rest).unwrap();
        assert_eq!(rest, b"after");
        proxy.join().unwrap();
    }
}

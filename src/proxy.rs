//! A local byte-range proxy for the signed googlevideo URLs.
//!
//! The glasses' libavformat has no TLS ("https protocol not found"), so the player
//! can only read plain HTTP. This proxy binds 127.0.0.1, fetches the upstream
//! HTTPS URL itself and forwards Range requests, which lets the player start on
//! the first buffered seconds and still seek.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::thread;

const USER_AGENT: &str = "Mozilla/5.0 (ChromiumStylePlatform) Cobalt/25.lts.30.1034943-gold (not Gecko), Unknown_TV_Unknown_0/Unknown (Unknown, Unknown)";

pub struct Proxy {
    pub video: String,
    pub audio: Option<String>,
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
pub fn start(video: &str, audio: Option<&str>) -> io::Result<Proxy> {
    /* No loopback on the glasses: listen everywhere and hand out our real address. */
    let listener = TcpListener::bind(("0.0.0.0", 0))?;
    let port = listener.local_addr()?.port();
    let video_url = video.to_string();
    let audio_url = audio.map(|value| value.to_string());
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { continue };
            let video = video_url.clone();
            let audio = audio_url.clone();
            thread::spawn(move || {
                let _ = serve(stream, &video, audio.as_deref());
            });
        }
    });
    Ok(Proxy {
        video: format!("http://{}:{port}/v", crate::local_ip()),
        audio: audio.map(|_| format!("http://{}:{port}/a", crate::local_ip())),
    })
}

fn serve(stream: TcpStream, video: &str, audio: Option<&str>) -> io::Result<()> {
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
    let agent = {
        let mut config = ureq::Agent::config_builder().http_status_as_error(false);
        if let Ok(url) = std::env::var("XREAL_YT_PROXY") {
            if !url.is_empty() {
                if let Ok(proxy) = ureq::Proxy::new(&url) {
                    config = config.proxy(Some(proxy));
                }
            }
        }
        config.build().new_agent()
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
    let mut body = response.into_body().into_reader();
    let mut buffer = vec![0; 64 * 1024];
    loop {
        let read = match body.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => read,
            Err(_) => break,
        };
        if stream.write_all(&buffer[..read]).is_err() {
            break;
        }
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
}

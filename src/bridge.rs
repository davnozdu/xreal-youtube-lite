//! A local stand-in for the NAS YouTube service (port 27200).
//!
//! The Plex-derived browser in `xreal_plex --youtube` already draws tabs, a 4x3
//! thumbnail grid and pagination; it only needs a server that answers the same
//! few XML endpoints the NAS service did. This module provides them on
//! 127.0.0.1:27200, backed by InnerTube (through the signed-in TV client) and by
//! yt-dlp for the playback URLs, which are then served through a byte-range
//! proxy on this same listener (`/v/<token>`, `/a/<token>`).

use crate::auth;
use serde_json::Value;
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;

const TV_UA: &str = "Mozilla/5.0 (ChromiumStylePlatform) Cobalt/25.lts.30.1034943-gold (not Gecko), Unknown_TV_Unknown_0/Unknown (Unknown, Unknown)";
const TV_VERSION: &str = "7.20251120.13.00";

type Streams = Mutex<HashMap<String, (String, Option<String>)>>;

/// Resolved playback URLs, keyed by video id. yt-dlp needs about ten seconds per video
/// (process start, several API round trips, nsig), and every seek or replay used to pay
/// it again. YouTube's URLs stay valid for hours, so half an hour of caching is safe.
static RESOLVED: Mutex<Option<(HashMap<String, (String, Option<String>, std::time::Instant)>, )>> =
    Mutex::new(None);
type Waiter = Arc<(Mutex<Option<Option<(String, Option<String>)>>>, Condvar)>;
static IN_FLIGHT: Mutex<Option<HashMap<String, Waiter>>> = Mutex::new(None);
const RESOLVE_TTL: std::time::Duration = std::time::Duration::from_secs(1800);

fn agent() -> ureq::Agent {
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

fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\n' | '\r' | '\t' => out.push(' '),
            _ => out.push(ch),
        }
    }
    out
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' if i + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("");
                match u8::from_str_radix(hex, 16) {
                    Ok(byte) => {
                        out.push(byte);
                        i += 3;
                    }
                    Err(_) => {
                        out.push(bytes[i]);
                        i += 1;
                    }
                }
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            byte => {
                out.push(byte);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn text_of(node: &Value) -> String {
    if let Some(simple) = node.get("simpleText").and_then(Value::as_str) {
        return simple.to_string();
    }
    node.pointer("/runs/0/text")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
}

/// First string value found under `key`, anywhere in the subtree.
fn find_string<'a>(node: &'a Value, key: &str) -> Option<&'a str> {
    match node {
        Value::Object(map) => {
            if let Some(value) = map.get(key).and_then(Value::as_str) {
                return Some(value);
            }
            for value in map.values() {
                if let Some(found) = find_string(value, key) {
                    return Some(found);
                }
            }
            None
        }
        Value::Array(items) => items.iter().find_map(|item| find_string(item, key)),
        _ => None,
    }
}

fn parse_duration(text: &str) -> Option<i64> {
    let parts: Vec<&str> = text.trim().split(':').collect();
    if parts.len() < 2 || parts.len() > 3 {
        return None;
    }
    let mut seconds = 0i64;
    for part in parts {
        seconds = seconds * 60 + part.parse::<i64>().ok()?;
    }
    Some(seconds * 1000)
}

fn find_i64(node: &Value, key: &str) -> Option<i64> {
    match node {
        Value::Object(map) => {
            if let Some(v) = map.get(key) {
                if let Some(n) = v.as_i64() { return Some(n); }
                if let Some(f) = v.as_f64() { return Some(f as i64); }
                if let Some(s) = v.as_str() { if let Ok(n) = s.parse::<i64>() { return Some(n); } }
            }
            for value in map.values() {
                if let Some(found) = find_i64(value, key) { return Some(found); }
            }
            None
        }
        Value::Array(items) => items.iter().find_map(|item| find_i64(item, key)),
        _ => None,
    }
}

/// A YouTube TV tile: `<header>` carries the thumbnail and the length,
/// `<metadata>` the title and the owner line.
fn tile_item(tile: &Value) -> Option<(String, String, String, String, i64, i64)> {
    if tile.to_string().contains("adBadgeViewModel") {
        return None;
    }
    let thumb = tile
        .pointer("/header/tileHeaderRenderer/thumbnail/thumbnails/0/url")
        .and_then(Value::as_str)?
        .to_string();
    let id = find_string(tile, "videoId")
        .filter(|id| id.len() == 11)
        .map(str::to_string)
        .or_else(|| {
            thumb
                .split("/vi/")
                .nth(1)
                .and_then(|rest| rest.split('/').next())
                .filter(|id| id.len() == 11)
                .map(str::to_string)
        })?;
    /* Music tiles put the title in runs, video tiles in simpleText. */
    let title = tile
        .pointer("/metadata/tileMetadataRenderer/title")
        .map(text_of)
        .unwrap_or_default();
    if title.is_empty() {
        return None;
    }
    let channel = tile
        .pointer("/metadata/tileMetadataRenderer/lines/0/lineRenderer/items/0/lineItemRenderer/text")
        .map(text_of)
        .unwrap_or_default();
    let mut duration = 0i64;
    let mut percent_watched = 0i64;
    if let Some(overlays) = tile
        .pointer("/header/tileHeaderRenderer/thumbnailOverlays")
        .and_then(Value::as_array)
    {
        for overlay in overlays {
            if let Some(text) = overlay
                .pointer("/thumbnailOverlayTimeStatusRenderer/text/simpleText")
                .and_then(Value::as_str)
            {
                if let Some(ms) = parse_duration(text) {
                    duration = ms;
                }
            }
            if let Some(pct) = overlay
                .pointer("/thumbnailOverlayResumePlaybackRenderer/percentDurationWatched")
                .and_then(Value::as_i64)
            {
                percent_watched = pct;
            }
        }
    }
    let mut offset_ms = find_i64(tile, "startTimeSeconds")
        .filter(|&s| s > 0)
        .map(|s| s * 1000)
        .unwrap_or(0);
    if offset_ms == 0 && percent_watched > 0 && percent_watched < 95 && duration > 0 {
        offset_ms = (duration * percent_watched) / 100;
    }
    Some((id, title, channel, thumb, duration, offset_ms))
}

/// Walks the response and collects every video card, whatever the renderer name.
fn collect(node: &Value, out: &mut Vec<(String, String, String, String, i64, i64)>) {
    if out.len() >= 60 {
        return;
    }
    match node {
        Value::Object(map) => {
            if let Some(tile) = map.get("tileRenderer") {
                if let Some(item) = tile_item(tile) {
                    if !out.iter().any(|seen| seen.0 == item.0) {
                        out.push(item);
                    }
                }
            }
            for (key, value) in map {
                if key == "tileRenderer" {
                    continue;
                }
                if key.ends_with("Renderer") && value.is_object() {
                    if let Some(id) = find_string(value, "videoId").filter(|id| id.len() == 11) {
                        if !out.iter().any(|item| item.0 == id) {
                            let title = value
                                .get("title")
                                .or_else(|| value.get("headline"))
                                .map(text_of)
                                .unwrap_or_default();
                            let channel = value
                                .get("longBylineText")
                                .or_else(|| value.get("shortBylineText"))
                                .or_else(|| value.get("ownerText"))
                                .map(text_of)
                                .unwrap_or_default();
                            let thumb = value
                                .pointer("/thumbnail/thumbnails/0/url")
                                .or_else(|| value.pointer("/thumbnail/0/url"))
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string();
                            let duration = value
                                .get("lengthText")
                                .map(text_of)
                                .and_then(|text| parse_duration(&text))
                                .unwrap_or(0);
                            let mut offset_ms = find_i64(value, "startTimeSeconds")
                                .filter(|&s| s > 0)
                                .map(|s| s * 1000)
                                .unwrap_or(0);
                            if offset_ms == 0 && duration > 0 {
                                if let Some(pct) = find_i64(value, "percentDurationWatched") {
                                    if pct > 0 && pct < 95 {
                                        offset_ms = (duration * pct) / 100;
                                    }
                                }
                            }
                            if !title.is_empty() {
                                out.push((id.to_string(), title, channel, thumb, duration, offset_ms));
                            }
                        }
                    }
                }
                collect(value, out);
            }
        }
        Value::Array(items) => {
            for item in items {
                collect(item, out);
            }
        }
        _ => {}
    }
}

fn browse(agent: &ureq::Agent, browse_id: &str, token: Option<&str>) -> Result<Value, String> {
    let mut tok = token.map(str::to_string);
    for attempt in 0..2 {
        let body = serde_json::json!({
            "context": {"client": {"clientName": "TVHTML5", "clientVersion": TV_VERSION, "hl": "ru", "gl": "US"}},
            "browseId": browse_id
        });
        let mut request = agent
            .post("https://www.youtube.com/youtubei/v1/browse?prettyPrint=false")
            .header("Content-Type", "application/json")
            .header("User-Agent", TV_UA)
            .header("X-YouTube-Client-Name", "7")
            .header("X-YouTube-Client-Version", TV_VERSION)
            .header("Origin", "https://www.youtube.com");
        if let Some(ref t) = tok {
            request = request.header("Authorization", format!("Bearer {t}"));
        }
        let response = request.send(body.to_string()).map_err(|error| error.to_string())?;
        let status = response.status().as_u16();
        if status == 401 && attempt == 0 {
            if let Ok(Some(refreshed)) = auth::force_refresh(agent) {
                tok = Some(refreshed.token);
                continue;
            }
        }
        if status >= 400 {
            return Err(format!("YouTube HTTP {status}"));
        }
        return serde_json::from_reader(response.into_body().into_reader().take(3 * 1024 * 1024))
            .map_err(|error| error.to_string());
    }
    Err("YouTube HTTP 401".into())
}

fn search(agent: &ureq::Agent, query: &str, token: Option<&str>) -> Result<Value, String> {
    let mut tok = token.map(str::to_string);
    for attempt in 0..2 {
        let body = serde_json::json!({
            "context": {"client": {"clientName": "TVHTML5", "clientVersion": TV_VERSION, "hl": "ru", "gl": "US"}},
            "query": query
        });
        let mut request = agent
            .post("https://www.youtube.com/youtubei/v1/search?prettyPrint=false")
            .header("Content-Type", "application/json")
            .header("User-Agent", TV_UA)
            .header("X-YouTube-Client-Name", "7")
            .header("X-YouTube-Client-Version", TV_VERSION)
            .header("Origin", "https://www.youtube.com");
        if let Some(ref t) = tok {
            request = request.header("Authorization", format!("Bearer {t}"));
        }
        let response = request.send(body.to_string()).map_err(|error| error.to_string())?;
        let status = response.status().as_u16();
        if status == 401 && attempt == 0 {
            if let Ok(Some(refreshed)) = auth::force_refresh(agent) {
                tok = Some(refreshed.token);
                continue;
            }
        }
        if status >= 400 {
            return Err(format!("YouTube HTTP {status}"));
        }
        return serde_json::from_reader(response.into_body().into_reader().take(3 * 1024 * 1024))
            .map_err(|error| error.to_string());
    }
    Err("YouTube HTTP 401".into())
}

fn sponsor_off_path(state: &PathBuf) -> PathBuf {
    state.join("sponsorblock-off")
}

fn sponsor_enabled(state: &PathBuf) -> bool {
    !sponsor_off_path(state).exists()
}

fn sponsor_settings_xml(state: &PathBuf) -> String {
    let on = sponsor_enabled(state);
    format!(
        "<MediaContainer>\
         <Directory title=\"SponsorBlock: {}\" key=\"/settings/toggle?category=enabled\"/>\
         </MediaContainer>",
        if on { "ВКЛ" } else { "ВЫКЛ" }
    )
}

fn sponsor_xml(agent: &ureq::Agent, id: &str, state: &PathBuf) -> String {
    if !sponsor_enabled(state) || id.len() != 11 {
        return String::new();
    }
    let url = format!(
        "https://sponsor.ajay.app/api/skipSegments?videoID={id}&categories=%5B%22sponsor%22%2C%22selfpromo%22%2C%22interaction%22%2C%22intro%22%2C%22outro%22%2C%22filler%22%2C%22hook%22%5D"
    );
    let Ok(resp) = agent.get(&url).header("User-Agent", "xreal-youtube-lite/1.0").call() else {
        return String::new();
    };
    if resp.status().as_u16() != 200 {
        return String::new();
    }
    let Ok(val) = serde_json::from_reader::<_, Value>(resp.into_body().into_reader().take(128 * 1024)) else {
        return String::new();
    };
    let Some(arr) = val.as_array() else {
        return String::new();
    };
    let mut xml = String::new();
    for seg in arr {
        let action = seg.get("actionType").and_then(Value::as_str).unwrap_or("skip");
        if action != "skip" {
            continue;
        }
        let cat = seg.get("category").and_then(Value::as_str).unwrap_or("sponsor");
        let Some(pair) = seg.get("segment").and_then(Value::as_array) else { continue };
        if pair.len() < 2 { continue; }
        let (Some(start), Some(end)) = (pair[0].as_f64(), pair[1].as_f64()) else { continue };
        if !start.is_finite() || !end.is_finite() || start < 0.0 || end <= start { continue; }
        let start_ms = (start * 1000.0) as i64;
        let end_ms = (end * 1000.0).ceil() as i64;
        xml.push_str(&format!(
            "<Skip start=\"{start_ms}\" end=\"{end_ms}\" category=\"{}\"/>",
            escape(cat)
        ));
    }
    xml
}

fn collect_playlists(node: &Value, out: &mut Vec<(String, String, String)>) {
    match node {
        Value::Object(map) => {
            if let Some(tile) = map.get("tileRenderer") {
                let bid = tile
                    .pointer("/onSelectCommand/browseEndpoint/browseId")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if bid.starts_with("VL") || bid.starts_with("FE") && bid != "FEwhat_to_watch" {
                    let title = tile
                        .pointer("/metadata/tileMetadataRenderer/title")
                        .map(text_of)
                        .unwrap_or_default();
                    let thumb = tile
                        .pointer("/header/tileHeaderRenderer/thumbnail/thumbnails/0/url")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    if !title.is_empty() && !out.iter().any(|(id, _, _)| id == bid) {
                        out.push((bid.to_string(), title, thumb));
                    }
                    return;
                }
            }
            for value in map.values() {
                collect_playlists(value, out);
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_playlists(item, out);
            }
        }
        _ => {}
    }
}

fn playlists_xml(items: &[(String, String, String)]) -> String {
    let mut xml = String::from("<MediaContainer>");
    for (id, title, thumb) in items {
        let thumb_attr = if thumb.is_empty() {
            String::new()
        } else {
            format!("/thumb?u={}", thumb.replace('%', "%25").replace(' ', "%20"))
        };
        xml.push_str(&format!(
            "<Directory type=\"playlist\" key=\"/playlist?id={}\" title=\"{}\" thumb=\"{}\"/>",
            escape(id),
            escape(title),
            escape(&thumb_attr)
        ));
    }
    xml.push_str("</MediaContainer>");
    xml
}

/// Anonymous search still works through the web client; the TV one needs a
/// session and answers with an empty page instead.
fn web_search(agent: &ureq::Agent, query: &str) -> Result<Value, String> {
    let body = serde_json::json!({
        "context": {"client": {"clientName": "WEB", "clientVersion": "2.20250101.00.00", "hl": "en", "gl": "US"}},
        "query": query
    });
    let response = agent
        .post("https://www.youtube.com/youtubei/v1/search?prettyPrint=false")
        .header("Content-Type", "application/json")
        .header("User-Agent", "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 Chrome/126 Safari/537.36")
        .header("X-YouTube-Client-Name", "1")
        .header("X-YouTube-Client-Version", "2.20250101.00.00")
        .header("Origin", "https://www.youtube.com")
        .send(body.to_string())
        .map_err(|error| error.to_string())?;
    serde_json::from_reader(response.into_body().into_reader().take(3 * 1024 * 1024))
        .map_err(|error| error.to_string())
}

fn load_positions(state: &PathBuf) -> HashMap<String, i64> {
    let path = state.join("positions.json");
    let Ok(text) = std::fs::read_to_string(&path) else { return HashMap::new(); };
    serde_json::from_str(&text).unwrap_or_default()
}

fn save_position(state: &PathBuf, id: &str, time_ms: i64, duration_ms: i64) {
    if id.len() != 11 { return; }
    let mut map = load_positions(state);
    if duration_ms > 0 && (time_ms >= duration_ms * 9 / 10 || time_ms > duration_ms - 30_000) {
        map.remove(id);
    } else if time_ms > 5_000 {
        map.insert(id.to_string(), time_ms);
    }
    if map.len() > 200 {
        let drop_key = map.keys().next().cloned();
        if let Some(k) = drop_key { map.remove(&k); }
    }
    if let Ok(json) = serde_json::to_string(&map) {
        let tmp = state.join("positions.json.tmp");
        if std::fs::write(&tmp, json).is_ok() {
            let _ = std::fs::rename(&tmp, state.join("positions.json"));
        }
    }
}

fn list_xml(items: &[(String, String, String, String, i64, i64)], state: &PathBuf) -> String {
    let local_pos = load_positions(state);
    let mut xml = String::from("<MediaContainer>");
    for (id, title, channel, thumb, duration, yt_offset) in items {
        /* hq720 previews are ~200 KB each and the grid shows them at 400x225,
           so ask YouTube for the 480x360 variant: same look, a tenth of the data
           and a tenth of the JPEG decoding on the A53. */
        let small = if thumb.contains("/vi/") && id.len() == 11 {
            format!("https://i.ytimg.com/vi/{id}/hqdefault.jpg")
        } else {
            thumb.clone()
        };
        let thumb_attr = if thumb.is_empty() {
            String::new()
        } else {
            format!("/thumb?u={}", small.replace('%', "%25").replace(' ', "%20"))
        };
        let saved = local_pos.get(id).copied().unwrap_or(0);
        let offset = (*yt_offset).max(saved);
        let offset_attr = if offset > 5_000 {
            format!(" viewOffset=\"{offset}\"")
        } else {
            String::new()
        };
        xml.push_str(&format!(
            "<Video type=\"episode\" key=\"{id}\" ratingKey=\"{id}\" title=\"{}\" grandparentTitle=\"{}\" summary=\"{}\" thumb=\"{}\" duration=\"{}\"{offset_attr}/>",
            escape(title),
            escape(channel),
            escape(channel),
            escape(&thumb_attr),
            duration
        ));
    }
    xml.push_str("</MediaContainer>");
    xml
}

/// Playback URLs straight from InnerTube, no Python involved. Which client answers with
/// usable URLs changes over time: the TV one now hands back adaptive formats that carry no
/// URLs at all (server side streaming), while the Android and iOS ones still return plain
/// media links. Try them in order and keep the first that yields H.264 plus AAC, so a cold
/// resolve costs one round trip instead of seventeen seconds.
struct PlayerClient {
    name: &'static str,
    version: &'static str,
    id: &'static str,
    agent: &'static str,
    /// The app clients sign their requests with the public InnerTube key; without it the
    /// player endpoint answers LOGIN_REQUIRED even for anonymous videos.
    key: Option<&'static str>,
}

/// Public client key the Android app ships with; the player endpoint wants it.
const ANDROID_KEY: &str = "AIzaSyA8eiZmM1FaDVjRy-df2KTyQ_vz_yYM39w";

const PLAYER_CLIENTS: [PlayerClient; 3] = [
    PlayerClient {
        name: "ANDROID_VR",
        version: "1.62.27",
        id: "28",
        agent: "com.google.android.apps.youtube.vr.oculus/1.62.27 (Linux; U; Android 12L; eureka-user Build/SQ3A.220605.009.A1) gzip",
        key: Some(ANDROID_KEY),
    },
    PlayerClient {
        name: "IOS",
        version: "19.45.4",
        id: "5",
        agent: "com.google.ios.youtube/19.45.4 (iPhone16,2; U; CPU iOS 18_1_0 like Mac OS X;)",
        key: Some(ANDROID_KEY),
    },
    PlayerClient {
        name: "TVHTML5",
        version: TV_VERSION,
        id: "7",
        agent: TV_UA,
        key: None,
    },
];

fn player_for(
    client: &PlayerClient,
    agent: &ureq::Agent,
    id: &str,
    token: Option<&str>,
    max_height: i32,
) -> Option<(String, Option<String>)> {
    let body = serde_json::json!({
        "context": {"client": {
            "clientName": client.name,
            "clientVersion": client.version,
            "hl": "en",
            "gl": "US",
            "androidSdkVersion": 32,
            "osName": "Android",
            "osVersion": "12"
        }},
        "videoId": id,
        "contentCheckOk": true,
        "racyCheckOk": true
    });
    let mut request = agent
        .post("https://www.youtube.com/youtubei/v1/player?prettyPrint=false")
        .header("Content-Type", "application/json")
        .header("User-Agent", client.agent)
        .header("X-YouTube-Client-Name", client.id)
        .header("X-YouTube-Client-Version", client.version)
        .header("Origin", "https://www.youtube.com");
    if let Some(key) = client.key {
        request = request.header("X-Goog-Api-Key", key);
    } else if let Some(token) = token {
        /* Only send the TV OAuth token to TVHTML5; ANDROID_VR / IOS reject a
         * TV-scoped Bearer token with 401/403 and force a slow 10 s yt-dlp fallback. */
        request = request.header("Authorization", format!("Bearer {token}"));
    }
    let response = request.send(body.to_string()).ok()?;
    let data: Value =
        serde_json::from_reader(response.into_body().into_reader().take(8 * 1024 * 1024)).ok()?;
    let status = data
        .pointer("/playabilityStatus/status")
        .and_then(Value::as_str)
        .unwrap_or("");
    if status != "OK" {
        eprintln!("{} {id}: status {status}", client.name);
        return None;
    }
    let empty: &[Value] = &[];
    let adaptive = data
        .pointer("/streamingData/adaptiveFormats")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(empty);
    let mut video: Option<(i64, i64, String)> = None;
    let mut audio: Option<(i64, String)> = None;
    for format in adaptive {
        let mime = format.get("mimeType").and_then(Value::as_str).unwrap_or("");
        /* Formats without a URL are the server side streaming ones; nothing to hand the player. */
        let Some(url) = format.get("url").and_then(Value::as_str) else {
            continue;
        };
        let height = format.get("height").and_then(Value::as_i64).unwrap_or(0);
        let bitrate = format.get("bitrate").and_then(Value::as_i64).unwrap_or(0);
        if mime.starts_with("video/mp4") && mime.contains("avc1") && height <= max_height as i64 {
            let better = match &video {
                None => true,
                Some((best_height, best_rate, _)) => {
                    height > *best_height || (height == *best_height && bitrate > *best_rate)
                }
            };
            if better {
                video = Some((height, bitrate, url.to_string()));
            }
        } else if mime.starts_with("audio/mp4") && mime.contains("mp4a") {
            let better = match &audio {
                None => true,
                Some((best_rate, _)) => bitrate > *best_rate,
            };
            if better {
                audio = Some((bitrate, url.to_string()));
            }
        }
    }
    let (height, _, video_url) = video?;
    let audio_url = audio.map(|(_, url)| url);
    eprintln!(
        "{} {id}: {}p {}{}",
        client.name,
        height,
        if audio_url.is_some() { "with AAC" } else { "video only" },
        ""
    );
    Some((video_url, audio_url))
}

fn innertube_player(
    agent: &ureq::Agent,
    id: &str,
    token: Option<&str>,
    max_height: i32,
) -> Option<(String, Option<String>)> {
    for client in PLAYER_CLIENTS.iter() {
        let token = if client.name == "TVHTML5" { token } else { None };
        if let Some(found) = player_for(client, agent, id, token, max_height) {
            if found.1.is_some() {
                return Some(found);
            }
            /* Video without sound is worse than a slower open, keep looking. */
        }
    }
    None
}

/// Temporarily raises the CPU ceiling while yt-dlp (Python) resolves a stream,
/// then restores the previous limit immediately so the glasses stay cool.
struct CpuBoost {
    previous: Option<String>,
}

impl CpuBoost {
    const PATH: &'static str = "/sys/devices/system/cpu/cpu0/cpufreq/scaling_max_freq";
    fn enter() -> Self {
        let previous = std::fs::read_to_string(Self::PATH).ok();
        if previous.is_some() {
            let _ = std::fs::write(Self::PATH, "1920000\n");
        }
        Self { previous }
    }
}

impl Drop for CpuBoost {
    fn drop(&mut self) {
        if let Some(prev) = &self.previous {
            let _ = std::fs::write(Self::PATH, prev);
        }
    }
}

fn resolve(agent: &ureq::Agent, state: &PathBuf, id: &str, max_height: i32) -> Option<(String, Option<String>)> {
    let _boost = CpuBoost::enter();
    let ytdlp = std::env::var("XREAL_YT_DLP")
        .map(PathBuf::from)
        .unwrap_or_else(|_| state.parent().unwrap_or(&state).join("runtime/yt-dlp_linux_aarch64"));
    let format = format!(
        "bv*[vcodec^=avc1][height<={max_height}]+ba[acodec^=mp4a]/b[height<={max_height}]/b"
    );
    let mut command = Command::new(&ytdlp);
    command
        .arg("--ignore-config")
        .arg("--no-plugin-dirs")
        .arg("--no-cache-dir")
        .arg("--no-playlist")
        .arg("--use-extractors").arg("youtube")
        .arg("--no-js-runtimes")
        .arg("--no-warnings")
        .arg("-f")
        .arg(format)
        .arg("--dump-single-json")
        .arg("--no-progress")
        /* Without a network these two turn a five-minute stall into a quick failure. */
        .arg("--socket-timeout").arg("10")
        .arg("--retries").arg("1")
        .arg("--extractor-retries").arg("1")
        .arg(format!("https://www.youtube.com/watch?v={id}"));
    if state.join("cookies.txt").exists() {
        command.arg("--cookies").arg(state.join("cookies.txt"));
    }
    if let Ok(proxy) = std::env::var("XREAL_YT_PROXY") {
        if !proxy.is_empty() {
            command.arg("--proxy").arg(proxy);
        }
    }
    /* yt-dlp is a Python bundle: on a dead network it retried for nearly three minutes
     * before giving up, and the player sat on a blank screen the whole time. Hard stop. */
    let mut child = command.stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().ok()?;
    let mut out_pipe = child.stdout.take()?;
    let mut err_pipe = child.stderr.take()?;
    let out_thread = thread::spawn(move || { let mut b = Vec::new(); let _ = out_pipe.read_to_end(&mut b); b });
    let err_thread = thread::spawn(move || { let mut b = Vec::new(); let _ = err_pipe.read_to_end(&mut b); b });
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(25);
    let status = loop {
        match child.try_wait().ok()? {
            Some(status) => break Some(status),
            None => {
                if std::time::Instant::now() > deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
                thread::sleep(std::time::Duration::from_millis(100));
            }
        }
    };
    let stdout = out_thread.join().unwrap_or_default();
    let stderr = err_thread.join().unwrap_or_default();
    let Some(status) = status else {
        eprintln!("yt-dlp timed out after 25 s for {id}");
        return None;
    };
    if !status.success() {
        /* yt-dlp says why: a missing format, a members-only video, a changed client. */
        let why = String::from_utf8_lossy(&stderr);
        let tail: Vec<&str> = why.lines().rev().take(3).collect();
        eprintln!("yt-dlp failed for {id}: {}", tail.into_iter().rev().collect::<Vec<_>>().join(" | "));
        return None;
    }
    let data: Value = serde_json::from_slice(&stdout).ok()?;
    let mut video = None;
    let mut audio = None;
    if let Some(parts) = data.get("requested_formats").and_then(Value::as_array) {
        for part in parts {
            let url = part.get("url").and_then(Value::as_str)?;
            let is_audio = part.get("vcodec").and_then(Value::as_str) == Some("none");
            if is_audio {
                audio = Some(url.to_string());
            } else {
                video = Some(url.to_string());
            }
        }
    }
    if video.is_none() {
        video = data.get("url").and_then(Value::as_str).map(str::to_string);
    }
    let _ = agent;
    video.map(|url| (url, audio))
}

/// resolve() behind the cache + in-flight deduplication so /prepare/<id> and /play/<id>
/// share one yt-dlp run instead of launching two.
fn resolve_cached(
    agent: &ureq::Agent,
    state: &PathBuf,
    id: &str,
    max_height: i32,
    token: Option<&str>,
) -> Option<(String, Option<String>)> {
    {
        let mut guard = RESOLVED.lock().unwrap();
        let cache = guard.get_or_insert_with(|| (HashMap::new(), ));
        if let Some((video, audio, at)) = cache.0.get(id) {
            if at.elapsed() < RESOLVE_TTL {
                return Some((video.clone(), audio.clone()));
            }
        }
        cache.0.remove(id);
    }
    let waiter = {
        let mut guard = IN_FLIGHT.lock().unwrap();
        let map = guard.get_or_insert_with(HashMap::new);
        if let Some(existing) = map.get(id) {
            Err(Arc::clone(existing))
        } else {
            let entry = Arc::new((Mutex::new(None), Condvar::new()));
            map.insert(id.to_string(), Arc::clone(&entry));
            Ok(entry)
        }
    };
    let entry = match waiter {
        Err(existing) => {
            let (lock, cv) = &*existing;
            let mut done = lock.lock().unwrap();
            while done.is_none() {
                done = cv.wait(done).unwrap();
            }
            return done.clone().flatten();
        }
        Ok(entry) => entry,
    };

    let started = std::time::Instant::now();
    /* Off by default: in 2026 every client that still returns direct URLs wants a PO token,
     * which only yt-dlp can mint here, so the direct call just adds two failed round trips.
     * Kept behind a switch for the day YouTube relaxes that. */
    let direct = std::env::var("XREAL_YT_INNERTUBE").map(|v| v == "1").unwrap_or(false);
    let mut source = "innertube";
    let mut resolved = if direct { innertube_player(agent, id, token, max_height) } else { None };
    if resolved.is_none() {
        source = "yt-dlp";
        /* YouTube's bot check comes and goes: the same video fails once and then resolves.
         * One silent retry turns that into a slightly slower open instead of a dead end. */
        for _ in 0..2 {
            resolved = resolve(agent, state, id, max_height);
            if resolved.is_some() {
                break;
            }
        }
    }
    eprintln!(
        "resolve {id} via {source}: {} in {:.1} s",
        if resolved.is_some() { "ok" } else { "failed" },
        started.elapsed().as_secs_f64()
    );
    if let Some((video, audio)) = resolved.clone() {
        let mut guard = RESOLVED.lock().unwrap();
        let cache = guard.get_or_insert_with(|| (HashMap::new(), ));
        cache.0.insert(id.to_string(), (video, audio, std::time::Instant::now()));
    }
    {
        let mut guard = IN_FLIGHT.lock().unwrap();
        if let Some(map) = guard.as_mut() {
            map.remove(id);
        }
    }
    {
        let (lock, cv) = &*entry;
        *lock.lock().unwrap() = Some(resolved.clone());
        cv.notify_all();
    }
    resolved
}

fn handle(
    mut stream: TcpStream,
    agent: Arc<ureq::Agent>,
    state: &PathBuf,
    streams: &Streams,
    pending: &Mutex<Option<auth::DeviceLogin>>,
) -> std::io::Result<()> {
    stream.set_read_timeout(Some(std::time::Duration::from_secs(30)))?;
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut line = String::new();
    if reader.read_line(&mut line)? == 0 {
        return Ok(());
    }
    let mut parts = line.split_whitespace();
    let method = parts.next().unwrap_or("GET").to_string();
    let path = parts.next().unwrap_or("/").to_string();
    eprintln!("{path}");
    let mut range = None;
    let mut user_agent = String::new();
    loop {
        line.clear();
        if reader.read_line(&mut line)? == 0 {
            break;
        }
        let trimmed = line.trim_end();
        if trimmed.is_empty() {
            break;
        }
        if let Some((name, value)) = trimmed.split_once(':') {
            match name.to_ascii_lowercase().as_str() {
                "range" => range = Some(value.trim().to_string()),
                "user-agent" => user_agent = value.trim().to_string(),
                _ => {}
            }
        }
    }
    let _ = user_agent;

    if path.starts_with("/v/") || path.starts_with("/a/") {
        let audio = path.starts_with("/a/");
        let token = path.rsplit('/').next().unwrap_or("").to_string();
        let upstream = {
            let map = streams.lock().unwrap();
            map.get(&token).and_then(|(video, audio_url)| {
                if audio {
                    audio_url.clone()
                } else {
                    Some(video.clone())
                }
            })
        };
        let Some(upstream) = upstream else {
            let _ = stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n");
            return Ok(());
        };
        return proxy_body(stream, &agent, &upstream, &method, !audio, range.as_deref());
    }

    let (route, query) = match path.split_once('?') {
        Some((route, query)) => (route.to_string(), query.to_string()),
        None => (path.clone(), String::new()),
    };
    let param = |name: &str| -> Option<String> {
        query.split('&').find_map(|pair| {
            let (key, value) = pair.split_once('=')?;
            (key == name).then(|| percent_decode(value))
        })
    };

    let body: Vec<u8> = match route.as_str() {
        "/tabs" => {
            let xml = "<MediaContainer>\
                <Directory title=\"Рекомендованные\" key=\"/home\"/>\
                <Directory title=\"Подписки\" key=\"/subs\"/>\
                <Directory title=\"Плейлисты\" key=\"/playlists\"/>\
                <Directory title=\"История\" key=\"/history\"/>\
                <Directory title=\"Музыка\" key=\"/music\"/>\
                <Directory title=\"В тренде\" key=\"/trending\"/>\
                <Directory title=\"Настройки\" key=\"/settings\"/>\
                </MediaContainer>";
            xml.as_bytes().to_vec()
        }
        "/settings" => sponsor_settings_xml(state).into_bytes(),
        "/settings/toggle" => {
            let off = sponsor_off_path(state);
            if off.exists() {
                let _ = std::fs::remove_file(&off);
            } else {
                let _ = std::fs::write(&off, b"1");
            }
            sponsor_settings_xml(state).into_bytes()
        }
        "/thumb" => {
            let Some(target) = param("u") else {
                return empty(stream, 400);
            };
            let response = match agent.get(&target).header("User-Agent", TV_UA).call() {
                Ok(response) => response,
                Err(error) => return empty(stream, 502),
            };
            let mut data = Vec::new();
            let _ = response.into_body().into_reader().read_to_end(&mut data);
            return respond(stream, 200, "image/jpeg", &data);
        }
        "/status" => {
            let signed = auth::access_token(&agent).ok().flatten().is_some();
            format!("<MediaContainer><Status signedIn=\"{}\"/></MediaContainer>", if signed { 1 } else { 0 })
                .into_bytes()
        }
        "/signin/start" => match auth::device_start(&agent) {
            Ok(login) => {
                let code = login.user_code.clone();
                let url = login.verification_url.clone();
                eprintln!("signin: {code} at {url}");
                *pending.lock().unwrap() = Some(login);
                format!(
                    "<MediaContainer><Signin code=\"{}\" url=\"{}\"/></MediaContainer>",
                    escape(&code),
                    escape(&url)
                )
                .into_bytes()
            }
            Err(error) => format!(
                "<MediaContainer><Signin code=\"\" error=\"{}\"/></MediaContainer>",
                escape(&error.to_string())
            )
            .into_bytes(),
        },
        "/signin/poll" => {
            let state = {
                let login = pending.lock().unwrap();
                match login.as_ref() {
                    Some(login) => match auth::device_poll(&agent, login) {
                        Ok(state) => state.to_string(),
                        Err(error) => {
                            eprintln!("signin poll: {error}");
                            "none".to_string()
                        }
                    },
                    None => "none".to_string(),
                }
            };
            if state == "done" || state == "expired" {
                *pending.lock().unwrap() = None;
            }
            format!("<MediaContainer><Signin state=\"{state}\"/></MediaContainer>").into_bytes()
        }
        "/:/timeline" | "/timeline" => {
            if let (Some(id), Some(t)) = (
                param("ratingKey"),
                param("time").and_then(|v| v.parse::<i64>().ok()),
            ) {
                let dur = param("duration")
                    .and_then(|v| v.parse::<i64>().ok())
                    .unwrap_or(0);
                save_position(state, &id, t, dur);
            }
            b"<MediaContainer/>".to_vec()
        }
        route if route.starts_with("/prepare/") => {
            let id = route.trim_start_matches("/prepare/").to_string();
            if id.len() == 11 {
                let max_height: i32 = param("max")
                    .and_then(|value| value.parse().ok())
                    .unwrap_or(1080);
                let bg_agent = Arc::clone(&agent);
                let bg_state = state.clone();
                thread::spawn(move || {
                    let token = auth::access_token(&bg_agent).ok().flatten();
                    let token = token.as_ref().map(|access| access.token.as_str());
                    let _ = resolve_cached(&bg_agent, &bg_state, &id, max_height, token);
                });
            }
            b"<MediaContainer/>".to_vec()
        }
        "/play" => return empty(stream, 404),
        route if route.starts_with("/play/") => {
            let id = route.trim_start_matches("/play/").to_string();
            let max_height: i32 = param("max")
                .and_then(|value| value.parse().ok())
                .unwrap_or(1080);
            let sb_agent = Arc::clone(&agent);
            let sb_id = id.clone();
            let sb_state = state.clone();
            let sb_handle = thread::spawn(move || sponsor_xml(&sb_agent, &sb_id, &sb_state));
            let token = auth::access_token(&agent).ok().flatten();
            let token = token.as_ref().map(|access| access.token.as_str());
            let Some((video, audio)) = resolve_cached(&agent, state, &id, max_height, token) else {
                return empty(stream, 502);
            };
            let skips = sb_handle.join().unwrap_or_default();
            let token = format!("{:x}", fnv(&id) ^ std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|value| value.subsec_nanos() as u64)
                .unwrap_or(1));
            streams
                .lock()
                .unwrap()
                .insert(token.clone(), (video, audio.clone()));
            let xml = format!(
                "<MediaContainer><Play video=\"/v/{token}\"{}/>{skips}</MediaContainer>",
                match a_of(&audio) {
                    Some(_) => format!(" audio=\"/a/{token}\""),
                    None => String::new(),
                }
            );
            xml.into_bytes()
        }
        "/playlists" => {
            let token = auth::access_token(&agent).ok().flatten();
            let token = token.as_ref().map(|access| access.token.as_str());
            let mut pls = Vec::new();
            for bid in ["FEplaylist_aggregation", "FElibrary"] {
                if let Ok(data) = browse(&agent, bid, token) {
                    collect_playlists(&data, &mut pls);
                }
                if !pls.is_empty() { break; }
            }
            if pls.is_empty() {
                pls.push(("VLWL".into(), "Смотреть позже".into(), String::new()));
                pls.push(("VLLL".into(), "Понравившиеся".into(), String::new()));
            }
            playlists_xml(&pls).into_bytes()
        }
        "/playlist" => {
            let pid = param("id").unwrap_or_else(|| "VLWL".into());
            let bid = if pid.starts_with("VL") || pid.starts_with("FE") {
                pid
            } else {
                format!("VL{pid}")
            };
            let token = auth::access_token(&agent).ok().flatten();
            let token = token.as_ref().map(|access| access.token.as_str());
            match browse(&agent, &bid, token) {
                Ok(data) => {
                    let mut items = Vec::new();
                    collect(&data, &mut items);
                    list_xml(&items, state).into_bytes()
                }
                Err(error) => format!(
                    "<MediaContainer><Directory title=\"{}\" key=\"/playlists\"/></MediaContainer>",
                    escape(&format!("Ошибка: {error}"))
                )
                .into_bytes(),
            }
        }
        _ => {
            let token = auth::access_token(&agent).ok().flatten();
            let token = token.as_ref().map(|access| access.token.as_str());
            let result = match route.as_str() {
                "/home" => browse(&agent, "FEwhat_to_watch", token),
                "/subs" => browse(&agent, "FEsubscriptions", token),
                "/history" => browse(&agent, "FEhistory", token),
                /* TVHTML5 has no FEmusic_home (400); the liked music shelf is the
                   closest thing to a music home, with the library as a fallback. */
                "/music" => match browse(&agent, "FEmusic_liked_videos", token) {
                    Ok(data) => {
                        let mut items = Vec::new();
                        collect(&data, &mut items);
                        if !items.is_empty() {
                            return respond(stream, 200, "text/xml; charset=utf-8", list_xml(&items, state).as_bytes());
                        }
                        browse(&agent, "FEmusic_library_landing", token)
                    }
                    Err(_) => browse(&agent, "FEmusic_library_landing", token),
                },
                "/trending" => browse(&agent, "FEtrending", token),
                "/search" => match token {
                    Some(_) => search(&agent, &param("q").unwrap_or_default(), token),
                    None => web_search(&agent, &param("q").unwrap_or_default()),
                },
                _ => return empty(stream, 404),
            };
            match result {
                Ok(data) => {
                    let mut items = Vec::new();
                    collect(&data, &mut items);
                    list_xml(&items, state).into_bytes()
                }
                Err(error) => {
                    let xml = format!(
                        "<MediaContainer><Directory title=\"{}\" key=\"/home\"/></MediaContainer>",
                        escape(&format!("Ошибка: {error}"))
                    );
                    xml.into_bytes()
                }
            }
        }
    };
    respond(stream, 200, "text/xml; charset=utf-8", &body)
}

fn a_of(audio: &Option<String>) -> Option<&String> {
    audio.as_ref()
}

fn fnv(text: &str) -> u64 {
    let mut hash = 0xcbf29ce484222325u64;
    for byte in text.as_bytes() {
        hash ^= *byte as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

fn empty(mut stream: TcpStream, status: u16) -> std::io::Result<()> {
    let _ = write!(
        stream,
        "HTTP/1.1 {status} Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    );
    Ok(())
}

fn respond(mut stream: TcpStream, status: u16, kind: &str, body: &[u8]) -> std::io::Result<()> {
    let head = format!(
        "HTTP/1.1 {status} OK\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes())?;
    stream.write_all(body)
}

/// googlevideo throttles an open-ended Range ("bytes=N-") to about twice the bitrate
/// (~30 KB/s for 128 kb/s audio), while bounded ranges of a few MB arrive at full speed
/// (measured 1.9-2.9 MB/s). After a seek or a resumed start the player then fell 90 s and
/// more behind and dropped all the late audio (silence). So the upstream is read in
/// bounded chunks and stitched into the one response the player asked for.
const UPSTREAM_CHUNK: u64 = 4 * 1024 * 1024;

/// "bytes=S-" / "bytes=S-E" -> (S, Some(E)); None for anything else (suffix ranges, lists).
fn parse_range(range: Option<&str>) -> Option<(u64, Option<u64>)> {
    let Some(range) = range else { return Some((0, None)) };
    let spec = range.trim().strip_prefix("bytes=")?;
    if spec.contains(',') {
        return None;
    }
    let (start, end) = spec.split_once('-')?;
    let start = start.trim().parse::<u64>().ok()?;
    let end = end.trim();
    if end.is_empty() {
        return Some((start, None));
    }
    let end = end.parse::<u64>().ok()?;
    (end >= start).then_some((start, Some(end)))
}

/// "bytes a-b/total" -> total
fn content_range_total(value: &str) -> Option<u64> {
    value.rsplit('/').next()?.trim().parse::<u64>().ok()
}

fn upstream_get(agent: &ureq::Agent, upstream: &str, range: &str) -> Result<ureq::http::Response<ureq::Body>, ureq::Error> {
    agent
        .get(upstream)
        .header("User-Agent", TV_UA)
        .header("Accept-Encoding", "identity")
        .header("Range", range)
        .call()
}

/// Reads [pos, end] from the upstream as a sequence of bounded Range requests.
struct ChunkedUpstream {
    agent: ureq::Agent,
    upstream: String,
    pos: u64,
    end: u64,
    current: Option<Box<dyn Read + Send>>,
}

impl Read for ChunkedUpstream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        loop {
            if self.pos > self.end {
                return Ok(0);
            }
            if self.current.is_none() {
                let last = (self.pos + UPSTREAM_CHUNK - 1).min(self.end);
                let mut attempt = 0;
                let response = loop {
                    match upstream_get(&self.agent, &self.upstream, &format!("bytes={}-{last}", self.pos)) {
                        Ok(r) if r.status().as_u16() == 206 => break r,
                        Ok(r) if attempt >= 2 => {
                            return Err(std::io::Error::other(format!("upstream chunk status {}", r.status())));
                        }
                        Err(e) if attempt >= 2 => return Err(std::io::Error::other(e.to_string())),
                        _ => attempt += 1,
                    }
                };
                self.current = Some(Box::new(response.into_body().into_reader()));
            }
            let reader = self.current.as_mut().unwrap();
            match reader.read(buf) {
                Ok(0) => {
                    /* a chunk ended (short or complete): continue from where it stopped */
                    self.current = None;
                    continue;
                }
                Ok(n) => {
                    self.pos += n as u64;
                    return Ok(n);
                }
                Err(e) => {
                    /* a dropped chunk is asked again from the current position */
                    self.current = None;
                    eprintln!("[yt-proxy] chunk read error at {}: {e}", self.pos);
                    continue;
                }
            }
        }
    }
}

fn proxy_body(
    mut stream: TcpStream,
    agent: &ureq::Agent,
    upstream: &str,
    method: &str,
    is_video: bool,
    range: Option<&str>,
) -> std::io::Result<()> {
    let parsed = if method == "HEAD" { None } else { parse_range(range) };
    /* the first request is already bounded; the rest of the body follows in chunks */
    let first_range = parsed.map(|(start, end)| {
        let last = start + UPSTREAM_CHUNK - 1;
        format!("bytes={start}-{}", end.map_or(last, |e| e.min(last)))
    });
    let mut call = agent
        .get(upstream)
        .header("User-Agent", TV_UA)
        .header("Accept-Encoding", "identity");
    if let Some(first) = &first_range {
        call = call.header("Range", first);
    } else if let Some(range) = range {
        call = call.header("Range", range);
    } else if method == "HEAD" {
        call = call.header("Range", "bytes=0-0");
    }
    let response = match call.call() {
        Ok(response) => response,
        Err(error) => {
            let body = format!("upstream: {error}");
            return respond(stream, 502, "text/plain", body.as_bytes());
        }
    };
    let upstream_status = response.status().as_u16();
    let header = |name: &str| {
        response
            .headers()
            .get(name)
            .and_then(|value| value.to_str().ok())
            .map(str::to_string)
    };
    let content_type = header("content-type");
    let total = header("content-range").as_deref().and_then(content_range_total);
    /* chunked only when the upstream honoured the bounded range and told the length */
    let chunked = match (parsed, total) {
        (Some((start, _)), Some(total)) if upstream_status == 206 && start < total => {
            let (start, end) = parsed.unwrap();
            Some((start, end.map_or(total - 1, |e| e.min(total - 1)), total))
        }
        _ => None,
    };
    let mut head;
    let length;
    if let Some((start, end, total)) = chunked {
        let status = if range.is_some() { 206 } else { 200 };
        head = format!(
            "HTTP/1.1 {status} {}\r\n",
            if status == 206 { "Partial Content" } else { "OK" }
        );
        if let Some(ct) = &content_type {
            head.push_str(&format!("Content-Type: {ct}\r\n"));
        }
        head.push_str(&format!("Content-Length: {}\r\n", end - start + 1));
        if status == 206 {
            head.push_str(&format!("Content-Range: bytes {start}-{end}/{total}\r\n"));
        }
        length = Some(end - start + 1);
    } else {
        head = format!(
            "HTTP/1.1 {} {}\r\n",
            upstream_status,
            response.status().canonical_reason().unwrap_or("Unknown")
        );
        for name in ["content-type", "content-length", "content-range"] {
            if let Some(value) = header(name) {
                let title = match name {
                    "content-type" => "Content-Type",
                    "content-length" => "Content-Length",
                    _ => "Content-Range",
                };
                head.push_str(&format!("{title}: {value}\r\n"));
            }
        }
        length = header("content-length").and_then(|value| value.parse::<u64>().ok());
    }
    head.push_str("Accept-Ranges: bytes\r\nConnection: close\r\n\r\n");
    stream.write_all(head.as_bytes())?;
    if method == "HEAD" || upstream_status == 416 {
        return Ok(());
    }
    let status = if chunked.is_some() { 206 } else { upstream_status };
    let open_range = range.is_none_or(|r| r.ends_with('-'));
    let from_start = range.is_none() || range == Some("bytes=0-");
    let prebuffer_on = std::env::var("XREAL_YT_PREBUFFER").as_deref() != Ok("0");
    let first: Box<dyn Read + Send> = Box::new(response.into_body().into_reader());
    let body: Box<dyn Read + Send> = match chunked {
        Some((start, end, _)) => Box::new(ChunkedUpstream {
            /* the first chunk is in flight; the next request starts where it stops */
            agent: agent.clone(),
            upstream: upstream.to_string(),
            pos: start,
            end,
            current: Some(first),
        }),
        None => first,
    };
    if is_video && open_range && matches!(status, 200 | 206) {
        let target = if prebuffer_on
            && from_start
            && length.is_none_or(|len| len >= crate::proxy::STARTUP_BYTES as u64)
        {
            crate::proxy::STARTUP_BYTES
        } else {
            0
        };
        let timeout = if target > 0 {
            crate::proxy::STARTUP_TIMEOUT
        } else {
            std::time::Duration::ZERO
        };
        return crate::proxy::buffered_body(body, &mut stream, target, timeout);
    }
    let mut body = body;
    let mut buffer = vec![0; 64 * 1024];
    loop {
        match body.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => {
                if stream.write_all(&buffer[..read]).is_err() {
                    break;
                }
            }
            Err(error) => {
                eprintln!("[yt-proxy] upstream: {error}");
                break;
            }
        }
    }
    Ok(())
}

/// Serves the endpoints the Plex-derived YouTube browser expects.
pub fn serve(state: PathBuf, port: u16) -> std::io::Result<()> {
    /* Loopback is preferred: youtube-ui.sh brings it up first, and the device
       cannot reach its own external address. Without it, fall back to every
       interface and advertise whatever address the routing table hands out. */
    let (listener, host) = match TcpListener::bind(("127.0.0.1", port)) {
        Ok(listener) => (listener, "127.0.0.1".to_string()),
        Err(_) => (TcpListener::bind(("0.0.0.0", port))?, crate::local_ip()),
    };
    println!("URL=http://{host}:{port}");
    let shared_agent = Arc::new(agent());
    let streams: Streams = Mutex::new(HashMap::new());
    let streams = Arc::new(streams);
    let pending: Arc<Mutex<Option<auth::DeviceLogin>>> =
        Arc::new(Mutex::new(None));
    for incoming in listener.incoming() {
        let Ok(stream) = incoming else { continue };
        let agent = Arc::clone(&shared_agent);
        let state = state.clone();
        let streams = streams.clone();
        let pending = pending.clone();
        thread::spawn(move || {
            let _ = handle(stream, agent, &state, &streams, &pending);
        });
    }
    Ok(())
}

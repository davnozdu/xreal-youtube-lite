mod auth;
mod bridge;

/// The address to advertise to ourselves: loopback is not configured on the
/// glasses, so ask the routing table which source address it would use.
pub fn local_ip() -> String {
    if let Ok(socket) = std::net::UdpSocket::bind("0.0.0.0:0") {
        if socket.connect("8.8.8.8:53").is_ok() {
            if let Ok(addr) = socket.local_addr() {
                let ip = addr.ip().to_string();
                if ip != "0.0.0.0" {
                    return ip;
                }
            }
        }
    }
    "127.0.0.1".to_string()
}
mod player;
mod proxy;
mod sponsor;

use serde::Deserialize;
use std::error::Error;
use std::fs::File;
use std::io::{BufRead, BufReader, Read};
use std::time::Duration;

const PAGE_LIMIT: u64 = 2 * 1024 * 1024;
/// The glasses decode 1080p H.264; larger renditions are never requested.
const MAX_HEIGHT: u16 = 1080;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PlayerResponse {
    video_details: Option<VideoDetails>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct VideoDetails {
    video_id: String,
    title: String,
    #[serde(default)]
    short_description: String,
}

fn read_video_details(body: impl Read, id: &str) -> Result<VideoDetails, Box<dyn Error>> {
    let mut reader = BufReader::new(body.take(PAGE_LIMIT));
    let mut segment = Vec::new();

    while reader.read_until(b'=', &mut segment)? != 0 {
        if let Some(prefix) = segment.strip_suffix(b"=")
            && prefix
                .trim_ascii_end()
                .ends_with(b"var ytInitialPlayerResponse")
        {
            let response =
                PlayerResponse::deserialize(&mut serde_json::Deserializer::from_reader(reader))?;
            return response
                .video_details
                .filter(|details| details.video_id == id && !details.title.is_empty())
                .ok_or_else(|| "YouTube did not return public details for this video".into());
        }
        segment.clear();
    }

    Err("YouTube player metadata was not found".into())
}

#[derive(Deserialize)]
struct Inventory {
    #[serde(default)]
    title: Option<String>,
    formats: Vec<Format>,
    #[serde(default)]
    language: Option<String>,
}

#[derive(Deserialize)]
struct Format {
    format_id: String,
    protocol: Option<String>,
    ext: Option<String>,
    vcodec: Option<String>,
    acodec: Option<String>,
    fps: Option<f64>,
    height: Option<u16>,
    filesize: Option<u64>,
    tbr: Option<f64>,
    abr: Option<f64>,
    language: Option<String>,
    language_preference: Option<i16>,
    format_note: Option<String>,
    has_drm: Option<bool>,
    #[serde(default)]
    url: String,
}

fn select_tracks(
    inventory: &Inventory,
    limit: u64,
    max_fps: f64,
    max_height: u16,
) -> Result<(&str, Option<&str>), Box<dyn Error>> {
    // yt-dlp marks the original rendition with language_preference = 10 only when
    // the video actually has dubs or audio descriptions. A plain video carries no
    // such marker at all (its only track is -1), so "no marker anywhere" means
    // every AAC track is acceptable; with markers, only the original one is.
    let marked_original = inventory
        .formats
        .iter()
        .any(|format| format.language_preference == Some(10));
    let not_dub_note = |note: Option<&str>| {
        let note = note.unwrap_or_default().to_ascii_lowercase();
        !(note.contains("drc") || note.contains("dubbed") || note.contains("descriptive"))
    };
    let original_audio = |format: &Format| {
        format
            .acodec
            .as_deref()
            .is_some_and(|codec| codec.starts_with("mp4a"))
            && not_dub_note(format.format_note.as_deref())
            && if marked_original {
                format.language_preference == Some(10)
            } else {
                match (&format.language, &inventory.language) {
                    (None, _) => true,
                    (Some(track), Some(video)) => track == video,
                    // YouTube labelled the track but the video language is
                    // unknown: do not gamble on a dub.
                    (Some(_), None) => false,
                }
            }
    };
    let usable = |format: &&Format| {
        format.protocol.as_deref() == Some("https")
            && format.has_drm != Some(true)
            && format.filesize.is_none_or(|size| size <= limit)
            && !format.format_id.is_empty()
            && format
                .format_id
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
    };
    let audio = inventory
        .formats
        .iter()
        .filter(usable)
        .filter(|format| {
            format.ext.as_deref() == Some("m4a")
                && format.vcodec.as_deref() == Some("none")
                && original_audio(format)
        })
        .min_by(|a, b| {
            let rate = |format: &Format| format.abr.or(format.tbr).unwrap_or(f64::INFINITY);
            let lc = |format: &Format| format.acodec.as_deref() == Some("mp4a.40.2");
            lc(b).cmp(&lc(a)).then_with(|| rate(a).total_cmp(&rate(b)))
        });
    let video = inventory
        .formats
        .iter()
        .filter(usable)
        .filter(|format| {
            format.ext.as_deref() == Some("mp4")
                && format
                    .vcodec
                    .as_deref()
                    .is_some_and(|codec| codec.starts_with("avc1"))
                && format.fps.is_some_and(|fps| (1.0..=120.0).contains(&fps))
                && format
                    .height
                    .is_some_and(|height| (1..=max_height).contains(&height))
                && (original_audio(format)
                    || (audio.is_some() && format.acodec.as_deref() == Some("none")))
        })
        // Resolution first: 1080p is the normal case and the glasses decode it,
        // lower renditions are only the fallback. The frame-rate limit is a
        // preference, not a veto: a 1080p60-only video still wins over 720p30.
        .max_by(|a, b| {
            a.height
                .cmp(&b.height)
                .then_with(|| {
                    let within = |format: &Format| {
                        format.fps.is_some_and(|fps| fps <= max_fps)
                    };
                    within(a).cmp(&within(b))
                })
                .then_with(|| {
                    a.fps
                        .unwrap_or_default()
                        .total_cmp(&b.fps.unwrap_or_default())
                })
                .then_with(|| original_audio(a).cmp(&original_audio(b)))
                /* Same height and same frame rate: take the cheapest rendition. The panel
                 * cannot show the difference between 1.5 and 3 Mbit/s of 1080p, but the
                 * proxy fetch pays for it - googlevideo delivers close to real time over a
                 * tethered link, and the heavy variant left the opening half minute starved
                 * (decode 37 ms a frame, because that timer covers waiting for the packet). */
                .then_with(|| {
                    let rate = |format: &Format| format.tbr.unwrap_or(f64::INFINITY);
                    rate(b).total_cmp(&rate(a))
                })
        })
        .ok_or("No compatible H.264 video and original AAC track within the cache limit")?;
    let separate = audio.filter(|_| video.acodec.as_deref() == Some("none"));
    Ok((
        &video.format_id,
        separate.map(|format| format.format_id.as_str()),
    ))
}

fn main() -> Result<(), Box<dyn Error>> {
    let mut args = std::env::args().skip(1);
    let id = args.next().ok_or("Usage: xreal-yt-meta VIDEO_ID")?;
    if id == "import-cookies" {
        let path = args.next().ok_or("Missing cookies file path")?;
        let mut source = BufReader::new(File::open(path)?);
        let mut header = String::new();
        source.by_ref().take(128).read_line(&mut header)?;
        if !matches!(
            header.trim_end(),
            "# Netscape HTTP Cookie File" | "# HTTP Cookie File"
        ) {
            return Err("Expected a Netscape-format cookies file".into());
        }
        let target = auth::state_dir()?.join("cookies.txt");
        auth::private_write(&target, |file| {
            use std::io::Write;
            file.write_all(header.as_bytes())?;
            std::io::copy(&mut source, file)?;
            Ok(())
        })?;
        // A fresh jar must be tried again even if the previous one was rejected.
        let _ = std::fs::remove_file(auth::state_dir()?.join("cookies.rejected"));
        println!("Browser cookies saved.");
        return Ok(());
    }
    if id == "watch" {
        let video = args.next().ok_or("Missing video ID")?;
        let inventory = args.next().ok_or("Missing format inventory")?;
        let program = args.next().ok_or("Missing player path")?;
        let extra: Vec<String> = args.collect();
        let state = auth::state_dir()?;
        let title = std::fs::read(&inventory)
            .ok()
            .and_then(|data| serde_json::from_slice::<Inventory>(&data).ok())
            .and_then(|parsed| parsed.title)
            .unwrap_or_default();
        return match player::watch(&video, &inventory, &program, &extra, &state, &title)? {
            0 => Ok(()),
            code => std::process::exit(code),
        };
    }
    if id == "account-history" {
        let agent: ureq::Agent = ureq::Agent::config_builder().build().into();
        let access = auth::access_token(&agent)?.ok_or("Sign in on YouTube Local first")?;
        return auth::account_history(&agent, &access);
    }
    if id == "serve" {
        let port = args
            .next()
            .and_then(|value| value.parse().ok())
            .unwrap_or(27200);
        let state = auth::state_dir()?;
        return bridge::serve(state, port).map_err(|error| error.into());
    }
    if id == "history" {
        let state = auth::state_dir()?;
        print!("{}", player::history(&state));
        return Ok(());
    }
    if id == "urls" {
        let path = args.next().ok_or("Missing format inventory")?;
        let format = args.next().ok_or("Missing format list")?;
        let inventory: Inventory = serde_json::from_slice(&std::fs::read(path)?)?;
        let mut out = Vec::new();
        for part in format.split(',') {
            // A trailing -N is the audio track id chosen by select, not part of
            // the format id.
            let wanted = part.split('-').next().unwrap_or(part);
            let found = inventory
                .formats
                .iter()
                .find(|format| format.format_id == wanted)
                .ok_or_else(|| format!("Format {wanted} is not in the inventory"))?;
            if found.url.is_empty() {
                return Err(format!("Format {wanted} carries no direct URL").into());
            }
            out.push(found.url.clone());
        }
        for url in out {
            println!("{url}");
        }
        return Ok(());
    }
    if id == "serve" {
        let video = args.next().ok_or("Missing upstream URL")?;
        let audio = args.next();
        let proxy = proxy::start(&video, audio.as_deref())?;
        println!("{}", proxy.video);
        if let Some(audio) = &proxy.audio {
            println!("{audio}");
        }
        // The accepting thread is detached: keep the process alive for the player.
        loop {
            std::thread::sleep(Duration::from_secs(3600));
        }
    }
    if id == "select" {
        let path = args.next().ok_or("Missing format inventory")?;
        let limit: u64 = args.next().ok_or("Missing cache limit")?.parse()?;
        let max_fps: u8 = args.next().ok_or("Missing frame rate limit")?.parse()?;
        if !(1..=60).contains(&max_fps) {
            return Err("The frame rate limit must be between 1 and 60".into());
        }
        let inventory = serde_json::from_reader(BufReader::new(File::open(path)?))?;
        let max_height = std::env::var("XREAL_YT_MAX_HEIGHT")
            .ok()
            .and_then(|value| value.parse::<u16>().ok())
            .unwrap_or(MAX_HEIGHT)
            .clamp(144, MAX_HEIGHT);
        let (video, audio) = select_tracks(&inventory, limit, f64::from(max_fps), max_height)?;
        match audio {
            Some(audio) => println!("{video},{audio}"),
            None => println!("{video}"),
        }
        return Ok(());
    }
    let mut config = ureq::Agent::config_builder()
        .https_only(true)
        .timeout_global(Some(Duration::from_secs(20)));
    if let Some(proxy) = std::env::var("XREAL_YT_PROXY")
        .ok()
        .filter(|value| !value.is_empty())
    {
        config = config.proxy(Some(ureq::Proxy::new(&proxy)?));
    }
    let agent = ureq::Agent::new_with_config(config.build());
    if matches!(id.as_str(), "login" | "login-portal") {
        return auth::login(&agent, id == "login-portal");
    }
    if id == "search" {
        let query = args.next().ok_or("Missing search query")?;
        let access = auth::access_token(&agent)?.ok_or("Sign in to search YouTube")?;
        return auth::search(&agent, &query, &access);
    }
    if id.len() != 11
        || !id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-')
    {
        return Err("Expected an 11-character YouTube video ID".into());
    }
    if let Some(token) = auth::access_token(&agent)? {
        return auth::describe(&agent, &id, &token);
    }
    let response = agent
        .get("https://www.youtube.com/watch")
        .query("v", &id)
        .call()?;
    let details = read_video_details(response.into_body().into_reader(), &id)?;
    println!("{}\n{}", details.title, details.short_description);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefers_1080p_and_only_then_the_frame_rate_limit() {
        let inventory: Inventory = serde_json::from_str(r#"{"language":"en","formats":[
          {"format_id":"137","protocol":"https","ext":"mp4","vcodec":"avc1.640028","acodec":"none","fps":30,"height":1080},
          {"format_id":"136","protocol":"https","ext":"mp4","vcodec":"avc1.4D401F","acodec":"none","fps":60,"height":720},
          {"format_id":"140","protocol":"https","ext":"m4a","vcodec":"none","acodec":"mp4a.40.2","language":"en","language_preference":-1}
        ]}"#).unwrap();
        assert_eq!(
            select_tracks(&inventory, u64::MAX, 30.0, MAX_HEIGHT).unwrap(),
            ("137", Some("140"))
        );
        // A 60 fps upload only offers 1080p as 1080p60: resolution still wins.
        let inventory: Inventory = serde_json::from_str(r#"{"language":"en","formats":[
          {"format_id":"137","protocol":"https","ext":"mp4","vcodec":"avc1.640028","acodec":"none","fps":60,"height":1080},
          {"format_id":"136","protocol":"https","ext":"mp4","vcodec":"avc1.4D401F","acodec":"none","fps":30,"height":720},
          {"format_id":"140","protocol":"https","ext":"m4a","vcodec":"none","acodec":"mp4a.40.2","language":"en","language_preference":-1}
        ]}"#).unwrap();
        assert_eq!(
            select_tracks(&inventory, u64::MAX, 30.0, MAX_HEIGHT).unwrap(),
            ("137", Some("140"))
        );
    }

    #[test]
    fn selects_unmarked_original_audio_of_a_plain_video() {
        // A video without dubs: yt-dlp marks its only AAC track -1 and the
        // inventory carries the video language; nothing carries 10.
        let inventory: Inventory = serde_json::from_str(r#"{"language":"en","formats":[
          {"format_id":"136","protocol":"https","ext":"mp4","vcodec":"avc1.4D401F","acodec":"none","fps":25,"height":720},
          {"format_id":"18","protocol":"https","ext":"mp4","vcodec":"avc1.42001E","acodec":"mp4a.40.2","fps":25,"height":360,"language":"en","language_preference":-1},
          {"format_id":"140","protocol":"https","ext":"m4a","vcodec":"none","acodec":"mp4a.40.2","language":"en","language_preference":-1}
        ]}"#).unwrap();
        assert_eq!(
            select_tracks(&inventory, u64::MAX, 30.0, MAX_HEIGHT).unwrap(),
            ("136", Some("140"))
        );
    }

    #[test]
    fn rejects_every_dub_when_the_original_is_limited() {
        let inventory: Inventory = serde_json::from_str(r#"{"language":"en-US","formats":[
          {"format_id":"137","protocol":"https","ext":"mp4","vcodec":"avc1","acodec":"none","fps":25,"height":720},
          {"format_id":"original","protocol":"https","ext":"m4a","vcodec":"none","acodec":"mp4a.40.2","language":"en-US","language_preference":10,"filesize":1000000},
          {"format_id":"dub","protocol":"https","ext":"m4a","vcodec":"none","acodec":"mp4a.40.2","language":"de","language_preference":-1}
        ]}"#).unwrap();
        assert_eq!(
            select_tracks(&inventory, 2_000_000, 30.0, MAX_HEIGHT).unwrap(),
            ("137", Some("original"))
        );
        let mut inventory = inventory;
        inventory
            .formats
            .retain(|format| format.format_id != "original");
        assert!(select_tracks(&inventory, 2_000_000, 30.0, MAX_HEIGHT).is_err());
    }

    #[test]
    fn reads_full_description_from_embedded_json() {
        let html = br#"<script>var dummy = true; var ytInitialPlayerResponse = {"streamingData":{},"videoDetails":{"videoId":"aqz-KE-bpKQ","title":"Sample","shortDescription":"First line\n\u0412\u0438\u0434\u0435\u043e"}}</script>"#;
        let details = read_video_details(html.as_slice(), "aqz-KE-bpKQ").unwrap();
        assert_eq!(details.title, "Sample");
        assert_eq!(details.short_description, "First line\nВидео");
    }

    #[test]
    fn rejects_metadata_for_another_video() {
        let html = br#"var ytInitialPlayerResponse = {"videoDetails":{"videoId":"aaaaaaaaaaa","title":"Other video"}}"#;
        assert!(read_video_details(html.as_slice(), "aqz-KE-bpKQ").is_err());
    }

    #[test]
    fn selects_sixty_fps_with_original_audio_only() {
        let inventory: Inventory = serde_json::from_str(r#"{"language":"en","formats":[
          {"format_id":"720p60","protocol":"https","ext":"mp4","vcodec":"avc1","acodec":"none","fps":60,"height":720},
          {"format_id":"720p61","protocol":"https","ext":"mp4","vcodec":"avc1","acodec":"none","fps":61,"height":720},
          {"format_id":"av1","protocol":"https","ext":"mp4","vcodec":"av01","acodec":"none","fps":60,"height":720},
          {"format_id":"original","protocol":"https","ext":"m4a","vcodec":"none","acodec":"mp4a.40.2","language":"en","language_preference":10},
          {"format_id":"dub","protocol":"https","ext":"m4a","vcodec":"none","acodec":"mp4a.40.2","language":"de","language_preference":5},
          {"format_id":"unmarked","protocol":"https","ext":"m4a","vcodec":"none","acodec":"mp4a.40.2"}
        ]}"#).unwrap();
        assert_eq!(
            select_tracks(&inventory, u64::MAX, 60.0, MAX_HEIGHT).unwrap(),
            ("720p60", Some("original"))
        );
        let mut inventory = inventory;
        inventory.formats.retain(|format| {
            format.format_id != "original" && format.format_id != "unmarked"
        });
        assert!(select_tracks(&inventory, u64::MAX, 60.0, MAX_HEIGHT).is_err());
    }
}

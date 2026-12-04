mod auth;
mod sponsor;

use serde::Deserialize;
use std::error::Error;
use std::fs::File;
use std::io::{BufRead, BufReader, Read};
use std::time::Duration;

const PAGE_LIMIT: u64 = 2 * 1024 * 1024;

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
    formats: Vec<Format>,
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
}

fn select_tracks(
    inventory: &Inventory,
    limit: u64,
    max_fps: f64,
) -> Result<(&str, Option<&str>), Box<dyn Error>> {
    let has_named_audio = inventory.formats.iter().any(|format| {
        format.language.is_some()
            || format.language_preference.is_some_and(|rank| rank >= 0)
            || format.format_note.as_deref().is_some_and(|note| {
                let note = note.to_ascii_lowercase();
                note.contains("dubbed") || note.contains("descriptive")
            })
    });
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
    let original_audio = |format: &Format| {
        format
            .acodec
            .as_deref()
            .is_some_and(|codec| codec.starts_with("mp4a"))
            && (format.language_preference == Some(10) || !has_named_audio)
            && !format.format_note.as_deref().is_some_and(|note| {
                let note = note.to_ascii_lowercase();
                note.contains("drc") || note.contains("dubbed") || note.contains("descriptive")
            })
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
                && format.fps.is_some_and(|fps| (1.0..=max_fps).contains(&fps))
                && format
                    .height
                    .is_some_and(|height| (1..=720).contains(&height))
                && (original_audio(format)
                    || (audio.is_some() && format.acodec.as_deref() == Some("none")))
        })
        .max_by(|a, b| {
            a.fps
                .unwrap_or_default()
                .total_cmp(&b.fps.unwrap_or_default())
                .then_with(|| a.height.cmp(&b.height))
                .then_with(|| original_audio(a).cmp(&original_audio(b)))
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
        println!("Browser cookies saved.");
        return Ok(());
    }
    if id == "play-with-sponsorblock" {
        let inventory = args.next().ok_or("Missing format inventory")?;
        let program = args.next().ok_or("Missing player path")?;
        let status = sponsor::play(&inventory, &program, args.collect())?;
        std::process::exit(status.code().unwrap_or(1));
    }
    if id == "select" {
        let path = args.next().ok_or("Missing format inventory")?;
        let limit: u64 = args.next().ok_or("Missing cache limit")?.parse()?;
        let max_fps: u8 = args.next().ok_or("Missing frame rate limit")?.parse()?;
        if !(1..=60).contains(&max_fps) {
            return Err("The frame rate limit must be between 1 and 60".into());
        }
        let inventory = serde_json::from_reader(BufReader::new(File::open(path)?))?;
        let (video, audio) = select_tracks(&inventory, limit, f64::from(max_fps))?;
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
        let inventory: Inventory = serde_json::from_str(r#"{"formats":[
          {"format_id":"720p60","protocol":"https","ext":"mp4","vcodec":"avc1","acodec":"none","fps":60,"height":720},
          {"format_id":"720p61","protocol":"https","ext":"mp4","vcodec":"avc1","acodec":"none","fps":61,"height":720},
          {"format_id":"av1","protocol":"https","ext":"mp4","vcodec":"av01","acodec":"none","fps":60,"height":720},
          {"format_id":"original","protocol":"https","ext":"m4a","vcodec":"none","acodec":"mp4a.40.2","language":"en","language_preference":10},
          {"format_id":"dub","protocol":"https","ext":"m4a","vcodec":"none","acodec":"mp4a.40.2","language":"de","language_preference":5},
          {"format_id":"unmarked","protocol":"https","ext":"m4a","vcodec":"none","acodec":"mp4a.40.2"}
        ]}"#).unwrap();
        assert_eq!(
            select_tracks(&inventory, u64::MAX, 60.0).unwrap(),
            ("720p60", Some("original"))
        );
        let mut inventory = inventory;
        inventory
            .formats
            .retain(|format| format.format_id != "original");
        assert!(select_tracks(&inventory, u64::MAX, 60.0).is_err());
    }
}

use crate::{auth, proxy, sponsor};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

/// Where the client stopped in a video, so the next launch resumes there.
#[derive(Default, Serialize, Deserialize)]
struct Saved {
    position_ms: i64,
    #[serde(default)]
    duration_ms: i64,
    /// Kept so the on-glasses history can list a title without a network call.
    #[serde(default)]
    title: String,
    /// Unix milliseconds of the last save; the history is sorted by this.
    #[serde(default)]
    updated_ms: i64,
    /// Set when the video was watched to the end, so it stays in the history
    /// without being resumed.
    #[serde(default)]
    watched: bool,
}

type Positions = BTreeMap<String, Saved>;

const RESUME_AFTER_MS: i64 = 5_000;
const CLOSE_TO_END_MS: i64 = 15_000;

fn load(path: &Path) -> Positions {
    fs::read(path)
        .ok()
        .and_then(|data| serde_json::from_slice(&data).ok())
        .unwrap_or_default()
}

fn save(path: &Path, positions: &Positions) {
    let Ok(json) = serde_json::to_vec(positions) else {
        return;
    };
    let _ = auth::private_write(path, |file| {
        file.write_all(&json)?;
        Ok(())
    });
}

/// Runs the native player and keeps the position: it resumes from the saved
/// millisecond, writes the position while playing and when paused, and drops the
/// entry once the video is close to its end. SponsorBlock seeks are applied on
/// the same status stream.
///
/// Returns 4 when the player never reached playback and failed, so the caller can
/// fall back from streaming to a download.
pub fn watch(
    video: &str,
    inventory: &str,
    player: &str,
    args: &[String],
    state: &Path,
    title: &str,
) -> io::Result<i32> {
    let ranges = sponsor::ranges(inventory)?;
    let path = state.join("positions.json");
    let mut positions = load(&path);
    let resume = positions
        .get(video)
        .map(|saved| saved.position_ms)
        .filter(|&ms| ms > RESUME_AFTER_MS);

    // The local proxy terminates HTTPS for the player's libavformat. Without
    // the URL variables the player gets the local file path from the caller.
    let mut owned = args.to_vec();
    let upstream_video = std::env::var("XREAL_YT_VIDEO_URL")
        .ok()
        .filter(|url| !url.is_empty());
    let upstream_audio = std::env::var("XREAL_YT_AUDIO_URL")
        .ok()
        .filter(|url| !url.is_empty());
    let proxy = if let Some(url) = &upstream_video {
        let prebuffer = std::env::var("XREAL_YT_PREBUFFER").as_deref() != Ok("0");
        let proxy = proxy::start(url, upstream_audio.as_deref(), prebuffer)?;
        if let Some(audio) = &proxy.audio {
            owned.push("--audio-url".into());
            owned.push(audio.clone());
        }
        owned.push(proxy.video.clone());
        Some(proxy)
    } else {
        None
    };

    let (control, mut commands) = io::pipe()?;
    let (mut statuses, status) = io::pipe()?;
    let control_fd = control.as_raw_fd();
    let status_fd = status.as_raw_fd();
    let mut command = Command::new(player);
    // The player stops parsing at the first non-flag argument, so its own
    // options must come before the caller's list, which ends with the media path.
    command
        .arg("--status-fd")
        .arg(status_fd.to_string())
        .arg("--control-fd")
        .arg(control_fd.to_string());
    if let Some(ms) = resume {
        command.arg("--start-ms").arg(ms.to_string());
    }
    command.args(&owned);
    // The player wants nonblocking writes on the control pipe; the descriptors
    // have to survive exec in the child only.
    unsafe {
        command.pre_exec(move || {
            if libc::fcntl(control_fd, libc::F_SETFL, libc::O_NONBLOCK) < 0
                || libc::fcntl(control_fd, libc::F_SETFD, 0) < 0
                || libc::fcntl(status_fd, libc::F_SETFD, 0) < 0
            {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = command.spawn()?;
    drop(control);
    drop(status);

    let mut report = [0; 40];
    let mut position = 0;
    let mut duration = 0;
    let mut played = false;
    let mut last_skip = None;
    let mut saved_at = Instant::now();
    while statuses.read_exact(&mut report).is_ok() {
        position = i64::from_le_bytes(report[0..8].try_into().unwrap());
        duration = i64::from_le_bytes(report[8..16].try_into().unwrap());
        let phase = i32::from_le_bytes(report[16..20].try_into().unwrap());
        let seekable = i32::from_le_bytes(report[32..36].try_into().unwrap());
        if !played && phase == 1 {
            played = true;
            if let Some(proxy) = &proxy {
                proxy.playback_started();
            }
        }
        if let Some(target) = sponsor::skip_target(&report, &ranges) {
            if last_skip != Some(target) && seekable == 1 {
                let mut seek = [0; 16];
                seek[..8].copy_from_slice(&target.to_le_bytes());
                seek[8..12].copy_from_slice(&3_i32.to_le_bytes());
                if commands.write_all(&seek).is_err() {
                    break;
                }
                last_skip = Some(target);
            }
        } else {
            last_skip = None;
        }
        if phase == 2 || (phase == 1 && saved_at.elapsed() >= Duration::from_secs(5)) {
            remember(&mut positions, video, title, position, duration);
            save(&path, &positions);
            saved_at = Instant::now();
        }
    }
    drop(commands);
    drop(statuses);
    let status = child.wait()?;
    remember(&mut positions, video, title, position, duration);
    save(&path, &positions);
    if !played && !status.success() {
        return Ok(4);
    }
    Ok(status.code().unwrap_or(1))
}

fn remember(positions: &mut Positions, video: &str, title: &str, position: i64, duration: i64) {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as i64)
        .unwrap_or(0);
    let entry = positions.entry(video.to_string()).or_default();
    if !title.is_empty() {
        entry.title = title.to_string();
    }
    entry.duration_ms = if duration > 0 { duration } else { entry.duration_ms };
    entry.updated_ms = now;
    if entry.duration_ms > 0 && position >= entry.duration_ms - CLOSE_TO_END_MS {
        // Finished: keep it in the history, but there is nothing to resume.
        entry.watched = true;
        entry.position_ms = 0;
        return;
    }
    if position <= RESUME_AFTER_MS {
        if entry.watched {
            entry.position_ms = 0;
        } else if entry.duration_ms == 0 {
            positions.remove(video);
        } else {
            entry.position_ms = position.max(0);
        }
        return;
    }
    entry.watched = false;
    entry.position_ms = position;
}

fn stamp(ms: i64) -> String {
    let seconds = ms.max(0) / 1000;
    format!("{}:{:02}", seconds / 60, seconds % 60)
}

/// One line per video, newest first: `id\ttitle — 12:34 / 45:00`.
pub fn history(state: &Path) -> String {
    let positions = load(&state.join("positions.json"));
    let mut entries: Vec<_> = positions.iter().collect();
    entries.sort_by_key(|(_, saved)| -saved.updated_ms);
    let mut out = String::new();
    for (id, saved) in entries.into_iter().take(40) {
        let title = if saved.title.is_empty() { id.as_str() } else { saved.title.as_str() };
        let progress = if saved.watched || saved.duration_ms == 0 {
            if saved.watched { "watched".to_string() } else { String::new() }
        } else {
            format!("{} / {}", stamp(saved.position_ms), stamp(saved.duration_ms))
        };
        let suffix = if progress.is_empty() { String::new() } else { format!("  —  {progress}") };
        out.push_str(id);
        out.push('\t');
        out.push_str(title);
        out.push_str(&suffix);
        out.push('\n');
    }
    out
}

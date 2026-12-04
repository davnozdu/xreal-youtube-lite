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
) -> io::Result<i32> {
    let ranges = sponsor::ranges(inventory)?;
    let path = state.join("positions.json");
    let mut positions = load(&path);
    let resume = positions
        .get(video)
        .map(|saved| saved.position_ms)
        .filter(|&ms| ms > RESUME_AFTER_MS);

    // Streaming: the signed HTTPS URLs are proxied through 127.0.0.1 because the
    // player's libavformat has no TLS. Without the variables the player gets the
    // local file path from the caller.
    let mut owned = args.to_vec();
    let upstream_video = std::env::var("XREAL_YT_VIDEO_URL")
        .ok()
        .filter(|url| !url.is_empty());
    let upstream_audio = std::env::var("XREAL_YT_AUDIO_URL")
        .ok()
        .filter(|url| !url.is_empty());
    if let Some(url) = &upstream_video {
        let proxy = proxy::start(url, upstream_audio.as_deref())?;
        if let Some(audio) = &proxy.audio {
            owned.push("--audio-url".into());
            owned.push(audio.clone());
        }
        owned.push(proxy.video.clone());
    }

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
        played |= phase == 1;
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
            remember(&mut positions, video, position, duration);
            save(&path, &positions);
            saved_at = Instant::now();
        }
    }
    drop(commands);
    drop(statuses);
    let status = child.wait()?;
    remember(&mut positions, video, position, duration);
    save(&path, &positions);
    if !played && !status.success() {
        return Ok(4);
    }
    Ok(status.code().unwrap_or(1))
}

fn remember(positions: &mut Positions, video: &str, position: i64, duration: i64) {
    if duration > 0 && position >= duration - CLOSE_TO_END_MS {
        positions.remove(video);
        return;
    }
    if position <= RESUME_AFTER_MS {
        positions.remove(video);
        return;
    }
    positions.insert(
        video.to_string(),
        Saved {
            position_ms: position,
            duration_ms: duration,
        },
    );
}

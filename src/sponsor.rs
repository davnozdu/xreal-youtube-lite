use serde::Deserialize;
use std::fs::File;
use std::io::{self, BufReader, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::process::{Command, ExitStatus};

#[derive(Deserialize)]
struct Chapters {
    #[serde(default)]
    sponsorblock_chapters: Vec<Chapter>,
}

#[derive(Deserialize)]
struct Chapter {
    category: String,
    #[serde(rename = "type")]
    action: String,
    start_time: f64,
    end_time: f64,
}

pub fn play(inventory: &str, program: &str, args: Vec<String>) -> io::Result<ExitStatus> {
    let chapters: Chapters = serde_json::from_reader(BufReader::new(File::open(inventory)?))?;
    let ranges: Vec<_> = chapters
        .sponsorblock_chapters
        .into_iter()
        .filter(|chapter| {
            chapter.category == "sponsor"
                && chapter.action == "skip"
                && chapter.start_time >= 0.0
                && chapter.end_time > chapter.start_time
                && chapter.end_time < i64::MAX as f64 / 1000.0
        })
        .map(|chapter| {
            (
                (chapter.start_time * 1000.0) as i64,
                (chapter.end_time * 1000.0).ceil() as i64,
            )
        })
        .collect();
    let mut player = Command::new(program);
    if ranges.is_empty() {
        return Err(player.args(args).exec());
    }

    let (control, mut commands) = io::pipe()?;
    let (mut statuses, status) = io::pipe()?;
    let control_fd = control.as_raw_fd();
    let status_fd = status.as_raw_fd();
    player
        .arg("--control-fd")
        .arg(control_fd.to_string())
        .arg("--status-fd")
        .arg(status_fd.to_string())
        .args(args);
    // The launcher gives the player a nonblocking control pipe and these
    // descriptors must survive exec in the child only.
    unsafe {
        player.pre_exec(move || {
            if libc::fcntl(control_fd, libc::F_SETFL, libc::O_NONBLOCK) < 0
                || libc::fcntl(control_fd, libc::F_SETFD, 0) < 0
                || libc::fcntl(status_fd, libc::F_SETFD, 0) < 0
            {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }

    let mut child = player.spawn()?;
    drop(control);
    drop(status);
    let mut report = [0; 40];
    let mut last_skip = None;
    while statuses.read_exact(&mut report).is_ok() {
        if let Some(target) = skip_target(&report, &ranges) {
            if last_skip != Some(target) {
                let mut seek = [0; 16];
                seek[..8].copy_from_slice(&target.to_le_bytes());
                seek[8..12].copy_from_slice(&3_i32.to_le_bytes());
                if commands.write_all(&seek).is_err() {
                    break;
                }
                eprintln!("SponsorBlock: seek to {target} ms");
                last_skip = Some(target);
            }
        } else {
            last_skip = None;
        }
    }
    drop(commands);
    drop(statuses);
    child.wait()
}

fn skip_target(report: &[u8; 40], ranges: &[(i64, i64)]) -> Option<i64> {
    let position = i64::from_le_bytes(report[0..8].try_into().unwrap());
    let duration = i64::from_le_bytes(report[8..16].try_into().unwrap());
    let phase = i32::from_le_bytes(report[16..20].try_into().unwrap());
    let seekable = i32::from_le_bytes(report[32..36].try_into().unwrap());
    if phase != 1 || seekable != 1 || duration <= 0 {
        return None;
    }
    ranges
        .iter()
        .copied()
        .filter(|&(start, end)| start <= position && position < end && end < duration)
        .map(|(_, end)| end)
        .max()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_skips_inside_a_seekable_playing_segment() {
        let mut report = [0; 40];
        report[..8].copy_from_slice(&2000_i64.to_le_bytes());
        report[8..16].copy_from_slice(&10000_i64.to_le_bytes());
        report[16..20].copy_from_slice(&1_i32.to_le_bytes());
        report[32..36].copy_from_slice(&1_i32.to_le_bytes());
        assert_eq!(skip_target(&report, &[(1000, 3000)]), Some(3000));
        assert_eq!(skip_target(&report, &[(2001, 3000)]), None);
        assert_eq!(skip_target(&report, &[(1000, 10000)]), None);
        report[16..20].copy_from_slice(&2_i32.to_le_bytes());
        assert_eq!(skip_target(&report, &[(1000, 3000)]), None);
    }
}

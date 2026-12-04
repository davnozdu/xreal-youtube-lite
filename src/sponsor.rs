use serde::Deserialize;
use std::fs::File;
use std::io::{self, BufReader};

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

/// Sponsor segments that the player should seek over, in milliseconds.
pub fn ranges(inventory: &str) -> io::Result<Vec<(i64, i64)>> {
    let chapters: Chapters = serde_json::from_reader(BufReader::new(File::open(inventory)?))?;
    Ok(chapters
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
        .collect())
}

/// Where to seek when the playhead enters a segment, from a status report.
pub fn skip_target(report: &[u8; 40], ranges: &[(i64, i64)]) -> Option<i64> {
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

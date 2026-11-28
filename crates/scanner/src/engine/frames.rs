//! How a video's frames look towards its end, what credits detection reads: the reference
//! samples a frame every two seconds from key frames alone (`fps=0.5` after `-skip_frame`,
//! `docs/plex/scanner/analysis.md`, §7) and runs a text detector on each; here ffmpeg's
//! `signalstats` measures each sample's brightness and colour instead, and the scan decides.

use std::path::Path;

use tokio::process::Command;

use crate::engine::{input, output, probe, seconds, ScanError, Tools};
use crate::report::{FrameSignal, FrameSignals, TrackKind};

/// The reference's sampling: a frame every two seconds.
const INTERVAL_MS: u64 = 2_000;

/// Samples the first video track from `from_ms` to the end.
///
/// Only key frames are decoded, which makes reading half an hour of a film a matter of
/// seconds; a sample is the key frame shown at its time.
///
/// # Errors
///
/// [`ScanError::Unsupported`] when the file has no video, [`ScanError::Unreadable`] when ffmpeg
/// cannot decode it.
pub async fn frame_signals(
    tools: &Tools,
    path: &Path,
    from_ms: u64,
) -> Result<FrameSignals, ScanError> {
    let track = probe::tracks(tools, path)
        .await?
        .into_iter()
        .find(|track| track.kind == TrackKind::Video && !track.disposition.attached_picture)
        .map(|track| track.index)
        .ok_or_else(|| ScanError::Unsupported("the file has no video track".to_owned()))?;
    let output = output(
        "ffmpeg",
        Command::new(&tools.ffmpeg)
            .args(["-hide_banner", "-nostats", "-loglevel", "error"])
            .args(["-skip_frame", "nokey", "-ss", &seconds(from_ms), "-i"])
            .arg(input(path))
            .args(["-map", &format!("0:{track}"), "-an", "-sn", "-dn", "-vf"])
            // 8-bit whatever the source, so that every file is measured on one scale.
            .arg(format!(
                "fps=1000/{INTERVAL_MS},scale=320:-2,format=yuv420p,signalstats,\
                 metadata=print:file=-"
            ))
            .args(["-f", "null", "-"]),
    )
    .await?;
    Ok(FrameSignals {
        track,
        interval_ms: INTERVAL_MS,
        samples: samples(&String::from_utf8_lossy(&output.stdout), from_ms),
    })
}

/// Reads what the `metadata` filter prints, a block per frame:
///
/// ```text
/// frame:0    pts:0       pts_time:0
/// lavfi.signalstats.YLOW=16
/// lavfi.signalstats.YHIGH=145
/// lavfi.signalstats.YMAX=200
/// lavfi.signalstats.SATAVG=25.4342
/// ```
///
/// Times start again from 0 at the seek point. A block missing a value is dropped.
fn samples(printed: &str, from_ms: u64) -> Vec<FrameSignal> {
    #[derive(Default)]
    struct Block {
        at_ms: Option<u64>,
        luma_low: Option<f64>,
        luma_high: Option<f64>,
        luma_max: Option<f64>,
        saturation_mean: Option<f64>,
    }
    impl Block {
        fn signal(&self) -> Option<FrameSignal> {
            Some(FrameSignal {
                at_ms: self.at_ms?,
                luma_low: self.luma_low?,
                luma_high: self.luma_high?,
                luma_max: self.luma_max?,
                saturation_mean: self.saturation_mean?,
            })
        }
    }

    let mut signals = Vec::new();
    let mut block: Option<Block> = None;
    for line in printed.lines() {
        if line.starts_with("frame:") {
            signals.extend(block.take().and_then(|block| block.signal()));
            let at_ms = line
                .split_whitespace()
                .find_map(|field| field.strip_prefix("pts_time:"))
                .and_then(|time| time.parse::<f64>().ok())
                .and_then(milliseconds)
                .map(|ms| from_ms + ms);
            block = Some(Block {
                at_ms,
                ..Block::default()
            });
            continue;
        }
        let (Some(current), Some((key, value))) = (block.as_mut(), line.split_once('=')) else {
            continue;
        };
        let value = value.trim().parse::<f64>().ok();
        match key.trim() {
            "lavfi.signalstats.YLOW" => current.luma_low = value,
            "lavfi.signalstats.YHIGH" => current.luma_high = value,
            "lavfi.signalstats.YMAX" => current.luma_max = value,
            "lavfi.signalstats.SATAVG" => current.saturation_mean = value,
            _ => {}
        }
    }
    signals.extend(block.and_then(|block| block.signal()));
    signals
}

#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "a finite, non-negative number of seconds, far below 2^64 milliseconds"
)]
fn milliseconds(seconds: f64) -> Option<u64> {
    (seconds.is_finite() && seconds >= 0.0).then(|| (seconds * 1000.0).round() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_each_frame_from_the_seek_point() {
        let printed = "frame:0    pts:0       pts_time:0\n\
            timecode=01:15:20:00\n\
            lavfi.signalstats.YMIN=14\n\
            lavfi.signalstats.YLOW=16\n\
            lavfi.signalstats.YAVG=74.2926\n\
            lavfi.signalstats.YHIGH=145\n\
            lavfi.signalstats.YMAX=200\n\
            lavfi.signalstats.SATAVG=25.4342\n\
            frame:1    pts:2       pts_time:2\n\
            lavfi.signalstats.YLOW=16\n\
            lavfi.signalstats.YHIGH=16\n\
            lavfi.signalstats.YMAX=17\n\
            lavfi.signalstats.SATAVG=0\n\
            frame:2    pts:4       pts_time:4\n\
            lavfi.signalstats.YLOW=16\n";
        assert_eq!(
            samples(printed, 4_524_000),
            [
                FrameSignal {
                    at_ms: 4_524_000,
                    luma_low: 16.0,
                    luma_high: 145.0,
                    luma_max: 200.0,
                    saturation_mean: 25.4342,
                },
                FrameSignal {
                    at_ms: 4_526_000,
                    luma_low: 16.0,
                    luma_high: 16.0,
                    luma_max: 17.0,
                    saturation_mean: 0.0,
                },
            ]
        );
    }
}

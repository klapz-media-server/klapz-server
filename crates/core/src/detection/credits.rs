//! Credits: where a film or an episode shows its names, and whether they run to its end.
//!
//! The reference samples a frame every two seconds and runs a text detector on each
//! (`docs/plex/scanner/analysis.md`, §7). Without a model in the server, the frames are read through
//! ffmpeg's measurements instead: credits are names on black, so a frame is taken for credits
//! when a tenth of it at least is black, nine tenths of it dark, nothing of it coloured, and yet
//! some of it bright, the text. A dark scene has no pure black, or colour. On *Soul* this finds
//! 5418 s to 5978 s, where the reference has 5418 s to 5980 s on its 4K copy, and the 34 s of
//! title cards before its last scene, which the reference leaves out; on two episodes of *Bull*
//! the names on black that close them. Credits shown over the picture are not found this way;
//! an episode's are also found by the sound its season's endings share.

use klapz_scanner::report::{FrameSignal, FrameSignals};

use crate::detection::matching::{self, Bounds, Shared};
use crate::detection::Span;

/// From here to the end a file is looked at: the reference's earliest credits on a film start
/// at 79 % of it.
pub const LOOKED_AT: f64 = 0.75;

/// How much of an episode's end is fingerprinted to compare with its season: a quarter, ten
/// minutes at most.
pub const ENDING_SHARE: f64 = 0.25;
pub const MAX_ENDING_MS: u64 = 600_000;

/// Shared endings: from a short sting to a whole closing song.
const ENDING_BOUNDS: Bounds = Bounds {
    min_ms: 15_000.0,
    max_ms: 600_000.0,
};

/// A frame shows names when its darkest tenth is black, its brightest tenth no brighter than
/// `DARK_LUMA`, its colour no more than `GREY_SATURATION` on average, and some pixel at least as
/// bright as `TEXT_LUMA`. Luma runs from 16, black, to 235.
const BLACK_LUMA: f64 = 17.0;
const DARK_LUMA: f64 = 100.0;
const GREY_SATURATION: f64 = 4.0;
const TEXT_LUMA: f64 = 150.0;

/// Nothing visible: a fade, between two cards. Neither credits nor a scene.
const UNLIT_LUMA: f64 = 60.0;

/// Names shown for less than this are a card within a scene, not credits: left out before
/// runs are joined.
const MIN_RUN_MS: i64 = 15_000;

/// A frame that is not credits, between two that are, is a logo or a card in colour: two in a
/// row end them.
const TOLERATED_BREAKS: usize = 1;

/// Spans closer than this are one.
const JOIN_GAP_MS: i64 = 10_000;

/// Credits shorter than this are a dark scene, unless they close the file, or its season's
/// endings share their sound.
const MIN_MS: i64 = 30_000;
const MIN_CLOSING_MS: i64 = 15_000;

/// Credits ending this close to the end run to it.
const FINAL_WITHIN_MS: i64 = 10_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Look {
    Names,
    Black,
    Scene,
}

fn look(frame: &FrameSignal) -> Look {
    if frame.luma_max < UNLIT_LUMA {
        Look::Black
    } else if frame.luma_low <= BLACK_LUMA
        && frame.luma_high <= DARK_LUMA
        && frame.saturation_mean <= GREY_SATURATION
        && frame.luma_max >= TEXT_LUMA
    {
        Look::Names
    } else {
        Look::Scene
    }
}

/// The runs of frames showing names, each from its first such frame to the end of its last.
fn shown(frames: &FrameSignals) -> Vec<(i64, i64)> {
    let interval = i64::try_from(frames.interval_ms).unwrap_or(i64::MAX);
    let mut runs = Vec::new();
    let mut current: Option<(i64, i64)> = None;
    let mut breaks = 0;
    for frame in &frames.samples {
        let at = i64::try_from(frame.at_ms).unwrap_or(i64::MAX);
        match look(frame) {
            Look::Names => {
                current = Some(current.map_or((at, at), |(start, _)| (start, at)));
                breaks = 0;
            }
            Look::Black => {}
            Look::Scene => {
                breaks += 1;
                if breaks > TOLERATED_BREAKS {
                    runs.extend(current.take());
                    breaks = 0;
                }
            }
        }
    }
    runs.extend(current);
    runs.into_iter()
        .map(|(start, last)| (start, last.saturating_add(interval)))
        .collect()
}

/// Each fingerprint's share of its season's endings, in the order given. `starts_ms` is where
/// each fingerprint starts in its file.
pub fn shared_endings(prints: &[&[u32]], starts_ms: &[u64], item_ms: f64) -> Vec<Option<Span>> {
    matching::shared_spans(prints, item_ms, ENDING_BOUNDS)
        .into_iter()
        .zip(starts_ms)
        .map(|(span, start)| {
            let Shared { start_ms, end_ms } = span?;
            #[allow(
                clippy::cast_precision_loss,
                reason = "a time in milliseconds, far below 2^52"
            )]
            let start = *start as f64;
            Some(Span::rounded(start + start_ms, start + end_ms, false))
        })
        .collect()
}

/// A file's credits, the last of them final when they run to its end: the runs of names its
/// frames show and the ending its season shares, joined where they meet.
pub fn credits(frames: Option<&FrameSignals>, ending: Option<Span>, duration_ms: i64) -> Vec<Span> {
    let mut spans: Vec<(i64, i64, bool)> = frames
        .map(shown)
        .unwrap_or_default()
        .into_iter()
        .filter(|(start, end)| end - start >= MIN_RUN_MS)
        .map(|(start, end)| (start, end, false))
        .chain(ending.map(|span| (span.start_ms, span.end_ms, true)))
        .collect();
    spans.sort_unstable();
    let mut joined: Vec<(i64, i64, bool)> = Vec::new();
    for (start, end, heard) in spans {
        match joined.last_mut() {
            Some(last) if start - last.1 <= JOIN_GAP_MS => {
                last.1 = last.1.max(end);
                last.2 |= heard;
            }
            _ => joined.push((start, end, heard)),
        }
    }
    joined
        .into_iter()
        .filter_map(|(start, end, heard)| {
            let end = end.min(duration_ms);
            let is_final = end >= duration_ms - FINAL_WITHIN_MS;
            let length = end - start;
            let kept = length >= MIN_MS || ((is_final || heard) && length >= MIN_CLOSING_MS);
            kept.then_some(Span {
                start_ms: start,
                end_ms: if is_final { duration_ms } else { end },
                is_final,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Frames as `signalstats` measured them on *Soul* and *Bull*.
    fn frame(at_s: u64, look: Look) -> FrameSignal {
        let (luma_low, luma_high, luma_max, saturation_mean) = match look {
            Look::Names => (16.0, 35.0, 225.0, 2.4),
            Look::Black => (16.0, 16.0, 17.0, 0.0),
            Look::Scene => (16.0, 181.0, 221.0, 18.8),
        };
        FrameSignal {
            at_ms: at_s * 1000,
            luma_low,
            luma_high,
            luma_max,
            saturation_mean,
        }
    }

    /// Two-second samples from `from_s` to `to_s`, each one of these looks.
    fn frames(spans: &[(u64, u64, Look)]) -> FrameSignals {
        let samples = spans
            .iter()
            .flat_map(|&(from, to, look)| (from..to).step_by(2).map(move |at| frame(at, look)))
            .collect();
        FrameSignals {
            track: 0,
            interval_ms: 2000,
            samples,
        }
    }

    #[test]
    fn names_on_black_before_a_last_scene_are_credits_that_do_not_end_the_film() {
        // Soul's measured ending: a dark scene, a short card, the credits, a scene after them.
        let frames = frames(&[
            (5300, 5360, Look::Scene),
            (5360, 5386, Look::Names),
            (5386, 5440, Look::Scene),
            (5440, 5442, Look::Black),
            (5442, 5978, Look::Names),
            (5978, 6031, Look::Scene),
        ]);
        assert_eq!(
            credits(Some(&frames), None, 6_031_568),
            [Span {
                start_ms: 5_442_000,
                end_ms: 5_978_000,
                is_final: false
            }]
        );
    }

    #[test]
    fn short_credits_closing_an_episode_run_to_its_end() {
        let frames = frames(&[(2400, 2438, Look::Scene), (2438, 2466, Look::Names)]);
        assert_eq!(
            credits(Some(&frames), None, 2_467_160),
            [Span {
                start_ms: 2_438_000,
                end_ms: 2_467_160,
                is_final: true
            }]
        );
    }

    #[test]
    fn a_dark_grey_scene_without_black_shows_no_names() {
        // Bull's second episode, 2118 s: dark and colourless, but nothing of it is black.
        let scene = FrameSignal {
            at_ms: 0,
            luma_low: 23.0,
            luma_high: 64.0,
            luma_max: 179.0,
            saturation_mean: 3.2,
        };
        assert_eq!(look(&scene), Look::Scene);
        assert_eq!(look(&frame(0, Look::Names)), Look::Names);
    }

    #[test]
    fn one_logo_in_colour_does_not_cut_the_names_and_two_frames_do() {
        let one = frames(&[
            (1000, 1040, Look::Names),
            (1040, 1042, Look::Scene),
            (1042, 1080, Look::Names),
        ]);
        assert_eq!(credits(Some(&one), None, 2_000_000).len(), 1);
        let two = frames(&[
            (1000, 1040, Look::Names),
            (1040, 1060, Look::Scene),
            (1060, 1080, Look::Names),
        ]);
        assert_eq!(
            credits(Some(&two), None, 2_000_000),
            [Span {
                start_ms: 1_000_000,
                end_ms: 1_040_000,
                is_final: false
            }]
        );
    }

    #[test]
    fn a_shared_ending_joins_the_names_it_meets() {
        let frames = frames(&[(2400, 2440, Look::Scene), (2440, 2466, Look::Names)]);
        let ending = Span {
            start_ms: 2_420_000,
            end_ms: 2_464_000,
            is_final: false,
        };
        assert_eq!(
            credits(Some(&frames), Some(ending), 2_467_160),
            [Span {
                start_ms: 2_420_000,
                end_ms: 2_467_160,
                is_final: true
            }]
        );
        let heard_only = Span {
            start_ms: 1_200_000,
            end_ms: 1_220_000,
            is_final: false,
        };
        assert_eq!(credits(None, Some(heard_only), 2_467_160).len(), 1);
    }
}

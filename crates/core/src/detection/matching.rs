//! Where episodes share the same sound: Chromaprint fingerprints compared two by two, then a
//! span chosen for each episode that its season agrees on.
//!
//! The reference keeps the fingerprints it compares (131,863 of them) but not the comparison,
//! which is in its binary; this one was designed against what it stored. Two values are the
//! same sound when at most six of their 32 bits differ, a pair's shared span is the longest run
//! of such values at one alignment with no gap over 3.5 seconds, and an episode keeps the span
//! that a third of the others found in it, earliest edges taken. Over 60 seasons drawn from the
//! reference library (791 episodes), it finds 454 of its 455 intros, starts a median 1.2 s and
//! ends 1.0 s from it, and finds 18 the reference does not have (`docs/plex/scanner/analysis.md`, §6).

#![allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "counts of fingerprint values and milliseconds, far below 2^52"
)]

use std::collections::HashMap;

/// Two values that differ in this many bits at most are the same sound.
const MAX_DIFFERING_BITS: u32 = 6;

/// The longest silence of a match: a value or two disagreeing inside a shared span does not
/// cut it.
const MAX_GAP_MS: f64 = 3_500.0;

/// Alignments tried for a pair: the ones on which most values agree exactly.
const ALIGNMENTS: usize = 20;

/// An alignment on which fewer values agree exactly is chance.
const MIN_EXACT_MATCHES: u32 = 4;

/// Spans of two episodes are the same when both their edges are this close.
const SAME_SPAN_MS: f64 = 5_000.0;

/// The share of an episode's peers that must have found its span in it.
const SUPPORT: f64 = 1.0 / 3.0;

/// How long a shared span may be to count, in milliseconds.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Bounds {
    pub min_ms: f64,
    pub max_ms: f64,
}

/// A span of the audio fingerprinted, in milliseconds from the fingerprint's first value.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Shared {
    pub start_ms: f64,
    pub end_ms: f64,
}

/// For each fingerprint, the span the others agree it shares with them, if one. `item_ms` is
/// the time each value covers; every fingerprint was taken the same way.
pub fn shared_spans(prints: &[&[u32]], item_ms: f64, bounds: Bounds) -> Vec<Option<Shared>> {
    let count = prints.len();
    let mut found: Vec<Vec<Shared>> = vec![Vec::new(); count];
    for first in 0..count {
        for second in first + 1..count {
            let Some(pair) = longest_shared(prints[first], prints[second], item_ms, bounds) else {
                continue;
            };
            let length = pair.length as f64 * item_ms;
            for (episode, start) in [(first, pair.first_start), (second, pair.second_start)] {
                let start_ms = start as f64 * item_ms;
                found[episode].push(Shared {
                    start_ms,
                    end_ms: start_ms + length,
                });
            }
        }
    }
    let needed = SUPPORT * count.saturating_sub(1) as f64;
    found
        .iter()
        .map(|candidates| agreed(candidates, needed))
        .collect()
}

/// The candidate most others resemble, with the earliest edges of those that do; none when
/// fewer than `needed` do.
fn agreed(candidates: &[Shared], needed: f64) -> Option<Shared> {
    let alike = |a: &Shared, b: &Shared| {
        (a.start_ms - b.start_ms).abs() < SAME_SPAN_MS && (a.end_ms - b.end_ms).abs() < SAME_SPAN_MS
    };
    let mut best: Option<(&Shared, usize)> = None;
    for candidate in candidates {
        let support = candidates
            .iter()
            .filter(|other| alike(candidate, other))
            .count();
        if best.is_none_or(|(_, most)| support > most) {
            best = Some((candidate, support));
        }
    }
    let (chosen, support) = best?;
    if (support as f64) < needed {
        return None;
    }
    let cluster = candidates.iter().filter(|other| alike(chosen, other));
    cluster.fold(None, |span: Option<Shared>, other| {
        Some(span.map_or(*other, |span| Shared {
            start_ms: span.start_ms.min(other.start_ms),
            end_ms: span.end_ms.min(other.end_ms),
        }))
    })
}

/// A run of values two fingerprints share, in values.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Pair {
    first_start: usize,
    second_start: usize,
    length: usize,
}

/// The longest run within `bounds` the two fingerprints share at any of their likeliest
/// alignments.
fn longest_shared(first: &[u32], second: &[u32], item_ms: f64, bounds: Bounds) -> Option<Pair> {
    let mut positions: HashMap<u32, Vec<usize>> = HashMap::new();
    for (position, value) in second.iter().enumerate() {
        positions.entry(*value).or_default().push(position);
    }
    // Shifts in the order first seen, so that ties go the same way on every run.
    let mut shifts: Vec<(isize, u32)> = Vec::new();
    let mut index: HashMap<isize, usize> = HashMap::new();
    for (at, value) in first.iter().enumerate() {
        for &other in positions.get(value).into_iter().flatten() {
            let shift = offset(other) - offset(at);
            let slot = *index.entry(shift).or_insert_with(|| {
                shifts.push((shift, 0));
                shifts.len() - 1
            });
            shifts[slot].1 += 1;
        }
    }
    shifts.sort_by_key(|b| std::cmp::Reverse(b.1));
    // Values apart by more than this many steps break a run.
    let max_gap = (MAX_GAP_MS / item_ms).floor() as usize;
    let mut best: Option<Pair> = None;
    for &(shift, _) in shifts
        .iter()
        .take(ALIGNMENTS)
        .take_while(|(_, exact)| *exact >= MIN_EXACT_MATCHES)
    {
        for (start, end) in runs(first, second, shift, max_gap) {
            let length = end - start + 1;
            let length_ms = length as f64 * item_ms;
            if length_ms < bounds.min_ms || length_ms > bounds.max_ms {
                continue;
            }
            if best.is_none_or(|best| length > best.length) {
                best = Some(Pair {
                    first_start: start,
                    // `start + shift` is a position in `second`, which the run lies within.
                    second_start: (offset(start) + shift).unsigned_abs(),
                    length,
                });
            }
        }
    }
    best
}

/// The runs of positions in `first` whose value matches `second`'s at `shift`, each from its
/// first match to its last.
fn runs(first: &[u32], second: &[u32], shift: isize, max_gap: usize) -> Vec<(usize, usize)> {
    let mut runs = Vec::new();
    let mut current: Option<(usize, usize)> = None;
    for (at, value) in first.iter().enumerate() {
        let Some(other) = offset(at)
            .checked_add(shift)
            .and_then(|other| usize::try_from(other).ok())
            .and_then(|other| second.get(other))
        else {
            continue;
        };
        if (value ^ other).count_ones() > MAX_DIFFERING_BITS {
            continue;
        }
        current = match current {
            Some((start, last)) if at - last <= max_gap => Some((start, at)),
            Some(run) => {
                runs.push(run);
                Some((at, at))
            }
            None => Some((at, at)),
        };
    }
    runs.extend(current);
    runs
}

/// A position as a signed number, which fingerprints far shorter than `isize::MAX` values
/// always are.
fn offset(position: usize) -> isize {
    isize::try_from(position).unwrap_or(isize::MAX)
}

#[cfg(test)]
mod tests {
    // A panicking test is a failing test, which is the intended reporting mechanism.
    #![allow(clippy::expect_used)]

    use super::*;

    const ITEM_MS: f64 = 123.81;
    const INTRO: Bounds = Bounds {
        min_ms: 15_000.0,
        max_ms: 150_000.0,
    };

    /// Values no two of which are alike: each differs from the next in many bits.
    fn noise(seed: u32, length: usize) -> Vec<u32> {
        let mut state = seed.wrapping_mul(2_654_435_761).wrapping_add(1);
        (0..length)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                state
            })
            .collect()
    }

    /// An episode: its own sound, the shared theme at `at`, then its own sound again.
    fn episode(seed: u32, at: usize, theme: &[u32]) -> Vec<u32> {
        let mut values = noise(seed, at);
        values.extend_from_slice(theme);
        values.extend(noise(seed + 1000, 1_000));
        values
    }

    #[test]
    fn finds_the_theme_each_episode_plays_at_its_own_time() {
        let theme = noise(7, 300);
        let episodes = [
            episode(1, 100, &theme),
            episode(2, 400, &theme),
            episode(3, 8, &theme),
        ];
        let prints: Vec<&[u32]> = episodes.iter().map(Vec::as_slice).collect();
        let spans = shared_spans(&prints, ITEM_MS, INTRO);
        for (span, at) in spans.iter().zip([100, 400, 8]) {
            let span = span.expect("each episode plays the theme");
            assert!(
                (span.start_ms - f64::from(at) * ITEM_MS).abs() < 1.0,
                "{span:?}"
            );
            assert!(
                (span.end_ms - f64::from(at + 300) * ITEM_MS).abs() < 1.0,
                "{span:?}"
            );
        }
    }

    #[test]
    fn a_few_flipped_bits_or_a_short_dropout_do_not_cut_the_theme() {
        let theme = noise(7, 300);
        let mut altered = theme.clone();
        for value in altered.iter_mut().step_by(3) {
            *value ^= 0b101;
        }
        for value in &mut altered[100..110] {
            *value = !*value;
        }
        let episodes = [episode(1, 50, &theme), episode(2, 60, &altered)];
        let prints: Vec<&[u32]> = episodes.iter().map(Vec::as_slice).collect();
        let span = shared_spans(&prints, ITEM_MS, INTRO)[1].expect("the theme is found");
        assert!((span.end_ms - span.start_ms - 300.0 * ITEM_MS).abs() < 1.0);
    }

    #[test]
    fn nothing_shared_or_too_short_a_match_finds_nothing() {
        let jingle = noise(9, 40);
        let episodes = [
            episode(1, 100, &jingle),
            episode(2, 200, &jingle),
            noise(3, 2_000),
        ];
        let prints: Vec<&[u32]> = episodes.iter().map(Vec::as_slice).collect();
        assert_eq!(shared_spans(&prints, ITEM_MS, INTRO), [None, None, None]);
    }
}

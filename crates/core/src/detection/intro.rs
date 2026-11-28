//! A season's intros: the opening its episodes share, found by comparing their sound.
//!
//! The reference fingerprints the first half of each episode, ten minutes at least
//! (`klapz_scanner::fingerprint`'s default length), compares the episodes of a season with each
//! other, and keeps the intros only when at least half the season has one (`IntroDetector: Less
//! than half of episodes have an intro`). Its intros never start before the eighth value, 990
//! ms in, on any of its 80,228.

use crate::detection::matching::{self, Bounds};
use crate::detection::Span;

/// An intro is a theme, not a scene: fifteen seconds to two and a half minutes.
const BOUNDS: Bounds = Bounds {
    min_ms: 15_000.0,
    max_ms: 150_000.0,
};

/// The earliest value an intro starts on.
const FIRST_VALUE: f64 = 8.0;

/// Each fingerprint's intro, in the order given. `item_ms` is the time each value covers.
pub fn season_intros(prints: &[&[u32]], item_ms: f64) -> Vec<Option<Span>> {
    let shared = matching::shared_spans(prints, item_ms, BOUNDS);
    let found = shared.iter().flatten().count();
    if found * 2 < prints.len() {
        return vec![None; prints.len()];
    }
    shared
        .into_iter()
        .map(|span| {
            let span = span?;
            Some(Span::rounded(
                span.start_ms.max(FIRST_VALUE * item_ms),
                span.end_ms,
                false,
            ))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const ITEM_MS: f64 = 123.81;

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

    #[test]
    fn an_intro_opening_an_episode_starts_on_the_eighth_value() {
        let theme = noise(7, 300);
        let episodes: Vec<Vec<u32>> = (1..=3)
            .map(|seed| {
                let mut values = theme.clone();
                values.extend(noise(seed, 500));
                values
            })
            .collect();
        let prints: Vec<&[u32]> = episodes.iter().map(Vec::as_slice).collect();
        let intros = season_intros(&prints, ITEM_MS);
        assert_eq!(
            intros[0],
            Some(Span {
                start_ms: 990,
                end_ms: 37_143,
                is_final: false
            })
        );
    }

    #[test]
    fn less_than_half_a_season_sharing_an_intro_clears_them_all() {
        let theme = noise(7, 300);
        let mut episodes: Vec<Vec<u32>> = (1..=3)
            .map(|seed| {
                let mut values = noise(seed, 50);
                values.extend_from_slice(&theme);
                values
            })
            .collect();
        episodes.extend((10..=13).map(|seed| noise(seed, 400)));
        let prints: Vec<&[u32]> = episodes.iter().map(Vec::as_slice).collect();
        assert!(season_intros(&prints, ITEM_MS).iter().all(Option::is_none));
    }
}

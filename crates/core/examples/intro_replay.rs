//! Replays intro detection over the fingerprints the reference stored, and compares what it
//! finds with the intros the reference found from them.
//!
//! ```sh
//! python tools/dump_intro_fingerprints.py 60 7 captures/intro-seasons.json
//! cargo run --release -p klapz-core --example intro_replay -- captures/intro-seasons.json
//! ```

use klapz_core::detection::intro::season_intros;
use serde::Deserialize;

/// Chromaprint's step at 11,025 Hz: 4096 / 3 samples.
const ITEM_MS: f64 = 4096.0 / 3.0 / 11_025.0 * 1000.0;

#[derive(Deserialize)]
struct Season {
    episodes: Vec<Episode>,
}

#[derive(Deserialize)]
struct Episode {
    fp: Vec<u32>,
    /// The reference's markers: kind, start, end and its `extra_data`.
    markers: Vec<(String, i64, Option<i64>, Option<String>)>,
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let path = std::env::args()
        .nth(1)
        .ok_or("usage: intro_replay SEASONS.json")?;
    let seasons: Vec<Season> = serde_json::from_reader(std::fs::File::open(path)?)?;
    let (mut both, mut missed, mut extra, mut neither) = (0, 0, 0, 0);
    let (mut starts, mut ends) = (Vec::new(), Vec::new());
    for season in &seasons {
        let prints: Vec<&[u32]> = season
            .episodes
            .iter()
            .map(|episode| episode.fp.as_slice())
            .collect();
        let found = season_intros(&prints, ITEM_MS);
        for (episode, ours) in season.episodes.iter().zip(found) {
            let theirs = episode
                .markers
                .iter()
                .find(|(kind, ..)| kind == "intro")
                .and_then(|(_, start, end, _)| Some((*start, (*end)?)));
            match (ours, theirs) {
                (Some(ours), Some((start, end))) => {
                    both += 1;
                    starts.push((ours.start_ms - start).abs());
                    ends.push((ours.end_ms - end).abs());
                }
                (None, Some(_)) => missed += 1,
                (Some(_), None) => extra += 1,
                (None, None) => neither += 1,
            }
        }
    }
    println!("both {both}, missed {missed}, extra {extra}, neither {neither}");
    for (name, mut errors) in [("start", starts), ("end", ends)] {
        errors.sort_unstable();
        if let (Some(median), Some(p90)) = (
            errors.get(errors.len() / 2),
            errors.get(errors.len() * 9 / 10),
        ) {
            let within = errors.iter().filter(|error| **error < 1000).count();
            println!(
                "{name}: median {median} ms, 90th percentile {p90} ms, within a second {within} of {}",
                errors.len()
            );
        }
    }
    Ok(())
}

//! Reads the intros and credits the reference library's chapters name, and compares them with
//! the markers the reference found on the same items.
//!
//! ```sh
//! python tools/dump_chapter_markers.py captures/chapters.json
//! cargo run --release -p klapz-core --example chapter_replay -- captures/chapters.json
//! ```
//!
//! Only items the reference holds a marker of are counted, as the others it may never have
//! looked at.

use klapz_core::detection::chapters::{markers, TitledChapter};
use klapz_core::detection::Span;
use serde::Deserialize;

#[derive(Deserialize)]
struct Item {
    episode: bool,
    duration_ms: i64,
    chapters: Vec<Chapter>,
    markers: Vec<Marker>,
}

#[derive(Deserialize)]
struct Chapter {
    title: String,
    start_ms: i64,
    end_ms: i64,
}

#[derive(Deserialize)]
struct Marker {
    kind: String,
    start_ms: i64,
    end_ms: i64,
}

#[derive(Default)]
struct Tally {
    both: usize,
    ours: usize,
    theirs: usize,
    starts: Vec<i64>,
    ends: Vec<i64>,
}

impl Tally {
    /// Ours against theirs: the nearest of theirs to each of ours.
    fn count(&mut self, ours: &[Span], theirs: &[&Marker]) {
        match (ours.is_empty(), theirs.is_empty()) {
            (false, false) => {
                self.both += 1;
                for span in ours {
                    if let Some(nearest) = theirs
                        .iter()
                        .min_by_key(|marker| (marker.start_ms - span.start_ms).abs())
                    {
                        self.starts.push((nearest.start_ms - span.start_ms).abs());
                        self.ends.push((nearest.end_ms - span.end_ms).abs());
                    }
                }
            }
            (false, true) => self.ours += 1,
            (true, false) => self.theirs += 1,
            (true, true) => {}
        }
    }

    fn print(&self, name: &str) {
        println!(
            "{name}: both {}, chapters only {}, reference only {}",
            self.both, self.ours, self.theirs
        );
        for (edge, errors) in [("start", &self.starts), ("end", &self.ends)] {
            let mut errors = errors.clone();
            errors.sort_unstable();
            if let (Some(median), Some(p90)) = (
                errors.get(errors.len() / 2),
                errors.get(errors.len() * 9 / 10),
            ) {
                let within = errors.iter().filter(|error| **error <= 10_000).count();
                println!(
                    "  {edge}: median {median} ms, 90th percentile {p90} ms, within 10 s {within} of {}",
                    errors.len()
                );
            }
        }
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let path = std::env::args()
        .nth(1)
        .ok_or("usage: chapter_replay CHAPTERS.json")?;
    let items: Vec<Item> = serde_json::from_reader(std::fs::File::open(path)?)?;
    let (mut intros, mut credits) = (Tally::default(), Tally::default());
    for item in items.iter().filter(|item| !item.markers.is_empty()) {
        let chapters: Vec<TitledChapter> = item
            .chapters
            .iter()
            .map(|chapter| TitledChapter {
                title: chapter.title.clone(),
                start_ms: chapter.start_ms,
                end_ms: chapter.end_ms,
            })
            .collect();
        let found = markers(&chapters, item.duration_ms);
        let of = |kind: &str| -> Vec<&Marker> {
            item.markers
                .iter()
                .filter(|marker| marker.kind == kind)
                .collect()
        };
        if item.episode {
            intros.count(&found.intro.into_iter().collect::<Vec<_>>(), &of("intro"));
        }
        credits.count(&found.credits, &of("credits"));
    }
    intros.print("intros");
    credits.print("credits");
    Ok(())
}

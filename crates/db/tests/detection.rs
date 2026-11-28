//! Storage tests for intro and credits detection: which seasons and films wait for it, what it
//! writes, and the markers it leaves alone, through `BackgroundDetection` over `SQLite`.
//!
//! Files are Bull's first episode and Soul as the scanner read them (`fixtures/scan`); what
//! the tools would say of their sound and frames is drawn here: a theme shared at two places,
//! and names on black closing every file.

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::cast_possible_truncation
)]

use std::sync::{Arc, Mutex};

use klapz_core::detection::{
    BackgroundDetection, DetectionFilter, DetectionKind, DetectionRepository,
};
use klapz_core::files::FileLocation;
use klapz_core::ids::{RatingKey, SectionId};
use klapz_core::scan::{
    AnalyzeError, MediaAnalyzer, NewItem, NewMedia, NewPart, ScanRepository, ShowKey,
};
use klapz_core::settings::{self, SettingScope, SettingUpdate};
use klapz_core::testing::{read_queued, InMemorySettings, KnownDirectories};
use klapz_db::entity::{item_chapter, item_marker, library_section, section_root};
use klapz_db::{SqlDetectionRepository, SqlLibraryRepository, SqlScanRepository};
use klapz_scanner::report::{Analysis, DeepAnalysis, Fingerprint, FrameSignal, FrameSignals};
use sea_orm::{ActiveValue, ColumnTrait, DatabaseConnection, EntityTrait, QueryFilter, QueryOrder};

const FILMS: SectionId = SectionId::new(1);
const SERIES: SectionId = SectionId::new(2);
const NOW: i64 = 1_763_400_000;
const ITEM_US: u64 = 123_810;

fn probe(name: &str) -> Analysis {
    let path = format!(
        "{}/tests/fixtures/scan/{name}.json",
        env!("CARGO_MANIFEST_DIR")
    );
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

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

/// What ffmpeg would say of the files: an episode's theme starts at the value its number
/// gives, and every file ends on 40 seconds of names on black.
#[derive(Debug, Default)]
struct Tools {
    fingerprinted: Mutex<Vec<(String, u64)>>,
    framed: Mutex<usize>,
}

#[async_trait::async_trait]
impl MediaAnalyzer for Tools {
    async fn read_headers(&self, _file: &FileLocation) -> Result<Analysis, AnalyzeError> {
        unreachable!("the files are read before detection")
    }

    async fn measure(
        &self,
        _file: &FileLocation,
        _duration_ms: Option<u64>,
    ) -> Result<DeepAnalysis, AnalyzeError> {
        unreachable!("the files are read before detection")
    }

    async fn fingerprint(
        &self,
        file: &FileLocation,
        from_ms: u64,
        _length_ms: u64,
    ) -> Result<Fingerprint, AnalyzeError> {
        let FileLocation::Local(path) = file;
        let path = path.to_string_lossy().into_owned();
        self.fingerprinted
            .lock()
            .unwrap()
            .push((path.clone(), from_ms));
        let episode: u32 = if path.contains("E01") { 1 } else { 2 };
        let values = if from_ms == 0 {
            let mut values = noise(episode, 100 * episode as usize);
            values.extend(noise(99, 300));
            values.extend(noise(episode + 10, 2_000));
            values
        } else {
            noise(episode + 20, 2_000)
        };
        Ok(Fingerprint {
            track: 1,
            algorithm: 2,
            duration_ms: 0,
            item_duration_us: ITEM_US,
            values,
        })
    }

    async fn frame_signals(
        &self,
        _file: &FileLocation,
        from_ms: u64,
    ) -> Result<FrameSignals, AnalyzeError> {
        *self.framed.lock().unwrap() += 1;
        // Soul's and Bull's ends are past these: the last 40 seconds before 2,467 s are names.
        let samples = (0..400)
            .map(|step| {
                let at_ms = from_ms + step * 2000;
                let names = (2_427_000..2_467_000).contains(&at_ms);
                FrameSignal {
                    at_ms,
                    luma_low: 16.0,
                    luma_high: if names { 30.0 } else { 180.0 },
                    luma_max: 230.0,
                    saturation_mean: if names { 0.5 } else { 20.0 },
                }
            })
            .collect();
        Ok(FrameSignals {
            track: 0,
            interval_ms: 2000,
            samples,
        })
    }
}

fn section(id: SectionId, kind: &str) -> library_section::ActiveModel {
    library_section::ActiveModel {
        id: ActiveValue::Set(id.get()),
        kind: ActiveValue::Set(kind.to_owned()),
        title: ActiveValue::Set(kind.to_owned()),
        title_sort: ActiveValue::Set(None),
        language: ActiveValue::Set("fr-FR".to_owned()),
        uuid: ActiveValue::Set(format!("uuid-{}", id.get())),
        created_at: ActiveValue::Set(0),
        updated_at: ActiveValue::Set(0),
        scanned_at: ActiveValue::Set(None),
        content_changed_at: ActiveValue::Set(0),
        hidden: ActiveValue::Set(false),
    }
}

fn bull(episode: i32, analysis: &Analysis) -> NewItem {
    NewItem::Episode {
        show: ShowKey {
            title: "Bull".to_owned(),
            year: Some(2016),
        },
        season: 5,
        episode,
        released_on: None,
        versions: vec![NewMedia {
            parts: vec![NewPart {
                path: format!("/srv/series/Bull (2016)/Season 05/Bull S05E0{episode}.mkv"),
                size: analysis.file.size,
                modified_at: analysis.file.modified_at,
                sidecars: Vec::new(),
            }],
        }],
    }
}

struct Library {
    connection: DatabaseConnection,
    store: SqlDetectionRepository,
    settings: Arc<InMemorySettings>,
    tools: Arc<Tools>,
    detection: BackgroundDetection,
    episodes: [RatingKey; 2],
}

/// Bull's fifth season, two episodes read as the scanner read the first.
async fn series() -> Library {
    let connection = klapz_db::connect("sqlite::memory:").await.unwrap();
    library_section::Entity::insert_many([section(FILMS, "movie"), section(SERIES, "show")])
        .exec(&connection)
        .await
        .unwrap();
    section_root::Entity::insert(section_root::ActiveModel {
        id: ActiveValue::Set(1),
        section_id: ActiveValue::Set(SERIES.get()),
        path: ActiveValue::Set("/srv/series".to_owned()),
        created_at: ActiveValue::Set(0),
    })
    .exec(&connection)
    .await
    .unwrap();
    let scan = SqlScanRepository::new(connection.clone());
    let analysis = probe("bull_s05e01");
    let mut episodes = Vec::new();
    for episode in [1, 2] {
        episodes.push(
            scan.add_item(SERIES, bull(episode, &analysis), NOW)
                .await
                .unwrap(),
        );
    }
    read_queued(&scan, SERIES, NOW, |_| Some(analysis.clone()))
        .await
        .unwrap();
    let settings = Arc::new(InMemorySettings::default());
    let tools = Arc::new(Tools::default());
    let detection = BackgroundDetection::new(
        Arc::new(SqlDetectionRepository::new(connection.clone())),
        Arc::new(SqlLibraryRepository::new(connection.clone())),
        Arc::new(KnownDirectories::new(&["/srv/series"])),
        Arc::clone(&tools) as Arc<dyn MediaAnalyzer>,
        Arc::clone(&settings) as Arc<dyn settings::SettingsRepository>,
    );
    Library {
        store: SqlDetectionRepository::new(connection.clone()),
        connection,
        settings,
        tools,
        detection,
        episodes: [episodes[0], episodes[1]],
    }
}

/// One of the work's markers: kind, start, end, final, version.
type Stored = (String, i64, Option<i64>, bool, Option<i32>);

async fn markers(connection: &DatabaseConnection, item: RatingKey) -> Vec<Stored> {
    item_marker::Entity::find()
        .filter(item_marker::Column::ItemId.eq(item.get()))
        .filter(item_marker::Column::Owner.is_null())
        .order_by_asc(item_marker::Column::StartMs)
        .all(connection)
        .await
        .unwrap()
        .into_iter()
        .map(|row| {
            (
                row.kind,
                row.start_ms,
                row.end_ms,
                row.is_final,
                row.version,
            )
        })
        .collect()
}

fn everything() -> DetectionFilter {
    DetectionFilter {
        intros: vec![SERIES],
        credits: vec![FILMS, SERIES],
        busy: Vec::new(),
    }
}

#[tokio::test]
async fn a_season_gets_its_intros_and_credits_and_waits_no_more() {
    let library = series().await;
    let jobs = library.store.pending(10, &everything()).await.unwrap();
    assert_eq!(jobs.len(), 1, "one season, both kinds");
    assert_eq!(
        jobs[0].kinds,
        [DetectionKind::Intros, DetectionKind::Credits]
    );

    library.detection.detect_library(SERIES).await.unwrap();
    let ms = |values: f64| (values * 123.81).round() as i64;
    for (episode, at) in library.episodes.into_iter().zip([100.0, 200.0]) {
        let found = markers(&library.connection, episode).await;
        assert_eq!(found.len(), 2, "{found:?}");
        assert_eq!(found[0].0, "intro");
        assert!((found[0].1 - ms(at)).abs() <= 1, "{found:?}");
        assert!(
            (found[0].2.unwrap() - ms(at + 300.0)).abs() <= 1,
            "{found:?}"
        );
        assert_eq!(found[1].0, "credits");
        assert!((2_427_000..2_429_000).contains(&found[1].1), "{found:?}");
        assert!(found[1].3, "credits running to the end are final");
        assert_eq!(found[1].4, Some(1));
    }
    assert!(library
        .store
        .pending(10, &everything())
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn a_marker_set_by_hand_or_imported_is_kept_and_its_item_left_alone() {
    let library = series().await;
    let [first, second] = library.episodes;
    // The second episode's intro set by hand, the first's credits imported from the reference.
    for (item, kind, version) in [(second, "intro", None), (first, "credits", Some(4))] {
        item_marker::Entity::insert(item_marker::ActiveModel {
            id: ActiveValue::NotSet,
            item_id: ActiveValue::Set(item.get()),
            owner: ActiveValue::Set(None),
            kind: ActiveValue::Set(kind.to_owned()),
            start_ms: ActiveValue::Set(1_000),
            end_ms: ActiveValue::Set(Some(2_000)),
            is_final: ActiveValue::Set(false),
            version: ActiveValue::Set(version),
            title: ActiveValue::Set(None),
            color: ActiveValue::Set(None),
        })
        .exec(&library.connection)
        .await
        .unwrap();
    }
    library.detection.detect_library(SERIES).await.unwrap();
    let kinds = |found: Vec<Stored>| -> Vec<(String, i64)> {
        found
            .into_iter()
            .map(|marker| (marker.0, marker.1))
            .collect()
    };
    assert_eq!(
        kinds(markers(&library.connection, first).await),
        [("credits".to_owned(), 1_000), ("intro".to_owned(), 12_381)]
    );
    let second_markers = kinds(markers(&library.connection, second).await);
    assert_eq!(second_markers[0], ("intro".to_owned(), 1_000));
    assert_eq!(second_markers[1].0, "credits");

    // Forced, the import gives way; what was set by hand stays.
    let both = [DetectionKind::Intros, DetectionKind::Credits];
    assert!(library.store.request(first, &both, true).await.unwrap());
    assert!(library.store.request(second, &both, true).await.unwrap());
    library.detection.detect_library(SERIES).await.unwrap();
    assert_eq!(markers(&library.connection, first).await[1].0, "credits");
    assert!(
        markers(&library.connection, first).await[1].3,
        "detected, final"
    );
    assert_eq!(markers(&library.connection, second).await[0].1, 1_000);
}

#[tokio::test]
async fn a_library_with_detection_off_is_not_read() {
    let library = series().await;
    let off = [SettingUpdate {
        key: settings::LIBRARY_DETECTS_INTROS.key.to_owned(),
        value: Some("false".to_owned()),
    }];
    settings::update_settings(
        library.settings.as_ref(),
        SettingScope::Library(SERIES),
        &off,
        klapz_core::UserId::new(1),
        NOW,
    )
    .await
    .unwrap()
    .unwrap();
    library.detection.detect_library(SERIES).await.unwrap();
    let fingerprinted = library.tools.fingerprinted.lock().unwrap().clone();
    assert!(
        fingerprinted.iter().all(|(_, from)| *from > 0),
        "only the endings are fingerprinted: {fingerprinted:?}"
    );
    for episode in library.episodes {
        let found = markers(&library.connection, episode).await;
        assert!(
            found.iter().all(|marker| marker.0 == "credits"),
            "{found:?}"
        );
    }
}

/// Writes an episode's chapters as a scan writes them: the title as the file states it.
async fn chapters(connection: &DatabaseConnection, item: RatingKey, named: &[(&str, i64, i64)]) {
    let rows = named
        .iter()
        .zip(1..)
        .map(
            |((title, start_ms, end_ms), position)| item_chapter::ActiveModel {
                id: ActiveValue::NotSet,
                item_id: ActiveValue::Set(item.get()),
                position: ActiveValue::Set(position),
                start_ms: ActiveValue::Set(*start_ms),
                end_ms: ActiveValue::Set(*end_ms),
                title: ActiveValue::Set(Some((*title).to_owned())),
                image_media_id: ActiveValue::Set(None),
                declared_title: ActiveValue::Set(Some((*title).to_owned())),
                declared_start_us: ActiveValue::Set(Some(start_ms * 1000)),
            },
        );
    item_chapter::Entity::insert_many(rows)
        .exec(connection)
        .await
        .unwrap();
}

#[tokio::test]
async fn chapters_naming_an_intro_and_credits_are_taken_and_their_file_not_read() {
    let library = series().await;
    let [first, second] = library.episodes;
    let named = [
        ("Générique de début", 30_000, 90_000),
        ("Chapitre 2", 90_000, 2_400_000),
        ("Générique de fin", 2_400_000, 2_467_000),
    ];
    for episode in library.episodes {
        chapters(&library.connection, episode, &named).await;
    }
    library.detection.detect_library(SERIES).await.unwrap();
    assert!(library.tools.fingerprinted.lock().unwrap().is_empty());
    assert_eq!(*library.tools.framed.lock().unwrap(), 0);
    for episode in [first, second] {
        let found = markers(&library.connection, episode).await;
        assert_eq!(
            found[0],
            ("intro".to_owned(), 30_000, Some(90_000), false, Some(1))
        );
        assert_eq!(found[1].0, "credits");
        assert_eq!(found[1].1, 2_400_000);
        assert!(found[1].3, "credits running to the end are final");
    }
}

#[tokio::test]
async fn an_episode_without_named_chapters_is_compared_with_its_whole_season() {
    let library = series().await;
    let [first, second] = library.episodes;
    // Credits whose name the chapters give in English, and no intro.
    chapters(
        &library.connection,
        first,
        &[
            ("Episode", 0, 2_410_000),
            ("End Credits", 2_410_000, 2_467_000),
        ],
    )
    .await;
    library.detection.detect_library(SERIES).await.unwrap();
    let fingerprinted = library.tools.fingerprinted.lock().unwrap().clone();
    assert_eq!(
        fingerprinted.iter().filter(|(_, from)| *from == 0).count(),
        2,
        "both openings compared: {fingerprinted:?}"
    );
    assert_eq!(
        *library.tools.framed.lock().unwrap(),
        1,
        "the second's frames only"
    );
    let first_markers = markers(&library.connection, first).await;
    assert_eq!(first_markers[0].0, "intro");
    assert_eq!(first_markers[1].1, 2_410_000);
    let second_markers = markers(&library.connection, second).await;
    assert_eq!(second_markers[0].0, "intro");
    assert!(
        (2_427_000..2_429_000).contains(&second_markers[1].1),
        "{second_markers:?}"
    );
}

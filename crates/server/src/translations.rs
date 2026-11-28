//! Subtitles translated by a language model, made the first time a player reads one.
//!
//! The source subtitle is extracted by the subtitle engine (a sidecar read as it is, or
//! converted), cut into batches sent to the provider side by side, and each batch is handed to
//! whoever reads the translation as soon as every batch before it is back: a player starts
//! drawing the first minutes while the rest is under way. Once whole, the translation is kept
//! in its file's directory of extracted subtitles, `{source}_ai_{language}.srt`, and read from
//! there from then on, by every user. Readers of a translation under way share its one run, and
//! a run that fails keeps nothing, so that the next read starts again.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use axum::body::{Body, Bytes};
use futures_util::StreamExt as _;
use klapz_core::settings::{SettingsCipher, SettingsRepository};
use klapz_core::sidecar::subtitle_text;
use klapz_core::stream::{SubtitleMedia, SubtitleOrigin, TranslationOrder};
use klapz_core::translation::{
    self, BatchRequest, Cue, CueFormat, SubtitleTranslator, TranslationConfig, TranslationError,
};
use klapz_transcoder::media::{read_sidecar, resolve_sidecar, resolve_within};
use klapz_transcoder::plan::Track;
use klapz_transcoder::subtitle::{SubtitleFormat, SubtitleSource, TRANSLATION_MARK};
use klapz_transcoder::Transcoder;
use tokio::sync::{watch, Semaphore};

/// Requests to providers in flight at once, every translation together: a provider limits how
/// many it takes, and an owner pays for each.
const PROVIDER_REQUESTS: usize = 8;

/// Batches of one translation in flight at once: enough for a film to come back in a minute,
/// few enough that two films translated together both progress.
const BATCHES_IN_FLIGHT: usize = 4;

/// The most cues a translation takes on: a film holds some 1,500, a series' episode 600. Past
/// this the subtitle is not dialogue, and its cost is no one's choice.
const MAX_CUES: usize = 20_000;

/// Why a translation could not be read.
#[derive(Debug, thiserror::Error)]
pub enum TranslationFailure {
    #[error(transparent)]
    Translation(#[from] TranslationError),
    #[error("the source subtitle could not be read")]
    Source,
    #[error("the source subtitle holds no text")]
    Empty,
    #[error("the translation could not be kept: {0}")]
    Io(#[from] std::io::Error),
}

/// How far a run stands.
#[derive(Debug, Clone)]
struct Progress {
    /// Each batch's cues once translated, in order.
    batches: Vec<Option<Arc<[Cue]>>>,
    finished: Option<Finished>,
}

#[derive(Debug, Clone)]
enum Finished {
    Kept(PathBuf),
    Failed,
}

/// A run under way, which every reader of its translation follows.
#[derive(Debug)]
pub struct Run {
    progress: watch::Receiver<Progress>,
}

/// A translation to read: kept whole, or under way.
#[derive(Debug)]
pub enum Translated {
    Kept(PathBuf),
    Running(Arc<Run>),
}

#[derive(Debug)]
pub struct Translations {
    transcoder: Arc<Transcoder>,
    translator: Arc<dyn SubtitleTranslator>,
    settings: Arc<dyn SettingsRepository>,
    cipher: Option<Arc<SettingsCipher>>,
    requests: Arc<Semaphore>,
    /// Runs under way, by the file they will be kept in.
    running: Mutex<HashMap<PathBuf, Arc<Run>>>,
}

impl Translations {
    pub fn new(
        transcoder: Arc<Transcoder>,
        translator: Arc<dyn SubtitleTranslator>,
        settings: Arc<dyn SettingsRepository>,
        cipher: Option<Arc<SettingsCipher>>,
    ) -> Self {
        Self {
            transcoder,
            translator,
            settings,
            cipher,
            requests: Arc::new(Semaphore::new(PROVIDER_REQUESTS)),
            running: Mutex::default(),
        }
    }

    /// The translation `order` names, kept or under way; started when it is neither.
    ///
    /// # Errors
    ///
    /// [`TranslationError::NotConfigured`] when no translation is set up, nothing else: a run
    /// fails in the background, its readers seeing its end.
    pub async fn open(
        &self,
        media: &SubtitleMedia,
        order: &TranslationOrder,
    ) -> Result<Translated, TranslationFailure> {
        let resolved = resolve_within(&media.path, &media.roots)
            .await
            .map_err(|_| TranslationFailure::Source)?;
        let source = SubtitleSource {
            path: resolved,
            content_hash: media.content_hash.clone(),
        };
        let place = self
            .transcoder
            .subtitle_directory(&source)
            .join(file_name(order));
        if tokio::fs::metadata(&place).await.is_ok() {
            return Ok(Translated::Kept(place));
        }
        let config = translation::config(self.settings.as_ref(), self.cipher.as_deref())
            .await
            .map_err(|_| TranslationError::NotConfigured)?
            .ok_or(TranslationError::NotConfigured)?;
        if !config.languages.contains(&order.to) {
            return Err(TranslationError::NotConfigured.into());
        }
        let mut running = self.running.lock().unwrap_or_else(PoisonError::into_inner);
        running.retain(|_, run| run.progress.borrow().finished.is_none());
        if let Some(run) = running.get(&place) {
            return Ok(Translated::Running(Arc::clone(run)));
        }
        let (sender, progress) = watch::channel(Progress {
            batches: Vec::new(),
            finished: None,
        });
        let run = Arc::new(Run { progress });
        running.insert(place.clone(), Arc::clone(&run));
        drop(running);
        let work = Work {
            transcoder: Arc::clone(&self.transcoder),
            translator: Arc::clone(&self.translator),
            requests: Arc::clone(&self.requests),
            config,
            media: source,
            order: order.clone(),
            place,
        };
        tokio::spawn(work.run(sender));
        Ok(Translated::Running(run))
    }

    /// The translation, once whole and kept: what burning it into a picture needs.
    ///
    /// # Errors
    ///
    /// As [`Self::open`], and the run's failure.
    pub async fn complete(
        &self,
        media: &SubtitleMedia,
        order: &TranslationOrder,
    ) -> Result<PathBuf, TranslationFailure> {
        match self.open(media, order).await? {
            Translated::Kept(path) => Ok(path),
            Translated::Running(run) => {
                let mut progress = run.progress.clone();
                let finished = progress
                    .wait_for(|progress| progress.finished.is_some())
                    .await
                    .map_err(|_| TranslationFailure::Source)?
                    .finished
                    .clone();
                match finished {
                    Some(Finished::Kept(path)) => Ok(path),
                    _ => Err(TranslationFailure::Source),
                }
            }
        }
    }
}

/// The name a translation is kept under, beside the subtitles extracted from its file.
fn file_name(order: &TranslationOrder) -> String {
    format!(
        "{}{TRANSLATION_MARK}{}.srt",
        order.source_key, order.to.code
    )
}

/// What one run needs, moved into its task.
struct Work {
    transcoder: Arc<Transcoder>,
    translator: Arc<dyn SubtitleTranslator>,
    requests: Arc<Semaphore>,
    config: TranslationConfig,
    media: SubtitleSource,
    order: TranslationOrder,
    place: PathBuf,
}

impl Work {
    async fn run(self, sender: watch::Sender<Progress>) {
        let outcome = self.translate(&sender).await;
        let finished = match outcome {
            Ok(()) => Finished::Kept(self.place.clone()),
            Err(error) => {
                tracing::warn!(%error, language = self.order.to.code, "a subtitle translation failed");
                Finished::Failed
            }
        };
        sender.send_modify(|progress| progress.finished = Some(finished));
    }

    async fn translate(&self, sender: &watch::Sender<Progress>) -> Result<(), TranslationFailure> {
        let text = self.source_text().await?;
        let cues = translation::parse_srt(&text);
        if cues.is_empty() {
            return Err(TranslationFailure::Empty);
        }
        if cues.len() > MAX_CUES {
            return Err(TranslationFailure::Source);
        }
        let batches = translation::batches(&cues);
        sender.send_modify(|progress| progress.batches = vec![None; batches.len()]);
        let lines: Vec<String> = cues.iter().map(|cue| cue.text.clone()).collect();
        let mut translated = futures_util::stream::iter(batches.iter().cloned().enumerate())
            .map(|(number, range)| {
                let lines = &lines[range.clone()];
                let cues = &cues[range];
                async move {
                    let _slot = self
                        .requests
                        .acquire()
                        .await
                        .map_err(|_| TranslationFailure::Source)?;
                    let batch = BatchRequest {
                        from: self.order.from,
                        to: self.order.to,
                        lines,
                        work: self.order.work.as_deref(),
                    };
                    let answer = self.translator.translate(&self.config, &batch).await?;
                    let cues: Arc<[Cue]> = cues
                        .iter()
                        .zip(answer)
                        .map(|(cue, text)| Cue {
                            text: text.trim().to_owned(),
                            ..cue.clone()
                        })
                        .collect();
                    Ok::<_, TranslationFailure>((number, cues))
                }
            })
            .buffer_unordered(BATCHES_IN_FLIGHT);
        while let Some(done) = translated.next().await {
            let (number, cues) = done?;
            sender.send_modify(|progress| progress.batches[number] = Some(cues));
        }
        let whole: Vec<Cue> = sender
            .borrow()
            .batches
            .iter()
            .flatten()
            .flat_map(|batch| batch.iter().cloned())
            .collect();
        keep(&self.place, &CueFormat::Srt.document(&whole)).await
    }

    /// The source subtitle as `SubRip`: a track extracted, a sidecar read as it is when it
    /// already is one, converted otherwise.
    async fn source_text(&self) -> Result<String, TranslationFailure> {
        let bytes = match &self.order.source {
            SubtitleOrigin::Track(track) => self
                .transcoder
                .extract_subtitle(
                    &self.media,
                    Track {
                        index: track.position,
                        codec: track.codec.clone(),
                        language: track.language.clone(),
                        teletext_page: track.teletext_page,
                        file: None,
                    },
                    SubtitleFormat::Srt,
                )
                .await
                .map_err(|_| TranslationFailure::Source)?,
            SubtitleOrigin::Sidecar(sidecar) => {
                let file = resolve_sidecar(&sidecar.path, &sidecar.media_path, &sidecar.roots)
                    .await
                    .map_err(|_| TranslationFailure::Source)?;
                let codec = sidecar_codec(&file);
                if codec == "subrip" {
                    read_sidecar(&file)
                        .await
                        .map_err(|_| TranslationFailure::Source)?
                } else {
                    let source = SubtitleSource {
                        path: file,
                        content_hash: None,
                    };
                    let track = Track {
                        index: 0,
                        codec: codec.to_owned(),
                        language: None,
                        teletext_page: None,
                        file: None,
                    };
                    self.transcoder
                        .extract_subtitle(&source, track, SubtitleFormat::Srt)
                        .await
                        .map_err(|_| TranslationFailure::Source)?
                }
            }
        };
        Ok(subtitle_text(bytes))
    }
}

/// The codec a sidecar's subtitles are, by its extension: what the engine is told to convert.
pub(crate) fn sidecar_codec(file: &Path) -> &'static str {
    let extension = file
        .extension()
        .map(|extension| extension.to_string_lossy().to_ascii_lowercase());
    match extension.as_deref() {
        Some("ass") => "ass",
        Some("ssa") => "ssa",
        Some("vtt") => "webvtt",
        Some("srt") => "subrip",
        _ => "text",
    }
}

/// Writes the whole translation under a partial name, then moves it to its place: nobody reads
/// half a file, and a run stopped halfway keeps nothing.
async fn keep(place: &Path, document: &str) -> Result<(), TranslationFailure> {
    if let Some(directory) = place.parent() {
        tokio::fs::create_dir_all(directory).await?;
    }
    let partial = place.with_file_name(format!(
        "{}{}.srt",
        klapz_transcoder::subtitle::PARTIAL,
        uuid::Uuid::new_v4().simple()
    ));
    tokio::fs::write(&partial, document).await?;
    if let Err(error) = tokio::fs::rename(&partial, place).await {
        let _ = tokio::fs::remove_file(&partial).await;
        return Err(error.into());
    }
    Ok(())
}

/// A translation as a response body in `format`: a kept one whole, one under way batch by
/// batch as they come back, in order. A run that fails ends the body where it stood.
pub fn body(translated: Translated, format: CueFormat) -> Body {
    match translated {
        Translated::Kept(path) => Body::from_stream(futures_util::stream::once(async move {
            let text = tokio::fs::read(&path).await.map(subtitle_text);
            let bytes = match text {
                Ok(text) if format == CueFormat::Srt => Bytes::from(text),
                Ok(text) => Bytes::from(format.document(&translation::parse_srt(&text))),
                Err(error) => {
                    tracing::warn!(%error, "a kept translation could not be read");
                    Bytes::new()
                }
            };
            Ok::<_, std::convert::Infallible>(bytes)
        })),
        Translated::Running(run) => {
            let header = format.header();
            let start = Following {
                progress: run.progress.clone(),
                next: 0,
                numbered: 0,
                format,
            };
            let batches = futures_util::stream::unfold(start, Following::next_batch);
            let header = futures_util::stream::once(async move { Bytes::from(header) });
            Body::from_stream(header.chain(batches).map(Ok::<_, std::convert::Infallible>))
        }
    }
}

/// A reader following a run, batch after batch.
struct Following {
    progress: watch::Receiver<Progress>,
    next: usize,
    /// Cues written so far, which `SubRip` numbers.
    numbered: usize,
    format: CueFormat,
}

impl Following {
    async fn next_batch(mut self) -> Option<(Bytes, Self)> {
        let next = self.next;
        let batch = {
            let progress = self
                .progress
                .wait_for(|progress| {
                    progress.finished.is_some()
                        || progress.batches.get(next).is_some_and(Option::is_some)
                })
                .await
                .ok()?;
            match (progress.batches.get(next), &progress.finished) {
                (Some(Some(batch)), _) => Arc::clone(batch),
                // Every batch written, or a run that failed: the document ends here.
                _ => return None,
            }
        };
        let mut written = String::new();
        for cue in batch.iter() {
            self.numbered += 1;
            written.push_str(&self.format.cue(self.numbered, cue));
        }
        self.next += 1;
        Some((Bytes::from(written), self))
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    /// Upper-cases every line, as a model would translate them, counting its requests.
    #[derive(Debug, Default)]
    struct Shouting {
        requests: std::sync::atomic::AtomicUsize,
    }

    #[async_trait::async_trait]
    impl SubtitleTranslator for Shouting {
        async fn translate(
            &self,
            config: &TranslationConfig,
            batch: &BatchRequest<'_>,
        ) -> Result<Vec<String>, TranslationError> {
            assert_eq!(config.api_key, "sk-secret");
            assert_eq!(batch.to.code, "en");
            assert_eq!(batch.work, Some("Soul (2020)"));
            self.requests
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(batch.lines.iter().map(|line| line.to_uppercase()).collect())
        }

        async fn models(
            &self,
            _provider: &str,
            _config: Option<&TranslationConfig>,
        ) -> Result<Vec<String>, TranslationError> {
            Ok(Vec::new())
        }
    }

    async fn configured() -> (
        Arc<klapz_core::testing::InMemorySettings>,
        Arc<SettingsCipher>,
    ) {
        let settings = Arc::new(klapz_core::testing::InMemorySettings::default());
        let cipher = Arc::new(SettingsCipher::from_secret(&"k".repeat(32)).unwrap());
        let update = |key: &str, value: &str| klapz_core::settings::SettingUpdate {
            key: key.to_owned(),
            value: Some(value.to_owned()),
        };
        klapz_core::settings::update_settings(
            settings.as_ref(),
            Some(&cipher),
            &[
                update("subtitles.translation.enabled", "true"),
                update("subtitles.translation.languages", "en"),
                update("subtitles.translation.model", "a-model"),
                update("subtitles.translation.api_key", "sk-secret"),
            ],
            klapz_core::UserId::new(1),
            0,
        )
        .await
        .unwrap()
        .unwrap();
        (settings, cipher)
    }

    #[tokio::test]
    async fn a_sidecar_is_translated_once_then_read_from_where_it_is_kept() {
        let root = std::env::temp_dir().join(format!(
            "klapz-translation-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let library = root.join("films");
        std::fs::create_dir_all(&library).unwrap();
        let film = library.join("Soul.mkv");
        std::fs::write(&film, b"the film").unwrap();
        let sidecar = library.join("Soul.fr.srt");
        std::fs::write(
            &sidecar,
            "1\r\n00:00:01,000 --> 00:00:02,000\r\nBonjour\r\n\r\n\
             2\r\n00:00:03,000 --> 00:00:04,000\r\n<i>Salut</i>\r\n",
        )
        .unwrap();
        let transcoder = Arc::new(Transcoder::new(klapz_transcoder::Config {
            subtitles_directory: root.join("subtitles"),
            ..klapz_transcoder::Config::default()
        }));
        let (settings, cipher) = configured().await;
        let translator = Arc::new(Shouting::default());
        let translations = Translations::new(
            transcoder,
            Arc::clone(&translator) as Arc<dyn SubtitleTranslator>,
            settings,
            Some(cipher),
        );
        let roots = vec![library.display().to_string()];
        let media = SubtitleMedia {
            path: film.display().to_string(),
            roots: roots.clone(),
            content_hash: Some("ab12".to_owned()),
        };
        let order = TranslationOrder {
            source: SubtitleOrigin::Sidecar(klapz_core::sidecar::SidecarSource {
                path: sidecar.display().to_string(),
                media_path: film.display().to_string(),
                roots,
            }),
            source_key: "sidecar-9".to_owned(),
            from: translation::language_of_code("fr"),
            to: translation::language_of_code("en").unwrap(),
            work: Some("Soul (2020)".to_owned()),
        };

        let first = translations.open(&media, &order).await.unwrap();
        assert!(matches!(first, Translated::Running(_)));
        let read = axum::body::to_bytes(body(first, CueFormat::WebVtt), usize::MAX)
            .await
            .unwrap();
        assert_eq!(
            std::str::from_utf8(&read).unwrap(),
            "WEBVTT\n\n00:00:01.000 --> 00:00:02.000\nBONJOUR\n\n\
             00:00:03.000 --> 00:00:04.000\n<I>SALUT</I>\n\n"
        );

        let place = translations.complete(&media, &order).await.unwrap();
        assert_eq!(
            place,
            root.join("subtitles")
                .join("ab12")
                .join("sidecar-9_ai_en.srt")
        );
        let again = translations.open(&media, &order).await.unwrap();
        assert!(matches!(again, Translated::Kept(_)));
        assert_eq!(
            translator
                .requests
                .load(std::sync::atomic::Ordering::SeqCst),
            1,
            "one batch, asked once"
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn nothing_is_translated_while_translation_is_not_set_up() {
        let translations = Translations::new(
            Arc::new(Transcoder::default()),
            Arc::new(Shouting::default()),
            Arc::new(klapz_core::testing::InMemorySettings::default()),
            None,
        );
        let here = std::env::current_dir().unwrap();
        let media = SubtitleMedia {
            path: here.join("Cargo.toml").display().to_string(),
            roots: vec![here.display().to_string()],
            content_hash: None,
        };
        let order = TranslationOrder {
            source: SubtitleOrigin::Track(klapz_core::stream::StreamTrack {
                position: 2,
                codec: "subrip".to_owned(),
                language: None,
                bitrate: None,
                teletext_page: None,
                translation: None,
            }),
            source_key: "2".to_owned(),
            from: None,
            to: translation::language_of_code("en").unwrap(),
            work: None,
        };
        assert!(matches!(
            translations.open(&media, &order).await,
            Err(TranslationFailure::Translation(
                TranslationError::NotConfigured
            ))
        ));
    }

    fn cue(text: &str) -> Cue {
        Cue {
            start_ms: 0,
            end_ms: 1000,
            text: text.to_owned(),
        }
    }

    #[tokio::test]
    async fn a_reader_gets_each_batch_in_order_as_soon_as_those_before_it_are_back() {
        let (sender, progress) = watch::channel(Progress {
            batches: vec![None, None],
            finished: None,
        });
        let run = Arc::new(Run { progress });
        let body = body(Translated::Running(run), CueFormat::Srt);
        let reading = tokio::spawn(axum::body::to_bytes(body, usize::MAX));
        // The second batch back first: held until the first is.
        sender.send_modify(|progress| progress.batches[1] = Some(Arc::from([cue("b")])));
        sender.send_modify(|progress| progress.batches[0] = Some(Arc::from([cue("a")])));
        sender.send_modify(|progress| progress.finished = Some(Finished::Kept(PathBuf::new())));
        let read = reading.await.unwrap().unwrap();
        assert_eq!(
            std::str::from_utf8(&read).unwrap(),
            "1\n00:00:00,000 --> 00:00:01,000\na\n\n2\n00:00:00,000 --> 00:00:01,000\nb\n\n"
        );
    }

    #[tokio::test]
    async fn a_failed_run_ends_the_document_where_it_stood() {
        let (sender, progress) = watch::channel(Progress {
            batches: vec![None, None],
            finished: None,
        });
        let body = body(
            Translated::Running(Arc::new(Run { progress })),
            CueFormat::WebVtt,
        );
        let reading = tokio::spawn(axum::body::to_bytes(body, usize::MAX));
        sender.send_modify(|progress| progress.batches[0] = Some(Arc::from([cue("a")])));
        sender.send_modify(|progress| progress.finished = Some(Finished::Failed));
        let read = reading.await.unwrap().unwrap();
        assert_eq!(
            std::str::from_utf8(&read).unwrap(),
            "WEBVTT\n\n00:00:00.000 --> 00:00:01.000\na\n\n"
        );
    }

    #[test]
    fn a_translation_is_kept_under_its_source_and_language() {
        let order = TranslationOrder {
            source: SubtitleOrigin::Sidecar(klapz_core::sidecar::SidecarSource {
                path: String::new(),
                media_path: String::new(),
                roots: Vec::new(),
            }),
            source_key: "4-p888".to_owned(),
            from: None,
            to: translation::language_of_code("fr").unwrap(),
            work: None,
        };
        assert_eq!(file_name(&order), "4-p888_ai_fr.srt");
        assert_eq!(sidecar_codec(Path::new("/m/a.EN.ASS")), "ass");
        assert_eq!(sidecar_codec(Path::new("/m/a.srt")), "subrip");
    }
}

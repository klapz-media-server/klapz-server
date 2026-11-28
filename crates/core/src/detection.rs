//! Finding intros and credits: where a player's "Skip intro" and "Skip credits" lead.
//!
//! The reference finds a season's intros by comparing the sound of its episodes, and credits by
//! looking at frames (`docs/plex/scanner/analysis.md`, §6 and §7). Here intros are found its way,
//! from the Chromaprint fingerprints its own Fingerprinter computes, and credits from how the
//! end of a file looks, measured by ffmpeg, joined for an episode by the sound its season's
//! endings share. Every read is ffmpeg-plex's, run as a child of the server by the
//! [`MediaAnalyzer`]; only the comparison runs here.
//!
//! A chapter named after an intro or credits, in whatever language (`detection::chapters`), is
//! taken as it is, before anything is read: a file whose chapters answer every kind it awaits is
//! not opened, though its episode is still compared with its season when another awaits.
//!
//! A season is the unit of work, since its episodes are compared, and a film is one of its
//! own. What has been looked at is recorded per item and kind, a result "none found" included,
//! so that nothing is read twice. A marker set by hand, or imported from the reference, is the
//! work's own: it is never replaced, and its item is not looked at again. Detection runs in the
//! background as the analysis does, after it, while each library's settings (its own, else the
//! server's) allow it, reading them at every round.

pub mod chapters;
mod credits;
pub mod intro;
mod matching;

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use klapz_scanner::report::Fingerprint;
use tokio::sync::Notify;
use tokio::task::{AbortHandle, JoinHandle};

use crate::files::{FileLocation, LibraryFiles};
use crate::ids::{RatingKey, SectionId};
use crate::library::{LibraryError, LibraryRepository, SectionKind};
use crate::now_epoch;
use crate::page::{Window, MAX_ITEMS};
use crate::scan::{AnalyzeError, MediaAnalyzer};
use crate::settings::{self, SettingDefinition, SettingsError, SettingsRepository};

pub use chapters::TitledChapter;

/// The version of what finds intros, recorded with what it found.
pub const INTRO_VERSION: i32 = 1;

/// The version of what finds credits.
pub const CREDITS_VERSION: i32 = 1;

/// A file that failed this many times is not looked at again until asked for.
pub const MAX_FAILURES: i32 = 3;

/// How often storage is asked for work besides being woken: the analysis ends its reads
/// without telling.
const POLL: Duration = Duration::from_secs(120);

/// What detection finds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DetectionKind {
    Intros,
    Credits,
}

impl DetectionKind {
    pub const fn version(self) -> i32 {
        match self {
            Self::Intros => INTRO_VERSION,
            Self::Credits => CREDITS_VERSION,
        }
    }

    /// Whether a library of this kind holds what is found: intros belong to series, credits
    /// to films and series.
    pub const fn applies_to(self, library: SectionKind) -> bool {
        match self {
            Self::Intros => matches!(library, SectionKind::Show),
            Self::Credits => matches!(library, SectionKind::Movie | SectionKind::Show),
        }
    }

    /// The per-library setting that turns its detection on and off.
    pub const fn setting(self) -> &'static SettingDefinition {
        match self {
            Self::Intros => &settings::DETECT_INTROS,
            Self::Credits => &settings::DETECT_CREDITS,
        }
    }
}

/// Where a marker found sits, in milliseconds from the start of the media.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Span {
    pub start_ms: i64,
    pub end_ms: i64,
    /// Credits that run to the end.
    pub is_final: bool,
}

impl Span {
    #[allow(
        clippy::cast_possible_truncation,
        reason = "milliseconds of a media file, far inside i64"
    )]
    fn rounded(start_ms: f64, end_ms: f64, is_final: bool) -> Self {
        Self {
            start_ms: start_ms.round() as i64,
            end_ms: end_ms.round() as i64,
            is_final,
        }
    }
}

/// A season or a film waiting for detection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetectionJob {
    pub section: SectionId,
    /// The season, or the film.
    pub subject: RatingKey,
    pub kinds: Vec<DetectionKind>,
}

/// A file a job reads: an episode of its season, or its film. Only an item whose first version
/// is one file is read, as on the reference (*Detection is unsupported with multi-part media
/// items*).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetectionTarget {
    pub item: RatingKey,
    /// As recorded, what [`LibraryFiles::stored_path`] gave. `None` when the item is not read:
    /// it has no file, several, or no known length.
    pub path: Option<String>,
    pub duration_ms: i64,
    /// Its chapters that have a title.
    pub chapters: Vec<TitledChapter>,
    /// The kinds this item takes results for: those of the job that it holds no marker of its
    /// own of, and has not failed too often. An episode awaiting nothing is still compared
    /// with its season.
    pub awaits: Vec<DetectionKind>,
}

/// What was learnt of one item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Looked at: these spans, perhaps none.
    Found {
        item: RatingKey,
        kind: DetectionKind,
        spans: Vec<Span>,
    },
    /// Its file could not be read as media.
    Failed {
        item: RatingKey,
        kind: DetectionKind,
    },
}

/// Which work storage may hand out.
#[derive(Debug, Clone, Default)]
pub struct DetectionFilter {
    /// Libraries whose intros are found.
    pub intros: Vec<SectionId>,
    /// Libraries whose credits are found.
    pub credits: Vec<SectionId>,
    /// Being read already.
    pub busy: Vec<RatingKey>,
}

#[derive(Debug, thiserror::Error)]
pub enum DetectionError {
    #[error("detection storage failed")]
    Storage(#[source] Box<dyn std::error::Error + Send + Sync>),
    #[error(transparent)]
    Library(#[from] LibraryError),
    #[error(transparent)]
    Settings(#[from] SettingsError),
    /// Nothing can be read for now.
    #[error("intros and credits cannot be detected: {0}")]
    Unavailable(String),
}

/// Storage port for what detection reads and writes.
#[async_trait::async_trait]
pub trait DetectionRepository: Send + Sync + std::fmt::Debug {
    /// Up to `limit` seasons and films holding an item that awaits a kind its library has on,
    /// and whose files' headers are all read.
    async fn pending(
        &self,
        limit: usize,
        filter: &DetectionFilter,
    ) -> Result<Vec<DetectionJob>, DetectionError>;

    /// The files a job reads, episodes in their order.
    async fn targets(&self, job: &DetectionJob) -> Result<Vec<DetectionTarget>, DetectionError>;

    /// Writes what was found, in one transaction: an item's earlier detected markers of a kind
    /// give way to the new ones, unless it has gained a marker of its own since, which is kept.
    async fn store(&self, outcomes: &[Outcome], now: i64) -> Result<(), DetectionError>;

    /// Asks for `kinds` to be found again on `item` — a film, an episode, or every episode of a
    /// season or a series: failures are forgotten, and with `force` what detection or an
    /// import found too. Markers set by hand stay. Whether the item holds anything to look at.
    async fn request(
        &self,
        item: RatingKey,
        kinds: &[DetectionKind],
        force: bool,
    ) -> Result<bool, DetectionError>;
}

/// Whether `kind` is found in a library: its setting is on there (the library's own value,
/// else the server's), and the library holds that kind of thing.
///
/// # Errors
///
/// When the settings cannot be read.
pub async fn is_enabled(
    settings: &dyn SettingsRepository,
    section: SectionId,
    library: SectionKind,
    kind: DetectionKind,
) -> Result<bool, SettingsError> {
    if !kind.applies_to(library) {
        return Ok(false);
    }
    let switches = settings::switches(settings, &[kind.setting()]).await?;
    Ok(switches.iter().all(|switch| switch.is_on(section)))
}

/// Finds intros and credits in the background; one per server, cheap to clone.
#[derive(Debug, Clone)]
pub struct BackgroundDetection {
    shared: Arc<Shared>,
}

#[derive(Debug)]
struct Shared {
    store: Arc<dyn DetectionRepository>,
    library: Arc<dyn LibraryRepository>,
    files: Arc<dyn LibraryFiles>,
    analyzer: Arc<dyn MediaAnalyzer>,
    settings: Arc<dyn SettingsRepository>,
    state: Mutex<State>,
    wake: Notify,
}

#[derive(Debug, Default)]
struct State {
    busy: HashMap<RatingKey, Busy>,
    /// Libraries a scan is walking, whose items may be about to change.
    walking: HashSet<SectionId>,
    /// Libraries whose files wait for their next scan: one could not be opened, or an owner
    /// cancelled its scan.
    paused: HashSet<SectionId>,
    /// Why nothing can be read at all: the tools are missing.
    unavailable: Option<String>,
}

#[derive(Debug)]
struct Busy {
    section: SectionId,
    task: AbortHandle,
}

/// Why a job stopped before storing anything.
enum Stop {
    /// A file could not be opened: its library waits for its next scan.
    Unreachable,
    /// The tools cannot run.
    Unavailable,
}

impl BackgroundDetection {
    pub fn new(
        store: Arc<dyn DetectionRepository>,
        library: Arc<dyn LibraryRepository>,
        files: Arc<dyn LibraryFiles>,
        analyzer: Arc<dyn MediaAnalyzer>,
        settings: Arc<dyn SettingsRepository>,
    ) -> Self {
        Self {
            shared: Arc::new(Shared {
                store,
                library,
                files,
                analyzer,
                settings,
                state: Mutex::default(),
                wake: Notify::new(),
            }),
        }
    }

    /// Looks for work as long as the server runs.
    pub fn spawn(&self) -> JoinHandle<()> {
        let detection = self.clone();
        tokio::spawn(async move {
            loop {
                let woken = detection.shared.wake.notified();
                if let Err(error) = detection.round().await {
                    tracing::error!(%error, "cannot look for intros and credits to detect");
                }
                tokio::select! {
                    () = woken => {}
                    () = tokio::time::sleep(POLL) => {}
                }
            }
        })
    }

    /// Finds the intros and credits one library awaits, one season or film at a time, outside
    /// a server: what the settings allow, to the end.
    ///
    /// # Errors
    ///
    /// Storage's failure, or why its files cannot be read: the tools cannot run, or a file
    /// cannot be opened.
    pub async fn detect_library(&self, section: SectionId) -> Result<(), DetectionError> {
        let settings = self.shared.settings.as_ref();
        let library = self.shared.library.section(section).await?;
        let mut filter = DetectionFilter::default();
        if is_enabled(settings, section, library.kind, DetectionKind::Intros).await? {
            filter.intros.push(section);
        }
        if is_enabled(settings, section, library.kind, DetectionKind::Credits).await? {
            filter.credits.push(section);
        }
        while let Some(job) = self.shared.store.pending(1, &filter).await?.pop() {
            self.shared.detect(&job).await?;
            let state = self.shared.lock();
            if let Some(reason) = &state.unavailable {
                return Err(DetectionError::Unavailable(reason.clone()));
            }
            if state.paused.contains(&section) {
                return Err(DetectionError::Unavailable(
                    "a file of the library cannot be opened".to_owned(),
                ));
            }
        }
        Ok(())
    }

    /// Asks for `kinds` to be found on `item` again, and looks at once; see
    /// [`DetectionRepository::request`]. The library's next scan is no longer waited for.
    ///
    /// # Errors
    ///
    /// Storage's failure.
    pub async fn request(
        &self,
        section: SectionId,
        item: RatingKey,
        kinds: &[DetectionKind],
        force: bool,
    ) -> Result<bool, DetectionError> {
        let found = self.shared.store.request(item, kinds, force).await?;
        {
            let mut state = self.shared.lock();
            state.paused.remove(&section);
            state.unavailable = None;
        }
        self.shared.wake.notify_one();
        Ok(found)
    }

    pub(crate) fn walking(&self, section: SectionId) {
        let mut state = self.shared.lock();
        state.walking.insert(section);
        state.paused.remove(&section);
        state.unavailable = None;
        state.abort(section);
    }

    pub(crate) fn walked(&self, section: SectionId) {
        self.shared.lock().walking.remove(&section);
        self.shared.wake.notify_one();
    }

    pub(crate) fn pause(&self, section: SectionId) -> bool {
        let mut state = self.shared.lock();
        state.paused.insert(section);
        state.abort(section)
    }

    pub(crate) fn forget(&self, section: SectionId) {
        self.shared.lock().abort(section);
    }

    /// Starts what storage has waiting, as many as the setting allows.
    async fn round(&self) -> Result<(), DetectionError> {
        let settings = self.shared.settings.as_ref();
        let concurrency: usize = settings::value_of(settings, &settings::DETECTION_CONCURRENCY)
            .await?
            .parse()
            .unwrap_or(1);
        let (free, held, busy) = {
            let state = self.shared.lock();
            if state.unavailable.is_some() {
                return Ok(());
            }
            let held: HashSet<SectionId> = state.walking.union(&state.paused).copied().collect();
            (
                concurrency.saturating_sub(state.busy.len()),
                held,
                state.busy.keys().copied().collect(),
            )
        };
        if free == 0 {
            return Ok(());
        }
        let mut filter = DetectionFilter {
            busy,
            ..DetectionFilter::default()
        };
        let libraries = self
            .shared
            .library
            .sections(None, Window::first(MAX_ITEMS))
            .await?;
        for library in libraries
            .items
            .iter()
            .filter(|library| !held.contains(&library.id))
        {
            for kind in [DetectionKind::Intros, DetectionKind::Credits] {
                if is_enabled(settings, library.id, library.kind, kind).await? {
                    match kind {
                        DetectionKind::Intros => filter.intros.push(library.id),
                        DetectionKind::Credits => filter.credits.push(library.id),
                    }
                }
            }
        }
        if filter.intros.is_empty() && filter.credits.is_empty() {
            return Ok(());
        }
        for job in self.shared.store.pending(free, &filter).await? {
            self.start(job);
        }
        Ok(())
    }

    fn start(&self, job: DetectionJob) {
        let shared = Arc::clone(&self.shared);
        let mut state = self.shared.lock();
        let (subject, section) = (job.subject, job.section);
        // Spawned under the lock, so that the task, which removes its entry as it ends, cannot
        // end before the entry is there.
        let task = tokio::spawn(async move {
            let _done = Done {
                shared: Arc::clone(&shared),
                subject,
            };
            if let Err(error) = shared.detect(&job).await {
                tracing::error!(subject = subject.get(), %error, "cannot store detected markers");
            }
        });
        state.busy.insert(
            subject,
            Busy {
                section,
                task: task.abort_handle(),
            },
        );
    }
}

impl Shared {
    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    async fn detect(&self, job: &DetectionJob) -> Result<(), DetectionError> {
        let mut outcomes = Vec::new();
        let mut targets = self.store.targets(job).await?;
        for target in &mut targets {
            if target.path.is_none() {
                continue;
            }
            let named = chapters::markers(&target.chapters, target.duration_ms);
            target.awaits.retain(|kind| match named.of(*kind) {
                Some(spans) => {
                    outcomes.push(Outcome::Found {
                        item: target.item,
                        kind: *kind,
                        spans,
                    });
                    false
                }
                None => true,
            });
        }
        // What the chapters did not answer; the rest of the season is still read beside it.
        let kinds: Vec<DetectionKind> = job
            .kinds
            .iter()
            .copied()
            .filter(|kind| {
                targets
                    .iter()
                    .any(|target| target.path.is_some() && target.awaits.contains(kind))
            })
            .collect();
        let mut read = Vec::new();
        for target in targets {
            if kinds.is_empty() && target.path.is_some() {
                continue;
            }
            let Some(path) = &target.path else {
                // Looked at, and nothing to find: there is no single file to read.
                outcomes.extend(target.awaits.iter().map(|kind| Outcome::Found {
                    item: target.item,
                    kind: *kind,
                    spans: Vec::new(),
                }));
                continue;
            };
            match crate::scan::locate(
                self.library.as_ref(),
                self.files.as_ref(),
                job.section,
                path,
            )
            .await
            {
                Ok(location) => read.push((target, location)),
                Err(reason) => {
                    tracing::warn!(%path, %reason, "cannot open the file; its library's detection waits for its next scan");
                    self.pause(job.section);
                    return Ok(());
                }
            }
        }
        let found = async {
            if kinds.contains(&DetectionKind::Intros) {
                outcomes.extend(self.intros(&read).await?);
            }
            if kinds.contains(&DetectionKind::Credits) {
                outcomes.extend(self.credits(&read).await?);
            }
            Ok::<_, Stop>(())
        }
        .await;
        match found {
            Ok(()) => {
                self.store.store(&outcomes, now_epoch()).await?;
                tracing::info!(
                    subject = job.subject.get(),
                    found = outcomes
                        .iter()
                        .filter(|outcome| matches!(outcome, Outcome::Found { spans, .. } if !spans.is_empty()))
                        .count(),
                    "intros and credits detected"
                );
            }
            Err(Stop::Unreachable) => self.pause(job.section),
            Err(Stop::Unavailable) => {}
        }
        Ok(())
    }

    /// Every target's intro, its season compared.
    async fn intros(&self, read: &[(DetectionTarget, FileLocation)]) -> Result<Vec<Outcome>, Stop> {
        let mut outcomes = Vec::new();
        let mut compared = Vec::new();
        let mut prints = Vec::new();
        let mut item_ms = 0.0;
        for (target, file) in read {
            let length = intro_length(target.duration_ms);
            match self.analyzer.fingerprint(file, 0, length).await {
                Ok(print) => {
                    item_ms = value_ms(&print);
                    compared.push(target);
                    prints.push(print.values);
                }
                Err(error) => {
                    self.fault(target, &error)?;
                    outcomes.extend(failed(target, DetectionKind::Intros));
                }
            }
        }
        let intros = compare(prints, move |prints| intro::season_intros(prints, item_ms)).await;
        for (target, intro) in compared.into_iter().zip(intros) {
            if target.awaits.contains(&DetectionKind::Intros) {
                outcomes.push(Outcome::Found {
                    item: target.item,
                    kind: DetectionKind::Intros,
                    spans: intro.into_iter().collect(),
                });
            }
        }
        Ok(outcomes)
    }

    /// Every target's credits: from its frames, and the ending its season shares.
    async fn credits(
        &self,
        read: &[(DetectionTarget, FileLocation)],
    ) -> Result<Vec<Outcome>, Stop> {
        let mut endings = vec![None; read.len()];
        if read.len() > 1 {
            let mut compared = Vec::new();
            let mut prints = Vec::new();
            let mut starts = Vec::new();
            let mut item_ms = 0.0;
            for (index, (target, file)) in read.iter().enumerate() {
                let (from, length) = ending(target.duration_ms);
                match self.analyzer.fingerprint(file, from, length).await {
                    Ok(print) => {
                        item_ms = value_ms(&print);
                        compared.push(index);
                        prints.push(print.values);
                        starts.push(from);
                    }
                    // Its frames are read next, which tells the same failure.
                    Err(error) => self.fault(target, &error)?,
                }
            }
            let shared = compare(prints, move |prints| {
                credits::shared_endings(prints, &starts, item_ms)
            })
            .await;
            for (index, ending) in compared.into_iter().zip(shared) {
                endings[index] = ending;
            }
        }
        let mut outcomes = Vec::new();
        for ((target, file), ending) in read.iter().zip(endings) {
            if !target.awaits.contains(&DetectionKind::Credits) {
                continue;
            }
            let from = looked_at(target.duration_ms);
            let frames = match self.analyzer.frame_signals(file, from).await {
                Ok(frames) => Some(frames),
                Err(error) => {
                    self.fault(target, &error)?;
                    None
                }
            };
            if frames.is_none() && ending.is_none() {
                outcomes.extend(failed(target, DetectionKind::Credits));
                continue;
            }
            outcomes.push(Outcome::Found {
                item: target.item,
                kind: DetectionKind::Credits,
                spans: credits::credits(frames.as_ref(), ending, target.duration_ms),
            });
        }
        Ok(outcomes)
    }

    /// Whose fault a failed read is: the file's, which it is recorded against, or the setup's
    /// or the file's absence, which stop the job.
    fn fault(&self, target: &DetectionTarget, error: &AnalyzeError) -> Result<(), Stop> {
        match error {
            AnalyzeError::Unavailable(reason) => {
                tracing::error!(%reason, "intros and credits cannot be detected until the media tools run");
                self.lock().unavailable = Some(reason.clone());
                Err(Stop::Unavailable)
            }
            AnalyzeError::Unreachable(reason) => {
                tracing::warn!(item = target.item.get(), %reason, "cannot open the file to detect its intro and credits");
                Err(Stop::Unreachable)
            }
            AnalyzeError::Unreadable(reason) => {
                tracing::warn!(item = target.item.get(), %reason, "cannot detect the intro or credits of the file");
                Ok(())
            }
            error @ AnalyzeError::Failed(_) => {
                tracing::error!(item = target.item.get(), %error, "intro or credits detection failed");
                Ok(())
            }
        }
    }

    fn pause(&self, section: SectionId) {
        self.lock().paused.insert(section);
    }
}

impl State {
    fn abort(&mut self, section: SectionId) -> bool {
        let mut aborted = false;
        for busy in self.busy.values().filter(|busy| busy.section == section) {
            busy.task.abort();
            aborted = true;
        }
        aborted
    }
}

struct Done {
    shared: Arc<Shared>,
    subject: RatingKey,
}

impl Drop for Done {
    fn drop(&mut self) {
        self.shared.lock().busy.remove(&self.subject);
        self.shared.wake.notify_one();
    }
}

/// The time each value of a fingerprint covers.
#[allow(
    clippy::cast_precision_loss,
    reason = "about 123,810 microseconds, far below 2^52"
)]
fn value_ms(print: &Fingerprint) -> f64 {
    print.item_duration_us as f64 / 1000.0
}

fn failed(target: &DetectionTarget, kind: DetectionKind) -> Option<Outcome> {
    target.awaits.contains(&kind).then_some(Outcome::Failed {
        item: target.item,
        kind,
    })
}

/// Compares fingerprints on a blocking thread: a season of long episodes is millions of
/// values.
async fn compare<T: Send + 'static>(
    prints: Vec<Vec<u32>>,
    compare: impl FnOnce(&[&[u32]]) -> Vec<T> + Send + 'static,
) -> Vec<T> {
    let count = prints.len();
    let compared = tokio::task::spawn_blocking(move || {
        let prints: Vec<&[u32]> = prints.iter().map(Vec::as_slice).collect();
        compare(&prints)
    })
    .await;
    // Only a panic in the comparison fails the task; nothing is found then.
    compared.unwrap_or_else(|_| Vec::with_capacity(count))
}

/// The reference's measured length: half the episode, ten minutes at least, all of it at
/// most.
fn intro_length(duration_ms: i64) -> u64 {
    let duration = u64::try_from(duration_ms).unwrap_or(0);
    (duration / 2).max(600_000).min(duration)
}

/// Where an episode's ending starts, and how long it is.
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss,
    reason = "a non-negative duration in milliseconds, far below 2^52"
)]
fn ending(duration_ms: i64) -> (u64, u64) {
    let duration = u64::try_from(duration_ms).unwrap_or(0);
    let length = ((duration as f64 * credits::ENDING_SHARE) as u64).min(credits::MAX_ENDING_MS);
    (duration - length, length)
}

#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss,
    reason = "a non-negative duration in milliseconds, far below 2^52"
)]
fn looked_at(duration_ms: i64) -> u64 {
    (u64::try_from(duration_ms).unwrap_or(0) as f64 * credits::LOOKED_AT) as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_episode_is_fingerprinted_as_the_reference_does() {
        assert_eq!(intro_length(2_467_160), 1_233_580);
        assert_eq!(intro_length(840_000), 600_000);
        assert_eq!(intro_length(420_000), 420_000);
        assert_eq!(ending(2_400_000), (1_800_000, 600_000));
        assert_eq!(ending(1_200_000), (900_000, 300_000));
        assert_eq!(looked_at(6_000_000), 4_500_000);
    }
}

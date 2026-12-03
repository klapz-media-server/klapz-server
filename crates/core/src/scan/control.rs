//! Scans running in the background: at most one per library, each cancellable at once, and the
//! matching of what they find, the analysis of its files and the detection of its intros and
//! credits, which go on after them.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

use tokio::sync::Notify;

use crate::detection::{BackgroundDetection, DetectionError, DetectionKind};
use crate::files::LibraryFiles;
use crate::ids::{PartId, RatingKey, SectionId};
use crate::scan::matching::BackgroundMatching;
use crate::scan::{
    scan_section, Activity, AnalysisProgress, BackgroundAnalysis, ContentHash, MediaTask,
    PreviewThumbnails, ScanError, ScanRequest, Scanner, TaskScope,
};
use crate::source_metadata::Matching;

/// How far a library's files are read.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LibraryAnalysis {
    pub progress: AnalysisProgress,
    /// Whether some of its files are being read now.
    pub reading: bool,
    /// Why its files are not being read: the tools cannot run, or a file could not be opened.
    pub failure: Option<String>,
}

/// Starts and stops scans, and the analysis that follows them; what the API drives.
#[async_trait::async_trait]
pub trait ScanControl: Send + Sync + std::fmt::Debug {
    /// Starts a scan and returns at once. The library's files are read once it is walked.
    ///
    /// # Errors
    ///
    /// [`ScanError::AlreadyRunning`] when the library is being scanned.
    async fn start(&self, request: ScanRequest) -> Result<(), ScanError>;

    /// Asks the library's running scan to stop, stops matching what it found, and stops reading
    /// its files until its next scan; whether any was under way.
    fn cancel(&self, section: SectionId) -> bool;

    /// Whether the library is being walked. Matching what the walk found goes on apart, and
    /// does not count.
    fn is_running(&self, section: SectionId) -> bool;

    /// Why the library's last scan stopped before its end, cancelled aside. `None` when it
    /// ended, or when none ran since the server started.
    fn last_failure(&self, section: SectionId) -> Option<String>;

    /// Stops the reads and the matching under way in a library being deleted or given other
    /// roots: its files go with it, or with the scan that follows.
    fn forget(&self, section: SectionId);

    /// Reads a file's headers at once when they have not been read yet: a player is about to
    /// play it. Whether nothing is left to wait for.
    ///
    /// # Errors
    ///
    /// Storage's failure.
    async fn read_now(&self, part: PartId) -> Result<bool, ScanError>;

    /// # Errors
    ///
    /// Storage's failure.
    async fn analysis(&self, section: SectionId) -> Result<LibraryAnalysis, ScanError>;

    /// A setting of the analysis changed, for the server or a library: what it turned on is
    /// taken at once rather than at the next scan.
    fn settings_changed(&self);

    /// Queues `tasks` on the files of `scope` as asked for: taken before the rest of their
    /// kind, whatever the settings that turn them on say, the library read again if it waited
    /// for its next scan. How many files it covers.
    ///
    /// # Errors
    ///
    /// Storage's failure.
    async fn request_tasks(&self, scope: TaskScope, tasks: &[MediaTask]) -> Result<u64, ScanError>;

    /// The seeking thumbnails kept for a content, when they were made.
    async fn preview_thumbnails(&self, hash: &ContentHash) -> Option<PreviewThumbnails>;

    /// What is being done now — files' headers read, their packets measured, their subtitles
    /// extracted, their thumbnails made, films and series matched — oldest first.
    fn activities(&self) -> Vec<Activity>;

    /// What the scans read libraries through, and so where a root an owner names is looked
    /// up before a library is given it.
    fn files(&self) -> &dyn LibraryFiles;

    /// Asks for `kinds` to be found on `item` of `section` — a film, an episode, or every
    /// episode of a season or a series — and looks at once: what failed is tried again, and
    /// with `force` what was found already, a marker set by hand aside. Whether the item holds
    /// anything to look at; never when no detection runs.
    ///
    /// # Errors
    ///
    /// Storage's failure.
    async fn detect_markers(
        &self,
        section: SectionId,
        item: RatingKey,
        kinds: &[DetectionKind],
        force: bool,
    ) -> Result<bool, DetectionError>;
}

/// Runs each scan as a task of the current Tokio runtime, and hands what it found to the
/// analysis.
#[derive(Debug)]
pub struct BackgroundScans {
    scanner: Scanner,
    analysis: BackgroundAnalysis,
    /// What matches the items a walk leaves without a record; `None` when no provider is set
    /// up.
    matching: Option<BackgroundMatching>,
    /// What finds intros and credits; `None` when nothing does.
    detection: Option<BackgroundDetection>,
    /// Each running scan's cancel. Its one waiter is the scan's task, so a cancel sent before
    /// the task first waits is kept, not lost.
    running: Arc<Mutex<HashMap<SectionId, Arc<Notify>>>>,
    failures: Arc<Mutex<HashMap<SectionId, String>>>,
}

impl BackgroundScans {
    pub fn new(scanner: Scanner, analysis: BackgroundAnalysis) -> Self {
        Self {
            scanner,
            analysis,
            matching: None,
            detection: None,
            running: Arc::default(),
            failures: Arc::default(),
        }
    }

    /// Matches what each walk finds once it ends, as the reference runs its agent after the
    /// scanner, but in a task of its own: the walk only lists, so a library is browsable and
    /// can be scanned again while its items wait on a provider. Matching reads names, not
    /// files, so it does not wait for the analysis either.
    #[must_use]
    pub fn with_matching(mut self, matching: Matching) -> Self {
        self.matching = Some(BackgroundMatching::new(
            matching,
            self.analysis.settings(),
            self.analysis.activity_log(),
        ));
        self
    }

    /// Finds intros and credits in what was scanned once its files are read. A library being
    /// walked is not looked at, nor one whose scan was cancelled, until its next scan.
    #[must_use]
    pub fn with_detection(mut self, detection: BackgroundDetection) -> Self {
        self.detection = Some(detection);
        self
    }
}

#[async_trait::async_trait]
impl ScanControl for BackgroundScans {
    async fn start(&self, request: ScanRequest) -> Result<(), ScanError> {
        let section = request.section;
        let cancel = Arc::new(Notify::new());
        {
            let mut running = self.running.lock().unwrap_or_else(PoisonError::into_inner);
            if running.contains_key(&section) {
                return Err(ScanError::AlreadyRunning);
            }
            running.insert(section, Arc::clone(&cancel));
        }
        // Its plan was taken before this walk, which may remove what it is about to write to;
        // the walk's end asks for a matching again.
        if let Some(matching) = &self.matching {
            matching.stop(section);
        }
        self.analysis.walking(section);
        if let Some(detection) = &self.detection {
            detection.walking(section);
        }
        let scanner = self.scanner.clone();
        let analysis = self.analysis.clone();
        let detection = self.detection.clone();
        let matching = self.matching.clone();
        let running = Arc::clone(&self.running);
        let failures = Arc::clone(&self.failures);
        tokio::spawn(async move {
            // Dropped however the task ends, a panic included, so a library is never left
            // marked as being scanned, nor its files held.
            let mut finished = Finished {
                running,
                analysis: Some(analysis),
                detection,
                section,
            };
            tokio::select! {
                biased;
                // Whatever the scan waits on goes with it: a write in progress is rolled back,
                // a share that stopped answering left to answer no one.
                () = cancel.notified() => {
                    failures.lock().unwrap_or_else(PoisonError::into_inner).remove(&section);
                    tracing::info!(section = section.get(), "library scan cancelled");
                }
                walked = walk(&scanner, &request, &failures, &mut finished) => {
                    if let (true, Some(matching)) = (walked, matching) {
                        matching.request(section);
                    }
                }
            }
        });
        Ok(())
    }

    fn cancel(&self, section: SectionId) -> bool {
        let scanning = {
            let running = self.running.lock().unwrap_or_else(PoisonError::into_inner);
            match running.get(&section) {
                Some(cancel) => {
                    cancel.notify_one();
                    true
                }
                None => false,
            }
        };
        let matching = self
            .matching
            .as_ref()
            .is_some_and(|matching| matching.stop(section));
        let reading = self.analysis.pause(section);
        let detecting = self
            .detection
            .as_ref()
            .is_some_and(|detection| detection.pause(section));
        scanning || matching || reading || detecting
    }

    fn is_running(&self, section: SectionId) -> bool {
        self.running
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains_key(&section)
    }

    fn last_failure(&self, section: SectionId) -> Option<String> {
        self.failures
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&section)
            .cloned()
    }

    fn forget(&self, section: SectionId) {
        if let Some(matching) = &self.matching {
            matching.stop(section);
        }
        self.analysis.forget(section);
        if let Some(detection) = &self.detection {
            detection.forget(section);
        }
    }

    async fn read_now(&self, part: PartId) -> Result<bool, ScanError> {
        self.analysis.read_now(part).await
    }

    async fn analysis(&self, section: SectionId) -> Result<LibraryAnalysis, ScanError> {
        Ok(LibraryAnalysis {
            progress: self.analysis.progress(section).await?,
            reading: self.analysis.reads(section),
            failure: self.analysis.failure(section),
        })
    }

    fn settings_changed(&self) {
        self.analysis.settings_changed();
        if let Some(matching) = &self.matching {
            matching.settings_changed();
        }
    }

    async fn request_tasks(&self, scope: TaskScope, tasks: &[MediaTask]) -> Result<u64, ScanError> {
        self.analysis.request(scope, tasks).await
    }

    async fn preview_thumbnails(&self, hash: &ContentHash) -> Option<PreviewThumbnails> {
        self.analysis.preview_thumbnails(hash).await
    }

    fn activities(&self) -> Vec<Activity> {
        self.analysis.activities()
    }

    fn files(&self) -> &dyn LibraryFiles {
        self.scanner.files.as_ref()
    }

    async fn detect_markers(
        &self,
        section: SectionId,
        item: RatingKey,
        kinds: &[DetectionKind],
        force: bool,
    ) -> Result<bool, DetectionError> {
        match &self.detection {
            Some(detection) => detection.request(section, item, kinds, force).await,
            None => Ok(false),
        }
    }
}

/// One walk to its end, its files read as soon as it is over; whether it reached its end.
async fn walk(
    scanner: &Scanner,
    request: &ScanRequest,
    failures: &Mutex<HashMap<SectionId, String>>,
    finished: &mut Finished,
) -> bool {
    let section = request.section;
    let result = scan_section(scanner, request).await;
    finished.walked();
    {
        let mut failures = failures.lock().unwrap_or_else(PoisonError::into_inner);
        match &result {
            Ok(_) => failures.remove(&section),
            Err(error) => failures.insert(section, error.to_string()),
        };
    }
    match result {
        Ok(outcome) => {
            tracing::info!(
                section = section.get(),
                added = outcome.added,
                updated = outcome.updated,
                removed = outcome.removed,
                unavailable_roots = outcome.unavailable_roots,
                queued = outcome.queued,
                "library scanned"
            );
            true
        }
        Err(error) => {
            tracing::error!(section = section.get(), %error, "library scan failed");
            false
        }
    }
}

struct Finished {
    running: Arc<Mutex<HashMap<SectionId, Arc<Notify>>>>,
    /// Until the walk is over: what it found may then be read.
    analysis: Option<BackgroundAnalysis>,
    detection: Option<BackgroundDetection>,
    section: SectionId,
}

impl Finished {
    fn walked(&mut self) {
        if let Some(analysis) = self.analysis.take() {
            analysis.walked(self.section);
        }
        if let Some(detection) = self.detection.take() {
            detection.walked(self.section);
        }
    }
}

impl Drop for Finished {
    fn drop(&mut self) {
        self.walked();
        self.running
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.section);
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use std::sync::atomic::Ordering;
    use std::time::Duration;

    use klapz_scanner::report::{Analysis, DeepAnalysis};

    use super::*;
    use crate::files::FileLocation;
    use crate::library::SectionKind;
    use crate::scan::matching::tests::{dropped, matching, Unanswered};
    use crate::scan::walk::tests::{scanner, whole_library, Store, Tree};
    use crate::scan::{
        AnalysisTools, AnalyzeError, ContentHash, Extraction, MediaAnalyzer, MediaExtractor,
    };
    use crate::testing::InMemorySettings;

    const FILMS: SectionId = SectionId::new(1);

    /// The analysis is not run here: these tests are about the walk.
    #[derive(Debug)]
    struct Unused;

    #[async_trait::async_trait]
    impl MediaAnalyzer for Unused {
        async fn read_headers(&self, _file: &FileLocation) -> Result<Analysis, AnalyzeError> {
            Err(AnalyzeError::Unavailable(
                "not run in these tests".to_owned(),
            ))
        }

        async fn measure(
            &self,
            _file: &FileLocation,
            _duration_ms: Option<u64>,
        ) -> Result<DeepAnalysis, AnalyzeError> {
            Err(AnalyzeError::Unavailable(
                "not run in these tests".to_owned(),
            ))
        }

        async fn fingerprint(
            &self,
            _file: &FileLocation,
            _from_ms: u64,
            _length_ms: u64,
        ) -> Result<klapz_scanner::report::Fingerprint, AnalyzeError> {
            Err(AnalyzeError::Unavailable(
                "not run in these tests".to_owned(),
            ))
        }

        async fn frame_signals(
            &self,
            _file: &FileLocation,
            _from_ms: u64,
        ) -> Result<klapz_scanner::report::FrameSignals, AnalyzeError> {
            Err(AnalyzeError::Unavailable(
                "not run in these tests".to_owned(),
            ))
        }
    }

    #[async_trait::async_trait]
    impl MediaExtractor for Unused {
        async fn extract_subtitles(
            &self,
            _file: &FileLocation,
            _hash: &ContentHash,
        ) -> Result<Extraction, AnalyzeError> {
            Err(AnalyzeError::Unavailable(
                "not run in these tests".to_owned(),
            ))
        }

        async fn preview_thumbnails(&self, _hash: &ContentHash) -> Option<PreviewThumbnails> {
            None
        }

        async fn generate_preview_thumbnails(
            &self,
            _file: &FileLocation,
            _hash: &ContentHash,
            _frames: crate::scan::PreviewFrames,
        ) -> Result<Extraction, AnalyzeError> {
            Err(AnalyzeError::Unavailable(
                "not run in these tests".to_owned(),
            ))
        }
    }

    async fn ended(scans: &BackgroundScans) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while scans.is_running(FILMS) {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("the scan ends");
    }

    fn films(tree: Arc<Tree>) -> BackgroundScans {
        let scanner = scanner(SectionKind::Movie, tree, Arc::new(Store::default()));
        let analysis = BackgroundAnalysis::new(
            Arc::clone(&scanner.store),
            Arc::clone(&scanner.library),
            Arc::clone(&scanner.files),
            AnalysisTools {
                analyzer: Arc::new(Unused),
                extractor: Arc::new(Unused),
                settings: Arc::new(InMemorySettings::default()),
            },
        );
        BackgroundScans::new(scanner, analysis)
    }

    fn stalled() -> Arc<Tree> {
        Arc::new(Tree {
            stalled: vec!["Soul (2020)".to_owned()],
            ..Tree::with(&[("Soul (2020)/Soul (2020).mkv", 100, 10)])
        })
    }

    #[tokio::test]
    async fn a_scan_failing_mid_way_releases_its_library_and_says_why() {
        let scans = films(Arc::new(Tree {
            broken: vec!["Up (2009)".to_owned()],
            ..Tree::with(&[
                ("Soul (2020)/Soul (2020).mkv", 100, 10),
                ("Up (2009)/Up (2009).mkv", 200, 20),
            ])
        }));
        scans.start(whole_library()).await.unwrap();
        ended(&scans).await;
        assert_eq!(
            scans.last_failure(FILMS).as_deref(),
            Some("cannot list /media/Up (2009): reading library files failed")
        );
        assert!(!scans.cancel(FILMS));
        scans.start(whole_library()).await.unwrap();
        ended(&scans).await;
    }

    #[tokio::test]
    async fn a_cancel_ends_a_scan_at_once_whatever_it_waits_on() {
        let tree = stalled();
        let scans = films(Arc::clone(&tree));
        scans.start(whole_library()).await.unwrap();
        tree.stall.started.notified().await;
        assert!(matches!(
            scans.start(whole_library()).await,
            Err(ScanError::AlreadyRunning)
        ));

        assert!(scans.cancel(FILMS));
        ended(&scans).await;
        assert!(
            tree.stall.dropped.load(Ordering::SeqCst),
            "the listing is dropped with the scan"
        );
        assert_eq!(scans.last_failure(FILMS), None, "a cancel is no failure");
        scans.start(whole_library()).await.unwrap();
    }

    #[tokio::test]
    async fn a_library_is_released_once_walked_while_its_matching_waits() {
        let provider = Arc::new(Unanswered::held());
        let scans = films(Arc::new(Tree::with(&[(
            "Soul (2020)/Soul (2020).mkv",
            100,
            10,
        )])))
        .with_matching(matching(Arc::clone(&provider)));
        scans.start(whole_library()).await.unwrap();
        provider.asked.notified().await;
        ended(&scans).await;

        assert!(scans.cancel(FILMS), "the matching was under way");
        dropped(&provider).await;
        assert!(!scans.cancel(FILMS), "nothing is left to cancel");
    }

    #[tokio::test]
    async fn a_new_scan_drops_the_matching_planned_before_it() {
        let provider = Arc::new(Unanswered::held());
        let scans = films(Arc::new(Tree::with(&[(
            "Soul (2020)/Soul (2020).mkv",
            100,
            10,
        )])))
        .with_matching(matching(Arc::clone(&provider)));
        scans.start(whole_library()).await.unwrap();
        provider.asked.notified().await;
        ended(&scans).await;

        scans.start(whole_library()).await.unwrap();
        dropped(&provider).await;
        provider.asked.notified().await;
    }

    #[tokio::test]
    async fn a_cancel_sent_before_the_scan_runs_is_not_lost() {
        let tree = stalled();
        let scans = films(Arc::clone(&tree));
        scans.start(whole_library()).await.unwrap();
        assert!(scans.cancel(FILMS));
        ended(&scans).await;
        assert!(!tree.stall.dropped.load(Ordering::SeqCst), "it never began");
    }
}

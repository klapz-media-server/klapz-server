//! Matching what scans find, in the background: one task per film or series no record describes
//! yet, and per series whose new seasons or episodes none describes, as many at once over every
//! library as `matching.concurrency` says, each an activity while it runs. A series' new
//! episodes take their records from the series' record as storage keeps it, without asking the
//! provider unless one is not in it. A walk only lists, so a library is browsable, and can be scanned again, while
//! its items wait on a provider.
//!
//! Nothing is queued in storage: a library's plan is what it holds without a record, so what a
//! stopped server did not match is planned again by the library's next scan.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

use tokio::sync::Notify;
use tokio::task::{AbortHandle, JoinSet};

use crate::ids::SectionId;
use crate::now_epoch;
use crate::scan::{Activities, ActivityWork};
use crate::settings::{self, SettingsRepository};
use crate::source_metadata::{Matching, Outcome, SourceMetadataError};

/// One per server, cheap to clone.
#[derive(Debug, Clone)]
pub(crate) struct BackgroundMatching {
    shared: Arc<Shared>,
}

#[derive(Debug)]
struct Shared {
    matching: Matching,
    settings: Arc<dyn SettingsRepository>,
    activities: Activities,
    state: Mutex<State>,
    /// An item ended, or the setting may have changed: a slot may be free.
    freed: Notify,
}

#[derive(Debug, Default)]
struct State {
    /// Each library's matching, which holds its items' tasks: aborting it aborts them.
    libraries: HashMap<SectionId, (u64, AbortHandle)>,
    /// Tells a library's matching that ends apart from the one that replaced it.
    next: u64,
    /// Items being matched now, over every library.
    running: usize,
}

impl BackgroundMatching {
    pub(crate) fn new(
        matching: Matching,
        settings: Arc<dyn SettingsRepository>,
        activities: Activities,
    ) -> Self {
        Self {
            shared: Arc::new(Shared {
                matching,
                settings,
                activities,
                state: Mutex::default(),
                freed: Notify::new(),
            }),
        }
    }

    /// Matches what the library holds without a record, in place of any matching under way:
    /// what that one planned may be gone.
    pub(crate) fn request(&self, section: SectionId) {
        let mut state = self.shared.lock();
        let generation = state.next;
        state.next += 1;
        let shared = Arc::clone(&self.shared);
        // Spawned under the lock, so that the task, which removes its entry as it ends, cannot
        // end before the entry is there.
        let task = tokio::spawn(async move {
            let _done = LibraryDone {
                shared: Arc::clone(&shared),
                section,
                generation,
            };
            shared.match_library(section).await;
        });
        if let Some((_, previous)) = state
            .libraries
            .insert(section, (generation, task.abort_handle()))
        {
            previous.abort();
        }
    }

    /// Drops the library's matching and its items' tasks at their next wait: the items they
    /// finished keep their records, the others are planned again by the next scan. Whether
    /// one was under way.
    pub(crate) fn stop(&self, section: SectionId) -> bool {
        let stopped = self.shared.lock().libraries.remove(&section);
        stopped.is_some_and(|(_, task)| {
            task.abort();
            true
        })
    }

    /// The setting may have changed: a raised limit is taken at once.
    pub(crate) fn settings_changed(&self) {
        self.shared.freed.notify_waiters();
    }
}

impl Shared {
    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    async fn match_library(self: &Arc<Self>, section: SectionId) {
        let plan = match self.matching.plan(section, false).await {
            Ok(plan) => plan,
            Err(SourceMetadataError::UnsupportedKind | SourceMetadataError::NoSource) => return,
            Err(error) => {
                tracing::warn!(section = section.get(), %error, "cannot plan a library's matching");
                return;
            }
        };
        if plan.targets.is_empty() && plan.orphans.is_empty() {
            return;
        }
        let language = plan.language;
        let mut tally = Tally::default();
        // Dropped with this task, the items' tasks are aborted with it.
        let mut items = JoinSet::new();
        let jobs = plan
            .targets
            .into_iter()
            .map(|target| (target, false))
            .chain(plan.orphans.into_iter().map(|target| (target, true)));
        for (target, orphaned) in jobs {
            let slot = self.slot().await;
            let shared = Arc::clone(self);
            items.spawn(async move {
                let _slot = slot;
                let item = target.target.item.id;
                let _activity =
                    shared
                        .activities
                        .begin(section, ActivityWork::Matching { item }, now_epoch());
                let outcome = if orphaned {
                    shared
                        .matching
                        .orphans(&target, language, now_epoch())
                        .await
                } else {
                    shared.matching.target(&target, language, now_epoch()).await
                };
                if let Err(reason) = &outcome {
                    tracing::warn!(item = item.get(), %reason, "matching failed");
                }
                outcome
            });
            while let Some(ended) = items.try_join_next() {
                tally.add(&ended);
            }
        }
        while let Some(ended) = items.join_next().await {
            tally.add(&ended);
        }
        tracing::info!(
            section = section.get(),
            matched = tally.matched,
            unmatched = tally.unmatched,
            failed = tally.failed,
            "library matched"
        );
    }

    /// Waits until fewer items are being matched than the setting allows, and takes the slot.
    async fn slot(self: &Arc<Self>) -> Slot {
        loop {
            let freed = self.freed.notified();
            tokio::pin!(freed);
            // Registered before the count is read, so a slot freed in between is not missed.
            freed.as_mut().enable();
            let limit = self.limit().await;
            {
                let mut state = self.lock();
                if state.running < limit {
                    state.running += 1;
                    return Slot(Arc::clone(self));
                }
            }
            freed.await;
        }
    }

    async fn limit(&self) -> usize {
        match settings::value_of(self.settings.as_ref(), &settings::MATCHING_CONCURRENCY).await {
            Ok(value) => value.parse::<usize>().unwrap_or(1).max(1),
            Err(error) => {
                tracing::warn!(
                    %error,
                    "cannot read the matching concurrency, matching one at a time"
                );
                1
            }
        }
    }
}

/// An item's place among those matched at once, given back however its task ends.
struct Slot(Arc<Shared>);

impl Drop for Slot {
    fn drop(&mut self) {
        self.0.lock().running -= 1;
        self.0.freed.notify_waiters();
    }
}

/// Removes a library's entry however its matching ends, unless another took its place.
struct LibraryDone {
    shared: Arc<Shared>,
    section: SectionId,
    generation: u64,
}

impl Drop for LibraryDone {
    fn drop(&mut self) {
        let mut state = self.shared.lock();
        if state
            .libraries
            .get(&self.section)
            .is_some_and(|(generation, _)| *generation == self.generation)
        {
            state.libraries.remove(&self.section);
        }
    }
}

#[derive(Debug, Default)]
struct Tally {
    matched: usize,
    unmatched: usize,
    failed: usize,
}

impl Tally {
    fn add(&mut self, ended: &Result<Result<Outcome, String>, tokio::task::JoinError>) {
        match ended {
            Ok(Ok(Outcome::Matched(_))) => self.matched += 1,
            Ok(Ok(Outcome::Unmatched(_))) => self.unmatched += 1,
            Ok(Err(_)) | Err(_) => self.failed += 1,
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    use tokio::sync::Semaphore;

    use super::*;
    use crate::ids::{RatingKey, UserId};
    use crate::language::LanguageTag;
    use crate::metadata::{ItemKind, MetadataItem};
    use crate::settings::SettingUpdate;
    use crate::source_metadata::theme::{ItemTheme, SeriesFiles, ShownTheme, ThemeSource};
    use crate::source_metadata::{
        AgentError, AppliedItem, Candidate, ExternalId, ItemImage, MatchPlan, MatchQuery,
        MatchTarget, MetadataSource, MetadataSources, SavedSource, ShownImage,
        SourceMetadataRepository, SourceRecord, Target,
    };
    use crate::testing::InMemorySettings;

    const FILMS: SectionId = SectionId::new(1);

    /// A provider whose library's plan never comes when `held`, and otherwise lists its films,
    /// each of whose searches waits until the test lets one through.
    #[derive(Debug)]
    pub(crate) struct Unanswered {
        held: bool,
        films: Vec<RatingKey>,
        pub(crate) asked: Notify,
        pub(crate) dropped: Arc<AtomicBool>,
        searches: Semaphore,
    }

    impl Unanswered {
        fn new(held: bool, films: i64) -> Self {
            Self {
                held,
                films: (1..=films).map(RatingKey::new).collect(),
                asked: Notify::new(),
                dropped: Arc::default(),
                searches: Semaphore::new(0),
            }
        }

        pub(crate) fn held() -> Self {
            Self::new(true, 0)
        }

        fn films(count: i64) -> Self {
            Self::new(false, count)
        }
    }

    struct DroppedFlag(Arc<AtomicBool>);

    impl Drop for DroppedFlag {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    fn film(id: RatingKey) -> MatchTarget {
        MatchTarget {
            target: Target {
                item: MetadataItem {
                    id,
                    section_id: FILMS,
                    parent_id: None,
                    kind: ItemKind::Movie,
                    guid: format!("local://{}", id.get()),
                    title: Some(format!("Film {}", id.get())),
                    title_sort: None,
                    original_title: None,
                    summary: None,
                    tagline: None,
                    studio: None,
                    content_rating: None,
                    content_rating_age: None,
                    position: None,
                    year: Some(2020),
                    released_on: None,
                    duration_ms: None,
                    rating: None,
                    audience_rating: None,
                    added_at: 0,
                    updated_at: 0,
                    refreshed_at: None,
                    chapter_source: None,
                },
                locked: std::collections::BTreeSet::new(),
            },
            seasons: Vec::new(),
            linked: None,
        }
    }

    #[async_trait::async_trait]
    impl SourceMetadataRepository for Unanswered {
        async fn match_plan(
            &self,
            _section: SectionId,
            _force: bool,
        ) -> Result<MatchPlan, SourceMetadataError> {
            self.asked.notify_one();
            if self.held {
                let _flag = DroppedFlag(Arc::clone(&self.dropped));
                std::future::pending::<()>().await;
            }
            Ok(MatchPlan {
                kind: ItemKind::Movie,
                language: LanguageTag::parse("en-US").unwrap(),
                targets: self.films.iter().copied().map(film).collect(),
                orphans: Vec::new(),
            })
        }

        async fn stored_series(
            &self,
            _agent: &str,
            _provider_id: &str,
        ) -> Result<Option<(SourceRecord, SavedSource)>, SourceMetadataError> {
            unreachable!("only films are planned")
        }

        async fn save(
            &self,
            _record: &SourceRecord,
            _at: i64,
        ) -> Result<SavedSource, SourceMetadataError> {
            unreachable!("nothing is found")
        }

        async fn imported_guid(
            &self,
            _kind: ItemKind,
            _ids: &[ExternalId],
        ) -> Result<Option<String>, SourceMetadataError> {
            unreachable!("nothing is found")
        }

        async fn apply(&self, _items: &[AppliedItem], _at: i64) -> Result<(), SourceMetadataError> {
            unreachable!("nothing is found")
        }

        async fn save_images(
            &self,
            _images: &[ItemImage],
            _at: i64,
        ) -> Result<(), SourceMetadataError> {
            unreachable!("nothing is found")
        }

        async fn item_target(
            &self,
            _item: RatingKey,
        ) -> Result<Option<(LanguageTag, MatchTarget)>, SourceMetadataError> {
            unreachable!("nothing is found")
        }

        async fn unmatch(&self, _item: RatingKey) -> Result<(), SourceMetadataError> {
            unreachable!("nothing is found")
        }

        async fn images_of(
            &self,
            _items: &[RatingKey],
        ) -> Result<Vec<ShownImage>, SourceMetadataError> {
            unreachable!("nothing is found")
        }

        async fn series_files(&self, _show: RatingKey) -> Result<SeriesFiles, SourceMetadataError> {
            unreachable!("nothing is found")
        }

        async fn save_theme(
            &self,
            _theme: &ItemTheme,
            _at: i64,
        ) -> Result<(), SourceMetadataError> {
            unreachable!("nothing is found")
        }

        async fn clear_theme(
            &self,
            _item: RatingKey,
            _source: Option<ThemeSource>,
        ) -> Result<(), SourceMetadataError> {
            unreachable!("nothing is found")
        }

        async fn themes_of(
            &self,
            _items: &[RatingKey],
        ) -> Result<Vec<ShownTheme>, SourceMetadataError> {
            unreachable!("nothing is found")
        }
    }

    #[async_trait::async_trait]
    impl MetadataSource for Unanswered {
        fn agent(&self) -> &'static str {
            "tmdb"
        }

        async fn search(&self, _query: &MatchQuery) -> Result<Vec<Candidate>, AgentError> {
            self.searches.acquire().await.unwrap().forget();
            Ok(Vec::new())
        }

        async fn fetch(&self, _provider_id: &str) -> Result<SourceRecord, AgentError> {
            unreachable!("nothing is found")
        }
    }

    pub(crate) fn matching(provider: Arc<Unanswered>) -> Matching {
        Matching {
            repository: Arc::clone(&provider) as Arc<dyn SourceMetadataRepository>,
            sources: MetadataSources {
                films: Some(provider),
                series: None,
            },
            artwork: None,
            themes: None,
        }
    }

    pub(crate) async fn dropped(provider: &Unanswered) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while !provider.dropped.load(Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("the matching is dropped");
    }

    async fn set_limit(settings: &InMemorySettings, limit: u32, at: i64) {
        settings::update_settings(
            settings,
            None,
            &[SettingUpdate {
                key: settings::MATCHING_CONCURRENCY.key.to_owned(),
                value: Some(limit.to_string()),
            }],
            UserId::new(1),
            at,
        )
        .await
        .unwrap()
        .unwrap();
    }

    fn matched(activities: &Activities) -> Vec<RatingKey> {
        activities
            .under_way()
            .into_iter()
            .map(|activity| match activity.work {
                ActivityWork::Matching { item } => item,
                ActivityWork::File { .. } => unreachable!("only films are matched here"),
            })
            .collect()
    }

    /// Waits until exactly these films are being matched.
    async fn under_way(activities: &Activities, films: &[i64]) {
        let wanted: Vec<RatingKey> = films.iter().copied().map(RatingKey::new).collect();
        let reached = tokio::time::timeout(Duration::from_secs(5), async {
            while matched(activities) != wanted {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await;
        assert!(
            reached.is_ok(),
            "{wanted:?} under way, not {:?}",
            matched(activities)
        );
    }

    fn background(
        provider: &Arc<Unanswered>,
        settings: &Arc<InMemorySettings>,
    ) -> (BackgroundMatching, Activities) {
        let activities = Activities::default();
        let background = BackgroundMatching::new(
            matching(Arc::clone(provider)),
            Arc::clone(settings) as Arc<dyn SettingsRepository>,
            activities.clone(),
        );
        (background, activities)
    }

    #[tokio::test]
    async fn matches_as_many_films_at_once_as_the_setting_says_each_an_activity() {
        let provider = Arc::new(Unanswered::films(4));
        let settings = Arc::new(InMemorySettings::default());
        set_limit(&settings, 2, 0).await;
        let (background, activities) = background(&provider, &settings);
        background.request(FILMS);
        under_way(&activities, &[1, 2]).await;

        provider.searches.add_permits(1);
        under_way(&activities, &[2, 3]).await;

        // Raised, the setting is taken without waiting for a film to end.
        set_limit(&settings, 3, 1).await;
        background.settings_changed();
        under_way(&activities, &[2, 3, 4]).await;

        provider.searches.add_permits(3);
        under_way(&activities, &[]).await;
        tokio::time::timeout(Duration::from_secs(5), async {
            while background.shared.lock().libraries.contains_key(&FILMS) {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("the library's matching ends");
    }

    #[tokio::test]
    async fn a_stopped_library_leaves_no_film_being_matched() {
        let provider = Arc::new(Unanswered::films(3));
        let settings = Arc::new(InMemorySettings::default());
        set_limit(&settings, 2, 0).await;
        let (background, activities) = background(&provider, &settings);
        background.request(FILMS);
        under_way(&activities, &[1, 2]).await;

        assert!(background.stop(FILMS));
        under_way(&activities, &[]).await;
        assert_eq!(background.shared.lock().running, 0, "their slots are free");
        assert!(!background.stop(FILMS));
    }
}

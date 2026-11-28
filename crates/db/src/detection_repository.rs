//! What intro and credits detection reads and writes: which seasons and films wait for it,
//! the files it reads, and the markers it finds, kept in `item_marker` beside the imported
//! ones, with what it looked at in `marker_detection`.
//!
//! A work's marker without a detection row of its kind came from the reference, or was set by
//! hand when its version is null: either way it is the item's own, and detection leaves it and
//! its item alone.

use std::collections::HashMap;

use klapz_core::detection::{
    DetectionError, DetectionFilter, DetectionJob, DetectionKind, DetectionRepository,
    DetectionTarget, Outcome, TitledChapter, MAX_FAILURES,
};
use klapz_core::ids::{RatingKey, SectionId};
use klapz_core::marker::MarkerKind;
use sea_orm::sea_query::{Alias, Expr, OnConflict, Query, SelectStatement};
use sea_orm::{
    ActiveValue, ColumnTrait, Condition, ConnectionTrait, DatabaseConnection, DbErr, EntityTrait,
    QueryFilter, QueryOrder, QuerySelect, TransactionTrait,
};

use crate::entity::media_analysis::HEADERS;
use crate::entity::{
    item_chapter, item_marker, marker_detection, media, media_analysis, media_part, metadata_item,
};
use crate::marker_store::{kind_name, work_marker};

/// `SQLite` refuses a statement with too many bound values.
const BATCH: usize = 200;

#[derive(Debug, Clone)]
pub struct SqlDetectionRepository {
    connection: DatabaseConnection,
}

impl SqlDetectionRepository {
    #[must_use]
    pub const fn new(connection: DatabaseConnection) -> Self {
        Self { connection }
    }
}

fn storage(error: DbErr) -> DetectionError {
    DetectionError::Storage(Box::new(error))
}

const fn marker_kind(kind: DetectionKind) -> MarkerKind {
    match kind {
        DetectionKind::Intros => MarkerKind::Intro,
        DetectionKind::Credits => MarkerKind::Credits,
    }
}

const fn stored(kind: DetectionKind) -> &'static str {
    kind_name(marker_kind(kind))
}

type ItemColumn = (Alias, metadata_item::Column);

/// Whether the item in `item` awaits `kind`: detection has not looked at it, nor given up on
/// its file, and it holds no marker of that kind of its own.
fn awaits(kind: DetectionKind, item: &ItemColumn) -> Condition {
    let looked_at = Query::select()
        .expr(Expr::val(1))
        .from(marker_detection::Entity)
        .and_where(
            Expr::col((
                marker_detection::Entity,
                marker_detection::Column::MetadataItemId,
            ))
            .eq(Expr::col(item.clone())),
        )
        .and_where(
            Expr::col((marker_detection::Entity, marker_detection::Column::Kind)).eq(stored(kind)),
        )
        .cond_where(
            Condition::any()
                .add(
                    Expr::col((marker_detection::Entity, marker_detection::Column::Version))
                        .is_not_null(),
                )
                .add(
                    Expr::col((marker_detection::Entity, marker_detection::Column::Failures))
                        .gte(MAX_FAILURES),
                ),
        )
        .to_owned();
    let marked = Query::select()
        .expr(Expr::val(1))
        .from(item_marker::Entity)
        .and_where(
            Expr::col((item_marker::Entity, item_marker::Column::ItemId))
                .eq(Expr::col(item.clone())),
        )
        .and_where(Expr::col((item_marker::Entity, item_marker::Column::Kind)).eq(stored(kind)))
        .and_where(Expr::col((item_marker::Entity, item_marker::Column::Owner)).is_null())
        .to_owned();
    Condition::all()
        .add(Expr::exists(looked_at).not())
        .add(Expr::exists(marked).not())
}

/// The parts of `item`'s files whose headers are still to be read, for an `EXISTS`.
fn unread_files(item: &ItemColumn) -> SelectStatement {
    Query::select()
        .expr(Expr::val(1))
        .from(media::Entity)
        .inner_join(
            media_part::Entity,
            Expr::col((media_part::Entity, media_part::Column::MediaId))
                .equals((media::Entity, media::Column::Id)),
        )
        .inner_join(
            media_analysis::Entity,
            Expr::col((media_analysis::Entity, media_analysis::Column::MediaPartId))
                .equals((media_part::Entity, media_part::Column::Id)),
        )
        .and_where(
            Expr::col((media::Entity, media::Column::MetadataItemId)).eq(Expr::col(item.clone())),
        )
        .and_where(Expr::col((media_analysis::Entity, media_analysis::Column::Stage)).eq(HEADERS))
        .to_owned()
}

fn outer() -> ItemColumn {
    (Alias::new("metadata_item"), metadata_item::Column::Id)
}

fn episode() -> ItemColumn {
    (Alias::new("episode"), metadata_item::Column::Id)
}

/// An episode of the season in the outer query that matches `condition`, for an `EXISTS`.
fn episode_where(condition: Condition) -> SelectStatement {
    Query::select()
        .expr(Expr::val(1))
        .from_as(metadata_item::Entity, Alias::new("episode"))
        .and_where(
            Expr::col((Alias::new("episode"), metadata_item::Column::ParentId))
                .eq(Expr::col(outer())),
        )
        .and_where(Expr::col((Alias::new("episode"), metadata_item::Column::Kind)).eq("episode"))
        .cond_where(condition)
        .to_owned()
}

/// What storage holds of some items: their detection rows by item and kind, and their work
/// markers.
#[derive(Debug, Default)]
struct Known {
    rows: HashMap<(i64, &'static str), marker_detection::Model>,
    markers: HashMap<i64, Vec<item_marker::Model>>,
}

impl Known {
    fn row(&self, item: i64, kind: DetectionKind) -> Option<&marker_detection::Model> {
        self.rows.get(&(item, stored(kind)))
    }

    /// Whether the item's markers of a kind are its own: set by hand, or there before
    /// detection looked at it.
    fn keeps_its_own(&self, item: i64, kind: DetectionKind) -> bool {
        let of_kind: Vec<&item_marker::Model> = self
            .markers
            .get(&item)
            .into_iter()
            .flatten()
            .filter(|marker| marker.kind == stored(kind))
            .collect();
        let detected = self
            .row(item, kind)
            .is_some_and(|row| row.version.is_some());
        !of_kind.is_empty() && (!detected || of_kind.iter().any(|marker| marker.version.is_none()))
    }
}

impl SqlDetectionRepository {
    /// Seasons of `sections` holding an episode that awaits `kind`, every episode's headers
    /// read; or films awaiting it, theirs read.
    async fn waiting(
        &self,
        kind: DetectionKind,
        item_kind: &str,
        sections: &[SectionId],
        filter: &DetectionFilter,
        limit: usize,
    ) -> Result<Vec<(i64, i64)>, DbErr> {
        if sections.is_empty() {
            return Ok(Vec::new());
        }
        let mut query = metadata_item::Entity::find()
            .select_only()
            .column(metadata_item::Column::Id)
            .column(metadata_item::Column::LibrarySectionId)
            .filter(metadata_item::Column::Kind.eq(item_kind))
            .filter(
                metadata_item::Column::LibrarySectionId
                    .is_in(sections.iter().map(|section| section.get())),
            );
        if !filter.busy.is_empty() {
            query = query.filter(
                metadata_item::Column::Id.is_not_in(filter.busy.iter().map(|item| item.get())),
            );
        }
        query = if item_kind == "season" {
            let unread = Condition::all().add(Expr::exists(unread_files(&episode())));
            query
                .filter(Expr::exists(episode_where(awaits(kind, &episode()))))
                .filter(Expr::exists(episode_where(unread)).not())
        } else {
            query
                .filter(awaits(kind, &outer()))
                .filter(Expr::exists(unread_files(&outer())).not())
        };
        query
            .order_by_asc(metadata_item::Column::Id)
            .limit(u64::try_from(limit).unwrap_or(u64::MAX))
            .into_tuple()
            .all(&self.connection)
            .await
    }

    async fn known<C: ConnectionTrait>(connection: &C, items: &[i64]) -> Result<Known, DbErr> {
        let mut known = Known::default();
        for chunk in items.chunks(BATCH) {
            for row in marker_detection::Entity::find()
                .filter(marker_detection::Column::MetadataItemId.is_in(chunk.iter().copied()))
                .all(connection)
                .await?
            {
                let kind = [DetectionKind::Intros, DetectionKind::Credits]
                    .into_iter()
                    .map(stored)
                    .find(|name| *name == row.kind);
                if let Some(kind) = kind {
                    known.rows.insert((row.metadata_item_id, kind), row);
                }
            }
            for marker in item_marker::Entity::find()
                .filter(item_marker::Column::ItemId.is_in(chunk.iter().copied()))
                .filter(item_marker::Column::Owner.is_null())
                .all(connection)
                .await?
            {
                known
                    .markers
                    .entry(marker.item_id)
                    .or_default()
                    .push(marker);
            }
        }
        Ok(known)
    }

    /// The films and episodes `item` stands for: itself, a season's episodes, a series'.
    async fn playable_under(&self, item: RatingKey) -> Result<Vec<i64>, DbErr> {
        let Some(row) = metadata_item::Entity::find_by_id(item.get())
            .one(&self.connection)
            .await?
        else {
            return Ok(Vec::new());
        };
        match row.kind.as_str() {
            "movie" | "episode" => Ok(vec![row.id]),
            "season" => self.children(&[row.id]).await,
            "show" => {
                let seasons = self.children(&[row.id]).await?;
                let mut episodes = Vec::new();
                for chunk in seasons.chunks(BATCH) {
                    episodes.extend(self.children(chunk).await?);
                }
                Ok(episodes)
            }
            _ => Ok(Vec::new()),
        }
    }

    async fn children(&self, parents: &[i64]) -> Result<Vec<i64>, DbErr> {
        metadata_item::Entity::find()
            .select_only()
            .column(metadata_item::Column::Id)
            .filter(metadata_item::Column::ParentId.is_in(parents.iter().copied()))
            .order_by_asc(metadata_item::Column::Id)
            .into_tuple()
            .all(&self.connection)
            .await
    }

    /// The target an item is: its first version, read when it is one file of known length.
    async fn target(
        &self,
        item: &metadata_item::Model,
        awaits: Vec<DetectionKind>,
    ) -> Result<DetectionTarget, DbErr> {
        let unread = DetectionTarget {
            item: RatingKey::new(item.id),
            path: None,
            duration_ms: 0,
            chapters: Vec::new(),
            awaits,
        };
        // The first version, as the reference reads it.
        let Some(version) = media::Entity::find()
            .filter(media::Column::MetadataItemId.eq(item.id))
            .order_by_asc(media::Column::Id)
            .one(&self.connection)
            .await?
        else {
            return Ok(unread);
        };
        let parts = media_part::Entity::find()
            .filter(media_part::Column::MediaId.eq(version.id))
            .all(&self.connection)
            .await?;
        // Several files the reference does not read either: *Detection is unsupported with
        // multi-part media items*.
        let [part] = parts.as_slice() else {
            return Ok(unread);
        };
        let duration_ms = part
            .duration_ms
            .or(version.duration_ms)
            .or(item.duration_ms)
            .filter(|duration| *duration > 0);
        let Some(duration_ms) = duration_ms else {
            return Ok(unread);
        };
        Ok(DetectionTarget {
            path: Some(part.path.clone()),
            duration_ms,
            chapters: self.titled_chapters(item.id).await?,
            ..unread
        })
    }

    /// An item's chapters with a title, as the file writes it when it was scanned.
    async fn titled_chapters(&self, item: i64) -> Result<Vec<TitledChapter>, DbErr> {
        Ok(item_chapter::Entity::find()
            .filter(item_chapter::Column::ItemId.eq(item))
            .order_by_asc(item_chapter::Column::Position)
            .all(&self.connection)
            .await?
            .into_iter()
            .filter_map(|chapter| {
                Some(TitledChapter {
                    title: chapter.declared_title.or(chapter.title)?,
                    start_ms: chapter.start_ms,
                    end_ms: chapter.end_ms,
                })
            })
            .collect())
    }
}

#[async_trait::async_trait]
impl DetectionRepository for SqlDetectionRepository {
    async fn pending(
        &self,
        limit: usize,
        filter: &DetectionFilter,
    ) -> Result<Vec<DetectionJob>, DetectionError> {
        let mut jobs: Vec<DetectionJob> = Vec::new();
        let found = [
            (DetectionKind::Intros, "season", &filter.intros),
            (DetectionKind::Credits, "season", &filter.credits),
            (DetectionKind::Credits, "movie", &filter.credits),
        ];
        for (kind, item_kind, sections) in found {
            for (subject, section) in self
                .waiting(kind, item_kind, sections, filter, limit)
                .await
                .map_err(storage)?
            {
                let subject = RatingKey::new(subject);
                match jobs.iter_mut().find(|job| job.subject == subject) {
                    Some(job) => job.kinds.push(kind),
                    None => jobs.push(DetectionJob {
                        section: SectionId::new(section),
                        subject,
                        kinds: vec![kind],
                    }),
                }
            }
        }
        jobs.truncate(limit);
        Ok(jobs)
    }

    async fn targets(&self, job: &DetectionJob) -> Result<Vec<DetectionTarget>, DetectionError> {
        let mut items: Vec<metadata_item::Model> = metadata_item::Entity::find()
            .filter(metadata_item::Column::ParentId.eq(job.subject.get()))
            .filter(metadata_item::Column::Kind.eq("episode"))
            .order_by_asc(metadata_item::Column::Position)
            .order_by_asc(metadata_item::Column::Id)
            .all(&self.connection)
            .await
            .map_err(storage)?;
        if items.is_empty() {
            items.extend(
                metadata_item::Entity::find_by_id(job.subject.get())
                    .filter(metadata_item::Column::Kind.eq("movie"))
                    .one(&self.connection)
                    .await
                    .map_err(storage)?,
            );
        }
        let ids: Vec<i64> = items.iter().map(|item| item.id).collect();
        let known = Self::known(&self.connection, &ids).await.map_err(storage)?;
        let mut targets = Vec::with_capacity(items.len());
        for item in &items {
            let awaits = job
                .kinds
                .iter()
                .copied()
                .filter(|kind| {
                    let given_up = known
                        .row(item.id, *kind)
                        .is_some_and(|row| row.version.is_none() && row.failures >= MAX_FAILURES);
                    !given_up && !known.keeps_its_own(item.id, *kind)
                })
                .collect();
            targets.push(self.target(item, awaits).await.map_err(storage)?);
        }
        Ok(targets)
    }

    async fn store(&self, outcomes: &[Outcome], now: i64) -> Result<(), DetectionError> {
        let items: Vec<i64> = outcomes
            .iter()
            .map(|outcome| match outcome {
                Outcome::Found { item, .. } | Outcome::Failed { item, .. } => item.get(),
            })
            .collect();
        // Read again, now: an editor may have set a marker since the job started. Before the
        // transaction rather than in it, which then only writes: `SQLite` refuses to let a
        // transaction that read write once a scan's write has overtaken it.
        let known = Self::known(&self.connection, &items)
            .await
            .map_err(storage)?;
        let transaction = self.connection.begin().await.map_err(storage)?;
        for outcome in outcomes {
            match outcome {
                Outcome::Found { item, kind, spans } => {
                    let item = item.get();
                    if known.keeps_its_own(item, *kind) {
                        continue;
                    }
                    item_marker::Entity::delete_many()
                        .filter(item_marker::Column::ItemId.eq(item))
                        .filter(item_marker::Column::Kind.eq(stored(*kind)))
                        .filter(item_marker::Column::Owner.is_null())
                        .exec(&transaction)
                        .await
                        .map_err(storage)?;
                    for span in spans {
                        item_marker::Entity::insert(work_marker(
                            item,
                            marker_kind(*kind),
                            span.start_ms,
                            span.end_ms,
                            span.is_final,
                            Some(kind.version()),
                        ))
                        .exec(&transaction)
                        .await
                        .map_err(storage)?;
                    }
                    record(
                        &transaction,
                        item,
                        *kind,
                        Some(kind.version()),
                        0,
                        Some(now),
                    )
                    .await
                    .map_err(storage)?;
                }
                Outcome::Failed { item, kind } => {
                    let item = item.get();
                    let row = known.row(item, *kind);
                    let (version, detected_at) =
                        row.map_or((None, None), |row| (row.version, row.detected_at));
                    let failures = row.map_or(0, |row| row.failures) + 1;
                    record(&transaction, item, *kind, version, failures, detected_at)
                        .await
                        .map_err(storage)?;
                }
            }
        }
        transaction.commit().await.map_err(storage)
    }

    async fn request(
        &self,
        item: RatingKey,
        kinds: &[DetectionKind],
        force: bool,
    ) -> Result<bool, DetectionError> {
        let items = self.playable_under(item).await.map_err(storage)?;
        if items.is_empty() {
            return Ok(false);
        }
        let names: Vec<&str> = kinds.iter().map(|kind| stored(*kind)).collect();
        let transaction = self.connection.begin().await.map_err(storage)?;
        for chunk in items.chunks(BATCH) {
            let mut rows = marker_detection::Entity::delete_many()
                .filter(marker_detection::Column::MetadataItemId.is_in(chunk.iter().copied()))
                .filter(marker_detection::Column::Kind.is_in(names.iter().copied()));
            if !force {
                rows = rows.filter(marker_detection::Column::Version.is_null());
            }
            rows.exec(&transaction).await.map_err(storage)?;
            if force {
                // What detection or the reference found; a marker set by hand has no version.
                item_marker::Entity::delete_many()
                    .filter(item_marker::Column::ItemId.is_in(chunk.iter().copied()))
                    .filter(item_marker::Column::Kind.is_in(names.iter().copied()))
                    .filter(item_marker::Column::Owner.is_null())
                    .filter(item_marker::Column::Version.is_not_null())
                    .exec(&transaction)
                    .await
                    .map_err(storage)?;
            }
        }
        transaction.commit().await.map_err(storage)?;
        Ok(true)
    }
}

async fn record<C: ConnectionTrait>(
    connection: &C,
    item: i64,
    kind: DetectionKind,
    version: Option<i32>,
    failures: i32,
    detected_at: Option<i64>,
) -> Result<(), DbErr> {
    marker_detection::Entity::insert(marker_detection::ActiveModel {
        metadata_item_id: ActiveValue::Set(item),
        kind: ActiveValue::Set(stored(kind).to_owned()),
        version: ActiveValue::Set(version),
        failures: ActiveValue::Set(failures),
        detected_at: ActiveValue::Set(detected_at),
    })
    .on_conflict(
        OnConflict::columns([
            marker_detection::Column::MetadataItemId,
            marker_detection::Column::Kind,
        ])
        .update_columns([
            marker_detection::Column::Version,
            marker_detection::Column::Failures,
            marker_detection::Column::DetectedAt,
        ])
        .to_owned(),
    )
    .exec(connection)
    .await
    .map(drop)
}

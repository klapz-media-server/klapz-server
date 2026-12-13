//! Chapters in storage: the `item_chapter` table, each chapter's titles by language in
//! `item_chapter_title`, and an item's `chapter_source`.
//!
//! Its own module because the repository reads the table and both the importer and the scan
//! write it.

use std::collections::HashMap;

use klapz_core::chapter::{Chapter, ChapterSource, ChapterTitle, StatedChapter};
use klapz_core::language::LanguageTag;
use klapz_core::{ChapterId, MediaId, RatingKey};
use sea_orm::sea_query::Expr;
use sea_orm::{
    ActiveValue, ColumnTrait, ConnectionTrait, DbErr, EntityTrait, QueryFilter, QueryOrder,
};

use crate::entity::{item_chapter, item_chapter_title, metadata_item};

/// Items per query, far inside every engine's parameter limit.
const ITEMS_PER_QUERY: usize = 500;

/// The chapters of these items, each item's in order.
pub async fn chapters<C: ConnectionTrait>(
    connection: &C,
    items: &[RatingKey],
) -> Result<Vec<Chapter>, DbErr> {
    let mut chapters = Vec::new();
    for chunk in items.chunks(ITEMS_PER_QUERY) {
        let ids = || chunk.iter().map(|item| item.get());
        let rows = item_chapter::Entity::find()
            .filter(item_chapter::Column::ItemId.is_in(ids()))
            .order_by_asc(item_chapter::Column::ItemId)
            .order_by_asc(item_chapter::Column::Position)
            .all(connection)
            .await?;
        let mut titles = titles_by_chapter(
            item_chapter_title::Entity::find()
                .filter(item_chapter_title::Column::ItemId.is_in(ids()))
                .order_by_asc(item_chapter_title::Column::Language)
                .all(connection)
                .await?,
        );
        chapters.extend(rows.into_iter().filter_map(|row| {
            let titles = titles
                .remove(&(row.item_id, row.position))
                .unwrap_or_default();
            to_domain(row, titles)
        }));
    }
    Ok(chapters)
}

/// Titles grouped by the chapter they name, each chapter's in the order read. Only the scan
/// writes them, in canonical tags: a row whose tag does not read is left out.
fn titles_by_chapter(
    rows: Vec<item_chapter_title::Model>,
) -> HashMap<(i64, i32), Vec<ChapterTitle>> {
    let mut titles: HashMap<(i64, i32), Vec<ChapterTitle>> = HashMap::new();
    for row in rows {
        let Some(language) = LanguageTag::parse(&row.language) else {
            continue;
        };
        titles
            .entry((row.item_id, row.position))
            .or_default()
            .push(ChapterTitle {
                language,
                title: row.title,
            });
    }
    titles
}

pub async fn chapter<C: ConnectionTrait>(
    connection: &C,
    id: ChapterId,
) -> Result<Option<Chapter>, DbErr> {
    let Some(row) = item_chapter::Entity::find_by_id(id.get())
        .one(connection)
        .await?
    else {
        return Ok(None);
    };
    let titles = item_chapter_title::Entity::find()
        .filter(item_chapter_title::Column::ItemId.eq(row.item_id))
        .filter(item_chapter_title::Column::Position.eq(row.position))
        .order_by_asc(item_chapter_title::Column::Language)
        .all(connection)
        .await?;
    let titles = titles_by_chapter(titles)
        .remove(&(row.item_id, row.position))
        .unwrap_or_default();
    Ok(to_domain(row, titles))
}

fn to_domain(row: item_chapter::Model, titles: Vec<ChapterTitle>) -> Option<Chapter> {
    Some(Chapter {
        id: ChapterId::new(row.id),
        item: RatingKey::new(row.item_id),
        index: u32::try_from(row.position).ok()?,
        start_ms: row.start_ms,
        end_ms: row.end_ms,
        title: row.title,
        titles,
        image_version: row.image_media_id.map(MediaId::new),
        stated: StatedChapter {
            title: row.declared_title,
            start_us: row.declared_start_us,
        },
    })
}

/// A chapter as written, its id left to the engine.
pub fn row(
    item: i64,
    position: i32,
    start_ms: i64,
    end_ms: i64,
    title: Option<String>,
    image_media_id: Option<i64>,
) -> item_chapter::ActiveModel {
    item_chapter::ActiveModel {
        id: ActiveValue::NotSet,
        item_id: ActiveValue::Set(item),
        position: ActiveValue::Set(position),
        start_ms: ActiveValue::Set(start_ms),
        end_ms: ActiveValue::Set(end_ms),
        title: ActiveValue::Set(title),
        image_media_id: ActiveValue::Set(image_media_id),
        declared_title: ActiveValue::Set(None),
        declared_start_us: ActiveValue::Set(None),
    }
}

/// A chapter's title in one language, the chapter named by its item and position.
pub fn title_row(
    item: i64,
    position: i32,
    language: LanguageTag,
    title: String,
) -> item_chapter_title::ActiveModel {
    item_chapter_title::ActiveModel {
        item_id: ActiveValue::Set(item),
        position: ActiveValue::Set(position),
        language: ActiveValue::Set(language.to_string()),
        title: ActiveValue::Set(title),
    }
}

/// Replaces an item's chapters and their titles, and says where they came from: nowhere when
/// there are none.
pub async fn replace<C: ConnectionTrait>(
    connection: &C,
    item: i64,
    source: ChapterSource,
    chapters: Vec<item_chapter::ActiveModel>,
    titles: Vec<item_chapter_title::ActiveModel>,
) -> Result<(), DbErr> {
    item_chapter_title::Entity::delete_many()
        .filter(item_chapter_title::Column::ItemId.eq(item))
        .exec(connection)
        .await?;
    item_chapter::Entity::delete_many()
        .filter(item_chapter::Column::ItemId.eq(item))
        .exec(connection)
        .await?;
    let source = (!chapters.is_empty()).then(|| source.as_str());
    metadata_item::Entity::update_many()
        .col_expr(metadata_item::Column::ChapterSource, Expr::value(source))
        .filter(metadata_item::Column::Id.eq(item))
        .exec(connection)
        .await?;
    if !chapters.is_empty() {
        item_chapter::Entity::insert_many(chapters)
            .exec(connection)
            .await?;
    }
    if !titles.is_empty() {
        item_chapter_title::Entity::insert_many(titles)
            .exec(connection)
            .await?;
    }
    Ok(())
}

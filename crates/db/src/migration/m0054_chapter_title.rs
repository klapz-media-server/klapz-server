//! A chapter's title in each language its file names it, beside the one title the reference
//! keeps (`item_chapter.title`, which stays its reading). A Matroska chapter carries a display
//! per language, and ffmpeg-plex prints each as `title-{language}`.
//!
//! Keyed by the chapter's item and position, as `item_chapter` identifies a chapter, so that
//! replacing an item's chapters replaces their titles by the same key. Imported chapters have
//! none: the reference keeps no language. A file scanned before has none until it is read
//! again.

use sea_orm_migration::prelude::*;
use sea_orm_migration::schema::{big_integer, integer, string, text};

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .create_table(
                Table::create()
                    .table(ItemChapterTitle::Table)
                    .if_not_exists()
                    .col(big_integer(ItemChapterTitle::ItemId))
                    .col(integer(ItemChapterTitle::Position))
                    .col(string(ItemChapterTitle::Language))
                    .col(text(ItemChapterTitle::Title))
                    .primary_key(
                        Index::create()
                            .col(ItemChapterTitle::ItemId)
                            .col(ItemChapterTitle::Position)
                            .col(ItemChapterTitle::Language),
                    )
                    .foreign_key(
                        ForeignKey::create()
                            .from(ItemChapterTitle::Table, ItemChapterTitle::ItemId)
                            .to(MetadataItem::Table, MetadataItem::Id)
                            .on_delete(ForeignKeyAction::Cascade),
                    )
                    .to_owned(),
            )
            .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .drop_table(Table::drop().table(ItemChapterTitle::Table).to_owned())
            .await
    }
}

#[derive(DeriveIden)]
enum ItemChapterTitle {
    Table,
    ItemId,
    Position,
    Language,
    Title,
}

#[derive(DeriveIden)]
enum MetadataItem {
    Table,
    Id,
}

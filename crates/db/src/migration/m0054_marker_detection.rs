//! What intro and credits detection has looked at.
//!
//! A row per item and kind (`intro`, `credits`): the version of the detection that looked at
//! it, null while it has only failed, and how many times its file could not be read. A row
//! with a version is detection's, markers found or not; what it found is in `item_marker`,
//! the reference's `pv:intros` and `pv:credits` on a part. A row goes with its item.

use sea_orm_migration::prelude::*;
use sea_orm_migration::schema::{big_integer, big_integer_null, integer, integer_null, string_len};

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .create_table(
                Table::create()
                    .table(MarkerDetection::Table)
                    .if_not_exists()
                    .col(big_integer(MarkerDetection::MetadataItemId))
                    .col(string_len(MarkerDetection::Kind, 16))
                    .col(integer_null(MarkerDetection::Version))
                    .col(integer(MarkerDetection::Failures).default(0))
                    .col(big_integer_null(MarkerDetection::DetectedAt))
                    .primary_key(
                        Index::create()
                            .col(MarkerDetection::MetadataItemId)
                            .col(MarkerDetection::Kind),
                    )
                    .foreign_key(
                        ForeignKey::create()
                            .from(MarkerDetection::Table, MarkerDetection::MetadataItemId)
                            .to(MetadataItem::Table, MetadataItem::Id)
                            .on_delete(ForeignKeyAction::Cascade),
                    )
                    .to_owned(),
            )
            .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .drop_table(Table::drop().table(MarkerDetection::Table).to_owned())
            .await
    }
}

#[derive(DeriveIden)]
enum MarkerDetection {
    Table,
    MetadataItemId,
    Kind,
    Version,
    Failures,
    DetectedAt,
}

#[derive(DeriveIden)]
enum MetadataItem {
    Table,
    Id,
}

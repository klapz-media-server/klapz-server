//! The values chosen for each library's settings.
//!
//! As `server_setting`, a row per setting chosen, named by its dotted key, a library's declared
//! in `core::settings::LIBRARY_DEFINITIONS`; a setting at its default has no row. A row goes
//! with its library.

use sea_orm_migration::prelude::*;
use sea_orm_migration::schema::{big_integer, big_integer_null, string};

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .create_table(
                Table::create()
                    .table(LibrarySetting::Table)
                    .if_not_exists()
                    .col(big_integer(LibrarySetting::LibrarySectionId))
                    .col(string(LibrarySetting::Name))
                    .col(string(LibrarySetting::Value))
                    .col(big_integer(LibrarySetting::UpdatedAt))
                    .col(big_integer_null(LibrarySetting::UpdatedBy))
                    .primary_key(
                        Index::create()
                            .col(LibrarySetting::LibrarySectionId)
                            .col(LibrarySetting::Name),
                    )
                    .foreign_key(
                        ForeignKey::create()
                            .from(LibrarySetting::Table, LibrarySetting::LibrarySectionId)
                            .to(LibrarySection::Table, LibrarySection::Id)
                            .on_delete(ForeignKeyAction::Cascade),
                    )
                    .to_owned(),
            )
            .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .drop_table(Table::drop().table(LibrarySetting::Table).to_owned())
            .await
    }
}

#[derive(DeriveIden)]
enum LibrarySetting {
    Table,
    LibrarySectionId,
    Name,
    Value,
    UpdatedAt,
    UpdatedBy,
}

#[derive(DeriveIden)]
enum LibrarySection {
    Table,
    Id,
}

//! A device can be an OAuth grant: an MCP client a user approved, whose token is a refresh
//! token.
//!
//! The grant is bound to the client it was issued to (`client_digest`, the digest of its
//! `client_id`), and keeps the digest of the refresh token it last replaced, so that a token
//! presented twice is recognized and the grant forgotten. A Jellyfin device leaves both empty.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

const PREVIOUS_TOKEN_INDEX: &str = "idx_extension_device_previous_token";

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        // SQLite adds one column per statement.
        for column in [
            ExtensionDevice::ClientDigest,
            ExtensionDevice::PreviousTokenDigest,
        ] {
            manager
                .alter_table(
                    Table::alter()
                        .table(ExtensionDevice::Table)
                        .add_column(ColumnDef::new(column).string().null())
                        .to_owned(),
                )
                .await?;
        }
        manager
            .create_index(
                Index::create()
                    .if_not_exists()
                    .name(PREVIOUS_TOKEN_INDEX)
                    .table(ExtensionDevice::Table)
                    .col(ExtensionDevice::Extension)
                    .col(ExtensionDevice::PreviousTokenDigest)
                    .to_owned(),
            )
            .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .drop_index(
                Index::drop()
                    .name(PREVIOUS_TOKEN_INDEX)
                    .table(ExtensionDevice::Table)
                    .to_owned(),
            )
            .await?;
        for column in [
            ExtensionDevice::PreviousTokenDigest,
            ExtensionDevice::ClientDigest,
        ] {
            manager
                .alter_table(
                    Table::alter()
                        .table(ExtensionDevice::Table)
                        .drop_column(column)
                        .to_owned(),
                )
                .await?;
        }
        Ok(())
    }
}

#[derive(DeriveIden)]
enum ExtensionDevice {
    Table,
    Extension,
    ClientDigest,
    PreviousTokenDigest,
}

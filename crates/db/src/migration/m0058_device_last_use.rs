//! A device keeps the last time its token opened something, so that its user sees which of its
//! clients and MCP tokens have gone unused. Null until the first use; written at most once a
//! minute.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .alter_table(
                Table::alter()
                    .table(ExtensionDevice::Table)
                    .add_column(
                        ColumnDef::new(ExtensionDevice::LastUsedAt)
                            .big_integer()
                            .null(),
                    )
                    .to_owned(),
            )
            .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .alter_table(
                Table::alter()
                    .table(ExtensionDevice::Table)
                    .drop_column(ExtensionDevice::LastUsedAt)
                    .to_owned(),
            )
            .await
    }
}

#[derive(DeriveIden)]
enum ExtensionDevice {
    Table,
    LastUsedAt,
}

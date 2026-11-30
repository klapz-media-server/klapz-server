//! A setting's value is text of any length: an API key sealed for storage passes 255
//! characters, where `MySQL` and `PostgreSQL` would cut a `varchar(255)`. `SQLite` holds any length
//! in its column already and cannot alter one, so it is left as it is.

use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::DatabaseBackend;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        if manager.get_database_backend() == DatabaseBackend::Sqlite {
            return Ok(());
        }
        manager
            .alter_table(
                Table::alter()
                    .table(ServerSetting::Table)
                    .modify_column(ColumnDef::new(ServerSetting::Value).text().not_null())
                    .to_owned(),
            )
            .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        if manager.get_database_backend() == DatabaseBackend::Sqlite {
            return Ok(());
        }
        manager
            .alter_table(
                Table::alter()
                    .table(ServerSetting::Table)
                    .modify_column(ColumnDef::new(ServerSetting::Value).string().not_null())
                    .to_owned(),
            )
            .await
    }
}

#[derive(DeriveIden)]
enum ServerSetting {
    Table,
    Value,
}

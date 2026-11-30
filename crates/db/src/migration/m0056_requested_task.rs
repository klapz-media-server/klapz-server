//! A task someone asked for: taken before the rest of its kind, and whether or not the setting
//! that turns its kind on is on for its library. What a scan queues is not asked for.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .alter_table(
                Table::alter()
                    .table(MediaTask::Table)
                    .add_column(
                        ColumnDef::new(MediaTask::Requested)
                            .boolean()
                            .not_null()
                            .default(false),
                    )
                    .to_owned(),
            )
            .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .alter_table(
                Table::alter()
                    .table(MediaTask::Table)
                    .drop_column(MediaTask::Requested)
                    .to_owned(),
            )
            .await
    }
}

#[derive(DeriveIden)]
enum MediaTask {
    Table,
    Requested,
}

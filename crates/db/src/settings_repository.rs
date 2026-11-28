//! Storage adapter for settings: the server's in `server_setting`, each library's in
//! `library_setting`.

use klapz_core::settings::{
    SettingChange, SettingScope, SettingsError, SettingsRepository, StoredSetting,
};
use klapz_core::UserId;
use sea_orm::sea_query::OnConflict;
use sea_orm::{
    ActiveValue, ColumnTrait, DatabaseConnection, DatabaseTransaction, EntityTrait, QueryFilter,
    TransactionTrait,
};

use crate::entity::{library_setting, server_setting};

#[derive(Debug, Clone)]
pub struct SqlSettingsRepository {
    connection: DatabaseConnection,
}

impl SqlSettingsRepository {
    pub const fn new(connection: DatabaseConnection) -> Self {
        Self { connection }
    }
}

#[async_trait::async_trait]
impl SettingsRepository for SqlSettingsRepository {
    async fn stored(
        &self,
        scope: SettingScope,
        keys: &[&str],
    ) -> Result<Vec<StoredSetting>, SettingsError> {
        if keys.is_empty() {
            return Ok(Vec::new());
        }
        let keys = keys.iter().copied();
        let rows = match scope {
            SettingScope::Server => server_setting::Entity::find()
                .filter(server_setting::Column::Name.is_in(keys))
                .all(&self.connection)
                .await
                .map_err(storage)?
                .into_iter()
                .map(|row| (row.name, row.value, row.updated_at, row.updated_by))
                .collect::<Vec<_>>(),
            SettingScope::Library(section) => library_setting::Entity::find()
                .filter(library_setting::Column::LibrarySectionId.eq(section.get()))
                .filter(library_setting::Column::Name.is_in(keys))
                .all(&self.connection)
                .await
                .map_err(storage)?
                .into_iter()
                .map(|row| (row.name, row.value, row.updated_at, row.updated_by))
                .collect(),
        };
        Ok(rows
            .into_iter()
            .map(|(key, value, updated_at, updated_by)| StoredSetting {
                key,
                value,
                updated_at,
                updated_by: updated_by.map(UserId::new),
            })
            .collect())
    }

    async fn apply(
        &self,
        scope: SettingScope,
        changes: &[SettingChange],
        by: UserId,
        at: i64,
    ) -> Result<(), SettingsError> {
        let transaction = self.connection.begin().await.map_err(storage)?;
        for change in changes {
            match (scope, change) {
                (SettingScope::Server, SettingChange::Set { key, value }) => {
                    set_server(&transaction, key, value, by, at).await?;
                }
                (SettingScope::Server, SettingChange::Reset { key }) => {
                    server_setting::Entity::delete_by_id((*key).to_owned())
                        .exec(&transaction)
                        .await
                        .map_err(storage)?;
                }
                (SettingScope::Library(section), SettingChange::Set { key, value }) => {
                    library_setting::Entity::insert(library_setting::ActiveModel {
                        library_section_id: ActiveValue::Set(section.get()),
                        name: ActiveValue::Set((*key).to_owned()),
                        value: ActiveValue::Set(value.clone()),
                        updated_at: ActiveValue::Set(at),
                        updated_by: ActiveValue::Set(Some(by.get())),
                    })
                    .on_conflict(
                        OnConflict::columns([
                            library_setting::Column::LibrarySectionId,
                            library_setting::Column::Name,
                        ])
                        .update_columns([
                            library_setting::Column::Value,
                            library_setting::Column::UpdatedAt,
                            library_setting::Column::UpdatedBy,
                        ])
                        .to_owned(),
                    )
                    .exec(&transaction)
                    .await
                    .map_err(storage)?;
                }
                (SettingScope::Library(section), SettingChange::Reset { key }) => {
                    library_setting::Entity::delete_by_id((section.get(), (*key).to_owned()))
                        .exec(&transaction)
                        .await
                        .map_err(storage)?;
                }
            }
        }
        transaction.commit().await.map_err(storage)
    }
}

async fn set_server(
    transaction: &DatabaseTransaction,
    key: &str,
    value: &str,
    by: UserId,
    at: i64,
) -> Result<(), SettingsError> {
    server_setting::Entity::insert(server_setting::ActiveModel {
        name: ActiveValue::Set(key.to_owned()),
        value: ActiveValue::Set(value.to_owned()),
        updated_at: ActiveValue::Set(at),
        updated_by: ActiveValue::Set(Some(by.get())),
    })
    .on_conflict(
        OnConflict::column(server_setting::Column::Name)
            .update_columns([
                server_setting::Column::Value,
                server_setting::Column::UpdatedAt,
                server_setting::Column::UpdatedBy,
            ])
            .to_owned(),
    )
    .exec(transaction)
    .await
    .map_err(storage)
    .map(drop)
}

fn storage(error: sea_orm::DbErr) -> SettingsError {
    SettingsError::Storage(Box::new(error))
}

#[cfg(test)]
mod tests {
    // A panicking test is a failing test, which is the intended reporting mechanism.
    #![allow(clippy::unwrap_used)]

    use klapz_core::ids::SectionId;
    use klapz_core::settings::{
        update_settings, value_of, SettingUpdate, H264_PRESET, LIBRARY_DETECTS_INTROS,
    };
    use sea_orm::ConnectionTrait;

    use super::*;

    const SERVER: SettingScope = SettingScope::Server;

    async fn repository() -> SqlSettingsRepository {
        SqlSettingsRepository::new(crate::connect("sqlite::memory:").await.unwrap())
    }

    fn update(key: &str, value: Option<&str>) -> SettingUpdate {
        SettingUpdate {
            key: key.to_owned(),
            value: value.map(str::to_owned),
        }
    }

    #[tokio::test]
    async fn a_value_is_kept_replaced_and_forgotten() {
        let repository = repository().await;
        let (first, second) = (UserId::new(1), UserId::new(2));
        let preset = |value| update(H264_PRESET.key, value);
        assert_eq!(
            value_of(&repository, SERVER, &H264_PRESET).await.unwrap(),
            "veryfast"
        );

        update_settings(&repository, SERVER, &[preset(Some("slow"))], first, 10)
            .await
            .unwrap()
            .unwrap();
        update_settings(&repository, SERVER, &[preset(Some("medium"))], second, 20)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            repository.stored(SERVER, &[H264_PRESET.key]).await.unwrap(),
            [StoredSetting {
                key: H264_PRESET.key.to_owned(),
                value: "medium".to_owned(),
                updated_at: 20,
                updated_by: Some(second),
            }]
        );

        update_settings(&repository, SERVER, &[preset(None)], first, 30)
            .await
            .unwrap()
            .unwrap();
        assert!(repository
            .stored(SERVER, &[H264_PRESET.key])
            .await
            .unwrap()
            .is_empty());
        assert_eq!(
            value_of(&repository, SERVER, &H264_PRESET).await.unwrap(),
            "veryfast"
        );
    }

    #[tokio::test]
    async fn each_library_keeps_its_own_values_and_they_go_with_it() {
        let repository = repository().await;
        for id in [1, 2] {
            repository
                .connection
                .execute_unprepared(&format!(
                    "INSERT INTO library_section (id, kind, title, language, uuid, created_at, \
                     updated_at, content_changed_at, hidden) \
                     VALUES ({id}, 'show', 'Series', 'en', 'u{id}', 0, 0, 0, false)"
                ))
                .await
                .unwrap();
        }
        let (first, second) = (
            SettingScope::Library(SectionId::new(1)),
            SettingScope::Library(SectionId::new(2)),
        );
        let off = [update(LIBRARY_DETECTS_INTROS.key, Some("false"))];
        update_settings(&repository, first, &off, UserId::new(1), 10)
            .await
            .unwrap()
            .unwrap();
        let value = |scope| value_of(&repository, scope, &LIBRARY_DETECTS_INTROS);
        assert_eq!(value(first).await.unwrap(), "false");
        assert_eq!(value(second).await.unwrap(), "true");
        assert!(repository
            .stored(SERVER, &[LIBRARY_DETECTS_INTROS.key])
            .await
            .unwrap()
            .is_empty());

        repository
            .connection
            .execute_unprepared("DELETE FROM library_section WHERE id = 1")
            .await
            .unwrap();
        assert_eq!(value(first).await.unwrap(), "true");
    }
}

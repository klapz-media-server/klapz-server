use sea_orm::entity::prelude::*;

/// A client a user signed in from through an extension, with its own token.
#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "extension_device")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: i64,
    pub user_id: i64,
    pub extension: String,
    pub device_id: String,
    pub device_name: String,
    pub client: String,
    pub client_version: String,
    pub token_digest: String,
    /// For an OAuth grant, the digest of the client's `client_id`.
    pub client_digest: Option<String>,
    /// For an OAuth grant, the digest of the refresh token the current one replaced.
    pub previous_token_digest: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
    /// The last time the device's token opened something, to the minute.
    pub last_used_at: Option<i64>,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}

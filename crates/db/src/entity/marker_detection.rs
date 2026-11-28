use sea_orm::entity::prelude::*;

/// What intro or credits detection learnt of one item.
#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "marker_detection")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub metadata_item_id: i64,
    /// `intro` or `credits`, as markers name them.
    #[sea_orm(primary_key, auto_increment = false)]
    pub kind: String,
    /// The detection that looked at it; null while its file only failed.
    pub version: Option<i32>,
    pub failures: i32,
    pub detected_at: Option<i64>,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}

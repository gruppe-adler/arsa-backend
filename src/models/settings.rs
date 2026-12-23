use sea_orm::entity::prelude::*;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

/// Singleton row id — there is only ever one set of host settings.
pub const SETTINGS_ID: i32 = 1;

/// How long a deleted server is kept when nobody changed it
pub const DEFAULT_ARCHIVE_RETENTION_DAYS: u32 = 30;

fn default_archive_retention_days() -> u32 {
    DEFAULT_ARCHIVE_RETENTION_DAYS
}

/// Host-wide settings, changed by admins in ARS Service.
#[sea_orm::model]
#[derive(Debug, Clone, PartialEq, Eq, DeriveEntityModel, ToSchema, Deserialize, Serialize)]
#[sea_orm(table_name = "settings")]
#[serde(rename_all = "camelCase")]
#[schema(as = Settings)]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    #[serde(skip)]
    #[schema(ignore)]
    pub id: i32,
    /// When on, servers must use the ports of a port group; custom ports are rejected.
    #[serde(default)]
    pub port_groups_only: bool,
    /// Days a deleted server is kept in the archive before it's removed for good. 0 keeps it until
    /// someone removes it.
    #[sea_orm(default_value = 30)]
    #[serde(default = "default_archive_retention_days")]
    pub archive_retention_days: u32,
}

impl Default for Model {
    fn default() -> Self {
        Model {
            id: SETTINGS_ID,
            port_groups_only: false,
            archive_retention_days: DEFAULT_ARCHIVE_RETENTION_DAYS,
        }
    }
}

impl ActiveModelBehavior for ActiveModel {}

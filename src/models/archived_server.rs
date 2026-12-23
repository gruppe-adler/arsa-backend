//! A deleted server, kept so it can be restored until the retention runs out.
//!
//! Its files stay where they were, under `servers/<uuid>`, without the downloaded addons.
//! Its bans stay in the ban table. Only the server row moves here.

use chrono::Utc;
use sea_orm::entity::prelude::*;

#[sea_orm::model]
#[derive(Debug, Clone, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "archived_server")]
pub struct Model {
    /// The server's own uuid, which its files and bans are kept under
    #[sea_orm(primary_key, auto_increment = false)]
    pub uuid: Uuid,

    pub name: String,

    pub archived_at: chrono::DateTime<Utc>,

    /// The user who deleted the server
    pub archived_by: Option<String>,

    /// The server as the API gives it. Restoring reads it back like an imported server,
    /// so it outlives changes to how servers are stored.
    pub server: Json,
}

impl ActiveModelBehavior for ActiveModel {}

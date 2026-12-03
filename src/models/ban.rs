//! ARSA's own record of a ban it made.
//!
//! Reforger's `#ban list` only gives identity id and name, and keeps the reason and duration
//! nowhere ARSA can read them. So ARSA writes down what it sends with `#ban create` and adds
//! it to the list's entries.

use chrono::Utc;
use sea_orm::entity::prelude::*;

#[sea_orm::model]
#[derive(Debug, Clone, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "ban")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub id: Uuid,

    /// The server the ban was made on
    pub server_id: Uuid,

    pub identity_id: String,

    /// The player's name when they were banned
    pub name: String,

    pub reason: Option<String>,

    /// 0 for good
    pub duration_secs: i64,

    pub banned_at: chrono::DateTime<Utc>,

    /// The user who made the ban
    pub banned_by: Option<String>,

    /// When the ban was lifted, replaced by a new one, expired or went missing from the list
    pub removed_at: Option<chrono::DateTime<Utc>>,

    /// The user who lifted or replaced the ban. Empty when it expired or was lifted outside ARSA.
    pub removed_by: Option<String>,
}

impl Model {
    /// When the ban ends, or nothing for a permanent one
    pub fn expires_at(&self) -> Option<chrono::DateTime<Utc>> {
        if self.duration_secs <= 0 {
            return None;
        }
        self.banned_at
            .checked_add_signed(chrono::TimeDelta::try_seconds(self.duration_secs)?)
    }
}

impl ActiveModelBehavior for ActiveModel {}

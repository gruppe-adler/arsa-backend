use sea_orm::entity::prelude::*;
use serde::{Deserialize, Deserializer, Serialize};
use utoipa::ToSchema;

use crate::endpoints::server::Branch;

pub fn deserialize_uuid<'de, D>(deserializer: D) -> Result<Uuid, D::Error>
where
    D: Deserializer<'de>,
{
    let s = String::deserialize(deserializer)?;
    if s.is_empty() {
        Ok(Uuid::new_v4())
    } else {
        Uuid::parse_str(&s).map_err(serde::de::Error::custom)
    }
}

#[sea_orm::model]
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, DeriveEntityModel, ToSchema)]
#[sea_orm(table_name = "server")]
#[serde(rename_all = "camelCase")]
#[schema(as = Server)]
pub struct Model {
    #[sea_orm(primary_key)]
    #[serde(default = "Uuid::new_v4", deserialize_with = "deserialize_uuid")]
    pub uuid: Uuid,
    pub name: String,
    pub is_running: bool,

    #[schema(default = "Branch::Stable")]
    pub branch: Branch,

    pub player_count: u32,

    pub config: ServerConfig,

    #[serde(flatten)]
    pub startup_parameters_wrapper: StartupParameterWrapper,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, FromJsonQueryResult, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct StartupParameterWrapper {
    pub startup_parameters: Vec<StartupParameter>,
}

impl ActiveModelBehavior for ActiveModel {}

#[derive(Debug, Serialize, Deserialize, Clone, FromJsonQueryResult, PartialEq, Eq, ToSchema)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum Platform {
    #[serde(rename = "PLATFORM_PC")]
    Pc,
    #[serde(rename = "PLATFORM_XBL")]
    Xbl,
    #[serde(rename = "PLATFORM_PSN")]
    Psn,
}

#[derive(Debug, Serialize, Deserialize, Clone, FromJsonQueryResult, PartialEq, Eq, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct Mod {
    pub mod_id: String,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub required: Option<bool>,
}

#[derive(Debug, Serialize, Deserialize, Clone, FromJsonQueryResult, PartialEq, Eq, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct PlayerIdentityId {
    pub name: String,
    pub identity_id: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, FromJsonQueryResult, PartialEq, Eq, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct StartupParameter {
    pub parameter: String,
    pub tooltip: String,
    pub enabled: bool,
    #[serde(rename = "type")]
    pub param_type: String, // "number" | "string" | "select"
    pub value: Option<serde_json::Value>, // Can be number, string, or null
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value_list: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min_val: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_val: Option<i32>,
}

#[derive(Debug, Serialize, Deserialize, Clone, FromJsonQueryResult, PartialEq, Eq, ToSchema)]
#[schema(example = "Available")]
pub enum ArsStatus {
    Unknown = 0,
    Available = 1,
    Recreating = 2,
    RecreatingFailure = 3,
    Unavailable = 4,
}

#[derive(Debug, Serialize, Deserialize, Clone, FromJsonQueryResult, PartialEq, Eq, ToSchema)]
pub struct A2S {
    pub address: String,
    pub port: u16,
}

#[derive(Debug, Serialize, Deserialize, Clone, FromJsonQueryResult, PartialEq, Eq, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct Rcon {
    pub address: String,
    pub port: u16,
    pub password: String,
    pub max_clients: u32,
    pub permission: String,
    pub blacklist: Vec<String>,
    pub whitelist: Vec<String>,
}

#[derive(Debug, Serialize, Deserialize, Clone, FromJsonQueryResult, PartialEq, Eq, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct GameProperties {
    pub server_max_view_distance: u32,
    pub server_min_grass_distance: u32,
    pub fast_validation: bool,
    pub network_view_distance: u32,
    pub battl_eye: bool,
    pub disable_third_person: bool,
    #[serde(rename = "VONDisableUI")]
    pub von_disable_ui: bool,
    #[serde(rename = "VONDisableDirectSpeechUI")]
    pub von_disable_direct_speech_ui: bool,
    #[serde(rename = "VONCanTransmitCrossFaction")]
    pub von_can_transmit_cross_faction: bool,
    pub mission_header: serde_json::Value,
}

#[derive(Debug, Serialize, Deserialize, Clone, FromJsonQueryResult, PartialEq, Eq, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct Game {
    pub name: String,
    pub password: String,
    pub password_admin: String,
    pub admins: Vec<String>,
    pub scenario_id: String,
    pub max_players: u32,
    pub visible: bool,
    pub cross_platform: bool,
    pub supported_platforms: Vec<Platform>,
    pub game_properties: GameProperties,
    pub mods_required_by_default: bool,
    pub mods: Vec<Mod>,
}

#[derive(Debug, Serialize, Deserialize, Clone, FromJsonQueryResult, PartialEq, Eq, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct JoinQueue {
    pub max_size: u32,
}

#[derive(Debug, Serialize, Deserialize, Clone, FromJsonQueryResult, PartialEq, Eq, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct Operating {
    pub lobby_player_synchronise: bool,
    pub disable_crash_reporter: bool,
    #[serde(default = "Vec::new")]
    pub disable_navmesh_streaming: Vec<String>,
    pub disable_server_shutdown: bool,
    #[serde(rename = "disableAI")]
    pub disable_ai: bool,
    pub player_save_time: u32,
    pub ai_limit: i32,
    pub slot_reservation_timeout: u32,
    pub join_queue: JoinQueue,
}

#[derive(Clone, Debug, Serialize, Deserialize, FromJsonQueryResult, PartialEq, Eq, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct ServerConfig {
    pub bind_address: String,
    pub bind_port: u16,
    pub public_address: String,
    pub public_port: u16,
    pub a2s: A2S,
    pub rcon: Rcon,
    pub game: Game,
    pub operating: Operating,
}

impl ServerConfig {
    /// Blanks the RCON password. Defaults never carry it: every new server gets its own, so it can't
    /// be shared between servers or read from the seed. The join and admin passwords are kept, they
    /// are meant to be the same on every server.
    pub fn clear_generated_passwords(&mut self) {
        self.rcon.password.clear();
    }

    /// ARSA needs RCON to manage the server, so it can't run without an RCON password. A request
    /// that leaves it empty gets a random one instead. Join and admin passwords may stay empty.
    pub fn ensure_rcon_password(&mut self) {
        if self.rcon.password.trim().is_empty() {
            self.rcon.password = uuid::Uuid::new_v4().simple().to_string();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seed_config() -> ServerConfig {
        let seed: crate::models::defaults::Model =
            serde_json::from_str(include_str!("../endpoints/defaults_seed.json")).unwrap();
        seed.config
    }

    #[test]
    fn seed_has_no_passwords() {
        let config = seed_config();
        assert_eq!(config.rcon.password, "");
        assert_eq!(config.game.password, "");
        assert_eq!(config.game.password_admin, "");
    }

    #[test]
    fn fills_in_only_a_missing_rcon_password() {
        let mut config = seed_config();
        config.rcon.password = "  ".into();
        config.ensure_rcon_password();
        assert_eq!(config.rcon.password.len(), 32);
        assert!(
            config
                .rcon
                .password
                .chars()
                .all(|c| c.is_ascii_alphanumeric())
        );
        assert_eq!(config.game.password, "", "join password may stay empty");
        assert_eq!(
            config.game.password_admin, "",
            "admin password may stay empty"
        );

        let mut other = seed_config();
        other.ensure_rcon_password();
        assert_ne!(config.rcon.password, other.rcon.password);

        config.rcon.password = "chosen".into();
        config.ensure_rcon_password();
        assert_eq!(config.rcon.password, "chosen");
    }
}

//! The rules a server config must follow before ARSA stores it. Deserializing already checks the
//! types; these are the ranges and formats the game server expects. They mirror the JSON schema in
//! arsa-frontend's `src/utils/json-schema.ts`, which checks the same before saving.

use std::{net::Ipv4Addr, sync::LazyLock};

use regex::Regex;

use crate::{models::server::ServerConfig, shared::ArsaError};

static IDENTITY_ID: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$").unwrap()
});
static STEAM_ID: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[0-9]{17}$").unwrap());
static SCENARIO_ID: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\{[0-9A-F]{16}\}.+\.conf$").unwrap());
static MOD_ID: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[0-9A-F]{16}$").unwrap());
static MOD_VERSION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[0-9]+\.[0-9]+\.[0-9]+$").unwrap());

const RCON_PERMISSIONS: [&str; 2] = ["admin", "monitor"];

/// Collects what's wrong with a config, one message per problem, each naming the field.
struct Problems(Vec<String>);

impl Problems {
    fn add(&mut self, field: &str, message: impl std::fmt::Display) {
        self.0.push(format!("{field} {message}"));
    }

    fn range<T: PartialOrd + std::fmt::Display>(&mut self, field: &str, value: T, min: T, max: T) {
        if value < min || value > max {
            self.add(
                field,
                format_args!("must be between {min} and {max}, not {value}"),
            );
        }
    }

    fn at_least<T: PartialOrd + std::fmt::Display>(&mut self, field: &str, value: T, min: T) {
        if value < min {
            self.add(field, format_args!("must be at least {min}, not {value}"));
        }
    }

    fn ipv4(&mut self, field: &str, value: &str) {
        if value.parse::<Ipv4Addr>().is_err() {
            self.add(
                field,
                format_args!("must be an IPv4 address, not \"{value}\""),
            );
        }
    }

    fn no_whitespace(&mut self, field: &str, value: &str) {
        if value.chars().any(char::is_whitespace) {
            self.add(field, "must not contain spaces");
        }
    }
}

impl ServerConfig {
    /// Everything that's wrong with this config. Empty if it's valid.
    ///
    /// An empty RCON password passes: defaults never carry one, and a server that is saved without
    /// one gets a random one first.
    pub fn problems(&self) -> Vec<String> {
        let mut p = Problems(Vec::new());

        p.ipv4("bindAddress", &self.bind_address);
        p.range("bindPort", self.bind_port, 1, u16::MAX);
        if !self.public_address.is_empty() {
            p.ipv4("publicAddress", &self.public_address);
        }
        p.range("publicPort", self.public_port, 1, u16::MAX);

        p.ipv4("a2s.address", &self.a2s.address);
        p.range("a2s.port", self.a2s.port, 1, u16::MAX);

        let rcon = &self.rcon;
        p.ipv4("rcon.address", &rcon.address);
        p.range("rcon.port", rcon.port, 1, u16::MAX);
        if !rcon.password.is_empty() {
            if rcon.password.chars().count() < 3 {
                p.add("rcon.password", "must have at least 3 characters");
            }
            p.no_whitespace("rcon.password", &rcon.password);
        }
        p.range("rcon.maxClients", rcon.max_clients, 1, 16);
        if !RCON_PERMISSIONS.contains(&rcon.permission.as_str()) {
            p.add(
                "rcon.permission",
                format_args!("must be admin or monitor, not \"{}\"", rcon.permission),
            );
        }

        let game = &self.game;
        if game.name.chars().count() > 100 {
            p.add("game.name", "must have at most 100 characters");
        }
        p.no_whitespace("game.passwordAdmin", &game.password_admin);
        for (i, admin) in game.admins.iter().enumerate() {
            if !IDENTITY_ID.is_match(admin) && !STEAM_ID.is_match(admin) {
                p.add(
                    &format!("game.admins[{i}]"),
                    format_args!(
                        "must be an identity ID (8-4-4-4-12 hex, lowercase) or a Steam ID (17 digits), not \"{admin}\""
                    ),
                );
            }
        }
        if !SCENARIO_ID.is_match(&game.scenario_id) {
            p.add(
                "game.scenarioId",
                format_args!(
                    "must look like {{59AD59368755F41A}}Missions/21_GM_Eden.conf, not \"{}\"",
                    game.scenario_id
                ),
            );
        }
        p.range("game.maxPlayers", game.max_players, 1, 128);
        if game.supported_platforms.is_empty() {
            p.add("game.supportedPlatforms", "must name at least one platform");
        }
        let platforms = &game.supported_platforms;
        if (1..platforms.len()).any(|i| platforms[..i].contains(&platforms[i])) {
            p.add("game.supportedPlatforms", "must not name a platform twice");
        }

        let props = &game.game_properties;
        p.range(
            "game.gameProperties.serverMaxViewDistance",
            props.server_max_view_distance,
            500,
            10000,
        );
        let grass = props.server_min_grass_distance;
        if grass != 0 && !(50..=150).contains(&grass) {
            p.add(
                "game.gameProperties.serverMinGrassDistance",
                format_args!("must be 0 or between 50 and 150, not {grass}"),
            );
        }
        p.range(
            "game.gameProperties.networkViewDistance",
            props.network_view_distance,
            500,
            5000,
        );
        if !props.mission_header.is_object() {
            p.add("game.gameProperties.missionHeader", "must be a JSON object");
        }

        for (i, m) in game.mods.iter().enumerate() {
            if !MOD_ID.is_match(&m.mod_id) {
                p.add(
                    &format!("game.mods[{i}].modId"),
                    format_args!("must be 16 characters of 0-9 and A-F, not \"{}\"", m.mod_id),
                );
            }
            if m.name.is_empty() {
                p.add(&format!("game.mods[{i}].name"), "must not be empty");
            }
            if let Some(version) = &m.version
                && !MOD_VERSION.is_match(version)
            {
                p.add(
                    &format!("game.mods[{i}].version"),
                    format_args!("must look like 1.2.3, not \"{version}\""),
                );
            }
        }

        let op = &self.operating;
        p.at_least("operating.playerSaveTime", op.player_save_time, 1);
        p.at_least("operating.aiLimit", op.ai_limit, -1);
        p.range(
            "operating.slotReservationTimeout",
            op.slot_reservation_timeout,
            5,
            300,
        );
        p.range("operating.joinQueue.maxSize", op.join_queue.max_size, 0, 50);

        p.0
    }

    /// Rejects a config the game server can't run with, naming every problem.
    pub fn validate(&self) -> Result<(), ArsaError> {
        let problems = self.problems();
        if problems.is_empty() {
            return Ok(());
        }
        Err(ArsaError::BadRequestMessage(format!(
            "Invalid server config: {}",
            problems.join("; ")
        )))
    }
}

#[cfg(test)]
mod tests {
    use crate::models::server::{Mod, Platform, ServerConfig};

    fn seed_config() -> ServerConfig {
        let seed: crate::models::defaults::Model =
            serde_json::from_str(include_str!("../endpoints/defaults_seed.json")).unwrap();
        seed.config
    }

    #[test]
    fn seed_is_valid() {
        assert_eq!(seed_config().problems(), Vec::<String>::new());
    }

    #[test]
    fn accepts_the_edge_values() {
        let mut config = seed_config();
        config.public_address = "203.0.113.7".into();
        config.rcon.password = "abc".into();
        config.rcon.permission = "monitor".into();
        config.game.admins = vec![
            "0f1e2d3c-4b5a-6978-8796-a5b4c3d2e1f0".into(),
            "76561198000000000".into(),
        ];
        config.game.game_properties.server_min_grass_distance = 0;
        config.game.mods = vec![Mod {
            mod_id: "5965550F24A0C152".into(),
            name: "Where Am I".into(),
            version: Some("1.2.10".into()),
            required: None,
        }];
        config.operating.ai_limit = -1;
        config.operating.join_queue.max_size = 50;
        assert_eq!(config.problems(), Vec::<String>::new());
    }

    #[test]
    fn names_every_problem() {
        let mut config = seed_config();
        config.bind_address = "localhost".into();
        config.bind_port = 0;
        config.public_address = "1.2.3".into();
        config.rcon.password = "a b".into();
        config.rcon.max_clients = 17;
        config.rcon.permission = "root".into();
        config.game.name = "x".repeat(101);
        config.game.password_admin = "has space".into();
        config.game.admins = vec!["admin1".into()];
        config.game.scenario_id = "veh_rc_enoch".into();
        config.game.max_players = 129;
        config.game.supported_platforms = vec![Platform::Pc, Platform::Pc];
        config.game.game_properties.server_min_grass_distance = 20;
        config.game.game_properties.mission_header = serde_json::json!([]);
        config.game.mods = vec![Mod {
            mod_id: "mod1".into(),
            name: "".into(),
            version: Some("latest".into()),
            required: None,
        }];
        config.operating.ai_limit = -2;
        config.operating.slot_reservation_timeout = 4;

        let fields: Vec<String> = config
            .problems()
            .iter()
            .map(|p| p.split(' ').next().unwrap().to_string())
            .collect();
        assert_eq!(
            fields,
            [
                "bindAddress",
                "bindPort",
                "publicAddress",
                "rcon.password",
                "rcon.maxClients",
                "rcon.permission",
                "game.name",
                "game.passwordAdmin",
                "game.admins[0]",
                "game.scenarioId",
                "game.maxPlayers",
                "game.supportedPlatforms",
                "game.gameProperties.serverMinGrassDistance",
                "game.gameProperties.missionHeader",
                "game.mods[0].modId",
                "game.mods[0].name",
                "game.mods[0].version",
                "operating.aiLimit",
                "operating.slotReservationTimeout",
            ]
        );
    }

    #[test]
    fn empty_platforms_and_short_password() {
        let mut config = seed_config();
        config.rcon.password = "ab".into();
        config.game.supported_platforms = vec![];
        assert_eq!(
            config.problems(),
            [
                "rcon.password must have at least 3 characters",
                "game.supportedPlatforms must name at least one platform"
            ]
        );
    }

    #[test]
    fn validate_reports_problems_as_bad_request() {
        let mut config = seed_config();
        config.game.max_players = 0;
        let err = config.validate().unwrap_err();
        assert!(
            matches!(&err, crate::shared::ArsaError::BadRequestMessage(m)
                if m == "Invalid server config: game.maxPlayers must be between 1 and 128, not 0"),
            "{err:?}"
        );
    }
}

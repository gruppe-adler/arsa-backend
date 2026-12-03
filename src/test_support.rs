//! Helpers for tests that need app state, a server or a signed-in user.

use std::{collections::HashMap, sync::Arc};

use sea_orm::{ActiveModelTrait, ActiveValue::Set, Database};
use tokio::sync::{Mutex, RwLock, broadcast};
use uuid::Uuid;

use crate::{
    AppState, config::AppConfig, endpoints::auth::Claims, models, models::server::ArsStatus,
};

pub const ADMIN_ROLE: &str = "arsa-admin";
pub const ACCESS_ROLE: &str = "adler";

/// Config with known roles. Every test gets the same one, whichever initializes it first.
pub fn init_config() {
    AppConfig::init_for_tests(ACCESS_ROLE, ADMIN_ROLE);
}

/// Saves the test user, as logging in does. Logged actions refer to it.
pub async fn add_user(state: &Arc<AppState>) {
    models::user::ActiveModel {
        id: Set("test-user".to_string()),
        name: Set("Test User".to_string()),
    }
    .insert(&state.db)
    .await
    .unwrap();
}

/// A signed-in user with these roles
pub fn claims(roles: &[&str]) -> Claims {
    serde_json::from_value(serde_json::json!({
        "sub": "test-user",
        "preferred_username": "test",
        "realm_access": { "roles": roles },
        "exp": 0,
        "picture": null,
    }))
    .unwrap()
}

pub async fn state() -> Arc<AppState> {
    let db = Database::connect("sqlite::memory:").await.unwrap();
    db.get_schema_registry(module_path!().split("::").next().unwrap())
        .sync(&db)
        .await
        .unwrap();
    Arc::new(AppState {
        ip: "127.0.0.1".parse().unwrap(),
        db,
        status: Mutex::new(ArsStatus::Available),
        channel: broadcast::channel(4).0,
        docker: bollard::Docker::connect_with_defaults().unwrap(),
        watchers: RwLock::new(HashMap::new()),
        oauth_states: RwLock::new(HashMap::new()),
        sessions: RwLock::new(HashMap::new()),
        pollers: RwLock::new(HashMap::new()),
        live: RwLock::new(HashMap::new()),
        rcon: RwLock::new(HashMap::new()),
    })
}

pub async fn add_server(
    state: &Arc<AppState>,
    name: &str,
    game_port: u16,
    is_running: bool,
) -> models::server::Model {
    let seed: models::defaults::Model =
        serde_json::from_str(include_str!("endpoints/defaults_seed.json")).unwrap();
    let mut config = seed.config;
    config.bind_port = game_port;
    config.public_port = game_port;
    config.rcon.port = game_port + 1;
    config.a2s.port = game_port + 2;
    models::server::ActiveModel {
        uuid: Set(Uuid::new_v4()),
        name: Set(name.to_string()),
        is_running: Set(is_running),
        branch: Set(seed.branch),
        player_count: Set(0),
        config: Set(config),
        startup_parameters_wrapper: Set(seed.startup_parameters_wrapper),
    }
    .insert(&state.db)
    .await
    .unwrap()
}

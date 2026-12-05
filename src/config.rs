use std::sync::OnceLock;

use axum::http::HeaderValue;
use reqwest::Url;

#[derive(Debug, Clone)]
pub struct AppConfig {
    pub allowed_origins: Vec<HeaderValue>,
    pub access_role: String,
    pub admin_role: String,
    pub oidc_issuer: String,
    pub oidc_client_id: String,
    pub oidc_client_secret: String,
    pub oidc_callback_uri: String,
    pub oidc_frontend_uri: String,
    /// The backend's public origin, from `oidc_callback_uri`, which points at the backend. Behind a
    /// reverse proxy, `Host` may name the upstream instead, so it can't tell the backend's own
    /// pages (Swagger UI) by itself.
    pub backend_origin: Option<HeaderValue>,
    pub bind_address: String,
    pub use_volume: bool,
    pub server_volume: String,
    pub repo_volume: String,
    pub ars_container: String,
    /// `uid:gid` the Arma Reforger server containers run as. Must own the server and repo directories.
    pub ars_user: String,
    /// Docker network the server containers join. The backend has to be on it too, to query them.
    pub server_network: String,
    /// Publish the RCON port on the host. Off by default, only the backend needs to reach it.
    pub publish_rcon: bool,
    /// Publish the A2S port on the host. On by default, for trackers like BattleMetrics. The
    /// backend queries A2S over `server_network` either way.
    pub publish_a2s: bool,
}

static CONFIG: OnceLock<AppConfig> = OnceLock::new();

/// The origin of a URL, as browsers send it in `Origin`: scheme, host and port unless it is the
/// scheme's default.
fn origin_of(url: &str) -> Option<HeaderValue> {
    let origin = Url::parse(url).ok()?.origin();
    if !origin.is_tuple() {
        return None;
    }
    HeaderValue::from_str(&origin.ascii_serialization()).ok()
}

impl AppConfig {
    fn from_env() -> Self {
        let callback_uri = std::env::var("ARSA_OIDC_CALLBACK_URI")
            .unwrap_or_else(|_| "http://localhost:3000/api/v2/auth/callback".to_string());
        AppConfig {
            allowed_origins: if let Ok(origins_env) = std::env::var("ARSA_ALLOWED_ORIGINS") {
                origins_env
                    .split(';')
                    .map(|x| x.to_string().parse::<HeaderValue>().unwrap())
                    .collect::<Vec<HeaderValue>>()
            } else {
                vec![]
            },
            access_role: std::env::var("ARSA_ACCESS_ROLE").unwrap_or_default(),
            admin_role: std::env::var("ARSA_ADMIN_ROLE").unwrap_or_default(),
            bind_address: std::env::var("ARSA_BIND_ADDRESS").unwrap_or("0.0.0.0:3000".to_string()),
            oidc_issuer: std::env::var("ARSA_OIDC_ISSUER").unwrap_or_default(),
            oidc_client_id: std::env::var("ARSA_OIDC_CLIENT_ID").unwrap_or_default(),
            oidc_client_secret: std::env::var("ARSA_OIDC_CLIENT_SECRET").unwrap_or_default(),
            oidc_callback_uri: callback_uri.clone(),
            backend_origin: origin_of(&callback_uri),
            oidc_frontend_uri: std::env::var("ARSA_OIDC_FRONTEND_URI")
                .unwrap_or_else(|_| "http://localhost:5173/".to_string()),
            use_volume: std::env::var("ARSA_USE_VOLUME")
                .unwrap_or("false".to_string())
                .parse()
                .unwrap_or(true),
            server_volume: std::env::var("ARSA_SERVER_VOLUME")
                .unwrap_or("arsa-servers-volume".to_string()),
            repo_volume: std::env::var("ARSA_REPO_VOLUME")
                .unwrap_or("arsa-repo-volume".to_string()),
            ars_container: std::env::var("ARSA_ARS_CONTAINER")
                .unwrap_or("ghcr.io/gruppe-adler/ars-image".to_string()),
            ars_user: std::env::var("ARSA_ARS_USER").unwrap_or("1000:1000".to_string()),
            server_network: std::env::var("ARSA_SERVER_NETWORK")
                .unwrap_or("arsa-servers".to_string()),
            publish_rcon: std::env::var("ARSA_PUBLISH_RCON")
                .map(|v| v.parse().unwrap_or(false))
                .unwrap_or(false),
            publish_a2s: std::env::var("ARSA_PUBLISH_A2S")
                .map(|v| v.parse().unwrap_or(true))
                .unwrap_or(true),
        }
    }

    /// Call this once at startup, before anything tries to use `get()`.
    pub fn init() {
        let config = AppConfig::from_env();
        CONFIG.set(config).expect("AppConfig already initialized");
    }

    /// Sets up the config for tests. Later calls keep the first config.
    #[cfg(test)]
    pub fn init_for_tests(access_role: &str, admin_role: &str) {
        CONFIG.get_or_init(|| AppConfig {
            access_role: access_role.to_string(),
            admin_role: admin_role.to_string(),
            ..AppConfig::from_env()
        });
    }

    /// Access from anywhere in the codebase.
    pub fn get() -> &'static AppConfig {
        CONFIG
            .get()
            .expect("AppConfig accessed before init() was called")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn takes_the_origin_from_a_url() {
        assert_eq!(
            origin_of("https://api.arsa.example.org/api/v2/auth/callback").unwrap(),
            "https://api.arsa.example.org"
        );
        assert_eq!(
            origin_of("http://localhost:3000/callback").unwrap(),
            "http://localhost:3000"
        );
        assert_eq!(
            origin_of("https://api.arsa.example.org:443/callback").unwrap(),
            "https://api.arsa.example.org"
        );
        assert_eq!(origin_of("not a url"), None);
    }
}

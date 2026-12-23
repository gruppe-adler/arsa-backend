use axum::{
    extract::{
        ConnectInfo, State, WebSocketUpgrade,
        ws::{CloseFrame, Message, WebSocket},
    },
    http::{
        Method,
        header::{AUTHORIZATION, CONTENT_TYPE},
    },
    response::IntoResponse,
    routing::{any, get},
};
use axum_cookie::{CookieLayer, CookieManager};
use axum_extra::{TypedHeader, headers};
use bollard::{
    Docker,
    models::ContainerSummaryStateEnum,
    query_parameters::{EventsOptionsBuilder, ListContainersOptionsBuilder},
};
use futures::{SinkExt, StreamExt};
use local_ip_address::local_ip;
use reqwest::StatusCode;
use sea_orm::{ColumnTrait, Database, DatabaseConnection, EntityTrait, QueryFilter};
use std::{
    collections::HashMap,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    path::PathBuf,
    sync::Arc,
};
use tokio::{
    fs, signal,
    sync::{Mutex, RwLock, broadcast},
    task::JoinHandle,
    time::{Duration, Instant, interval_at},
};
use tokio_util::sync::CancellationToken;
use tower::ServiceBuilder;
use tower_http::cors::CorsLayer;
use utoipa::OpenApi;
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;
use utoipa_swagger_ui::SwaggerUi;
use uuid::Uuid;

use crate::{
    config::AppConfig,
    endpoints::{
        archive::*, auth::*, defaults::*, image::*, log::*, port_group::*, rcon::*, server::*,
        settings::*, workshop::*,
    },
    middleware::{auth_middleware, origin_middleware, session_claims},
    models::{
        requests::EditProfileFileRequest,
        responses::{LogType, ProfileFileListResponse},
        server::ArsStatus,
    },
    shared::ArsaError,
};

mod config;
mod endpoints;
mod middleware;
mod models;
mod rcon;
mod registry;
mod server_query;
mod shared;
#[cfg(test)]
mod test_support;

#[derive(OpenApi)]
#[openapi(
    components(schemas(LogType, Branch, ListScenariosResponse, ProfileFileListResponse, EditProfileFileRequest)),
    tags(
        (name = "server", description = "Server api endpoints"),
        (name = "workshop", description = "Workshop api"),
        (name = "image", description = "Docker image endpoints"),
        (name = "log", description = "Global log endpoints"),
        (name = "defaults", description = "Global server defaults endpoints"),
        (name = "port-group", description = "Port group endpoints"),
        (name = "rcon", description = "RCON commands for running servers"),
        (name = "settings", description = "Host-wide settings endpoints"),
        (name = "auth", description = "Authentication endpoints")
    ),
    paths(
        get_profile_file,
        put_profile_file,
    )
)]
struct ApiDoc;

pub struct AppState {
    pub ip: IpAddr,
    pub db: DatabaseConnection,
    pub status: Mutex<ArsStatus>,
    pub channel: broadcast::Sender<String>,
    pub docker: Docker,
    pub watchers: tokio::sync::RwLock<
        std::collections::HashMap<uuid::Uuid, tokio_util::sync::CancellationToken>,
    >,
    pub sessions: tokio::sync::RwLock<HashMap<String, Claims>>,
    /// A2S pollers of running servers
    pub pollers: tokio::sync::RwLock<HashMap<uuid::Uuid, CancellationToken>>,
    /// What each running server last reported over A2S
    pub live: tokio::sync::RwLock<HashMap<uuid::Uuid, server_query::LiveStatus>>,
    /// RCON connections of running servers
    pub rcon: tokio::sync::RwLock<HashMap<uuid::Uuid, rcon::RconSession>>,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    dotenvy::dotenv().ok();
    AppConfig::init();

    let config = AppConfig::get();

    println!("Bind address: {}", config.bind_address);
    println!("Using admin role: {}", config.admin_role);
    println!("Using oidc issuer: {}", config.oidc_issuer);

    let docker = Docker::connect_with_defaults().expect("Couldn't connect to docker");
    shared::ensure_server_network(&docker)
        .await
        .map_err(|e| anyhow::anyhow!("Couldn't set up the server network: {:?}", e))?;
    let ip = std::env::var("ARSA_IP_ADDR")
        .ok()
        .and_then(|s| s.parse::<IpAddr>().ok())
        .or_else(|| local_ip().ok())
        .unwrap_or_else(|| IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1)));

    let cors_layer = CorsLayer::new()
        .allow_methods([
            Method::GET,
            Method::POST,
            Method::DELETE,
            Method::OPTIONS,
            Method::PUT,
        ])
        .allow_credentials(true)
        .allow_origin(config.allowed_origins.clone())
        .allow_headers([AUTHORIZATION, CONTENT_TYPE]);

    println!("Local IP address: {:?}", ip);

    let ars_path = crate::endpoints::server::get_ars_path();
    if !ars_path.exists() {
        fs::create_dir_all(ars_path).await?;
    }

    let base_path = crate::endpoints::server::get_base_path()
        .await
        .map_err(|e| anyhow::anyhow!("{:?}", e))?;
    if !base_path.exists() {
        fs::create_dir_all(base_path).await?;
    }

    let addon_path = crate::endpoints::server::get_addon_download_dir()
        .await
        .map_err(|e| anyhow::anyhow!("{:?}", e))?;
    if !addon_path.exists() {
        fs::create_dir_all(addon_path).await?;
    }

    let db_dir = PathBuf::from("./db/");
    if !db_dir.exists() {
        fs::create_dir(&db_dir).await?;
    }
    let db_file_path = db_dir.join("arsa.sqlite");
    if !db_file_path.exists() {
        fs::File::create(&db_file_path).await?;
    }

    let db = Database::connect(format!(
        "sqlite://{}?mode=rwc",
        db_file_path
            .into_os_string()
            .into_string()
            .unwrap_or_default()
    ))
    .await?;

    models::scenarios::migrate_composite_primary_key(&db).await?;

    db.get_schema_registry(module_path!().split("::").next().unwrap())
        .sync(&db)
        .await?;
    models::startup_parameters::migrate_stored_values(&db).await?;

    // Cleanup pull logs
    models::pull_log::Entity::delete_many()
        .filter(models::pull_log::Column::Id.is_not_null())
        .exec(&db)
        .await?;

    let server_id_routes = OpenApiRouter::new()
        .routes(routes!(get_server, delete_server))
        .routes(routes!(start_server))
        .routes(routes!(stop_server))
        .routes(routes!(get_logs))
        .routes(routes!(get_log_file))
        .routes(routes!(get_crash_log))
        .routes(routes!(delete_log))
        .routes(routes!(get_player_log))
        .routes(routes!(get_live_players))
        .routes(routes!(post_rcon_command))
        .routes(routes!(get_rcon_players))
        .routes(routes!(post_rcon_kick))
        .routes(routes!(post_rcon_ban))
        .routes(routes!(post_rcon_unban))
        .routes(routes!(get_rcon_bans))
        .routes(routes!(get_stats))
        .routes(routes!(get_size_method))
        .routes(routes!(get_profile_files))
        .route(
            "/{id}/profile/{*path}",
            get(get_profile_file).put(put_profile_file),
        )
        .routes(routes!(is_server_running));

    let server_routes = OpenApiRouter::new()
        .nest("/server", server_id_routes)
        .routes(routes!(post_server, put_server))
        .routes(routes!(get_servers))
        .routes(routes!(get_public_ip))
        .routes(routes!(post_pull_image))
        .routes(routes!(get_pull_logs))
        .routes(routes!(get_image_version))
        .routes(routes!(get_image_versions))
        .routes(routes!(update_scenarios_from_branch))
        .routes(routes!(get_scenarios_from_branch))
        .routes(routes!(get_status));

    let workshop_routes = OpenApiRouter::new()
        .routes(routes!(get_workshop))
        .routes(routes!(get_workshop_detail))
        .routes(routes!(get_workshop_scenarios));

    let log_routes = OpenApiRouter::new().routes(routes!(get_global_logs));

    let defaults_routes = OpenApiRouter::new().routes(routes!(get_defaults, put_defaults));

    let port_group_routes = OpenApiRouter::new()
        .routes(routes!(get_port_groups, post_port_group))
        .routes(routes!(put_port_group, delete_port_group))
        .routes(routes!(get_published_ports));

    let settings_routes = OpenApiRouter::new().routes(routes!(get_settings, put_settings));

    let archive_routes = OpenApiRouter::new()
        .routes(routes!(get_archived_servers))
        .routes(routes!(delete_archived_server))
        .routes(routes!(restore_archived_server));

    let api_routes_v2 = OpenApiRouter::new()
        .nest("/v2", server_routes)
        .nest("/v2", workshop_routes)
        .nest("/v2", log_routes)
        .nest("/v2", defaults_routes)
        .nest("/v2", port_group_routes)
        .nest("/v2", settings_routes)
        .nest("/v2", archive_routes);

    let (tx, _rx) = broadcast::channel(50);
    let app_state = Arc::new(AppState {
        db,
        ip,
        status: Mutex::new(ArsStatus::Available),
        channel: tx,
        docker,
        watchers: tokio::sync::RwLock::new(std::collections::HashMap::new()),
        sessions: tokio::sync::RwLock::new(HashMap::new()),
        pollers: RwLock::new(HashMap::new()),
        live: RwLock::new(HashMap::new()),
        rcon: RwLock::new(HashMap::new()),
    });

    update_container_status(&app_state)
        .await
        .map_err(|e| anyhow::anyhow!("{:?}", e))?;

    let (router, api) = OpenApiRouter::with_openapi(ApiDoc::openapi())
        .nest("/api", api_routes_v2)
        .nest(
            "/api/v2/auth",
            OpenApiRouter::new().routes(routes!(user_claims)),
        )
        .route_layer(
            ServiceBuilder::new()
                .layer(axum::Extension(app_state.clone())) // make state available via extensions
                .layer(axum::middleware::from_fn(auth_middleware)),
        )
        .route("/ws", any(ws_handler))
        .nest(
            "/api/v2/auth",
            OpenApiRouter::new()
                .routes(routes!(login))
                .routes(routes!(callback))
                .routes(routes!(logout)),
        )
        // Inside the CORS layer, so preflights are still answered and rejections carry CORS headers.
        .layer(axum::middleware::from_fn(origin_middleware))
        .layer(cors_layer)
        .layer(CookieLayer::strict())
        .with_state(app_state.clone())
        .split_for_parts();

    let router = router.merge(SwaggerUi::new("/swagger-ui").url("/apidoc/openapi.json", api));

    let (watch_handle, watch_token) = watch_containers(&app_state);
    let purge_handle = spawn_archive_purge(app_state.clone());

    let listener = tokio::net::TcpListener::bind(&config.bind_address)
        .await
        .unwrap();
    axum::serve(
        listener,
        router.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown_signal())
    .await?;
    println!();
    println!("Shutting down...");
    watch_token.cancel();
    let _ = watch_handle.await;
    purge_handle.abort();

    Ok(())
}

async fn shutdown_signal() {
    let ctrl_c = async {
        signal::ctrl_c()
            .await
            .expect("failed to install Ctrl+C handler");
    };

    #[cfg(unix)]
    let terminate = async {
        signal::unix::signal(signal::unix::SignalKind::terminate())
            .expect("failed to install signal handler")
            .recv()
            .await;
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
}

fn watch_containers(state: &Arc<AppState>) -> (JoinHandle<()>, CancellationToken) {
    let token = CancellationToken::new();

    let cloned_token = token.clone();

    let mut filters = HashMap::new();
    filters.insert("type", vec!["container"]);
    filters.insert("label", vec!["de.grad.arsa.version"]);
    filters.insert("event", vec!["start", "die"]);
    let state = state.clone();

    let mut event_stream = state
        .docker
        .events(Some(EventsOptionsBuilder::new().filters(&filters).build()));

    let join_handle = tokio::spawn(async move {
        loop {
            tokio::select! {
                event = event_stream.next() => {
                    if let Some(event) = event
                        && let Ok(event_message) = event
                        && let Some(action) = event_message.action
                        && let Some(actor) = event_message.actor
                        && let Some(id) = actor.id
                        && let Ok(container_info) = state.docker.inspect_container(&id, None).await
                        && let Some(name) = container_info.name
                        && let Ok(id) = Uuid::parse_str(name.trim_start_matches('/'))
                    {
                        if action == "start" {
                            if update_is_running_by_id(&state, &id, true).await.is_ok() {
                                server_started(&state, id).await;
                            }
                        } else if action == "die" {
                            server_stopped(&state, id).await;
                            let _ = update_is_running_by_id(&state, &id, false).await;
                        }
                    }
                },
                _ = cloned_token.cancelled() => {
                    println!("Container watch stopped.");
                    break;
                }
            }
        }
    });
    (join_handle, token)
}

async fn ws_handler(
    ws: WebSocketUpgrade,
    user_agent: Option<TypedHeader<headers::UserAgent>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    State(state): State<Arc<AppState>>,
    cookie_manager: CookieManager,
) -> impl IntoResponse {
    let Some(session_id) = cookie_manager
        .get("session")
        .map(|cookie| cookie.value().to_string())
    else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    if !session_has_access(&state, Some(&cookie_manager), &session_id).await {
        return StatusCode::UNAUTHORIZED.into_response();
    }

    let user_agent = if let Some(TypedHeader(user_agent)) = user_agent {
        user_agent.to_string()
    } else {
        String::from("Unknown browser")
    };
    println!("`{user_agent}` at {addr} connected.");

    ws.on_upgrade(move |socket| handle_socket(socket, addr, state, session_id))
}

/// How often an open WebSocket checks that its session still exists and has the access role.
const WS_SESSION_CHECK_INTERVAL: Duration = Duration::from_secs(30);
/// Close code for a session that ended. The frontend doesn't reconnect after it, and signs in again.
const WS_CLOSE_SESSION_ENDED: u16 = 4001;

async fn session_has_access(
    state: &Arc<AppState>,
    cookie_manager: Option<&CookieManager>,
    session_id: &str,
) -> bool {
    session_claims(state, cookie_manager, session_id)
        .await
        .is_some_and(|claims| claims.has_role(&AppConfig::get().access_role))
}

/// Resolves once the session has ended: signed out, refused by the provider, expired, or without
/// the access role. Otherwise an open WebSocket would keep sending updates after any of these.
/// Runs apart from the socket, so a slow refresh doesn't hold up the client's pings.
async fn session_ended(state: Arc<AppState>, session_id: String) {
    let mut checks = interval_at(
        Instant::now() + WS_SESSION_CHECK_INTERVAL,
        WS_SESSION_CHECK_INTERVAL,
    );
    loop {
        checks.tick().await;
        if !session_has_access(&state, None, &session_id).await {
            return;
        }
    }
}

async fn handle_socket(
    socket: WebSocket,
    _who: SocketAddr,
    state: Arc<AppState>,
    session_id: String,
) {
    let (sender, mut receiver) = socket.split();
    let sender = Arc::new(tokio::sync::Mutex::new(sender));

    let rx = state.channel.subscribe();
    let send_task = tokio::spawn(forward_broadcast(rx, sender.clone()));
    let mut session_watch = tokio::spawn(session_ended(state.clone(), session_id));

    loop {
        let msg = tokio::select! {
            msg = receiver.next() => msg,
            _ = &mut session_watch => {
                let mut s = sender.lock().await;
                send_close_message(&mut s, WS_CLOSE_SESSION_ENDED, "Session ended").await;
                break;
            }
        };
        let Some(msg) = msg else {
            break;
        };
        if let Ok(msg) = msg {
            if let Message::Text(txt) = msg {
                if txt == "ping" {
                    let _ = sender
                        .lock()
                        .await
                        .send(Message::Text("pong".to_string().into()))
                        .await;
                } else {
                    println!("Received unknown WebSocket message: {txt}");
                }
            }
        } else {
            let error = msg.err().unwrap();
            println!("Error receiving message: {:?}", error);
            let mut s = sender.lock().await;
            send_close_message(&mut s, 1011, &format!("Error occurred: {}", error)).await;
            break;
        }
    }

    // The client is gone, stop forwarding broadcasts to it.
    send_task.abort();
    session_watch.abort();
}

/// Forwards broadcast messages to a WebSocket client until the client or the channel goes away.
async fn forward_broadcast<S>(mut rx: broadcast::Receiver<String>, sink: Arc<Mutex<S>>)
where
    S: futures::Sink<Message> + Unpin,
    S::Error: std::fmt::Display,
{
    loop {
        match rx.recv().await {
            Ok(msg) => {
                if let Err(err) = sink.lock().await.send(Message::text(msg)).await {
                    println!("Error during ws send: {err}");
                    break;
                }
            }
            // A slow client missed the oldest messages. Keep forwarding the newer ones instead of going silent.
            Err(broadcast::error::RecvError::Lagged(skipped)) => {
                println!("WebSocket client lagged behind, skipped {skipped} messages");
            }
            Err(broadcast::error::RecvError::Closed) => break,
        }
    }
}

async fn send_close_message(
    socket: &mut futures::stream::SplitSink<WebSocket, Message>,
    code: u16,
    reason: &str,
) {
    _ = socket
        .send(Message::Close(Some(CloseFrame {
            code,
            reason: reason.into(),
        })))
        .await;
}

/// Starts talking to a server whose container started.
async fn server_started(state: &Arc<AppState>, id: Uuid) {
    server_query::start_poller(state, id).await;
    rcon::start_session(state, id).await;
}

async fn server_stopped(state: &Arc<AppState>, id: Uuid) {
    rcon::stop_session(state, id).await;
    server_query::stop_poller(state, id).await;
}

async fn update_container_status(state: &Arc<AppState>) -> Result<(), ArsaError> {
    let mut filters = HashMap::new();
    filters.insert("label", vec!["de.grad.arsa.version"]);

    let containers = state
        .docker
        .list_containers(Some(
            ListContainersOptionsBuilder::new()
                .all(true)
                .filters(&filters)
                .build(),
        ))
        .await?;

    for container in containers {
        if let Some(names) = container.names
            && let Some(name) = names.first()
            && let Ok(id) = Uuid::parse_str(name.trim_start_matches('/'))
            && let Some(status) = container.state
        {
            let is_running = status == ContainerSummaryStateEnum::RUNNING
                || status == ContainerSummaryStateEnum::RESTARTING;
            if update_is_running_by_id(state, &id, is_running)
                .await
                .is_ok()
                && is_running
            {
                server_started(state, id).await;
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use crate::models::server::Model;
    use regex::Regex;
    use std::sync::LazyLock;

    static LOG_DIR_NAME_REGEX: LazyLock<Regex> = std::sync::LazyLock::new(|| {
        Regex::new("^logs_([0-9]{4})-([0-9]{2})-([0-9]{2})_([0-9]{2})-([0-9]{2})-([0-9]{2})$")
            .unwrap()
    });

    #[tokio::test]
    async fn websockets_lose_access_with_the_session() {
        crate::test_support::init_config();
        let state = crate::test_support::state().await;
        let claims = |roles: &[&str]| -> crate::endpoints::auth::Claims {
            serde_json::from_value(serde_json::json!({
                "sub": "test-user",
                "realm_access": { "roles": roles },
                // Not due for refresh
                "exp": chrono::Utc::now().timestamp() + 3600,
            }))
            .unwrap()
        };
        let insert = |session: crate::endpoints::auth::Claims| {
            let state = state.clone();
            async move {
                state
                    .sessions
                    .write()
                    .await
                    .insert("session".to_string(), session);
            }
        };

        insert(claims(&[crate::test_support::ACCESS_ROLE])).await;
        assert!(super::session_has_access(&state, None, "session").await);

        // The access role was taken away
        insert(claims(&[])).await;
        assert!(!super::session_has_access(&state, None, "session").await);

        // Signed out
        state.sessions.write().await.remove("session");
        assert!(!super::session_has_access(&state, None, "session").await);
    }

    #[test]
    fn test_regex() {
        assert!(LOG_DIR_NAME_REGEX.is_match("logs_2026-03-14_15-21-11"));
        assert!(!LOG_DIR_NAME_REGEX.is_match("alogs_2026-03-14_15-21-11"));
        assert!(!LOG_DIR_NAME_REGEX.is_match("2026-03-14_15-21-11"));
        assert!(!LOG_DIR_NAME_REGEX.is_match("logs_2026_03-14_15-21-11"));
        assert!(!LOG_DIR_NAME_REGEX.is_match("../logs_2026_03-14_15-21-11"));
        assert!(!LOG_DIR_NAME_REGEX.is_match("/logs_2026_03-14_15-21-11/"));
    }

    #[tokio::test]
    async fn forward_broadcast_survives_lag() {
        use axum::extract::ws::Message;
        use futures::StreamExt;
        use std::sync::Arc;
        use tokio::sync::{Mutex, broadcast};

        let (tx, rx) = broadcast::channel(4);
        // Overflow the channel before the forwarder runs, so its first recv() lags.
        for i in 0..10 {
            tx.send(format!("msg{i}")).unwrap();
        }

        let (sink, stream) = futures::channel::mpsc::unbounded::<Message>();
        let task = tokio::spawn(super::forward_broadcast(rx, Arc::new(Mutex::new(sink))));
        tokio::task::yield_now().await;
        tx.send("after-lag".to_string()).unwrap();
        drop(tx);
        task.await.unwrap();

        let received: Vec<String> = stream
            .map(|m| m.into_text().unwrap().to_string())
            .collect()
            .await;
        assert_eq!(received, ["msg6", "msg7", "msg8", "msg9", "after-lag"]);
    }

    #[tokio::test]
    async fn forward_broadcast_stops_when_client_is_gone() {
        use axum::extract::ws::Message;
        use std::sync::Arc;
        use tokio::sync::{Mutex, broadcast};

        let (tx, rx) = broadcast::channel(4);
        let (sink, stream) = futures::channel::mpsc::unbounded::<Message>();
        drop(stream);
        let task = tokio::spawn(super::forward_broadcast(rx, Arc::new(Mutex::new(sink))));
        tx.send("msg".to_string()).unwrap();
        // Must finish on the failed send even though the channel is still open.
        tokio::time::timeout(std::time::Duration::from_secs(1), task)
            .await
            .expect("forwarder kept running after the client went away")
            .unwrap();
    }

    #[test]
    fn test_json_deserialize() {
        let server: Model = serde_json::from_str(EXAMPLE_CONFIG).unwrap();
        dbg!(server);
    }

    #[test]
    fn test_json_serialize() {
        let server: Model = serde_json::from_str(EXAMPLE_CONFIG).unwrap();
        let json = serde_json::to_string(&server).unwrap();
        dbg!(json);
    }

    const EXAMPLE_CONFIG: &str = r#"{
  "uuid": "",
  "name": "my server's name",
  "branch": "stable",
  "isRunning": false,
  "playerCount": 1337,
  "config": {
    "bindAddress": "0.0.0.0",
    "bindPort": 2001,
    "publicAddress": "172.30.154.230",
    "publicPort": 2001,
    "a2s": {
      "address": "0.0.0.0",
      "port": 17777
    },
    "rcon": {
      "address": "0.0.0.0",
      "port": 19999,
      "password": "mE*mueuJnG27@LZrgK4pLjEL",
      "maxClients": 16,
      "permission": "monitor",
      "blacklist": [],
      "whitelist": []
    },
    "game": {
      "name": "my server's name",
      "password": "bEBArjt_Jt-A!Ce*xrr2huQo",
      "passwordAdmin": "gHuaVyZCFQ!Rg984HMj6aoHn",
      "admins": [],
      "scenarioId": "{59AD59368755F41A}Missions/21_GM_Eden.conf",
      "maxPlayers": 32,
      "visible": true,
      "crossPlatform": false,
      "supportedPlatforms": [
        "PLATFORM_PC",
        "PLATFORM_XBL",
        "PLATFORM_PSN"
      ],
      "gameProperties": {
        "serverMaxViewDistance": 2500,
        "serverMinGrassDistance": 50,
        "fastValidation": true,
        "networkViewDistance": 1000,
        "battlEye": true,
        "disableThirdPerson": true,
        "VONDisableUI": true,
        "VONDisableDirectSpeechUI": true,
        "VONCanTransmitCrossFaction": false,
        "missionHeader": {}
      },
      "modsRequiredByDefault": true,
      "mods": []
    },
    "operating": {
      "lobbyPlayerSynchronise": true,
      "disableCrashReporter": false,
      "disableServerShutdown": false,
      "disableAI": false,
      "playerSaveTime": 120,
      "aiLimit": -1,
      "slotReservationTimeout": 60,
      "joinQueue": {
        "maxSize": 0
      }
    }
  },
  "startupParameters": [
    {
      "parameter": "autoReload",
      "tooltip": "value is in seconds",
      "enabled": false,
      "type": "number",
      "value": 10,
      "minVal": 0
    },
    {
      "parameter": "loadSessionSave",
      "tooltip": "It can be used alone to load the latest save, or with a specific save file name.",
      "enabled": false,
      "type": "string",
      "value": ""
    },
    {
      "parameter": "logStats",
      "tooltip": "defined interval in milliseconds",
      "enabled": false,
      "type": "number",
      "value": 10000,
      "minVal": 1
    },
    {
      "parameter": "maxFPS",
      "tooltip": "should always be set to prevent high load on server",
      "enabled": true,
      "type": "number",
      "value": 30,
      "minVal": 1
    },
    {
      "parameter": "nds",
      "tooltip": "The provided value stands for diameter, or the number of cells which are being replicated - default is 2 in each direction.",
      "enabled": false,
      "type": "number",
      "value": 2,
      "minVal": 1
    },
    {
      "parameter": "nwkResolution",
      "tooltip": "defines what resolution Spatial Map cells should be set at in a 100..1000m range",
      "enabled": false,
      "type": "number",
      "value": 500,
      "minVal": 100,
      "maxVal": 1000
    },
    {
      "parameter": "rpl-timeout-ms",
      "tooltip": "sets the client/server timeout's value, in milliseconds",
      "enabled": false,
      "type": "number",
      "value": 10000,
      "minVal": 1
    },
    {
      "parameter": "staggeringBudget",
      "tooltip": "defines how many stationary spatial map cells are allowed to be processed in one tick in 1..10201 range",
      "enabled": false,
      "type": "number",
      "value": 5000,
      "minVal": 1,
      "maxVal": 10201
    },
    {
      "parameter": "streamingBudget",
      "tooltip": "The global streaming budget that is equally distributed between all connections. It cannot go under 100 to prevent the system stalling.",
      "enabled": false,
      "type": "number",
      "value": 500,
      "minVal": 100
    },
    {
      "parameter": "streamsDelta",
      "tooltip": "is a tool to limit the amount of streams being opened for a client in range 1..1000 (default 100)",
      "enabled": false,
      "type": "number",
      "value": 200,
      "minVal": 1,
      "maxVal": 1000
    },
    {
      "parameter": "keepNumOfLogs",
      "tooltip": "sets the maximum amount of logs to keep (default: 10)",
      "enabled": false,
      "type": "number",
      "value": 10,
      "minVal": 1
    },
    {
      "parameter": "logLevel",
      "tooltip": "allows for different log levels. Each level includes the ones below it (e.g error includes error and fatal). Possible values range from normal (where everything is logged) to fatal (where only extreme issues are logged)",
      "enabled": false,
      "type": "select",
      "value": "normal",
      "valueList": [
        "normal",
        "warning",
        "error",
        "fatal"
      ]
    }
  ]
}"#;
}

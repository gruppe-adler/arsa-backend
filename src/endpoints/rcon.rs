//! RCON commands for a running server.
//!
//! The server's RCON runs with `admin` permission and ARSA is its only client, so ARSA decides
//! who may do what: users with the admin role can run any command, everyone else only read-only
//! ones. Every command sent through here is written to the action log.

use std::sync::Arc;

use axum::{
    Extension,
    extract::{Path, State},
};
use sea_orm::EntityTrait;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use uuid::Uuid;

use crate::{
    AppState,
    config::AppConfig,
    endpoints::auth::Claims,
    models::{self, log::LogAction, requests::IdParams, responses::ErrorResponse},
    rcon::client::RconClient,
    shared::{AppJson, ArsaError, log_action_with_detail},
};

/// Longer commands are rejected. Real ones are short, a ban reason included.
const MAX_COMMAND_LEN: usize = 512;
const MAX_REASON_LEN: usize = 200;
/// Commands users without the admin role may run
const READ_ONLY_COMMANDS: [&str; 2] = ["#players", "players"];

#[derive(Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct RconCommandRequest {
    pub command: String,
}

#[derive(Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct RconCommandResponse {
    /// What the server answered, lines separated by `\n`
    pub output: String,
}

#[derive(Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct KickRequest {
    /// The player's number from the RCON player list
    pub player_id: String,
}

#[derive(Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct BanRequest {
    /// The player's number from the RCON player list, or their identity id (UID)
    pub player_id: String,
    /// How long the ban lasts, 0 for good
    pub duration_secs: u64,
    pub reason: Option<String>,
}

#[derive(Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct UnbanRequest {
    /// The player's identity id (UID)
    pub identity_id: String,
}

/// A player as the server lists them over RCON.
#[derive(Debug, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct RconPlayer {
    /// The number to kick or ban the player with
    pub player_id: String,
    pub uid: String,
    pub name: String,
}

#[utoipa::path(
    post,
    tag = "rcon",
    path = "/{id}/rcon",
    params(IdParams),
    request_body = RconCommandRequest,
    responses(
        (status = OK, description = "The command's output", body = RconCommandResponse),
        (status = BAD_REQUEST, description = "Empty, too long or multi-line command", body = ErrorResponse),
        (status = FORBIDDEN, description = "Only admins can run commands that change something", body = ErrorResponse),
        (status = NOT_FOUND, description = "Server was not found", body = ErrorResponse),
        (status = SERVICE_UNAVAILABLE, description = "RCON isn't connected or didn't answer", body = ErrorResponse)
    )
)]
pub async fn post_rcon_command(
    State(state): State<Arc<AppState>>,
    Path(IdParams { id }): Path<IdParams>,
    Extension(claims): Extension<Claims>,
    AppJson(request): AppJson<RconCommandRequest>,
) -> Result<AppJson<RconCommandResponse>, ArsaError> {
    let command = validate_command(&request.command)?;
    if !is_read_only(command) {
        require_admin(&claims, "Only admins can run this command")?;
    }

    let output = run(&state, id, &claims, command).await?;
    Ok(AppJson(RconCommandResponse { output }))
}

#[utoipa::path(
    get,
    tag = "rcon",
    path = "/{id}/rcon/players",
    params(IdParams),
    responses(
        (status = OK, description = "The players on the server", body = Vec<RconPlayer>),
        (status = NOT_FOUND, description = "Server was not found", body = ErrorResponse),
        (status = SERVICE_UNAVAILABLE, description = "RCON isn't connected or didn't answer", body = ErrorResponse)
    )
)]
pub async fn get_rcon_players(
    State(state): State<Arc<AppState>>,
    Path(IdParams { id }): Path<IdParams>,
) -> Result<AppJson<Vec<RconPlayer>>, ArsaError> {
    let client = connected_client(&state, id).await?;
    let output = client.command("#players").await.map_err(unavailable)?;
    Ok(AppJson(parse_players(&output)))
}

#[utoipa::path(
    post,
    tag = "rcon",
    path = "/{id}/rcon/kick",
    params(IdParams),
    request_body = KickRequest,
    responses(
        (status = OK, description = "The server's answer", body = RconCommandResponse),
        (status = BAD_REQUEST, description = "Not a player number", body = ErrorResponse),
        (status = FORBIDDEN, description = "Only admins can kick players", body = ErrorResponse),
        (status = NOT_FOUND, description = "Server was not found", body = ErrorResponse),
        (status = SERVICE_UNAVAILABLE, description = "RCON isn't connected or didn't answer", body = ErrorResponse)
    )
)]
pub async fn post_rcon_kick(
    State(state): State<Arc<AppState>>,
    Path(IdParams { id }): Path<IdParams>,
    Extension(claims): Extension<Claims>,
    AppJson(request): AppJson<KickRequest>,
) -> Result<AppJson<RconCommandResponse>, ArsaError> {
    require_admin(&claims, "Only admins can kick players")?;
    let player_id = validate_player_id(&request.player_id)?;

    let output = run(&state, id, &claims, &format!("#kick {player_id}")).await?;
    Ok(AppJson(RconCommandResponse { output }))
}

#[utoipa::path(
    post,
    tag = "rcon",
    path = "/{id}/rcon/ban",
    params(IdParams),
    request_body = BanRequest,
    responses(
        (status = OK, description = "The server's answer", body = RconCommandResponse),
        (status = BAD_REQUEST, description = "Not a player number or id, or a multi-line or too long reason", body = ErrorResponse),
        (status = FORBIDDEN, description = "Only admins can ban players", body = ErrorResponse),
        (status = NOT_FOUND, description = "Server was not found", body = ErrorResponse),
        (status = SERVICE_UNAVAILABLE, description = "RCON isn't connected or didn't answer", body = ErrorResponse)
    )
)]
pub async fn post_rcon_ban(
    State(state): State<Arc<AppState>>,
    Path(IdParams { id }): Path<IdParams>,
    Extension(claims): Extension<Claims>,
    AppJson(request): AppJson<BanRequest>,
) -> Result<AppJson<RconCommandResponse>, ArsaError> {
    require_admin(&claims, "Only admins can ban players")?;
    let player_id = validate_player_id(&request.player_id)?;
    let reason = request.reason.as_deref().map(str::trim).unwrap_or_default();
    if reason.len() > MAX_REASON_LEN || reason.chars().any(char::is_control) {
        return Err(ArsaError::BadRequestMessage(format!(
            "The reason must be a single line of at most {MAX_REASON_LEN} characters"
        )));
    }

    let command = format!("#ban create {player_id} {} {reason}", request.duration_secs);
    let output = run(&state, id, &claims, command.trim_end()).await?;
    Ok(AppJson(RconCommandResponse { output }))
}

#[utoipa::path(
    post,
    tag = "rcon",
    path = "/{id}/rcon/unban",
    params(IdParams),
    request_body = UnbanRequest,
    responses(
        (status = OK, description = "The server's answer", body = RconCommandResponse),
        (status = BAD_REQUEST, description = "Not an identity id", body = ErrorResponse),
        (status = FORBIDDEN, description = "Only admins can lift bans", body = ErrorResponse),
        (status = NOT_FOUND, description = "Server was not found", body = ErrorResponse),
        (status = SERVICE_UNAVAILABLE, description = "RCON isn't connected or didn't answer", body = ErrorResponse)
    )
)]
pub async fn post_rcon_unban(
    State(state): State<Arc<AppState>>,
    Path(IdParams { id }): Path<IdParams>,
    Extension(claims): Extension<Claims>,
    AppJson(request): AppJson<UnbanRequest>,
) -> Result<AppJson<RconCommandResponse>, ArsaError> {
    require_admin(&claims, "Only admins can lift bans")?;
    let identity_id = validate_player_id(&request.identity_id)?;

    let output = run(&state, id, &claims, &format!("#ban remove {identity_id}")).await?;
    Ok(AppJson(RconCommandResponse { output }))
}

fn require_admin(claims: &Claims, message: &str) -> Result<(), ArsaError> {
    if claims.has_role(&AppConfig::get().admin_role) {
        Ok(())
    } else {
        Err(ArsaError::Forbidden(message.to_string()))
    }
}

/// A player number or identity id, and nothing else, so no other argument ends up in the command.
fn validate_player_id(player_id: &str) -> Result<&str, ArsaError> {
    let player_id = player_id.trim();
    if player_id.is_empty()
        || player_id.len() > 64
        || !player_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-')
    {
        return Err(ArsaError::BadRequestMessage(
            "Not a player number or id".to_string(),
        ));
    }
    Ok(player_id)
}

/// Logs and runs a command.
async fn run(
    state: &Arc<AppState>,
    id: Uuid,
    claims: &Claims,
    command: &str,
) -> Result<String, ArsaError> {
    let client = connected_client(state, id).await?;
    let _ = log_action_with_detail(
        state,
        LogAction::RconCommand,
        Some(id),
        Some(claims.get_user()),
        Some(command.to_string()),
    )
    .await;
    client.command(command).await.map_err(unavailable)
}

async fn connected_client(state: &Arc<AppState>, id: Uuid) -> Result<RconClient, ArsaError> {
    models::server::Entity::find_by_id(id)
        .one(&state.db)
        .await?
        .ok_or(ArsaError::NotFound)?;

    let client = match state.rcon.read().await.get(&id) {
        Some(session) => session.client().await,
        None => None,
    };
    client.ok_or_else(|| {
        ArsaError::ServiceUnavailable(
            "RCON isn't connected to this server. It may be stopped or still starting.".to_string(),
        )
    })
}

fn unavailable(err: crate::rcon::client::RconError) -> ArsaError {
    ArsaError::ServiceUnavailable(format!("RCON: {err}"))
}

fn validate_command(command: &str) -> Result<&str, ArsaError> {
    let command = command.trim();
    if command.is_empty() {
        return Err(ArsaError::BadRequestMessage("Empty command".to_string()));
    }
    if command.len() > MAX_COMMAND_LEN {
        return Err(ArsaError::BadRequestMessage(format!(
            "Commands can be at most {MAX_COMMAND_LEN} characters long"
        )));
    }
    if command.chars().any(char::is_control) {
        return Err(ArsaError::BadRequestMessage(
            "Commands must be a single line".to_string(),
        ));
    }
    Ok(command)
}

fn is_read_only(command: &str) -> bool {
    READ_ONLY_COMMANDS
        .iter()
        .any(|c| c.eq_ignore_ascii_case(command))
}

/// Reads the output of `#players`: a header line, then one `number ; uid ; name` line per player.
fn parse_players(output: &str) -> Vec<RconPlayer> {
    output
        .lines()
        .skip_while(|line| !line.starts_with("Players on server:"))
        .skip(1)
        .filter_map(|line| {
            let mut fields = line.splitn(3, ';').map(str::trim);
            let player_id = fields.next()?.to_string();
            let uid = fields.next()?.to_string();
            // Names may contain the separator, so the name is everything after the second one.
            let name = fields.next()?.to_string();
            (!player_id.is_empty()).then_some(RconPlayer {
                player_id,
                uid,
                name,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::{net::SocketAddr, sync::Arc};

    use axum::{
        Extension,
        extract::{Path, State},
    };
    use sea_orm::EntityTrait;
    use tokio::{net::UdpSocket, sync::mpsc};
    use uuid::Uuid;

    use super::{
        BanRequest, KickRequest, RconCommandRequest, RconPlayer, UnbanRequest, is_read_only,
        parse_players, post_rcon_ban, post_rcon_command, post_rcon_kick, post_rcon_unban,
        validate_command,
    };
    use crate::{
        AppState,
        models::{self, log::LogAction, requests::IdParams},
        rcon::{
            RconSession,
            client::{RconClient, Timing},
            protocol::tests::server_packet,
        },
        shared::{AppJson, ArsaError},
        test_support::{ACCESS_ROLE, ADMIN_ROLE, add_server, add_user, claims, init_config, state},
    };

    async fn command(
        state: &Arc<AppState>,
        id: Uuid,
        roles: &[&str],
        command: &str,
    ) -> Result<String, ArsaError> {
        post_rcon_command(
            State(state.clone()),
            Path(IdParams { id }),
            Extension(claims(roles)),
            AppJson(RconCommandRequest {
                command: command.to_string(),
            }),
        )
        .await
        .map(|AppJson(r)| r.output)
    }

    async fn kick(
        state: &Arc<AppState>,
        id: Uuid,
        roles: &[&str],
        player_id: &str,
    ) -> Result<String, ArsaError> {
        post_rcon_kick(
            State(state.clone()),
            Path(IdParams { id }),
            Extension(claims(roles)),
            AppJson(KickRequest {
                player_id: player_id.to_string(),
            }),
        )
        .await
        .map(|AppJson(r)| r.output)
    }

    async fn ban(
        state: &Arc<AppState>,
        id: Uuid,
        roles: &[&str],
        player_id: &str,
        duration_secs: u64,
        reason: Option<&str>,
    ) -> Result<String, ArsaError> {
        post_rcon_ban(
            State(state.clone()),
            Path(IdParams { id }),
            Extension(claims(roles)),
            AppJson(BanRequest {
                player_id: player_id.to_string(),
                duration_secs,
                reason: reason.map(str::to_string),
            }),
        )
        .await
        .map(|AppJson(r)| r.output)
    }

    async fn unban(
        state: &Arc<AppState>,
        id: Uuid,
        roles: &[&str],
        identity_id: &str,
    ) -> Result<String, ArsaError> {
        post_rcon_unban(
            State(state.clone()),
            Path(IdParams { id }),
            Extension(claims(roles)),
            AppJson(UnbanRequest {
                identity_id: identity_id.to_string(),
            }),
        )
        .await
        .map(|AppJson(r)| r.output)
    }

    /// An RCON server that accepts any password and answers every command with `ran <command>`.
    async fn echo_server() -> SocketAddr {
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let addr = socket.local_addr().unwrap();
        tokio::spawn(async move {
            let mut buf = [0u8; 1500];
            loop {
                let (n, from) = socket.recv_from(&mut buf).await.unwrap();
                let reply = match buf[7] {
                    0x00 => server_packet(0x00, &[1]),
                    0x01 => {
                        let mut p = vec![buf[8]];
                        if n > 9 {
                            p.extend_from_slice(b"ran ");
                            p.extend_from_slice(&buf[9..n]);
                        }
                        server_packet(0x01, &p)
                    }
                    _ => continue,
                };
                socket.send_to(&reply, from).await.unwrap();
            }
        });
        addr
    }

    async fn connect_session(state: &Arc<AppState>, id: Uuid) {
        let (tx, _rx) = mpsc::unbounded_channel();
        let client = RconClient::connect(echo_server().await, "pw", Timing::default(), tx)
            .await
            .unwrap();
        state
            .rcon
            .write()
            .await
            .insert(id, RconSession::with_client(client));
    }

    #[tokio::test]
    async fn only_admins_run_commands_that_change_something() {
        init_config();
        let state = state().await;
        let server = add_server(&state, "A", 2001, true).await;

        let result = command(&state, server.uuid, &[ACCESS_ROLE], "#kick 1").await;
        assert!(matches!(result, Err(ArsaError::Forbidden(_))), "{result:?}");
        let result = kick(&state, server.uuid, &[ACCESS_ROLE], "1").await;
        assert!(matches!(result, Err(ArsaError::Forbidden(_))), "{result:?}");
        let result = ban(&state, server.uuid, &[ACCESS_ROLE], "1", 0, None).await;
        assert!(matches!(result, Err(ArsaError::Forbidden(_))), "{result:?}");
        let result = unban(&state, server.uuid, &[ACCESS_ROLE], "abc").await;
        assert!(matches!(result, Err(ArsaError::Forbidden(_))), "{result:?}");
    }

    #[tokio::test]
    async fn ban_and_unban_build_the_commands() {
        init_config();
        let state = state().await;
        add_user(&state).await;
        let server = add_server(&state, "A", 2001, true).await;
        connect_session(&state, server.uuid).await;
        let uid = "4b6a8f2e-1c3d-4e5f-8a9b-0c1d2e3f4a5b";

        let output = ban(
            &state,
            server.uuid,
            &[ADMIN_ROLE],
            "3",
            3600,
            Some(" team killing "),
        )
        .await;
        assert_eq!(output.unwrap(), "ran #ban create 3 3600 team killing");
        let output = ban(&state, server.uuid, &[ADMIN_ROLE], uid, 0, None).await;
        assert_eq!(output.unwrap(), format!("ran #ban create {uid} 0"));
        let output = unban(&state, server.uuid, &[ADMIN_ROLE], uid).await;
        assert_eq!(output.unwrap(), format!("ran #ban remove {uid}"));

        let result = ban(&state, server.uuid, &[ADMIN_ROLE], "3 0", 0, None).await;
        assert!(
            matches!(result, Err(ArsaError::BadRequestMessage(_))),
            "{result:?}"
        );
        let result = ban(
            &state,
            server.uuid,
            &[ADMIN_ROLE],
            "3",
            0,
            Some("a\n#shutdown"),
        )
        .await;
        assert!(
            matches!(result, Err(ArsaError::BadRequestMessage(_))),
            "{result:?}"
        );
        let result = ban(
            &state,
            server.uuid,
            &[ADMIN_ROLE],
            "3",
            0,
            Some(&"x".repeat(201)),
        )
        .await;
        assert!(
            matches!(result, Err(ArsaError::BadRequestMessage(_))),
            "{result:?}"
        );
    }

    #[tokio::test]
    async fn everyone_may_list_players() {
        init_config();
        let state = state().await;
        let server = add_server(&state, "A", 2001, true).await;
        connect_session(&state, server.uuid).await;

        let output = command(&state, server.uuid, &[ACCESS_ROLE], "#players").await;
        assert_eq!(output.unwrap(), "ran #players");
    }

    #[tokio::test]
    async fn unavailable_without_a_connection() {
        init_config();
        let state = state().await;
        let server = add_server(&state, "A", 2001, false).await;

        let result = command(&state, server.uuid, &[ADMIN_ROLE], "#shutdown").await;
        assert!(
            matches!(result, Err(ArsaError::ServiceUnavailable(_))),
            "{result:?}"
        );
        let result = command(&state, Uuid::new_v4(), &[ADMIN_ROLE], "#players").await;
        assert!(matches!(result, Err(ArsaError::NotFound)), "{result:?}");
    }

    #[tokio::test]
    async fn kick_sends_only_the_player_number_and_is_logged() {
        init_config();
        let state = state().await;
        add_user(&state).await;
        let server = add_server(&state, "A", 2001, true).await;
        connect_session(&state, server.uuid).await;

        let result = kick(&state, server.uuid, &[ADMIN_ROLE], "3 ; #shutdown").await;
        assert!(
            matches!(result, Err(ArsaError::BadRequestMessage(_))),
            "{result:?}"
        );

        let output = kick(&state, server.uuid, &[ADMIN_ROLE], " 3 ").await;
        assert_eq!(output.unwrap(), "ran #kick 3");

        let logs = models::log::Entity::find().all(&state.db).await.unwrap();
        assert_eq!(logs.len(), 1, "only the command that ran is logged");
        assert_eq!(logs[0].action, LogAction::RconCommand);
        assert_eq!(logs[0].target, Some(server.uuid));
        assert_eq!(logs[0].actor_id.as_deref(), Some("test-user"));
        assert_eq!(logs[0].detail.as_deref(), Some("#kick 3"));
    }

    #[test]
    fn parses_the_player_list() {
        let output = "Players on server: [Player#] ; [Player UID] ; [Player Name]\n\
                      1 ; 4b6a8f2e-1c3d-4e5f-8a9b-0c1d2e3f4a5b ; Alpha\n\
                      12 ; 9f8e7d6c-5b4a-4321-8fed-cba987654321 ; Bravo ; with semicolon";
        assert_eq!(
            parse_players(output),
            [
                RconPlayer {
                    player_id: "1".to_string(),
                    uid: "4b6a8f2e-1c3d-4e5f-8a9b-0c1d2e3f4a5b".to_string(),
                    name: "Alpha".to_string(),
                },
                RconPlayer {
                    player_id: "12".to_string(),
                    uid: "9f8e7d6c-5b4a-4321-8fed-cba987654321".to_string(),
                    name: "Bravo ; with semicolon".to_string(),
                },
            ]
        );
    }

    #[test]
    fn empty_server_has_no_players() {
        assert_eq!(
            parse_players("Players on server: [Player#] ; [Player UID] ; [Player Name]"),
            []
        );
        assert_eq!(parse_players(""), []);
    }

    #[test]
    fn validates_commands() {
        assert_eq!(validate_command("  #players ").unwrap(), "#players");
        assert!(validate_command("   ").is_err());
        assert!(validate_command("#kick 1\n#shutdown").is_err());
        assert!(validate_command(&"x".repeat(513)).is_err());
    }

    #[test]
    fn only_the_player_list_is_read_only() {
        assert!(is_read_only("#players"));
        assert!(is_read_only("#PLAYERS"));
        assert!(!is_read_only("#players; #shutdown"));
        assert!(!is_read_only("#kick 1"));
        assert!(!is_read_only("#shutdown"));
    }
}

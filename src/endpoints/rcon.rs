//! RCON commands for a running server.
//!
//! The server's RCON runs with `admin` permission and ARSA is its only client, so ARSA decides
//! who may do what: users with the admin role can run any command, everyone else only read-only
//! ones. Every command sent through here is written to the action log.
//!
//! Reforger's ban list only holds identity id and name, so ARSA keeps its own record of the bans
//! it makes (see [`models::ban`]) and adds reason, duration and admin to the list's entries.

use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

use axum::{
    Extension,
    extract::{Path, State},
};
use chrono::{DateTime, Utc};
use sea_orm::{
    ActiveModelTrait, ActiveValue::Set, ColumnTrait, EntityTrait, QueryFilter, QueryOrder,
    sea_query::Expr,
};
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
/// The most pages of `#ban list` that are read. Each page takes the server about 350 ms.
const MAX_BAN_LIST_PAGES: usize = 50;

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

/// An entry of the server's ban list
#[derive(Debug, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct BanEntry {
    pub identity_id: String,
    /// The name the server lists the ban under
    pub name: String,
    /// What ARSA knows about the ban. Empty for bans made outside ARSA (in game, or by another tool).
    pub record: Option<BanRecord>,
}

/// ARSA's record of a ban it made
#[derive(Debug, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct BanRecord {
    pub reason: Option<String>,
    /// How long the ban lasts, 0 for good
    pub duration_secs: u64,
    pub banned_at: DateTime<Utc>,
    /// When the ban ends. Empty for permanent bans.
    pub expires_at: Option<DateTime<Utc>>,
    /// The name of the user who made the ban
    pub banned_by: Option<String>,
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
    let duration_secs = i64::try_from(request.duration_secs)
        .map_err(|_| ArsaError::BadRequestMessage("The ban is too long".to_string()))?;

    // `#ban create` takes the player's number, which says nothing once they are gone. Banning
    // kicks them, so find out who they are first.
    let client = connected_client(&state, id).await?;
    let players = parse_players(&client.command("#players").await.map_err(unavailable)?);
    let (identity_id, name) = identify(&state, &players, player_id).await?;

    let command = format!("#ban create {player_id} {} {reason}", request.duration_secs);
    let output = run_on(&state, &client, id, &claims, command.trim_end()).await?;

    if was_banned(&output) {
        let record = record_ban(
            &state,
            id,
            &claims,
            identity_id,
            name,
            (!reason.is_empty()).then(|| reason.to_string()),
            duration_secs,
        )
        .await;
        if let Err(err) = record {
            eprintln!("Could not record the ban on server {id}: {err:?}");
        }
    }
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

    if output.to_ascii_lowercase().contains("removed") {
        let removed = end_records(&state, id, identity_id, Some(claims.get_user())).await;
        if let Err(err) = removed {
            eprintln!("Could not mark the ban on server {id} lifted: {err:?}");
        }
    }
    Ok(AppJson(RconCommandResponse { output }))
}

#[utoipa::path(
    get,
    tag = "rcon",
    path = "/{id}/rcon/bans",
    params(IdParams),
    responses(
        (status = OK, description = "Every ban on the server, with ARSA's record of it where there is one", body = Vec<BanEntry>),
        (status = FORBIDDEN, description = "Only admins can see the ban list", body = ErrorResponse),
        (status = NOT_FOUND, description = "Server was not found", body = ErrorResponse),
        (status = SERVICE_UNAVAILABLE, description = "RCON isn't connected, didn't answer or answered something unexpected", body = ErrorResponse)
    )
)]
pub async fn get_rcon_bans(
    State(state): State<Arc<AppState>>,
    Path(IdParams { id }): Path<IdParams>,
    Extension(claims): Extension<Claims>,
) -> Result<AppJson<Vec<BanEntry>>, ArsaError> {
    require_admin(&claims, "Only admins can see the ban list")?;
    let client = connected_client(&state, id).await?;
    let list = read_ban_list(&client).await?;

    let records = models::ban::Entity::find()
        .filter(models::ban::Column::ServerId.eq(id))
        .filter(models::ban::Column::RemovedAt.is_null())
        .order_by_asc(models::ban::Column::BannedAt)
        .all(&state.db)
        .await?;

    // A ban that is no longer listed expired or was lifted outside ARSA. Only a list that was
    // read in full says so.
    if list.complete {
        let listed: HashSet<&str> = list
            .entries
            .iter()
            .map(|e| e.identity_id.as_str())
            .collect();
        for record in records
            .iter()
            .filter(|r| !listed.contains(r.identity_id.as_str()))
        {
            let mut record: models::ban::ActiveModel = record.clone().into();
            record.removed_at = Set(Some(Utc::now()));
            record.update(&state.db).await?;
        }
    }

    let admin_ids: HashSet<String> = records.iter().filter_map(|r| r.banned_by.clone()).collect();
    let admins: HashMap<String, String> = models::user::Entity::find()
        .filter(models::user::Column::Id.is_in(admin_ids))
        .all(&state.db)
        .await?
        .into_iter()
        .map(|u| (u.id, u.name))
        .collect();

    // Ordered by time, so the latest record of an identity wins
    let records: HashMap<&str, &models::ban::Model> = records
        .iter()
        .map(|r| (r.identity_id.as_str(), r))
        .collect();

    let entries = list
        .entries
        .into_iter()
        .map(|entry| {
            let record = records.get(entry.identity_id.as_str()).map(|r| BanRecord {
                reason: r.reason.clone(),
                duration_secs: r.duration_secs.max(0) as u64,
                banned_at: r.banned_at,
                expires_at: r.expires_at(),
                banned_by: r
                    .banned_by
                    .as_ref()
                    .map(|user| admins.get(user).unwrap_or(user).clone()),
            });
            BanEntry {
                identity_id: entry.identity_id,
                name: entry.name,
                record,
            }
        })
        .collect();
    Ok(AppJson(entries))
}

/// The identity id and name of the player to ban. `player_id` is a number from `#players`, or
/// already an identity id.
async fn identify(
    state: &Arc<AppState>,
    players: &[RconPlayer],
    player_id: &str,
) -> Result<(String, String), ArsaError> {
    if player_id.chars().all(|c| c.is_ascii_digit()) {
        return players
            .iter()
            .find(|p| p.player_id == player_id)
            .map(|p| (p.uid.clone(), p.name.clone()))
            .ok_or_else(|| {
                ArsaError::BadRequestMessage(format!(
                    "There is no player {player_id} on the server"
                ))
            });
    }

    if let Some(player) = players
        .iter()
        .find(|p| p.uid.eq_ignore_ascii_case(player_id))
    {
        return Ok((player.uid.clone(), player.name.clone()));
    }
    // Not online: the name they had when ARSA last saw them, if it did
    let known = match Uuid::parse_str(player_id) {
        Ok(uuid) => models::player::Entity::find_by_id(uuid)
            .one(&state.db)
            .await?
            .map(|p| p.name),
        Err(_) => None,
    };
    Ok((player_id.to_string(), known.unwrap_or_default()))
}

/// Reforger answers a ban with `Player '<name>' banned!`
fn was_banned(output: &str) -> bool {
    output
        .lines()
        .any(|line| line.trim().to_ascii_lowercase().ends_with("banned!"))
}

async fn record_ban(
    state: &Arc<AppState>,
    server_id: Uuid,
    claims: &Claims,
    identity_id: String,
    name: String,
    reason: Option<String>,
    duration_secs: i64,
) -> Result<(), ArsaError> {
    // A new ban replaces the one before
    end_records(state, server_id, &identity_id, Some(claims.get_user())).await?;
    models::ban::ActiveModel {
        id: Set(Uuid::new_v4()),
        server_id: Set(server_id),
        identity_id: Set(identity_id),
        name: Set(name),
        reason: Set(reason),
        duration_secs: Set(duration_secs),
        banned_at: Set(Utc::now()),
        banned_by: Set(Some(claims.get_user())),
        removed_at: Set(None),
        removed_by: Set(None),
    }
    .insert(&state.db)
    .await?;
    Ok(())
}

/// Marks the server's current records of a player's bans as removed.
async fn end_records(
    state: &Arc<AppState>,
    server_id: Uuid,
    identity_id: &str,
    removed_by: Option<String>,
) -> Result<(), ArsaError> {
    models::ban::Entity::update_many()
        .col_expr(models::ban::Column::RemovedAt, Expr::value(Utc::now()))
        .col_expr(models::ban::Column::RemovedBy, Expr::value(removed_by))
        .filter(models::ban::Column::ServerId.eq(server_id))
        .filter(models::ban::Column::IdentityId.eq(identity_id))
        .filter(models::ban::Column::RemovedAt.is_null())
        .exec(&state.db)
        .await?;
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
struct ListedBan {
    identity_id: String,
    name: String,
}

#[derive(Debug, PartialEq, Eq)]
struct BanListPage {
    total: usize,
    page: usize,
    pages: usize,
    entries: Vec<ListedBan>,
}

#[derive(Debug)]
struct BanList {
    entries: Vec<ListedBan>,
    /// Every page was read and the entries add up to the total the server named
    complete: bool,
}

/// Reads every page of `#ban list`.
async fn read_ban_list(client: &RconClient) -> Result<BanList, ArsaError> {
    let first = ban_list_page(client, "#ban list").await?;
    let BanListPage {
        total,
        pages,
        mut entries,
        ..
    } = first;

    let mut complete = pages <= MAX_BAN_LIST_PAGES;
    for page in 2..=pages.min(MAX_BAN_LIST_PAGES) {
        let next = ban_list_page(client, &format!("#ban list {page}")).await?;
        if next.page != page {
            complete = false;
            break;
        }
        entries.extend(next.entries);
    }

    let mut seen = HashSet::new();
    entries.retain(|e| seen.insert(e.identity_id.clone()));
    complete &= entries.len() == total;
    Ok(BanList { entries, complete })
}

async fn ban_list_page(client: &RconClient, command: &str) -> Result<BanListPage, ArsaError> {
    let output = client.command(command).await.map_err(unavailable)?;
    parse_ban_list(&output).ok_or_else(|| {
        ArsaError::ServiceUnavailable(format!(
            "RCON: unexpected answer to {command}: {}",
            output.trim()
        ))
    })
}

/// Reads a page of `#ban list`:
///
/// ```text
/// Total bans: 1 | Page: 1/1
/// - Identity Id | Banned name
/// - b2276213-36cd-4e24-8c75-ccd0f1753019 | Willard
/// ```
///
/// or `Server has no bans to list.`
fn parse_ban_list(output: &str) -> Option<BanListPage> {
    lazy_static::lazy_static! {
        static ref HEADER: regex::Regex =
            regex::Regex::new(r"Total bans:\s*(\d+)\s*\|\s*Page:\s*(\d+)\s*/\s*(\d+)").unwrap();
    }

    if output.contains("has no bans") {
        return Some(BanListPage {
            total: 0,
            page: 1,
            pages: 0,
            entries: Vec::new(),
        });
    }

    let header = HEADER.captures(output)?;
    let number = |i: usize| header[i].parse::<usize>().ok();
    let entries = output
        .lines()
        .filter_map(|line| {
            // Identity ids have no `|`, names may
            let (identity_id, name) = line.trim().strip_prefix('-')?.split_once('|')?;
            let identity_id = identity_id.trim();
            (!identity_id.is_empty() && !identity_id.eq_ignore_ascii_case("Identity Id")).then(
                || ListedBan {
                    identity_id: identity_id.to_string(),
                    name: name.trim().to_string(),
                },
            )
        })
        .collect();
    Some(BanListPage {
        total: number(1)?,
        page: number(2)?,
        pages: number(3)?,
        entries,
    })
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
    run_on(state, &client, id, claims, command).await
}

async fn run_on(
    state: &Arc<AppState>,
    client: &RconClient,
    id: Uuid,
    claims: &Claims,
    command: &str,
) -> Result<String, ArsaError> {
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
    use std::{
        net::SocketAddr,
        sync::{Arc, Mutex},
    };

    use axum::{
        Extension,
        extract::{Path, State},
    };
    use chrono::Utc;
    use sea_orm::{ActiveModelTrait, ActiveValue::Set, EntityTrait};
    use tokio::{net::UdpSocket, sync::mpsc};
    use uuid::Uuid;

    use super::{
        BanEntry, BanListPage, BanRequest, KickRequest, ListedBan, RconCommandRequest, RconPlayer,
        UnbanRequest, get_rcon_bans, is_read_only, parse_ban_list, parse_players, post_rcon_ban,
        post_rcon_command, post_rcon_kick, post_rcon_unban, validate_command,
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

    async fn bans(
        state: &Arc<AppState>,
        id: Uuid,
        roles: &[&str],
    ) -> Result<Vec<BanEntry>, ArsaError> {
        get_rcon_bans(
            State(state.clone()),
            Path(IdParams { id }),
            Extension(claims(roles)),
        )
        .await
        .map(|AppJson(r)| r)
    }

    /// An RCON server that accepts any password and answers each command with what `answer`
    /// returns for it.
    async fn scripted_server(answer: impl Fn(&str) -> String + Send + 'static) -> SocketAddr {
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
                            let command = String::from_utf8_lossy(&buf[9..n]);
                            p.extend_from_slice(answer(&command).as_bytes());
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

    /// An RCON server that answers every command with `ran <command>`.
    async fn echo_server() -> SocketAddr {
        scripted_server(|command| format!("ran {command}")).await
    }

    const ALPHA: &str = "4b6a8f2e-1c3d-4e5f-8a9b-0c1d2e3f4a5b";
    const BRAVO: &str = "9f8e7d6c-5b4a-4321-8fed-cba987654321";

    /// Plays a Reforger server: answers `#players`, `#ban create`, `#ban remove` and `#ban list`
    /// the way Reforger 1.9 does, with `page_size` bans per page.
    #[derive(Default)]
    struct FakeReforger {
        players: Vec<(String, String, String)>,
        bans: Vec<(String, String)>,
        page_size: usize,
        commands: Vec<String>,
    }

    impl FakeReforger {
        fn answer(&mut self, command: &str) -> String {
            self.commands.push(command.to_string());
            let args: Vec<&str> = command.split_whitespace().collect();
            match args.as_slice() {
                ["#players"] => {
                    let mut out =
                        "Players on server: [Player#] ; [Player UID] ; [Player Name]".to_string();
                    for (number, uid, name) in &self.players {
                        out.push_str(&format!("\n{number} ; {uid} ; {name}"));
                    }
                    out
                }
                ["#ban", "create", who, ..] => {
                    let player = self
                        .players
                        .iter()
                        .position(|(number, uid, _)| number == who || uid == who);
                    match player {
                        Some(i) => {
                            let (_, uid, name) = self.players.remove(i);
                            self.bans.retain(|(id, _)| *id != uid);
                            self.bans.push((uid, name.clone()));
                            format!("Player '{name}' banned!")
                        }
                        // An identity id bans players who aren't on the server
                        None if who.contains('-') => {
                            self.bans.retain(|(id, _)| id != who);
                            self.bans.push((who.to_string(), who.to_string()));
                            format!("Player '{who}' banned!")
                        }
                        None => "Player not found".to_string(),
                    }
                }
                ["#ban", "remove", id] => {
                    self.bans.retain(|(uid, _)| uid != id);
                    "Ban removed!".to_string()
                }
                ["#ban", "list", rest @ ..] => {
                    if self.bans.is_empty() {
                        return "Server has no bans to list.".to_string();
                    }
                    let page: usize = rest.first().map_or(1, |p| p.parse().unwrap());
                    let pages = self.bans.len().div_ceil(self.page_size);
                    let mut out = format!(
                        "Total bans: {} | Page: {page}/{pages}\n- Identity Id | Banned name",
                        self.bans.len()
                    );
                    for (uid, name) in self
                        .bans
                        .iter()
                        .skip((page - 1) * self.page_size)
                        .take(self.page_size)
                    {
                        out.push_str(&format!("\n- {uid} | {name}"));
                    }
                    out
                }
                _ => format!("ran {command}"),
            }
        }
    }

    async fn connect_fake(
        state: &Arc<AppState>,
        id: Uuid,
        page_size: usize,
    ) -> Arc<Mutex<FakeReforger>> {
        let fake = Arc::new(Mutex::new(FakeReforger {
            players: vec![
                ("1".to_string(), ALPHA.to_string(), "Alpha".to_string()),
                (
                    "2".to_string(),
                    BRAVO.to_string(),
                    "Bravo | the second".to_string(),
                ),
            ],
            page_size,
            ..Default::default()
        }));
        let server_fake = fake.clone();
        let addr =
            scripted_server(move |command| server_fake.lock().unwrap().answer(command)).await;
        let (tx, _rx) = mpsc::unbounded_channel();
        let client = RconClient::connect(addr, "pw", Timing::default(), tx)
            .await
            .unwrap();
        state
            .rcon
            .write()
            .await
            .insert(id, RconSession::with_client(client));
        fake
    }

    async fn ban_records(state: &Arc<AppState>) -> Vec<models::ban::Model> {
        models::ban::Entity::find().all(&state.db).await.unwrap()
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
        let fake = connect_fake(&state, server.uuid, 10).await;

        let output = ban(
            &state,
            server.uuid,
            &[ADMIN_ROLE],
            "1",
            3600,
            Some(" team killing "),
        )
        .await;
        assert_eq!(output.unwrap(), "Player 'Alpha' banned!");
        let output = ban(&state, server.uuid, &[ADMIN_ROLE], BRAVO, 0, None).await;
        assert_eq!(output.unwrap(), "Player 'Bravo | the second' banned!");
        let output = unban(&state, server.uuid, &[ADMIN_ROLE], BRAVO).await;
        assert_eq!(output.unwrap(), "Ban removed!");
        assert_eq!(
            fake.lock().unwrap().commands,
            [
                "#players".to_string(),
                "#ban create 1 3600 team killing".to_string(),
                "#players".to_string(),
                format!("#ban create {BRAVO} 0"),
                format!("#ban remove {BRAVO}"),
            ]
        );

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
    async fn bans_are_recorded_and_shown_in_the_ban_list() {
        init_config();
        let state = state().await;
        add_user(&state).await;
        let server = add_server(&state, "A", 2001, true).await;
        let fake = connect_fake(&state, server.uuid, 10).await;

        assert_eq!(bans(&state, server.uuid, &[ADMIN_ROLE]).await.unwrap(), []);

        ban(&state, server.uuid, &[ADMIN_ROLE], "1", 86_400, Some("lol"))
            .await
            .unwrap();
        // Made in game, so ARSA has no record of it
        fake.lock().unwrap().bans.push((
            "c0ffee00-0000-4000-8000-000000000000".to_string(),
            "Charlie".to_string(),
        ));

        let list = bans(&state, server.uuid, &[ADMIN_ROLE]).await.unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].identity_id, ALPHA);
        assert_eq!(list[0].name, "Alpha");
        let record = list[0].record.as_ref().expect("ARSA made this ban");
        assert_eq!(record.reason.as_deref(), Some("lol"));
        assert_eq!(record.duration_secs, 86_400);
        assert_eq!(record.banned_by.as_deref(), Some("Test User"));
        assert_eq!(
            record.expires_at,
            Some(record.banned_at + chrono::TimeDelta::seconds(86_400))
        );
        assert!((Utc::now() - record.banned_at).num_seconds() < 5);
        assert_eq!(list[1].name, "Charlie");
        assert_eq!(list[1].record, None);

        let records = ban_records(&state).await;
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].server_id, server.uuid);
        assert_eq!(records[0].identity_id, ALPHA);
        assert_eq!(records[0].name, "Alpha");
        assert_eq!(records[0].banned_by.as_deref(), Some("test-user"));

        unban(&state, server.uuid, &[ADMIN_ROLE], ALPHA)
            .await
            .unwrap();
        let records = ban_records(&state).await;
        assert!(records[0].removed_at.is_some());
        assert_eq!(records[0].removed_by.as_deref(), Some("test-user"));
        let list = bans(&state, server.uuid, &[ADMIN_ROLE]).await.unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].name, "Charlie");
    }

    #[tokio::test]
    async fn a_permanent_ban_by_identity_id_has_no_expiry_and_replaces_the_one_before() {
        init_config();
        let state = state().await;
        add_user(&state).await;
        let server = add_server(&state, "A", 2001, true).await;
        connect_fake(&state, server.uuid, 10).await;

        ban(&state, server.uuid, &[ADMIN_ROLE], "2", 60, Some("first"))
            .await
            .unwrap();
        // Bravo is off the server now, so the new ban goes by identity id
        ban(&state, server.uuid, &[ADMIN_ROLE], BRAVO, 0, None)
            .await
            .unwrap();

        let list = bans(&state, server.uuid, &[ADMIN_ROLE]).await.unwrap();
        assert_eq!(list.len(), 1);
        let record = list[0].record.as_ref().unwrap();
        assert_eq!(record.reason, None);
        assert_eq!(record.duration_secs, 0);
        assert_eq!(record.expires_at, None);
        let records = ban_records(&state).await;
        assert_eq!(records.len(), 2);
        assert_eq!(records.iter().filter(|r| r.removed_at.is_none()).count(), 1);
    }

    #[tokio::test]
    async fn banning_a_player_who_is_not_on_the_server_sends_nothing() {
        init_config();
        let state = state().await;
        add_user(&state).await;
        let server = add_server(&state, "A", 2001, true).await;
        let fake = connect_fake(&state, server.uuid, 10).await;

        let result = ban(&state, server.uuid, &[ADMIN_ROLE], "7", 60, None).await;
        assert!(
            matches!(result, Err(ArsaError::BadRequestMessage(_))),
            "{result:?}"
        );
        assert_eq!(fake.lock().unwrap().commands, ["#players"]);
        assert!(ban_records(&state).await.is_empty());
    }

    #[tokio::test]
    async fn an_offline_player_is_banned_under_the_name_arsa_last_saw() {
        init_config();
        let state = state().await;
        add_user(&state).await;
        let server = add_server(&state, "A", 2001, true).await;
        connect_fake(&state, server.uuid, 10).await;
        let delta = "d0d0d0d0-1111-4222-8333-444444444444";
        models::player::ActiveModel {
            uuid: Set(delta.parse().unwrap()),
            name: Set("Delta".to_string()),
        }
        .insert(&state.db)
        .await
        .unwrap();

        ban(&state, server.uuid, &[ADMIN_ROLE], delta, 0, Some("away"))
            .await
            .unwrap();
        ban(
            &state,
            server.uuid,
            &[ADMIN_ROLE],
            "e0e0e0e0-1111-4222-8333-444444444444",
            0,
            None,
        )
        .await
        .unwrap();

        let records = ban_records(&state).await;
        let name_of = |id: &str| {
            records
                .iter()
                .find(|r| r.identity_id == id)
                .unwrap()
                .name
                .clone()
        };
        assert_eq!(name_of(delta), "Delta");
        assert_eq!(name_of("e0e0e0e0-1111-4222-8333-444444444444"), "");
    }

    #[tokio::test]
    async fn the_ban_list_is_read_page_by_page() {
        init_config();
        let state = state().await;
        add_user(&state).await;
        let server = add_server(&state, "A", 2001, true).await;
        let fake = connect_fake(&state, server.uuid, 2).await;
        {
            let mut f = fake.lock().unwrap();
            for i in 0..5 {
                f.bans.push((
                    format!("00000000-0000-4000-8000-00000000000{i}"),
                    format!("P{i}"),
                ));
            }
        }

        let list = bans(&state, server.uuid, &[ADMIN_ROLE]).await.unwrap();
        let names: Vec<&str> = list.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["P0", "P1", "P2", "P3", "P4"]);
        assert_eq!(
            fake.lock().unwrap().commands,
            ["#ban list", "#ban list 2", "#ban list 3"]
        );
    }

    #[tokio::test]
    async fn records_of_bans_gone_from_the_list_are_ended() {
        init_config();
        let state = state().await;
        add_user(&state).await;
        let server = add_server(&state, "A", 2001, true).await;
        let fake = connect_fake(&state, server.uuid, 10).await;

        ban(&state, server.uuid, &[ADMIN_ROLE], "1", 60, None)
            .await
            .unwrap();
        // Expired, or lifted in game
        fake.lock().unwrap().bans.clear();

        assert_eq!(bans(&state, server.uuid, &[ADMIN_ROLE]).await.unwrap(), []);
        let records = ban_records(&state).await;
        assert!(records[0].removed_at.is_some());
        assert_eq!(records[0].removed_by, None);
    }

    #[tokio::test]
    async fn only_admins_see_the_ban_list() {
        init_config();
        let state = state().await;
        let server = add_server(&state, "A", 2001, true).await;
        let fake = connect_fake(&state, server.uuid, 10).await;

        let result = bans(&state, server.uuid, &[ACCESS_ROLE]).await;
        assert!(matches!(result, Err(ArsaError::Forbidden(_))), "{result:?}");
        assert!(fake.lock().unwrap().commands.is_empty());
    }

    #[test]
    fn parses_the_ban_list() {
        let output = "Total bans: 3 | Page: 2/2\n\
                      - Identity Id | Banned name\n\
                      - b2276213-36cd-4e24-8c75-ccd0f1753019 | Willard\n\
                      - 9f8e7d6c-5b4a-4321-8fed-cba987654321 | Bravo | the second";
        assert_eq!(
            parse_ban_list(output),
            Some(BanListPage {
                total: 3,
                page: 2,
                pages: 2,
                entries: vec![
                    ListedBan {
                        identity_id: "b2276213-36cd-4e24-8c75-ccd0f1753019".to_string(),
                        name: "Willard".to_string(),
                    },
                    ListedBan {
                        identity_id: "9f8e7d6c-5b4a-4321-8fed-cba987654321".to_string(),
                        name: "Bravo | the second".to_string(),
                    },
                ],
            })
        );
        assert_eq!(
            parse_ban_list("Server has no bans to list.").map(|p| p.entries.len()),
            Some(0)
        );
        assert_eq!(parse_ban_list("Unknown command"), None);
        assert_eq!(parse_ban_list(""), None);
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

use axum::{
    Extension,
    extract::{Json, Path, Query, State},
};
use bollard::{
    models::{
        ContainerCreateBody, ContainerStateStatusEnum, ContainerStatsResponse, EndpointSettings,
        HostConfig, Mount, MountType, NetworkingConfig, PortBinding,
    },
    query_parameters::{
        CreateContainerOptionsBuilder, InspectContainerOptionsBuilder,
        RemoveContainerOptionsBuilder, StatsOptionsBuilder,
    },
};
use chrono::DateTime;
use fs_extra::dir::get_size;
use futures::StreamExt;
use regex::Regex;
use sea_orm::{
    ActiveModelTrait,
    ActiveValue::Set,
    DeriveActiveEnum, EntityTrait, EnumIter,
    entity::prelude::StringLen,
    prelude::Uuid,
    sea_query::{self},
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::{HashMap, HashSet},
    env, format,
    path::{Component, PathBuf},
    sync::{Arc, LazyLock},
};
use tokio::{
    fs::{self, File},
    io::{AsyncBufReadExt, AsyncReadExt, AsyncSeekExt, BufReader, SeekFrom},
};
use utoipa::{IntoParams, ToSchema};

use crate::{
    AppState,
    config::AppConfig,
    endpoints::port_group::{
        find_port_conflicts, not_a_port_group_error, port_conflict_error, ports_allowed,
        require_allowed_ports, server_host_ports,
    },
    models::{self, log::LogAction, player, port_group::PublishedPorts, requests::*, responses::*},
    server_query::LiveStatus,
    shared::{
        AppJson,
        ArsaError::{self, BadRequest},
        harden_ars_host_config, log_action,
    },
};

#[derive(
    Debug,
    Default,
    Clone,
    Copy,
    Deserialize,
    Serialize,
    ToSchema,
    Eq,
    PartialEq,
    EnumIter,
    DeriveActiveEnum,
)]
#[sea_orm(rs_type = "String", db_type = "String(StringLen::None)")]
pub enum Branch {
    #[default]
    #[sea_orm(string_value = "stable")]
    #[serde(rename = "stable")]
    Stable,
    #[sea_orm(string_value = "experimental")]
    #[serde(rename = "experimental")]
    Experimental,
}

#[derive(IntoParams, Deserialize)]
#[into_params(parameter_in = Query)]
pub struct LogFileQuery {
    /// Byte offset to read from (the `offset` returned by the previous request).
    /// Omit to read the whole file.
    pub offset: Option<u64>,
    /// The `head` returned by the previous request. When the start of the file no
    /// longer matches it, the file was replaced and is read from the start again.
    pub head: Option<String>,
}

#[derive(IntoParams, Deserialize)]
pub struct BranchParams {
    /// Branch to pull
    #[param(example = "stable")]
    pub branch: Branch,
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct ListScenariosResponse {
    pub branch: Branch,
    pub scenarios: Vec<ScenarioEntry>,
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct ScenarioEntry {
    pub path: String,
    pub name: String,
}

async fn get_config_json_path(uuid: &Uuid) -> Result<PathBuf, ArsaError> {
    Ok(get_config_path(uuid).await?.join("config.json"))
}

async fn get_config_path(uuid: &Uuid) -> Result<PathBuf, ArsaError> {
    Ok(get_server_path(uuid).await?.join("config"))
}

async fn get_crash_log_path(uuid: &Uuid) -> Result<PathBuf, ArsaError> {
    Ok(get_log_path(uuid).await?.join("CrashReports.log"))
}

async fn get_logs_path(
    uuid: &Uuid,
    log: Option<String>,
    log_type: Option<LogType>,
) -> Result<PathBuf, ArsaError> {
    let mut server_path = get_log_path(uuid).await?;

    if let Some(log) = log {
        server_path = server_path.join(log);
        if let Some(log_type) = log_type {
            server_path = server_path.join(serde_json::to_string(&log_type)?.trim_matches('"'));
        }
    }

    Ok(server_path)
}

pub async fn get_addon_download_dir() -> Result<PathBuf, ArsaError> {
    let mut addon_dir = get_ars_path();

    if addon_dir.is_relative() {
        addon_dir = fs::canonicalize(addon_dir).await?;
    }

    addon_dir = addon_dir.join("repo");

    Ok(addon_dir)
}

async fn get_log_path(uuid: &Uuid) -> Result<PathBuf, ArsaError> {
    Ok(get_profiles_path(uuid).await?.join("logs"))
}

async fn get_profiles_path(uuid: &Uuid) -> Result<PathBuf, ArsaError> {
    Ok(get_server_path(uuid).await?.join("profiles"))
}

async fn get_profile_path(uuid: &Uuid) -> Result<PathBuf, ArsaError> {
    Ok(get_profiles_path(uuid).await?.join("profile"))
}

async fn get_profile_file_path(uuid: &Uuid, user_input: &str) -> Result<PathBuf, ArsaError> {
    let profile_path = get_profile_path(uuid).await?;

    let profile_path = profile_path
        .canonicalize()
        .map_err(|_| ArsaError::BadRequest)?;

    // Strip any leading slash so the user can't anchor to root
    let trimmed = user_input.trim_start_matches('/');

    // Reject obviously suspicious components before touching the FS
    let requested = std::path::Path::new(trimmed);
    for component in requested.components() {
        match component {
            Component::Normal(_) => {}          // fine
            Component::CurDir => {}             // "." – harmless, skip
            Component::ParentDir |              // ".." – escape attempt
            Component::RootDir |               // absolute anchor
            Component::Prefix(_) => return Err(BadRequest), // Windows drive letters
        }
    }

    // Build the candidate path and canonicalize it (resolves symlinks too)
    let candidate = profile_path.join(trimmed);
    let resolved = candidate
        .canonicalize()
        .map_err(|_| ArsaError::BadRequest)?;

    // The critical check: resolved path must still be inside base
    if resolved.starts_with(&profile_path) {
        Ok(resolved)
    } else {
        Err(BadRequest)
    }
}

pub(crate) async fn get_addons_path(uuid: &Uuid) -> Result<PathBuf, ArsaError> {
    Ok(get_profiles_path(uuid).await?.join("addons"))
}

pub(crate) async fn get_server_path(uuid: &Uuid) -> Result<PathBuf, ArsaError> {
    Ok(get_base_path().await?.join(uuid.to_string()))
}

pub async fn get_base_path() -> Result<PathBuf, ArsaError> {
    let mut base_path = get_ars_path();

    if base_path.is_relative() {
        base_path = fs::canonicalize(base_path).await?;
    }

    base_path = base_path.join("servers");

    Ok(base_path)
}

pub fn get_ars_path() -> PathBuf {
    PathBuf::from(env::var("ARSA_BASE_PATH").unwrap_or("./ars".to_string()))
}

#[utoipa::path(
    get,
    tag = "server",
    path = "/{id}/logs",
    params(IdParams),
    responses(
        (status = OK, description = "List of logs", body = ResultLogs),
        (status = NOT_FOUND, description = "Server was not found", body = ErrorResponse)
    )
)]
pub async fn get_logs(
    State(state): State<Arc<AppState>>,
    Path(IdParams { id }): Path<IdParams>,
) -> Result<AppJson<ResultLogs>, ArsaError> {
    let _ = models::server::Entity::find_by_id(id)
        .one(&state.db)
        .await?
        .ok_or(ArsaError::NotFound)?;

    let mut result_logs = ResultLogs {
        success: false,
        contains_crash_report_log: false,
        logs: vec![],
    };

    let logs_dir = get_log_path(&id).await?;
    if !logs_dir.exists() {
        return Ok(AppJson(result_logs));
    }

    let log_dir = logs_dir.read_dir()?;

    for entry in log_dir.flatten() {
        let entry_path = entry.path();
        let entry_name = entry_path
            .file_name()
            .and_then(|x| x.to_os_string().into_string().ok())
            .unwrap_or_default();

        let log = Log {
            dir: entry_name,
            contains_console_log: entry_path.join("console.log").exists(),
            contains_script_log: entry_path.join("script.log").exists(),
            contains_error_log: entry_path.join("error.log").exists(),
            contains_crash_log: entry_path.join("crash.log").exists(),
        };
        result_logs.logs.push(log);
    }

    if logs_dir.join("CrashReports.log").exists() {
        result_logs.contains_crash_report_log = true;
    }

    result_logs.success = true;

    Ok(AppJson(result_logs))
}

/// How many bytes at the start of a log file identify it (see [`read_log_from_offset`]).
const LOG_HEAD_LEN: u64 = 256;

/// FNV-1a: a small hash that, unlike `DefaultHasher`, is stable across builds, so a
/// `head` stays valid when the backend restarts between polls.
fn fnv1a(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |hash, &byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
    })
}

/// Fingerprint the first bytes of the file as `"<length>:<hash>"`.
async fn log_head(file: &mut File, len: u64) -> std::io::Result<String> {
    let head_len = len.min(LOG_HEAD_LEN);
    let mut bytes = vec![0; head_len as usize];
    file.seek(SeekFrom::Start(0)).await?;
    file.read_exact(&mut bytes).await?;
    Ok(format!("{head_len}:{:016x}", fnv1a(&bytes)))
}

/// Does the start of the file still match a `head` from an earlier read?
async fn head_matches(file: &mut File, len: u64, head: &str) -> std::io::Result<bool> {
    let Some(head_len) = head
        .split_once(':')
        .and_then(|(n, _)| n.parse::<u64>().ok())
    else {
        return Ok(false);
    };
    if head_len > len || head_len > LOG_HEAD_LEN {
        return Ok(false);
    }
    Ok(log_head(file, head_len).await? == head)
}

/// Length of `bytes` without an incomplete UTF-8 sequence at the very end (the writer
/// is mid-character). Invalid bytes earlier on do not matter: they are decoded lossily.
fn complete_utf8_len(bytes: &[u8]) -> usize {
    // A sequence is at most 4 bytes, so its lead byte is among the last 4.
    let window_start = bytes.len().saturating_sub(4);
    let lead = bytes[window_start..]
        .iter()
        .rposition(|&byte| byte & 0b1100_0000 != 0b1000_0000)
        .map(|i| window_start + i);
    match lead.map(|i| (i, std::str::from_utf8(&bytes[i..]))) {
        Some((i, Err(err))) if err.valid_up_to() == 0 && err.error_len().is_none() => i,
        _ => bytes.len(),
    }
}

/// Read `path` starting at byte `offset` (or from the start when `None`).
///
/// The file was truncated or replaced when the offset is past its end, or when its
/// first bytes no longer match `head`. Then the whole file is returned with `reset`
/// set. An incomplete UTF-8 sequence at the end (the writer is mid-character) is left
/// out and picked up by the next call.
async fn read_log_from_offset(
    path: &std::path::Path,
    offset: Option<u64>,
    head: Option<&str>,
) -> std::io::Result<LogFileChunkResponse> {
    let mut file = File::open(path).await?;
    let len = file.metadata().await?.len();

    let reset = match (offset, head) {
        (None, _) => false,
        (Some(offset), _) if offset > len => true,
        (Some(_), Some(head)) => !head_matches(&mut file, len, head).await?,
        (Some(_), None) => false,
    };
    let start = offset.filter(|_| !reset).unwrap_or(0);
    let head = log_head(&mut file, len).await?;

    if start == len {
        return Ok(LogFileChunkResponse {
            file_content: String::new(),
            offset: len,
            reset,
            head,
        });
    }

    file.seek(SeekFrom::Start(start)).await?;
    let mut bytes = Vec::with_capacity((len - start) as usize);
    file.read_to_end(&mut bytes).await?;

    let used = complete_utf8_len(&bytes);

    Ok(LogFileChunkResponse {
        file_content: String::from_utf8_lossy(&bytes[..used]).into_owned(),
        offset: start + used as u64,
        reset,
        head,
    })
}

#[utoipa::path(
    get,
    tag = "server",
    path = "/{id}/logs/{log}/{log_type}",
    // Tuple form so utoipa merges these with the params it infers from the `Path` tuple extractor.
    params(
        ("id" = Uuid, Path, description = "Id of the server", example = "f30b8424-28d6-4b0a-9348-9f05327fa886"),
        ("log" = String, Path, description = "Log folder name", example = "profileDir"),
        ("log_type" = LogType, Path, description = "Log file type", example = "console.log"),
        LogFileQuery,
    ),
    responses(
        (status = OK, description = "Log file content", body = LogFileChunkResponse),
        (status = NOT_FOUND, description = "Server or log was not found", body = ErrorResponse),
        (status = BAD_REQUEST, description = "Invalid log directory name", body = ErrorResponse)
    )
)]
pub async fn get_log_file(
    State(state): State<Arc<AppState>>,
    Path((id, log, log_type)): Path<(Uuid, String, LogType)>,
    Query(LogFileQuery { offset, head }): Query<LogFileQuery>,
) -> Result<AppJson<LogFileChunkResponse>, ArsaError> {
    let _ = models::server::Entity::find_by_id(id)
        .one(&state.db)
        .await?
        .ok_or(ArsaError::NotFound)?;

    if !LOG_DIR_NAME_REGEX.is_match(&log) {
        return Err(ArsaError::BadRequest);
    }

    let log_path = get_logs_path(&id, Some(log), Some(log_type)).await?;

    Ok(AppJson(
        read_log_from_offset(&log_path, offset, head.as_deref()).await?,
    ))
}

#[utoipa::path(
    get,
    tag = "server",
    path = "/{id}/crash-reports-log",
    params(IdParams),
    responses(
        (status = OK, description = "Crash reports log content", body = FileContentResponse),
        (status = NOT_FOUND, description = "Server or log was not found", body = ErrorResponse)
    )
)]
pub async fn get_crash_log(
    State(state): State<Arc<AppState>>,
    Path(IdParams { id }): Path<IdParams>,
) -> Result<AppJson<FileContentResponse>, ArsaError> {
    let _ = models::server::Entity::find_by_id(id)
        .one(&state.db)
        .await?
        .ok_or(ArsaError::NotFound)?;

    let crash_report_path = get_crash_log_path(&id).await?;

    if !crash_report_path.is_file() {
        return Err(ArsaError::NotFound);
    }

    let crash_report_content = fs::read_to_string(crash_report_path).await?;

    Ok(AppJson(FileContentResponse {
        file_content: crash_report_content,
    }))
}

#[utoipa::path(
    delete,
    path = "/{id}/logs/{log}",
    tag = "server",
    // Tuple form so utoipa merges these with the params it infers from the `Path` tuple extractor.
    params(
        ("id" = Uuid, Path, description = "Id of the server", example = "f30b8424-28d6-4b0a-9348-9f05327fa886"),
        ("log" = String, Path, description = "Log folder name", example = "profileDir"),
    ),
    responses(
        (status = OK, description = "The log was deleted", body = SuccessResponse),
        (status = NOT_FOUND, description = "Server or log was not found", body = ErrorResponse),
        (status = BAD_REQUEST, description = "Invalid log directory name", body = ErrorResponse)
    )
)]
pub async fn delete_log(
    State(state): State<Arc<AppState>>,
    Path((uuid, log)): Path<(Uuid, String)>,
    Extension(claims): Extension<super::auth::Claims>,
) -> Result<AppJson<SuccessResponse>, ArsaError> {
    let _ = models::server::Entity::find_by_id(uuid)
        .one(&state.db)
        .await?
        .ok_or(ArsaError::NotFound)?;

    if !LOG_DIR_NAME_REGEX.is_match(&log) {
        return Err(ArsaError::BadRequest);
    }

    let log_path = get_logs_path(&uuid, Some(log), None).await?;

    if !log_path.exists() || !log_path.is_dir() {
        return Err(ArsaError::NotFound);
    }

    fs::remove_dir_all(log_path).await?;

    let _ = log_action(
        &state,
        LogAction::ServerLogDeleted,
        Some(uuid),
        Some(claims.get_user()),
    )
    .await;

    Ok(AppJson(SuccessResponse { success: true }))
}

#[utoipa::path(
    get,
    tag = "server",
    path = "/known-players",
    responses(
        (status = OK, description = "List of known players", body = Vec<PlayerIdentityId>),
        (status = NOT_FOUND, description = "Server was not found", body = ErrorResponse)
    )
)]
pub async fn get_player_log(
    State(state): State<Arc<AppState>>,
) -> Result<AppJson<Vec<PlayerIdentityId>>, ArsaError> {
    let players = models::player::Entity::find().all(&state.db).await?;

    Ok(AppJson(players.into_iter().map(|x| x.into()).collect()))
}

#[utoipa::path(
    get,
    tag = "server",
    path = "/{id}/players",
    params(IdParams),
    responses(
        (status = OK, description = "What the server last reported over A2S. Null while it's stopped or hasn't answered yet.", body = Option<LiveStatus>),
        (status = NOT_FOUND, description = "Server was not found", body = ErrorResponse)
    )
)]
pub async fn get_live_players(
    State(state): State<Arc<AppState>>,
    Path(IdParams { id }): Path<IdParams>,
) -> Result<AppJson<Option<LiveStatus>>, ArsaError> {
    models::server::Entity::find_by_id(id)
        .one(&state.db)
        .await?
        .ok_or(ArsaError::NotFound)?;

    Ok(AppJson(state.live.read().await.get(&id).cloned()))
}

fn calculate_cpu_percentage(stats: &ContainerStatsResponse) -> f64 {
    let cpu_delta = stats
        .cpu_stats
        .as_ref()
        .and_then(|x| x.cpu_usage.as_ref())
        .and_then(|x| x.total_usage)
        .unwrap_or_default() as f64
        - stats
            .precpu_stats
            .as_ref()
            .and_then(|x| x.cpu_usage.as_ref())
            .and_then(|x| x.total_usage)
            .unwrap_or_default() as f64;

    let system_delta = stats
        .cpu_stats
        .as_ref()
        .and_then(|x| x.system_cpu_usage)
        .unwrap_or_default() as f64
        - stats
            .precpu_stats
            .as_ref()
            .and_then(|x| x.system_cpu_usage)
            .unwrap_or_default() as f64;

    let mut online_cpus = stats
        .cpu_stats
        .as_ref()
        .and_then(|x| x.online_cpus)
        .unwrap_or_default() as f64;

    if online_cpus == 0.0 {
        online_cpus = stats
            .precpu_stats
            .as_ref()
            .and_then(|x| x.online_cpus)
            .unwrap_or_default() as f64;
    }

    if system_delta > 0.0 && cpu_delta > 0.0 {
        return (cpu_delta / system_delta) * online_cpus;
    }

    0.0
}

#[utoipa::path(
    get,
    tag = "server",
    path = "/{id}/stats",
    params(IdParams),
    responses(
        (status = OK, description = "Server statistics", body = DockerStats),
        (status = NOT_FOUND, description = "Server was not found or stats unavailable", body = ErrorResponse)
    )
)]
pub async fn get_stats(
    State(state): State<Arc<AppState>>,
    Path(IdParams { id }): Path<IdParams>,
) -> Result<AppJson<DockerStats>, ArsaError> {
    let _ = models::server::Entity::find_by_id(id)
        .one(&state.db)
        .await?
        .ok_or(ArsaError::NotFound)?;

    let container_name = id.to_string();
    let stats_response = state
        .docker
        .stats(
            &container_name,
            Some(StatsOptionsBuilder::new().stream(false).build()),
        )
        .next()
        .await
        .and_then(|x| x.ok());

    if let Some(stats) = stats_response {
        // https://github.com/docker/cli/blob/a6d013f4c9caabb22ab68225176f6d886d9e8a95/cli/command/container/stats_helpers.go#L183

        let timestamp = DateTime::parse_from_rfc3339(stats.read.as_deref().unwrap_or_default())
            .unwrap_or_default()
            .to_utc();

        let io_service_bytes_recursive = stats
            .blkio_stats
            .as_ref()
            .and_then(|x| x.io_service_bytes_recursive.clone())
            .unwrap_or_default();

        let block_io_read: u64 = io_service_bytes_recursive
            .iter()
            .filter(|x| x.op.as_deref().unwrap_or_default() == "read")
            .map(|x| x.value.unwrap_or_default())
            .sum();

        let block_io_write: u64 = io_service_bytes_recursive
            .iter()
            .filter(|x| x.op.as_deref().unwrap_or_default() == "write")
            .map(|x| x.value.unwrap_or_default())
            .sum();

        let cpu_percentage = calculate_cpu_percentage(&stats);

        let name = stats.name.unwrap_or_default().trim_matches('/').to_owned();

        let id = stats.id.unwrap_or_default();

        let mem_usage = stats
            .memory_stats
            .as_ref()
            .and_then(|x| x.usage)
            .unwrap_or_default();

        let mem_limit = stats
            .memory_stats
            .as_ref()
            .and_then(|x| x.limit)
            .unwrap_or_default();

        let (network_rx_bytes, network_tx_bytes): (u64, u64) = stats
            .networks
            .unwrap_or_default()
            .values()
            .map(|x| {
                (
                    x.rx_bytes.unwrap_or_default(),
                    x.tx_bytes.unwrap_or_default(),
                )
            })
            .fold((0, 0), |acc, (a, b)| (acc.0 + a, acc.1 + b));

        let pid_count = stats
            .pids_stats
            .as_ref()
            .and_then(|x| x.current)
            .unwrap_or_default();

        return Ok(AppJson(DockerStats {
            timestamp,
            block_io_read,
            block_io_write,
            cpu_percentage,
            name,
            id,
            mem_usage,
            mem_limit,
            network_rx_bytes,
            network_tx_bytes,
            pid_count,
        }));
    }

    Err(ArsaError::NotFound)
}

pub(crate) async fn get_size_from_path(path: &PathBuf) -> Result<u64, ArsaError> {
    Ok(if path.exists() { get_size(path)? } else { 0 })
}

async fn get_all_files_from_path(path: &PathBuf) -> Result<Vec<String>, ArsaError> {
    Ok(if path.exists() {
        get_names_in_dir(path).await?
    } else {
        Vec::new()
    })
}

#[utoipa::path(
    get,
    tag = "server",
    path = "/{id}/size",
    params(IdParams),
    responses(
        (status = OK, description = "Server directory sizes", body = ResultSize)
    )
)]
pub async fn get_size_method(
    Path(IdParams { id }): Path<IdParams>,
) -> Result<AppJson<ResultSize>, ArsaError> {
    let path = get_server_path(&id).await?;
    if !path.exists() {
        return Ok(AppJson(ResultSize::default()));
    }

    let addons_path = get_addons_path(&id).await?;
    let logs_path = get_logs_path(&id, None, None).await?;

    Ok(AppJson(ResultSize {
        addons_size: get_size_from_path(&addons_path).await?,
        logs_size: get_size_from_path(&logs_path).await?,
        profile_size: get_size_from_path(&get_profile_path(&id).await?).await?,
        mods: get_all_files_from_path(&addons_path).await?,
        logs: get_all_files_from_path(&logs_path).await?,
    }))
}

#[utoipa::path(
    get,
    tag = "server",
    path = "/{id}/profile",
    params(IdParams),
    responses(
        (status = OK, description = "List files in the profile directory", body = ProfileFileListResponse),
        (status = NOT_FOUND, description = "Server was not found", body = ErrorResponse)
    )
)]
pub async fn get_profile_files(
    State(state): State<Arc<AppState>>,
    Path(IdParams { id }): Path<IdParams>,
) -> Result<AppJson<ProfileFileListResponse>, ArsaError> {
    let _ = models::server::Entity::find_by_id(id)
        .one(&state.db)
        .await?
        .ok_or(ArsaError::NotFound)?;

    let profile_path = get_profile_path(&id).await?;
    let files = if profile_path.exists() {
        get_names_in_dir_recursive(&profile_path, &profile_path).await?
    } else {
        Vec::new()
    };

    Ok(AppJson(ProfileFileListResponse { files }))
}

// Full path needed because, we have to manually add these wildcard paths to utoipa
#[utoipa::path(
    get,
    tag = "server",
    path = "/api/v2/server/{id}/profile/{path}",
    params(
        ("id" = Uuid, Path, description = "Id of the server", example = "f30b8424-28d6-4b0a-9348-9f05327fa886"),
        ("path" = String, Path, description = "Relative path inside the profile directory", example = "some.file")
    ),
    responses(
        (status = OK, description = "Profile file content", body = FileContentResponse),
        (status = NOT_FOUND, description = "File or server was not found", body = ErrorResponse),
        (status = BAD_REQUEST, description = "Invalid profile file path", body = ErrorResponse)
    )
)]
pub async fn get_profile_file(
    State(state): State<Arc<AppState>>,
    Path((uuid, path)): Path<(Uuid, String)>,
) -> Result<AppJson<FileContentResponse>, ArsaError> {
    let _ = models::server::Entity::find_by_id(uuid)
        .one(&state.db)
        .await?
        .ok_or(ArsaError::NotFound)?;

    let profile_file_path = get_profile_file_path(&uuid, &path).await?;
    if !profile_file_path.exists() || profile_file_path.is_dir() {
        return Err(ArsaError::NotFound);
    }

    let file_content = fs::read_to_string(profile_file_path).await?;
    Ok(AppJson(FileContentResponse { file_content }))
}

// Full path needed because, we have to manually add these wildcard paths to utoipa
#[utoipa::path(
    put,
    tag = "server",
    path = "/api/v2/server/{id}/profile/{path}",
    params(
        ("id" = Uuid, Path, description = "Id of the server", example = "f30b8424-28d6-4b0a-9348-9f05327fa886"),
        ("path" = String, Path, description = "Relative path inside the profile directory", example = "settings.lua")
    ),
    request_body = EditProfileFileRequest,
    responses(
        (status = OK, description = "Profile file was written", body = SuccessResponse),
        (status = NOT_FOUND, description = "Server was not found", body = ErrorResponse),
        (status = BAD_REQUEST, description = "Invalid profile file path", body = ErrorResponse)
    )
)]
pub async fn put_profile_file(
    State(state): State<Arc<AppState>>,
    Path((uuid, path)): Path<(Uuid, String)>,
    Json(request): Json<EditProfileFileRequest>,
) -> Result<AppJson<SuccessResponse>, ArsaError> {
    let _ = models::server::Entity::find_by_id(uuid)
        .one(&state.db)
        .await?
        .ok_or(ArsaError::NotFound)?;

    let profile_file_path = get_profile_file_path(&uuid, &path).await?;
    if let Some(parent) = profile_file_path.parent() {
        fs::create_dir_all(parent).await?;
    }

    fs::write(profile_file_path, request.file_content).await?;
    Ok(AppJson(SuccessResponse { success: true }))
}

#[utoipa::path(
    post,
    tag = "server",
    path = "/{id}/start", params(IdParams),
    responses(
        (status = OK, description = "Server was started and/or is running", body = SuccessResponse),
        (status = NOT_FOUND, description = "Server was not found", body = ErrorResponse),
        (status = CONFLICT, description = "A port of the server is already in use, or only port groups are allowed and the server uses custom ports", body = PortConflictResponse)
    )
)]
pub async fn start_server(
    State(state): State<Arc<AppState>>,
    Path(IdParams { id }): Path<IdParams>,
    Extension(claims): Extension<super::auth::Claims>,
) -> Result<AppJson<SuccessResponse>, ArsaError> {
    let server = models::server::Entity::find_by_id(id)
        .one(&state.db)
        .await?
        .ok_or(ArsaError::NotFound)?;
    // Saving checks them too, but a server saved before that may hold values the game can't take.
    server.startup_parameters_wrapper.validate()?;

    server_update_player_count(&id, &state, 0).await?;

    let container_name = id.to_string();

    create_dirs(id).await?;

    let inspect = state
        .clone()
        .docker
        .inspect_container(&container_name, None)
        .await;

    match inspect {
        Ok(res) => {
            if let Some(container_status) = res.state.and_then(|x| x.status) {
                if container_status == ContainerStateStatusEnum::RUNNING
                    || container_status == ContainerStateStatusEnum::RESTARTING
                {
                    return Ok(AppJson(SuccessResponse { success: true }));
                } else {
                    check_port_conflicts(&state, &server).await?;
                    state
                        .clone()
                        .docker
                        .remove_container(
                            &container_name,
                            Some(RemoveContainerOptionsBuilder::new().force(true).build()),
                        )
                        .await?;
                    create_server_container(state.clone(), id, &server).await?;
                }
            }
        }
        Err(err) => {
            if let bollard::errors::Error::DockerResponseServerError {
                status_code,
                message: _,
            } = &err
                && *status_code == 404
            {
                check_port_conflicts(&state, &server).await?;
                create_server_container(state.clone(), id, &server).await?;
            } else {
                return Err(err.into());
            }
        }
    }

    if let Err(err) = state.docker.start_container(&container_name, None).await {
        // Something outside ARSA (or a server ARSA doesn't know is running) holds a port.
        if let Some(port) = port_in_use_error(&err) {
            let published = PublishedPorts::current();
            let ports =
                port.map_or_else(|| server_host_ports(&server.config, published), |p| vec![p]);
            let conflicts = find_port_conflicts(&state, &server, published).await?;
            return Err(port_conflict_error(&state, &server, conflicts, ports, published).await);
        }
        return Err(err.into());
    }

    let _ = log_action(
        &state,
        LogAction::ServerStarted,
        Some(id),
        Some(claims.get_user()),
    )
    .await;

    let poll_state = state.clone();
    let server_uuid = id;

    // Create a cancellation token for this watcher
    let cancel_token = tokio_util::sync::CancellationToken::new();
    let cancel_token_clone = cancel_token.clone();

    // Store the cancellation token in the watchers map
    state
        .watchers
        .write()
        .await
        .insert(server_uuid, cancel_token);

    tokio::spawn(async move {
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(30));
        let mut file_position: u64 = 0;

        loop {
            tokio::select! {
                _ = cancel_token_clone.cancelled() => {
                    // Cancellation token was triggered, exit the watcher loop
                    println!("Watcher for server {} cancelled", server_uuid);
                    break;
                }
                _ = interval.tick() => {
                    // Get the logs directory for this server
                    let logs_dir = match get_log_path(&server_uuid).await {
                        Ok(path) => path,
                        Err(err) => {
                            eprintln!("Failed to get log path: {:?}", err);
                            continue;
                        }
                    };

                    // Find the latest log file in the directory
                    let latest_log_file = match find_latest_log_file(&logs_dir).await {
                        Ok(Some(file)) => file,
                        Ok(None) => {
                            // No log file yet, continue polling
                            continue;
                        }
                        Err(err) => {
                            eprintln!("Failed to find latest log file: {:?}", err);
                            continue;
                        }
                    };

                    // Check the file for new players
                    match check_path(&server_uuid,&latest_log_file, &poll_state, file_position).await {
                        Ok(new_pos) => {
                            file_position = new_pos;
                        }
                        Err(err) => {
                            eprintln!("Error checking log file: {:?}", err);
                        }
                    }
                }
            }
        }
    });

    pub fn insert_new_players(line: &str, new_players: &mut HashMap<Uuid, String>) {
        let Some(matches) = LOG_UUID_PLAYER_REGEX.captures(line) else {
            return;
        };

        let Some(uuid) = matches
            .name("uuid")
            .and_then(|x| Uuid::parse_str(x.as_str()).ok())
        else {
            return;
        };

        let Some(name) = matches.name("name").map(|x| x.as_str().to_string()) else {
            return;
        };

        new_players.insert(uuid, name);
    }

    pub fn update_player_count(line: &str) -> Option<u32> {
        if let Some(total_players_connected) =
            LOG_PLAYERS_CONNECTED_REGEX.captures(line).and_then(|x| {
                x.name("totalPlayers")
                    .and_then(|x| x.as_str().parse::<u32>().ok())
            })
        {
            return Some(total_players_connected);
        }

        if let Some(total_players) = LOG_TOTAL_PLAYERS_REGEX.captures(line).and_then(|x| {
            x.name("totalPlayers")
                .and_then(|x| x.as_str().parse::<u32>().ok())
        }) {
            return Some(total_players);
        }

        None
    }

    pub async fn check_path(
        uuid: &Uuid,
        path: &PathBuf,
        state: &Arc<AppState>,
        pos: u64,
    ) -> Result<u64, ArsaError> {
        let file = File::open(path).await?;

        let mut buf = BufReader::new(file);

        buf.seek(SeekFrom::Start(pos)).await?;

        let mut new_players: HashMap<Uuid, String> = HashMap::new();
        let mut current_player_count: Option<u32> = None;
        let mut line = String::new();
        while let Ok(size) = buf.read_line(&mut line).await {
            if size == 0 {
                break;
            }

            insert_new_players(&line, &mut new_players);
            if let Some(player_count) = update_player_count(&line) {
                current_player_count = Some(player_count);
            }
            line.clear();
        }

        let pos = buf.stream_position().await?;

        let new_players = new_players.into_iter().map(|x| player::ActiveModel {
            uuid: Set(x.0),
            name: Set(x.1),
        });

        models::player::Entity::insert_many(new_players)
            .on_conflict(
                sea_query::OnConflict::column(player::Column::Uuid)
                    .update_column(player::Column::Uuid)
                    .to_owned(),
            )
            .exec(&state.db)
            .await?;

        // The A2S poller knows the count better once the server answers it.
        if let Some(player_count) = current_player_count
            && !state.live.read().await.contains_key(uuid)
        {
            server_update_player_count(uuid, state, player_count).await?;
        }

        Ok(pos)
    }

    Ok(AppJson(SuccessResponse { success: true }))
}

/// Fails with a port conflict when the server uses custom ports while only port groups are
/// allowed, or when a running server already uses one of its ports.
async fn check_port_conflicts(
    state: &Arc<AppState>,
    server: &models::server::Model,
) -> Result<(), ArsaError> {
    let published = PublishedPorts::current();
    if !ports_allowed(state, &server.config).await? {
        return Err(not_a_port_group_error(state, server, published).await);
    }

    let conflicts = find_port_conflicts(state, server, published).await?;
    if conflicts.is_empty() {
        return Ok(());
    }

    let mut ports: Vec<u16> = conflicts.iter().flat_map(|c| c.ports.clone()).collect();
    ports.sort_unstable();
    ports.dedup();
    Err(port_conflict_error(state, server, conflicts, ports, published).await)
}

/// Recognizes Docker's error for a host port that is already bound.
/// Returns `Some(port)` when the message names the port, `Some(None)` when it doesn't.
fn port_in_use_error(err: &bollard::errors::Error) -> Option<Option<u16>> {
    let bollard::errors::Error::DockerResponseServerError { message, .. } = err else {
        return None;
    };
    if !message.contains("port is already allocated") && !message.contains("address already in use")
    {
        return None;
    }
    Some(
        PORT_IN_ERROR_REGEX
            .captures(message)
            .and_then(|c| c.get(1))
            .and_then(|m| m.as_str().parse().ok()),
    )
}

pub async fn server_update_player_count(
    uuid: &Uuid,
    state: &Arc<AppState>,
    player_count: u32,
) -> Result<(), ArsaError> {
    match models::server::Entity::find_by_id(*uuid)
        .one(&state.db)
        .await?
    {
        Some(server) => {
            let mut server: models::server::ActiveModel = server.into();

            server.player_count = Set(player_count);

            server.update(&state.db).await?;
            send_message(
                state,
                &ServerStatusUpdates::PlayerCountUpdate {
                    uuid: uuid.to_string(),
                    player_count,
                },
            )?;
            Ok(())
        }
        None => Err(ArsaError::NotFound),
    }
}

#[utoipa::path(
    post,
    tag = "server",
    path = "/{id}/stop",
    params(IdParams),
    responses(
        (status = OK, description = "Server was stopped", body = SuccessResponse),
        (status = NOT_FOUND, description = "Server was not found", body = ErrorResponse)
    )
)]

pub async fn stop_server(
    State(state): State<Arc<AppState>>,
    Path(IdParams { id }): Path<IdParams>,
    Extension(claims): Extension<super::auth::Claims>,
) -> Result<AppJson<SuccessResponse>, ArsaError> {
    let _ = models::server::Entity::find_by_id(id)
        .one(&state.db)
        .await?
        .ok_or(ArsaError::NotFound)?;

    // Cancel the watcher for this server
    if let Some(cancel_token) = state.watchers.write().await.remove(&id) {
        cancel_token.cancel();
    }

    server_update_player_count(&id, &state, 0).await?;

    let str_uuid = id.to_string();
    let stop_response = state.docker.stop_container(&str_uuid, None).await;

    if let Err(err) = stop_response {
        if let bollard::errors::Error::DockerResponseServerError {
            status_code,
            message: _,
        } = &err
            && *status_code == 404
        {
            return Ok(AppJson(SuccessResponse { success: true }));
        } else {
            return Err(err.into());
        }
    }

    let _ = log_action(
        &state,
        LogAction::ServerStopped,
        Some(id),
        Some(claims.get_user()),
    )
    .await;

    Ok(AppJson(SuccessResponse { success: true }))
}

#[utoipa::path(
    get,
    tag = "server",
    path = "/{id}/is-running",
    params(IdParams),
    responses(
        (status = OK, description = "Server running status", body = SuccessResponse),
        (status = NOT_FOUND, description = "Server was not found", body = ErrorResponse)
    )
)]
pub async fn is_server_running(
    State(state): State<Arc<AppState>>,
    Path(IdParams { id }): Path<IdParams>,
) -> Result<AppJson<SuccessResponse>, ArsaError> {
    let server = models::server::Entity::find_by_id(id)
        .one(&state.db)
        .await?
        .ok_or(ArsaError::NotFound)?;

    let is_running = update_is_running(&state, server).await?;

    Ok(AppJson(SuccessResponse {
        success: is_running,
    }))
}

#[utoipa::path(
    get,
    tag = "server",
    path = "/{id}",
    params(IdParams),
    responses(
        (status = OK, description = "The server model", body = models::server::Model),
        (status = NOT_FOUND, description = "Server was not found", body = ErrorResponse)
    )
)]
pub async fn get_server(
    State(state): State<Arc<AppState>>,
    Path(IdParams { id }): Path<IdParams>,
) -> Result<AppJson<models::server::Model>, ArsaError> {
    let server = models::server::Entity::find_by_id(id)
        .one(&state.db)
        .await?;
    server.map_or(Err(ArsaError::NotFound), |x| Ok(AppJson(x)))
}

#[utoipa::path(
    get,
    tag = "server",
    path = "",
    responses(
        (status = OK, description = "List of all servers", body = Vec<models::server::Model>)
    )
)]
pub async fn get_servers(
    State(state): State<Arc<AppState>>,
) -> Result<AppJson<Vec<models::server::Model>>, ArsaError> {
    Ok(AppJson(
        models::server::Entity::find().all(&state.db).await?,
    ))
}

#[derive(ToSchema, Serialize)]
pub struct UuidResponse {
    // Id
    uuid: Uuid,
}

#[utoipa::path(
    post,
    tag = "server",
    path = "/server",
    request_body(
        description = "Server configuration to create a new server",
        content = inline(models::server::Model),
        example = json!({
            "name": "My Arma Server",
            "isRunning": false,
            "branch": "stable",
            "playerCount": 0,
            "config": {
                "bindAddress": "0.0.0.0",
                "bindPort": 2302,
                "publicAddress": "1.2.3.4",
                "publicPort": 2302,
                "a2s": {
                    "address": "0.0.0.0",
                    "port": 2303
                },
                "rcon": {
                    "address": "0.0.0.0",
                    "port": 2305,
                    "password": "admin123",
                    "maxClients": 5,
                    "permission": "admin",
                    "blacklist": [],
                    "whitelist": []
                },
                "game": {
                    "name": "Test Server",
                    "password": "password",
                    "passwordAdmin": "adminPassword",
                    "admins": ["76561198000000000"],
                    "scenarioId": "{59AD59368755F41A}Missions/21_GM_Eden.conf",
                    "maxPlayers": 64,
                    "visible": true,
                    "crossPlatform": true,
                    "supportedPlatforms": ["PLATFORM_PC"],
                    "gameProperties": {
                        "serverMaxViewDistance": 10000,
                        "serverMinGrassDistance": 50,
                        "fastValidation": true,
                        "networkViewDistance": 2000,
                        "battlEye": true,
                        "disableThirdPerson": false,
                        "VONDisableUI": false,
                        "VONDisableDirectSpeechUI": false,
                        "VONCanTransmitCrossFaction": false,
                        "missionHeader": {}
                    },
                    "modsRequiredByDefault": false,
                    "mods": [
                        {
                            "modId": "5965550F24A0C152",
                            "name": "Where Am I",
                            "version": "1.2.0",
                            "required": true
                        }
                    ]
                },
                "operating": {
                    "lobbyPlayerSynchronise": true,
                    "disableCrashReporter": false,
                    "disableNavmeshStreaming": [],
                    "disableServerShutdown": false,
                    "disableAI": false,
                    "playerSaveTime": 180,
                    "aiLimit": 5000,
                    "slotReservationTimeout": 60,
                    "joinQueue": {
                        "maxSize": 10
                    }
                }
            },
            "startupParameters": [
                {
                    "parameter": "maxFPS",
                    "enabled": true,
                    "value": 30
                }
            ]
        })
    ),
    responses(
        (status = OK, description = "Server was created successfully", body = UuidResponse),
        (status = BAD_REQUEST, description = "Invalid server configuration", body = ErrorResponse)
    )
)]
pub async fn post_server(
    State(state): State<Arc<AppState>>,
    Extension(claims): Extension<super::auth::Claims>,
    AppJson(mut params): AppJson<models::server::Model>,
) -> Result<AppJson<UuidResponse>, ArsaError> {
    params.config.ensure_rcon_password();
    params.config.validate()?;
    params.startup_parameters_wrapper.validate()?;
    require_allowed_ports(&state, &params.config).await?;

    let uuid = models::server::ActiveModel {
        name: Set(params.name.to_owned()),
        is_running: Set(params.is_running.to_owned()),
        branch: Set(params.branch),
        player_count: Set(0),
        uuid: Set(Uuid::new_v4()),
        config: Set(params.config),
        startup_parameters_wrapper: Set(params.startup_parameters_wrapper),
    }
    .insert(&state.db)
    .await?
    .uuid;

    create_dirs(uuid).await?;

    let _ = log_action(
        &state,
        LogAction::ServerAdded,
        Some(uuid),
        Some(claims.get_user()),
    )
    .await;

    Ok(AppJson(UuidResponse { uuid }))
}

#[utoipa::path(
    put,
    path = "/server",
    tag = "server",
    request_body(
        description = "Server configuration to create a new server",
        content = inline(models::server::Model),
        example = json!({
            "name": "My Arma Server",
            "isRunning": false,
            "branch": "stable",
            "playerCount": 0,
            "config": {
                "bindAddress": "0.0.0.0",
                "bindPort": 2302,
                "publicAddress": "1.2.3.4",
                "publicPort": 2302,
                "a2s": {
                    "address": "0.0.0.0",
                    "port": 2303
                },
                "rcon": {
                    "address": "0.0.0.0",
                    "port": 2305,
                    "password": "admin123",
                    "maxClients": 5,
                    "permission": "admin",
                    "blacklist": [],
                    "whitelist": []
                },
                "game": {
                    "name": "Test Server",
                    "password": "password",
                    "passwordAdmin": "adminPassword",
                    "admins": ["76561198000000000"],
                    "scenarioId": "{59AD59368755F41A}Missions/21_GM_Eden.conf",
                    "maxPlayers": 64,
                    "visible": true,
                    "crossPlatform": true,
                    "supportedPlatforms": ["PLATFORM_PC"],
                    "gameProperties": {
                        "serverMaxViewDistance": 10000,
                        "serverMinGrassDistance": 50,
                        "fastValidation": true,
                        "networkViewDistance": 2000,
                        "battlEye": true,
                        "disableThirdPerson": false,
                        "VONDisableUI": false,
                        "VONDisableDirectSpeechUI": false,
                        "VONCanTransmitCrossFaction": false,
                        "missionHeader": {}
                    },
                    "modsRequiredByDefault": false,
                    "mods": [
                        {
                            "modId": "5965550F24A0C152",
                            "name": "Where Am I",
                            "version": "1.2.0",
                            "required": true
                        }
                    ]
                },
                "operating": {
                    "lobbyPlayerSynchronise": true,
                    "disableCrashReporter": false,
                    "disableNavmeshStreaming": [],
                    "disableServerShutdown": false,
                    "disableAI": false,
                    "playerSaveTime": 180,
                    "aiLimit": 5000,
                    "slotReservationTimeout": 60,
                    "joinQueue": {
                        "maxSize": 10
                    }
                }
            },
            "startupParameters": [
                {
                    "parameter": "maxFPS",
                    "enabled": true,
                    "value": 30
                }
            ]
        })
    ),
    responses(
        (status = OK, description = "Server was created successfully", body = SuccessResponse),
        (status = BAD_REQUEST, description = "Invalid server configuration", body = ErrorResponse)
    )
)]
pub async fn put_server(
    State(state): State<Arc<AppState>>,
    Extension(claims): Extension<super::auth::Claims>,
    AppJson(mut params): AppJson<models::server::Model>,
) -> Result<AppJson<SuccessResponse>, ArsaError> {
    params.config.ensure_rcon_password();
    params.config.validate()?;
    params.startup_parameters_wrapper.validate()?;
    require_allowed_ports(&state, &params.config).await?;

    let server = models::server::Entity::find_by_id(params.uuid)
        .one(&state.db)
        .await?
        .ok_or(ArsaError::NotFound)?;

    let mut server: models::server::ActiveModel = server.into();

    server.name = Set(params.name);
    server.is_running = Set(params.is_running);
    server.config = Set(params.config);
    server.branch = Set(params.branch);
    server.startup_parameters_wrapper = Set(params.startup_parameters_wrapper);

    server.update(&state.db).await?;

    create_dirs(params.uuid).await?;

    let _ = log_action(
        &state,
        LogAction::ServerUpdated,
        Some(params.uuid),
        Some(claims.get_user()),
    )
    .await;

    Ok(AppJson(SuccessResponse { success: true }))
}

#[derive(Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct DeleteServerParams {
    /// Delete the server and its files for good instead of archiving it
    #[serde(default)]
    pub permanent: bool,
}

#[utoipa::path(
    delete,
    tag = "server",
    path = "/{id}",
    params(IdParams, DeleteServerParams),
    responses(
        (status = OK, description = "The server was stopped and archived, or deleted for good", body = SuccessResponse),
        (status = NOT_FOUND, description = "Server was not found", body = ErrorResponse)
    )
)]
pub async fn delete_server(
    State(state): State<Arc<AppState>>,
    Path(IdParams { id }): Path<IdParams>,
    Query(DeleteServerParams { permanent }): Query<DeleteServerParams>,
    Extension(claims): Extension<super::auth::Claims>,
) -> Result<AppJson<SuccessResponse>, ArsaError> {
    let server = models::server::Entity::find_by_id(id)
        .one(&state.db)
        .await?
        .ok_or(ArsaError::NotFound)?;

    // Without its row nothing could stop the container any more, so it goes first.
    remove_server_container(&state, &id).await?;

    let user = claims.get_user();
    if permanent {
        models::server::Entity::delete_by_id(id)
            .exec(&state.db)
            .await?;
        super::archive::delete_server_data(&state, &id).await?;
        let _ = log_action(&state, LogAction::ServerDeleted, Some(id), Some(user)).await;
    } else {
        super::archive::archive_server(&state, server, Some(user.clone())).await?;
        let _ = log_action(&state, LogAction::ServerArchived, Some(id), Some(user)).await;
    }

    Ok(AppJson(SuccessResponse { success: true }))
}

/// Stops the server's watcher and its container, then removes the container.
/// A server that never ran has no container, which is fine.
async fn remove_server_container(state: &Arc<AppState>, id: &Uuid) -> Result<(), ArsaError> {
    if let Some(cancel_token) = state.watchers.write().await.remove(id) {
        cancel_token.cancel();
    }
    // The container's die event can't name the server once the container is gone, so this
    // doesn't wait for it.
    crate::rcon::stop_session(state, *id).await;
    crate::server_query::stop_poller(state, *id).await;

    let container_name = id.to_string();
    // Stop first so the game shuts down cleanly; stopping a container that isn't running fails, which is fine.
    let _ = state.docker.stop_container(&container_name, None).await;

    match state
        .docker
        .remove_container(
            &container_name,
            Some(RemoveContainerOptionsBuilder::new().force(true).build()),
        )
        .await
    {
        Ok(()) => Ok(()),
        Err(bollard::errors::Error::DockerResponseServerError {
            status_code: 404, ..
        }) => Ok(()),
        Err(err) => Err(err.into()),
    }
}

#[utoipa::path(
    get,
    tag = "server",
    path = "/public-ip",
    responses((status = OK, description = "The public IPv4 for this server", body = IPv4Response))
)]
pub async fn get_public_ip(
    State(state): State<Arc<AppState>>,
) -> Result<AppJson<IPv4Response>, ArsaError> {
    Ok(AppJson(IPv4Response {
        ipv4: state.ip.to_string(),
    }))
}

pub fn get_image_branch_as_string(branch: &Branch) -> String {
    serde_json::to_string(branch)
        .unwrap_or_default()
        .trim_matches('"')
        .to_string()
}

pub fn get_image_name(branch: &Branch) -> String {
    format!(
        "{}:{}",
        AppConfig::get().ars_container,
        get_image_branch_as_string(branch)
    )
}

// Regex patterns
pub static LOG_DIR_NAME_REGEX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new("^logs_([0-9]{4})-([0-9]{2})-([0-9]{2})_([0-9]{2})-([0-9]{2})-([0-9]{2})$")
        .expect("Regex is invalid")
});

pub static LOG_UUID_PLAYER_REGEX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new("identityId=(?P<uuid>[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}) name=(?P<name>.*)")  .expect("Regex is invalid")
});

pub static LOG_PLAYERS_CONNECTED_REGEX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new("Players connected: (?P<totalPlayers>\\d*) / \\d*").expect("Regex is invalid")
});

pub static LOG_TOTAL_PLAYERS_REGEX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new("Total number of players: (?P<totalPlayers>\\d*)").expect("Regex is invalid")
});

/// Finds the port in Docker errors like `Bind for 0.0.0.0:2001 failed: port is already allocated`.
static PORT_IN_ERROR_REGEX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?:\d{1,3}\.){3}\d{1,3}:(\d{1,5})").expect("Regex is invalid"));

pub static LOG_SCENARIOS_COUNT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(".Official scenarios \\((?P<MissionCount>\\d*) entries\\)")
        .expect("Regex is invalid")
});

pub static LOG_SCENARIOS_MISSION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?P<Path>\{[a-zA-Z0-9]{16}\}Missions/.*\.conf) \((?P<Name>.*)\)")
        .expect("Regex is invalid")
});

// Helper functions
pub fn send_message(
    state: &Arc<AppState>,
    status_update: &ServerStatusUpdates,
) -> Result<(), ArsaError> {
    // Only fails when no websocket client is connected, which is not an error.
    let _ = state.channel.send(serde_json::to_string(&status_update)?);
    Ok(())
}

pub async fn update_is_running(
    state: &Arc<AppState>,
    server: models::server::Model,
) -> Result<bool, ArsaError> {
    let is_running = is_server_container_running(state, server.uuid).await?;

    if server.is_running == is_running {
        return Ok(is_running);
    }

    let uuid = server.uuid;

    update_is_running_db(state, server, is_running).await?;

    send_message(
        state,
        &ServerStatusUpdates::IsRunningUpdate {
            uuid: uuid.to_string(),
            is_running,
        },
    )?;

    Ok(is_running)
}

async fn update_is_running_db(
    state: &Arc<AppState>,
    server: models::server::Model,
    is_running: bool,
) -> Result<(), ArsaError> {
    let mut server: models::server::ActiveModel = server.into();
    server.is_running = Set(is_running);
    server.update(&state.db).await?;
    Ok(())
}

pub async fn update_is_running_by_id(
    state: &Arc<AppState>,
    id: &Uuid,
    is_running: bool,
) -> Result<(), ArsaError> {
    let server = models::server::Entity::find_by_id(*id)
        .one(&state.db)
        .await?
        .ok_or(ArsaError::NotFound)?;

    let mut server: models::server::ActiveModel = server.into();
    server.is_running = Set(is_running);
    server.update(&state.db).await?;

    send_message(
        state,
        &ServerStatusUpdates::IsRunningUpdate {
            uuid: id.to_string(),
            is_running,
        },
    )?;

    Ok(())
}

pub async fn is_server_container_running(
    state: &Arc<AppState>,
    uuid: Uuid,
) -> Result<bool, ArsaError> {
    let str_uuid = uuid.to_string();
    let inspect_response = state
        .docker
        .inspect_container(
            &str_uuid,
            Some(InspectContainerOptionsBuilder::new().size(true).build()),
        )
        .await?;
    let is_running = inspect_response
        .state
        .and_then(|x| x.running)
        .unwrap_or_default();
    Ok(is_running)
}

pub async fn get_names_in_dir(path: &PathBuf) -> Result<Vec<String>, ArsaError> {
    let mut read_dir = fs::read_dir(path).await?;

    let mut names = vec![];
    while let Some(entry) = read_dir.next_entry().await? {
        if let Ok(name) = entry.file_name().into_string() {
            names.push(name);
        }
    }
    Ok(names)
}

pub async fn get_names_in_dir_recursive(
    base: &PathBuf,
    dir: &PathBuf,
) -> Result<Vec<String>, ArsaError> {
    let mut files = Vec::new();

    if let Ok(mut read_dir) = fs::read_dir(dir).await {
        while let Some(entry) = read_dir.next_entry().await? {
            let path = entry.path();
            if path.is_dir() {
                files.extend(Box::pin(get_names_in_dir_recursive(base, &path)).await?);
            } else if let Ok(rel) = path.strip_prefix(base) {
                files.push(rel.to_string_lossy().into_owned());
            }
        }
    }

    Ok(files)
}

pub async fn find_latest_log_file(logs_dir: &PathBuf) -> Result<Option<PathBuf>, ArsaError> {
    if !logs_dir.exists() {
        return Ok(None);
    }

    let mut read_dir = fs::read_dir(logs_dir).await?;
    let mut latest_file: Option<PathBuf> = None;
    let mut latest_time = std::time::SystemTime::UNIX_EPOCH;

    while let Some(entry) = read_dir.next_entry().await? {
        let path = entry.path();

        // Only consider directories matching the log directory pattern
        if !path.is_dir() {
            continue;
        }

        let dir_name = path
            .file_name()
            .and_then(|n| n.to_os_string().into_string().ok())
            .unwrap_or_default();

        if !LOG_DIR_NAME_REGEX.is_match(&dir_name) {
            continue;
        }

        // Get the modification time to find the latest directory
        if let Ok(metadata) = fs::metadata(&path).await
            && let Ok(modified) = metadata.modified()
            && modified > latest_time
        {
            latest_time = modified;

            // Look for console.log in this directory
            let console_log = path.join("console.log");
            if console_log.exists() {
                latest_file = Some(console_log);
            }
        }
    }

    Ok(latest_file)
}

pub async fn create_server_container(
    state: Arc<AppState>,
    uuid: Uuid,
    server: &models::server::Model,
) -> Result<(), ArsaError> {
    let container_name = uuid.to_string();
    let network = AppConfig::get().server_network.clone();

    let config = &server.config;
    let bind_port = config.bind_port.to_string();
    let a2s_port = config.a2s.port.to_string();
    let rcon_port = config.rcon.port.to_string();

    create_dirs(uuid).await?;

    fs::write(
        get_config_json_path(&uuid).await?,
        container_config(config)?.to_string(),
    )
    .await?;

    let mut port_bindings = HashMap::new();
    let bind_port_udp = format!("{}/udp", bind_port);
    let a2s_port_udp = format!("{}/udp", a2s_port);
    let rcon_port_udp = format!("{}/udp", rcon_port);
    port_bindings.insert(
        bind_port_udp.clone(),
        Some(vec![PortBinding {
            host_ip: Some("0.0.0.0".to_string()),
            host_port: Some(bind_port),
        }]),
    );
    // The backend reaches A2S and RCON over the server network, so the host only needs them for
    // outside tools: trackers like BattleMetrics for A2S, admin tools for RCON.
    if AppConfig::get().publish_a2s {
        port_bindings.insert(
            a2s_port_udp.clone(),
            Some(vec![PortBinding {
                host_ip: Some("0.0.0.0".to_string()),
                host_port: Some(a2s_port),
            }]),
        );
    }
    if AppConfig::get().publish_rcon {
        port_bindings.insert(
            rcon_port_udp.clone(),
            Some(vec![PortBinding {
                host_ip: Some("0.0.0.0".to_string()),
                host_port: Some(rcon_port),
            }]),
        );
    }

    let config = AppConfig::get();

    let mount_typ = if config.use_volume {
        MountType::VOLUME
    } else {
        MountType::BIND
    };

    let arsa_server_source = if config.use_volume {
        config.server_volume.clone()
    } else {
        get_base_path()
            .await?
            .into_os_string()
            .into_string()
            .unwrap()
    };

    let repo_source = if config.use_volume {
        config.repo_volume.clone()
    } else {
        get_addon_download_dir()
            .await?
            .into_os_string()
            .into_string()
            .unwrap()
    };

    let mounts = vec![
        Mount {
            target: Some("/ars/arsa/servers".to_string()),
            source: Some(arsa_server_source),
            typ: Some(mount_typ),
            ..Default::default()
        },
        Mount {
            target: Some("/ars/arsa/repo/".to_string()),
            source: Some(repo_source),
            typ: Some(mount_typ),
            ..Default::default()
        },
    ];

    let host_config = harden_ars_host_config(HostConfig {
        mounts: Some(mounts),
        port_bindings: Some(port_bindings),
        network_mode: Some(network.clone()),
        ..Default::default()
    });

    let mut endpoints_config = HashMap::new();
    endpoints_config.insert(network, EndpointSettings::default());

    let s = NetworkingConfig {
        endpoints_config: Some(endpoints_config),
    };

    let options = CreateContainerOptionsBuilder::default()
        .name(&container_name)
        .build();

    let mut args = vec![
        "-config".to_string(),
        format!("/ars/arsa/servers/{}/config/config.json", uuid).to_string(),
        "-profile".to_string(),
        format!("/ars/arsa/servers/{}/profiles/", uuid).to_string(),
        "-addonDownloadDir".to_string(),
        "/ars/arsa/repo/".to_string(),
    ];

    args.extend(server.startup_parameters_wrapper.args());

    let config = ContainerCreateBody {
        image: Some(get_image_name(&server.branch)),
        cmd: Some(args),
        exposed_ports: Some(vec![bind_port_udp, a2s_port_udp, rcon_port_udp]),
        hostname: Some(container_name.to_string()),
        user: Some(AppConfig::get().ars_user.clone()),
        host_config: Some(host_config),
        networking_config: Some(s),
        ..Default::default()
    };
    let _ = state.docker.create_container(Some(options), config).await?;

    Ok(())
}

/// The address that means all interfaces.
const LISTEN_ALL: &str = "0.0.0.0";

/// The config the server container gets. RCON always runs with `admin` permission: ARSA is the
/// only RCON client and decides itself which of its users may run which command.
///
/// The game, RCON and A2S always listen on all interfaces. The server runs on a Docker bridge
/// network, where the host's addresses don't exist in the container: binding to one of them makes
/// the game turn RCON or A2S off, or fail to listen at all. Docker port publishing decides who can
/// reach them from outside.
///
/// A minimum grass distance of 0 means no minimum. The game server only takes 50 to 150 and doesn't
/// start with a 0, so the entry is left out then.
///
/// Every mod is written once, at its first position and with its first version. Stored configs can
/// hold the same mod several times.
fn container_config(config: &models::server::ServerConfig) -> Result<Value, serde_json::Error> {
    let mut written = serde_json::to_value(config)?;
    written["rcon"]["permission"] = "admin".into();
    written["bindAddress"] = LISTEN_ALL.into();
    written["rcon"]["address"] = LISTEN_ALL.into();
    written["a2s"]["address"] = LISTEN_ALL.into();
    if config.game.game_properties.server_min_grass_distance == 0
        && let Some(properties) = written["game"]["gameProperties"].as_object_mut()
    {
        properties.remove("serverMinGrassDistance");
    }
    let mut seen = HashSet::new();
    let mods: Vec<_> = config
        .game
        .mods
        .iter()
        .filter(|m| seen.insert(m.mod_id.to_ascii_uppercase()))
        .collect();
    written["game"]["mods"] = serde_json::to_value(mods)?;
    Ok(written)
}

pub(crate) async fn create_dirs(uuid: Uuid) -> Result<(), ArsaError> {
    fs::create_dir_all(get_config_path(&uuid).await?).await?;
    fs::create_dir_all(get_profiles_path(&uuid).await?).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{complete_utf8_len, container_config, port_in_use_error, read_log_from_offset};

    #[test]
    fn container_runs_rcon_as_admin() {
        let seed: crate::models::defaults::Model =
            serde_json::from_str(include_str!("defaults_seed.json")).unwrap();
        let mut config = seed.config;
        config.rcon.permission = "monitor".to_string();

        let written = container_config(&config).unwrap();

        assert_eq!(written["rcon"]["permission"], "admin");
        assert_eq!(written["rcon"]["password"], config.rcon.password);
        // The stored config stays as it was.
        assert_eq!(config.rcon.permission, "monitor");
    }

    #[test]
    fn container_listens_on_all_interfaces() {
        let seed: crate::models::defaults::Model =
            serde_json::from_str(include_str!("defaults_seed.json")).unwrap();
        let mut config = seed.config;
        config.bind_address = "203.0.113.7".to_string();
        config.rcon.address = "203.0.113.7".to_string();
        config.a2s.address = "127.0.0.1".to_string();

        let written = container_config(&config).unwrap();

        assert_eq!(written["bindAddress"], "0.0.0.0");
        assert_eq!(written["rcon"]["address"], "0.0.0.0");
        assert_eq!(written["a2s"]["address"], "0.0.0.0");
        assert_eq!(written["bindPort"], config.bind_port);
        assert_eq!(written["rcon"]["port"], config.rcon.port);
        assert_eq!(written["a2s"]["port"], config.a2s.port);
    }

    #[test]
    fn container_config_leaves_out_a_grass_distance_of_zero() {
        let seed: crate::models::defaults::Model =
            serde_json::from_str(include_str!("defaults_seed.json")).unwrap();
        let mut config = seed.config;

        config.game.game_properties.server_min_grass_distance = 50;
        let written = container_config(&config).unwrap();
        assert_eq!(
            written["game"]["gameProperties"]["serverMinGrassDistance"],
            50
        );

        config.game.game_properties.server_min_grass_distance = 0;
        let written = container_config(&config).unwrap();
        let properties = written["game"]["gameProperties"].as_object().unwrap();
        assert!(!properties.contains_key("serverMinGrassDistance"));
        // Only that entry is left out.
        assert!(properties.contains_key("serverMaxViewDistance"));
    }

    #[test]
    fn container_config_lists_every_mod_once() {
        let seed: crate::models::defaults::Model =
            serde_json::from_str(include_str!("defaults_seed.json")).unwrap();
        let mut config = seed.config;
        let entry = |id: &str, version: Option<&str>| crate::models::server::Mod {
            mod_id: id.into(),
            name: "Mod".into(),
            version: version.map(Into::into),
            required: Some(true),
        };
        config.game.mods = vec![
            entry("5965550F24A0C152", Some("1.0.0")),
            entry("595F2BF2F44836FB", None),
            entry("5965550F24A0C152", Some("2.0.0")),
            entry("595f2bf2f44836fb", None),
            entry("1337C0DE5DABBEEF", None),
        ];

        let written = container_config(&config).unwrap();

        // The first entry of each mod stays, in the same order.
        assert_eq!(
            written["game"]["mods"],
            serde_json::json!([
                {"modId": "5965550F24A0C152", "name": "Mod", "version": "1.0.0", "required": true},
                {"modId": "595F2BF2F44836FB", "name": "Mod", "required": true},
                {"modId": "1337C0DE5DABBEEF", "name": "Mod", "required": true},
            ])
        );
        // The stored config stays as it was.
        assert_eq!(config.game.mods.len(), 5);
    }

    #[tokio::test]
    async fn reads_log_incrementally() {
        let path = std::env::temp_dir().join(format!("arsa-log-test-{}.log", uuid::Uuid::new_v4()));
        tokio::fs::write(&path, "one\ntwo\n").await.unwrap();

        let full = read_log_from_offset(&path, None, None).await.unwrap();
        assert_eq!(full.file_content, "one\ntwo\n");
        assert_eq!(full.offset, 8);
        assert!(!full.reset);

        let idle = read_log_from_offset(&path, Some(full.offset), None)
            .await
            .unwrap();
        assert_eq!(idle.file_content, "");
        assert_eq!(idle.offset, 8);

        // Append a line ending in the first byte of a two-byte character ("é" = C3 A9).
        let mut bytes = b"one\ntwo\nthr".to_vec();
        bytes.push(0xC3);
        tokio::fs::write(&path, &bytes).await.unwrap();
        let partial = read_log_from_offset(&path, Some(8), None).await.unwrap();
        assert_eq!(partial.file_content, "thr");
        assert_eq!(partial.offset, 11);

        bytes.extend_from_slice(&[0xA9, b'\n']);
        tokio::fs::write(&path, &bytes).await.unwrap();
        let rest = read_log_from_offset(&path, Some(partial.offset), None)
            .await
            .unwrap();
        assert_eq!(rest.file_content, "é\n");
        assert_eq!(rest.offset, bytes.len() as u64);

        // Truncated file: offset is past the end, so it starts over.
        tokio::fs::write(&path, "new\n").await.unwrap();
        let reset = read_log_from_offset(&path, Some(rest.offset), None)
            .await
            .unwrap();
        assert!(reset.reset);
        assert_eq!(reset.file_content, "new\n");
        assert_eq!(reset.offset, 4);

        tokio::fs::remove_file(&path).await.unwrap();
    }

    #[tokio::test]
    async fn detects_replaced_log_that_grew_past_offset() {
        let path = std::env::temp_dir().join(format!("arsa-log-test-{}.log", uuid::Uuid::new_v4()));
        tokio::fs::write(&path, "old session\n").await.unwrap();
        let first = read_log_from_offset(&path, None, None).await.unwrap();

        // Same file growing: no reset.
        tokio::fs::write(&path, "old session\nmore\n")
            .await
            .unwrap();
        let grown = read_log_from_offset(&path, Some(first.offset), Some(&first.head))
            .await
            .unwrap();
        assert!(!grown.reset);
        assert_eq!(grown.file_content, "more\n");

        // Replaced by a new file that is already longer than the old offset.
        tokio::fs::write(&path, "new session started here\n")
            .await
            .unwrap();
        let replaced = read_log_from_offset(&path, Some(grown.offset), Some(&grown.head))
            .await
            .unwrap();
        assert!(replaced.reset);
        assert_eq!(replaced.file_content, "new session started here\n");

        tokio::fs::remove_file(&path).await.unwrap();
    }

    #[test]
    fn holds_back_only_a_trailing_incomplete_character() {
        assert_eq!(complete_utf8_len(b"abc"), 3);
        assert_eq!(complete_utf8_len(b"thr\xC3"), 3);
        assert_eq!(complete_utf8_len(b"thr\xC3\xA9"), 5);
        assert_eq!(complete_utf8_len(b"\xFFthr\xC3"), 4);
        assert_eq!(complete_utf8_len(b"x\xE2\x82"), 1);
        assert_eq!(complete_utf8_len(b"abc\xFF"), 4);
    }

    fn docker_error(message: &str) -> bollard::errors::Error {
        bollard::errors::Error::DockerResponseServerError {
            status_code: 500,
            message: message.to_string(),
        }
    }

    #[test]
    fn detects_port_already_allocated() {
        let err = docker_error(
            "driver failed programming external connectivity on endpoint x (abc): Bind for 0.0.0.0:2002 failed: port is already allocated",
        );
        assert_eq!(port_in_use_error(&err), Some(Some(2002)));
    }

    #[test]
    fn detects_address_in_use_without_port() {
        let err = docker_error("listen udp: bind: address already in use");
        assert_eq!(port_in_use_error(&err), Some(None));
    }

    #[test]
    fn ignores_other_errors() {
        assert_eq!(port_in_use_error(&docker_error("No such image")), None);
    }

    #[tokio::test]
    async fn rejects_an_invalid_config_and_keeps_the_stored_one() {
        use crate::{shared::ArsaError, test_support};
        use axum::{Extension, extract::State};
        use sea_orm::EntityTrait;

        test_support::init_config();
        let state = test_support::state().await;
        let stored = test_support::add_server(&state, "server", 2001, false).await;

        let mut edited = stored.clone();
        edited.config.game.max_players = 500;
        let result = super::put_server(
            State(state.clone()),
            Extension(test_support::claims(&[test_support::ACCESS_ROLE])),
            crate::shared::AppJson(edited),
        )
        .await;

        assert!(
            matches!(&result, Err(ArsaError::BadRequestMessage(m)) if m.contains("game.maxPlayers")),
            "{:?}",
            result.err()
        );
        let row = crate::models::server::Entity::find_by_id(stored.uuid)
            .one(&state.db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.config, stored.config);
    }

    #[tokio::test]
    async fn rejects_unknown_startup_parameters_and_keeps_the_stored_ones() {
        use crate::{
            models::startup_parameters::StartupParameterValue, shared::ArsaError, test_support,
        };
        use axum::{Extension, extract::State};
        use sea_orm::EntityTrait;

        test_support::init_config();
        let state = test_support::state().await;
        let stored = test_support::add_server(&state, "server", 2001, false).await;

        let mut edited = stored.clone();
        edited
            .startup_parameters_wrapper
            .startup_parameters
            .push(StartupParameterValue {
                parameter: "config".into(),
                enabled: true,
                value: "/somewhere/else.json".into(),
            });
        let result = super::put_server(
            State(state.clone()),
            Extension(test_support::claims(&[test_support::ACCESS_ROLE])),
            crate::shared::AppJson(edited),
        )
        .await;

        assert!(
            matches!(&result, Err(ArsaError::BadRequestMessage(m)) if m.contains("\"config\" is not a startup parameter")),
            "{:?}",
            result.err()
        );
        let row = crate::models::server::Entity::find_by_id(stored.uuid)
            .one(&state.db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            row.startup_parameters_wrapper,
            stored.startup_parameters_wrapper
        );
    }
}

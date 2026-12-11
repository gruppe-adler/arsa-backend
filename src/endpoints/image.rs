use std::{
    collections::HashMap,
    sync::{Arc, LazyLock},
    time::Duration,
};

use axum::{
    Extension,
    extract::{Path, Query, State},
    http::StatusCode,
};
use bollard::{
    container::LogOutput,
    models::{ContainerCreateBody, CreateImageInfo, HostConfig},
    query_parameters::{
        CreateContainerOptionsBuilder, CreateImageOptions, InspectImageOptions,
        ListContainersOptionsBuilder, LogsOptions, RemoveContainerOptionsBuilder,
        RemoveImageOptionsBuilder, StopContainerOptionsBuilder, TagImageOptions,
    },
};
use futures::StreamExt;
use sea_orm::{
    ActiveValue::Set, ColumnTrait, EntityTrait, IntoActiveModel, QueryFilter, TransactionTrait,
    sea_query::OnConflict,
};
use serde::Deserialize;
use tokio::time::{sleep, timeout};
use utoipa::IntoParams;
use uuid::Uuid;

use crate::{
    AppState,
    config::AppConfig,
    endpoints::{
        auth::Claims,
        server::{
            Branch, BranchParams, LOG_SCENARIOS_COUNT, LOG_SCENARIOS_MISSION,
            ListScenariosResponse, ScenarioEntry, get_image_branch_as_string, get_image_name,
            send_message,
        },
    },
    models::{
        self,
        log::LogAction,
        responses::{
            ErrorResponse, ImageVersionResponse, PublishedImageVersion, ServerStatusUpdates,
            SuccessResponse,
        },
        server::ArsStatus,
    },
    registry::{self, BRANCH_LABEL, VERSION_LABEL},
    shared::{AppJson, ArsaError, harden_ars_host_config, log_action_with_detail},
};

/// How often a pull is tried before it counts as failed. Large layers sometimes fail on a dropped
/// connection.
const PULL_ATTEMPTS: usize = 2;

/// Pulls a branch's image in the background: the latest one, or with `version` that version's
/// pinned image, which is then tagged as the branch's image, so the servers start it. Once it
/// succeeded, the containers of the image it replaced are removed, so the servers get one with the
/// new image on their next start, and the old image is removed. If it fails, nothing is removed,
/// the status becomes `RecreatingFailure` and the pull's log stays, so the error can still be read.
pub async fn pull_image(
    state: &Arc<AppState>,
    branch: &Branch,
    version: Option<String>,
    actor: String,
) {
    let branch = *branch;
    let image_name = get_image_name(&branch);
    let pull_name = match &version {
        Some(version) => format!("{}:{version}", AppConfig::get().ars_container),
        None => image_name.clone(),
    };
    // Says in the host log which image was pulled.
    let detail = version
        .as_ref()
        .map(|version| format!("{} {version}", get_image_branch_as_string(&branch)));

    println!("Pulling: {}", pull_name);

    if let Err(err) = status_update(state, models::server::ArsStatus::Recreating).await {
        println!("{:?}", err);
    }

    let _ = log_action_with_detail(
        state,
        LogAction::ImagePullStarted,
        None,
        Some(actor.clone()),
        detail.clone(),
    )
    .await;

    let old_image = state
        .docker
        .inspect_image(&image_name, None::<InspectImageOptions>)
        .await
        .ok()
        .and_then(|image| image.id);

    let state = state.clone();
    tokio::spawn(async move {
        clear_pull_logs(&state).await;

        let pull_id = Uuid::new_v4();
        let mut result = Ok(());
        for attempt in 1..=PULL_ATTEMPTS {
            result = run_pull(&state, &pull_name, &pull_id).await;
            match &result {
                Ok(()) => break,
                Err(err) => eprintln!(
                    "Pulling {pull_name} failed (attempt {attempt} of {PULL_ATTEMPTS}): {err}"
                ),
            }
        }

        if result.is_ok() && pull_name != image_name {
            result = tag_as_branch_image(&state, &pull_name, &branch).await;
            if let Err(err) = &result {
                eprintln!("Can't use {pull_name} as the {image_name} image: {err}");
                record_pull_error(&state, &pull_id, err.clone()).await;
            }
        }

        if result.is_err() {
            if let Err(err) =
                status_update(&state, models::server::ArsStatus::RecreatingFailure).await
            {
                println!("{:?}", err);
            }
            let _ = log_action_with_detail(
                &state,
                LogAction::ImagePullFailed,
                None,
                Some(actor),
                detail,
            )
            .await;
            return;
        }

        remove_replaced_image(&state, &image_name, old_image).await;

        if let Err(err) = send_message(
            &state,
            &ServerStatusUpdates::CreateImageFinished {
                pull_id: pull_id.to_string(),
            },
        ) {
            println!("{:?}", err);
        }

        if let Err(err) = status_update(&state, models::server::ArsStatus::Available).await {
            println!("{:?}", err);
        }

        if let Err(err) = models::pull_log::Entity::delete_many()
            .filter(models::pull_log::Column::PullId.eq(pull_id))
            .exec(&state.db)
            .await
        {
            println!("{:?}", err);
        }

        let _ = log_action_with_detail(
            &state,
            LogAction::ImagePullFinished,
            None,
            Some(actor),
            detail,
        )
        .await;
    });
}

/// Tags the pulled image `pull_name` as the image of `branch` and removes the `pull_name` tag, so
/// the image keeps one tag, like after a pull of the branch's latest image. Refuses an image built
/// for another branch, and removes it again.
async fn tag_as_branch_image(
    state: &Arc<AppState>,
    pull_name: &str,
    branch: &Branch,
) -> Result<(), String> {
    let branch_name = get_image_branch_as_string(branch);
    let labels = state
        .docker
        .inspect_image(pull_name, None::<InspectImageOptions>)
        .await
        .map_err(|err| format!("can't inspect {pull_name}: {err}"))?
        .config
        .and_then(|config| config.labels)
        .unwrap_or_default();

    let result = match labels.get(BRANCH_LABEL) {
        Some(image_branch) if *image_branch != branch_name => Err(format!(
            "{pull_name} is an image of the {image_branch} branch, not of {branch_name}"
        )),
        _ => state
            .docker
            .tag_image(
                pull_name,
                Some(TagImageOptions {
                    repo: Some(AppConfig::get().ars_container.clone()),
                    tag: Some(branch_name),
                }),
            )
            .await
            .map_err(|err| format!("can't tag {pull_name}: {err}")),
    };

    // Without force this only removes the tag while the image has another one.
    if let Err(err) = state
        .docker
        .remove_image(
            pull_name,
            Some(RemoveImageOptionsBuilder::new().build()),
            None,
        )
        .await
    {
        eprintln!("Can't remove the tag {pull_name}: {err}");
    }

    result
}

/// Adds an error to the pull's log, so it is shown with the pull's progress.
async fn record_pull_error(state: &Arc<AppState>, pull_id: &Uuid, message: String) {
    let pull_log = models::pull_log::Model {
        id: Uuid::new_v4().to_string(),
        pull_id: *pull_id,
        error_detail_message: message,
        ..Default::default()
    };
    if let Err(err) = models::pull_log::Entity::insert(pull_log.clone().into_active_model())
        .exec(&state.db)
        .await
    {
        println!("{:?}", err);
    }
    if let Err(err) = send_message(
        state,
        &ServerStatusUpdates::CreateImageProgress { info: pull_log },
    ) {
        println!("{:?}", err);
    }
}

/// Runs one pull and forwards its progress. Fails if Docker reported an error, or if the image
/// doesn't exist afterwards.
async fn run_pull(state: &Arc<AppState>, image_name: &str, pull_id: &Uuid) -> Result<(), String> {
    let mut stream = state.docker.create_image(
        Some(CreateImageOptions {
            from_image: Some(image_name.to_owned()),
            ..Default::default()
        }),
        None,
        None,
    );

    let mut error = None;
    while let Some(msg) = stream.next().await {
        if let Some(err) = pull_error(&msg) {
            error = Some(err);
        }
        if let Err(err) = send_pull_message(state, pull_id, msg).await {
            println!("{:?}", err);
        }
    }

    if let Some(err) = error {
        return Err(err);
    }
    match state
        .docker
        .inspect_image(image_name, None::<InspectImageOptions>)
        .await
    {
        Ok(_) => Ok(()),
        Err(err) => Err(format!("the image is missing after the pull: {err}")),
    }
}

/// The error in a message of the pull stream, if it is one.
fn pull_error(msg: &Result<CreateImageInfo, bollard::errors::Error>) -> Option<String> {
    match msg {
        Err(err) => Some(err.to_string()),
        Ok(info) => info.error_detail.as_ref().map(|detail| {
            detail
                .message
                .clone()
                .unwrap_or_else(|| "unknown error".to_string())
        }),
    }
}

/// Removes the logs of earlier pulls, such as failed ones, and tells the clients to drop them.
async fn clear_pull_logs(state: &Arc<AppState>) {
    let logs = match models::pull_log::Entity::find().all(&state.db).await {
        Ok(logs) => logs,
        Err(err) => {
            println!("{:?}", err);
            return;
        }
    };
    let mut pull_ids: Vec<Uuid> = logs.into_iter().map(|log| log.pull_id).collect();
    pull_ids.sort();
    pull_ids.dedup();

    if let Err(err) = models::pull_log::Entity::delete_many()
        .exec(&state.db)
        .await
    {
        println!("{:?}", err);
        return;
    }
    for pull_id in pull_ids {
        let _ = send_message(
            state,
            &ServerStatusUpdates::CreateImageFinished {
                pull_id: pull_id.to_string(),
            },
        );
    }
}

/// Stops and removes the containers of the image a pull replaced, then removes that image. Does
/// nothing if the pull didn't change the image.
async fn remove_replaced_image(state: &Arc<AppState>, image_name: &str, old_image: Option<String>) {
    let Some(old_image) = old_image else {
        return;
    };
    let new_image = state
        .docker
        .inspect_image(image_name, None::<InspectImageOptions>)
        .await
        .ok()
        .and_then(|image| image.id);
    if new_image.as_deref() == Some(old_image.as_str()) {
        return;
    }

    // The tag already points to the new image, so look the containers up by the old image's id.
    let filters = HashMap::from([("ancestor".to_string(), vec![old_image.clone()])]);
    let containers = match state
        .docker
        .list_containers(Some(
            ListContainersOptionsBuilder::new()
                .all(true)
                .filters(&filters)
                .build(),
        ))
        .await
    {
        Ok(containers) => containers,
        Err(err) => {
            eprintln!("Can't list the containers of the replaced image {old_image}: {err}");
            return;
        }
    };

    for container in containers {
        let Some(id) = container.id else {
            continue;
        };
        // Stopping a container that isn't running fails, which is fine before removing it.
        let _ = state.docker.stop_container(&id, None).await;
        if let Err(err) = state
            .docker
            .remove_container(
                &id,
                Some(RemoveContainerOptionsBuilder::new().force(true).build()),
            )
            .await
        {
            eprintln!("Can't remove container {id} of the replaced image: {err}");
        }
    }

    // Without force, Docker keeps the image if another tag or a container still uses it.
    if let Err(err) = state
        .docker
        .remove_image(
            &old_image,
            Some(RemoveImageOptionsBuilder::new().build()),
            None,
        )
        .await
    {
        eprintln!("Kept the replaced image {old_image}: {err}");
    }
}

pub async fn send_pull_message(
    state: &Arc<AppState>,
    pull_id: &Uuid,
    msg: Result<CreateImageInfo, bollard::errors::Error>,
) -> Result<(), ArsaError> {
    let pull_log = match msg {
        Ok(info) => {
            let mut id = info.id.unwrap_or_default();
            if id.is_empty() {
                id = Uuid::new_v4().to_string();
            }
            models::pull_log::Model {
                id,
                pull_id: *pull_id,
                error_detail_code: info
                    .error_detail
                    .as_ref()
                    .and_then(|x| x.code)
                    .unwrap_or_default(),
                error_detail_message: info
                    .error_detail
                    .and_then(|x| x.message)
                    .unwrap_or_default(),
                status: info.status.unwrap_or_default(),
                progress_detail_current: info
                    .progress_detail
                    .as_ref()
                    .and_then(|x| x.current)
                    .unwrap_or_default(),
                progress_detail_total: info
                    .progress_detail
                    .and_then(|x| x.total)
                    .unwrap_or_default(),
            }
        }
        Err(err) => models::pull_log::Model {
            id: Uuid::new_v4().to_string(),
            pull_id: *pull_id,
            error_detail_message: err.to_string(),
            ..Default::default()
        },
    };

    let _ = models::pull_log::Entity::insert(pull_log.clone().into_active_model())
        .on_conflict(
            OnConflict::column(models::pull_log::Column::Id)
                .update_columns([
                    models::pull_log::Column::PullId,
                    models::pull_log::Column::Status,
                    models::pull_log::Column::ProgressDetailCurrent,
                    models::pull_log::Column::ProgressDetailTotal,
                    models::pull_log::Column::ErrorDetailCode,
                    models::pull_log::Column::ErrorDetailMessage,
                ])
                .to_owned(),
        )
        .exec(&state.db)
        .await?;

    send_message(
        state,
        &ServerStatusUpdates::CreateImageProgress { info: pull_log },
    )?;

    Ok(())
}

pub async fn status_update(
    state: &Arc<AppState>,
    status: models::server::ArsStatus,
) -> Result<(), ArsaError> {
    let mut status_lock = state.status.lock().await;
    *status_lock = status.clone();

    send_message(
        state,
        &ServerStatusUpdates::ArsStatusUpdate { ars_status: status },
    )?;

    Ok(())
}

#[utoipa::path(
    get,
    tag = "image",
    path = "/pull/logs",
    responses(
        (status = OK, description = "Pull logs", body = Vec<models::pull_log::Model>),
    )
)]
pub async fn get_pull_logs(
    State(state): State<Arc<AppState>>,
    Extension(claims): Extension<Claims>,
) -> Result<AppJson<Vec<models::pull_log::Model>>, ArsaError> {
    if !claims.has_role(&AppConfig::get().admin_role) {
        return Err(ArsaError::Unauthorized);
    }

    let logs = models::pull_log::Entity::find().all(&state.db).await?;

    Ok(AppJson(logs))
}

#[utoipa::path(
    get,
    tag = "image",
    path = "/image-version/{branch}",
    params(BranchParams),
    responses((status = OK, description = "Version of the image for the branch, or \"n/a\" if it isn't pulled", body = ImageVersionResponse))
)]
pub async fn get_image_version(
    State(state): State<Arc<AppState>>,
    Path(branch): Path<BranchParams>,
) -> Result<AppJson<ImageVersionResponse>, ArsaError> {
    let inspect_result = state
        .docker
        .inspect_image(&get_image_name(&branch.branch), None::<InspectImageOptions>)
        .await;

    let image_inspect = match inspect_result {
        Ok(result) => result,
        Err(err) => {
            if let bollard::errors::Error::DockerResponseServerError {
                status_code,
                message: _,
            } = &err
                && *status_code == 404
            {
                return Ok(AppJson(ImageVersionResponse {
                    version: "n/a".to_owned(),
                }));
            } else {
                return Err(err.into());
            }
        }
    };

    match image_inspect
        .config
        .and_then(|x| x.labels)
        .and_then(|x| x.get(VERSION_LABEL).cloned())
    {
        Some(version) => Ok(AppJson(ImageVersionResponse {
            version: version.to_owned(),
        })),
        None => Ok(AppJson(ImageVersionResponse {
            version: "n/a".to_owned(),
        })),
    }
}

#[utoipa::path(
    put,
    tag = "image",
    path = "/scenarios/{branch}",
    params(BranchParams),
    responses(
        (status = ACCEPTED, description = "Scenario update started. The result is sent over the websocket as a `scenariosUpdateFinished` message.", body = SuccessResponse),
        (status = NOT_FOUND, description = "Image not found", body = ErrorResponse),
        (status = CONFLICT, description = "An update for this branch is already running", body = ErrorResponse),
        (status = INTERNAL_SERVER_ERROR, description = "Failed to inspect image", body = ErrorResponse),
    )
)]
pub async fn update_scenarios_from_branch(
    State(state): State<Arc<AppState>>,
    Path(branch): Path<BranchParams>,
    Extension(claims): Extension<Claims>,
) -> Result<(StatusCode, AppJson<SuccessResponse>), ArsaError> {
    if !claims.has_role(&AppConfig::get().admin_role) {
        return Err(ArsaError::Unauthorized);
    }

    let branch = branch.branch;
    let image_name = get_image_name(&branch);
    if let Err(err) = state
        .docker
        .inspect_image(&image_name, None::<InspectImageOptions>)
        .await
    {
        if let bollard::errors::Error::DockerResponseServerError {
            status_code: 404, ..
        } = &err
        {
            return Err(ArsaError::NotFound);
        }
        return Err(err.into());
    }

    let guard = ScenarioUpdateGuard::acquire(branch).ok_or(ArsaError::Conflict)?;

    /*
        Listing takes ~16s, so it runs detached instead of inside the request.
        Browsers don't keep a silent request open that long: creating the container adds a
        network interface, and Firefox drops connections that stay quiet for 5s after a network
        change. That cancelled the handler halfway through, leaving the container behind and
        the list unchanged.
    */
    tokio::spawn(async move {
        let _guard = guard;
        let message = match update_scenarios(&state, branch, image_name).await {
            Ok(count) => ServerStatusUpdates::ScenariosUpdateFinished {
                branch,
                success: true,
                count,
                error: None,
            },
            Err(err) => {
                println!("Scenario update failed: {:?}", err);
                ServerStatusUpdates::ScenariosUpdateFinished {
                    branch,
                    success: false,
                    count: 0,
                    error: Some(match err {
                        ArsaError::UnknownError(message) => message,
                        other => format!("{:?}", other),
                    }),
                }
            }
        };
        if let Err(err) = send_message(&state, &message) {
            println!("{:?}", err);
        }
    });

    Ok((
        StatusCode::ACCEPTED,
        AppJson(SuccessResponse { success: true }),
    ))
}

/// Branches with a scenario update in progress, so two updates of one branch can't race.
static SCENARIO_UPDATES_RUNNING: LazyLock<std::sync::Mutex<Vec<Branch>>> =
    LazyLock::new(Default::default);

struct ScenarioUpdateGuard(Branch);

impl ScenarioUpdateGuard {
    fn acquire(branch: Branch) -> Option<Self> {
        let mut running = SCENARIO_UPDATES_RUNNING
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        if running.contains(&branch) {
            return None;
        }
        running.push(branch);
        Some(Self(branch))
    }
}

impl Drop for ScenarioUpdateGuard {
    fn drop(&mut self) {
        SCENARIO_UPDATES_RUNNING
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .retain(|branch| *branch != self.0);
    }
}

/// Lists the image's scenarios and replaces the stored list for `branch`.
/// Returns the number of scenarios stored.
async fn update_scenarios(
    state: &Arc<AppState>,
    branch: Branch,
    image_name: String,
) -> Result<u32, ArsaError> {
    let container_name = format!(
        "list-scenarios-{}-{}",
        get_image_branch_as_string(&branch),
        Uuid::new_v4()
    );

    let create_options = CreateContainerOptionsBuilder::default()
        .name(&container_name)
        .build();

    let config = ContainerCreateBody {
        image: Some(image_name),
        // Without -profile the server uses $HOME, which isn't writable for ARSA_ARS_USER in older images.
        cmd: Some(vec![
            "-listScenarios".to_string(),
            "-profile".to_string(),
            "/tmp/profile".to_string(),
        ]),
        user: Some(AppConfig::get().ars_user.clone()),
        host_config: Some(harden_ars_host_config(HostConfig {
            network_mode: Some("bridge".to_string()),
            ..Default::default()
        })),
        ..Default::default()
    };

    state
        .docker
        .create_container(Some(create_options), config)
        .await?;

    let listed = list_scenarios(state, &container_name).await;

    let _ = state
        .docker
        .remove_container(
            &container_name,
            Some(RemoveContainerOptionsBuilder::new().force(true).build()),
        )
        .await;

    let (entry_count, scenarios) = listed?;

    // Don't replace the stored list with a partial one.
    if scenarios.is_empty() || (scenarios.len() as u32) < entry_count {
        return Err(ArsaError::UnknownError(format!(
            "Only parsed {} of {} scenarios from the server output, keeping the existing list",
            scenarios.len(),
            entry_count
        )));
    }

    let count = scenarios.len() as u32;
    let scenarios = scenarios
        .into_iter()
        .map(|(path, name)| models::scenarios::ActiveModel {
            branch: Set(branch),
            path: Set(path),
            name: Set(name),
        });

    let txn = state.db.begin().await?;
    models::scenarios::Entity::delete_many()
        .filter(models::scenarios::Column::Branch.eq(branch))
        .exec(&txn)
        .await?;
    models::scenarios::Entity::insert_many(scenarios)
        .exec(&txn)
        .await?;
    txn.commit().await?;

    Ok(count)
}

/// Starts the container and parses its `-listScenarios` output.
/// Returns the announced scenario count and the parsed `(path, name)` pairs.
async fn list_scenarios(
    state: &Arc<AppState>,
    container_name: &str,
) -> Result<(u32, Vec<(String, String)>), ArsaError> {
    state.docker.start_container(container_name, None).await?;

    let mut logs = state.docker.logs(
        container_name,
        Some(LogsOptions {
            follow: true,
            stdout: true,
            stderr: true,
            timestamps: false,
            tail: "all".to_string(),
            ..Default::default()
        }),
    );

    /*
        Without a TTY the server block-buffers stdout (8 KB), so the scenario list stalls
        partway and the rest only appears when the process exits.
        So we gracefully stop the server with a 'SIGINT' after 15s, which flushes the remaining scenarios to the log.
    */
    let stop_state = state.clone();
    let stop_container_name = container_name.to_string();
    let stopper = tokio::spawn(async move {
        sleep(Duration::from_secs(15)).await;
        let _ = stop_state
            .docker
            .stop_container(
                &stop_container_name,
                Some(StopContainerOptionsBuilder::new().signal("SIGINT").build()),
            )
            .await;
    });

    let mut entry_count = 0_u32;
    let mut scenarios: Vec<(String, String)> = Vec::new();

    let _ = timeout(Duration::from_secs(30), async {
        while let Some(chunk) = logs.next().await {
            let Ok(LogOutput::StdOut { message }) = chunk else {
                continue;
            };
            let line = String::from_utf8_lossy(&message);

            if entry_count == 0
                && let Some(count) = LOG_SCENARIOS_COUNT
                    .captures(&line)
                    .and_then(|matches| matches.name("MissionCount"))
                    .and_then(|count| count.as_str().parse::<u32>().ok())
            {
                entry_count = count;
            }

            if let Some(matches) = LOG_SCENARIOS_MISSION.captures(&line)
                && let (Some(path), Some(name)) = (matches.name("Path"), matches.name("Name"))
                && !scenarios.iter().any(|(known, _)| known == path.as_str())
            {
                scenarios.push((path.as_str().to_string(), name.as_str().to_string()));
            }

            if entry_count > 0 && scenarios.len() as u32 >= entry_count {
                break;
            }
        }
    })
    .await;

    stopper.abort();

    Ok((entry_count, scenarios))
}

#[utoipa::path(
    get,
    tag = "image",
    path = "/scenarios/{branch}",
    params(BranchParams),
    responses(
        (status = OK, description = "Scenarios list returned successfully", body = ListScenariosResponse),
        (status = INTERNAL_SERVER_ERROR, description = "Failed to get scenarios", body = ErrorResponse),
    )
)]
pub async fn get_scenarios_from_branch(
    State(state): State<Arc<AppState>>,
    Path(branch): Path<BranchParams>,
) -> Result<AppJson<ListScenariosResponse>, ArsaError> {
    let scenarios = models::scenarios::Entity::find()
        .filter(models::scenarios::Column::Branch.eq(branch.branch))
        .all(&state.db)
        .await?
        .into_iter()
        .map(|x| ScenarioEntry {
            name: x.name,
            path: x.path,
        })
        .collect();

    Ok(AppJson(ListScenariosResponse {
        branch: branch.branch,
        scenarios,
    }))
}

#[derive(IntoParams, Deserialize)]
#[into_params(parameter_in = Query)]
pub struct PullImageQuery {
    /// Version to pull, one of `/image-versions/{branch}`. Omit to pull the branch's latest image.
    #[param(example = "1.9.0.42")]
    pub version: Option<String>,
}

#[utoipa::path(
    post,
    tag = "image",
    path = "/pull/image/{branch}",
    params(BranchParams, PullImageQuery),
    responses(
        (status = OK, description = "Image pull started, progress is sent over the WebSocket", body = SuccessResponse),
        (status = BAD_REQUEST, description = "A pull is already running, or the version isn't a version", body = ErrorResponse),
    )
)]
pub async fn post_pull_image(
    State(state): State<Arc<AppState>>,
    Path(branch): Path<BranchParams>,
    Query(query): Query<PullImageQuery>,
    Extension(claims): Extension<Claims>,
) -> Result<AppJson<SuccessResponse>, ArsaError> {
    if !claims.has_role(&AppConfig::get().admin_role) {
        return Err(ArsaError::Unauthorized);
    }

    let version = query.version.filter(|version| !version.is_empty());
    if let Some(version) = &version
        && !registry::is_version_tag(version)
    {
        return Err(ArsaError::BadRequestMessage(format!(
            "{version} is not a version like 1.9.0.42"
        )));
    }

    if *(state.status.lock().await) == ArsStatus::Recreating {
        return Err(ArsaError::BadRequest);
    }

    // The servers keep running while the image downloads. Their containers are replaced once the
    // pull succeeded, see pull_image.
    pull_image(&state, &branch.branch, version, claims.get_user()).await;

    Ok(AppJson(SuccessResponse { success: true }))
}

#[utoipa::path(
    get,
    tag = "image",
    path = "/image-versions/{branch}",
    params(BranchParams),
    responses(
        (status = OK, description = "Versions of the branch's image that can be pulled, newest first", body = Vec<PublishedImageVersion>),
        (status = INTERNAL_SERVER_ERROR, description = "The registry can't be read", body = ErrorResponse),
    )
)]
pub async fn get_image_versions(
    Path(branch): Path<BranchParams>,
    Extension(claims): Extension<Claims>,
) -> Result<AppJson<Vec<PublishedImageVersion>>, ArsaError> {
    if !claims.has_role(&AppConfig::get().admin_role) {
        return Err(ArsaError::Unauthorized);
    }

    let branch_name = get_image_branch_as_string(&branch.branch);
    let versions = registry::list_published_versions(&AppConfig::get().ars_container)
        .await?
        .into_iter()
        .filter(|version| version.info.branch.as_deref() == Some(branch_name.as_str()))
        .map(|version| PublishedImageVersion {
            version: version.tag,
            created: version.info.created,
        })
        .collect();

    Ok(AppJson(versions))
}

#[utoipa::path(
    get,
    tag = "image",
    path = "/status",
    responses((status = OK, description = "Current status of the ARS service", body = crate::models::server::ArsStatus))
)]
pub async fn get_status(
    State(state): State<Arc<AppState>>,
) -> Result<AppJson<crate::models::server::ArsStatus>, ArsaError> {
    Ok(AppJson(state.status.lock().await.clone()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use bollard::models::ErrorDetail;

    #[test]
    fn finds_errors_in_the_pull_stream() {
        let progress = CreateImageInfo {
            status: Some("Downloading".to_string()),
            ..Default::default()
        };
        assert_eq!(pull_error(&Ok(progress)), None);

        let failed = CreateImageInfo {
            error_detail: Some(ErrorDetail {
                code: None,
                message: Some("unexpected EOF".to_string()),
            }),
            ..Default::default()
        };
        assert_eq!(pull_error(&Ok(failed)), Some("unexpected EOF".to_string()));

        let without_message = CreateImageInfo {
            error_detail: Some(ErrorDetail::default()),
            ..Default::default()
        };
        assert_eq!(
            pull_error(&Ok(without_message)),
            Some("unknown error".to_string())
        );

        let stream_error = bollard::errors::Error::DockerStreamError {
            error: "connection reset".to_string(),
        };
        assert!(pull_error(&Err(stream_error)).is_some());
    }
}

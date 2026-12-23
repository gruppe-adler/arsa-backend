//! Deleted servers, kept for a while so they can be restored.
//!
//! Archiving moves the server's row into `archived_server` and leaves its files and bans where
//! they are, minus the downloaded addons, which the server fetches again when it starts.

use std::{collections::HashMap, path::Path as FsPath, sync::Arc, time::Duration};

use axum::{
    Extension,
    extract::{Path, State},
};
use chrono::{DateTime, TimeDelta, Utc};
use sea_orm::{
    ActiveModelTrait, ActiveValue::Set, ColumnTrait, EntityTrait, QueryFilter, QueryOrder,
    TransactionTrait, prelude::Uuid,
};
use serde::Serialize;
use tokio::{fs, task::JoinHandle};
use utoipa::ToSchema;

use crate::{
    AppState,
    endpoints::{
        auth::Claims,
        server::{create_dirs, get_addons_path, get_server_path, get_size_from_path},
        settings::load_settings,
    },
    models::{
        self,
        log::LogAction,
        requests::IdParams,
        responses::{ErrorResponse, SuccessResponse},
    },
    shared::{AppJson, ArsaError, log_action, log_action_with_detail},
};

/// How often archived servers past the retention are looked for
const PURGE_INTERVAL: Duration = Duration::from_secs(60 * 60);

#[derive(Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct ArchivedServerResponse {
    pub uuid: Uuid,
    pub name: String,
    pub archived_at: DateTime<Utc>,
    /// Name of the user who deleted the server
    pub archived_by: Option<String>,
    /// Bytes the server's files take
    pub size: u64,
    /// When the server is removed for good. Empty when archived servers are kept until someone
    /// removes them.
    pub expires_at: Option<DateTime<Utc>>,
}

/// Moves the server's row into the archive and removes its downloaded addons.
/// Its container must already be gone.
pub async fn archive_server(
    state: &Arc<AppState>,
    mut server: models::server::Model,
    archived_by: Option<String>,
) -> Result<(), ArsaError> {
    server.is_running = false;
    server.player_count = 0;
    let id = server.uuid;

    let txn = state.db.begin().await?;
    models::archived_server::ActiveModel {
        uuid: Set(id),
        name: Set(server.name.clone()),
        archived_at: Set(Utc::now()),
        archived_by: Set(archived_by),
        server: Set(serde_json::to_value(&server)?),
    }
    .insert(&txn)
    .await?;
    models::server::Entity::delete_by_id(id).exec(&txn).await?;
    txn.commit().await?;

    remove_dir_if_exists(&get_addons_path(&id).await?).await
}

/// Removes what a server leaves behind once its row is gone: its bans and its files.
pub async fn delete_server_data(state: &Arc<AppState>, id: &Uuid) -> Result<(), ArsaError> {
    models::ban::Entity::delete_many()
        .filter(models::ban::Column::ServerId.eq(*id))
        .exec(&state.db)
        .await?;
    remove_dir_if_exists(&get_server_path(id).await?).await
}

async fn remove_dir_if_exists(path: &FsPath) -> Result<(), ArsaError> {
    match fs::remove_dir_all(path).await {
        Err(err) if err.kind() != std::io::ErrorKind::NotFound => Err(err.into()),
        _ => Ok(()),
    }
}

fn expires_at(archived_at: DateTime<Utc>, retention_days: u32) -> Option<DateTime<Utc>> {
    if retention_days == 0 {
        return None;
    }
    archived_at.checked_add_signed(TimeDelta::days(retention_days.into()))
}

#[utoipa::path(
    get,
    tag = "archive",
    path = "/archive",
    responses(
        (status = OK, description = "Archived servers, the latest first", body = Vec<ArchivedServerResponse>)
    )
)]
pub async fn get_archived_servers(
    State(state): State<Arc<AppState>>,
) -> Result<AppJson<Vec<ArchivedServerResponse>>, ArsaError> {
    let retention_days = load_settings(&state).await?.archive_retention_days;
    let archived = models::archived_server::Entity::find()
        .order_by_desc(models::archived_server::Column::ArchivedAt)
        .all(&state.db)
        .await?;

    let user_ids: Vec<String> = archived
        .iter()
        .filter_map(|a| a.archived_by.clone())
        .collect();
    let user_names: HashMap<String, String> = models::user::Entity::find()
        .filter(models::user::Column::Id.is_in(user_ids))
        .all(&state.db)
        .await?
        .into_iter()
        .map(|u| (u.id, u.name))
        .collect();

    let mut response = Vec::with_capacity(archived.len());
    for a in archived {
        response.push(ArchivedServerResponse {
            size: get_size_from_path(&get_server_path(&a.uuid).await?).await?,
            expires_at: expires_at(a.archived_at, retention_days),
            archived_by: a
                .archived_by
                .map(|id| user_names.get(&id).cloned().unwrap_or(id)),
            uuid: a.uuid,
            name: a.name,
            archived_at: a.archived_at,
        });
    }
    Ok(AppJson(response))
}

#[utoipa::path(
    post,
    tag = "archive",
    path = "/archive/{id}/restore",
    params(IdParams),
    responses(
        (status = OK, description = "The server is back in the server list, stopped", body = SuccessResponse),
        (status = NOT_FOUND, description = "No archived server has this id", body = ErrorResponse),
        (status = BAD_REQUEST, description = "The archived server can't be read any more", body = ErrorResponse),
        (status = CONFLICT, description = "A server with this id exists already", body = ErrorResponse)
    )
)]
pub async fn restore_archived_server(
    State(state): State<Arc<AppState>>,
    Path(IdParams { id }): Path<IdParams>,
    Extension(claims): Extension<Claims>,
) -> Result<AppJson<SuccessResponse>, ArsaError> {
    let archived = models::archived_server::Entity::find_by_id(id)
        .one(&state.db)
        .await?
        .ok_or(ArsaError::NotFound)?;
    let server: models::server::Model = serde_json::from_value(archived.server).map_err(|err| {
        ArsaError::BadRequestMessage(format!("The archived server can't be read: {err}"))
    })?;

    if models::server::Entity::find_by_id(id)
        .one(&state.db)
        .await?
        .is_some()
    {
        return Err(ArsaError::ConflictMessage(
            "A server with this id exists already".to_string(),
        ));
    }

    // Its config isn't checked here: saving and starting the server check it, and a restored
    // server whose ports or port group are gone can still be fixed in the editor.
    let txn = state.db.begin().await?;
    models::server::ActiveModel {
        uuid: Set(id),
        name: Set(server.name),
        is_running: Set(false),
        branch: Set(server.branch),
        player_count: Set(0),
        config: Set(server.config),
        startup_parameters_wrapper: Set(server.startup_parameters_wrapper),
    }
    .insert(&txn)
    .await?;
    models::archived_server::Entity::delete_by_id(id)
        .exec(&txn)
        .await?;
    txn.commit().await?;

    create_dirs(id).await?;

    let _ = log_action(
        &state,
        LogAction::ServerRestored,
        Some(id),
        Some(claims.get_user()),
    )
    .await;

    Ok(AppJson(SuccessResponse { success: true }))
}

#[utoipa::path(
    delete,
    tag = "archive",
    path = "/archive/{id}",
    params(IdParams),
    responses(
        (status = OK, description = "The archived server and its files were deleted for good", body = SuccessResponse),
        (status = NOT_FOUND, description = "No archived server has this id", body = ErrorResponse)
    )
)]
pub async fn delete_archived_server(
    State(state): State<Arc<AppState>>,
    Path(IdParams { id }): Path<IdParams>,
    Extension(claims): Extension<Claims>,
) -> Result<AppJson<SuccessResponse>, ArsaError> {
    let deleted = models::archived_server::Entity::delete_by_id(id)
        .exec(&state.db)
        .await?;
    if deleted.rows_affected == 0 {
        return Err(ArsaError::NotFound);
    }
    delete_server_data(&state, &id).await?;

    let _ = log_action(
        &state,
        LogAction::ServerDeleted,
        Some(id),
        Some(claims.get_user()),
    )
    .await;

    Ok(AppJson(SuccessResponse { success: true }))
}

/// Deletes the archived servers whose retention ran out. Returns how many.
pub async fn purge_expired_archives(state: &Arc<AppState>) -> Result<usize, ArsaError> {
    let retention_days = load_settings(state).await?.archive_retention_days;
    if retention_days == 0 {
        return Ok(0);
    }
    let cutoff = Utc::now() - TimeDelta::days(retention_days.into());
    let expired = models::archived_server::Entity::find()
        .filter(models::archived_server::Column::ArchivedAt.lt(cutoff))
        .all(&state.db)
        .await?;

    for archived in &expired {
        models::archived_server::Entity::delete_by_id(archived.uuid)
            .exec(&state.db)
            .await?;
        delete_server_data(state, &archived.uuid).await?;
        let _ = log_action_with_detail(
            state,
            LogAction::ServerDeleted,
            Some(archived.uuid),
            None,
            Some(format!(
                "{} was archived for {retention_days} days",
                archived.name
            )),
        )
        .await;
    }
    Ok(expired.len())
}

/// Purges expired archived servers now and then every hour.
pub fn spawn_archive_purge(state: Arc<AppState>) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(PURGE_INTERVAL);
        loop {
            interval.tick().await;
            if let Err(err) = purge_expired_archives(&state).await {
                eprintln!("Can't delete expired archived servers: {err:?}");
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        endpoints::server::{DeleteServerParams, delete_server},
        test_support,
    };
    use axum::extract::Query;

    fn claims() -> Extension<Claims> {
        Extension(test_support::claims(&[test_support::ACCESS_ROLE]))
    }

    async fn add_ban(state: &Arc<AppState>, server_id: Uuid) {
        models::ban::ActiveModel {
            id: Set(Uuid::new_v4()),
            server_id: Set(server_id),
            identity_id: Set("player".to_string()),
            name: Set("Player".to_string()),
            reason: Set(None),
            duration_secs: Set(0),
            banned_at: Set(Utc::now()),
            banned_by: Set(None),
            removed_at: Set(None),
            removed_by: Set(None),
        }
        .insert(&state.db)
        .await
        .unwrap();
    }

    async fn bans_of(state: &Arc<AppState>, server_id: Uuid) -> usize {
        models::ban::Entity::find()
            .filter(models::ban::Column::ServerId.eq(server_id))
            .all(&state.db)
            .await
            .unwrap()
            .len()
    }

    async fn archive_aged(state: &Arc<AppState>, name: &str, days: i64) -> Uuid {
        let server = test_support::add_server(state, name, 2001, false).await;
        let id = server.uuid;
        archive_server(state, server, None).await.unwrap();
        let mut archived: models::archived_server::ActiveModel =
            models::archived_server::Entity::find_by_id(id)
                .one(&state.db)
                .await
                .unwrap()
                .unwrap()
                .into();
        archived.archived_at = Set(Utc::now() - TimeDelta::days(days));
        archived.update(&state.db).await.unwrap();
        id
    }

    #[tokio::test]
    async fn restores_an_archived_server_as_it_was() {
        test_support::init_config();
        let state = test_support::state().await;
        test_support::add_user(&state).await;
        let stored = test_support::add_server(&state, "server", 2001, true).await;
        add_ban(&state, stored.uuid).await;

        archive_server(&state, stored.clone(), Some("test-user".to_string()))
            .await
            .unwrap();

        assert!(
            models::server::Entity::find_by_id(stored.uuid)
                .one(&state.db)
                .await
                .unwrap()
                .is_none()
        );
        let listed = get_archived_servers(State(state.clone())).await.unwrap().0;
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].name, "server");
        assert_eq!(listed[0].archived_by.as_deref(), Some("Test User"));
        assert!(listed[0].expires_at.is_some());

        restore_archived_server(
            State(state.clone()),
            Path(IdParams { id: stored.uuid }),
            claims(),
        )
        .await
        .unwrap();
        // Restoring makes the server's folders again.
        let _ = fs::remove_dir_all(get_server_path(&stored.uuid).await.unwrap()).await;

        let restored = models::server::Entity::find_by_id(stored.uuid)
            .one(&state.db)
            .await
            .unwrap()
            .unwrap();
        // As the API gives it: a parameter with no value is the same as one that is off with its
        // default value, which is how the archive has it.
        assert_eq!(
            serde_json::to_value(&restored).unwrap(),
            serde_json::to_value(models::server::Model {
                is_running: false,
                ..stored.clone()
            })
            .unwrap()
        );
        assert_eq!(bans_of(&state, stored.uuid).await, 1);
        assert!(
            models::archived_server::Entity::find()
                .all(&state.db)
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn restoring_an_unknown_server_is_not_found() {
        test_support::init_config();
        let state = test_support::state().await;

        let result = restore_archived_server(
            State(state.clone()),
            Path(IdParams { id: Uuid::new_v4() }),
            claims(),
        )
        .await;

        assert!(matches!(result, Err(ArsaError::NotFound)));
    }

    #[tokio::test]
    async fn purges_only_archives_past_the_retention() {
        test_support::init_config();
        let state = test_support::state().await;
        let old = archive_aged(&state, "old", 31).await;
        let recent = archive_aged(&state, "recent", 1).await;
        add_ban(&state, old).await;

        assert_eq!(purge_expired_archives(&state).await.unwrap(), 1);

        let left: Vec<Uuid> = models::archived_server::Entity::find()
            .all(&state.db)
            .await
            .unwrap()
            .into_iter()
            .map(|a| a.uuid)
            .collect();
        assert_eq!(left, [recent]);
        assert_eq!(bans_of(&state, old).await, 0);
    }

    #[tokio::test]
    async fn keeps_archives_when_the_retention_is_off() {
        test_support::init_config();
        let state = test_support::state().await;
        models::settings::ActiveModel {
            id: Set(models::settings::SETTINGS_ID),
            port_groups_only: Set(false),
            archive_retention_days: Set(0),
        }
        .insert(&state.db)
        .await
        .unwrap();
        archive_aged(&state, "old", 400).await;

        assert_eq!(purge_expired_archives(&state).await.unwrap(), 0);
        let listed = get_archived_servers(State(state.clone())).await.unwrap().0;
        assert_eq!(listed[0].expires_at, None);
    }

    /// Talks to Docker, which answers that the server has no container.
    #[tokio::test]
    async fn deleting_a_server_archives_it_unless_permanent() {
        test_support::init_config();
        let state = test_support::state().await;
        let archived = test_support::add_server(&state, "archived", 2001, false).await;
        let deleted = test_support::add_server(&state, "deleted", 2004, false).await;
        add_ban(&state, deleted.uuid).await;

        for (server, permanent) in [(&archived, false), (&deleted, true)] {
            delete_server(
                State(state.clone()),
                Path(IdParams { id: server.uuid }),
                Query(DeleteServerParams { permanent }),
                claims(),
            )
            .await
            .unwrap();
        }

        assert!(
            models::server::Entity::find()
                .all(&state.db)
                .await
                .unwrap()
                .is_empty()
        );
        let listed = get_archived_servers(State(state.clone())).await.unwrap().0;
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].uuid, archived.uuid);
        assert_eq!(bans_of(&state, deleted.uuid).await, 0);
    }

    /// Needs Docker and the busybox image: `docker pull busybox`.
    #[tokio::test]
    #[ignore]
    async fn deleting_a_running_server_removes_its_container() {
        use bollard::{
            models::ContainerCreateBody, query_parameters::CreateContainerOptionsBuilder,
        };

        test_support::init_config();
        let state = test_support::state().await;
        let server = test_support::add_server(&state, "running", 2001, true).await;
        let name = server.uuid.to_string();
        state
            .docker
            .create_container(
                Some(CreateContainerOptionsBuilder::new().name(&name).build()),
                ContainerCreateBody {
                    image: Some("busybox".to_string()),
                    cmd: Some(vec!["sleep".to_string(), "600".to_string()]),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        state.docker.start_container(&name, None).await.unwrap();

        delete_server(
            State(state.clone()),
            Path(IdParams { id: server.uuid }),
            Query(DeleteServerParams { permanent: false }),
            claims(),
        )
        .await
        .unwrap();

        assert!(state.docker.inspect_container(&name, None).await.is_err());
        let listed = get_archived_servers(State(state.clone())).await.unwrap().0;
        assert_eq!(listed[0].uuid, server.uuid);
    }
}

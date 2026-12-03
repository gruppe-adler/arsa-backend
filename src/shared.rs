use axum::{
    extract::rejection::JsonRejection,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use bollard::{
    Docker,
    models::{HostConfig, NetworkCreateRequest},
};
use chrono::Utc;
use sea_orm::{ActiveModelTrait, ActiveValue::Set, DbErr, EntityTrait};
use serde::{Deserialize, Serialize};
use std::{collections::HashMap, sync::Arc};
use utoipa::{IntoParams, ToSchema};
use uuid::Uuid;

use crate::{
    AppState,
    config::AppConfig,
    endpoints::server::send_message,
    models::{
        self,
        log::LogAction,
        responses::{ErrorResponse, PortConflictResponse, ServerStatusUpdates},
    },
};

/// Drops all capabilities and blocks privilege escalation for an Arma Reforger server container.
/// The server only binds ports above 1024 and writes to files its own user owns, so it needs none.
pub fn harden_ars_host_config(host_config: HostConfig) -> HostConfig {
    HostConfig {
        cap_drop: Some(vec!["ALL".to_string()]),
        security_opt: Some(vec!["no-new-privileges".to_string()]),
        ..host_config
    }
}

/// Creates the server network unless it exists. In the compose setup it already does, since the
/// backend container joins it.
pub async fn ensure_server_network(docker: &Docker) -> Result<(), ArsaError> {
    let name = &AppConfig::get().server_network;
    let bridge = bridge_name(name);
    match docker.inspect_network(name, None).await {
        Ok(network) => {
            let options = network.options.unwrap_or_default();
            if let Some(bridge) = bridge
                && options.get(BRIDGE_NAME_OPTION).map(String::as_str) != Some(bridge)
            {
                eprintln!(
                    "Docker network {name} has a generated bridge interface name, so firewalls \
                     can't allow it permanently. Recreate it to name the bridge {bridge}, see \
                     the README."
                );
            }
            Ok(())
        }
        Err(bollard::errors::Error::DockerResponseServerError {
            status_code: 404, ..
        }) => {
            println!("Creating Docker network {name} for the servers");
            if bridge.is_none() {
                eprintln!(
                    "The name of Docker network {name} is longer than an interface name can be, \
                     so Docker generates its bridge name"
                );
            }
            docker
                .create_network(NetworkCreateRequest {
                    name: name.clone(),
                    driver: Some("bridge".to_string()),
                    options: bridge.map(|bridge| {
                        HashMap::from([(BRIDGE_NAME_OPTION.to_string(), bridge.to_string())])
                    }),
                    labels: Some(HashMap::from([(
                        "de.grad.arsa".to_string(),
                        "true".to_string(),
                    )])),
                    ..Default::default()
                })
                .await?;
            Ok(())
        }
        Err(err) => Err(err.into()),
    }
}

/// Sets the name of a bridge network's interface on the host. Without it Docker generates one
/// from the network ID (`br-<id>`), which firewall rules such as firewalld zones can't refer to
/// before the network exists.
const BRIDGE_NAME_OPTION: &str = "com.docker.network.bridge.name";

/// The bridge interface name for the server network: the network's own name, if it fits into a
/// Linux interface name (at most 15 bytes).
fn bridge_name(network: &str) -> Option<&str> {
    (!network.is_empty() && network.len() <= 15).then_some(network)
}

pub async fn log_action(
    state: &Arc<AppState>,
    action: LogAction,
    target: Option<Uuid>,
    actor: Option<String>,
) -> Result<(), ArsaError> {
    log_action_with_detail(state, action, target, actor, None).await
}

pub async fn log_action_with_detail(
    state: &Arc<AppState>,
    action: LogAction,
    target: Option<Uuid>,
    actor: Option<String>,
    detail: Option<String>,
) -> Result<(), ArsaError> {
    let log = models::log::ActiveModel {
        id: Set(Uuid::new_v4()),
        action: Set(action),
        target: Set(target),
        actor_id: Set(actor.clone()),
        timestamp: Set(Utc::now()),
        detail: Set(detail),
    };

    let log = log.insert(&state.db).await?;
    let actor_id = actor.unwrap_or_default();

    let user = models::user::Entity::find_by_id(&actor_id)
        .one(&state.db)
        .await?;

    let log_response = crate::endpoints::log::GlobalLog {
        id: log.id,
        action: log.action.clone(),
        target: log.target,
        actor: user.map_or(actor_id.clone(), |u| u.name),
        actor_id,
        timestamp: log.timestamp,
        detail: log.detail,
    };

    send_message(state, &ServerStatusUpdates::LogUpdate { log: log_response })?;

    Ok(())
}

#[derive(Deserialize, IntoParams)]
pub struct PaginationParams {
    /// Page number (default: 1)
    pub page: Option<u64>,
    /// Items per page (default: 50)
    pub limit: Option<u64>,
}

#[derive(Serialize, ToSchema)]
pub struct PaginatedResponse<T: ToSchema> {
    /// Data
    pub data: Vec<T>,
    /// Page number
    pub page: u64,
    /// Limit
    pub limit: u64,
    /// Total
    pub total: u64,
    /// Total pages
    pub total_pages: u64,
}

#[derive(Debug)]
pub enum ArsaError {
    SerdeError(serde_json::Error),
    DatabaseError(DbErr),
    JsonRejection(JsonRejection),
    BollardError(bollard::errors::Error),
    NotFound,
    Conflict,
    /// 409 with a message for the user
    ConflictMessage(String),
    /// 409 when a server's ports are taken, with the free port groups to pick from
    PortConflict(PortConflictResponse),
    BadRequest,
    /// 400 with a message for the user
    BadRequestMessage(String),
    Unauthorized,
    /// 403 with a message: signed in, but the role doesn't allow it
    Forbidden(String),
    /// 503 with a message: a game server can't be reached right now
    ServiceUnavailable(String),
    UnknownError(String),
    IOError(std::io::Error),
    FSExtra(fs_extra::error::Error),
    ReqwestError(reqwest::Error),
}

impl IntoResponse for ArsaError {
    fn into_response(self) -> Response {
        dbg!(&self);
        if let ArsaError::PortConflict(conflict) = self {
            return (StatusCode::CONFLICT, AppJson(conflict)).into_response();
        }
        let (status, message, err) = match &self {
            ArsaError::PortConflict(_) => unreachable!("handled above"),
            ArsaError::ConflictMessage(message) => {
                (StatusCode::CONFLICT, message.clone(), Some(self))
            }
            ArsaError::BadRequestMessage(message) => {
                (StatusCode::BAD_REQUEST, message.clone(), Some(self))
            }
            ArsaError::Forbidden(message) => (StatusCode::FORBIDDEN, message.clone(), Some(self)),
            ArsaError::ServiceUnavailable(message) => {
                (StatusCode::SERVICE_UNAVAILABLE, message.clone(), Some(self))
            }
            ArsaError::JsonRejection(rejection) => {
                (rejection.status(), rejection.body_text(), None)
            }
            ArsaError::DatabaseError(db_err) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                db_err.to_string(),
                Some(self),
            ),
            ArsaError::NotFound => (
                StatusCode::NOT_FOUND,
                StatusCode::NOT_FOUND.to_string(),
                Some(self),
            ),
            ArsaError::Conflict => (
                StatusCode::CONFLICT,
                StatusCode::CONFLICT.to_string(),
                Some(self),
            ),
            ArsaError::UnknownError(message) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                message.clone(),
                Some(self),
            ),
            ArsaError::SerdeError(error) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                error.to_string(),
                Some(self),
            ),
            ArsaError::BollardError(error) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                error.to_string(),
                Some(self),
            ),
            ArsaError::IOError(error) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                error.to_string(),
                Some(self),
            ),
            ArsaError::FSExtra(error) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                error.to_string(),
                Some(self),
            ),
            ArsaError::BadRequest => (
                StatusCode::BAD_REQUEST,
                "Bad Request".to_string(),
                Some(self),
            ),
            ArsaError::ReqwestError(error) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                error.to_string(),
                Some(self),
            ),
            ArsaError::Unauthorized => (
                StatusCode::UNAUTHORIZED,
                "Unauthorized".to_string(),
                Some(self),
            ),
        };

        let mut response = (status, AppJson(ErrorResponse { message })).into_response();
        if let Some(err) = err {
            response.extensions_mut().insert(Arc::new(err));
        }
        response
    }
}

#[derive(ToSchema, axum_macros::FromRequest)]
#[from_request(via(axum::Json), rejection(ArsaError))]
pub struct AppJson<T>(pub T);

impl<T> IntoResponse for AppJson<T>
where
    axum::Json<T>: IntoResponse,
{
    fn into_response(self) -> Response {
        axum::Json(self.0).into_response()
    }
}

impl From<JsonRejection> for ArsaError {
    fn from(rejection: JsonRejection) -> Self {
        Self::JsonRejection(rejection)
    }
}

impl From<serde_json::Error> for ArsaError {
    fn from(value: serde_json::Error) -> Self {
        Self::SerdeError(value)
    }
}

impl From<DbErr> for ArsaError {
    fn from(err: DbErr) -> Self {
        Self::DatabaseError(err)
    }
}

impl From<bollard::errors::Error> for ArsaError {
    fn from(value: bollard::errors::Error) -> Self {
        Self::BollardError(value)
    }
}

impl From<std::io::Error> for ArsaError {
    fn from(value: std::io::Error) -> Self {
        Self::IOError(value)
    }
}

impl From<fs_extra::error::Error> for ArsaError {
    fn from(value: fs_extra::error::Error) -> Self {
        Self::FSExtra(value)
    }
}

impl From<reqwest::Error> for ArsaError {
    fn from(value: reqwest::Error) -> Self {
        Self::ReqwestError(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bridge_is_named_after_the_network_if_it_fits() {
        assert_eq!(bridge_name("arsa-servers"), Some("arsa-servers"));
        assert_eq!(bridge_name("fifteen-chars-x"), Some("fifteen-chars-x"));
        assert_eq!(bridge_name("sixteen-chars-xx"), None);
        assert_eq!(bridge_name(""), None);
    }
}

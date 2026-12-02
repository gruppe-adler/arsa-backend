//! Keeps one RCON connection per running server.
//!
//! Sessions are started and stopped together with the A2S pollers, from the Docker container
//! events. A session logs in once the server answers, reconnects when the connection drops and
//! forwards server messages to the WebSocket clients.

pub mod client;
pub mod protocol;

use std::{net::SocketAddr, sync::Arc, time::Duration};

use sea_orm::EntityTrait;
use tokio::sync::{Mutex, mpsc};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::{
    AppState,
    endpoints::server::send_message,
    models::{self, responses::ServerStatusUpdates},
    server_query::{report, server_ip},
};
use client::{RconClient, Timing};

/// Waits between connection attempts, doubling up to the maximum. Servers take a while to start.
const RETRY_MIN: Duration = Duration::from_secs(5);
const RETRY_MAX: Duration = Duration::from_secs(60);

pub struct RconSession {
    token: CancellationToken,
    client: Arc<Mutex<Option<RconClient>>>,
}

impl RconSession {
    /// The connection, while the session has one.
    pub async fn client(&self) -> Option<RconClient> {
        self.client.lock().await.clone()
    }

    /// A session that already has a connection and doesn't reconnect
    #[cfg(test)]
    pub fn with_client(client: RconClient) -> Self {
        RconSession {
            token: CancellationToken::new(),
            client: Arc::new(Mutex::new(Some(client))),
        }
    }
}

/// Starts a session for a server, replacing one that is already running for it.
pub async fn start_session(state: &Arc<AppState>, id: Uuid) {
    let token = CancellationToken::new();
    let client = Arc::new(Mutex::new(None));
    let session = RconSession {
        token: token.clone(),
        client: client.clone(),
    };
    if let Some(old) = state.rcon.write().await.insert(id, session) {
        old.token.cancel();
    }
    tokio::spawn(session_loop(state.clone(), id, token, client));
}

pub async fn stop_session(state: &Arc<AppState>, id: Uuid) {
    if let Some(session) = state.rcon.write().await.remove(&id) {
        session.token.cancel();
    }
}

enum ConnectError {
    /// The container has no address on the server network yet
    NotReachable,
    /// The server has no RCON password, so RCON is off
    Disabled,
    Other(String),
}

async fn session_loop(
    state: Arc<AppState>,
    id: Uuid,
    token: CancellationToken,
    slot: Arc<Mutex<Option<RconClient>>>,
) {
    let mut retry = RETRY_MIN;
    let mut last_error: Option<String> = None;

    'session: loop {
        let connected = tokio::select! {
            _ = token.cancelled() => break,
            connected = connect(&state, id) => connected,
        };

        match connected {
            Ok((client, mut messages)) => {
                last_error = None;
                retry = RETRY_MIN;
                println!("RCON: connected to server {id}");
                *slot.lock().await = Some(client.clone());

                loop {
                    tokio::select! {
                        _ = token.cancelled() => {
                            client.close();
                            break 'session;
                        }
                        _ = client.closed() => {
                            eprintln!("RCON: lost the connection to server {id}");
                            break;
                        }
                        Some(message) = messages.recv() => {
                            let _ = send_message(&state, &ServerStatusUpdates::RconMessage {
                                uuid: id.to_string(),
                                message,
                            });
                        }
                    }
                }
                *slot.lock().await = None;
            }
            Err(ConnectError::NotReachable) => {}
            Err(ConnectError::Disabled) => {
                println!("RCON: server {id} has no RCON password, not connecting");
                break;
            }
            Err(ConnectError::Other(message)) => {
                report(&mut last_error, "RCON", id, message);
            }
        }

        tokio::select! {
            _ = token.cancelled() => break,
            _ = tokio::time::sleep(retry) => {}
        }
        retry = (retry * 2).min(RETRY_MAX);
    }

    *slot.lock().await = None;
}

async fn connect(
    state: &Arc<AppState>,
    id: Uuid,
) -> Result<(RconClient, mpsc::UnboundedReceiver<String>), ConnectError> {
    let server = models::server::Entity::find_by_id(id)
        .one(&state.db)
        .await
        .map_err(|err| ConnectError::Other(err.to_string()))?
        .ok_or_else(|| ConnectError::Other("not found".to_string()))?;
    let rcon = &server.config.rcon;
    if rcon.password.is_empty() {
        return Err(ConnectError::Disabled);
    }

    let ip = server_ip(state, id)
        .await
        .map_err(|err| ConnectError::Other(format!("can't resolve the address: {err:?}")))?
        .ok_or(ConnectError::NotReachable)?;
    let addr = SocketAddr::new(ip, rcon.port);

    let (tx, rx) = mpsc::unbounded_channel();
    // A wrong password is retried too. The config only changes with a restart, which starts a new
    // session, but the error is logged once either way.
    let client = RconClient::connect(addr, &rcon.password, Timing::default(), tx)
        .await
        .map_err(|err| ConnectError::Other(format!("{addr}: {err}")))?;
    Ok((client, rx))
}

//! Polls running servers over A2S for their player count and player list.
//!
//! One poller runs per running server container. Pollers are started and stopped from the Docker
//! container events, so they also cover servers that were started before the backend.

use std::{
    net::{IpAddr, SocketAddr},
    sync::Arc,
    time::Duration,
};

use a2s::A2SClient;
use bollard::models::{ContainerInspectResponse, NetworkConnectRequest};
use chrono::{DateTime, Utc};
use sea_orm::EntityTrait;
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;
use utoipa::ToSchema;
use uuid::Uuid;

use crate::{
    AppState,
    config::AppConfig,
    endpoints::server::{send_message, server_update_player_count},
    models::{self, responses::ServerStatusUpdates},
    shared::ArsaError,
};

const POLL_INTERVAL: Duration = Duration::from_secs(10);
/// Per request. A poll makes up to four requests (challenge and answer for info and players).
const QUERY_TIMEOUT: Duration = Duration::from_secs(3);

/// A player as the server reports it over A2S.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct LivePlayer {
    pub name: String,
    pub score: i32,
    /// Seconds the player has been connected
    pub duration_secs: u32,
}

/// What a running server last reported over A2S.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct LiveStatus {
    pub player_count: u32,
    pub max_players: u32,
    /// `None` when the server answered the info query but not the player query
    pub players: Option<Vec<LivePlayer>>,
    pub updated_at: DateTime<Utc>,
}

/// Starts polling a server, replacing a poller that is already running for it.
pub async fn start_poller(state: &Arc<AppState>, id: Uuid) {
    let token = CancellationToken::new();
    if let Some(old) = state.pollers.write().await.insert(id, token.clone()) {
        old.cancel();
    }
    tokio::spawn(poll_loop(state.clone(), id, token));
}

/// Stops polling a server and resets its player count.
pub async fn stop_poller(state: &Arc<AppState>, id: Uuid) {
    if let Some(token) = state.pollers.write().await.remove(&id) {
        token.cancel();
    }
    let had_status = state.live.write().await.remove(&id).is_some();
    if had_status {
        let _ = server_update_player_count(&id, state, 0).await;
    }
}

async fn new_client() -> Result<A2SClient, a2s::errors::Error> {
    let mut client = A2SClient::new().await?;
    client.set_timeout(QUERY_TIMEOUT)?;
    Ok(client)
}

async fn poll_loop(state: Arc<AppState>, id: Uuid, token: CancellationToken) {
    let mut client = match new_client().await {
        Ok(client) => client,
        Err(err) => {
            eprintln!("A2S: can't create a client for server {id}: {err}");
            return;
        }
    };

    let mut interval = tokio::time::interval(POLL_INTERVAL);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut addr: Option<SocketAddr> = None;
    let mut last_count: Option<u32> = None;
    // Report problems once instead of every poll. Servers don't answer while they start up.
    let mut last_error: Option<String> = None;

    loop {
        tokio::select! {
            _ = token.cancelled() => break,
            _ = interval.tick() => {}
        }

        if addr.is_none() {
            match resolve_addr(&state, id).await {
                Ok(resolved) => addr = resolved,
                Err(err) => {
                    report(
                        &mut last_error,
                        id,
                        format!("can't resolve the address: {err:?}"),
                    );
                    continue;
                }
            }
        }
        let Some(target) = addr else { continue };

        let status = match query(&client, target).await {
            Ok(status) => status,
            Err(err) => {
                report(
                    &mut last_error,
                    id,
                    format!("no answer from {target}: {err}"),
                );
                // The container may have a new address after a restart.
                addr = None;
                // The client doesn't match answers to requests, so a late answer would be read as
                // the answer to the next request. A new client gets a new socket.
                if let Ok(fresh) = new_client().await {
                    client = fresh;
                }
                continue;
            }
        };
        if last_error.take().is_some() {
            println!("A2S: server {id} answers at {target}");
        }
        if status.players.is_none()
            && let Ok(fresh) = new_client().await
        {
            // Same as above, the player answer may still arrive.
            client = fresh;
        }

        {
            // Checked under the lock, so a stop_poller that ran meanwhile can't be undone.
            let mut live = state.live.write().await;
            if token.is_cancelled() {
                break;
            }
            live.insert(id, status.clone());
        }

        if last_count != Some(status.player_count) {
            last_count = Some(status.player_count);
            let _ = server_update_player_count(&id, &state, status.player_count).await;
        }
        let _ = send_message(
            &state,
            &ServerStatusUpdates::PlayersUpdate {
                uuid: id.to_string(),
                status,
            },
        );
    }
}

fn report(last_error: &mut Option<String>, id: Uuid, message: String) {
    if last_error.as_deref() != Some(&message) {
        eprintln!("A2S: server {id}: {message}");
        *last_error = Some(message);
    }
}

/// Asks the server for its info and player list.
async fn query(client: &A2SClient, addr: SocketAddr) -> Result<LiveStatus, a2s::errors::Error> {
    let info = client.info(addr).await?;
    let players = client.players(addr).await.ok().map(|players| {
        players
            .into_iter()
            .map(|p| LivePlayer {
                name: p.name,
                score: p.score,
                duration_secs: p.duration.max(0.0) as u32,
            })
            .collect()
    });

    Ok(LiveStatus {
        player_count: info.players.into(),
        max_players: info.max_players.into(),
        players,
        updated_at: Utc::now(),
    })
}

/// The address of the server's A2S port on the server network.
///
/// Returns `None` while the container isn't reachable yet. A container that isn't on the server
/// network, because it was created before ARSA used one, is connected to it.
async fn resolve_addr(state: &Arc<AppState>, id: Uuid) -> Result<Option<SocketAddr>, ArsaError> {
    let server = models::server::Entity::find_by_id(id)
        .one(&state.db)
        .await?
        .ok_or(ArsaError::NotFound)?;

    let network = &AppConfig::get().server_network;
    let container = state
        .docker
        .inspect_container(&id.to_string(), None)
        .await?;

    if let Some(ip) = container_ip(&container, network) {
        return Ok(Some(SocketAddr::new(ip, server.config.a2s.port)));
    }

    if !is_on_network(&container, network) {
        println!("A2S: connecting server {id} to network {network}");
        state
            .docker
            .connect_network(
                network,
                NetworkConnectRequest {
                    container: id.to_string(),
                    ..Default::default()
                },
            )
            .await?;
    }
    Ok(None)
}

fn container_ip(container: &ContainerInspectResponse, network: &str) -> Option<IpAddr> {
    container
        .network_settings
        .as_ref()?
        .networks
        .as_ref()?
        .get(network)?
        .ip_address
        .as_deref()?
        .parse()
        .ok()
}

fn is_on_network(container: &ContainerInspectResponse, network: &str) -> bool {
    container
        .network_settings
        .as_ref()
        .and_then(|settings| settings.networks.as_ref())
        .is_some_and(|networks| networks.contains_key(network))
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use bollard::models::{ContainerInspectResponse, EndpointSettings, NetworkSettings};
    use tokio::net::UdpSocket;

    use super::{container_ip, is_on_network, query};

    fn container(networks: &[(&str, &str)]) -> ContainerInspectResponse {
        ContainerInspectResponse {
            network_settings: Some(NetworkSettings {
                networks: Some(
                    networks
                        .iter()
                        .map(|(name, ip)| {
                            (
                                name.to_string(),
                                EndpointSettings {
                                    ip_address: Some(ip.to_string()),
                                    ..Default::default()
                                },
                            )
                        })
                        .collect::<HashMap<_, _>>(),
                ),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[test]
    fn ip_comes_from_the_server_network() {
        let c = container(&[("bridge", "172.17.0.2"), ("arsa-servers", "172.20.0.3")]);
        assert_eq!(
            container_ip(&c, "arsa-servers"),
            Some("172.20.0.3".parse().unwrap())
        );
        assert!(is_on_network(&c, "arsa-servers"));
    }

    #[test]
    fn no_ip_when_not_on_the_server_network() {
        let c = container(&[("bridge", "172.17.0.2")]);
        assert_eq!(container_ip(&c, "arsa-servers"), None);
        assert!(!is_on_network(&c, "arsa-servers"));
    }

    #[test]
    fn no_ip_while_the_address_is_empty() {
        // Docker reports an empty address for a stopped container.
        let c = container(&[("arsa-servers", "")]);
        assert_eq!(container_ip(&c, "arsa-servers"), None);
        assert!(is_on_network(&c, "arsa-servers"));
    }

    /// Answers like a Source server: a challenge first, then the data.
    async fn fake_server(answer_players: bool) -> std::net::SocketAddr {
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let addr = socket.local_addr().unwrap();
        tokio::spawn(async move {
            let challenge = [0xff, 0xff, 0xff, 0xff, b'A', 1, 2, 3, 4];
            let mut buf = [0u8; 1400];
            loop {
                let (len, from) = socket.recv_from(&mut buf).await.unwrap();
                let request = &buf[..len];
                let challenged = request.ends_with(&[1, 2, 3, 4]);
                let reply: Vec<u8> = match request[4] {
                    b'T' if !challenged => challenge.to_vec(),
                    b'T' => info_reply(),
                    b'U' if !answer_players => continue,
                    b'U' if !challenged => challenge.to_vec(),
                    b'U' => players_reply(),
                    _ => continue,
                };
                socket.send_to(&reply, from).await.unwrap();
            }
        });
        addr
    }

    fn info_reply() -> Vec<u8> {
        let mut r = vec![0xff, 0xff, 0xff, 0xff, b'I', 17];
        for s in ["Test server", "Everon", "reforger", "Arma Reforger"] {
            r.extend(s.as_bytes());
            r.push(0);
        }
        r.extend(0u16.to_le_bytes()); // app id
        r.extend([2, 64, 0, b'd', b'l', 0, 0]); // players, max, bots, type, os, password, vac
        r.extend(b"1.6.0.119\0");
        r.push(0); // no extra data
        r
    }

    fn players_reply() -> Vec<u8> {
        let mut r = vec![0xff, 0xff, 0xff, 0xff, b'D', 2];
        for (name, score, duration) in [("Alpha", 3i32, 125.7f32), ("Bravo", 0, 4.2)] {
            r.push(0);
            r.extend(name.as_bytes());
            r.push(0);
            r.extend(score.to_le_bytes());
            r.extend(duration.to_le_bytes());
        }
        r
    }

    #[tokio::test]
    async fn query_reads_info_and_players() {
        let addr = fake_server(true).await;
        let client = a2s::A2SClient::new().await.unwrap();

        let status = query(&client, addr).await.unwrap();

        assert_eq!(status.player_count, 2);
        assert_eq!(status.max_players, 64);
        let players = status.players.unwrap();
        let names: Vec<_> = players.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, ["Alpha", "Bravo"]);
        assert_eq!(players[0].score, 3);
        assert_eq!(players[0].duration_secs, 125);
    }

    #[tokio::test]
    async fn query_keeps_the_count_without_a_player_list() {
        let addr = fake_server(false).await;
        let mut client = a2s::A2SClient::new().await.unwrap();
        client
            .set_timeout(std::time::Duration::from_millis(200))
            .unwrap();

        let status = query(&client, addr).await.unwrap();

        assert_eq!(status.player_count, 2);
        assert_eq!(status.players, None);
    }
}

//! Polls running servers over A2S for their player count and player list.
//!
//! One poller runs per running server container. Pollers are started and stopped from the Docker
//! container events, so they also cover servers that were started before the backend.

use std::{
    io::Cursor,
    net::{IpAddr, SocketAddr},
    sync::Arc,
    time::Duration,
};

use a2s::{A2SClient, errors::Error as A2sError, players::Player};
use bollard::models::{ContainerInspectResponse, NetworkConnectRequest};
use chrono::{DateTime, Utc};
use sea_orm::EntityTrait;
use serde::{Deserialize, Serialize};
use tokio::net::UdpSocket;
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
                        "A2S",
                        id,
                        format!("can't resolve the address: {err:?}"),
                    );
                    continue;
                }
            }
        }
        let Some(target) = addr else { continue };

        let status = match query(&client, target, QUERY_TIMEOUT).await {
            Ok(status) => status,
            Err(err) => {
                report(
                    &mut last_error,
                    "A2S",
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

/// Logs a problem unless it's the same as the last one, so a server that is still starting up
/// doesn't fill the log.
pub fn report(last_error: &mut Option<String>, protocol: &str, id: Uuid, message: String) {
    if last_error.as_deref() != Some(&message) {
        eprintln!("{protocol}: server {id}: {message}");
        *last_error = Some(message);
    }
}

/// Asks the server for its info and player list.
async fn query(
    client: &A2SClient,
    addr: SocketAddr,
    timeout: Duration,
) -> Result<LiveStatus, A2sError> {
    let info = client.info(addr).await?;
    let players = players(addr, timeout).await.ok().map(|players| {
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

/// Asks for the player list.
///
/// Not done with the `a2s` crate: it insists on a challenge first, but Arma Reforger answers the
/// request right away. Both are accepted here. Uses its own socket, connected to the server, so a
/// late answer to an earlier query can't be mistaken for this one.
async fn players(addr: SocketAddr, timeout: Duration) -> Result<Vec<Player>, A2sError> {
    let socket = UdpSocket::bind(if addr.is_ipv4() {
        "0.0.0.0:0"
    } else {
        "[::]:0"
    })
    .await?;
    socket.connect(addr).await?;

    // Header, 'U', and -1 to ask for a challenge.
    let mut request = vec![0xFF, 0xFF, 0xFF, 0xFF, b'U', 0xFF, 0xFF, 0xFF, 0xFF];
    let mut reply = exchange(&socket, &request, timeout).await?;
    if let [b'A', challenge @ ..] = reply.as_slice() {
        let challenge = challenge.get(..4).ok_or(A2sError::InvalidResponse)?;
        request.truncate(5);
        request.extend_from_slice(challenge);
        reply = exchange(&socket, &request, timeout).await?;
    }
    Player::from_cursor(Cursor::new(reply), 0)
}

/// Sends a request and returns the answer's payload, put together from several packets when the
/// server split it.
async fn exchange(
    socket: &UdpSocket,
    request: &[u8],
    timeout: Duration,
) -> Result<Vec<u8>, A2sError> {
    socket.send(request).await?;
    let mut buf = vec![0u8; 1500];
    let mut recv = async || -> Result<Vec<u8>, A2sError> {
        let n = tokio::time::timeout(timeout, socket.recv(&mut buf))
            .await
            .map_err(|_| A2sError::ErrTimeout)??;
        Ok(buf[..n].to_vec())
    };

    let first = recv().await?;
    match first.get(..4) {
        Some([0xFF, 0xFF, 0xFF, 0xFF]) => return Ok(first[4..].to_vec()),
        Some([0xFE, 0xFF, 0xFF, 0xFF]) => {}
        _ => return Err(A2sError::InvalidResponse),
    }

    // Split answer: header, id, number of packets, packet number, packet size, payload.
    let mut parts = vec![first];
    let total = split_header(&parts[0])?.1;
    while parts.len() < total.into() {
        parts.push(recv().await?);
    }
    join_split(parts)
}

/// The id and the number of packets of a split answer's packet.
fn split_header(packet: &[u8]) -> Result<(u32, u8), A2sError> {
    if packet.len() < 12 {
        return Err(A2sError::InvalidResponse);
    }
    let id = u32::from_le_bytes([packet[4], packet[5], packet[6], packet[7]]);
    if id & 0x8000_0000 != 0 {
        // Only old Source servers compress their answers.
        return Err(A2sError::Other("compressed answers aren't supported"));
    }
    Ok((id, packet[8]))
}

fn join_split(mut parts: Vec<Vec<u8>>) -> Result<Vec<u8>, A2sError> {
    let (id, total) = split_header(&parts[0])?;
    for part in &parts {
        if split_header(part)? != (id, total) {
            return Err(A2sError::MismatchID);
        }
    }
    parts.sort_by_key(|p| p[9]);
    let mut payload: Vec<u8> = parts.iter().flat_map(|p| p[12..].to_vec()).collect();
    // The joined payload starts with the single packet header.
    if payload.starts_with(&[0xFF, 0xFF, 0xFF, 0xFF]) {
        payload.drain(..4);
    }
    Ok(payload)
}

/// The address of the server's A2S port on the server network.
async fn resolve_addr(state: &Arc<AppState>, id: Uuid) -> Result<Option<SocketAddr>, ArsaError> {
    let server = models::server::Entity::find_by_id(id)
        .one(&state.db)
        .await?
        .ok_or(ArsaError::NotFound)?;

    Ok(server_ip(state, id)
        .await?
        .map(|ip| SocketAddr::new(ip, server.config.a2s.port)))
}

/// The server container's address on the server network.
///
/// Returns `None` while the container isn't reachable yet. A container that isn't on the server
/// network, because it was created before ARSA used one, is connected to it.
pub async fn server_ip(state: &Arc<AppState>, id: Uuid) -> Result<Option<IpAddr>, ArsaError> {
    let network = &AppConfig::get().server_network;
    let container = state
        .docker
        .inspect_container(&id.to_string(), None)
        .await?;

    if let Some(ip) = container_ip(&container, network) {
        return Ok(Some(ip));
    }

    if !is_on_network(&container, network) {
        println!("Connecting server {id} to network {network}");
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
    use std::{collections::HashMap, time::Duration};

    use bollard::models::{ContainerInspectResponse, EndpointSettings, NetworkSettings};
    use tokio::net::UdpSocket;

    use super::{LiveStatus, container_ip, is_on_network, query};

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

    /// How the fake server answers the player request
    #[derive(Clone, Copy, PartialEq)]
    enum Players {
        /// A challenge first, like Source servers
        Challenge,
        /// Right away, like Arma Reforger
        Direct,
        /// Right away, split into packets sent in reverse order
        Split,
        /// Not at all
        Silent,
    }

    /// Answers the info request with a challenge first, then the data.
    async fn fake_server(players: Players) -> std::net::SocketAddr {
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let addr = socket.local_addr().unwrap();
        tokio::spawn(async move {
            let challenge = [0xff, 0xff, 0xff, 0xff, b'A', 1, 2, 3, 4];
            let mut buf = [0u8; 1400];
            loop {
                let (len, from) = socket.recv_from(&mut buf).await.unwrap();
                let request = &buf[..len];
                let challenged = request.ends_with(&[1, 2, 3, 4]);
                let replies: Vec<Vec<u8>> = match (request[4], players) {
                    (b'T', _) if !challenged => vec![challenge.to_vec()],
                    (b'T', _) => vec![info_reply()],
                    (b'U', Players::Silent) => continue,
                    (b'U', Players::Challenge) if !challenged => vec![challenge.to_vec()],
                    (b'U', Players::Split) => split(&players_reply(), 3),
                    (b'U', _) => vec![players_reply()],
                    _ => continue,
                };
                for reply in replies {
                    socket.send_to(&reply, from).await.unwrap();
                }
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

    /// Splits an answer like a Source server, last packet first.
    fn split(answer: &[u8], parts: usize) -> Vec<Vec<u8>> {
        // The joined payload keeps the single packet header.
        let size = answer.len().div_ceil(parts);
        let mut packets: Vec<Vec<u8>> = answer
            .chunks(size)
            .enumerate()
            .map(|(number, chunk)| {
                let mut p = vec![0xFE, 0xFF, 0xFF, 0xFF];
                p.extend(7u32.to_le_bytes());
                p.extend([parts as u8, number as u8]);
                p.extend(1400u16.to_le_bytes());
                p.extend(chunk);
                p
            })
            .collect();
        packets.reverse();
        packets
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

    async fn query_with(players: Players) -> LiveStatus {
        let addr = fake_server(players).await;
        let client = a2s::A2SClient::new().await.unwrap();
        query(&client, addr, Duration::from_millis(200))
            .await
            .unwrap()
    }

    fn assert_players(status: &LiveStatus) {
        assert_eq!(status.player_count, 2);
        assert_eq!(status.max_players, 64);
        let players = status.players.as_ref().expect("no player list");
        let names: Vec<_> = players.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, ["Alpha", "Bravo"]);
        assert_eq!(players[0].score, 3);
        assert_eq!(players[0].duration_secs, 125);
    }

    #[tokio::test]
    async fn reads_players_after_a_challenge() {
        assert_players(&query_with(Players::Challenge).await);
    }

    #[tokio::test]
    async fn reads_players_answered_right_away() {
        assert_players(&query_with(Players::Direct).await);
    }

    #[tokio::test]
    async fn reads_players_split_into_packets() {
        assert_players(&query_with(Players::Split).await);
    }

    /// Against a real server: `A2S_TEST_ADDR=10.0.0.2:17777 cargo test a2s_live -- --ignored
    /// --nocapture`
    #[tokio::test]
    #[ignore]
    async fn a2s_live() {
        let addr = std::env::var("A2S_TEST_ADDR").unwrap().parse().unwrap();
        let client = a2s::A2SClient::new().await.unwrap();
        println!("{:#?}", query(&client, addr, Duration::from_secs(3)).await);
    }

    #[tokio::test]
    async fn query_keeps_the_count_without_a_player_list() {
        let status = query_with(Players::Silent).await;

        assert_eq!(status.player_count, 2);
        assert_eq!(status.players, None);
    }
}

//! An RCON connection to one server.
//!
//! [`RconClient::connect`] logs in and spawns a task that owns the socket. The task runs
//! commands, acknowledges server messages, sends keepalives and notices when the server stops
//! answering. The client handle is cheap to clone.
//!
//! Arma Reforger acknowledges a command with an empty response and sends the output afterwards,
//! only to the client that sent the command, as server messages: `Processing Command: <command>`
//! followed by the output lines. So commands run one at a time, and the messages after the
//! marker are the output until the server goes quiet. A non-empty acknowledgement is taken as the
//! whole output, which is how other BattlEye RCon servers answer.

use std::{collections::VecDeque, fmt, io, net::SocketAddr, time::Duration};

use tokio::{
    net::UdpSocket,
    sync::{mpsc, oneshot},
    time::Instant,
};
use tokio_util::sync::CancellationToken;

use super::protocol::{self, Inbound, Reassembly};

const OUTPUT_MARKER: &str = "Processing Command: ";

#[derive(Debug, Clone, Copy)]
pub struct Timing {
    /// How long to wait for the login answer, a command's acknowledgement and the start of its
    /// output
    pub request_timeout: Duration,
    /// How long to wait for the first output line after the marker. Some commands, such as
    /// `#ban list`, take a few hundred milliseconds.
    pub first_output: Duration,
    /// A command's output is complete once the server sent nothing for this long after a line
    pub output_quiet: Duration,
    /// Send a keepalive after this long without sending anything. The server drops clients that
    /// stay quiet for 45 s.
    pub keepalive: Duration,
    /// Close the connection after this long without any packet from the server
    pub dead_after: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Timing {
            request_timeout: Duration::from_secs(5),
            first_output: Duration::from_millis(1500),
            output_quiet: Duration::from_millis(300),
            keepalive: Duration::from_secs(30),
            dead_after: Duration::from_secs(75),
        }
    }
}

#[derive(Debug)]
pub enum RconError {
    Io(io::Error),
    /// The server didn't answer the login
    NoAnswer,
    /// The server rejected the password
    LoginFailed,
    /// The server didn't acknowledge a command in time
    Timeout,
    /// The connection is closed
    Disconnected,
}

impl fmt::Display for RconError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RconError::Io(err) => write!(f, "{err}"),
            RconError::NoAnswer => write!(f, "no answer to the login"),
            RconError::LoginFailed => write!(f, "wrong password"),
            RconError::Timeout => write!(f, "no response in time"),
            RconError::Disconnected => write!(f, "not connected"),
        }
    }
}

impl From<io::Error> for RconError {
    fn from(err: io::Error) -> Self {
        RconError::Io(err)
    }
}

type Reply = oneshot::Sender<Result<String, RconError>>;

struct Request {
    command: String,
    reply: Reply,
}

#[derive(Clone)]
pub struct RconClient {
    requests: mpsc::Sender<Request>,
    closed: CancellationToken,
}

impl RconClient {
    /// Logs in. Server messages that aren't command output are sent to `messages` until the
    /// connection closes.
    pub async fn connect(
        addr: SocketAddr,
        password: &str,
        timing: Timing,
        messages: mpsc::UnboundedSender<String>,
    ) -> Result<RconClient, RconError> {
        let bind: SocketAddr = if addr.is_ipv4() {
            "0.0.0.0:0".parse().unwrap()
        } else {
            "[::]:0".parse().unwrap()
        };
        let socket = UdpSocket::bind(bind).await?;
        socket.connect(addr).await?;
        login(&socket, password, timing.request_timeout).await?;

        let (requests, rx) = mpsc::channel(32);
        let closed = CancellationToken::new();
        tokio::spawn(run(socket, timing, rx, messages, closed.clone()));
        Ok(RconClient { requests, closed })
    }

    /// Runs a command and returns its output, the lines joined with `\n`.
    pub async fn command(&self, command: &str) -> Result<String, RconError> {
        let (reply, response) = oneshot::channel();
        self.requests
            .send(Request {
                command: command.to_string(),
                reply,
            })
            .await
            .map_err(|_| RconError::Disconnected)?;
        response.await.map_err(|_| RconError::Disconnected)?
    }

    /// Resolves when the connection is closed, by [`close`](Self::close) or because the server
    /// went away.
    pub async fn closed(&self) {
        self.closed.cancelled().await
    }

    pub fn close(&self) {
        self.closed.cancel();
    }
}

async fn login(socket: &UdpSocket, password: &str, timeout: Duration) -> Result<(), RconError> {
    let packet = protocol::login(password);
    let mut buf = [0u8; 64];
    // UDP may drop the login or its answer, so try twice.
    for _ in 0..2 {
        socket.send(&packet).await?;
        let deadline = Instant::now() + timeout;
        loop {
            let n = match tokio::time::timeout_at(deadline, socket.recv(&mut buf)).await {
                Ok(n) => n?,
                Err(_) => break,
            };
            if let Ok(Inbound::Login { success }) = protocol::decode(&buf[..n]) {
                return if success {
                    Ok(())
                } else {
                    Err(RconError::LoginFailed)
                };
            }
        }
    }
    Err(RconError::NoAnswer)
}

/// Where the running command is
enum Stage {
    /// Waiting for the acknowledgement, which may come in parts
    Acknowledgement(Option<Reassembly>),
    /// Acknowledged, waiting for the output marker
    Marker,
    /// Collecting output lines
    Output(Vec<String>),
}

struct Active {
    seq: u8,
    reply: Reply,
    stage: Stage,
    /// When to give up waiting, or with output, when the output is complete
    deadline: Instant,
}

async fn run(
    socket: UdpSocket,
    timing: Timing,
    mut requests: mpsc::Receiver<Request>,
    messages: mpsc::UnboundedSender<String>,
    closed: CancellationToken,
) {
    let mut queue: VecDeque<Request> = VecDeque::new();
    let mut active: Option<Active> = None;
    let mut next_seq: u8 = 0;
    let mut last_sent = Instant::now();
    let mut last_received = Instant::now();
    // The server resends a message whose acknowledgement got lost. Don't pass it on twice.
    let mut last_message_seq: Option<u8> = None;
    let shortest = timing
        .request_timeout
        .min(timing.keepalive)
        .min(timing.output_quiet);
    let mut tick = tokio::time::interval(shortest / 4);
    let mut buf = vec![0u8; 65536];

    'connection: loop {
        // Start the next command once the previous one is done.
        while active.is_none()
            && let Some(Request { command, reply }) = queue.pop_front()
        {
            let seq = next_seq;
            next_seq = next_seq.wrapping_add(1);
            if let Err(err) = socket.send(&protocol::command(seq, &command)).await {
                let _ = reply.send(Err(err.into()));
                break 'connection;
            }
            last_sent = Instant::now();
            active = Some(Active {
                seq,
                reply,
                stage: Stage::Acknowledgement(None),
                deadline: last_sent + timing.request_timeout,
            });
        }

        tokio::select! {
            _ = closed.cancelled() => break,
            request = requests.recv() => {
                let Some(request) = request else { break };
                queue.push_back(request);
            }
            received = socket.recv(&mut buf) => {
                // Fails with "connection refused" once the server's port is closed.
                let Ok(n) = received else { break };
                let now = Instant::now();
                last_received = now;
                match protocol::decode(&buf[..n]) {
                    Ok(Inbound::Message { seq, text }) => {
                        let _ = socket.send(&protocol::ack(seq)).await;
                        if last_message_seq == Some(seq) {
                            continue;
                        }
                        last_message_seq = Some(seq);
                        match active.as_mut() {
                            Some(a) if matches!(a.stage, Stage::Marker) && text.starts_with(OUTPUT_MARKER) => {
                                a.stage = Stage::Output(vec![]);
                                a.deadline = now + timing.first_output;
                            }
                            Some(Active { stage: Stage::Output(lines), deadline, .. }) => {
                                lines.push(text);
                                *deadline = now + timing.output_quiet;
                            }
                            _ => {
                                let _ = messages.send(text);
                            }
                        }
                    }
                    Ok(Inbound::Command { seq, part, data }) => {
                        // Keepalive answers don't belong to a command.
                        let Some(a) = active.as_mut().filter(|a| a.seq == seq) else { continue };
                        let Stage::Acknowledgement(parts) = &mut a.stage else { continue };
                        let data = match part {
                            None => data,
                            Some(part) => {
                                match parts.get_or_insert_with(|| Reassembly::new(part.total)).add(part, data) {
                                    Some(data) => data,
                                    None => continue,
                                }
                            }
                        };
                        if data.is_empty() {
                            a.stage = Stage::Marker;
                            a.deadline = now + timing.request_timeout;
                        } else if let Some(a) = active.take() {
                            let _ = a.reply.send(Ok(String::from_utf8_lossy(&data).into_owned()));
                        }
                    }
                    Ok(Inbound::Login { .. }) | Err(_) => {}
                }
            }
            _ = tick.tick() => {
                let now = Instant::now();
                if let Some(a) = active.take_if(|a| a.deadline <= now) {
                    let result = match a.stage {
                        Stage::Acknowledgement(_) => Err(RconError::Timeout),
                        // Acknowledged, but the server had nothing to say.
                        Stage::Marker => Ok(String::new()),
                        Stage::Output(lines) => Ok(lines.join("\n")),
                    };
                    let _ = a.reply.send(result);
                }
                if now - last_received >= timing.dead_after {
                    break;
                }
                if now - last_sent >= timing.keepalive {
                    let seq = next_seq;
                    next_seq = next_seq.wrapping_add(1);
                    if socket.send(&protocol::command(seq, "")).await.is_err() {
                        break;
                    }
                    last_sent = now;
                }
            }
        }
    }

    closed.cancel();
    if let Some(a) = active {
        let _ = a.reply.send(Err(RconError::Disconnected));
    }
    requests.close();
    while let Ok(request) = requests.try_recv() {
        queue.push_back(request);
    }
    for Request { reply, .. } in queue {
        let _ = reply.send(Err(RconError::Disconnected));
    }
}

#[cfg(test)]
mod tests {
    use std::{
        net::SocketAddr,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
        time::Duration,
    };

    use tokio::{net::UdpSocket, sync::mpsc};

    use super::{RconClient, RconError, Timing};
    use crate::rcon::protocol::tests::server_packet;

    const PASSWORD: &str = "secret";

    fn fast() -> Timing {
        Timing {
            request_timeout: Duration::from_millis(300),
            first_output: Duration::from_millis(250),
            output_quiet: Duration::from_millis(80),
            keepalive: Duration::from_millis(200),
            dead_after: Duration::from_secs(5),
        }
    }

    /// What the fake server saw
    #[derive(Default)]
    struct Seen {
        keepalives: AtomicUsize,
        acks: AtomicUsize,
    }

    /// A server that answers logins and these commands:
    /// - `#players`: like Reforger, an empty acknowledgement, then after a delay the marker and
    ///   two output lines as server messages
    /// - `#slow`: like `#players`, but the output starts 150 ms after the marker, longer than
    ///   `output_quiet`
    /// - `#silent`: an empty acknowledgement and no output
    /// - `echo <x>`: like other BattlEye servers, responds `<x>` in the acknowledgement
    /// - `split`: responds `abc` in three packets, out of order
    /// - `say <x>`: an empty acknowledgement, and `<x>` as a server message unrelated to the
    ///   command, sent twice like a server whose acknowledgement got lost
    /// - `quiet`: no acknowledgement
    /// - `stop`: stops answering anything
    async fn fake_server() -> (SocketAddr, Arc<Seen>) {
        let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let addr = socket.local_addr().unwrap();
        let seen = Arc::new(Seen::default());
        let seen2 = seen.clone();
        tokio::spawn(async move {
            let mut buf = [0u8; 1500];
            let msg_seq = Arc::new(std::sync::Mutex::new(0u8));
            let mut stopped = false;
            loop {
                let (n, from) = socket.recv_from(&mut buf).await.unwrap();
                if stopped {
                    continue;
                }
                let packet = &buf[..n];
                let (kind, payload) = (packet[7], &packet[8..]);
                let message = |text: &str| {
                    let mut seq = msg_seq.lock().unwrap();
                    let mut m = vec![*seq];
                    m.extend_from_slice(text.as_bytes());
                    *seq = seq.wrapping_add(1);
                    server_packet(0x02, &m)
                };
                let mut replies: Vec<Vec<u8>> = vec![];
                match kind {
                    0x00 => replies.push(server_packet(
                        0x00,
                        &[(payload == PASSWORD.as_bytes()) as u8],
                    )),
                    0x01 => {
                        let seq = payload[0];
                        let command = std::str::from_utf8(&payload[1..]).unwrap().to_string();
                        let respond = |data: &[u8]| {
                            let mut p = vec![seq];
                            p.extend_from_slice(data);
                            server_packet(0x01, &p)
                        };
                        if command.is_empty() {
                            seen2.keepalives.fetch_add(1, Ordering::SeqCst);
                            replies.push(respond(b""));
                        } else if command == "#players" {
                            replies.push(respond(b""));
                            let later = vec![
                                message(&format!("Processing Command: {command}")),
                                message(
                                    "Players on server: [Player#] ; [Player UID] ; [Player Name]",
                                ),
                                message("1 ; abc ; Alpha"),
                            ];
                            let socket = socket.clone();
                            tokio::spawn(async move {
                                tokio::time::sleep(Duration::from_millis(100)).await;
                                for m in later {
                                    socket.send_to(&m, from).await.unwrap();
                                    tokio::time::sleep(Duration::from_millis(10)).await;
                                }
                            });
                        } else if command == "#slow" {
                            replies.push(respond(b""));
                            let marker = message(&format!("Processing Command: {command}"));
                            let output = message("Server has no bans to list.");
                            let socket = socket.clone();
                            tokio::spawn(async move {
                                socket.send_to(&marker, from).await.unwrap();
                                tokio::time::sleep(Duration::from_millis(150)).await;
                                socket.send_to(&output, from).await.unwrap();
                            });
                        } else if command == "#silent" {
                            replies.push(respond(b""));
                        } else if let Some(x) = command.strip_prefix("echo ") {
                            replies.push(respond(x.as_bytes()));
                        } else if command == "split" {
                            for (index, part) in [(2u8, b"c"), (0, b"a"), (1, b"b")] {
                                let mut data = vec![0, 3, index];
                                data.extend_from_slice(part);
                                replies.push(respond(&data));
                            }
                        } else if let Some(x) = command.strip_prefix("say ") {
                            replies.push(respond(b""));
                            let m = message(x);
                            replies.push(m.clone());
                            replies.push(m);
                        } else if command == "stop" {
                            stopped = true;
                        }
                    }
                    0x02 => {
                        seen2.acks.fetch_add(1, Ordering::SeqCst);
                    }
                    _ => {}
                }
                for reply in replies {
                    socket.send_to(&reply, from).await.unwrap();
                }
            }
        });
        (addr, seen)
    }

    async fn connect(
        addr: SocketAddr,
        timing: Timing,
    ) -> (RconClient, mpsc::UnboundedReceiver<String>) {
        let (tx, rx) = mpsc::unbounded_channel();
        let client = RconClient::connect(addr, PASSWORD, timing, tx)
            .await
            .unwrap();
        (client, rx)
    }

    #[tokio::test]
    async fn rejects_a_wrong_password() {
        let (addr, _) = fake_server().await;
        let (tx, _rx) = mpsc::unbounded_channel();
        let result = RconClient::connect(addr, "wrong", fast(), tx).await;
        assert!(matches!(result, Err(RconError::LoginFailed)));
    }

    #[tokio::test]
    async fn gives_up_when_nobody_answers() {
        let silent = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let (tx, _rx) = mpsc::unbounded_channel();
        let result = RconClient::connect(silent.local_addr().unwrap(), PASSWORD, fast(), tx).await;
        assert!(matches!(result, Err(RconError::NoAnswer)));
    }

    #[tokio::test]
    async fn collects_output_sent_as_messages() {
        let (addr, _) = fake_server().await;
        let (client, mut messages) = connect(addr, fast()).await;

        let output = client.command("#players").await.unwrap();

        assert_eq!(
            output,
            "Players on server: [Player#] ; [Player UID] ; [Player Name]\n1 ; abc ; Alpha"
        );
        assert!(
            messages.try_recv().is_err(),
            "command output was passed on as a server message"
        );
    }

    #[tokio::test]
    async fn runs_concurrent_commands_one_after_the_other() {
        let (addr, _) = fake_server().await;
        let (client, _rx) = connect(addr, fast()).await;

        let (a, b, c) = tokio::join!(
            client.command("#players"),
            client.command("echo two"),
            client.command("#players"),
        );
        assert!(a.unwrap().ends_with("Alpha"));
        assert_eq!(b.unwrap(), "two");
        assert!(c.unwrap().ends_with("Alpha"));
    }

    #[tokio::test]
    async fn waits_longer_for_the_first_output_line() {
        let (addr, _) = fake_server().await;
        let (client, mut messages) = connect(addr, fast()).await;

        assert_eq!(
            client.command("#slow").await.unwrap(),
            "Server has no bans to list."
        );
        assert!(messages.try_recv().is_err());
    }

    #[tokio::test]
    async fn returns_nothing_for_a_command_without_output() {
        let (addr, _) = fake_server().await;
        let (client, _rx) = connect(addr, fast()).await;
        assert_eq!(client.command("#silent").await.unwrap(), "");
    }

    #[tokio::test]
    async fn takes_a_non_empty_acknowledgement_as_output() {
        let (addr, _) = fake_server().await;
        let (client, _rx) = connect(addr, fast()).await;
        assert_eq!(client.command("echo one").await.unwrap(), "one");
        assert_eq!(client.command("split").await.unwrap(), "abc");
    }

    #[tokio::test]
    async fn times_out_without_an_acknowledgement() {
        let (addr, _) = fake_server().await;
        let (client, _rx) = connect(addr, fast()).await;
        assert!(matches!(
            client.command("quiet").await,
            Err(RconError::Timeout)
        ));
        // The connection is still usable.
        assert_eq!(
            client.command("echo still here").await.unwrap(),
            "still here"
        );
    }

    #[tokio::test]
    async fn passes_on_other_messages_once_and_acknowledges_every_copy() {
        let (addr, seen) = fake_server().await;
        let (client, mut messages) = connect(addr, fast()).await;

        client.command("say first").await.unwrap();
        client.command("say second").await.unwrap();

        assert_eq!(messages.recv().await.unwrap(), "first");
        assert_eq!(messages.recv().await.unwrap(), "second");
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            messages.try_recv().is_err(),
            "a repeated message was passed on"
        );
        assert_eq!(seen.acks.load(Ordering::SeqCst), 4);
    }

    #[tokio::test]
    async fn sends_keepalives_when_idle() {
        let (addr, seen) = fake_server().await;
        let (_client, _rx) = connect(addr, fast()).await;
        tokio::time::sleep(Duration::from_millis(700)).await;
        assert!(seen.keepalives.load(Ordering::SeqCst) >= 2);
    }

    #[tokio::test]
    async fn closes_when_the_server_goes_quiet() {
        let (addr, _) = fake_server().await;
        let timing = Timing {
            dead_after: Duration::from_millis(600),
            ..fast()
        };
        let (client, _rx) = connect(addr, timing).await;
        let _ = client.command("stop").await;

        tokio::time::timeout(Duration::from_secs(2), client.closed())
            .await
            .expect("the connection stayed open");
        assert!(matches!(
            client.command("echo x").await,
            Err(RconError::Disconnected)
        ));
    }

    #[tokio::test]
    async fn close_fails_running_and_queued_commands() {
        let (addr, _) = fake_server().await;
        let timing = Timing {
            request_timeout: Duration::from_secs(5),
            ..fast()
        };
        let (client, _rx) = connect(addr, timing).await;
        let running = tokio::spawn({
            let client = client.clone();
            async move { client.command("quiet").await }
        });
        let queued = tokio::spawn({
            let client = client.clone();
            async move { client.command("echo queued").await }
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        client.close();
        assert!(matches!(
            running.await.unwrap(),
            Err(RconError::Disconnected)
        ));
        assert!(matches!(
            queued.await.unwrap(),
            Err(RconError::Disconnected)
        ));
    }

    /// Against a real server: `RCON_TEST_ADDR=10.0.0.2:19999 RCON_TEST_PASSWORD=… cargo test
    /// rcon_live -- --ignored --nocapture`. Runs `RCON_TEST_COMMANDS` (`;`-separated, default
    /// `#players`) and prints server messages for `RCON_TEST_LISTEN_SECS`.
    #[tokio::test]
    #[ignore]
    async fn rcon_live() {
        let addr: SocketAddr = std::env::var("RCON_TEST_ADDR").unwrap().parse().unwrap();
        let password = std::env::var("RCON_TEST_PASSWORD").unwrap();
        let commands = std::env::var("RCON_TEST_COMMANDS").unwrap_or("#players".to_string());
        let listen: u64 = std::env::var("RCON_TEST_LISTEN_SECS")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);

        let (tx, mut messages) = mpsc::unbounded_channel();
        let client = RconClient::connect(addr, &password, Timing::default(), tx)
            .await
            .unwrap();
        println!("logged in to {addr}");
        for command in commands.split(';') {
            println!("> {command}\n{:?}", client.command(command).await);
        }
        let until = tokio::time::Instant::now() + Duration::from_secs(listen);
        while let Ok(Some(message)) = tokio::time::timeout_at(until, messages.recv()).await {
            println!("message: {message}");
        }
    }
}

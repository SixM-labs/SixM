//! Blocking client for tests, bots and the game client.
//!
//! Each client runs a small tokio runtime on a dedicated thread. Frames are
//! read by a separate task, so that a partially read frame is never cancelled
//! by an outgoing command.

use std::collections::HashMap;
use std::fmt;
use std::future::Future;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::mpsc::{self as std_mpsc, Receiver, Sender, SyncSender, sync_channel};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use quinn::{Connection, Endpoint, RecvStream, SendStream, VarInt};
use ring::digest::{self, SHA256};
use sixm_core::Value;
use tokio::sync::mpsc;
use tracing::{debug, info};

use crate::entities::{EntityEntry, EntityStateUpdate, EntityTransform};
use crate::error::NetError;
use crate::files::{FileHash, MAX_FILE_SIZE, ResourceEntry, hash_hex};
use crate::identity::{Credentials, Fingerprint, Identity};
use crate::latent::{self, LatentJob};
use crate::protocol::{
    ClientMessage, MAX_CARD_RESPONSE_BYTES, MAX_FRAME, MAX_PLAYER_NAME_LEN, PROTOCOL_VERSION,
    SERVER_NAME, ServerMessage,
};
use crate::transfer::{HEADER_LEN, parse_file_header};
use crate::transport::{ServerVerifier, Trust, client_config, close_connection, closing_reason};
use crate::wire::{
    decode_server_message, encode_client_state, encode_client_transforms, encode_command,
    encode_event, encode_frame, read_frame,
};

/// Time allowed for the connection to close after the client disconnects.
const DISCONNECT_GRACE: Duration = Duration::from_secs(1);
/// Application close code of a connection that failed during the handshake.
const CLOSE_HANDSHAKE_FAILED: u32 = 1;

/// Something the server sent to this client.
#[derive(Debug, Clone, PartialEq)]
pub enum ClientEvent {
    /// The server sent an event.
    Event { name: String, args: Vec<Value> },
    /// A state bag key was set. `value` is nil when the key was deleted.
    StateBag {
        bag: String,
        key: String,
        value: Value,
    },
    /// A state bag was removed, because its player left.
    StateBagRemoved { bag: String },
    /// One frame of the resource snapshot sent on join. An empty list ends
    /// the snapshot. Entries of the same name in consecutive frames belong to
    /// one resource.
    Resources { entries: Vec<ResourceEntry> },
    /// A resource started. Its files replace any earlier entry of that name.
    ResourceStarted { entry: ResourceEntry },
    /// A resource stopped.
    ResourceStopped { name: String },
    /// An entity was created.
    EntityCreated { entity: EntityEntry },
    /// New positions and rotations, as `(id, position, rotation, epoch)`.
    /// `epoch` changes each time the server moves the entity itself.
    EntityTransforms { updates: Vec<EntityTransform> },
    /// Delta updates of per-entity replicated state.
    EntityStates { updates: Vec<EntityStateUpdate> },
    /// An entity was deleted.
    EntityDeleted { id: u32 },
    /// A block of entity ids this client may create entities with.
    EntityIdLease { first: u32, count: u32 },
    /// The server refused the entity `id` the client asked for.
    EntityCreateRefused { id: u32, reason: String },
    /// An entity has a new owner, `0` for the server.
    EntityOwner {
        id: u32,
        owner: u32,
        epoch: u32,
        position: [f32; 3],
        rotation: [f32; 3],
    },
    /// The entities that existed when the client joined.
    EntitySnapshot { entities: Vec<EntityEntry> },
    /// Replicated convars, as `(name, value)`. A `None` value means the convar
    /// is no longer replicated.
    Convars {
        entries: Vec<(String, Option<String>)>,
    },
    /// The server kicked the client, or shut down, and gave a reason.
    Kicked { reason: String },
    /// The connection ended without a kick.
    Disconnected { reason: String },
}

/// Receivers waiting for a requested file, by hash. A waiter gets the file's
/// bytes, or `None` if the server does not advertise the file. A waiter whose
/// sender is dropped sees the connection end.
type Waiters = HashMap<FileHash, Vec<Sender<Option<Arc<Vec<u8>>>>>>;

/// The waiters of the file requests in flight, shared with the network thread.
type Pending = Arc<Mutex<Waiters>>;

/// Connection to a SixM server.
pub struct NetClient {
    player: u32,
    server_name: String,
    fingerprint: Fingerprint,
    commands: Option<mpsc::UnboundedSender<Arc<[u8]>>>,
    latent: Option<mpsc::Sender<LatentJob>>,
    events: Receiver<ClientEvent>,
    pending: Pending,
    thread: Option<JoinHandle<()>>,
}

/// Result of a successful handshake, reported back to the caller.
struct Welcome {
    player: u32,
    server_name: String,
}

impl NetClient {
    /// Connects to `addr` without checking the server's certificate, sends a
    /// `Hello` with `name` and waits for the server to accept or reject the
    /// connection. The client presents the certificate of `identity`, which the
    /// server derives the player's identifiers from. The connection is
    /// encrypted, but nothing shows that the server is the one the player meant
    /// to reach; use [`connect_pinned`](Self::connect_pinned) for that.
    ///
    /// A [`Identity::Persistent`] identity is read from its file, or created
    /// there when the file is missing. Returns [`NetError::Rejected`] if the
    /// server refuses, and [`NetError::Timeout`] if the handshake takes longer
    /// than `timeout`. Each progress message of the server while it defers the
    /// connection restarts that wait, and is logged at info level.
    pub fn connect(
        addr: SocketAddr,
        name: &str,
        identity: &Identity,
        timeout: Duration,
    ) -> Result<Self, NetError> {
        Self::connect_with(addr, name, identity, timeout, Trust::Any, |_| {}, |_| None)
    }

    /// Like [`connect`](Self::connect), and also calls `on_deferral` with the
    /// text of every progress message the server sends while the connection
    /// waits for its decision. The callback runs on the client's network
    /// thread, so it must not block.
    pub fn connect_observed(
        addr: SocketAddr,
        name: &str,
        identity: &Identity,
        timeout: Duration,
        on_deferral: impl FnMut(&str) + Send + 'static,
    ) -> Result<Self, NetError> {
        Self::connect_with(
            addr,
            name,
            identity,
            timeout,
            Trust::Any,
            on_deferral,
            |_| None,
        )
    }

    /// Connects with optional certificate pinning (`fingerprint`), deferral text
    /// observer (`on_deferral`), and Adaptive Card handler (`on_card`).
    pub fn connect_with_card_handler(
        addr: SocketAddr,
        name: &str,
        fingerprint: Option<&Fingerprint>,
        identity: &Identity,
        timeout: Duration,
        on_deferral: impl FnMut(&str) + Send + 'static,
        on_card: impl FnMut(&str) -> Option<String> + Send + 'static,
    ) -> Result<Self, NetError> {
        let trust = match fingerprint {
            Some(fp) => Trust::Pinned(*fp),
            None => Trust::Any,
        };
        Self::connect_with(addr, name, identity, timeout, trust, on_deferral, on_card)
    }

    /// Like [`connect`](Self::connect), but accepts only a server whose
    /// certificate has the given fingerprint. Otherwise the handshake fails
    /// with [`NetError::CertificateMismatch`].
    pub fn connect_pinned(
        addr: SocketAddr,
        name: &str,
        fingerprint: &Fingerprint,
        identity: &Identity,
        timeout: Duration,
    ) -> Result<Self, NetError> {
        Self::connect_with(
            addr,
            name,
            identity,
            timeout,
            Trust::Pinned(*fingerprint),
            |_| {},
            |_| None,
        )
    }

    fn connect_with(
        addr: SocketAddr,
        name: &str,
        identity: &Identity,
        timeout: Duration,
        trust: Trust,
        on_deferral: impl FnMut(&str) + Send + 'static,
        on_card: impl FnMut(&str) -> Option<String> + Send + 'static,
    ) -> Result<Self, NetError> {
        let name = name.trim().to_owned();
        if name.is_empty() || name.chars().count() > MAX_PLAYER_NAME_LEN {
            return Err(NetError::InvalidInput(format!(
                "player name must be 1 to {MAX_PLAYER_NAME_LEN} characters"
            )));
        }
        let credentials = Credentials::load(identity)?;
        let fingerprint = credentials.fingerprint();
        let (commands, command_rx) = mpsc::unbounded_channel();
        let (latent_tx, latent_rx) = mpsc::channel(crate::protocol::LATENT_QUEUE_LEN);
        let (events_tx, events) = std_mpsc::channel();
        let (ready_tx, ready_rx) = sync_channel(1);
        let pending = Pending::default();
        let thread_pending = Arc::clone(&pending);
        let thread = thread::Builder::new()
            .name("sixm-client".to_owned())
            .spawn(move || {
                let link = Link {
                    ready: ready_tx,
                    commands: command_rx,
                    latent: latent_rx,
                    events: events_tx,
                    pending: thread_pending,
                    on_deferral: Box::new(on_deferral),
                    on_card: Box::new(on_card),
                };
                run_thread(addr, name, timeout, trust, credentials, link);
            })
            .map_err(NetError::Io)?;
        match ready_rx.recv() {
            Ok(Ok(welcome)) => Ok(Self {
                player: welcome.player,
                server_name: welcome.server_name,
                fingerprint,
                commands: Some(commands),
                latent: Some(latent_tx),
                events,
                pending,
                thread: Some(thread),
            }),
            Ok(Err(err)) => {
                let _ = thread.join();
                Err(err)
            }
            Err(_) => {
                let _ = thread.join();
                Err(NetError::Closed)
            }
        }
    }

    /// Player id the server assigned to this client.
    pub fn player(&self) -> u32 {
        self.player
    }

    /// Name the server sent in its welcome.
    pub fn server_name(&self) -> &str {
        &self.server_name
    }

    /// Fingerprint of the client certificate this client presented. The server
    /// derives the player's `license` identifier from it.
    pub fn fingerprint(&self) -> Fingerprint {
        self.fingerprint
    }

    /// Sends an event to the server.
    pub fn send_event(&self, name: &str, args: &[Value]) -> Result<(), NetError> {
        let frame = encode_event(ClientMessage::EVENT_TAG, name, args, MAX_FRAME)?;
        self.commands
            .as_ref()
            .ok_or(NetError::Closed)?
            .send(frame)
            .map_err(|_| NetError::Closed)
    }

    /// Sends an event over its own paced QUIC stream so it does not block normal events.
    /// `bps` is bytes per second, clamped to [`crate::MIN_LATENT_RATE`]..
    /// [`crate::MAX_LATENT_RATE`]; zero selects [`crate::DEFAULT_LATENT_RATE`].
    pub fn send_latent_event(&self, name: &str, args: &[Value], bps: u64) -> Result<(), NetError> {
        let queue = self.latent.as_ref().ok_or(NetError::Closed)?;
        let permit = queue.try_reserve().map_err(|err| match err {
            mpsc::error::TrySendError::Full(()) => NetError::QueueFull,
            mpsc::error::TrySendError::Closed(()) => NetError::Closed,
        })?;
        let body = latent::encode_body(name, args)?;
        let job = LatentJob {
            body: Arc::new(body),
            bytes_per_second: latent::pacing_rate(bps),
        };
        permit.send(job);
        Ok(())
    }

    /// Sends a console line to the server, which runs it with this player's
    /// permissions. The line must be 1 to 4096 bytes long.
    pub fn send_command(&self, line: &str) -> Result<(), NetError> {
        let frame = encode_command(line, MAX_FRAME)?;
        self.commands
            .as_ref()
            .ok_or(NetError::Closed)?
            .send(frame)
            .map_err(|_| NetError::Closed)
    }

    /// Sends the transforms of entities this client owns, as `(id, position,
    /// rotation, epoch)`. They travel in as few messages as possible, each
    /// carrying at most 1024 updates. Nothing is sent for an empty list.
    pub fn send_entity_transforms(&self, updates: &[EntityTransform]) -> Result<(), NetError> {
        let commands = self.commands.as_ref().ok_or(NetError::Closed)?;
        for frame in encode_client_transforms(updates, MAX_FRAME)? {
            commands.send(frame).map_err(|_| NetError::Closed)?;
        }
        Ok(())
    }

    /// Asks the server to create an entity owned by this client, with the id
    /// `id` from its lease. The server answers with an `EntityCreated` for the
    /// id, or an `EntityCreateRefused`.
    pub fn send_create_entity(
        &self,
        id: u32,
        kind: u8,
        model: u32,
        position: [f32; 3],
        rotation: [f32; 3],
    ) -> Result<(), NetError> {
        let frame = encode_frame(
            &ClientMessage::CreateEntity {
                id,
                kind,
                model,
                position,
                rotation,
            },
            MAX_FRAME,
        )?;
        self.send_frame(frame)
    }

    /// Asks the server for control of the entity `id`, which no player owns.
    pub fn send_request_entity_control(&self, id: u32) -> Result<(), NetError> {
        let frame = encode_frame(&ClientMessage::RequestEntityControl { id }, MAX_FRAME)?;
        self.send_frame(frame)
    }

    /// Sends a state bag write to the server.
    pub fn send_state(&self, bag: &str, key: &str, value: &Value) -> Result<(), NetError> {
        let frame = encode_client_state(bag, key, value, MAX_FRAME)?;
        self.send_frame(frame)
    }

    /// Queues one encoded frame for the connection.
    fn send_frame(&self, frame: Arc<[u8]>) -> Result<(), NetError> {
        let commands = self.commands.as_ref().ok_or(NetError::Closed)?;
        commands.send(frame).map_err(|_| NetError::Closed)
    }

    /// Waits up to `timeout` for the next event from the server. Returns `None`
    /// on timeout or once the connection has ended and every event was read.
    pub fn recv_timeout(&self, timeout: Duration) -> Option<ClientEvent> {
        self.events.recv_timeout(timeout).ok()
    }

    /// Downloads the file with `hash` and checks it against `expected_size`
    /// and the hash. Blocks for at most `timeout` in total.
    ///
    /// Fails with [`NetError::FileUnavailable`] when the server does not
    /// advertise the file, and with [`NetError::Integrity`] when the bytes do
    /// not match the size or the hash. `expected_size` may not exceed
    /// [`MAX_FILE_SIZE`].
    pub fn download(
        &self,
        hash: FileHash,
        expected_size: u64,
        timeout: Duration,
    ) -> Result<Vec<u8>, NetError> {
        if expected_size > MAX_FILE_SIZE {
            return Err(NetError::InvalidInput(format!(
                "a file of {expected_size} bytes is over the {MAX_FILE_SIZE} byte limit"
            )));
        }
        let (waiter, delivered) = std_mpsc::channel();
        lock(&self.pending).entry(hash).or_default().push(waiter);
        let request = encode_frame(&ClientMessage::RequestFile { hash }, MAX_FRAME)?;
        self.commands
            .as_ref()
            .ok_or(NetError::Closed)?
            .send(request)
            .map_err(|_| NetError::Closed)?;
        let bytes = match delivered.recv_timeout(timeout) {
            Ok(Some(bytes)) => bytes,
            Ok(None) => {
                return Err(NetError::FileUnavailable {
                    hash: hash_hex(&hash),
                });
            }
            Err(std_mpsc::RecvTimeoutError::Timeout) => return Err(NetError::Timeout),
            Err(std_mpsc::RecvTimeoutError::Disconnected) => return Err(NetError::Closed),
        };
        verify(&bytes, &hash, expected_size)?;
        Ok(Arc::unwrap_or_clone(bytes))
    }

    /// Closes the connection and waits for the client thread to finish.
    pub fn disconnect(self) {
        drop(self);
    }

    fn stop(&mut self) {
        drop(self.commands.take());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for NetClient {
    fn drop(&mut self) {
        self.stop();
    }
}

impl fmt::Debug for NetClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NetClient")
            .field("player", &self.player)
            .field("server_name", &self.server_name)
            .finish_non_exhaustive()
    }
}

/// Connection state after a successful handshake.
struct Established {
    endpoint: Endpoint,
    connection: Connection,
    send: SendStream,
    recv: RecvStream,
}

/// Callback invoked when the server presents an Adaptive Card during deferral.
type CardHandler = Box<dyn FnMut(&str) -> Option<String> + Send>;

/// The channels that connect the caller's thread with the client thread.
struct Link {
    ready: SyncSender<Result<Welcome, NetError>>,
    commands: mpsc::UnboundedReceiver<Arc<[u8]>>,
    latent: mpsc::Receiver<LatentJob>,
    events: Sender<ClientEvent>,
    pending: Pending,
    /// Called with every progress message received during the handshake.
    on_deferral: Box<dyn FnMut(&str) + Send>,
    /// Called when the server presents an Adaptive Card during deferral.
    on_card: CardHandler,
}

fn run_thread(
    addr: SocketAddr,
    name: String,
    timeout: Duration,
    trust: Trust,
    credentials: Credentials,
    link: Link,
) {
    let Link {
        ready,
        commands,
        latent,
        events,
        pending,
        mut on_deferral,
        mut on_card,
    } = link;
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(err) => {
            let _ = ready.send(Err(NetError::Io(err)));
            return;
        }
    };
    runtime.block_on(async move {
        let handshake = establish(
            addr,
            &name,
            trust,
            credentials,
            timeout,
            &mut *on_deferral,
            &mut *on_card,
        )
        .await;
        let established = match handshake {
            Ok((established, welcome)) => {
                if ready.send(Ok(welcome)).is_err() {
                    return;
                }
                established
            }
            Err(err) => {
                let _ = ready.send(Err(err));
                return;
            }
        };
        session(established, commands, latent, events, pending).await;
    });
}

/// Waits for `future` until `deadline`. A deadline that passes is a timeout.
async fn until<F: Future>(
    deadline: tokio::time::Instant,
    future: F,
) -> Result<F::Output, NetError> {
    tokio::time::timeout_at(deadline, future)
        .await
        .map_err(|_| NetError::Timeout)
}

/// Connects with the client certificate, then greets the server. The handshake
/// must finish within `timeout`, and every progress message from the server
/// starts that wait again.
async fn establish(
    addr: SocketAddr,
    name: &str,
    trust: Trust,
    credentials: Credentials,
    timeout: Duration,
    on_deferral: &mut dyn FnMut(&str),
    on_card: &mut dyn FnMut(&str) -> Option<String>,
) -> Result<(Established, Welcome), NetError> {
    let mut deadline = tokio::time::Instant::now() + timeout;
    let bind = if addr.is_ipv4() {
        SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0))
    } else {
        SocketAddr::from((Ipv6Addr::UNSPECIFIED, 0))
    };
    let verifier = ServerVerifier::new(trust);
    let mut endpoint =
        Endpoint::client(bind).map_err(|source| NetError::Bind { addr: bind, source })?;
    endpoint.set_default_client_config(client_config(&verifier, credentials)?);
    let connecting = endpoint
        .connect(addr, SERVER_NAME)
        .map_err(|err| NetError::Connect(err.to_string()))?;
    let connection = until(deadline, connecting)
        .await?
        .map_err(|err| verifier.handshake_error(&err))?;
    match greet(
        &connection,
        name,
        timeout,
        &mut deadline,
        on_deferral,
        on_card,
    )
    .await
    {
        Ok((send, recv, welcome)) => Ok((
            Established {
                endpoint,
                connection,
                send,
                recv,
            },
            welcome,
        )),
        Err(err) => {
            // Closing now tells the server that the player is gone, so a
            // connection held by deferrals ends at once and not at idle timeout.
            close_connection(&connection, CLOSE_HANDSHAKE_FAILED, &err.to_string());
            let _ = tokio::time::timeout(DISCONNECT_GRACE, endpoint.wait_idle()).await;
            Err(err)
        }
    }
}

/// Opens the stream, sends the `Hello` and reads messages until the `Welcome`.
/// `deadline` moves on every progress message of the server.
async fn greet(
    connection: &Connection,
    name: &str,
    timeout: Duration,
    deadline: &mut tokio::time::Instant,
    on_deferral: &mut dyn FnMut(&str),
    on_card: &mut dyn FnMut(&str) -> Option<String>,
) -> Result<(SendStream, RecvStream, Welcome), NetError> {
    let (mut send, mut recv) = until(*deadline, connection.open_bi())
        .await?
        .map_err(|err| NetError::Connect(err.to_string()))?;
    let hello = encode_frame(
        &ClientMessage::Hello {
            protocol: PROTOCOL_VERSION,
            name: name.to_owned(),
        },
        MAX_FRAME,
    )?;
    until(*deadline, send.write_all(&hello))
        .await?
        .map_err(|err| NetError::Connect(err.to_string()))?;
    let welcome = loop {
        let payload = until(*deadline, read_frame(&mut recv, MAX_FRAME))
            .await??
            .ok_or(NetError::Closed)?;
        match decode_server_message(&payload)? {
            ServerMessage::Deferral { message } => {
                info!("the server defers the connection: {message}");
                on_deferral(&message);
                *deadline = tokio::time::Instant::now() + timeout;
            }
            ServerMessage::PresentCard { id, card_json } => {
                let data_json = on_card(&card_json);
                if let Some(ref json) = data_json
                    && json.len() > MAX_CARD_RESPONSE_BYTES
                {
                    return Err(NetError::InvalidInput(format!(
                        "card response is over {MAX_CARD_RESPONSE_BYTES} bytes"
                    )));
                }
                let frame =
                    encode_frame(&ClientMessage::CardResponse { id, data_json }, MAX_FRAME)?;
                *deadline = tokio::time::Instant::now() + timeout;
                until(*deadline, send.write_all(&frame))
                    .await?
                    .map_err(|err| NetError::Connect(err.to_string()))?;
                *deadline = tokio::time::Instant::now() + timeout;
            }
            ServerMessage::Welcome {
                player,
                server_name,
            } => {
                break Welcome {
                    player,
                    server_name,
                };
            }
            ServerMessage::Rejected { reason } | ServerMessage::Kicked { reason } => {
                return Err(NetError::Rejected(reason));
            }
            ServerMessage::Event { .. }
            | ServerMessage::StateBag { .. }
            | ServerMessage::StateBagRemoved { .. }
            | ServerMessage::StateSnapshot { .. }
            | ServerMessage::Resources { .. }
            | ServerMessage::ResourceStarted { .. }
            | ServerMessage::ResourceStopped { .. }
            | ServerMessage::FileUnavailable { .. }
            | ServerMessage::EntityCreated { .. }
            | ServerMessage::EntityTransforms { .. }
            | ServerMessage::EntityDeleted { .. }
            | ServerMessage::EntitySnapshot { .. }
            | ServerMessage::EntityIdLease { .. }
            | ServerMessage::EntityCreateRefused { .. }
            | ServerMessage::EntityOwner { .. }
            | ServerMessage::EntityStates { .. }
            | ServerMessage::Convars { .. } => {
                return Err(NetError::Protocol(
                    "the server sent a message before the welcome".to_owned(),
                ));
            }
        }
    };
    Ok((send, recv, welcome))
}

/// Forwards outgoing frames and incoming events until either side ends. Files
/// the server sends on unidirectional streams are received alongside.
async fn session(
    established: Established,
    mut commands: mpsc::UnboundedReceiver<Arc<[u8]>>,
    mut latent_jobs: mpsc::Receiver<LatentJob>,
    events: Sender<ClientEvent>,
    pending: Pending,
) {
    let Established {
        endpoint,
        connection,
        mut send,
        recv,
        ..
    } = established;
    let mut reader = tokio::spawn(pump_events(
        recv,
        connection.clone(),
        events.clone(),
        Arc::clone(&pending),
    ));
    let files = tokio::spawn(accept_streams(
        connection.clone(),
        Arc::clone(&pending),
        events.clone(),
    ));
    let latent_connection = connection.clone();
    let latent_sender = tokio::spawn(async move {
        let mut seq = 0;
        while let Some(job) = latent_jobs.recv().await {
            if latent::send(&latent_connection, &mut seq, &job, None)
                .await
                .is_err()
            {
                break;
            }
        }
    });
    let reader_finished = loop {
        tokio::select! {
            outgoing = commands.recv() => match outgoing {
                Some(frame) => {
                    if send.write_all(&frame).await.is_err() {
                        break false;
                    }
                }
                None => break false,
            },
            _ = &mut reader => break true,
        }
    };
    if !reader_finished {
        reader.abort();
    }
    files.abort();
    latent_sender.abort();
    // Waiters for files that will never arrive see the connection end.
    lock(&pending).clear();
    close_connection(&connection, 0, "client disconnected");
    let _ = tokio::time::timeout(DISCONNECT_GRACE, endpoint.wait_idle()).await;
    if !reader_finished {
        let _ = reader.await;
    }
    let _ = files.await;
    let _ = latent_sender.await;
}

/// Accepts the unidirectional streams that carry requested files, one task each.
async fn accept_streams(connection: Connection, pending: Pending, events: Sender<ClientEvent>) {
    let slots = Arc::new(tokio::sync::Semaphore::new(
        crate::protocol::MAX_LATENT_STREAMS,
    ));
    let sequencer = Arc::new(Mutex::new(latent::Sequencer::default()));
    let mut tasks = tokio::task::JoinSet::new();
    loop {
        tokio::select! {
            Some(_) = tasks.join_next(), if !tasks.is_empty() => {},
            incoming = connection.accept_uni(), if tasks.len() < crate::protocol::MAX_LATENT_STREAMS + crate::protocol::MAX_CONCURRENT_TRANSFERS => match incoming {
                Ok(recv) => { tasks.spawn(dispatch_stream(recv, Arc::clone(&pending), events.clone(), Arc::clone(&slots), Arc::clone(&sequencer), connection.clone())); },
                Err(_) => break,
            },
            _ = connection.closed() => break,
        }
    }
    tasks.abort_all();
}

async fn dispatch_stream(
    mut recv: RecvStream,
    pending: Pending,
    events: Sender<ClientEvent>,
    slots: Arc<tokio::sync::Semaphore>,
    sequencer: Arc<Mutex<latent::Sequencer>>,
    connection: Connection,
) {
    let Some(kind) = latent::read_kind(&mut recv).await else {
        protocol_violation(
            &connection,
            &events,
            "server stream ended before its kind byte",
        );
        return;
    };
    match kind {
        crate::protocol::STREAM_KIND_FILE => receive_file(recv, pending).await,
        crate::protocol::STREAM_KIND_LATENT => {
            let Some(arrival) = latent::receive(recv, slots, None).await else {
                protocol_violation(
                    &connection,
                    &events,
                    "server latent stream ended before its sequence header",
                );
                return;
            };
            {
                let ready = match sequencer
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push(arrival)
                {
                    Ok(ready) => ready,
                    Err(err) => {
                        protocol_violation(&connection, &events, &err.to_string());
                        return;
                    }
                };
                for item in ready {
                    if events
                        .send(ClientEvent::Event {
                            name: item.name,
                            args: item.args,
                        })
                        .is_err()
                    {
                        break;
                    }
                }
            }
        }
        _ => protocol_violation(
            &connection,
            &events,
            "unexpected server unidirectional stream",
        ),
    }
}

/// Reads one file stream and hands its bytes to the callers waiting for that
/// hash. A stream nobody waits for is stopped. A stream that fails drops the
/// waiters, so they see the connection end.
async fn receive_file(mut recv: RecvStream, pending: Pending) {
    let mut header = [0_u8; HEADER_LEN];
    if recv.read_exact(&mut header).await.is_err() {
        return;
    }
    let (hash, size) = parse_file_header(&header);

    let waiters = lock(&pending).remove(&hash);
    let Some(waiters) = waiters else {
        let _ = recv.stop(VarInt::from_u32(0));
        return;
    };
    let Ok(len) = usize::try_from(size) else {
        return;
    };
    if size > MAX_FILE_SIZE {
        return;
    }
    let mut body = vec![0_u8; len];
    if recv.read_exact(&mut body).await.is_err() {
        return;
    }
    let bytes = Arc::new(body);
    for waiter in waiters {
        let _ = waiter.send(Some(Arc::clone(&bytes)));
    }
}

/// Checks downloaded bytes against the size and hash the server advertised.
fn verify(bytes: &[u8], hash: &FileHash, expected_size: u64) -> Result<(), NetError> {
    let actual_size = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    if actual_size != expected_size {
        return Err(NetError::Integrity {
            hash: hash_hex(hash),
            reason: format!("expected {expected_size} bytes, got {actual_size}"),
        });
    }
    if digest::digest(&SHA256, bytes).as_ref() != hash {
        return Err(NetError::Integrity {
            hash: hash_hex(hash),
            reason: "SHA-256 does not match".to_owned(),
        });
    }
    Ok(())
}

/// Locks the waiters. A poisoned lock still holds consistent data, since every
/// update is a single map operation, so the guard is used anyway.
fn lock(pending: &Pending) -> MutexGuard<'_, Waiters> {
    pending.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Reads server messages and reports them until the connection ends.
async fn pump_events(
    mut recv: RecvStream,
    connection: Connection,
    events: Sender<ClientEvent>,
    pending: Pending,
) {
    loop {
        match read_frame(&mut recv, MAX_FRAME).await {
            Ok(Some(payload)) => match decode_server_message(&payload) {
                Ok(message) => {
                    if !dispatch_server_message(message, &connection, &events, &pending) {
                        return;
                    }
                }
                Err(err) => {
                    protocol_violation(&connection, &events, &err.to_string());
                    return;
                }
            },
            Ok(None) | Err(NetError::Closed) => {
                let reason = closing_reason(&connection).await;
                let _ = events.send(ClientEvent::Disconnected { reason });
                return;
            }
            Err(err) => {
                protocol_violation(&connection, &events, &err.to_string());
                return;
            }
        }
    }
}

/// Handles one decoded [`ServerMessage`]. Returns `false` when the reader
/// loop should stop.
fn dispatch_server_message(
    message: ServerMessage,
    connection: &Connection,
    events: &Sender<ClientEvent>,
    pending: &Pending,
) -> bool {
    let event = match message {
        ServerMessage::Event { name, args } => ClientEvent::Event { name, args: args.0 },
        ServerMessage::StateBag { bag, key, value } => ClientEvent::StateBag {
            bag,
            key,
            value: value.0,
        },
        ServerMessage::StateBagRemoved { bag } => ClientEvent::StateBagRemoved { bag },
        ServerMessage::Resources { entries } => ClientEvent::Resources { entries },
        ServerMessage::ResourceStarted { entry } => ClientEvent::ResourceStarted { entry },
        ServerMessage::ResourceStopped { name } => ClientEvent::ResourceStopped { name },
        ServerMessage::FileUnavailable { hash } => {
            let waiters = lock(pending).remove(&hash).unwrap_or_default();
            for waiter in waiters {
                let _ = waiter.send(None);
            }
            return true;
        }
        ServerMessage::StateSnapshot { entries } => {
            for (bag, key, value) in entries {
                let event = ClientEvent::StateBag {
                    bag,
                    key,
                    value: value.0,
                };
                if events.send(event).is_err() {
                    debug!("the client handle was dropped, stopping the event reader");
                    return false;
                }
            }
            return true;
        }
        ServerMessage::EntityCreated { entity } => ClientEvent::EntityCreated { entity },
        ServerMessage::EntityTransforms { updates } => ClientEvent::EntityTransforms { updates },
        ServerMessage::EntityDeleted { id } => ClientEvent::EntityDeleted { id },
        ServerMessage::EntityIdLease { first, count } => {
            ClientEvent::EntityIdLease { first, count }
        }
        ServerMessage::EntityCreateRefused { id, reason } => {
            ClientEvent::EntityCreateRefused { id, reason }
        }
        ServerMessage::EntityOwner {
            id,
            owner,
            epoch,
            position,
            rotation,
        } => ClientEvent::EntityOwner {
            id,
            owner,
            epoch,
            position,
            rotation,
        },
        ServerMessage::EntityStates { updates } => ClientEvent::EntityStates { updates },
        ServerMessage::EntitySnapshot { entities } => ClientEvent::EntitySnapshot { entities },
        ServerMessage::Convars { entries } => ClientEvent::Convars { entries },
        ServerMessage::Kicked { reason } => {
            let _ = events.send(ClientEvent::Kicked { reason });
            return false;
        }
        ServerMessage::Welcome { .. }
        | ServerMessage::Rejected { .. }
        | ServerMessage::Deferral { .. }
        | ServerMessage::PresentCard { .. } => {
            protocol_violation(connection, events, "unexpected handshake message");
            return false;
        }
    };
    if events.send(event).is_err() {
        debug!("the client handle was dropped, stopping the event reader");
        return false;
    }
    true
}

fn protocol_violation(connection: &Connection, events: &Sender<ClientEvent>, reason: &str) {
    close_connection(connection, 1, reason);
    let _ = events.send(ClientEvent::Disconnected {
        reason: format!("protocol error: {reason}"),
    });
}

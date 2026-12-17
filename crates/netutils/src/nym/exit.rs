//! Exit path: TCP byte streams to any `host:port` through a public network requester
//!
//! - own ephemeral identity, new at every client start (nothing of the exit path kept on disk)
//! - each stream = the next exit of a shuffled walk ([`walk`]), Connect sent anonymously with reply
//!   SURBs (exit never learns our address, replies carry no tag)
//! - exits: network requesters whose gateway is in the client's topology at start (no per-exit
//!   `ExitPolicy` query: a policy refusal = `ConnectionError` → next exit)

mod frame;
mod stream;
#[cfg(test)]
pub(super) mod tests;
mod walk;

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use nym_sdk::mixnet::{
    InputMessage, MixnetClient, MixnetMessageSender as _, Recipient, ReconstructedMessage,
    TransmissionLane,
};
use nym_validator_client::nym_api::NymApiClientExt as _;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio_stream::StreamExt as _;

use crate::time::{DISCOVERY_TIMEOUT, EXIT_FIRST_REPLY_DEADLINE, ROUTED_CONNECT_TIMEOUT};
use frame::{ConnectionId, Reply};
pub use stream::ExitStream;
use walk::Exits;

/// Exits one stream may try before [`ExitError::Exit`] (≈ half of drawn exits dead live)
pub(crate) const EXIT_ATTEMPTS: u32 = 5;
const _: () = assert!(
    EXIT_FIRST_REPLY_DEADLINE.as_secs() * (EXIT_ATTEMPTS as u64) < ROUTED_CONNECT_TIMEOUT.as_secs(),
    "a routed connect must outlast every exit attempt"
);
/// SURBs on Connect / on each Send (socks5-client-core defaults; exits ask for more when short)
const CONNECT_SURBS: u32 = 20;
const SEND_SURBS: u32 = 3;
/// Messages queued between streams and the nym client input
const OUTBOUND_QUEUE: usize = 64;

/// Exit identity shared by every clone; each [`Self::open`] = one stream, fresh exit
#[derive(Clone)]
pub(super) struct ExitClient(Arc<Inner>);

#[derive(Debug, thiserror::Error)]
pub enum ExitError {
    #[error("nym client holds no network topology")]
    NoTopology,
    #[error("nym directory query failed: {0}")]
    Directory(String),
    #[error("nym directory did not answer within {0:?}")]
    DirectoryTimeout(Duration),
    #[error("no network requester behind a gateway of the current topology")]
    NoExits,
    #[error("uri {0} names no host and port")]
    InvalidUri(http::Uri),
    #[error("exit client disconnected")]
    Disconnected,
    #[error("{attempts} exits tried, the last {last}")]
    Exit { attempts: u32, last: ExitFailure },
}

/// Why one exit was given up before its first reply
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ExitFailure {
    #[error("refused the connection: {0}")]
    Refused(String),
    #[error("sent no reply within {0:?}")]
    Silent(Duration),
}

impl From<ExitError> for std::io::Error {
    fn from(error: ExitError) -> Self {
        use std::io::ErrorKind;
        let kind = match &error {
            ExitError::Disconnected => ErrorKind::ConnectionAborted,
            ExitError::Exit {
                last: ExitFailure::Refused(_),
                ..
            } => ErrorKind::ConnectionRefused,
            ExitError::Exit {
                last: ExitFailure::Silent(_),
                ..
            } => ErrorKind::TimedOut,
            _ => ErrorKind::Other,
        };
        Self::new(kind, error)
    }
}

type Conns = Arc<Mutex<HashMap<ConnectionId, mpsc::UnboundedSender<Reply>>>>;

struct Inner {
    outbound: mpsc::Sender<InputMessage>,
    conns: Conns,
    exits: Mutex<Exits>,
    client: Mutex<Option<ClientTask>>,
}

/// Owns the nym client: routes replies, stops (→ disconnect) on signal or when [`Inner`] drops
struct ClientTask {
    stop: oneshot::Sender<()>,
    task: JoinHandle<()>,
}

impl ExitClient {
    /// Exit discovery on `client` (connected), then its reply router
    pub(super) async fn start(client: MixnetClient) -> Result<Self, ExitError> {
        let exits = match discover(&client).await {
            Ok(exits) => exits,
            Err(error) => {
                client.disconnect().await;
                return Err(error);
            }
        };
        let (outbound, outbound_rx) = mpsc::channel(OUTBOUND_QUEUE);
        let conns = Conns::default();
        let (stop, stopped) = oneshot::channel();
        let task = tokio::spawn(drive(client, outbound_rx, conns.clone(), stopped));
        Ok(Self::from_parts(
            outbound,
            conns,
            exits,
            Some(ClientTask { stop, task }),
        ))
    }

    /// Resolves once the nym client behind this exit path is gone (stopped or died)
    pub(super) async fn ended(&self) {
        self.0.outbound.closed().await;
    }

    /// Every clone and open stream fails from here on
    pub(super) async fn disconnect(self) {
        let client = lock(&self.0.client).take();
        if let Some(ClientTask { stop, task }) = client {
            let _ = stop.send(());
            if let Err(error) = task.await {
                tracing::warn!(%error, "exit client task ended abnormally");
            }
        }
    }

    fn from_parts(
        outbound: mpsc::Sender<InputMessage>,
        conns: Conns,
        exits: Exits,
        client: Option<ClientTask>,
    ) -> Self {
        Self(Arc::new(Inner {
            outbound,
            conns,
            exits: Mutex::new(exits),
            client: Mutex::new(client),
        }))
    }

    /// One stream to `uri`'s `host:port` through the next exit
    pub(super) async fn open(&self, uri: http::Uri) -> Result<ExitStream, ExitError> {
        Arc::clone(&self.0).open(uri).await
    }
}

impl Inner {
    async fn open(self: Arc<Self>, uri: http::Uri) -> Result<ExitStream, ExitError> {
        let remote = remote_address(&uri).ok_or(ExitError::InvalidUri(uri))?;
        let exit = self.next_exit();
        let (conn_id, replies) = self.register();
        if let Err(error) = self.connect(exit, conn_id, &remote).await {
            self.deregister(conn_id);
            return Err(error);
        }
        Ok(stream::open(self, remote, exit, conn_id, replies))
    }

    fn next_exit(&self) -> Recipient {
        lock(&self.exits).next()
    }

    fn register(&self) -> (ConnectionId, mpsc::UnboundedReceiver<Reply>) {
        let (tx, rx) = mpsc::unbounded_channel();
        let mut conns = lock(&self.conns);
        loop {
            let conn_id = rand::random();
            if let Entry::Vacant(entry) = conns.entry(conn_id) {
                entry.insert(tx);
                return (conn_id, rx);
            }
        }
    }

    fn deregister(&self, conn_id: ConnectionId) {
        lock(&self.conns).remove(&conn_id);
    }

    async fn connect(
        &self,
        exit: Recipient,
        conn_id: ConnectionId,
        remote: &str,
    ) -> Result<(), ExitError> {
        let payload = frame::connect(conn_id, remote).expect("remote_address bounds its length");
        self.send(exit, conn_id, payload, CONNECT_SURBS).await
    }

    async fn send(
        &self,
        exit: Recipient,
        conn_id: ConnectionId,
        payload: Vec<u8>,
        reply_surbs: u32,
    ) -> Result<(), ExitError> {
        let lane = TransmissionLane::ConnectionId(conn_id);
        let message = InputMessage::new_anonymous(exit, payload, reply_surbs, lane, None);
        self.outbound
            .send(message)
            .await
            .map_err(|_| ExitError::Disconnected)
    }
}

/// `host:port` for the exit's Connect (scheme default port; IPv6 bracketed)
fn remote_address(uri: &http::Uri) -> Option<String> {
    let host = uri.host().filter(|host| !host.is_empty())?;
    let port = uri.port_u16().or(match uri.scheme_str() {
        Some("https") => Some(443),
        Some("http") => Some(80),
        _ => None,
    })?;
    let remote = if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    };
    (remote.len() <= usize::from(u16::MAX)).then_some(remote)
}

/// Network requesters on exit-policy whose gateway the client can route to now
async fn discover(client: &MixnetClient) -> Result<Exits, ExitError> {
    let routes = client
        .read_current_route_provider()
        .ok_or(ExitError::NoTopology)?;
    let directory =
        super::cache::nym_api().map_err(|error| ExitError::Directory(error.to_string()))?;
    let nodes = tokio::time::timeout(DISCOVERY_TIMEOUT, directory.get_all_described_nodes_v2())
        .await
        .map_err(|_| ExitError::DirectoryTimeout(DISCOVERY_TIMEOUT))?
        .map_err(|error| ExitError::Directory(error.to_string()))?;
    let exits = nodes
        .into_iter()
        .filter_map(|node| node.description.network_requester)
        .filter(|requester| requester.uses_exit_policy)
        .filter_map(|requester| requester.address.parse::<Recipient>().ok())
        .filter(|exit| routes.egress_by_identity(exit.gateway()).is_ok())
        .collect();
    Exits::new(exits, rand::make_rng()).ok_or(ExitError::NoExits)
}

async fn drive(
    mut client: MixnetClient,
    mut outbound: mpsc::Receiver<InputMessage>,
    conns: Conns,
    mut stop: oneshot::Receiver<()>,
) {
    let sender = client.split_sender();
    let died = client.cancellation_token();
    // owns `outbound`: its end closes the queue, which `ExitClient::ended` reports
    let mut forward = tokio::spawn(async move {
        while let Some(message) = outbound.recv().await {
            if sender.send(message).await.is_err() {
                break;
            }
        }
    });
    loop {
        tokio::select! {
            _ = &mut stop => break,
            () = died.cancelled() => break,
            _ = &mut forward => break,
            message = client.next() => match message {
                Some(message) => route(&conns, message),
                None => break,
            },
        }
    }
    forward.abort();
    lock(&conns).clear();
    client.disconnect().await;
}

/// Reconstructed message → its stream by `conn_id` (exit replies ride SURBs: `sender_tag` = None)
fn route(conns: &Conns, message: ReconstructedMessage) {
    if message.sender_tag.is_some() {
        tracing::debug!("dropped a repliable message (exits answer over SURBs only)");
        return;
    }
    match frame::decode(&message.message) {
        Ok((conn_id, reply)) => match lock(conns).get(&conn_id) {
            Some(stream) => {
                let _ = stream.send(reply);
            }
            None => tracing::trace!(conn_id, "reply for a closed stream dropped"),
        },
        Err(error) => tracing::debug!(%error, "undecodable reply dropped"),
    }
}

/// Poison-tolerant (guarded maps stay consistent: single insert/remove/clear per lock)
fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

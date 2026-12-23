//! Exit path: TCP byte streams to any `host:port` through a public network requester
//!
//! - own ephemeral identity, new at every client start (nothing of the exit path kept on disk)
//! - each stream = the next exit of a shuffled walk ([`walk`]), Connect sent anonymously with reply
//!   SURBs (exit never learns our address, replies carry no tag)
//! - exits = the directory's ([`super::directory`]), replaced whenever it is refetched
//! - [`ExitClient::ping`]: a message to our own address, the client's proof of a live round trip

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
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio_stream::StreamExt as _;

use crate::time::MIXNET_PING_DEADLINE;
use frame::{ConnectionId, Reply};
pub use stream::ExitStream;
pub(super) use walk::Exits;

/// SURBs on Connect / on each Send (socks5-client-core defaults; exits ask for more when short)
const CONNECT_SURBS: u32 = 20;
const SEND_SURBS: u32 = 3;
/// Messages queued between streams and the nym client input
const OUTBOUND_QUEUE: usize = 64;

/// Exit identity shared by every clone; each [`Self::open`] = one stream, fresh exit
#[derive(Clone)]
pub(super) struct ExitClient(Arc<Inner>);

/// `Exit`: before the remote's first byte only once a stream can walk on no further (writes past
/// its replay buffer, exits closing in a row); after it, any [`ExitFailure`]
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

/// Why one exit was given up
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ExitFailure {
    #[error("refused the connection: {0}")]
    Refused(String),
    #[error("closed the connection before any reply byte")]
    Closed,
    #[error("sent no reply within {0:?}")]
    Silent(Duration),
    #[error("left a gap in its replies for {0:?}")]
    Gap(Duration),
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
                last: ExitFailure::Closed,
                ..
            } => ErrorKind::ConnectionReset,
            ExitError::Exit {
                last: ExitFailure::Silent(_) | ExitFailure::Gap(_),
                ..
            } => ErrorKind::TimedOut,
            _ => ErrorKind::Other,
        };
        Self::new(kind, error)
    }
}

type Conns = Arc<Mutex<HashMap<ConnectionId, mpsc::UnboundedSender<Reply>>>>;
/// Self-pings in flight, by nonce
type Pings = Arc<Mutex<HashMap<u64, oneshot::Sender<()>>>>;

/// `round_trip`: the supervisor's current ping deadline (an exit silent past it = next exit)
struct Inner {
    address: Recipient,
    outbound: mpsc::Sender<InputMessage>,
    conns: Conns,
    pings: Pings,
    exits: Mutex<Exits>,
    round_trip: Mutex<Duration>,
    client: Mutex<Option<ClientTask>>,
}

/// Dropped (returned, or its wait abandoned) = the ping no longer awaited
struct AwaitedPing<'a> {
    pings: &'a Pings,
    nonce: u64,
}

impl Drop for AwaitedPing<'_> {
    fn drop(&mut self) {
        lock(self.pings).remove(&self.nonce);
    }
}

/// Owns the nym client: routes replies, stops (→ disconnect) on signal or when [`Inner`] drops
struct ClientTask {
    stop: oneshot::Sender<()>,
    task: JoinHandle<()>,
}

impl ExitClient {
    /// Reply router on `client` (connected), streams through `exits`
    pub(super) fn start(client: MixnetClient, exits: Exits) -> Self {
        let address = *client.nym_address();
        let (outbound, outbound_rx) = mpsc::channel(OUTBOUND_QUEUE);
        let (conns, pings) = (Conns::default(), Pings::default());
        let (stop, stopped) = oneshot::channel();
        let driving = drive(client, outbound_rx, conns.clone(), pings.clone(), stopped);
        let task = tokio::spawn(driving);
        let client = Some(ClientTask { stop, task });
        Self::from_parts(address, outbound, conns, pings, exits, client)
    }

    /// One message to our own address: out through the gateway, three mix hops, back in through
    /// the gateway. Resolves on its return (the caller's deadline bounds the wait)
    pub(super) async fn ping(&self) -> Result<(), ExitError> {
        let nonce = rand::random();
        let (returns, returned) = oneshot::channel();
        lock(&self.0.pings).insert(nonce, returns);
        let _awaited = AwaitedPing {
            pings: &self.0.pings,
            nonce,
        };
        let lane = TransmissionLane::General;
        let ping = InputMessage::new_regular(self.0.address, frame::ping(nonce), lane, None);
        let sent = self.0.outbound.send(ping).await;
        sent.map_err(|_| ExitError::Disconnected)?;
        returned.await.map_err(|_| ExitError::Disconnected)
    }

    /// Later streams walk `exits` (open streams keep the exit they have)
    pub(super) fn set_exits(&self, exits: Exits) {
        *lock(&self.0.exits) = exits;
    }

    /// No stream open
    pub(super) fn idle(&self) -> bool {
        lock(&self.0.conns).is_empty()
    }

    pub(super) fn set_round_trip(&self, deadline: Duration) {
        *lock(&self.0.round_trip) = deadline;
    }

    pub(super) fn round_trip(&self) -> Duration {
        self.0.round_trip()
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
        address: Recipient,
        outbound: mpsc::Sender<InputMessage>,
        conns: Conns,
        pings: Pings,
        exits: Exits,
        client: Option<ClientTask>,
    ) -> Self {
        Self(Arc::new(Inner {
            address,
            outbound,
            conns,
            pings,
            exits: Mutex::new(exits),
            round_trip: Mutex::new(MIXNET_PING_DEADLINE),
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
        let connect = Self::connect_message(exit, conn_id, &remote);
        if self.outbound.send(connect).await.is_err() {
            self.deregister(conn_id);
            return Err(ExitError::Disconnected);
        }
        Ok(stream::open(self, remote, exit, conn_id, replies))
    }

    fn round_trip(&self) -> Duration {
        *lock(&self.round_trip)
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

    fn connect_message(exit: Recipient, conn_id: ConnectionId, remote: &str) -> InputMessage {
        let payload = frame::connect(conn_id, remote).expect("remote_address bounds its length");
        Self::message(exit, conn_id, payload, CONNECT_SURBS)
    }

    /// Anonymous (exit never learns our address), on the stream's own lane
    fn message(
        exit: Recipient,
        conn_id: ConnectionId,
        payload: Vec<u8>,
        reply_surbs: u32,
    ) -> InputMessage {
        let lane = TransmissionLane::ConnectionId(conn_id);
        InputMessage::new_anonymous(exit, payload, reply_surbs, lane, None)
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

async fn drive(
    mut client: MixnetClient,
    mut outbound: mpsc::Receiver<InputMessage>,
    conns: Conns,
    pings: Pings,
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
                Some(message) => route(&conns, &pings, message),
                None => break,
            },
        }
    }
    forward.abort();
    lock(&conns).clear();
    lock(&pings).clear();
    client.disconnect().await;
}

/// Reconstructed message → its stream by `conn_id` (exit replies ride SURBs: `sender_tag` = None),
/// or the self-ping it returns
fn route(conns: &Conns, pings: &Pings, message: ReconstructedMessage) {
    if message.sender_tag.is_some() {
        tracing::debug!("dropped a repliable message (exits answer over SURBs only)");
        return;
    }
    if let Some(nonce) = frame::ping_nonce(&message.message) {
        if let Some(returns) = lock(pings).remove(&nonce) {
            let _ = returns.send(());
        }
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

//! One byte stream through one exit: app halves ([`ExitStream`]) + per-stream driver task
//!
//! - driver: seq-numbered `Send`s, reorders `NetworkData` (`OrderedMessageBuffer`), keepalive
//! - until the exit's first reply: writes kept for replay, refusal or silence (past the client's
//!   round trip) → next exit, replayed, for as long as the client lives (caller's deadline bounds it)
//!   (TLS ClientHello only under tonic: no 0-RTT early data, so a replay re-asks, never re-sends)

use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll, ready};
use std::time::Duration;

use nym_ordered_buffer::{OrderedMessageBuffer, OrderedMessageError};
use nym_sdk::mixnet::Recipient;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::mpsc;
use tokio::time::{Instant, MissedTickBehavior};
use tokio_util::sync::PollSender;

use super::frame::{self, ConnectionId, Reply};
use super::{ExitError, ExitFailure, Inner, SEND_SURBS};
use crate::time::MIXNET_KEEPALIVE_INTERVAL;

/// Largest payload per `Send` (socks5-client-core reads ≈ 4 sphinx plaintexts at a time)
const MAX_WRITE: usize = 8 * 1024;
const COMMAND_QUEUE: usize = 8;
/// Pre-reply bytes kept for replay; past it a failed exit fails the stream
const REPLAY_LIMIT: usize = 64 * 1024;

#[derive(Debug)]
enum Command {
    Data(Vec<u8>),
    Close,
}

/// `AsyncRead + AsyncWrite` byte stream through one exit
///
/// - shutdown → exit closes its socket's write half
/// - read errors carry [`ExitError`] (`io::Error::get_ref`)
#[derive(Debug)]
pub struct ExitStream {
    commands: PollSender<Command>,
    reads: mpsc::UnboundedReceiver<io::Result<Vec<u8>>>,
    pending: Vec<u8>,
    offset: usize,
}

pub(super) fn open(
    mixnet: Arc<Inner>,
    remote: String,
    exit: Recipient,
    conn_id: ConnectionId,
    replies: mpsc::UnboundedReceiver<Reply>,
) -> ExitStream {
    let (commands_tx, commands) = mpsc::channel(COMMAND_QUEUE);
    let (reads_tx, reads) = mpsc::unbounded_channel();
    let driver = Driver {
        mixnet,
        remote,
        exit,
        conn_id,
        seq: 0,
        replies,
        commands,
        reads: reads_tx,
        ordered: OrderedMessageBuffer::new(),
        remote_closed_at: None,
        replied: false,
        wrote_at: None,
        replied_at: None,
        replay: Some(Replay::default()),
        deadline: None,
        reply_within: Duration::ZERO,
        attempts: 1,
        local_closed: false,
    };
    tokio::spawn(driver.run());
    ExitStream {
        commands: PollSender::new(commands_tx),
        reads,
        pending: Vec::new(),
        offset: 0,
    }
}

fn closed() -> io::Error {
    io::Error::new(io::ErrorKind::BrokenPipe, "mixnet stream closed")
}

impl hyper_util::client::legacy::connect::Connection for ExitStream {
    fn connected(&self) -> hyper_util::client::legacy::connect::Connected {
        hyper_util::client::legacy::connect::Connected::new()
    }
}

impl AsyncRead for ExitStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        while this.offset == this.pending.len() {
            match ready!(this.reads.poll_recv(cx)) {
                Some(Ok(bytes)) => {
                    this.pending = bytes;
                    this.offset = 0;
                }
                Some(Err(error)) => return Poll::Ready(Err(error)),
                None => return Poll::Ready(Ok(())),
            }
        }
        let n = buf.remaining().min(this.pending.len() - this.offset);
        buf.put_slice(&this.pending[this.offset..this.offset + n]);
        this.offset += n;
        Poll::Ready(Ok(()))
    }
}

impl AsyncWrite for ExitStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        if buf.is_empty() {
            return Poll::Ready(Ok(0));
        }
        ready!(this.commands.poll_reserve(cx)).map_err(|_| closed())?;
        let n = buf.len().min(MAX_WRITE);
        this.commands
            .send_item(Command::Data(buf[..n].to_vec()))
            .map_err(|_| closed())?;
        Poll::Ready(Ok(n))
    }

    /// Handed to the driver = flushed (mixnet delivery has no local buffer to drain)
    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if this.commands.is_closed() {
            return Poll::Ready(Ok(()));
        }
        if ready!(this.commands.poll_reserve(cx)).is_ok() {
            let _ = this.commands.send_item(Command::Close);
        }
        this.commands.close();
        Poll::Ready(Ok(()))
    }
}

#[derive(Debug, Default)]
struct Replay {
    chunks: Vec<Vec<u8>>,
    len: usize,
}

/// Terminal driver states
enum Ended {
    /// Remote closed, everything up to its close delivered
    Eof,
    /// App dropped its half
    Abandoned,
    Failed(io::Error),
}

struct Driver {
    mixnet: Arc<Inner>,
    remote: String,
    exit: Recipient,
    conn_id: ConnectionId,
    seq: u64,
    replies: mpsc::UnboundedReceiver<Reply>,
    commands: mpsc::Receiver<Command>,
    reads: mpsc::UnboundedSender<io::Result<Vec<u8>>>,
    ordered: OrderedMessageBuffer,
    remote_closed_at: Option<u64>,
    replied: bool,
    wrote_at: Option<Instant>,
    replied_at: Option<Instant>,
    /// `None` once over [`REPLAY_LIMIT`] (failover off) or after the first reply
    replay: Option<Replay>,
    deadline: Option<Instant>,
    reply_within: Duration,
    attempts: u32,
    local_closed: bool,
}

impl Driver {
    async fn run(mut self) {
        let mut keepalive = tokio::time::interval_at(
            Instant::now() + MIXNET_KEEPALIVE_INTERVAL,
            MIXNET_KEEPALIVE_INTERVAL,
        );
        keepalive.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let ended = loop {
            let deadline = self.deadline;
            let step = tokio::select! {
                reply = self.replies.recv() => self.on_reply(reply).await,
                command = self.commands.recv(), if !self.local_closed => self.on_command(command).await,
                () = tokio::time::sleep_until(deadline.unwrap_or_else(Instant::now)), if deadline.is_some() => {
                    self.failover(ExitFailure::Silent(self.reply_within)).await
                }
                _ = keepalive.tick(), if !self.local_closed => self.keepalive().await,
                () = self.reads.closed() => Err(Ended::Abandoned),
            };
            if let Err(ended) = step {
                break ended;
            }
        };
        match ended {
            Ended::Failed(error) => {
                tracing::debug!(%error, attempts = self.attempts, replied = self.replied, "mixnet stream failed");
                let _ = self.reads.send(Err(error));
            }
            Ended::Eof if !self.local_closed => {
                tracing::debug!(replied = self.replied, "mixnet stream closed by the exit");
            }
            Ended::Abandoned if !self.local_closed => {
                let _ = self.send(&[], true).await;
            }
            Ended::Abandoned | Ended::Eof => {}
        }
        self.mixnet.deregister(self.conn_id);
    }

    async fn on_reply(&mut self, reply: Option<Reply>) -> Result<(), Ended> {
        match reply {
            None => Err(Ended::Failed(ExitError::Disconnected.into())),
            Some(Reply::Refused(message)) if !self.replied => {
                self.failover(ExitFailure::Refused(message)).await
            }
            Some(Reply::Refused(message)) => {
                Err(Ended::Failed(self.failed(ExitFailure::Refused(message))))
            }
            Some(Reply::Data { seq, closed, data }) => {
                self.replied = true;
                self.replied_at = Some(Instant::now());
                self.replay = None;
                self.deadline = None;
                if closed {
                    self.remote_closed_at = Some(seq);
                }
                match self.ordered.write(seq, data) {
                    Ok(()) => {}
                    Err(
                        duplicate @ (OrderedMessageError::MessageAlreadyReconstructed { .. }
                        | OrderedMessageError::AttemptedToOverwriteSequence { .. }),
                    ) => tracing::debug!(%duplicate, "duplicate reply dropped"),
                    Err(error) => {
                        return Err(Ended::Failed(io::Error::new(
                            io::ErrorKind::InvalidData,
                            error,
                        )));
                    }
                }
                while let Some(chunk) = self.ordered.read() {
                    if !chunk.data.is_empty() && self.reads.send(Ok(chunk.data)).is_err() {
                        return Err(Ended::Abandoned);
                    }
                    if self
                        .remote_closed_at
                        .is_some_and(|closed_at| chunk.last_sequence >= closed_at)
                    {
                        return Err(Ended::Eof);
                    }
                }
                Ok(())
            }
        }
    }

    async fn on_command(&mut self, command: Option<Command>) -> Result<(), Ended> {
        match command {
            Some(Command::Data(bytes)) => {
                if !self.replied {
                    self.keep_for_replay(&bytes);
                    if self.deadline.is_none() {
                        self.await_first_reply();
                    }
                }
                self.wrote_at = Some(Instant::now());
                self.send(&bytes, false).await
            }
            Some(Command::Close) => {
                self.local_closed = true;
                self.send(&[], true).await
            }
            None => Err(Ended::Abandoned),
        }
    }

    fn keep_for_replay(&mut self, bytes: &[u8]) {
        if let Some(replay) = &mut self.replay {
            replay.len += bytes.len();
            if replay.len > REPLAY_LIMIT {
                self.replay = None;
            } else {
                replay.chunks.push(bytes.to_vec());
            }
        }
    }

    /// Next exit unless it replies within the client's current round trip
    fn await_first_reply(&mut self) {
        self.reply_within = self.mixnet.round_trip();
        self.deadline = Some(Instant::now() + self.reply_within);
    }

    fn failed(&self, last: ExitFailure) -> std::io::Error {
        let attempts = self.attempts;
        ExitError::Exit { attempts, last }.into()
    }

    /// Current exit gave up before replying → next exit, Connect, replay, (close)
    async fn failover(&mut self, cause: ExitFailure) -> Result<(), Ended> {
        let Some(replay) = self.replay.take() else {
            return Err(Ended::Failed(self.failed(cause)));
        };
        if matches!(cause, ExitFailure::Silent(_)) {
            // slow, not dead: frees its socket
            let _ = self.send(&[], true).await;
        }
        self.mixnet.deregister(self.conn_id);
        tracing::debug!(%cause, attempt = self.attempts, "mixnet stream moves to the next exit");
        self.attempts += 1;
        self.exit = self.mixnet.next_exit();
        (self.conn_id, self.replies) = self.mixnet.register();
        self.seq = 0;
        self.deadline = None;
        self.mixnet
            .connect(self.exit, self.conn_id, &self.remote)
            .await
            .map_err(|error| Ended::Failed(error.into()))?;
        for chunk in &replay.chunks {
            self.send(chunk, false).await?;
        }
        if !replay.chunks.is_empty() {
            self.await_first_reply();
        }
        self.replay = Some(replay);
        if self.local_closed {
            self.send(&[], true).await?;
        }
        Ok(())
    }

    /// Empty `Send`; a write no reply has followed is logged (silent exit ≠ idle stream)
    async fn keepalive(&mut self) -> Result<(), Ended> {
        if let Some(wrote) = self.wrote_at
            && self.replied_at.is_none_or(|replied| replied < wrote)
        {
            let unanswered_for = wrote.elapsed();
            tracing::debug!(
                ?unanswered_for,
                sent = self.seq,
                "mixnet stream write unanswered"
            );
        }
        self.send(&[], false).await
    }

    async fn send(&mut self, data: &[u8], closed: bool) -> Result<(), Ended> {
        let seq = self.seq;
        self.seq += 1;
        let payload = frame::send(self.conn_id, seq, closed, data);
        self.mixnet
            .send(self.exit, self.conn_id, payload, SEND_SURBS)
            .await
            .map_err(|error| Ended::Failed(error.into()))
    }
}

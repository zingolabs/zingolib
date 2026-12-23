//! One byte stream through one exit: app halves ([`ExitStream`]) + per-stream driver task
//!
//! - driver: seq-numbered `Send`s, reorders `NetworkData` (`OrderedMessageBuffer`), keepalive
//! - until the remote's first byte: writes kept for replay; exit refused, closed or silent (past the
//!   client's round trip) → next exit, replayed (caller's deadline bounds the walk)
//!   (TLS ClientHello only under tonic: no 0-RTT early data, so a replay re-asks, never re-sends)
//! - after it: a reply gap or a silent exit fails the stream ([`ExitFailure`])
//! - driver never awaits outside its `select!` (frames wait in `outbox` for a client input slot)

use std::collections::VecDeque;
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll, ready};
use std::time::Duration;

use nym_ordered_buffer::{OrderedMessageBuffer, OrderedMessageError};
use nym_sdk::mixnet::{InputMessage, Recipient};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::mpsc;
use tokio::time::{Instant, MissedTickBehavior};
use tokio_util::sync::PollSender;

use super::frame::{self, ConnectionId, Reply};
use super::{ExitError, ExitFailure, Inner, SEND_SURBS};
use crate::time::{MIXNET_EXIT_SILENCE, MIXNET_KEEPALIVE_INTERVAL, MIXNET_REPLY_GAP};

/// Largest payload per `Send` (socks5-client-core reads ≈ 4 sphinx plaintexts at a time)
const MAX_WRITE: usize = 8 * 1024;
const COMMAND_QUEUE: usize = 8;
/// Pre-reply bytes kept for replay; past it a failed exit fails the stream
const REPLAY_LIMIT: usize = 64 * 1024;
/// Exits in a row that may close before the remote's first byte (more = the remote's doing)
const CLOSED_EXITS: u32 = 3;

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

/// `Connect` already handed to the nym client by the caller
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
        outbox: VecDeque::new(),
        ordered: OrderedMessageBuffer::new(),
        next_reply: 0,
        last_reply: None,
        remote_closed_at: None,
        replied: false,
        replay: Some(Replay::default()),
        reply_by: None,
        reply_within: Duration::ZERO,
        gap_since: None,
        heard_at: Instant::now(),
        attempts: 1,
        closed_exits: 0,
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

/// Which wait ran out
#[derive(Clone, Copy)]
enum Overdue {
    FirstReply,
    Gap,
    Exit,
}

/// - `replied`: the remote's first byte delivered, in order (exit frames before it prove nothing)
/// - `replay`: `None` once over [`REPLAY_LIMIT`] (failover off) or after the first reply
/// - `reply_by`: set once the first write (or its replay) has left `outbox`
/// - `gap_since`: replies held behind a missing seq since then
struct Driver {
    mixnet: Arc<Inner>,
    remote: String,
    exit: Recipient,
    conn_id: ConnectionId,
    seq: u64,
    replies: mpsc::UnboundedReceiver<Reply>,
    commands: mpsc::Receiver<Command>,
    reads: mpsc::UnboundedSender<io::Result<Vec<u8>>>,
    outbox: VecDeque<InputMessage>,
    ordered: OrderedMessageBuffer,
    next_reply: u64,
    last_reply: Option<u64>,
    remote_closed_at: Option<u64>,
    replied: bool,
    replay: Option<Replay>,
    reply_by: Option<Instant>,
    reply_within: Duration,
    gap_since: Option<Instant>,
    heard_at: Instant,
    attempts: u32,
    closed_exits: u32,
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
            let overdue = self.overdue();
            let sent_all = self.outbox.is_empty();
            let step = tokio::select! {
                reply = self.replies.recv() => self.on_reply(reply),
                slot = self.mixnet.outbound.clone().reserve_owned(), if !sent_all => match slot {
                    Ok(slot) => {
                        slot.send(self.outbox.pop_front().expect("non-empty outbox"));
                        self.on_sent();
                        Ok(())
                    }
                    Err(_) => Err(Ended::Failed(ExitError::Disconnected.into())),
                },
                command = self.commands.recv(), if sent_all && !self.local_closed => self.on_command(command),
                () = tokio::time::sleep_until(overdue.map_or_else(Instant::now, |(at, _)| at)), if overdue.is_some() => {
                    self.on_overdue(overdue.expect("armed").1)
                }
                _ = keepalive.tick(), if sent_all && !self.local_closed => {
                    self.send(&[], false);
                    Ok(())
                }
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
                // best effort (exit drops a stream silent for 5 min)
                let close = self.frame(&[], true);
                let _ = self.mixnet.outbound.try_send(close);
            }
            Ended::Abandoned | Ended::Eof => {}
        }
        self.mixnet.deregister(self.conn_id);
    }

    /// Earliest running wait
    fn overdue(&self) -> Option<(Instant, Overdue)> {
        if !self.replied {
            return self.reply_by.map(|at| (at, Overdue::FirstReply));
        }
        let exit = (self.heard_at + MIXNET_EXIT_SILENCE, Overdue::Exit);
        let gap = self
            .gap_since
            .map(|since| (since + MIXNET_REPLY_GAP, Overdue::Gap));
        Some(gap.filter(|(at, _)| *at < exit.0).unwrap_or(exit))
    }

    fn on_overdue(&mut self, overdue: Overdue) -> Result<(), Ended> {
        match overdue {
            Overdue::FirstReply => self.failover(ExitFailure::Silent(self.reply_within)),
            Overdue::Gap => Err(Ended::Failed(
                self.failed(ExitFailure::Gap(MIXNET_REPLY_GAP)),
            )),
            Overdue::Exit => Err(Ended::Failed(
                self.failed(ExitFailure::Silent(MIXNET_EXIT_SILENCE)),
            )),
        }
    }

    /// First write (or its replay) handed over → the exit's reply wait starts
    fn on_sent(&mut self) {
        let wrote = self
            .replay
            .as_ref()
            .is_none_or(|replay| !replay.chunks.is_empty());
        if self.outbox.is_empty() && !self.replied && self.reply_by.is_none() && wrote {
            self.reply_within = self.mixnet.round_trip();
            self.reply_by = Some(Instant::now() + self.reply_within);
        }
    }

    fn on_reply(&mut self, reply: Option<Reply>) -> Result<(), Ended> {
        match reply {
            None => Err(Ended::Failed(ExitError::Disconnected.into())),
            Some(Reply::Refused(message)) if !self.replied => {
                self.failover(ExitFailure::Refused(message))
            }
            Some(Reply::Refused(message)) => {
                Err(Ended::Failed(self.failed(ExitFailure::Refused(message))))
            }
            Some(Reply::Data { seq, closed, data }) => {
                self.heard_at = Instant::now();
                if closed {
                    self.remote_closed_at = Some(seq);
                }
                match self.ordered.write(seq, data) {
                    Ok(()) => self.last_reply = self.last_reply.max(Some(seq)),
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
                    self.next_reply = chunk.last_sequence + 1;
                    self.gap_since = None;
                    if !chunk.data.is_empty() {
                        self.replied = true;
                        self.replay = None;
                        if self.reads.send(Ok(chunk.data)).is_err() {
                            return Err(Ended::Abandoned);
                        }
                    }
                    if self
                        .remote_closed_at
                        .is_some_and(|closed_at| chunk.last_sequence >= closed_at)
                    {
                        return self.on_remote_close();
                    }
                }
                let held = self.last_reply.is_some_and(|last| last >= self.next_reply);
                if held && self.gap_since.is_none() {
                    self.gap_since = Some(Instant::now());
                }
                Ok(())
            }
        }
    }

    /// Before the remote's first byte, with a write to replay: the exit's failure (connect failures
    /// arrive as a close), up to [`CLOSED_EXITS`] in a row
    fn on_remote_close(&mut self) -> Result<(), Ended> {
        let wrote = self
            .replay
            .as_ref()
            .is_some_and(|replay| !replay.chunks.is_empty());
        if self.replied || !wrote {
            return Err(Ended::Eof);
        }
        self.closed_exits += 1;
        if self.closed_exits == CLOSED_EXITS {
            return Err(Ended::Failed(self.failed(ExitFailure::Closed)));
        }
        self.failover(ExitFailure::Closed)
    }

    fn on_command(&mut self, command: Option<Command>) -> Result<(), Ended> {
        match command {
            Some(Command::Data(bytes)) => {
                if !self.replied {
                    self.keep_for_replay(&bytes);
                }
                self.send(&bytes, false);
                Ok(())
            }
            Some(Command::Close) => {
                self.local_closed = true;
                self.send(&[], true);
                Ok(())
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

    fn failed(&self, last: ExitFailure) -> std::io::Error {
        let attempts = self.attempts;
        ExitError::Exit { attempts, last }.into()
    }

    /// Current exit gave up before the remote's first byte → next exit, Connect, replay, (close)
    fn failover(&mut self, cause: ExitFailure) -> Result<(), Ended> {
        let Some(replay) = self.replay.take() else {
            return Err(Ended::Failed(self.failed(cause)));
        };
        self.outbox.clear();
        if matches!(cause, ExitFailure::Silent(_)) {
            // slow, not dead: frees its socket
            self.send(&[], true);
        }
        self.mixnet.deregister(self.conn_id);
        tracing::debug!(%cause, attempt = self.attempts, "mixnet stream moves to the next exit");
        if !matches!(cause, ExitFailure::Closed) {
            self.closed_exits = 0;
        }
        self.attempts += 1;
        self.exit = self.mixnet.next_exit();
        (self.conn_id, self.replies) = self.mixnet.register();
        self.seq = 0;
        self.ordered = OrderedMessageBuffer::new();
        (self.next_reply, self.last_reply) = (0, None);
        (self.remote_closed_at, self.gap_since, self.reply_by) = (None, None, None);
        let connect = Inner::connect_message(self.exit, self.conn_id, &self.remote);
        self.outbox.push_back(connect);
        for chunk in &replay.chunks {
            self.send(chunk, false);
        }
        self.replay = Some(replay);
        if self.local_closed {
            self.send(&[], true);
        }
        Ok(())
    }

    fn send(&mut self, data: &[u8], closed: bool) {
        let frame = self.frame(data, closed);
        self.outbox.push_back(frame);
    }

    fn frame(&mut self, data: &[u8], closed: bool) -> InputMessage {
        let seq = self.seq;
        self.seq += 1;
        let payload = frame::send(self.conn_id, seq, closed, data);
        Inner::message(self.exit, self.conn_id, payload, SEND_SURBS)
    }
}

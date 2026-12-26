//! One byte stream through one exit: app halves ([`ExitStream`]) + per-stream driver task
//!
//! - driver: seq-numbered `Send`s, reorders `NetworkData` (`OrderedMessageBuffer`), keepalive
//! - one exit per stream, never another: a failed exit fails the stream ([`ExitFailure`]), its
//!   caller dials again (→ the next exit)
//! - until the remote's first byte: exit refused, or silent past the client's round trip
//! - after it: a reply gap or a silent exit
//! - exit's close = EOF (a connect that failed at the exit arrives as one)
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
    exit: Recipient,
    conn_id: ConnectionId,
    replies: mpsc::UnboundedReceiver<Reply>,
) -> ExitStream {
    let (commands_tx, commands) = mpsc::channel(COMMAND_QUEUE);
    let (reads_tx, reads) = mpsc::unbounded_channel();
    let driver = Driver {
        mixnet,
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
        wrote: false,
        replied: false,
        reply_by: None,
        reply_within: Duration::ZERO,
        gap_since: None,
        heard_at: Instant::now(),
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
/// - `reply_by`: set once the first write has left `outbox`
/// - `gap_since`: replies held behind a missing seq since then
struct Driver {
    mixnet: Arc<Inner>,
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
    wrote: bool,
    replied: bool,
    reply_by: Option<Instant>,
    reply_within: Duration,
    gap_since: Option<Instant>,
    heard_at: Instant,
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
        let exit_closed = matches!(ended, Ended::Eof);
        match ended {
            Ended::Failed(error) => {
                tracing::debug!(%error, replied = self.replied, "mixnet stream failed");
                let _ = self.reads.send(Err(error));
            }
            Ended::Eof if !self.local_closed => {
                tracing::debug!(replied = self.replied, "mixnet stream closed by the exit");
            }
            Ended::Abandoned | Ended::Eof => {}
        }
        if !exit_closed && !self.local_closed {
            // frees the exit's socket; best effort (exit drops a stream silent for 5 min)
            let close = self.frame(&[], true);
            let _ = self.mixnet.outbound.try_send(close);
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
        let failure = match overdue {
            Overdue::FirstReply => ExitFailure::Silent(self.reply_within),
            Overdue::Gap => ExitFailure::Gap(MIXNET_REPLY_GAP),
            Overdue::Exit => ExitFailure::Silent(MIXNET_EXIT_SILENCE),
        };
        Err(Ended::Failed(ExitError::Exit(failure).into()))
    }

    /// First write handed over → the exit's reply wait starts
    fn on_sent(&mut self) {
        if self.outbox.is_empty() && !self.replied && self.reply_by.is_none() && self.wrote {
            self.reply_within = self.mixnet.round_trip();
            self.reply_by = Some(Instant::now() + self.reply_within);
        }
    }

    fn on_reply(&mut self, reply: Option<Reply>) -> Result<(), Ended> {
        match reply {
            None => Err(Ended::Failed(ExitError::Disconnected.into())),
            Some(Reply::Refused(message)) => Err(Ended::Failed(
                ExitError::Exit(ExitFailure::Refused(message)).into(),
            )),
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
                        if self.reads.send(Ok(chunk.data)).is_err() {
                            return Err(Ended::Abandoned);
                        }
                    }
                    if self
                        .remote_closed_at
                        .is_some_and(|closed_at| chunk.last_sequence >= closed_at)
                    {
                        return Err(Ended::Eof);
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

    fn on_command(&mut self, command: Option<Command>) -> Result<(), Ended> {
        match command {
            Some(Command::Data(bytes)) => {
                self.wrote = true;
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

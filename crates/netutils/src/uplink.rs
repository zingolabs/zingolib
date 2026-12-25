//! Network status: the device's path ([`PathStatus`], the OS's word, shared by every channel) and
//! each server ([`ServerStatus`], one per observed channel)
//!
//! - [`UplinkStatus::of`]: the two as the one label a user reads (path judged first)

use std::collections::VecDeque;
use std::fmt;
use std::time::Duration;

mod access;
mod channel;
mod headers;
mod record;
mod trust;
pub mod watch;

pub(crate) use access::ExitChannel;
pub use access::{
    HttpError, HttpLimits, HttpResponse, NetworkAccess, NetworkStatus, NymClient, NymConfig,
    NymStatus, RequestTiming, Route, SendRoute,
};
#[cfg(test)]
pub(crate) use access::{fetch, request};
pub use channel::{IndexerChannel, ObservedCall};
pub(crate) use channel::{LeastDeadline, Observed};
pub use headers::{HeaderRefusal, HeaderRefused};
pub use hyper::body::Bytes;
pub use record::ServerRecorder;
#[cfg(test)]
pub(crate) use trust::TrustedRoots;

/// Samples kept per recorder (older ones no longer describe the path or the server)
const WINDOW: usize = 8;

fn push_within_window<Event>(events: &mut VecDeque<Event>, event: Event) {
    if events.len() == WINDOW {
        events.pop_front();
    }
    events.push_back(event);
}

pub(crate) fn fmt_with_status<Status: fmt::Debug>(
    formatter: &mut fmt::Formatter<'_>,
    name: &str,
    status: &tokio::sync::watch::Receiver<Status>,
) -> fmt::Result {
    formatter
        .debug_tuple(name)
        .field(&*status.borrow())
        .finish()
}
/// Server contacts failed in a row = server gone
const OFFLINE_AFTER: usize = 3;

/// Median answer time (call sent → response headers) at or over `slow` = Slow, under `fast` = Fast
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    slow: Duration,
    fast: Duration,
}

impl Limits {
    pub const NAKEDNET: Self = Self {
        slow: Duration::from_millis(1000),
        fast: Duration::from_millis(300),
    };
}

/// OS view of the device's network (`watch::PathWatch`): `Up` = a routable interface, not a
/// promise of reachability (only a server's answer proves that)
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PathStatus {
    Unknown,
    Down,
    Up,
}

/// Every channel's view of the path: `changes` = OS reports of another network since start
/// (first report ≠ a change)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PathReport {
    pub(crate) status: PathStatus,
    pub(crate) changes: u64,
}

/// One server, from its own contacts; `answer` = median answer time of its recent calls
/// (`Overloaded` = the server's own word: `UNAVAILABLE` / `RESOURCE_EXHAUSTED`)
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ServerStatus {
    Unknown,
    Offline,
    Overloaded,
    Degraded,
    Answering { answer: Duration },
}

/// [`PathStatus`] + one [`ServerStatus`] as a single label
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum UplinkStatus {
    Connecting,
    Fast,
    Connected,
    Degraded,
    Slow,
    ServerOverloaded,
    ServerOffline,
    NoConnection,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Severity {
    Good,
    Warn,
    Bad,
}

impl UplinkStatus {
    /// Path verdict first (no network never blames the server), then the server's
    pub fn of(path: PathStatus, server: ServerStatus, limits: Limits) -> Self {
        match (path, server) {
            (PathStatus::Down, _) => Self::NoConnection,
            (_, ServerStatus::Unknown) => Self::Connecting,
            (_, ServerStatus::Offline) => Self::ServerOffline,
            (_, ServerStatus::Overloaded) => Self::ServerOverloaded,
            (_, ServerStatus::Degraded) => Self::Degraded,
            (_, ServerStatus::Answering { answer }) if answer >= limits.slow => Self::Slow,
            (_, ServerStatus::Answering { answer }) if answer < limits.fast => Self::Fast,
            (_, ServerStatus::Answering { .. }) => Self::Connected,
        }
    }

    pub fn severity(self) -> Severity {
        match self {
            Self::Fast | Self::Connected => Severity::Good,
            Self::Connecting | Self::Degraded | Self::Slow => Severity::Warn,
            Self::ServerOverloaded | Self::ServerOffline | Self::NoConnection => Severity::Bad,
        }
    }
}

impl fmt::Display for UplinkStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Connecting => "Connecting",
            Self::Fast => "Fast ⚡",
            Self::Connected => "Connected",
            Self::Degraded => "Degraded",
            Self::Slow => "Slow",
            Self::ServerOverloaded => "Server Overloaded",
            Self::ServerOffline => "Server Offline",
            Self::NoConnection => "No Connection",
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dial {
    Connected,
    Failed,
}

/// One call on an established connection
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Call {
    Answered {
        took: Duration,
    },
    /// `UNAVAILABLE`, `RESOURCE_EXHAUSTED`
    Overloaded,
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ServerEvent {
    Dial(Dial),
    Call(Call),
}

impl ServerEvent {
    fn failed(self) -> bool {
        matches!(self, Self::Dial(Dial::Failed) | Self::Call(Call::Failed))
    }
}

/// Rolling contacts with one server
#[derive(Debug, Clone, Default)]
pub struct ServerObservations {
    events: VecDeque<ServerEvent>,
}

fn median(samples: impl Iterator<Item = Duration>) -> Option<Duration> {
    let mut sorted: Vec<Duration> = samples.collect();
    sorted.sort();
    sorted.get(sorted.len() / 2).copied()
}

impl ServerObservations {
    pub fn dial(&mut self, outcome: Dial) {
        push_within_window(&mut self.events, ServerEvent::Dial(outcome));
    }

    pub fn call(&mut self, call: Call) {
        push_within_window(&mut self.events, ServerEvent::Call(call));
    }

    pub fn status(&self) -> ServerStatus {
        let recent: Vec<ServerEvent> = self
            .events
            .iter()
            .rev()
            .take(OFFLINE_AFTER)
            .copied()
            .collect();
        if recent.is_empty() {
            return ServerStatus::Unknown;
        }
        if recent.len() == OFFLINE_AFTER && recent.iter().all(|event| event.failed()) {
            return ServerStatus::Offline;
        }
        if recent.contains(&ServerEvent::Call(Call::Overloaded)) {
            return ServerStatus::Overloaded;
        }
        let answer = median(self.events.iter().filter_map(|event| match event {
            ServerEvent::Call(Call::Answered { took }) => Some(*took),
            _ => None,
        }));
        match (answer, recent.iter().any(|event| event.failed())) {
            (Some(answer), false) => ServerStatus::Answering { answer },
            // dialled, nothing answered yet
            (None, false) => ServerStatus::Unknown,
            (_, true) => ServerStatus::Degraded,
        }
    }
}

#[cfg(test)]
mod tests;

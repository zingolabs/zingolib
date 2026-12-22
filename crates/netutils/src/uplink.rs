//! Network status, attributed: the device's path ([`PathStatus`], shared by every channel) and
//! each server ([`ServerStatus`], one per observed channel)
//!
//! - channel's failed contact = ambiguous alone: charged to its server only once a reference dial
//!   proves the path ([`PathRecorder::verify`]), else to the path
//! - [`UplinkStatus::of`]: the two as the one label a user reads (path judged first)

use std::collections::VecDeque;
use std::fmt;
use std::time::Duration;

mod access;
mod channel;
mod diagnostics;
mod record;
pub mod watch;

pub use access::{
    HttpGetError, HttpResponse, NetworkAccess, NetworkStatus, NymClient, NymConfig, NymStatus,
    Route, SendRoute,
};
pub(crate) use channel::Observed;
pub use channel::{IndexerChannel, ObservedCall};
pub use record::{PathRecorder, ServerRecorder};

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
/// Server contacts failed in a row, path proven each time = server gone
const OFFLINE_AFTER: usize = 3;
/// Share of failed reference dials that makes a path lossy
const LOSSY_DIALS: (usize, usize) = (1, 4);

/// - `slow_rtt`: path round trip (transport dial time)
/// - `slow_think`: server time per answer (first byte − path round trip) = overloaded
/// - `fast_answer`: path round trip + server time under which an answering server is fast
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    slow_rtt: Duration,
    slow_think: Duration,
    fast_answer: Duration,
}

impl Limits {
    pub const NAKEDNET: Self = Self {
        slow_rtt: Duration::from_millis(400),
        slow_think: Duration::from_millis(1500),
        fast_answer: Duration::from_millis(300),
    };
}

/// The device's network, whatever it talks to
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PathStatus {
    Unknown,
    Down,
    Lossy,
    Slow,
    Good { rtt: Option<Duration> },
}

/// One server, from contacts made while the path was proven
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ServerStatus {
    Unknown,
    Offline,
    Overloaded,
    Degraded,
    Answering { think: Duration },
}

/// [`PathStatus`] + one [`ServerStatus`] as a single label
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum UplinkStatus {
    Connecting,
    Fast,
    Connected,
    Degraded,
    Slow,
    Intermittent,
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
    /// Path verdict first (a bad local link never blames the server), then the server's
    pub fn of(path: PathStatus, server: ServerStatus, limits: Limits) -> Self {
        match (path, server) {
            (PathStatus::Down, _) => Self::NoConnection,
            (PathStatus::Lossy, _) => Self::Intermittent,
            (PathStatus::Slow, _) => Self::Slow,
            (_, ServerStatus::Unknown) => Self::Connecting,
            (_, ServerStatus::Offline) => Self::ServerOffline,
            (_, ServerStatus::Overloaded) => Self::ServerOverloaded,
            (_, ServerStatus::Degraded) => Self::Degraded,
            (PathStatus::Good { rtt: Some(rtt) }, ServerStatus::Answering { think })
                if rtt + think < limits.fast_answer =>
            {
                Self::Fast
            }
            (_, ServerStatus::Answering { .. }) => Self::Connected,
        }
    }

    pub fn severity(self) -> Severity {
        match self {
            Self::Fast | Self::Connected => Severity::Good,
            Self::Connecting | Self::Degraded | Self::Slow | Self::Intermittent => Severity::Warn,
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
            Self::Intermittent => "Intermittent",
            Self::ServerOverloaded => "Server Overloaded",
            Self::ServerOffline => "Server Offline",
            Self::NoConnection => "No Connection",
        })
    }
}

/// OS view of the device's network path (`watch::PathWatch`)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathChange {
    Unavailable,
    Available,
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
        think: Duration,
    },
    /// `UNAVAILABLE`, `RESOURCE_EXHAUSTED`
    Overloaded,
    Failed,
}

/// - `Proven`: anything came back from any server
/// - `Reference`: dial to a host independent of every server (another operator)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PathEvent {
    Proven,
    Reference(Dial),
}

/// Rolling samples of the device's path
#[derive(Debug, Clone)]
pub struct PathObservations {
    limits: Limits,
    os: Option<PathChange>,
    rtt: Option<Duration>,
    events: VecDeque<PathEvent>,
}

impl PathObservations {
    pub fn new(limits: Limits) -> Self {
        Self {
            limits,
            os: None,
            rtt: None,
            events: VecDeque::with_capacity(WINDOW),
        }
    }

    pub fn path_changed(&mut self, change: PathChange) {
        // other network = other path: earlier samples describe the old one (first report: same one)
        if self.os.replace(change).is_some() {
            self.rtt = None;
            self.events.clear();
        }
    }

    /// Path round trip: time to dial a transport (TCP connect)
    pub fn rtt(&mut self, rtt: Duration) {
        self.rtt = Some(rtt);
    }

    pub fn proven(&mut self) {
        push_within_window(&mut self.events, PathEvent::Proven);
    }

    pub fn reference(&mut self, outcome: Dial) {
        push_within_window(&mut self.events, PathEvent::Reference(outcome));
    }

    pub fn status(&self) -> PathStatus {
        let answered = |event: &PathEvent| *event != PathEvent::Reference(Dial::Failed);
        // traffic since the OS report outranks it (interface list ≠ reachability)
        if self.os == Some(PathChange::Unavailable) && !self.events.iter().any(answered) {
            return PathStatus::Down;
        }
        // reference dialled only after a server went silent: both unanswered, nothing since
        if self.events.back() == Some(&PathEvent::Reference(Dial::Failed)) {
            return PathStatus::Down;
        }
        let reference_dials = self.events.iter().filter_map(|event| match event {
            PathEvent::Reference(outcome) => Some(*outcome),
            PathEvent::Proven => None,
        });
        let (dials, failed) = reference_dials.fold((0, 0), |(dials, failed), outcome| {
            (dials + 1, failed + usize::from(outcome == Dial::Failed))
        });
        let (numerator, denominator) = LOSSY_DIALS;
        if dials > 0 && failed * denominator >= dials * numerator {
            return PathStatus::Lossy;
        }
        match self.rtt {
            Some(rtt) if rtt >= self.limits.slow_rtt => PathStatus::Slow,
            None if self.events.is_empty() => PathStatus::Unknown,
            rtt => PathStatus::Good { rtt },
        }
    }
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

/// Rolling contacts with one server; a failure belongs here only if the path was proven around it
#[derive(Debug, Clone)]
pub struct ServerObservations {
    limits: Limits,
    events: VecDeque<ServerEvent>,
}

impl ServerObservations {
    pub fn new(limits: Limits) -> Self {
        Self {
            limits,
            events: VecDeque::with_capacity(WINDOW),
        }
    }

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
        let mut thinks: Vec<Duration> = self
            .events
            .iter()
            .filter_map(|event| match event {
                ServerEvent::Call(Call::Answered { think }) => Some(*think),
                _ => None,
            })
            .collect();
        thinks.sort();
        let think = thinks.get(thinks.len() / 2).copied();
        let refused = recent.contains(&ServerEvent::Call(Call::Overloaded));
        if refused || think.is_some_and(|think| think >= self.limits.slow_think) {
            return ServerStatus::Overloaded;
        }
        match (think, recent.iter().any(|event| event.failed())) {
            (Some(think), false) => ServerStatus::Answering { think },
            // dialled, nothing answered yet
            (None, false) => ServerStatus::Unknown,
            (_, true) => ServerStatus::Degraded,
        }
    }
}

#[cfg(test)]
mod tests;

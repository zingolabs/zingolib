//! Uplink: the wallet's link to its servers, and one derived status for it
//!
//! - samples in (OS path events, dial timing, call outcomes) → `Path` + `Server` → [`UplinkStatus`]
//! - path judged first (a bad local link never blames the server)
//! - failed server contact = ambiguous alone: [`Recorder::server_failed`] → a [`Target::Reference`] dial

use std::collections::VecDeque;
use std::fmt;
use std::time::Duration;

mod channel;
mod diagnostics;
mod link;
mod record;
pub mod watch;

pub use channel::{IndexerChannel, ObservedCall};
pub use link::{
    HttpResponse, NymConfig, NymStatus, SendRoute, Transmitter, Uplink, UplinkConfig, UplinkError,
};
pub use record::Recorder;

/// Samples kept (older ones no longer describe the link)
const WINDOW: usize = 8;
/// Server contacts failed in a row, path proven meanwhile = server gone
const OFFLINE_AFTER: usize = 3;
/// Share of failed reference dials that makes a path lossy
const LOSSY_DIALS: (usize, usize) = (1, 4);

/// - `slow_rtt`: path round trip (transport dial time)
/// - `slow_think`: server time per answer (first byte − path round trip) = overloaded
/// - `fast_answer`: path round trip + server time under which an answering uplink is fast
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    slow_rtt: Duration,
    slow_think: Duration,
    fast_answer: Duration,
}

impl Limits {
    pub const CLEARNET: Self = Self {
        slow_rtt: Duration::from_millis(400),
        slow_think: Duration::from_millis(1500),
        fast_answer: Duration::from_millis(300),
    };
}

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
pub enum Target {
    Server,
    /// Host independent of the server (another operator, the mixnet entry gateway)
    Reference,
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Event {
    Dial(Target, Dial),
    Call(Call),
}

impl Event {
    /// Anything coming back proves the local path
    fn proves_path(self) -> bool {
        !matches!(self, Self::Dial(_, Dial::Failed) | Self::Call(Call::Failed))
    }

    fn server_contact(self) -> bool {
        !matches!(self, Self::Dial(Target::Reference, _))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Path {
    Unknown,
    Down,
    Lossy,
    Slow,
    Good { rtt: Option<Duration> },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Server {
    Unknown,
    Offline,
    Overloaded,
    Degraded,
    Answering { think: Duration },
}

fn derive(path: Path, server: Server, limits: Limits) -> UplinkStatus {
    match (path, server) {
        (Path::Down, _) => UplinkStatus::NoConnection,
        (Path::Lossy, _) => UplinkStatus::Intermittent,
        (Path::Slow, _) => UplinkStatus::Slow,
        (_, Server::Unknown) => UplinkStatus::Connecting,
        (_, Server::Offline) => UplinkStatus::ServerOffline,
        (_, Server::Overloaded) => UplinkStatus::ServerOverloaded,
        (_, Server::Degraded) => UplinkStatus::Degraded,
        (Path::Good { rtt: Some(rtt) }, Server::Answering { think })
            if rtt + think < limits.fast_answer =>
        {
            UplinkStatus::Fast
        }
        (_, Server::Answering { .. }) => UplinkStatus::Connected,
    }
}

/// Rolling samples of one uplink
#[derive(Debug, Clone)]
pub struct Observations {
    limits: Limits,
    os: Option<PathChange>,
    rtt: Option<Duration>,
    events: VecDeque<Event>,
}

impl Observations {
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

    /// Path round trip: time to dial the transport (TCP connect, or a mixnet exit's open)
    pub fn rtt(&mut self, rtt: Duration) {
        self.rtt = Some(rtt);
    }

    pub fn dial(&mut self, to: Target, outcome: Dial) {
        self.push(Event::Dial(to, outcome));
    }

    pub fn call(&mut self, call: Call) {
        self.push(Event::Call(call));
    }

    fn push(&mut self, event: Event) {
        if self.events.len() == WINDOW {
            self.events.pop_front();
        }
        self.events.push_back(event);
    }

    pub fn status(&self) -> UplinkStatus {
        derive(self.path(), self.server(), self.limits)
    }

    fn path(&self) -> Path {
        // traffic since the OS report outranks it (interface list ≠ reachability)
        let proven = self.events.iter().any(|event| event.proves_path());
        if self.os == Some(PathChange::Unavailable) && !proven {
            return Path::Down;
        }
        let unanswered = self
            .events
            .iter()
            .rev()
            .take_while(|event| !event.proves_path());
        let (reference_failed, server_failed) =
            unanswered.fold((false, false), |(reference, server), event| {
                match event.server_contact() {
                    true => (reference, true),
                    false => (true, server),
                }
            });
        if reference_failed && server_failed {
            return Path::Down;
        }
        let reference_dials = self.events.iter().filter_map(|event| match event {
            Event::Dial(Target::Reference, outcome) => Some(*outcome),
            _ => None,
        });
        let (dials, failed) = reference_dials.fold((0, 0), |(dials, failed), outcome| {
            (dials + 1, failed + usize::from(outcome == Dial::Failed))
        });
        let (numerator, denominator) = LOSSY_DIALS;
        if dials > 0 && failed * denominator >= dials * numerator {
            return Path::Lossy;
        }
        match self.rtt {
            Some(rtt) if rtt >= self.limits.slow_rtt => Path::Slow,
            None if self.events.is_empty() => Path::Unknown,
            rtt => Path::Good { rtt },
        }
    }

    fn server(&self) -> Server {
        let contacts = self
            .events
            .iter()
            .rev()
            .filter(|event| event.server_contact());
        let recent: Vec<Event> = contacts.clone().take(OFFLINE_AFTER).copied().collect();
        let failed = |event: &Event| !event.proves_path();
        if recent.is_empty() {
            return Server::Unknown;
        }
        if recent.len() == OFFLINE_AFTER && recent.iter().all(failed) {
            return Server::Offline;
        }
        let mut thinks: Vec<Duration> = contacts
            .filter_map(|event| match event {
                Event::Call(Call::Answered { think }) => Some(*think),
                _ => None,
            })
            .collect();
        thinks.sort();
        let think = thinks.get(thinks.len() / 2).copied();
        let refused = recent.contains(&Event::Call(Call::Overloaded));
        if refused || think.is_some_and(|think| think >= self.limits.slow_think) {
            return Server::Overloaded;
        }
        match (think, recent.iter().any(failed)) {
            (Some(think), false) => Server::Answering { think },
            // dialled, nothing answered yet
            (None, false) => Server::Unknown,
            (_, true) => Server::Degraded,
        }
    }
}

#[cfg(test)]
mod tests;

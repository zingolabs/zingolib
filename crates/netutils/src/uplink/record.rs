//! Sample sink shared by every sampler of one uplink: status republished on change
//!
//! - no timed hold on a status (`WINDOW` + `OFFLINE_AFTER` already damp single samples; held label = stale label)

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::{Notify, watch};
use tonic::Code;

use super::{Call, Dial, Limits, Observations, PathChange, Target, UplinkStatus};

#[derive(Debug, Clone)]
pub struct Recorder(Arc<Shared>);

#[derive(Debug)]
struct Shared {
    samples: Mutex<Samples>,
    status: watch::Sender<UplinkStatus>,
    server_failed: Notify,
}

/// `connected` / `dial_failed`: last server dial outcome (a call waiting on a lazy dial ≠ server time or a second failure)
#[derive(Debug)]
struct Samples {
    observations: Observations,
    connected: Option<Instant>,
    dial_failed: Option<Instant>,
}

impl Recorder {
    pub fn new(limits: Limits) -> Self {
        let observations = Observations::new(limits);
        Self(Arc::new(Shared {
            status: watch::Sender::new(observations.status()),
            samples: Mutex::new(Samples {
                observations,
                connected: None,
                dial_failed: None,
            }),
            server_failed: Notify::new(),
        }))
    }

    pub fn status(&self) -> watch::Receiver<UplinkStatus> {
        self.0.status.subscribe()
    }

    /// Resolves once per failed server contact (failures during one reference dial coalesce)
    pub async fn server_failed(&self) {
        self.0.server_failed.notified().await;
    }

    pub fn path_changed(&self, change: PathChange) {
        self.record(|samples| samples.observations.path_changed(change));
    }

    pub fn reference_dialled(&self, outcome: Dial) {
        self.record(|samples| samples.observations.dial(Target::Reference, outcome));
    }

    /// Path round trip: one transport dial's time
    pub fn transport_dialled(&self, took: Duration) {
        self.record(|samples| samples.observations.rtt(took));
    }

    pub fn server_dialled(&self, outcome: Dial) {
        let now = Instant::now();
        self.record(|samples| {
            match outcome {
                Dial::Connected => samples.connected = Some(now),
                Dial::Failed => samples.dial_failed = Some(now),
            }
            samples.observations.dial(Target::Server, outcome);
        });
        if outcome == Dial::Failed {
            self.0.server_failed.notify_one();
        }
    }

    /// `answer` = response headers of a call begun at `started`
    pub(crate) fn called<B, E>(&self, started: Instant, answer: &Result<http::Response<B>, E>) {
        let now = Instant::now();
        let overloaded = |response: &http::Response<B>| {
            let status = tonic::Status::from_header_map(response.headers());
            status.is_some_and(|status| {
                matches!(status.code(), Code::Unavailable | Code::ResourceExhausted)
            })
        };
        let mut failed = false;
        self.record(|samples| {
            let dial_failed = samples.dial_failed.is_some_and(|at| at >= started);
            let call = match answer {
                Err(_) if dial_failed => return,
                Err(_) => Call::Failed,
                Ok(response) if overloaded(response) => Call::Overloaded,
                Ok(_) => {
                    let sent = samples.connected.map_or(started, |at| at.max(started));
                    let took = now.saturating_duration_since(sent);
                    let rtt = samples.observations.rtt.unwrap_or_default();
                    Call::Answered {
                        think: took.saturating_sub(rtt),
                    }
                }
            };
            failed = call == Call::Failed;
            samples.observations.call(call);
        });
        if failed {
            self.0.server_failed.notify_one();
        }
    }

    fn record(&self, sample: impl FnOnce(&mut Samples)) {
        let mut samples = self
            .0
            .samples
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        sample(&mut samples);
        let status = samples.observations.status();
        self.0
            .status
            .send_if_modified(|published| std::mem::replace(published, status) != status);
    }
}

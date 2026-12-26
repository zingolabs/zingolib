//! [`ServerRecorder`]: one per observed channel, its server's status republished on change
//!
//! - no timed hold on a status (`WINDOW` + `OFFLINE_AFTER` already damp single samples; held label = stale label)

use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Instant;

use tokio::sync::watch;
use tonic::Code;

use super::{Call, Dial, ServerObservations, ServerStatus};

#[derive(Debug, Clone)]
pub struct ServerRecorder(Arc<ServerShared>);

#[derive(Debug)]
struct ServerShared {
    samples: Mutex<ServerSamples>,
    status: watch::Sender<ServerStatus>,
}

/// `connected` / `dial_failed`: last dial outcome (a call waiting on a lazy dial ≠ answer time or a
/// second failure)
#[derive(Debug)]
struct ServerSamples {
    observations: ServerObservations,
    connected: Option<Instant>,
    dial_failed: Option<Instant>,
}

impl Default for ServerRecorder {
    fn default() -> Self {
        let observations = ServerObservations::default();
        Self(Arc::new(ServerShared {
            status: watch::Sender::new(observations.status()),
            samples: Mutex::new(ServerSamples {
                observations,
                connected: None,
                dial_failed: None,
            }),
        }))
    }
}

impl ServerRecorder {
    pub fn status(&self) -> watch::Receiver<ServerStatus> {
        self.0.status.subscribe()
    }

    pub fn dialled(&self, outcome: Dial) {
        let now = Instant::now();
        self.record(|samples| {
            match outcome {
                Dial::Connected => samples.connected = Some(now),
                Dial::Failed => samples.dial_failed = Some(now),
            }
            samples.observations.dial(outcome);
        });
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
        self.record(|samples| match answer {
            // failed dial already recorded by `dialled`
            Err(_) if samples.dial_failed.is_some_and(|at| at >= started) => {}
            Err(_) => samples.observations.call(Call::Failed),
            Ok(response) => {
                let sent = samples.connected.map_or(started, |at| at.max(started));
                let took = now.saturating_duration_since(sent);
                samples.observations.call(match overloaded(response) {
                    true => Call::Overloaded,
                    false => Call::Answered { took },
                });
            }
        });
    }

    fn record(&self, sample: impl FnOnce(&mut ServerSamples)) {
        let mut samples = lock_samples(&self.0.samples);
        sample(&mut samples);
        let status = samples.observations.status();
        self.0
            .status
            .send_if_modified(|published| std::mem::replace(published, status) != status);
    }
}

fn lock_samples<Samples>(samples: &Mutex<Samples>) -> MutexGuard<'_, Samples> {
    samples
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

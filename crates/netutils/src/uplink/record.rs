//! Sample sinks, status republished on change: one [`PathRecorder`] per device, one
//! [`ServerRecorder`] per observed channel
//!
//! - no timed hold on a status (`WINDOW` + `OFFLINE_AFTER` already damp single samples; held label = stale label)

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::watch;
use tonic::Code;

use super::{
    Call, Dial, Limits, PathChange, PathObservations, PathStatus, ServerObservations, ServerStatus,
    diagnostics,
};

#[derive(Debug, Clone)]
pub struct PathRecorder(Arc<PathShared>);

/// `verified`: last reference round, when it began + whether any reference answered
#[derive(Debug)]
struct PathShared {
    samples: Mutex<PathObservations>,
    status: watch::Sender<PathStatus>,
    references: Vec<SocketAddr>,
    verified: tokio::sync::Mutex<Option<(Instant, bool)>>,
}

impl PathRecorder {
    pub fn new(limits: Limits, references: Vec<SocketAddr>) -> Self {
        let observations = PathObservations::new(limits);
        Self(Arc::new(PathShared {
            status: watch::Sender::new(observations.status()),
            samples: Mutex::new(observations),
            references,
            verified: tokio::sync::Mutex::new(None),
        }))
    }

    pub fn status(&self) -> watch::Receiver<PathStatus> {
        self.0.status.subscribe()
    }

    pub fn path_changed(&self, change: PathChange) {
        self.record(|samples| samples.path_changed(change));
    }

    /// Path round trip: one transport dial's time
    pub fn transport_dialled(&self, took: Duration) {
        self.record(|samples| samples.rtt(took));
    }

    /// Something came back from a server
    pub fn proven(&self) {
        self.record(PathObservations::proven);
    }

    fn rtt(&self) -> Option<Duration> {
        self.lock().rtt
    }

    /// Was the path up for a contact that went unanswered at `unanswered`? `true` = its server's fault
    ///
    /// - one reference round at a time; a round begun after `unanswered` answers for it too
    pub async fn verify(&self, unanswered: Instant) -> bool {
        let mut verified = self.0.verified.lock().await;
        if let Some((began, up)) = *verified
            && began >= unanswered
        {
            return up;
        }
        let began = Instant::now();
        let up = diagnostics::any_answers(&self.0.references).await;
        self.record(|samples| {
            samples.reference(match up {
                true => Dial::Connected,
                false => Dial::Failed,
            });
        });
        *verified = Some((began, up));
        up
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, PathObservations> {
        let samples = self.0.samples.lock();
        samples.unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn record(&self, sample: impl FnOnce(&mut PathObservations)) {
        let mut samples = self.lock();
        sample(&mut samples);
        let status = samples.status();
        self.0
            .status
            .send_if_modified(|published| std::mem::replace(published, status) != status);
    }
}

#[derive(Debug, Clone)]
pub struct ServerRecorder(Arc<ServerShared>);

#[derive(Debug)]
struct ServerShared {
    path: PathRecorder,
    samples: Mutex<ServerSamples>,
    status: watch::Sender<ServerStatus>,
}

/// `connected` / `dial_failed`: last dial outcome (a call waiting on a lazy dial ≠ server time or a second failure)
#[derive(Debug)]
struct ServerSamples {
    observations: ServerObservations,
    connected: Option<Instant>,
    dial_failed: Option<Instant>,
}

impl ServerRecorder {
    pub fn new(path: PathRecorder, limits: Limits) -> Self {
        let observations = ServerObservations::new(limits);
        Self(Arc::new(ServerShared {
            path,
            status: watch::Sender::new(observations.status()),
            samples: Mutex::new(ServerSamples {
                observations,
                connected: None,
                dial_failed: None,
            }),
        }))
    }

    pub fn status(&self) -> watch::Receiver<ServerStatus> {
        self.0.status.subscribe()
    }

    pub fn dialled(&self, outcome: Dial) {
        let now = Instant::now();
        match outcome {
            Dial::Connected => {
                self.0.path.proven();
                self.record(|samples| {
                    samples.connected = Some(now);
                    samples.observations.dial(Dial::Connected);
                });
            }
            Dial::Failed => {
                self.record(|samples| samples.dial_failed = Some(now));
                self.charge_if_path_up(now, |server| server.dial(Dial::Failed));
            }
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
        match answer {
            Err(_) => {
                // failed dial already handled by `dialled`
                let dial_failed = self.lock().dial_failed.is_some_and(|at| at >= started);
                if !dial_failed {
                    self.charge_if_path_up(now, |server| server.call(Call::Failed));
                }
            }
            Ok(response) => {
                self.0.path.proven();
                let rtt = self.0.path.rtt().unwrap_or_default();
                let overloaded = overloaded(response);
                self.record(|samples| {
                    let sent = samples.connected.map_or(started, |at| at.max(started));
                    let think = now.saturating_duration_since(sent).saturating_sub(rtt);
                    samples.observations.call(match overloaded {
                        true => Call::Overloaded,
                        false => Call::Answered { think },
                    });
                });
            }
        }
    }

    /// `failure` recorded only if a reference answers for `unanswered` (else: the path's fault)
    fn charge_if_path_up(
        &self,
        unanswered: Instant,
        failure: impl FnOnce(&mut ServerObservations) + Send + 'static,
    ) {
        let server = self.clone();
        tokio::spawn(async move {
            if server.0.path.verify(unanswered).await {
                server.record(|samples| failure(&mut samples.observations));
            }
        });
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, ServerSamples> {
        let samples = self.0.samples.lock();
        samples.unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn record(&self, sample: impl FnOnce(&mut ServerSamples)) {
        let mut samples = self.lock();
        sample(&mut samples);
        let status = samples.observations.status();
        self.0
            .status
            .send_if_modified(|published| std::mem::replace(published, status) != status);
    }
}

//! OS network-path events → [`PathChange`]
//!
//! - Linux, macOS, iOS, Windows: `netwatch` route monitor
//! - Android: OS forbids route monitoring; host forwards `ConnectivityManager` callbacks → [`PathWatch::os_reported_change`]

use n0_watcher::{Direct, Watcher};
use netwatch::netmon::{Monitor, State};

use super::PathChange;

#[derive(Debug, thiserror::Error)]
pub enum PathWatchError {
    #[error("OS network monitor: {0}")]
    Monitor(#[from] netwatch::netmon::Error),
    #[error("OS network monitor stopped")]
    Stopped,
}

pub struct PathWatch {
    monitor: Monitor,
    state: Direct<State>,
    seen: State,
}

impl PathWatch {
    pub async fn start() -> Result<Self, PathWatchError> {
        let monitor = Monitor::new().await?;
        let mut state = monitor.interface_state();
        let seen = state.get();
        Ok(Self {
            monitor,
            state,
            seen,
        })
    }

    pub fn current(&self) -> PathChange {
        path(&self.seen)
    }

    /// Resolves on another network: interface set, default route or address family changed
    /// (address churn on one network skipped: each report clears `Observations`)
    pub async fn changed(&mut self) -> Result<PathChange, PathWatchError> {
        loop {
            let state = self.state.updated().await;
            let state = state.map_err(|_| PathWatchError::Stopped)?;
            if state.is_major_change(&self.seen) {
                self.seen = state;
                return Ok(self.current());
            }
        }
    }

    /// Host saw the network change: interfaces re-read, [`Self::changed`] resolves if they differ
    pub async fn os_reported_change(&self) -> Result<(), PathWatchError> {
        Ok(self.monitor.network_change().await?)
    }
}

pub(super) fn path(state: &State) -> PathChange {
    match state.have_v4 || state.have_v6 {
        true => PathChange::Available,
        false => PathChange::Unavailable,
    }
}

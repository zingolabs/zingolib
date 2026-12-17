//! Topology snapshot under `NymConfig.cache`: a client start that skips the topology fetch
//!
//! - `topology.json` = the snapshot, `topology.until` = unix secs its key rotation stops decrypting
//! - nodes keep rotation R's sphinx keys for one epoch into R+1: a snapshot past that = every route
//!   dead, so expiry = that instant, never the snapshot's age

use std::path::Path;
use std::time::{Duration, SystemTime};

use nym_sdk::mixnet::{NymTopology, TopologyProvider};
use nym_sdk::{DebugConfig, NymApiTopologyProvider, NymNetworkDetails};
use nym_validator_client::nym_api::NymApiClientExt as _;

use super::NymError;

const SNAPSHOT: &str = "topology.json";
const UNTIL: &str = "topology.until";

/// Kept clear of the cutoff (clock skew + routes built just before it)
const CUTOFF_MARGIN: Duration = Duration::from_secs(5 * 60);

/// First refresh = the snapshot, later ones = nym-api (the client's periodic refresh)
struct SnapshotFirst {
    snapshot: Option<NymTopology>,
    api: NymApiTopologyProvider,
}

#[async_trait::async_trait]
impl TopologyProvider for SnapshotFirst {
    async fn get_new_topology(&mut self) -> Option<NymTopology> {
        match self.snapshot.take() {
            Some(snapshot) => Some(snapshot),
            None => self.api.get_new_topology().await,
        }
    }
}

pub(super) fn nym_api() -> Result<nym_http_api_client::Client, NymError> {
    let network = NymNetworkDetails::new_mainnet();
    let url = network
        .nym_api_urls()
        .first()
        .ok_or(NymError::NoNymApi)?
        .url
        .clone();
    nym_http_api_client::Client::builder(url.as_str())
        .and_then(|builder| builder.build())
        .map_err(|error| NymError::NymApi(error.to_string()))
}

/// Topology provider starting a client from `snapshot`
pub(super) fn provider(
    snapshot: NymTopology,
) -> Result<Box<dyn TopologyProvider + Send + Sync>, NymError> {
    let api = NymApiTopologyProvider::new(DebugConfig::default().topology, nym_api()?);
    Ok(Box::new(SnapshotFirst {
        snapshot: Some(snapshot),
        api,
    }))
}

fn unix_now() -> u64 {
    let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH);
    now.map_or(0, |now| now.as_secs())
}

/// `dir`'s snapshot while its rotation still decrypts (absent, unreadable or expired = `None`)
pub(super) async fn load(dir: &Path) -> Option<NymTopology> {
    let until = tokio::fs::read_to_string(dir.join(UNTIL)).await.ok()?;
    let until: u64 = until.trim().parse().ok()?;
    if unix_now() + CUTOFF_MARGIN.as_secs() >= until {
        return None;
    }
    let snapshot = tokio::fs::read(dir.join(SNAPSHOT)).await.ok()?;
    serde_json::from_slice(&snapshot).ok()
}

/// Unix secs rotation `rotation` stops decrypting: start of rotation `rotation + 1`, plus one epoch
///
/// - `validity_epochs` per rotation from `initial_epoch`, epoch `current_epoch` begun at
///   `current_epoch_start`
fn cutoff(
    rotation: u32,
    (validity_epochs, initial_epoch): (u32, u32),
    (current_epoch, current_epoch_start): (u32, i64),
    epoch_secs: u64,
) -> i64 {
    let next_rotation_first_epoch =
        i64::from(initial_epoch) + (i64::from(rotation) + 1) * i64::from(validity_epochs);
    let epochs_ahead = next_rotation_first_epoch + 1 - i64::from(current_epoch);
    current_epoch_start + epochs_ahead * i64::try_from(epoch_secs).unwrap_or(i64::MAX)
}

async fn write(dir: &Path, name: &str, contents: &[u8]) -> Result<(), NymError> {
    let cache = |source| NymError::Cache {
        path: dir.join(name),
        source,
    };
    let partial = dir.join(format!("{name}.tmp"));
    tokio::fs::write(&partial, contents).await.map_err(cache)?;
    tokio::fs::rename(&partial, dir.join(name))
        .await
        .map_err(cache)
}

pub(super) async fn ensure_dir(dir: &Path) -> Result<(), NymError> {
    tokio::fs::create_dir_all(dir)
        .await
        .map_err(|source| NymError::Cache {
            path: dir.to_owned(),
            source,
        })
}

/// `topology` + its rotation's cutoff under `dir` (the schedule = nym-api's key rotation info)
pub(super) async fn store(dir: &Path, topology: &NymTopology) -> Result<(), NymError> {
    let info = nym_api()?.get_key_rotation_info().await;
    let details = info
        .map_err(|error| NymError::NymApi(error.to_string()))?
        .details;
    let until = cutoff(
        topology.metadata().key_rotation_id,
        (
            details.key_rotation_state.validity_epochs,
            details.key_rotation_state.initial_epoch_id,
        ),
        (
            details.current_absolute_epoch_id,
            details.current_epoch_start.unix_timestamp(),
        ),
        details.epoch_duration.as_secs(),
    );
    let snapshot = serde_json::to_vec(topology).expect("a topology serializes");
    ensure_dir(dir).await?;
    // `until` last: a snapshot never sits beside a cutoff of a later rotation
    write(dir, SNAPSHOT, &snapshot).await?;
    write(dir, UNTIL, until.to_string().as_bytes()).await
}

#[cfg(test)]
mod tests {
    use nym_sdk::mixnet::NymTopology;

    use super::{SNAPSHOT, UNTIL, cutoff, load, unix_now};

    /// Mainnet 2026-11-26: 24 one-hour epochs per rotation from epoch 23203, rotation 504 =
    /// epochs 35299..=35322, its keys dropped one epoch into 505 (13:26:19 UTC, confirmed live)
    #[test]
    fn a_rotation_stops_decrypting_one_epoch_into_the_next() {
        let schedule = (24, 23203);
        let epoch_35324_start = 1_795_699_579; // 2026-11-26T13:26:19Z
        let hour = 3600;
        let cutoffs = [
            // (rotation, current epoch, its start, expected cutoff)
            (504, 35324, epoch_35324_start, epoch_35324_start),
            (504, 35310, epoch_35324_start - 14 * hour, epoch_35324_start),
            (505, 35324, epoch_35324_start, epoch_35324_start + 24 * hour),
            (503, 35324, epoch_35324_start, epoch_35324_start - 24 * hour),
        ];
        for (rotation, epoch, start, expected) in cutoffs {
            let until = cutoff(rotation, schedule, (epoch, start), 3600);
            assert_eq!(
                until, expected,
                "rotation {rotation} seen from epoch {epoch}"
            );
        }
    }

    /// Snapshot loaded only while its cutoff is more than the margin away
    #[tokio::test]
    async fn a_snapshot_loads_only_before_its_cutoff() {
        let dir = tempfile::tempdir().expect("temp dir");
        let snapshot = serde_json::to_vec(&NymTopology::default()).expect("serializes");
        std::fs::write(dir.path().join(SNAPSHOT), snapshot).expect("snapshot");
        assert!(
            load(dir.path()).await.is_none(),
            "no cutoff file = no snapshot"
        );

        let loads = [
            (unix_now() + 3600, true),
            (unix_now() + 60, false), // inside the 5 min margin
            (unix_now() - 1, false),
        ];
        for (until, expected) in loads {
            std::fs::write(dir.path().join(UNTIL), until.to_string()).expect("cutoff");
            let loaded = load(dir.path()).await.is_some();
            assert_eq!(
                loaded,
                expected,
                "cutoff {} s from now",
                until as i64 - unix_now() as i64
            );
        }
    }
}

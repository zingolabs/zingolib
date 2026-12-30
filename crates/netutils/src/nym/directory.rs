//! Directory one client start routes on (topology + exits): from nym-api, or `NymConfig.cache`
//!
//! - `topology.json` + `exits.json` = the directory, `topology.until` = unix secs its key rotation
//!   stops decrypting
//! - nodes keep rotation R's sphinx keys for one epoch into R+1: a snapshot past that = every route
//!   dead, so expiry = that instant, never the snapshot's age
//! - no client needed to fetch or store it (plain HTTPS to nym-api)

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use nym_sdk::mixnet::{NymTopology, Recipient, TopologyProvider};
use nym_sdk::{
    DebugConfig, NymApiTopologyProvider, NymApiTopologyProviderConfig, NymNetworkDetails,
};
use nym_validator_client::nym_api::NymApiClientExt as _;

use super::{ExitError, NymError};
use crate::time::DISCOVERY_TIMEOUT;

const SNAPSHOT: &str = "topology.json";
const EXITS: &str = "exits.json";
const UNTIL: &str = "topology.until";

/// Kept clear of the cutoff (clock skew + routes built just before it)
const CUTOFF_MARGIN: Duration = Duration::from_secs(5 * 60);

/// As the client's own routes (nym-client-core's default): a gateway's epoch role not required
const IGNORE_EGRESS_EPOCH_ROLE: bool = true;

/// Per call, across nym-api's URLs and fronts (nym-client-core's own default)
const NYM_API_RETRIES: usize = 3;

/// Gateway floor, % (nym default 50 admits gateways dropping most packets: Stalled ~40 s after
/// Ready); nym-sdk picks the client's gateway uniformly among those left
const MIN_GATEWAY_PERFORMANCE: u8 = 95;

/// Topology filter for both the snapshot and the client's refreshes (egress gateways included)
fn topology_config() -> NymApiTopologyProviderConfig {
    let mut topology = DebugConfig::default().topology;
    topology.minimum_gateway_performance = MIN_GATEWAY_PERFORMANCE;
    topology.into()
}

/// `exits`: network requesters on exit-policy whose gateway `topology` routes to (non-empty)
#[derive(Debug, Clone)]
pub(super) struct Directory {
    pub(super) topology: NymTopology,
    pub(super) exits: Vec<Recipient>,
}

/// Current directory from `api`, each query within [`DISCOVERY_TIMEOUT`]
///
/// - no per-exit `ExitPolicy` query: a policy refusal = `ConnectionError` → next exit
pub(super) async fn fetch(api: &nym_http_api_client::Client) -> Result<Directory, NymError> {
    let mut topologies = NymApiTopologyProvider::new(topology_config(), api.clone());
    let topology = tokio::time::timeout(DISCOVERY_TIMEOUT, topologies.get_new_topology())
        .await
        .map_err(|_| ExitError::DirectoryTimeout(DISCOVERY_TIMEOUT))?
        .ok_or(ExitError::NoTopology)?;
    let nodes = tokio::time::timeout(DISCOVERY_TIMEOUT, api.get_all_described_nodes_v2())
        .await
        .map_err(|_| ExitError::DirectoryTimeout(DISCOVERY_TIMEOUT))?
        .map_err(|error| ExitError::Directory(error.to_string()))?;
    let exits: Vec<Recipient> = nodes
        .into_iter()
        // every nym-node describes a requester address, mixnodes included: only `exit_nr` runs one
        .filter(|node| node.description.declared_role.exit_nr)
        .filter_map(|node| node.description.network_requester)
        .filter(|requester| requester.uses_exit_policy)
        .filter_map(|requester| requester.address.parse::<Recipient>().ok())
        .filter(|exit| {
            let egress = topology.egress_by_identity(exit.gateway(), IGNORE_EGRESS_EPOCH_ROLE);
            egress.is_ok()
        })
        .collect();
    if exits.is_empty() {
        return Err(ExitError::NoExits.into());
    }
    Ok(Directory { topology, exits })
}

/// First call = the snapshot, later ones = nym-api
/// - nym-sdk spends the first on gateway choice: routing starts on its own refresh (nym-api)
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

/// One start's nym-api client: every mainnet URL, fronted, [`NYM_API_RETRIES`] (as nym-client-core's)
///
/// - own pool + DoH/DoT resolver (`dns_resolver` → `non_shared`): nym's process-wide ones keep the
///   old network's sockets after a move (next start hung ~33 s on the pool)
pub(super) fn nym_api() -> Result<nym_http_api_client::Client, NymError> {
    let urls = NymNetworkDetails::new_mainnet().nym_api_urls();
    if urls.is_empty() {
        return Err(NymError::NoNymApi);
    }
    let resolver: nym_http_api_client::HickoryDnsResolver =
        nym_http_api_client::HickoryDnsResolver::thread_resolver();
    let resolver = Arc::new(resolver);
    nym_http_api_client::ClientBuilder::new_with_fronted_urls(urls)
        .and_then(|builder| {
            builder
                .with_retries(NYM_API_RETRIES)
                .dns_resolver(resolver)
                .build()
        })
        .map_err(|error| NymError::NymApi(error.to_string()))
}

/// Topology provider starting a client from `snapshot`, refreshing from `api`
pub(super) fn provider(
    snapshot: NymTopology,
    api: nym_http_api_client::Client,
) -> Box<dyn TopologyProvider + Send + Sync> {
    let api = NymApiTopologyProvider::new(topology_config(), api);
    Box::new(SnapshotFirst {
        snapshot: Some(snapshot),
        api,
    })
}

fn unix_now() -> u64 {
    let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH);
    now.map_or(0, |now| now.as_secs())
}

/// `dir`'s directory while its rotation still decrypts (absent, unreadable, expired or without
/// exits = `None`)
pub(super) async fn load(dir: &Path) -> Option<Directory> {
    let until = tokio::fs::read_to_string(dir.join(UNTIL)).await.ok()?;
    let until: u64 = until.trim().parse().ok()?;
    if unix_now() + CUTOFF_MARGIN.as_secs() >= until {
        return None;
    }
    let snapshot = tokio::fs::read(dir.join(SNAPSHOT)).await.ok()?;
    let topology = serde_json::from_slice(&snapshot).ok()?;
    let exits = tokio::fs::read(dir.join(EXITS)).await.ok()?;
    let exits: Vec<String> = serde_json::from_slice(&exits).ok()?;
    let exits: Vec<Recipient> = exits.iter().filter_map(|exit| exit.parse().ok()).collect();
    match exits.is_empty() {
        true => None,
        false => Some(Directory { topology, exits }),
    }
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

async fn ensure_dir(dir: &Path) -> Result<(), NymError> {
    tokio::fs::create_dir_all(dir)
        .await
        .map_err(|source| NymError::Cache {
            path: dir.to_owned(),
            source,
        })
}

/// `directory` + its rotation's cutoff under `dir` (the schedule = `api`'s key rotation info)
pub(super) async fn store(
    dir: &Path,
    directory: &Directory,
    api: &nym_http_api_client::Client,
) -> Result<(), NymError> {
    let info = tokio::time::timeout(DISCOVERY_TIMEOUT, api.get_key_rotation_info())
        .await
        .map_err(|_| ExitError::DirectoryTimeout(DISCOVERY_TIMEOUT))?;
    let details = info
        .map_err(|error| NymError::NymApi(error.to_string()))?
        .details;
    let until = cutoff(
        directory.topology.metadata().key_rotation_id,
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
    let snapshot = serde_json::to_vec(&directory.topology).expect("a topology serializes");
    let exits: Vec<String> = directory.exits.iter().map(Recipient::to_string).collect();
    let exits = serde_json::to_vec(&exits).expect("strings serialize");
    ensure_dir(dir).await?;
    // `until` last: a snapshot never sits beside a cutoff of a later rotation
    write(dir, SNAPSHOT, &snapshot).await?;
    write(dir, EXITS, &exits).await?;
    write(dir, UNTIL, until.to_string().as_bytes()).await
}

#[cfg(test)]
mod tests {
    use nym_sdk::mixnet::NymTopology;

    use super::{EXITS, SNAPSHOT, UNTIL, cutoff, load, unix_now};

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

    /// Directory loaded only with exits and while its cutoff is more than the margin away
    #[tokio::test]
    async fn a_directory_loads_only_with_exits_before_its_cutoff() {
        let dir = tempfile::tempdir().expect("temp dir");
        let snapshot = serde_json::to_vec(&NymTopology::default()).expect("serializes");
        std::fs::write(dir.path().join(SNAPSHOT), snapshot).expect("snapshot");
        assert!(
            load(dir.path()).await.is_none(),
            "no cutoff file = no directory"
        );
        std::fs::write(dir.path().join(UNTIL), (unix_now() + 3600).to_string()).expect("cutoff");
        assert!(load(dir.path()).await.is_none(), "no exits file");
        std::fs::write(dir.path().join(EXITS), "[]").expect("exits");
        assert!(load(dir.path()).await.is_none(), "empty exit list");
        let exit = "CFFGMEnMstVykUtmEp3UPxiKTiXdEDBgp8oBQnVcfnhk.HpEdxppvt954Y78Jw3VXcSYuJ4UcuAoBdTqSofVZ3q5f@99GVRrTQcqzyk21y4kmeKrKRo4r9AEGHLdjLVPtWyJZv";
        std::fs::write(dir.path().join(EXITS), format!("[\"{exit}\"]")).expect("exits");
        let loaded = load(dir.path()).await.expect("directory with one exit");
        assert_eq!(loaded.exits.len(), 1);
        assert_eq!(loaded.exits[0].to_string(), exit);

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

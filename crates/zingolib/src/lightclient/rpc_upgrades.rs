//! Stateless send-time resolution of allowlisted unscheduled network upgrades.
//!
//! ## Trust model and scope boundaries
//!
//! - **Stateless & stack-scoped:** [`ChainType`] is never mutated and no runtime
//!   upgrade heights are persisted. Each online proposal, send, shielding,
//!   migration, or pre-transmit check resolves a stack-scoped
//!   [`RuntimeChainType`] from fresh `GetLightdInfo` metadata.
//! - **Dormant when empty:** When [`RPC_UPGRADE_ALLOWLIST`] has no unscheduled
//!   upgrades for the chain (including when empty or when the upgrade already
//!   has a statically compiled activation height), callers return
//!   [`RuntimeChainType::from_base`] immediately with **zero extra RPCs**.
//! - **Public 2-of-3 quorum on advertised upgrades:** Built-in mainnet public
//!   endpoints (`https` + exact catalog host/port for `Stardust`, `Zec Rocks`,
//!   `Zcash Labs`, and built-in community presets) require agreement from at
//!   least two distinct reviewed operators (with tips within
//!   [`MAX_QUORUM_TIP_DRIFT_BLOCKS`]) before accepting an advertised active or
//!   pending upgrade. When the selected server advertises no allowlisted
//!   upgrade, **zero peer probes** are issued.
//! - **Privacy invariant (Mixnet / Proxy / Offline / Custom / Testnet / Regtest):**
//!   Whenever Nym mixnet or a proxy is active, or on non-Mainnet chains,
//!   custom hosts, non-443 ports, non-HTTPS URIs, or offline (`Indexerless`)
//!   mode, endpoints are treated as [`EndpointTrust::PinnedSingleServer`] —
//!   zero clearnet peer probes are ever issued.
//! - **Cold boot after activation:** An active allowlisted `consensusBranchId`
//!   works without any prior pending announcement by activating the upgrade on
//!   the stack-scoped [`RuntimeChainType`] right after the highest preceding
//!   known upgrade (`floor + 1`).

use std::fmt;
use std::future::Future;
use std::time::Duration;

use futures::stream::{FuturesUnordered, StreamExt};
use http::Uri;
use zcash_primitives::transaction::Transaction;
use zcash_protocol::consensus::{BlockHeight, BranchId, NetworkUpgrade, Parameters};
use zl_common::chain::{
    ChainType, RPC_UPGRADE_ALLOWLIST, RuntimeChainType, branch_precedes,
    highest_known_activation_before,
};
use zl_netutils::Indexer as _;
use zl_netutils::lightwallet_protocol::LightdInfo;

use crate::lightclient::error::LightClientError;
use crate::lightclient::{DEFAULT_REQUEST_TIMEOUT, LightClient};
use crate::wallet::error::WalletError;
use crate::wallet::expiry::{TX_EXPIRING_SOON_BLOCKS, next_activation_after};

const MIN_PUBLIC_OPERATOR_AGREEMENT: usize = 2;
const MAX_QUORUM_TIP_DRIFT_BLOCKS: u32 = 5;
const QUORUM_PROBE_TIMEOUT: Duration = Duration::from_secs(5);

const STARDUST_PROBE_URLS: &[&str] = &[
    "https://us.zec.stardust.rest:443",
    "https://eu.zec.stardust.rest:443",
];
const ZEC_ROCKS_PROBE_URLS: &[&str] = &["https://zec.rocks:443", "https://eu.zec.rocks:443"];
const ZCASH_LABS_PROBE_URLS: &[&str] = &[
    "https://rpc.fastz.cash:443",
    "https://eu.fastz.cash:443",
];

/// Stack-scoped resolution result for a single send, proposal, migration, or
/// pre-transmit check.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ResolvedSendNetwork {
    pub chain: RuntimeChainType,
    /// Fresh server tip height from `GetLightdInfo` when RPC upgrade
    /// resolution queried the indexer, or `None` on the dormant / offline fast
    /// path.
    pub tip_height: Option<u32>,
}

/// Failure resolving a send-time network view for allowlisted unscheduled
/// upgrades.
#[derive(Clone, Debug, thiserror::Error, PartialEq, Eq)]
pub(crate) enum RpcUpgradeError {
    /// Mixnet transmit policy is active and the mixnet transport is not ready.
    /// Fail-closed: never fall back to nakednet `GetLightdInfo`.
    #[cfg(feature = "nym")]
    #[error(transparent)]
    MixnetNotReady(#[from] crate::mixnet::MixnetNotReady),
    /// Indexer query, observation validation, or quorum verification failed.
    #[error("{0}")]
    Failed(String),
}

impl From<RpcUpgradeError> for LightClientError {
    fn from(err: RpcUpgradeError) -> Self {
        match err {
            #[cfg(feature = "nym")]
            RpcUpgradeError::MixnetNotReady(e) => LightClientError::MixnetNotReady(e),
            RpcUpgradeError::Failed(msg) => WalletError::RpcUpgrade(msg).into(),
        }
    }
}

/// Outcome of checking a calculated transaction's consensus branch and expiry
/// against a resolved chain view and tip height before `SendTransaction`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum PreTransmitCheckError {
    /// Transaction targets a consensus branch strictly older than the active
    /// branch at `tip + 1`, or its expiry falls at or inside the node's
    /// `tx-expiring-soon` / expired window. Callers should mark the
    /// transaction failed (`fail_unsent`) to unlock its spent notes.
    Expired(String),
    /// Transaction targets a consensus branch not yet active at `tip + 1`.
    /// Callers transmitting pre-calculated offline transactions may retain
    /// them as `Calculated` until activation; live sends fail them to unlock
    /// spent notes.
    FutureBranch(String),
}

impl fmt::Display for PreTransmitCheckError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Expired(msg) | Self::FutureBranch(msg) => f.write_str(msg),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PublicOperator {
    Stardust,
    ZecRocks,
    ZcashLabs,
}

impl PublicOperator {
    const ALL: [Self; 3] = [Self::Stardust, Self::ZecRocks, Self::ZcashLabs];

    fn probe_urls(self) -> &'static [&'static str] {
        match self {
            Self::Stardust => STARDUST_PROBE_URLS,
            Self::ZecRocks => ZEC_ROCKS_PROBE_URLS,
            Self::ZcashLabs => ZCASH_LABS_PROBE_URLS,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EndpointTrust {
    ReviewedPublic(PublicOperator),
    CommunityPublic,
    PinnedSingleServer,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum UpgradeClaim {
    None,
    Active(NetworkUpgrade),
    Pending {
        upgrade: NetworkUpgrade,
        activation_height: u32,
    },
}

impl fmt::Display for UpgradeClaim {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::None => write!(f, "none"),
            Self::Active(nu) => write!(f, "active {nu}"),
            Self::Pending {
                upgrade,
                activation_height,
            } => write!(f, "pending {upgrade} at height {activation_height}"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ParsedObservation {
    tip_height: u32,
    claim: UpgradeClaim,
}

/// Returns the subset of `allowlist` that has no compiled-in activation height
/// on `chain_type`.
pub(crate) fn unscheduled_allowlist(
    chain_type: &ChainType,
    allowlist: &[NetworkUpgrade],
) -> Vec<NetworkUpgrade> {
    allowlist
        .iter()
        .copied()
        .filter(|&nu| chain_type.activation_height(nu).is_none())
        .collect()
}

/// Classifies an endpoint for quorum policy.
///
/// Privacy invariant: when `is_proxied_or_mixnet` is `true`, or on non-Mainnet
/// chains, non-HTTPS URIs, custom hosts, or non-catalog ports, always returns
/// [`EndpointTrust::PinnedSingleServer`] so zero clearnet peer probes are
/// issued.
fn classify_endpoint(
    chain_type: &ChainType,
    indexer_uri: &str,
    is_proxied_or_mixnet: bool,
) -> EndpointTrust {
    if is_proxied_or_mixnet || !matches!(chain_type, ChainType::Mainnet) {
        return EndpointTrust::PinnedSingleServer;
    }
    let Some((scheme, host, port)) = normalized_endpoint(indexer_uri) else {
        return EndpointTrust::PinnedSingleServer;
    };
    if scheme != "https" {
        return EndpointTrust::PinnedSingleServer;
    }
    match (host.as_str(), port) {
        ("us.zec.stardust.rest" | "eu.zec.stardust.rest" | "kr.zec.stardust.rest", 443) => {
            EndpointTrust::ReviewedPublic(PublicOperator::Stardust)
        }
        ("zec.rocks" | "eu.zec.rocks" | "na.zec.rocks" | "sa.zec.rocks" | "ap.zec.rocks", 443) => {
            EndpointTrust::ReviewedPublic(PublicOperator::ZecRocks)
        }
        (
            "rpc.fastz.cash" | "eu.fastz.cash" | "na.fastz.cash" | "sa.fastz.cash"
            | "ap.fastz.cash",
            443,
        ) => EndpointTrust::ReviewedPublic(PublicOperator::ZcashLabs),
        ("z3.deepikaw.xyz" | "zprivacy.online", 443) | ("lwd.zcashexplorer.app", 9067) => {
            EndpointTrust::CommunityPublic
        }
        _ => EndpointTrust::PinnedSingleServer,
    }
}

fn default_peer_groups(trust: EndpointTrust) -> Vec<Vec<String>> {
    match trust {
        EndpointTrust::PinnedSingleServer => Vec::new(),
        EndpointTrust::ReviewedPublic(selected_op) => PublicOperator::ALL
            .into_iter()
            .filter(|&op| op != selected_op)
            .map(|op| op.probe_urls().iter().map(|s| (*s).to_string()).collect())
            .collect(),
        EndpointTrust::CommunityPublic => PublicOperator::ALL
            .into_iter()
            .map(|op| op.probe_urls().iter().map(|s| (*s).to_string()).collect())
            .collect(),
    }
}

fn normalized_endpoint(url: &str) -> Option<(String, String, u16)> {
    let uri = url.trim().parse::<Uri>().ok()?;
    let scheme = uri.scheme_str()?.to_ascii_lowercase();
    let host = uri.host()?.trim_end_matches('.').to_ascii_lowercase();
    let default_port = match scheme.as_str() {
        "https" => 443,
        "http" => 80,
        _ => return None,
    };
    Some((scheme, host, uri.port_u16().unwrap_or(default_port)))
}

fn chain_name_matches(chain_type: &ChainType, chain_name: &str) -> bool {
    let name = chain_name.trim().to_ascii_lowercase();
    match chain_type {
        ChainType::Mainnet => matches!(name.as_str(), "main" | "mainnet"),
        ChainType::Testnet => matches!(name.as_str(), "test" | "testnet"),
        ChainType::Regtest(_) => name == "regtest",
    }
}

fn parse_observation(
    chain_type: &ChainType,
    eligible: &[NetworkUpgrade],
    info: &LightdInfo,
) -> Result<ParsedObservation, String> {
    if !chain_name_matches(chain_type, &info.chain_name) {
        return Err(format!(
            "GetLightdInfo chainName {:?} does not match {chain_type}",
            info.chain_name
        ));
    }
    let tip_height = u32::try_from(info.block_height)
        .map_err(|_| "GetLightdInfo blockHeight exceeds u32".to_string())?;
    if tip_height == 0 {
        return Err("GetLightdInfo returned blockHeight 0".to_string());
    }

    if let Some(upgrade) = parse_branch_id_upgrade(&info.consensus_branch_id)?
        && eligible.contains(&upgrade)
    {
        let floor = require_floor(chain_type, upgrade)?;
        if tip_height <= floor {
            return Err(format!(
                "GetLightdInfo claimed {upgrade} active at tip {tip_height} <= prior upgrade {floor}"
            ));
        }
        return Ok(ParsedObservation {
            tip_height,
            claim: UpgradeClaim::Active(upgrade),
        });
    }

    if let Some(upgrade) = match_allowlisted_upgrade_name(&info.upgrade_name, eligible)
        && info.upgrade_height > u64::from(tip_height)
        && let Ok(activation_height) = u32::try_from(info.upgrade_height)
    {
        let floor = require_floor(chain_type, upgrade)?;
        if activation_height <= floor {
            return Err(format!(
                "GetLightdInfo claimed {upgrade} pending at {activation_height} <= prior upgrade {floor}"
            ));
        }
        return Ok(ParsedObservation {
            tip_height,
            claim: UpgradeClaim::Pending {
                upgrade,
                activation_height,
            },
        });
    }

    Ok(ParsedObservation {
        tip_height,
        claim: UpgradeClaim::None,
    })
}

fn require_floor(chain_type: &ChainType, upgrade: NetworkUpgrade) -> Result<u32, String> {
    highest_known_activation_before(chain_type, upgrade)
        .ok_or_else(|| format!("no preceding upgrade height for {upgrade}"))
}

fn parse_branch_id_upgrade(raw: &str) -> Result<Option<NetworkUpgrade>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let hex = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
        .unwrap_or(trimmed);
    let branch_u32 = u32::from_str_radix(hex, 16)
        .map_err(|_| format!("invalid consensusBranchId {raw:?}"))?;
    Ok(BranchId::try_from(branch_u32)
        .ok()
        .and_then(|branch| branch.network_upgrade()))
}

fn normalize_upgrade_name(name: &str) -> String {
    name.chars()
        .filter_map(|c| match c {
            '_' => Some('.'),
            c if c.is_ascii_alphanumeric() || c == '.' => Some(c.to_ascii_lowercase()),
            _ => None,
        })
        .collect()
}

fn match_allowlisted_upgrade_name(
    raw_name: &str,
    eligible: &[NetworkUpgrade],
) -> Option<NetworkUpgrade> {
    let normalized = normalize_upgrade_name(raw_name);
    (!normalized.is_empty()).then(|| {
        eligible
            .iter()
            .copied()
            .find(|nu| normalize_upgrade_name(&nu.to_string()) == normalized)
    })?
}

fn apply_claim(chain_type: ChainType, claim: UpgradeClaim) -> Result<RuntimeChainType, String> {
    match claim {
        UpgradeClaim::None => Ok(RuntimeChainType::from_base(chain_type)),
        UpgradeClaim::Active(upgrade) => {
            let synthetic_height = require_floor(&chain_type, upgrade)?
                .checked_add(1)
                .ok_or_else(|| "activation height overflow".to_string())?;
            Ok(RuntimeChainType::with_upgrade_activation(
                chain_type,
                upgrade,
                BlockHeight::from_u32(synthetic_height),
            ))
        }
        UpgradeClaim::Pending {
            upgrade,
            activation_height,
        } => Ok(RuntimeChainType::with_upgrade_activation(
            chain_type,
            upgrade,
            BlockHeight::from_u32(activation_height),
        )),
    }
}

async fn fetch_grpc_lightd_info(url: String) -> Result<LightdInfo, String> {
    zl_netutils::ensure_default_crypto_provider();
    let uri = url
        .parse::<Uri>()
        .map_err(|e| format!("invalid peer URI {url:?}: {e}"))?;
    tokio::time::timeout(QUORUM_PROBE_TIMEOUT, async move {
        let mut indexer = zl_netutils::GrpcIndexer::new(uri)
            .await
            .map_err(|e| format!("peer connect failed: {e}"))?;
        indexer
            .get_lightd_info(QUORUM_PROBE_TIMEOUT)
            .await
            .map_err(|e| format!("peer get_lightd_info failed: {e}"))
    })
    .await
    .map_err(|_| "peer get_lightd_info timed out".to_string())?
}

async fn resolve_with_policy<F, Fut>(
    info: LightdInfo,
    indexer_uri: &str,
    chain_type: ChainType,
    is_proxied_or_mixnet: bool,
    eligible: &[NetworkUpgrade],
    peer_override: Option<(EndpointTrust, Vec<Vec<String>>)>,
    fetch_peer: F,
) -> Result<ResolvedSendNetwork, String>
where
    F: Fn(String) -> Fut + Copy,
    Fut: Future<Output = Result<LightdInfo, String>>,
{
    let selected = parse_observation(&chain_type, eligible, &info)?;
    if matches!(selected.claim, UpgradeClaim::None) {
        return Ok(ResolvedSendNetwork {
            chain: RuntimeChainType::from_base(chain_type),
            tip_height: Some(selected.tip_height),
        });
    }

    let (trust, peer_groups) = peer_override.unwrap_or_else(|| {
        let trust = classify_endpoint(&chain_type, indexer_uri, is_proxied_or_mixnet);
        (trust, default_peer_groups(trust))
    });

    if !matches!(trust, EndpointTrust::PinnedSingleServer) {
        let initial_votes = usize::from(matches!(trust, EndpointTrust::ReviewedPublic(_)));
        verify_public_quorum(
            &chain_type,
            eligible,
            selected,
            initial_votes,
            &peer_groups,
            fetch_peer,
        )
        .await?;
    }

    Ok(ResolvedSendNetwork {
        chain: apply_claim(chain_type, selected.claim)?,
        tip_height: Some(selected.tip_height),
    })
}

async fn verify_public_quorum<F, Fut>(
    chain_type: &ChainType,
    eligible: &[NetworkUpgrade],
    selected: ParsedObservation,
    initial_votes: usize,
    peer_groups: &[Vec<String>],
    fetch_peer: F,
) -> Result<(), String>
where
    F: Fn(String) -> Fut + Copy,
    Fut: Future<Output = Result<LightdInfo, String>>,
{
    let mut pending: FuturesUnordered<_> = peer_groups
        .iter()
        .map(|urls| probe_operator_group(chain_type, eligible, selected, urls, fetch_peer))
        .collect();

    let mut votes = initial_votes;
    let mut remaining = pending.len();
    while let Some(agreed) = pending.next().await {
        remaining -= 1;
        if agreed {
            votes += 1;
            if votes >= MIN_PUBLIC_OPERATOR_AGREEMENT {
                return Ok(());
            }
        }
        if votes + remaining < MIN_PUBLIC_OPERATOR_AGREEMENT {
            break;
        }
    }

    Err(format!(
        "Could not confirm advertised network upgrade ({}) across independent public servers; try again or switch server",
        selected.claim
    ))
}

/// Returns whether a peer's upgrade observation agrees with the selected
/// server's observation, allowing a 1-block boundary transition where one
/// server has crossed activation while the other still reports the same
/// upgrade as pending at or before the active server's `tip + 1`.
fn claims_agree(selected: ParsedObservation, peer: ParsedObservation) -> bool {
    match (selected.claim, peer.claim) {
        (a, b) if a == b => true,
        (
            UpgradeClaim::Active(sel_nu),
            UpgradeClaim::Pending {
                upgrade: peer_nu,
                activation_height,
            },
        ) => sel_nu == peer_nu && activation_height <= selected.tip_height.saturating_add(1),
        (
            UpgradeClaim::Pending {
                upgrade: sel_nu,
                activation_height,
            },
            UpgradeClaim::Active(peer_nu),
        ) => sel_nu == peer_nu && activation_height <= peer.tip_height.saturating_add(1),
        _ => false,
    }
}

async fn probe_operator_group<F, Fut>(
    chain_type: &ChainType,
    eligible: &[NetworkUpgrade],
    selected: ParsedObservation,
    urls: &[String],
    fetch_peer: F,
) -> bool
where
    F: Fn(String) -> Fut + Copy,
    Fut: Future<Output = Result<LightdInfo, String>>,
{
    // Iterate regional alternates for the same operator on error, staleness
    // beyond MAX_QUORUM_TIP_DRIFT_BLOCKS, or disagreement.
    for url in urls {
        let Ok(info) = fetch_peer(url.clone()).await else {
            continue;
        };
        let Ok(peer) = parse_observation(chain_type, eligible, &info) else {
            continue;
        };
        let tips_close =
            peer.tip_height.abs_diff(selected.tip_height) <= MAX_QUORUM_TIP_DRIFT_BLOCKS;
        if tips_close && claims_agree(selected, peer) {
            return true;
        }
    }
    false
}

/// Checks a calculated transaction's consensus branch and expiry height
/// against a resolved `chain` and fresh server `tip_height` before calling
/// `SendTransaction`.
///
/// - Refuses future-branch transactions (`FutureBranch`) so they are not
///   broadcast into a node rejection before activation.
/// - Refuses strictly older consensus branches (`branch_precedes`) as
///   `Expired` so the caller can mark them failed via `fail_unsent` and unlock
///   their spent notes.
/// - Refuses transactions whose expiry (capped at the active branch boundary)
///   is already expired or within [`TX_EXPIRING_SOON_BLOCKS`] of `tip + 1`.
pub(crate) fn check_pre_transmit_branch_and_expiry<P: Parameters>(
    chain: &P,
    tx: &Transaction,
    tip_height: u32,
) -> Result<(), PreTransmitCheckError> {
    let next_height = tip_height.saturating_add(1);
    let next_block = BlockHeight::from_u32(next_height);
    let expected_branch = BranchId::for_height(chain, next_block);
    let tx_branch = tx.consensus_branch_id();

    // Refuse future-branch transactions against the fresh tip before calling
    // SendTransaction.
    if tx_branch != expected_branch && !branch_precedes(tx_branch, expected_branch) {
        return Err(PreTransmitCheckError::FutureBranch(format!(
            "Transaction consensus branch ({tx_branch:?}) is not yet active at next block {next_height} (expected {expected_branch:?}); try again after activation or switch server"
        )));
    }

    // Strictly older consensus branches can never be mined after the upgrade.
    if branch_precedes(tx_branch, expected_branch) {
        return Err(PreTransmitCheckError::Expired(format!(
            "Transaction consensus branch ({tx_branch:?}) has expired because the network has upgraded to {expected_branch:?} at block {next_height}"
        )));
    }

    // Check expiry height (0 means no expiry per ZIP 203).
    let expiry = u32::from(tx.expiry_height());
    if expiry != 0 {
        let effective_expiry = next_activation_after(chain, next_block)
            .map_or(expiry, |next| expiry.min(u32::from(next).saturating_sub(1)));
        if effective_expiry < next_height.saturating_add(TX_EXPIRING_SOON_BLOCKS) {
            return Err(PreTransmitCheckError::Expired(format!(
                "Transaction expired or expiring soon (expiry height {expiry}, effective branch expiry {effective_expiry}, next block {next_height})"
            )));
        }
    }

    Ok(())
}

impl LightClient {
    /// Returns whether mixnet or proxy privacy routing is active for this
    /// session, suppressing clearnet quorum probes.
    ///
    /// Under [`TransmitPolicy::Nakednet`] with no attached mixnet transport
    /// (`Unattached` or `SwitchedOff`), clearnet quorum probes remain enabled.
    fn is_mixnet_or_proxied(&self) -> bool {
        #[cfg(feature = "nym")]
        {
            self.transmit_policy() != crate::mixnet::TransmitPolicy::Nakednet
                || !matches!(
                    *self.mixnet_slot.lock().expect("mixnet slot mutex"),
                    crate::mixnet::MixnetSlot::Unattached | crate::mixnet::MixnetSlot::SwitchedOff
                )
        }
        #[cfg(not(feature = "nym"))]
        {
            false
        }
    }

    /// Resolves a stack-scoped [`RuntimeChainType`] for online send, proposal,
    /// or pre-transmit checks.
    ///
    /// - Offline (`Indexerless`): returns `RuntimeChainType::from_base` with
    ///   `tip_height: None` and zero network I/O.
    /// - Dormant (`unscheduled_allowlist` empty): returns
    ///   `RuntimeChainType::from_base` with `tip_height: None` and **zero
    ///   extra RPCs**.
    /// - Active allowlist: queries the session indexer's `GetLightdInfo` (over
    ///   mixnet when active, failing closed if the mixnet is not ready) and
    ///   applies the public 2-of-3 quorum / pinned server policy.
    pub(crate) async fn resolve_send_network(
        &self,
    ) -> Result<ResolvedSendNetwork, RpcUpgradeError> {
        self.resolve_send_network_for_allowlist(RPC_UPGRADE_ALLOWLIST, true)
            .await
    }

    /// Resolves a stack-scoped [`RuntimeChainType`] using only the session
    /// indexer (never issuing third-party quorum probes), for privacy-sensitive
    /// canonical migration transmission.
    pub(crate) async fn resolve_send_network_pinned(
        &self,
    ) -> Result<ResolvedSendNetwork, RpcUpgradeError> {
        self.resolve_send_network_for_allowlist(RPC_UPGRADE_ALLOWLIST, false)
            .await
    }

    async fn resolve_send_network_for_allowlist(
        &self,
        allowlist: &[NetworkUpgrade],
        allow_quorum: bool,
    ) -> Result<ResolvedSendNetwork, RpcUpgradeError> {
        let chain_type = self.chain_type();
        let eligible = unscheduled_allowlist(&chain_type, allowlist);
        if eligible.is_empty() {
            return Ok(ResolvedSendNetwork {
                chain: RuntimeChainType::from_base(chain_type),
                tip_height: None,
            });
        }

        let Some((indexer_uri, indexer)) = self
            .network
            .connected()
            .map(|(uri, indexer)| (uri.clone(), indexer.clone()))
        else {
            return Ok(ResolvedSendNetwork {
                chain: RuntimeChainType::from_base(chain_type),
                tip_height: None,
            });
        };

        let is_proxied = !allow_quorum || self.is_mixnet_or_proxied();
        let info = self
            .fetch_session_lightd_info(indexer_uri.clone(), indexer)
            .await?;

        resolve_with_policy(
            info,
            &indexer_uri.to_string(),
            chain_type,
            is_proxied,
            &eligible,
            None,
            fetch_grpc_lightd_info,
        )
        .await
        .map_err(RpcUpgradeError::Failed)
    }

    async fn fetch_session_lightd_info(
        &self,
        indexer_uri: Uri,
        mut indexer: zl_netutils::GrpcIndexer,
    ) -> Result<LightdInfo, RpcUpgradeError> {
        #[cfg(feature = "nym")]
        {
            match self.send_route() {
                Ok(crate::mixnet::MixnetRoute::Nakednet) => {}
                Ok(crate::mixnet::MixnetRoute::Mixnet(conduit)) => {
                    #[cfg(any(test, feature = "testutils"))]
                    let mock_arms = matches!(
                        *self.mixnet_slot.lock().expect("mixnet slot mutex"),
                        crate::mixnet::MixnetSlot::AttachedForTests {
                            mock_arms: true,
                            ..
                        }
                    );
                    #[cfg(not(any(test, feature = "testutils")))]
                    let mock_arms = false;

                    if !mock_arms {
                        let dial = conduit.dial();
                        let socks5 = zl_netutils::Socks5Indexer::new(
                            dial.socks5(),
                            indexer_uri,
                            DEFAULT_REQUEST_TIMEOUT,
                        );
                        return socks5.get_lightd_info().await.map_err(|e| {
                            RpcUpgradeError::Failed(format!("GetLightdInfo over mixnet failed: {e}"))
                        });
                    }
                }
                Err(not_ready) => {
                    return Err(RpcUpgradeError::MixnetNotReady(not_ready));
                }
            }
        }
        let _ = indexer_uri;
        indexer
            .get_lightd_info(DEFAULT_REQUEST_TIMEOUT)
            .await
            .map_err(|e| RpcUpgradeError::Failed(format!("GetLightdInfo failed: {e}")))
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    use zcash_primitives::transaction::{Authorized, TransactionData, TxVersion};

    use super::*;
    use crate::wallet::expiry::{UpgradeHoldError, cap_expiry_at_branch_end};

    fn info(
        chain_name: &str,
        tip: u64,
        branch: BranchId,
        upgrade_name: &str,
        upgrade_height: u64,
    ) -> LightdInfo {
        LightdInfo {
            chain_name: chain_name.to_string(),
            block_height: tip,
            consensus_branch_id: format!("{:08x}", u32::from(branch)),
            upgrade_name: upgrade_name.to_string(),
            upgrade_height,
            ..Default::default()
        }
    }

    fn dummy_tx(branch: BranchId, expiry_height: u32) -> Transaction {
        TransactionData::<Authorized>::from_parts(
            TxVersion::V5,
            branch,
            0,
            BlockHeight::from_u32(expiry_height),
            None,
            None,
            None,
            None,
        )
        .freeze()
        .expect("empty v5 transaction freezes cleanly")
    }

    #[test]
    fn allowlist_and_endpoint_trust_rules() {
        assert!(unscheduled_allowlist(&ChainType::Mainnet, &[]).is_empty());
        assert!(unscheduled_allowlist(&ChainType::Mainnet, &[NetworkUpgrade::Nu7]).is_empty());
        assert!(unscheduled_allowlist(&ChainType::Testnet, &[NetworkUpgrade::Nu7]).is_empty());

        let regtest_no_nu7 = ChainType::Regtest(
            crate::testutils::mock_activation_heights_with(|era| era.set_nu7(None)),
        );
        assert_eq!(
            unscheduled_allowlist(&regtest_no_nu7, &[NetworkUpgrade::Nu7]),
            vec![NetworkUpgrade::Nu7]
        );

        // Reviewed public & community public on Mainnet without proxy/mixnet.
        assert_eq!(
            classify_endpoint(&ChainType::Mainnet, "https://EU.ZEC.STARDUST.REST.:443", false),
            EndpointTrust::ReviewedPublic(PublicOperator::Stardust)
        );
        assert_eq!(
            classify_endpoint(&ChainType::Mainnet, "https://zec.rocks:443", false),
            EndpointTrust::ReviewedPublic(PublicOperator::ZecRocks)
        );
        assert_eq!(
            classify_endpoint(&ChainType::Mainnet, "https://rpc.fastz.cash:443", false),
            EndpointTrust::ReviewedPublic(PublicOperator::ZcashLabs)
        );
        assert_eq!(
            classify_endpoint(&ChainType::Mainnet, "https://lwd.zcashexplorer.app:9067", false),
            EndpointTrust::CommunityPublic
        );

        // Privacy invariant: mixnet/proxy forces PinnedSingleServer even for public catalog URLs.
        assert_eq!(
            classify_endpoint(&ChainType::Mainnet, "https://zec.rocks:443", true),
            EndpointTrust::PinnedSingleServer
        );
        assert_eq!(
            classify_endpoint(&ChainType::Mainnet, "https://lwd.zcashexplorer.app:9067", true),
            EndpointTrust::PinnedSingleServer
        );

        // Custom hosts, non-443 ports, non-https, and non-Mainnet chains are pinned.
        for custom in [
            "https://nu8.fastz.cash:443",
            "https://rpc.fastz.cash:9067",
            "http://rpc.fastz.cash:443",
        ] {
            assert_eq!(
                classify_endpoint(&ChainType::Mainnet, custom, false),
                EndpointTrust::PinnedSingleServer
            );
        }
        assert_eq!(
            classify_endpoint(&ChainType::Testnet, "https://zec.rocks:443", false),
            EndpointTrust::PinnedSingleServer
        );
        assert_eq!(
            classify_endpoint(&regtest_no_nu7, "http://127.0.0.1:9067", false),
            EndpointTrust::PinnedSingleServer
        );
    }

    #[test]
    fn observation_parsing_and_expiry_cap() {
        let regtest = ChainType::Regtest(crate::testutils::mock_activation_heights_with(|era| {
            era.set_nu6_3(Some(100)).set_nu7(None)
        }));
        let eligible = [NetworkUpgrade::Nu7];
        let floor = highest_known_activation_before(&regtest, NetworkUpgrade::Nu7).unwrap();
        assert_eq!(floor, 100);

        // Cold-boot active upgrade (no upgradeName/upgradeHeight) activates at floor + 1.
        let active = parse_observation(
            &regtest,
            &eligible,
            &info("regtest", u64::from(floor + 100), BranchId::Nu7, "", 0),
        )
        .unwrap();
        let active_chain = apply_claim(regtest, active.claim).unwrap();
        assert_eq!(
            BranchId::for_height(&active_chain, BlockHeight::from_u32(floor + 101)),
            BranchId::Nu7
        );

        // Pending upgrade normalizes separators and caps expiry at activation - 1.
        let pending = parse_observation(
            &regtest,
            &eligible,
            &info(
                "regtest",
                u64::from(floor + 100),
                BranchId::Nu6_3,
                "nu-7",
                u64::from(floor + 110),
            ),
        )
        .unwrap();
        let pending_chain = apply_claim(regtest, pending.claim).unwrap();
        assert_eq!(
            cap_expiry_at_branch_end(
                &pending_chain,
                BlockHeight::from_u32(floor + 101),
                BlockHeight::from_u32(floor + 141),
            ),
            Ok(BlockHeight::from_u32(floor + 109))
        );
        // Inside final 3 blocks before activation, send is held.
        assert_eq!(
            cap_expiry_at_branch_end(
                &pending_chain,
                BlockHeight::from_u32(floor + 108),
                BlockHeight::from_u32(floor + 148),
            ),
            Err(UpgradeHoldError {
                target_height: BlockHeight::from_u32(floor + 108),
                activation_height: BlockHeight::from_u32(floor + 110),
            })
        );

        // Stale pending ignored; invalid chain / height / floor / hex rejected.
        assert_eq!(
            parse_observation(
                &regtest,
                &eligible,
                &info(
                    "regtest",
                    u64::from(floor + 110),
                    BranchId::Nu6_3,
                    "NU7",
                    u64::from(floor + 110),
                ),
            )
            .unwrap()
            .claim,
            UpgradeClaim::None
        );
        assert!(
            parse_observation(
                &regtest,
                &eligible,
                &info("regtest", u64::from(floor), BranchId::Nu7, "", 0),
            )
            .is_err()
        );
        assert!(
            parse_observation(
                &regtest,
                &eligible,
                &LightdInfo {
                    chain_name: "main".to_string(),
                    block_height: u64::from(floor + 10),
                    ..Default::default()
                },
            )
            .is_err()
        );
        assert!(
            parse_observation(
                &regtest,
                &eligible,
                &LightdInfo {
                    chain_name: "regtest".to_string(),
                    block_height: 0,
                    ..Default::default()
                },
            )
            .is_err()
        );
        assert!(
            parse_observation(
                &regtest,
                &eligible,
                &LightdInfo {
                    chain_name: "regtest".to_string(),
                    block_height: u64::from(floor + 10),
                    consensus_branch_id: "not-hex".to_string(),
                    ..Default::default()
                },
            )
            .is_err()
        );
    }

    #[tokio::test]
    async fn quorum_enforces_two_operators_drift_and_regional_fallback() {
        let tip = 3_500_000u32;
        let selected_active = info("main", u64::from(tip), BranchId::Nu7, "", 0);
        let selected_none = info("main", u64::from(tip), BranchId::Nu6_3, "", 0);

        let responses: Arc<HashMap<String, Result<LightdInfo, String>>> = Arc::new(HashMap::from([
            (
                "https://agree.test:443".to_string(),
                Ok(info("main", u64::from(tip + 2), BranchId::Nu7, "", 0)),
            ),
            (
                "https://disagree.test:443".to_string(),
                Ok(info("main", u64::from(tip), BranchId::Nu6_3, "", 0)),
            ),
            (
                "https://stale.test:443".to_string(),
                Ok(info(
                    "main",
                    u64::from(tip - MAX_QUORUM_TIP_DRIFT_BLOCKS - 5),
                    BranchId::Nu7,
                    "",
                    0,
                )),
            ),
            (
                "https://offline.test:443".to_string(),
                Err("connection refused".to_string()),
            ),
        ]));
        let peer_calls = Arc::new(AtomicUsize::new(0));
        let fetch_peer = |url: String| {
            let responses = responses.clone();
            let peer_calls = peer_calls.clone();
            async move {
                peer_calls.fetch_add(1, Ordering::SeqCst);
                responses
                    .get(&url)
                    .cloned()
                    .unwrap_or_else(|| Err(format!("unknown peer {url}")))
            }
        };

        // No advertised upgrade => zero peer probes.
        let none_res = resolve_with_policy(
            selected_none,
            "https://us.zec.stardust.rest:443",
            ChainType::Mainnet,
            false,
            &[NetworkUpgrade::Nu7],
            Some((
                EndpointTrust::ReviewedPublic(PublicOperator::Stardust),
                vec![vec!["https://disagree.test:443".to_string()]],
            )),
            fetch_peer,
        )
        .await
        .unwrap();
        assert_eq!(none_res.chain, RuntimeChainType::from_base(ChainType::Mainnet));
        assert_eq!(peer_calls.load(Ordering::SeqCst), 0);

        // Pinned server (custom / mixnet) activates on cold boot with zero peer calls.
        let pinned_res = resolve_with_policy(
            selected_active.clone(),
            "https://zec.rocks:443",
            ChainType::Mainnet,
            true,
            &[NetworkUpgrade::Nu7],
            Some((
                EndpointTrust::PinnedSingleServer,
                vec![vec!["https://disagree.test:443".to_string()]],
            )),
            fetch_peer,
        )
        .await
        .unwrap();
        assert_eq!(
            BranchId::for_height(&pinned_res.chain, BlockHeight::from_u32(tip + 1)),
            BranchId::Nu7
        );
        assert_eq!(peer_calls.load(Ordering::SeqCst), 0);

        // Reviewed public 2-of-3 quorum succeeds with 1 agreeing peer operator.
        assert!(
            resolve_with_policy(
                selected_active.clone(),
                "https://us.zec.stardust.rest:443",
                ChainType::Mainnet,
                false,
                &[NetworkUpgrade::Nu7],
                Some((
                    EndpointTrust::ReviewedPublic(PublicOperator::Stardust),
                    vec![
                        vec!["https://agree.test:443".to_string()],
                        vec!["https://disagree.test:443".to_string()],
                    ],
                )),
                fetch_peer,
            )
            .await
            .is_ok()
        );

        // Community public requires 2 independent reviewed operators to agree.
        assert!(
            resolve_with_policy(
                selected_active.clone(),
                "https://zprivacy.online:443",
                ChainType::Mainnet,
                false,
                &[NetworkUpgrade::Nu7],
                Some((
                    EndpointTrust::CommunityPublic,
                    vec![
                        vec!["https://agree.test:443".to_string()],
                        vec!["https://disagree.test:443".to_string()],
                        vec!["https://disagree.test:443".to_string()],
                    ],
                )),
                fetch_peer,
            )
            .await
            .is_err()
        );
        assert!(
            resolve_with_policy(
                selected_active.clone(),
                "https://zprivacy.online:443",
                ChainType::Mainnet,
                false,
                &[NetworkUpgrade::Nu7],
                Some((
                    EndpointTrust::CommunityPublic,
                    vec![
                        vec!["https://agree.test:443".to_string()],
                        vec!["https://agree.test:443".to_string()],
                        vec!["https://disagree.test:443".to_string()],
                    ],
                )),
                fetch_peer,
            )
            .await
            .is_ok()
        );

        // Single compromised public server without peer agreement is refused.
        assert!(
            resolve_with_policy(
                selected_active.clone(),
                "https://us.zec.stardust.rest:443",
                ChainType::Mainnet,
                false,
                &[NetworkUpgrade::Nu7],
                Some((
                    EndpointTrust::ReviewedPublic(PublicOperator::Stardust),
                    vec![
                        vec!["https://disagree.test:443".to_string()],
                        vec!["https://stale.test:443".to_string()],
                    ],
                )),
                fetch_peer,
            )
            .await
            .is_err()
        );

        // Stale, offline, or disagreeing first regional URL falls back to
        // an agreeing alternate endpoint for the same operator.
        for first_url in [
            "https://stale.test:443",
            "https://disagree.test:443",
            "https://offline.test:443",
        ] {
            assert!(
                resolve_with_policy(
                    selected_active.clone(),
                    "https://us.zec.stardust.rest:443",
                    ChainType::Mainnet,
                    false,
                    &[NetworkUpgrade::Nu7],
                    Some((
                        EndpointTrust::ReviewedPublic(PublicOperator::Stardust),
                        vec![
                            vec![first_url.to_string(), "https://agree.test:443".to_string()],
                            vec!["https://disagree.test:443".to_string()],
                        ],
                    )),
                    fetch_peer,
                )
                .await
                .is_ok(),
                "regional fallback failed when first URL was {first_url}"
            );
        }
    }

    #[tokio::test]
    async fn quorum_boundary_tolerance_avoids_activation_flapping() {
        let activation = 3_500_000u32;
        let selected_active = info("main", u64::from(activation), BranchId::Nu7, "", 0);
        let selected_pending = info(
            "main",
            u64::from(activation - 1),
            BranchId::Nu6_3,
            "NU7",
            u64::from(activation),
        );
        let selected_spoofed_early = info("main", u64::from(activation - 10), BranchId::Nu7, "", 0);
        let selected_spoofed_late = info(
            "main",
            u64::from(activation - 1),
            BranchId::Nu6_3,
            "NU7",
            u64::from(activation + 100),
        );

        let responses: Arc<HashMap<String, Result<LightdInfo, String>>> = Arc::new(HashMap::from([
            (
                "https://peer-pending.test:443".to_string(),
                Ok(info(
                    "main",
                    u64::from(activation - 1),
                    BranchId::Nu6_3,
                    "NU7",
                    u64::from(activation),
                )),
            ),
            (
                "https://peer-active.test:443".to_string(),
                Ok(info("main", u64::from(activation), BranchId::Nu7, "", 0)),
            ),
            (
                "https://peer-pending-far.test:443".to_string(),
                Ok(info(
                    "main",
                    u64::from(activation - 10),
                    BranchId::Nu6_3,
                    "NU7",
                    u64::from(activation),
                )),
            ),
        ]));
        let fetch_peer = |url: String| {
            let responses = responses.clone();
            async move {
                responses
                    .get(&url)
                    .cloned()
                    .unwrap_or_else(|| Err(format!("unknown peer {url}")))
            }
        };

        // Selected at activation (Active) agrees with peer at activation - 1 (Pending at activation).
        assert!(
            resolve_with_policy(
                selected_active,
                "https://us.zec.stardust.rest:443",
                ChainType::Mainnet,
                false,
                &[NetworkUpgrade::Nu7],
                Some((
                    EndpointTrust::ReviewedPublic(PublicOperator::Stardust),
                    vec![vec!["https://peer-pending.test:443".to_string()]],
                )),
                fetch_peer,
            )
            .await
            .is_ok()
        );

        // Selected at activation - 1 (Pending at activation) agrees with peer at activation (Active).
        assert!(
            resolve_with_policy(
                selected_pending,
                "https://us.zec.stardust.rest:443",
                ChainType::Mainnet,
                false,
                &[NetworkUpgrade::Nu7],
                Some((
                    EndpointTrust::ReviewedPublic(PublicOperator::Stardust),
                    vec![vec!["https://peer-active.test:443".to_string()]],
                )),
                fetch_peer,
            )
            .await
            .is_ok()
        );

        // Premature Active claim 10 blocks before activation is NOT confirmed by Pending{activation}.
        assert!(
            resolve_with_policy(
                selected_spoofed_early,
                "https://us.zec.stardust.rest:443",
                ChainType::Mainnet,
                false,
                &[NetworkUpgrade::Nu7],
                Some((
                    EndpointTrust::ReviewedPublic(PublicOperator::Stardust),
                    vec![vec!["https://peer-pending-far.test:443".to_string()]],
                )),
                fetch_peer,
            )
            .await
            .is_err()
        );

        // Spoofed far-future Pending height is NOT confirmed by Active peer at activation.
        assert!(
            resolve_with_policy(
                selected_spoofed_late,
                "https://us.zec.stardust.rest:443",
                ChainType::Mainnet,
                false,
                &[NetworkUpgrade::Nu7],
                Some((
                    EndpointTrust::ReviewedPublic(PublicOperator::Stardust),
                    vec![vec!["https://peer-active.test:443".to_string()]],
                )),
                fetch_peer,
            )
            .await
            .is_err()
        );
    }

    #[test]
    fn pre_transmit_branch_and_expiry_guard_enforces_stale_and_future() {
        let regtest = ChainType::Regtest(crate::testutils::mock_activation_heights_with(|era| {
            era.set_nu6_3(Some(100)).set_nu7(None)
        }));
        let activation = 500u32;
        let pending_nu7 = RuntimeChainType::with_upgrade_activation(
            regtest,
            NetworkUpgrade::Nu7,
            BlockHeight::from_u32(activation),
        );

        // Valid pre-activation NU6.3 tx well before boundary.
        let tip = activation - 20;
        let valid_pre = dummy_tx(BranchId::Nu6_3, activation - 1);
        assert_eq!(
            check_pre_transmit_branch_and_expiry(&pending_nu7, &valid_pre, tip),
            Ok(())
        );

        // Future-branch NU7 tx before activation is refused as FutureBranch.
        let future_tx = dummy_tx(BranchId::Nu7, activation + 40);
        assert!(matches!(
            check_pre_transmit_branch_and_expiry(&pending_nu7, &future_tx, activation - 2),
            Err(PreTransmitCheckError::FutureBranch(_))
        ));
        // Once tip == activation - 1 (next block == activation), NU7 tx is valid.
        assert_eq!(
            check_pre_transmit_branch_and_expiry(&pending_nu7, &future_tx, activation - 1),
            Ok(())
        );

        // Once tip == activation - 1 (next block == activation), old NU6.3 tx is Expired.
        assert!(matches!(
            check_pre_transmit_branch_and_expiry(&pending_nu7, &valid_pre, activation - 1),
            Err(PreTransmitCheckError::Expired(_))
        ));

        // Pre-activation NU6.3 tx within TX_EXPIRING_SOON_BLOCKS of activation is Expired.
        assert!(matches!(
            check_pre_transmit_branch_and_expiry(
                &pending_nu7,
                &valid_pre,
                activation - 1 - TX_EXPIRING_SOON_BLOCKS
            ),
            Err(PreTransmitCheckError::Expired(_))
        ));
    }

    #[tokio::test]
    async fn testnet_nu8_is_statically_scheduled_and_takes_zero_rpc_fast_path() {
        assert_eq!(
            ChainType::Testnet.activation_height(NetworkUpgrade::Nu8),
            Some(BlockHeight::from_u32(4_726_000))
        );
        assert!(unscheduled_allowlist(&ChainType::Testnet, RPC_UPGRADE_ALLOWLIST).is_empty());

        let config = crate::config::ClientConfig::builder()
            .set_chain_type(ChainType::Testnet)
            .set_wallet_config(crate::config::WalletConfig::MnemonicPhrase {
                mnemonic_phrase: zingo_test_vectors::seeds::HOSPITAL_MUSEUM_SEED.to_string(),
                no_of_accounts: 1.try_into().unwrap(),
                birthday: 4_700_000,
                wallet_settings: crate::testutils::default_test_wallet_settings(),
            })
            .build()
            .unwrap();
        let client = LightClient::new(config, true).await.unwrap();
        let resolved = client.resolve_send_network().await.unwrap();
        assert_eq!(
            resolved.chain,
            RuntimeChainType::from_base(ChainType::Testnet)
        );
        assert_eq!(resolved.tip_height, None);
    }

    #[test]
    fn mainnet_statelessly_activates_allowlisted_nu8() {
        let chain_type = ChainType::Mainnet;
        let eligible = unscheduled_allowlist(&chain_type, RPC_UPGRADE_ALLOWLIST);
        assert_eq!(eligible, vec![NetworkUpgrade::Nu8]);
        assert_eq!(u32::from(BranchId::Nu8), 0x42e1_3092);

        let nu7 = u32::from(chain_type.activation_height(NetworkUpgrade::Nu7).unwrap());
        let nu8 = nu7 + 50_000;

        // Pre-activation announcement via upgradeName + upgradeHeight.
        let pending = parse_observation(
            &chain_type,
            &eligible,
            &info("main", u64::from(nu8 - 100), BranchId::Nu7, "NU8", u64::from(nu8)),
        )
        .unwrap();
        let pending_chain = apply_claim(chain_type, pending.claim).unwrap();
        assert_eq!(
            pending_chain.activation_height(NetworkUpgrade::Nu8),
            Some(BlockHeight::from_u32(nu8))
        );
        assert_eq!(
            BranchId::for_height(&pending_chain, BlockHeight::from_u32(nu8 - 1)),
            BranchId::Nu7
        );
        assert_eq!(
            BranchId::for_height(&pending_chain, BlockHeight::from_u32(nu8)),
            BranchId::Nu8
        );
        // Expiry caps at nu8 - 1 before hold window, and holds in final 3 blocks.
        assert_eq!(
            cap_expiry_at_branch_end(
                &pending_chain,
                BlockHeight::from_u32(nu8 - 10),
                BlockHeight::from_u32(nu8 + 110),
            ),
            Ok(BlockHeight::from_u32(nu8 - 1))
        );
        assert_eq!(
            cap_expiry_at_branch_end(
                &pending_chain,
                BlockHeight::from_u32(nu8 - 2),
                BlockHeight::from_u32(nu8 + 118),
            ),
            Err(UpgradeHoldError {
                target_height: BlockHeight::from_u32(nu8 - 2),
                activation_height: BlockHeight::from_u32(nu8),
            })
        );

        // Cold-boot active consensusBranchId "42e13092" with no pending fields.
        let active = parse_observation(
            &chain_type,
            &eligible,
            &info("main", u64::from(nu8 + 5), BranchId::Nu8, "", 0),
        )
        .unwrap();
        let active_chain = apply_claim(chain_type, active.claim).unwrap();
        assert_eq!(
            BranchId::for_height(&active_chain, BlockHeight::from_u32(nu8 + 6)),
            BranchId::Nu8
        );
        // Base ChainType::Mainnet remains untouched.
        assert_eq!(chain_type.activation_height(NetworkUpgrade::Nu8), None);
    }

    #[tokio::test]
    async fn v6_nu8_transaction_builds_and_reads_under_unscheduled_mainnet() {
        use crate::testutils::synthetic_wallet::{self, SyntheticWalletBuilder};

        // Build a real v6 NU8 transaction via RuntimeChainType with NU8 active.
        let mut wallet =
            SyntheticWalletBuilder::new(zingo_test_vectors::seeds::HOSPITAL_MUSEUM_SEED)
                .ironwood_note(100_000)
                .build();
        let nu8_chain = RuntimeChainType::with_upgrade_activation(
            wallet.chain_type(),
            NetworkUpgrade::Nu8,
            BlockHeight::from_u32(1),
        );
        let proposal = wallet
            .create_send_all_proposal_on_chain(
                synthetic_wallet::external_zcash_address(zcash_protocol::PoolType::ORCHARD),
                None,
                zip32::AccountId::ZERO,
                nu8_chain,
            )
            .expect("NU8 send-all proposes cleanly");
        let txids = wallet
            .calculate_transactions_on_chain(proposal, zip32::AccountId::ZERO, nu8_chain, true)
            .await
            .expect("NU8 v6 transaction builds cleanly");
        let tx = wallet
            .wallet_transactions
            .get(&txids[0])
            .expect("built tx stored")
            .transaction();
        assert_eq!(tx.version(), TxVersion::V6);
        assert_eq!(tx.consensus_branch_id(), BranchId::Nu8);

        let mut raw = Vec::new();
        tx.write(&mut raw).expect("v6 NU8 tx serializes");

        // Now simulate cold-boot sync / TransactionRecord::read on ChainType::Mainnet
        // where Nu8 => None so BranchId::for_height returns BranchId::Nu7.
        let mainnet_height = BlockHeight::from_u32(4_000_000);
        let fallback_branch = BranchId::for_height(&ChainType::Mainnet, mainnet_height);
        assert_eq!(fallback_branch, BranchId::Nu7);

        let parsed = Transaction::read(&raw[..], fallback_branch)
            .expect("Transaction::read must parse v6 NU8 tx even when Mainnet passes Nu7");
        assert_eq!(parsed.txid(), tx.txid());
        assert_eq!(parsed.version(), TxVersion::V6);
        assert_eq!(parsed.consensus_branch_id(), BranchId::Nu8);
    }

    #[cfg(feature = "nym")]
    #[tokio::test]
    async fn mixnet_policy_fails_closed_without_nakednet_rpc_and_nakednet_unattached_is_unproxied() {
        use crate::mixnet::{MixnetNotReady, TransmitPolicy};
        use crate::testutils::mock_indexer::{MockChain, MockNet};

        let heights = crate::testutils::mock_activation_heights_with(|era| {
            era.set_nu6_3(Some(100)).set_nu7(None)
        });
        let mut net = MockNet::launch_with(MockChain::with_activation_heights(heights)).await;
        let mut client = net
            .client(zingo_test_vectors::seeds::HOSPITAL_MUSEUM_SEED, None)
            .await;

        // Clear the mock test slot so the client exercises the unattached
        // ground state under Mixnet policy.
        *client.mixnet_slot.lock().expect("mixnet slot mutex") =
            crate::mixnet::MixnetSlot::Unattached;
        assert_eq!(client.transmit_policy(), TransmitPolicy::Mixnet);
        assert!(client.is_mixnet_or_proxied());

        let before = net.chain.read().await.serve_counts().reply_bytes;
        let err = client
            .resolve_send_network_for_allowlist(&[NetworkUpgrade::Nu7], true)
            .await
            .expect_err("Mixnet policy with Unattached slot must fail closed");
        assert_eq!(err, RpcUpgradeError::MixnetNotReady(MixnetNotReady::Unattached));
        let after = net.chain.read().await.serve_counts().reply_bytes;
        assert_eq!(
            before, after,
            "Mixnet policy with Unattached slot must issue zero nakednet RPCs"
        );

        // SwitchedOff under Mixnet policy also fails closed with zero nakednet RPCs.
        client.disable_mixnet().await;
        let err = client
            .resolve_send_network_for_allowlist(&[NetworkUpgrade::Nu7], true)
            .await
            .expect_err("Mixnet policy with SwitchedOff slot must fail closed");
        assert_eq!(err, RpcUpgradeError::MixnetNotReady(MixnetNotReady::Unattached));
        let after_off = net.chain.read().await.serve_counts().reply_bytes;
        assert_eq!(
            before, after_off,
            "Mixnet policy with SwitchedOff slot must issue zero nakednet RPCs"
        );

        // Nakednet policy with Unattached or SwitchedOff slot is NOT proxied,
        // restoring public operator quorum for Nakednet users in nym builds.
        client.set_transmit_policy(TransmitPolicy::Nakednet);
        assert!(!client.is_mixnet_or_proxied());
        *client.mixnet_slot.lock().expect("mixnet slot mutex") =
            crate::mixnet::MixnetSlot::Unattached;
        assert!(!client.is_mixnet_or_proxied());
    }
}

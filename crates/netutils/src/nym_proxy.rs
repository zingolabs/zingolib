//! Embedded Nym SOCKS5 proxy for routing gRPC traffic through the Nym mixnet.
//!
//! This module wraps the nym-sdk `Socks5MixnetClient` lifecycle and provides
//! auto-discovery of public exit gateways (network requesters). It is gated
//! on the `nym` feature, whose dependencies resolve only in this crate's own
//! lockfile, never the parent workspace's, because nym-sdk's transitive
//! graph requires `crypto-common ^0.2`, which cannot coexist with the parent
//! workspace's `crypto-common =0.2.0-rc.1` pin. See
//! `zingo-adrs zingolib/0011`.
//!
//! # Architecture
//!
//! The Nym mixnet fragments traffic into Sphinx packets, shuffles them
//! through a three-layer mix network, and reassembles at an exit gateway.
//! The exit gateway runs a "network requester" service that makes the actual
//! TCP connections to the target server on behalf of the client.
//!
//! [`NymProxy`] embeds an in-process SOCKS5 proxy that connects to the
//! mixnet and listens on a localhost port. A consumer routes gRPC (or any
//! TCP) traffic through that local SOCKS5 address. The wallet-side transport
//! that dials it lives in the main workspace and needs only a SOCKS5 client,
//! not this nym-sdk stack.
#![forbid(unsafe_code)]

use std::net::{IpAddr, Ipv4Addr, SocketAddr};

use crate::diag::{NetOpFailure, NetOpStage};
use nym_sdk::mixnet;
use nym_sdk::mixnet::{MixnetClientBuilder, Socks5, Socks5MixnetClient};
use nym_validator_client::models::described::v2;

use crate::error::NymProxyError;
use crate::exit;
use crate::mixnet_connect::seeded_shuffle;

/// Default Nym API URL for mainnet.
const DEFAULT_NYM_API_URL: &str = "https://validator.nymtech.net/api/";

use crate::time::{DISCOVERY_TIMEOUT, PER_ATTEMPT_CONNECT_TIMEOUT};

/// Embedded Nym SOCKS5 proxy that routes traffic through the Nym mixnet.
///
/// Manages the lifecycle of an in-process Nym SOCKS5 client connected to a
/// public exit gateway. The proxy listens on a localhost port.
pub struct NymProxy {
    client: Socks5MixnetClient,
    /// The loopback address this proxy told the mixnet client to bind, which
    /// is the address it announces to every caller.
    socks5_addr: SocketAddr,
    exit_node: exit::ExitNodeId,
}

impl NymProxy {
    /// - Binds a fresh loopback port.
    /// - Connects a mixnet client to `exit_node` over the network.
    pub async fn bind(exit_node: exit::ExitNodeId) -> Result<Self, NymProxyError> {
        if mixnet::Recipient::try_from_base58_string(exit_node.as_str()).is_err() {
            return Err(NymProxyError::MalformedExitNode);
        }
        let target = short_exit_node_name(&exit_node);
        match tokio::time::timeout(PER_ATTEMPT_CONNECT_TIMEOUT, Self::connect(exit_node)).await {
            Ok(Ok(proxy)) => Ok(proxy),
            Ok(Err(error)) => Err(exit_node_bind_error(&error, &target)),
            Err(_elapsed) => Err(exit_node_bind_error(
                &NymProxyError::AttemptTimeout(PER_ATTEMPT_CONNECT_TIMEOUT.as_secs()),
                &target,
            )),
        }
    }

    /// The Exit Nodes the Nym directory currently advertises, for
    /// callers that assign exits themselves (the pool discovery's
    /// uniform sampling without replacement, ADR 0029).
    pub async fn discover_exit_nodes() -> Result<Vec<exit::ExitNodeId>, NymProxyError> {
        Self::discover_exit_nodes_at(DEFAULT_NYM_API_URL).await
    }

    async fn connect(exit_node: exit::ExitNodeId) -> Result<Self, NymProxyError> {
        let socks5_cfg = Socks5::new(exit_node.as_str());
        let socks5_addr = SocketAddr::new(
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            Self::find_available_port()?,
        );
        let client = MixnetClientBuilder::new_ephemeral()
            .socks5_config(Socks5 {
                bind_address: socks5_addr,
                ..socks5_cfg
            })
            .build()
            .map_err(|e| NymProxyError::Build(Box::new(e)))?
            .connect_to_mixnet_via_socks5()
            .await
            .map_err(|e| NymProxyError::Connect(Box::new(e)))?;
        Ok(Self {
            client,
            socks5_addr,
            exit_node,
        })
    }

    /// The Exit Node identity this transport bound.
    pub fn exit_node(&self) -> &exit::ExitNodeId {
        &self.exit_node
    }

    /// The local SOCKS5 proxy address, the loopback socket address this proxy
    /// listens on.
    pub fn socks5_addr(&self) -> SocketAddr {
        self.socks5_addr
    }

    /// The local bind port the SOCKS5 proxy listens on.
    pub fn bind_port(&self) -> u16 {
        self.socks5_addr.port()
    }

    /// Verify that a TCP connection can be established through this proxy to
    /// the given target host and port.
    ///
    /// Opens a SOCKS5 tunnel to the target, verifying end-to-end reachability
    /// through the Nym mixnet. The connection is dropped immediately after
    /// success.
    pub async fn check_connectivity(
        &self,
        target_host: &str,
        target_port: u16,
    ) -> Result<(), NymProxyError> {
        let _stream =
            tokio_socks::tcp::Socks5Stream::connect(self.socks5_addr(), (target_host, target_port))
                .await
                .map_err(|e| NymProxyError::ConnectivityCheck(e.to_string()))?;
        Ok(())
    }

    /// Disconnect from the Nym mixnet and stop the local SOCKS5 proxy.
    pub async fn disconnect(self) {
        self.client.disconnect().await;
    }

    /// - Binds a loopback port and releases it, so another process can claim
    ///   the port before the mixnet client binds it.
    fn find_available_port() -> Result<u16, NymProxyError> {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").map_err(|e| {
            NymProxyError::DiscoveryApi(format!("failed to find available port: {e}"))
        })?;
        let port = listener
            .local_addr()
            .map_err(|e| NymProxyError::DiscoveryApi(format!("failed to get port: {e}")))?
            .port();
        drop(listener);
        Ok(port)
    }

    /// Query the Nym API for active exit gateways running a network requester.
    ///
    /// Returns addresses shuffled for load distribution
    /// ([`seeded_shuffle`] on [`time_entropy_seed`], see its docs for why
    /// this is deliberately not cryptographic randomness). Callers should try
    /// multiple entries since individual gateways may be offline.
    async fn discover_exit_nodes_at(
        nym_api_url: &str,
    ) -> Result<Vec<exit::ExitNodeId>, NymProxyError> {
        use nym_validator_client::nym_api::NymApiClientExt as _;

        let api_client = nym_http_api_client::Client::builder(nym_api_url)
            .map_err(|e| NymProxyError::DiscoveryApi(e.to_string()))?
            .build()
            .map_err(|e| NymProxyError::DiscoveryApi(e.to_string()))?;

        let described_nodes =
            tokio::time::timeout(DISCOVERY_TIMEOUT, api_client.get_all_described_nodes_v2())
                .await
                .map_err(|_| {
                    NymProxyError::DiscoveryApi(format!(
                        "discovery timed out after {}s",
                        DISCOVERY_TIMEOUT.as_secs()
                    ))
                })?
                .map_err(|e| NymProxyError::DiscoveryApi(e.to_string()))?;

        let mut exit_nodes: Vec<exit::ExitNodeId> =
            described_nodes.iter().filter_map(declared_exit).collect();

        if exit_nodes.is_empty() {
            return Err(NymProxyError::NoExitNode);
        }

        seeded_shuffle(&mut exit_nodes, time_entropy_seed());
        Ok(exit_nodes)
    }
}

fn declared_exit(node: &v2::NymNodeDescriptionV2) -> Option<exit::ExitNodeId> {
    node.description
        .network_requester
        .as_ref()
        .filter(|_| node.description.declared_role.exit_nr)
        .and_then(|requester| exit::ExitNodeId::parse(&requester.address).ok())
}

/// The producer classifier for one raced connect pull: a pure, total match
/// from the pull's [`NymProxyError`] to its taxonomy stage
/// (`docs/agents/net-diag-design.md`). Classification lives at this seam
/// because this crate owns the error type. The match covers every variant,
/// but per pull only the port draw ([`NymProxyError::DiscoveryApi`]), the
/// client construction, the mixnet registration, and the per-attempt
/// timeout actually occur.
fn exit_node_attempt_stage(error: &NymProxyError) -> NetOpStage {
    match error {
        // Client construction, the local port draw, discovery, and an
        // exclusion-emptied draw all fail before this pull touches the
        // network.
        NymProxyError::Build(_)
        | NymProxyError::DiscoveryApi(_)
        | NymProxyError::NoExitNode
        | NymProxyError::MalformedExitNode => NetOpStage::RouteResolution,
        NymProxyError::Connect(_) => NetOpStage::RemoteConnect,
        NymProxyError::ExitNodeBind(failure) => failure.stage.clone(),
        NymProxyError::ConnectivityCheck(_) => NetOpStage::TunnelTransport,
        NymProxyError::AttemptTimeout(secs) => NetOpStage::TimedOut {
            after_ms: secs * 1000,
        },
    }
}

/// One pull's typed failure record: the classified stage, the shortened
/// Exit Node name as the target, and the error's cause chain captured layer
/// by layer.
fn exit_node_attempt_failure(error: &NymProxyError, target: &str) -> NetOpFailure {
    NetOpFailure::from_error(exit_node_attempt_stage(error), target, error)
}

fn exit_node_bind_error(error: &NymProxyError, target: &str) -> NymProxyError {
    NymProxyError::ExitNodeBind(exit_node_attempt_failure(error, target))
}

fn short_exit_node_name(exit_node: &exit::ExitNodeId) -> String {
    let address = exit_node.as_str();
    if address.chars().count() > LONGEST_UNSHORTENED_NAME {
        let head: String = address.chars().take(SHORTENED_NAME_HEAD).collect();
        format!("{head}…")
    } else {
        address.to_string()
    }
}

const LONGEST_UNSHORTENED_NAME: usize = 15;

const SHORTENED_NAME_HEAD: usize = 12;

/// The entropy source for Exit Node shuffling: a hash of the current time.
/// The one effect feeding the pure [`seeded_shuffle`].
fn time_entropy_seed() -> u64 {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};
    use std::time::SystemTime;

    let mut hasher = DefaultHasher::new();
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .hash(&mut hasher);
    hasher.finish()
}

#[cfg(test)]
mod closed_input_channel;

#[cfg(test)]
mod tests {
    use super::*;

    // The shuffling and retry-engine logic is tested in `mixnet_connect`,
    // where the tests call the REAL functions in the default build; the
    // earlier copies of that logic here tested a transcription of the
    // expression, not the code.

    #[tokio::test]
    async fn bind_refuses_an_identity_that_is_not_a_nym_address() {
        let refused = NymProxy::bind(exit::ExitNodeId::from("exit-alpha")).await;
        assert!(matches!(refused, Err(NymProxyError::MalformedExitNode)));
    }

    #[test]
    fn find_available_port_returns_nonzero() {
        let port = NymProxy::find_available_port().expect("find_available_port");
        assert!(port > 0);
    }

    /// HYPOTHESIS: the proxy announces the socket address it listens on, so
    /// no caller ever parses an address out of text; falsified if
    /// [`NymProxy::socks5_addr`] returns anything other than a
    /// [`SocketAddr`].
    #[test]
    fn the_proxy_announces_a_typed_socket_address() {
        let announce: fn(&NymProxy) -> SocketAddr = NymProxy::socks5_addr;
        let _ = announce;
    }

    const DESCRIBED_EXIT_NODE: &str = include_str!("nym_proxy/described_exit_node.json");

    #[test]
    fn only_a_node_declaring_the_exit_role_yields_an_exit_node() -> Result<(), serde_json::Error> {
        let exit_node: v2::NymNodeDescriptionV2 = serde_json::from_str(DESCRIBED_EXIT_NODE)?;

        let served = declared_exit(&exit_node);
        assert!(served.is_some(), "the fixture declares the exit role");
        assert_eq!(
            served.as_ref().map(exit::ExitNodeId::as_str),
            exit_node
                .description
                .network_requester
                .as_ref()
                .map(|requester| requester.address.as_str()),
            "a declared exit yields its requester's address"
        );

        let mut mixing_only = exit_node.clone();
        mixing_only.description.declared_role.exit_nr = false;
        assert_eq!(
            declared_exit(&mixing_only),
            None,
            "the same node without the exit role publishes an address it does not serve"
        );

        let mut blank = exit_node.clone();
        if let Some(requester) = blank.description.network_requester.as_mut() {
            requester.address.clear();
        }
        assert_eq!(
            declared_exit(&blank),
            None,
            "a blank address names no Exit Node"
        );

        let mut without_requester = exit_node;
        without_requester.description.network_requester = None;
        assert_eq!(
            declared_exit(&without_requester),
            None,
            "a declared exit without a requester has no address to bind"
        );
        Ok(())
    }

    #[test]
    fn long_exit_node_names_are_shortened_for_the_summary() {
        const ELLIPSIS: usize = 1;
        const FULL_ADDRESS_LENGTH: usize = 200;
        let long = exit::ExitNodeId::from("a".repeat(FULL_ADDRESS_LENGTH).as_str());
        let shortened = short_exit_node_name(&long);
        assert_eq!(shortened.chars().count(), SHORTENED_NAME_HEAD + ELLIPSIS);
        assert!(shortened.ends_with('…'));
        assert_eq!(
            short_exit_node_name(&exit::ExitNodeId::from("short")),
            "short"
        );
    }

    /// The per-pull classifier is a pure, total match (issue #2562): the
    /// constructible variants pin their stages, the timeout carries its
    /// bound in milliseconds, and the record captures the target and the
    /// cause chain.
    #[test]
    fn exit_node_attempt_failures_classify_stage_target_and_chain() {
        let timeout = NymProxyError::AttemptTimeout(PER_ATTEMPT_CONNECT_TIMEOUT.as_secs());
        let failure = exit_node_attempt_failure(&timeout, "Emq7Gc3PLdp…");
        assert_eq!(
            failure.stage,
            NetOpStage::TimedOut {
                after_ms: PER_ATTEMPT_CONNECT_TIMEOUT.as_secs() * 1000
            }
        );
        assert_eq!(failure.target, "Emq7Gc3PLdp…");
        assert_eq!(failure.cause_chain, vec![timeout.to_string()]);

        // The port draw fails before the arm touches the network.
        let port_draw =
            NymProxyError::DiscoveryApi("failed to find available port: denied".to_string());
        assert_eq!(
            exit_node_attempt_stage(&port_draw),
            NetOpStage::RouteResolution
        );
        let tunnel = NymProxyError::ConnectivityCheck("no data".to_string());
        assert_eq!(
            exit_node_attempt_stage(&tunnel),
            NetOpStage::TunnelTransport
        );
    }

    #[test]
    fn a_failed_bind_carries_its_typed_record() {
        const TARGET: &str = "Emq7Gc3PLdp…";
        let timeout = NymProxyError::AttemptTimeout(PER_ATTEMPT_CONNECT_TIMEOUT.as_secs());
        match exit_node_bind_error(&timeout, TARGET) {
            NymProxyError::ExitNodeBind(failure) => {
                assert_eq!(failure, exit_node_attempt_failure(&timeout, TARGET));
            }
            other => panic!("a failed bind is ExitNodeBind, got {other:?}"),
        }
    }

    // Integration tests below require a live Nym network. Run with:
    //   cargo test --package zl-netutils --features nym -- --ignored

    async fn live_proxy() -> Result<NymProxy, NymProxyError> {
        let exit_node = NymProxy::discover_exit_nodes()
            .await?
            .into_iter()
            .next()
            .ok_or(NymProxyError::NoExitNode)?;
        NymProxy::bind(exit_node).await
    }

    /// Start the embedded proxy and verify it reports a valid localhost address.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "requires live Nym network"]
    async fn nym_proxy_starts_and_reports_address() -> Result<(), NymProxyError> {
        let proxy = live_proxy().await?;
        let addr = proxy.socks5_addr();
        assert_eq!(
            addr.ip(),
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            "expected a loopback address, got {addr}"
        );
        assert!(addr.port() > 0, "port should be non-zero");
        assert_eq!(addr.port(), proxy.bind_port(), "one bound port, one report");
        proxy.disconnect().await;
        Ok(())
    }

    /// Start the proxy and verify a SOCKS5 TCP tunnel works end-to-end.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "requires live Nym network"]
    async fn nym_proxy_socks5_tunnel_works() -> Result<(), NymProxyError> {
        let proxy = live_proxy().await?;
        let stream = tokio_socks::tcp::Socks5Stream::connect(
            proxy.socks5_addr(),
            crate::default_indexer::MAINNET_DEFAULT_INDEXER.trim_start_matches("https://"),
        )
        .await
        .expect("SOCKS5 connect");

        drop(stream);
        proxy.disconnect().await;
        Ok(())
    }

    /// Start and disconnect cleanly with no panic.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "requires live Nym network"]
    async fn nym_proxy_disconnect_clean() -> Result<(), NymProxyError> {
        live_proxy().await?.disconnect().await;
        Ok(())
    }
}

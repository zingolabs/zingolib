//! TODO: Add Mod Description Here!

use std::convert::Infallible;
use std::future::Future;

use nonempty::NonEmpty;

use zcash_client_backend::data_api::wallet::TargetHeight;
use zcash_client_backend::proposal::{Proposal, ProposalError};
use zcash_client_backend::zip321::TransactionRequest;
use zcash_primitives::transaction::{TxId, fees::zip317};
use zcash_protocol::consensus::{BlockHeight, BranchId};
use zl_common::status::ConfirmationStatus;
use zl_netutils::Indexer as _;
use zl_netutils::lightwallet_protocol::RawTransaction;
use zl_netutils::request;

use crate::config::ChainType;
use crate::data::proposal::{OpReturnProposal, ZingoProposal};
use crate::lightclient::error::{LightClientError, SendError, TransmissionError};
use crate::lightclient::indexer_history::{
    AttemptKind, AttemptRoute, FailureKind, FaultDomain, IndexerAttempt, IndexerHistoryHandle,
    fault_domain, now_unix_secs,
};
use crate::lightclient::transmit::{
    TransmitFailed, TransmitProgressHandle, TransmitProgressScope, TransmitTarget,
    resilient_transmit,
};

/// Records one finished send attempt against `host` into the cross-session
/// history: route, elapsed time, and the sanitized failure category when it
/// failed, never the raw failure prose, which can embed the txid.
fn record_send_attempt(
    history: &IndexerHistoryHandle,
    host: &crate::destination::Host,
    route: AttemptRoute,
    started: std::time::Instant,
    outcome: &Result<String, zl_netutils::diag::NetOpFailure>,
    fault_domain: Option<FaultDomain>,
) {
    history.record(&IndexerAttempt {
        unix_secs: now_unix_secs(),
        host: host.clone(),
        route,
        kind: AttemptKind::Send,
        millis: started.elapsed().as_millis().try_into().unwrap_or(u64::MAX),
        fault_domain,
        outcome: match outcome {
            Ok(_) => Ok(()),
            Err(failure) => Err(FailureKind::classify(&failure.to_string())),
        },
    });
}

#[derive(Debug, thiserror::Error)]
#[error("{host}: {failure}")]
pub(crate) struct TransmitError {
    host: String,
    failure: zl_netutils::diag::NetOpFailure,
    reject: Option<zl_netutils::SendRejection>,
}

use crate::lightclient::{DEFAULT_REQUEST_TIMEOUT, LightClient};
use crate::wallet::LightWallet;
use crate::wallet::error::WalletError;
use crate::wallet::output::OutputRef;

/// Attestation of one transmitted transaction: the route the bytes
/// traveled, the endpoint that accepted them, and the transmission's
/// round-trip time. It rides the success value — not a log — the same
/// doctrine as the nym-gated `MixnetPriceFetch` price attestation
/// (ADR 0011), so every consumer of a send holds per-transaction
/// evidence of the route.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TransmitReport {
    /// The transmitted transaction.
    pub txid: TxId,
    /// The route the transaction traveled and the endpoint that accepted
    /// it.
    pub route: TransmitRoute,
    /// Wall-clock time from dispatching the transmission to its delivery
    /// confirmation, retries included.
    pub round_trip: std::time::Duration,
}

#[cfg(feature = "nym")]
pub(crate) fn resolve_transmit_route(
    has_indexer: bool,
    route: Result<crate::mixnet::MixnetRoute, crate::mixnet::MixnetNotReady>,
) -> Result<Option<zl_netutils::conduit::ConduitDial>, LightClientError> {
    use crate::mixnet::{MixnetNotReady, MixnetRoute};
    match (has_indexer, route) {
        // The guard rides out to the caller, which holds it for the send.
        (true, Ok(MixnetRoute::Mixnet(conduit))) => Ok(Some(conduit.dial())),
        (true, Ok(MixnetRoute::Nakednet)) => Ok(None),
        (false, Ok(_)) => Err(LightClientError::Offline),
        (false, Err(MixnetNotReady::Unattached)) => Err(LightClientError::Offline),
        (_, Err(e)) => Err(LightClientError::MixnetNotReady(e)),
    }
}

/// The route one transmitted transaction traveled (ADR 0011).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TransmitRoute {
    /// Direct submission to the Session Indexer.
    Nakednet {
        /// The Session Indexer's host.
        destination: String,
    },
    /// The Session Indexer reached through the local SOCKS5 tunnel
    /// endpoint.
    Mixnet {
        /// The Session Indexer's host.
        destination: String,
        /// The local SOCKS5 endpoint of the mixnet tunnel.
        via_socks5: String,
    },
}

/// ZIP 203: `nExpiryHeight` values at or above this threshold are
/// interpreted as a block time rather than a block height, so a
/// transaction's expiry height must stay strictly below it.
/// (`zcash_primitives` does not export the constant.)
pub(crate) const ZIP_203_EXPIRY_HEIGHT_THRESHOLD: u32 = 500_000_000;

/// Lifts a stored proposal's target height to the last height of the
/// consensus-branch epoch the wallet believes it is in, for offline signing.
///
/// The transaction built from a proposal expires at its target height plus
/// the delta of [`crate::wallet::expiry::tx_expiry_delta`], so the lift gives
/// it the longest expiry the epoch permits: it stays transmittable until the
/// next scheduled network upgrade. That is the outer limit for any pre-signed Zcash transaction:
/// the signature commits to the epoch's consensus branch ID, so no expiry
/// height can carry it past the upgrade. When the params schedule no
/// upgrade above the stored target, the cap is instead the highest target
/// whose expiry ZIP 203 can encode as a height.
///
/// The steps and their anchors are copied untouched, and the stored target
/// is never lowered.
fn retarget_for_offline_signing<NoteRef: Clone>(
    proposal: &Proposal<zip317::FeeRule, NoteRef>,
    chain_type: &ChainType,
) -> Result<Proposal<zip317::FeeRule, NoteRef>, ProposalError> {
    let stored_target = proposal.min_target_height();
    let epoch = BranchId::for_height(chain_type, stored_target.into());
    let cap = match epoch.height_bounds(chain_type) {
        Some((_, Some(next_activation))) => u32::from(next_activation) - 1,
        _ => {
            let highest_encodable = ZIP_203_EXPIRY_HEIGHT_THRESHOLD - 1;
            highest_encodable
                - crate::wallet::expiry::tx_expiry_delta(
                    chain_type,
                    BlockHeight::from_u32(highest_encodable),
                )
        }
    };
    let lifted_target = cap.max(u32::from(stored_target));
    Proposal::multi_step(
        proposal.fee_rule().clone(),
        TargetHeight::from(lifted_target),
        proposal.confirmations_policy(),
        proposal.steps().clone(),
    )
}

/// A gRPC indexer as a [`TransmitTarget`].
struct NakednetTarget(zl_netutils::GrpcIndexer);

impl NakednetTarget {
    fn failure(
        failure: &zl_netutils::SendTransactionError,
        host: &crate::destination::Host,
    ) -> zl_netutils::diag::NetOpFailure {
        zl_netutils::diag::NetOpFailure::from_error(
            zl_netutils::diag::NetOpStage::RemoteHttp,
            host,
            failure,
        )
    }
}

impl TransmitTarget for NakednetTarget {
    type Failure = zl_netutils::SendTransactionError;

    fn submit(
        &self,
        raw_tx: &[u8],
        height: u64,
    ) -> impl Future<Output = Result<String, zl_netutils::SendTransactionError>> + Send {
        let mut client = self.0.clone();
        let data = raw_tx.to_vec();
        async move {
            client
                .send_transaction(RawTransaction { data, height }, DEFAULT_REQUEST_TIMEOUT)
                .await
        }
    }

    fn knows_transaction(&self, txid: &TxId) -> impl Future<Output = bool> + Send {
        let mut client = self.0.clone();
        let hash = txid.as_ref().to_vec();
        async move {
            client
                .get_transaction(request::tx_filter(hash), DEFAULT_REQUEST_TIMEOUT)
                .await
                .is_ok()
        }
    }
}

/// A [`zl_netutils::Socks5Indexer`] is the mixnet [`TransmitTarget`]:
/// one Destination that submits and delivery-checks over its own tunnel,
/// running the same [`resilient_transmit`] policy as the nakednet wire.
#[cfg(feature = "nym")]
impl TransmitTarget for zl_netutils::Socks5Indexer {
    type Failure = zl_netutils::Socks5TransmitError;

    async fn submit(
        &self,
        raw_tx: &[u8],
        height: u64,
    ) -> Result<String, zl_netutils::Socks5TransmitError> {
        self.send_transaction(raw_tx, height).await
    }

    fn knows_transaction(&self, txid: &TxId) -> impl Future<Output = bool> + Send {
        let hash = txid.as_ref().to_vec();
        async move { self.transaction_known(&hash).await }
    }
}

/// The wire one Transmission's pulls travel.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Wire {
    /// Direct connections.
    Nakednet,
    /// The session's standing mixnet client.
    #[cfg(feature = "nym")]
    Mixnet { shared_socks5: std::net::SocketAddr },
    /// A test-attached slot whose arms submit over the mock indexer's channel.
    #[cfg(all(feature = "nym", any(test, feature = "testutils")))]
    MixnetOverMock { shared_socks5: std::net::SocketAddr },
}

impl Wire {
    fn attempt_route(self) -> AttemptRoute {
        match self {
            Wire::Nakednet => AttemptRoute::Nakednet,
            #[cfg(feature = "nym")]
            Wire::Mixnet { .. } => AttemptRoute::Mixnet,
            #[cfg(all(feature = "nym", any(test, feature = "testutils")))]
            Wire::MixnetOverMock { .. } => AttemptRoute::Mixnet,
        }
    }

    #[cfg_attr(not(feature = "nym"), allow(dead_code))]
    fn is_mixnet(self) -> bool {
        !matches!(self, Wire::Nakednet)
    }

    fn route_to(self, destination: &crate::destination::Host) -> TransmitRoute {
        match self {
            Wire::Nakednet => TransmitRoute::Nakednet {
                destination: destination.to_string(),
            },
            #[cfg(feature = "nym")]
            Wire::Mixnet { shared_socks5 } => TransmitRoute::Mixnet {
                destination: destination.to_string(),
                via_socks5: shared_socks5.to_string(),
            },
            #[cfg(all(feature = "nym", any(test, feature = "testutils")))]
            Wire::MixnetOverMock { shared_socks5 } => TransmitRoute::Mixnet {
                destination: destination.to_string(),
                via_socks5: shared_socks5.to_string(),
            },
        }
    }
}

/// The ambient state a transmission narrates through, records against, and paces itself by.
struct TransmitContext<'a> {
    progress: &'a TransmitProgressHandle,
    history: &'a IndexerHistoryHandle,
    retry_interval: std::time::Duration,
}

enum SessionTarget {
    Nakednet(NakednetTarget),
    #[cfg(feature = "nym")]
    Mixnet(zl_netutils::Socks5Indexer),
}

impl SessionTarget {
    #[cfg_attr(not(feature = "nym"), allow(unused_variables))]
    fn of(wire: Wire, indexer: zl_netutils::GrpcIndexer, indexer_uri: http::Uri) -> Self {
        match wire {
            Wire::Nakednet => SessionTarget::Nakednet(NakednetTarget(indexer)),
            #[cfg(feature = "nym")]
            Wire::Mixnet { shared_socks5 } => {
                SessionTarget::Mixnet(zl_netutils::Socks5Indexer::new(
                    shared_socks5,
                    indexer_uri,
                    DEFAULT_REQUEST_TIMEOUT,
                ))
            }
            #[cfg(all(feature = "nym", any(test, feature = "testutils")))]
            Wire::MixnetOverMock { .. } => SessionTarget::Nakednet(NakednetTarget(indexer)),
        }
    }
}

/// - Records one attempt against the Session Indexer in the session's history.
async fn transmit_one_transaction(
    wire: Wire,
    target: &SessionTarget,
    host: &crate::destination::Host,
    tx_bytes: &[u8],
    height: u64,
    txid: &TxId,
    context: &TransmitContext<'_>,
) -> Result<(String, TransmitRoute), TransmitError> {
    match target {
        SessionTarget::Nakednet(target) => {
            transmit_to(
                wire,
                host,
                target,
                NakednetTarget::failure,
                tx_bytes,
                height,
                txid,
                context,
            )
            .await
        }
        #[cfg(feature = "nym")]
        SessionTarget::Mixnet(target) => {
            transmit_to(
                wire,
                host,
                target,
                |error, host| crate::mixnet::socks5_transmit_failure(error, host),
                tx_bytes,
                height,
                txid,
                context,
            )
            .await
        }
    }
}

/// - Records the attempt in the session's indexer history.
#[allow(clippy::too_many_arguments)]
async fn transmit_to<T, F>(
    wire: Wire,
    host: &crate::destination::Host,
    target: &T,
    describe_failure: F,
    tx_bytes: &[u8],
    height: u64,
    txid: &TxId,
    context: &TransmitContext<'_>,
) -> Result<(String, TransmitRoute), TransmitError>
where
    T: TransmitTarget + Sync,
    F: Fn(&T::Failure, &crate::destination::Host) -> zl_netutils::diag::NetOpFailure,
{
    let started = std::time::Instant::now();
    let (outcome, reject) = match resilient_transmit(
        target,
        tx_bytes,
        height,
        txid,
        move |_| tokio::time::sleep(context.retry_interval),
        |event| context.progress.set(format!("destination {host}: {event}")),
    )
    .await
    {
        Ok(server_txid) => (Ok(server_txid), None),
        Err(TransmitFailed { failure, rejection }) => {
            (Err(describe_failure(&failure, host)), rejection)
        }
    };
    record_send_attempt(
        context.history,
        host,
        wire.attempt_route(),
        started,
        &outcome,
        outcome
            .as_ref()
            .err()
            .map(|failure| fault_domain(&failure.stage)),
    );
    match outcome {
        Ok(server_txid) => Ok((server_txid, wire.route_to(host))),
        Err(failure) => Err(TransmitError {
            host: host.to_string(),
            failure,
            reject,
        }),
    }
}

fn fail_unsent(wallet: &mut LightWallet, calculated_txids: &NonEmpty<TxId>, from: usize) {
    let unsent: Vec<TxId> = calculated_txids.iter().skip(from).copied().collect();
    pepper_sync::set_transactions_failed(&mut wallet.wallet_transactions, unsent);
    wallet.truncate_failed_refund_addresses();
    wallet.save_required = true;
}

impl LightClient {
    async fn send(
        &mut self,
        proposal: Proposal<zip317::FeeRule, OutputRef>,
        sending_account: zip32::AccountId,
    ) -> Result<NonEmpty<TransmitReport>, LightClientError> {
        self.preflight_transmit()?;
        let indexerless = !self.network.is_online();
        let mut wallet = self.wallet().write().await;
        // An Indexerless calculation cannot trust the wallet's stale chain
        // view for an ordinary tip-plus-delta expiry, so it takes the
        // epoch-limit retarget the offline-signing flow uses (issue #2455).
        let proposal = if indexerless {
            let chain_type = wallet.chain_type();
            retarget_for_offline_signing(&proposal, &chain_type)
                .map_err(SendError::RetargetError)?
        } else {
            proposal
        };
        let highest_refund_address_index = wallet.highest_refund_address_index();
        let calculated_txids = wallet
            .calculate_transactions(proposal, sending_account)
            .await
            .map_err(|e| {
                wallet.truncate_refund_addresses(highest_refund_address_index);

                SendError::CalculateSendError(e)
            })?;
        drop(wallet);

        self.transmit_transactions(calculated_txids).await
    }

    async fn shield(
        &mut self,
        proposal: Proposal<zip317::FeeRule, Infallible>,
        shielding_account: zip32::AccountId,
    ) -> Result<NonEmpty<TransmitReport>, LightClientError> {
        let calculated_txids = self
            .wallet()
            .write()
            .await
            .calculate_transactions(proposal, shielding_account)
            .await
            .map_err(SendError::CalculateShieldError)?;

        self.transmit_transactions(calculated_txids).await
    }

    /// Creates and transmits transactions from a stored proposal.
    ///
    /// If sync was running prior to creating a send proposal, sync will have
    /// been paused. If `resume_sync` is `true`, the engine is restored to
    /// the mode it held before the proposal was created, so a pause the
    /// caller established before proposing is preserved, not overridden. If
    /// `false`, the engine stays paused for the caller to resume.
    pub async fn send_stored_proposal(
        &mut self,
        resume_sync: bool,
    ) -> Result<NonEmpty<TxId>, LightClientError> {
        self.require_indexer()?;
        let opt_proposal = self.wallet().write().await.take_proposal();
        if let Some(proposal) = opt_proposal {
            let reports = match proposal {
                ZingoProposal::Send {
                    proposal,
                    sending_account,
                } => self.send(proposal, sending_account).await,
                ZingoProposal::Shield {
                    proposal,
                    shielding_account,
                } => self.shield(proposal, shielding_account).await,
                ZingoProposal::OpReturn(proposal) => self.send_op_return(proposal).await,
            };

            self.release_proposal_pause(resume_sync);

            reports.map(|reports| reports.map(|report| report.txid))
        } else {
            Err(SendError::NoStoredProposal.into())
        }
    }

    /// Calculates (signs) transactions from the stored proposal without an
    /// Indexer, the offline-signing half of the Indexerless capability set
    /// (ADR 0006). The stored proposal is consumed, exactly as
    /// [`Self::send_stored_proposal`] consumes it, and the signed
    /// transactions land in the wallet with `Calculated` status. Transmit
    /// them with [`Self::transmit_calculated`] once an Indexer is
    /// configured.
    ///
    /// When the client is Indexerless, the stored proposal is first
    /// retargeted: its target height is lifted to the last height of the
    /// consensus-branch epoch the wallet believes it is in, so the built
    /// transaction carries the longest expiry that epoch permits. It stays
    /// transmittable until the next scheduled network upgrade, the outer
    /// limit for any pre-signed Zcash transaction, whose signature commits
    /// to the epoch's consensus branch ID, and a stale offline chain view
    /// cannot expire it before an Indexer is available (issue #2455). An
    /// Indexer-connected calculation keeps the proposal's ordinary expiry,
    /// [`crate::wallet::expiry::tx_expiry_delta`] blocks past the target:
    /// connected callers are expected to transmit promptly.
    pub async fn calculate_stored_proposal(&mut self) -> Result<NonEmpty<TxId>, LightClientError> {
        let indexerless = !self.network.is_online();
        let mut wallet = self.wallet().write().await;
        let opt_proposal = wallet.take_proposal();
        let Some(proposal) = opt_proposal else {
            return Err(SendError::NoStoredProposal.into());
        };
        let chain_type = wallet.chain_type();
        let result = match proposal {
            ZingoProposal::Send {
                proposal,
                sending_account,
            } => {
                let retargeted = if indexerless {
                    retarget_for_offline_signing(&proposal, &chain_type)
                        .map_err(SendError::RetargetError)
                } else {
                    Ok(proposal)
                };
                match retargeted {
                    Ok(proposal) => wallet
                        .calculate_transactions(proposal, sending_account)
                        .await
                        .map_err(SendError::CalculateSendError),
                    Err(e) => Err(e),
                }
            }
            ZingoProposal::Shield {
                proposal,
                shielding_account,
            } => {
                let retargeted = if indexerless {
                    retarget_for_offline_signing(&proposal, &chain_type)
                        .map_err(SendError::RetargetError)
                } else {
                    Ok(proposal)
                };
                match retargeted {
                    Ok(proposal) => wallet
                        .calculate_transactions(proposal, shielding_account)
                        .await
                        .map_err(SendError::CalculateShieldError),
                    Err(e) => Err(e),
                }
            }
            ZingoProposal::OpReturn(proposal) => {
                wallet.store_proposal(ZingoProposal::OpReturn(proposal));
                return Err(SendError::OpReturnNotCalculable.into());
            }
        };
        drop(wallet);
        // The proposal is consumed on every path above, so its pause
        // has nothing left to guard; the engine returns to its prior mode.
        self.release_proposal_pause(true);
        result.map_err(LightClientError::from)
    }

    /// Pre-flights the transmission route without transmitting, so a route
    /// that would refuse is caught before any transaction is built and no
    /// freshly Calculated transaction is stranded. The same resolution
    /// [`Self::transmit_transactions`] performs for real: nakednet demands
    /// the configured indexer, and an Indexerless session passes only with
    /// a ready mixnet (ruling 2026-07-29).
    fn preflight_transmit(&self) -> Result<(), LightClientError> {
        #[cfg(feature = "nym")]
        {
            resolve_transmit_route(self.network.is_online(), self.send_route()).map(|_| ())
        }
        #[cfg(not(feature = "nym"))]
        {
            self.require_indexer().map(|_| ())
        }
    }

    /// Transmits previously calculated transactions to the Indexer, in the
    /// given order, the transmission half of the offline-signing flow.
    /// Requires an Indexer. An Indexerless attempt fails with
    /// [`LightClientError::Offline`] and the Calculated transactions remain
    /// in the wallet, ready to transmit once connected.
    pub async fn transmit_calculated(
        &mut self,
        calculated_txids: NonEmpty<TxId>,
    ) -> Result<NonEmpty<TxId>, LightClientError> {
        self.transmit_transactions(calculated_txids)
            .await
            .map(|reports| reports.map(|report| report.txid))
    }

    /// Proposes and transmits transactions from a transaction request skipping proposal confirmation.
    ///
    /// If sync is running, it is paused before creating the send proposal.
    /// If `resume_sync` is `true`, the engine is restored to its prior mode
    /// after the send, on every exit path. If `false`, it stays paused for
    /// the caller to resume.
    pub async fn quick_send(
        &mut self,
        request: TransactionRequest,
        account_id: zip32::AccountId,
        resume_sync: bool,
    ) -> Result<NonEmpty<TxId>, LightClientError> {
        self.quick_send_reported(request, account_id, resume_sync)
            .await
            .map(|reports| reports.map(|report| report.txid))
    }

    /// [`Self::quick_send`] with the transmission attested: each
    /// transaction's [`TransmitReport`] carries the route it traveled, the
    /// endpoint that accepted it, and the transmission's round-trip time.
    pub async fn quick_send_reported(
        &mut self,
        request: TransactionRequest,
        account_id: zip32::AccountId,
        resume_sync: bool,
    ) -> Result<NonEmpty<TransmitReport>, LightClientError> {
        // Proposing is an Indexerless capability; only the calculate/transmit
        // stage below demands a connection.
        let guard = self.pause_sync_scoped().ok();
        let proposal_result = self
            .wallet()
            .write()
            .await
            .create_send_proposal(request, account_id)
            .map_err(SendError::ProposeSendError);
        let reports = match proposal_result {
            Ok(proposal) => self.send(proposal, account_id).await,
            Err(e) => Err(e.into()),
        };
        if let Some(guard) = guard
            && !resume_sync
        {
            guard.disarm();
        }

        reports
    }

    /// Proposes and transmits an OP_RETURN send skipping proposal
    /// confirmation. See [`Self::propose_send_with_op_return`] for the
    /// proposal and [`OpReturnProposal`] for the two transactions.
    ///
    /// If sync is running, it is paused before creating the proposal. If
    /// `resume_sync` is `true`, the engine is restored to its prior mode
    /// after the send. If `false`, it stays paused for the caller to
    /// resume.
    ///
    /// Returns the transmit reports for both transactions, deshield first.
    pub async fn quick_send_with_op_return(
        &mut self,
        recipient: &str,
        amount: zcash_protocol::value::Zatoshis,
        data: crate::wallet::transparent::OpReturnData,
        account_id: zip32::AccountId,
        resume_sync: bool,
    ) -> Result<NonEmpty<TransmitReport>, LightClientError> {
        let guard = self.pause_sync_scoped().ok();
        let reports = match self
            .create_op_return_proposal(recipient, amount, data, account_id)
            .await
        {
            Ok(proposal) => self.send_op_return(proposal).await,
            Err(e) => Err(e),
        };
        if let Some(guard) = guard
            && !resume_sync
        {
            guard.disarm();
        }

        reports
    }

    /// Reserves the source address of `proposal`, transmits its deshield,
    /// then builds and transmits the OP_RETURN send that spends it.
    ///
    /// The source address must still be the next unreserved Refund-scope
    /// address. If another send reserved it after the proposal was made,
    /// the proposal is stale and is refused. A deshield that fails before
    /// transmission releases the reservation.
    ///
    /// If a step fails after the deshield is transmitted, the error is
    /// [`SendError::OpReturnAfterDeshield`]. It names the deshield txid.
    /// If the OP_RETURN transaction was not built, the proposal is stored
    /// again with that txid and the next `send_stored_proposal` resumes
    /// from the OP_RETURN step. If it was built, it stays in the wallet
    /// with `Calculated` status and the error names its txid.
    ///
    /// A proposal that carries a deshield txid skips the reservation and
    /// the deshield.
    ///
    /// Returns the transmit reports for both transactions, deshield first.
    /// A resumed send returns the OP_RETURN report only.
    async fn send_op_return(
        &mut self,
        proposal: OpReturnProposal,
    ) -> Result<NonEmpty<TransmitReport>, LightClientError> {
        let account = proposal.sending_account();

        let (deshield_reports, deshield_txid) = match proposal.deshield_txid() {
            Some(txid) => (None, txid),
            None => {
                let highest_before = {
                    let mut wallet = self.wallet().write().await;
                    let (next_id, next_address) = wallet
                        .derive_refund_addresses(1, account)
                        .map_err(|e| SendError::OpReturn(WalletError::from(e)))?[0];
                    if next_id != proposal.source_address_id()
                        || next_address != *proposal.source_address()
                    {
                        return Err(SendError::OpReturnSourceAddressStale.into());
                    }
                    let highest_before = wallet.highest_refund_address_index();
                    wallet
                        .generate_refund_addresses(1, account)
                        .map_err(|e| SendError::OpReturn(WalletError::from(e)))?;
                    highest_before
                };

                match self.send(proposal.deshield().clone(), account).await {
                    Ok(reports) => {
                        let txid = reports.first().txid;
                        (Some(reports), txid)
                    }
                    Err(e) => {
                        let transmitted = matches!(
                            e,
                            LightClientError::SendError(SendError::TransmissionError(_))
                        );
                        if !transmitted {
                            self.wallet()
                                .write()
                                .await
                                .truncate_refund_addresses(highest_before);
                        }
                        return Err(e);
                    }
                }
            }
        };

        let op_return_txid = {
            let mut wallet = self.wallet().write().await;
            let built = wallet
                .get_migration_heights()
                .map_err(SendError::OpReturn)
                .and_then(|heights| {
                    heights
                        .map(|(target, _)| target)
                        .ok_or(SendError::OpReturn(WalletError::NoSyncData))
                })
                .and_then(|target_height| {
                    wallet
                        .find_transparent_output(deshield_txid, proposal.source_address())
                        .map(|(outpoint, txout)| (outpoint, txout, target_height))
                        .map_err(SendError::OpReturn)
                })
                .and_then(|(source_outpoint, source_txout, target_height)| {
                    wallet
                        .build_op_return_send(
                            account,
                            proposal.source_address_id(),
                            source_outpoint,
                            source_txout,
                            proposal.recipient(),
                            proposal.amount(),
                            proposal.data(),
                            target_height,
                        )
                        .map_err(SendError::OpReturn)
                });
            match built {
                Ok(txid) => txid,
                Err(e) => {
                    wallet.store_proposal(ZingoProposal::OpReturn(
                        proposal.with_deshield_txid(deshield_txid),
                    ));
                    return Err(SendError::OpReturnAfterDeshield {
                        deshield_txid,
                        op_return_txid: None,
                        source: Box::new(e.into()),
                    }
                    .into());
                }
            }
        };

        let op_return_reports = self
            .transmit_transactions(NonEmpty::new(op_return_txid))
            .await
            .map_err(|e| SendError::OpReturnAfterDeshield {
                deshield_txid,
                op_return_txid: Some(op_return_txid),
                source: Box::new(e),
            })?;

        Ok(match deshield_reports {
            Some(mut reports) => {
                for report in op_return_reports {
                    reports.push(report);
                }
                reports
            }
            None => op_return_reports,
        })
    }

    /// Shields all transparent funds skipping proposal confirmation. The
    /// sync engine is paused before the proposal's wallet reads and
    /// restored to its prior mode when the call returns. The shield path
    /// previously proposed, built, and stored transactions under a running
    /// engine.
    pub async fn quick_shield(
        &mut self,
        account_id: zip32::AccountId,
    ) -> Result<NonEmpty<TxId>, LightClientError> {
        // Proposing is an Indexerless capability; only the calculate/transmit
        // stage below demands a connection.
        let _guard = self.pause_sync_scoped().ok();
        let proposal = self
            .wallet()
            .write()
            .await
            .create_shield_proposal(account_id)
            .map_err(SendError::ProposeShieldError)?;

        self.shield(proposal, account_id)
            .await
            .map(|reports| reports.map(|report| report.txid))
    }

    /// Tranmits calculated transactions stored in the wallet matching txids of `calculated_txids` in the given order.
    /// Returns list of txids for successfully transmitted transactions.
    pub(crate) async fn transmit_transactions(
        &mut self,
        calculated_txids: NonEmpty<TxId>,
    ) -> Result<NonEmpty<TransmitReport>, LightClientError> {
        let connected = self
            .network
            .connected()
            .map(|(uri, indexer)| (uri.clone(), indexer.clone()));

        // Resolve the send route once for the whole send (ADR 0011), under
        // the session's transmit policy as it stands at this moment.
        // The guard is bound for the whole send, so the conduit counts this
        // transmission as outstanding until the last transaction is delivered.
        #[cfg(feature = "nym")]
        let transmit_dial = resolve_transmit_route(connected.is_some(), self.send_route())?;
        // A test-attached slot pairs its mixnet route with arms that submit
        // over the mock indexer's channel; a live Ready session keeps the
        // SOCKS5 tunnel, and a nakednet-policy send over a test slot
        // takes the nakednet arm as it would in production. Production
        // builds carry no test slot state, so this distinction does not
        // exist there.
        #[cfg(all(feature = "nym", any(test, feature = "testutils")))]
        let mock_arms = matches!(
            *self.mixnet_slot.lock().expect("mixnet slot mutex"),
            crate::mixnet::MixnetSlot::AttachedForTests {
                mock_arms: true,
                ..
            }
        );
        #[cfg(feature = "nym")]
        let wire = match transmit_dial.as_ref().map(|dial| dial.socks5()) {
            None => Wire::Nakednet,
            #[cfg(any(test, feature = "testutils"))]
            Some(shared_socks5) if mock_arms => Wire::MixnetOverMock { shared_socks5 },
            Some(shared_socks5) => Wire::Mixnet { shared_socks5 },
        };
        #[cfg(not(feature = "nym"))]
        let wire = Wire::Nakednet;
        // Every wire reaches the Session Indexer (zingo-adrs zingolib/0063).
        let (indexer_uri, indexer) = connected.ok_or(LightClientError::Offline)?;
        let host = crate::destination::Host::of_uri(&indexer_uri);
        // One target serves the whole send: the session's live indexer
        // client on nakednet, one SOCKS5 client over the mixnet.
        let target = SessionTarget::of(wire, indexer, indexer_uri);

        // Narrate the transmission into the side channel; the scope clears it
        // on every exit so no stale line outlives this call.
        let progress = self.transmit_progress.clone();
        let _progress_scope = TransmitProgressScope(progress.clone());
        let history = self.indexer_history.clone();
        let total = calculated_txids.len();
        let mut reports: Vec<TransmitReport> = Vec::with_capacity(total);

        let mut wallet = self.wallet().write().await;
        for (index, txid) in calculated_txids.iter().enumerate() {
            progress.set(format!("transaction {} of {total}: preparing", index + 1));
            let calculated_transaction = wallet
                .wallet_transactions
                .get(txid)
                .ok_or(WalletError::TransactionNotFound(*txid))?;
            let height = calculated_transaction.status().get_height();

            if !matches!(
                calculated_transaction.status(),
                ConfirmationStatus::Calculated(_)
            ) {
                return Err(SendError::TransmissionError(
                    TransmissionError::IncorrectTransactionStatus(*txid),
                )
                .into());
            }

            let mut transaction_bytes = vec![];
            calculated_transaction
                .transaction()
                .write(&mut transaction_bytes)
                .map_err(|e| {
                    fail_unsent(&mut wallet, &calculated_txids, index);
                    WalletError::TransactionWrite(e)
                })?;

            let dispatched = std::time::Instant::now();
            let transmit_context = TransmitContext {
                progress: &progress,
                history: &history,
                retry_interval: self.transmit_retry_interval,
            };
            let transmit_outcome = transmit_one_transaction(
                wire,
                &target,
                &host,
                &transaction_bytes,
                height.into(),
                txid,
                &transmit_context,
            )
            .await;
            let (txid_from_server, route) = match transmit_outcome {
                Ok(server_txid_and_route) => server_txid_and_route,
                Err(failure) => {
                    // A failed mixnet transmission raises the suspicion that
                    // the standing exit is dead; the arbiter probe
                    // adjudicates rather than convicting on one failure.
                    #[cfg(feature = "nym")]
                    if wire.is_mixnet() {
                        self.note_standing_exit_suspicion();
                    }
                    fail_unsent(&mut wallet, &calculated_txids, index);
                    // The typed failure is rendered only here, at the
                    // report's existing prose field.
                    return Err(SendError::TransmissionError(
                        TransmissionError::TransmissionFailed {
                            detail: failure.to_string(),
                            reject: failure.reject,
                        },
                    )
                    .into());
                }
            };

            wallet
                .wallet_transactions
                .get_mut(txid)
                .ok_or(WalletError::TransactionNotFound(*txid))?
                .update_status(
                    ConfirmationStatus::Transmitted(height),
                    crate::utils::now(),
                    false,
                );
            wallet.save_required = true;

            let txid_from_server =
                crate::utils::conversion::txid_from_hex_encoded_str(txid_from_server.as_str())
                    .map_err(WalletError::ConversionFailed)?;
            if txid_from_server != *txid {
                return Err(SendError::TransmissionError(
                    TransmissionError::IncorrectTxidFromServer(*txid, txid_from_server),
                )
                .into());
            }

            // Published after the transaction is confirmed transmitted and its
            // server txid verified. Each is a no-op unless its owner armed the
            // side channel (an immediate migration or a note-splitting round),
            // and the two are mutually exclusive in practice.
            self.immediate_migration_progress.set_sent(index as u32 + 1);
            self.split_progress.set_sent(index as u32 + 1);

            reports.push(TransmitReport {
                txid: *txid,
                route,
                round_trip: dispatched.elapsed(),
            });
        }

        Ok(NonEmpty::from_vec(reports).expect("one report per calculated transaction"))
    }
}

/// Gap-4 cells of the protection audit's remediation plan
/// (docs/testing/test-protection-audit-dev-to-ironwood.md § Gap
/// remediation plan): the built transaction's expiry and consensus
/// branch id must derive from the wallet's synced height + 1.
/// `LightWallet::calculate_transactions` is the build-without-transmit
/// seam (it proves and stores the transaction without transmitting),
/// so these cells run offline over a synthetic wallet.
#[cfg(test)]
mod transmit_error_seam {
    use super::*;

    #[cfg(feature = "nym")]
    #[test]
    fn the_route_resolver_fails_closed_in_every_state() {
        use crate::mixnet::{MixnetNotReady, MixnetRoute};

        let socks5 = crate::mocks::transmission::MOCK_SOCKS5_ADDR;
        let ready = || {
            Ok(MixnetRoute::Mixnet(crate::mixnet::MixnetConduit::over(
                socks5,
            )))
        };
        let dial = resolve_transmit_route(true, ready())
            .expect("a ready conduit carries the send")
            .expect("the mixnet route dials the conduit");
        assert_eq!(dial.socks5(), socks5);
        assert!(matches!(
            resolve_transmit_route(false, ready()),
            Err(LightClientError::Offline)
        ));
        assert!(matches!(
            resolve_transmit_route(true, Ok(MixnetRoute::Nakednet)),
            Ok(None)
        ));
        assert!(matches!(
            resolve_transmit_route(false, Ok(MixnetRoute::Nakednet)),
            Err(LightClientError::Offline)
        ));
        assert!(matches!(
            resolve_transmit_route(false, Err(MixnetNotReady::Unattached)),
            Err(LightClientError::Offline)
        ));
        assert!(matches!(
            resolve_transmit_route(true, Err(MixnetNotReady::Unattached)),
            Err(LightClientError::MixnetNotReady(MixnetNotReady::Unattached))
        ));
        for has_indexer in [true, false] {
            for not_ready in [MixnetNotReady::Bootstrapping, MixnetNotReady::Died] {
                assert!(
                    matches!(
                        resolve_transmit_route(has_indexer, Err(not_ready)),
                        Err(LightClientError::MixnetNotReady(refusal)) if refusal == not_ready
                    ),
                    "{not_ready:?} with an indexer: {has_indexer}"
                );
            }
        }
    }

    #[test]
    fn each_wire_records_and_reports_its_own_transport() {
        let host = crate::destination::Host::of_host_str("node.example");
        assert_eq!(Wire::Nakednet.attempt_route(), AttemptRoute::Nakednet);
        assert!(!Wire::Nakednet.is_mixnet());
        assert_eq!(
            Wire::Nakednet.route_to(&host),
            TransmitRoute::Nakednet {
                destination: "node.example".to_string()
            }
        );
        #[cfg(feature = "nym")]
        {
            let shared_socks5 = crate::mocks::transmission::MOCK_SOCKS5_ADDR;
            let mixnet = Wire::Mixnet { shared_socks5 };
            assert_eq!(mixnet.attempt_route(), AttemptRoute::Mixnet);
            assert!(mixnet.is_mixnet());
            let mock = Wire::MixnetOverMock { shared_socks5 };
            assert_eq!(mock.attempt_route(), AttemptRoute::Mixnet);
            for wire in [mixnet, mock] {
                assert_eq!(
                    wire.route_to(&host),
                    TransmitRoute::Mixnet {
                        destination: "node.example".to_string(),
                        via_socks5: shared_socks5.to_string(),
                    }
                );
            }
        }
    }

    /// HYPOTHESIS: a send attempt's failure reaches the history as the typed
    /// taxonomy record, classified whole rather than from hand-rendered
    /// prose. Falsified if the recorded category drifts.
    #[test]
    fn send_attempt_failure_is_classified_from_the_record() {
        let history = IndexerHistoryHandle::default();
        let failure = zl_netutils::diag::NetOpFailure::message(
            zl_netutils::diag::NetOpStage::RemoteConnect,
            "indexer.example",
            "connection refused",
        );
        record_send_attempt(
            &history,
            &crate::destination::Host::of_host_str("indexer.example"),
            AttemptRoute::Nakednet,
            std::time::Instant::now(),
            &Err(failure),
            None,
        );
        let recorded = history.load();
        assert_eq!(recorded.len(), 1, "one attempt is recorded");
        assert_eq!(
            recorded[0].outcome,
            Err(crate::lightclient::indexer_history::FailureKind::Unreachable),
            "the category comes from the typed record"
        );
    }
}

#[cfg(test)]
mod built_transaction_shape {
    use zcash_protocol::PoolType;
    use zcash_protocol::consensus::{BlockHeight, BranchId};
    use zingo_common_components::protocol::ActivationHeights;
    use zl_common::status::ConfirmationStatus;

    use crate::lightclient::LightClient;
    use crate::testutils::synthetic_wallet::{self, SyntheticWalletBuilder};
    use crate::wallet::LightWallet;

    /// Builds (without transmitting) one send-all from the given wallet
    /// and returns the stored transaction's (target, expiry, branch id).
    async fn build_one_send(wallet: LightWallet) -> (u32, u32, BranchId) {
        let mut client = LightClient::new_for_test(wallet).await;
        let proposal = client
            .propose_send_all(
                synthetic_wallet::external_zcash_address(PoolType::ORCHARD),
                None,
                zip32::AccountId::ZERO,
            )
            .await
            .unwrap();
        let txids = client
            .wallet()
            .write()
            .await
            .calculate_transactions(proposal, zip32::AccountId::ZERO)
            .await
            .unwrap();
        assert_eq!(txids.len(), 1);
        let wallet = client.wallet();
        let wallet = wallet.read().await;
        let record = wallet.wallet_transactions.get(&txids[0]).unwrap();
        let ConfirmationStatus::Calculated(target) = record.status() else {
            panic!("a built, untransmitted transaction is stored as Calculated");
        };
        let transaction = record.transaction();
        (
            u32::from(target),
            u32::from(transaction.expiry_height()),
            transaction.consensus_branch_id(),
        )
    }

    /// The plain cell: synced to the default tip, the build targets
    /// tip + 1, expires the standard forty blocks later, and commits to
    /// the branch id in force at the target.
    #[tokio::test]
    async fn expiry_and_branch_id_derive_from_synced_height() {
        let tip = 20;
        let wallet = SyntheticWalletBuilder::new(zingo_test_vectors::seeds::HOSPITAL_MUSEUM_SEED)
            .orchard_note(100_000)
            .tip(tip)
            // The NU7 expiry delta under test needs the NU7-active
            // schedule, which the builder default defers.
            .activation_heights(crate::testutils::mock_activation_heights())
            .build();
        let chain = wallet.chain_type();

        let (target, expiry, branch_id) = build_one_send(wallet).await;

        assert_eq!(target, tip + 1);
        assert_eq!(
            expiry,
            target + crate::wallet::expiry::NU7_TX_EXPIRY_DELTA,
            "the in-process era is NU7-active, so the NU7 expiry delta applies"
        );
        assert_eq!(
            branch_id,
            BranchId::for_height(&chain, BlockHeight::from_u32(tip + 1))
        );
    }

    /// Offline twin of libtonode `fast::mine_to_transparent_and_shield`,
    /// which stays live as the pipeline control (its coinbase provenance
    /// and the documented shield-eligibility race are inexpressible
    /// offline): four transparent coins shield in one step, and the
    /// built transaction nets exactly their sum minus the 30_000
    /// four-input shield fee into the Ironwood pool (a V6 shield's
    /// change lands in the ironwood bundle, ADR 0009). The live assert
    /// is the post-confirmation balance. The offline equivalent is the
    /// ironwood bundle's value balance on the built transaction.
    #[tokio::test]
    async fn four_coin_shield_builds_and_nets_input_minus_fee() {
        let coin_value = 1_000_000u64;
        let wallet = SyntheticWalletBuilder::new(zingo_test_vectors::seeds::HOSPITAL_MUSEUM_SEED)
            .transparent_coin(coin_value)
            .transparent_coin(coin_value)
            .transparent_coin(coin_value)
            .transparent_coin(coin_value)
            .build();
        let mut client = LightClient::new_for_test(wallet).await;

        let proposal = client.propose_shield(zip32::AccountId::ZERO).await.unwrap();
        let txids = client
            .wallet()
            .write()
            .await
            .calculate_transactions(proposal, zip32::AccountId::ZERO)
            .await
            .unwrap();
        assert_eq!(txids.len(), 1);

        let wallet = client.wallet();
        let wallet = wallet.read().await;
        let transaction = wallet
            .wallet_transactions
            .get(&txids[0])
            .unwrap()
            .transaction();
        let transparent = transaction
            .transparent_bundle()
            .expect("a shield spends transparent coins");
        assert_eq!(transparent.vin.len(), 4, "all four coins consumed");
        assert!(
            transparent.vout.is_empty(),
            "a shield pays no transparent outputs"
        );
        let ironwood = transaction
            .ironwood_bundle()
            .expect("a V6 shield produces ironwood change");
        // Negative value balance is value flowing INTO the ironwood pool:
        // the four coins minus the 30_000 zip317 fee (four transparent
        // inputs plus the ironwood action pair).
        assert_eq!(
            i64::from(ironwood.value_balance()),
            -i64::try_from(4 * coin_value - 30_000).unwrap()
        );
    }

    /// Gap-1b cell of the remediation plan, mirroring the live
    /// multi_input_sapling_send_with_orchard_change_no_panic offline: a
    /// payment that no single sapling note covers builds (proves) a
    /// two-input sapling spend. Under V6 the change stays in Sapling (the
    /// upstream change selector avoids pool-crossing when no orchard
    /// flow exists, ADR 0009) while the payment to the orchard receiver
    /// lands in the ironwood bundle. The sapling proving parameters are
    /// embedded in the crate, so the plan's parameters precondition is
    /// satisfied in the unit environment.
    #[tokio::test]
    async fn two_input_sapling_spend_with_sapling_change_builds_offline() {
        use zcash_client_backend::zip321::{Payment, TransactionRequest};
        use zcash_protocol::value::Zatoshis;

        let wallet = SyntheticWalletBuilder::new(zingo_test_vectors::seeds::HOSPITAL_MUSEUM_SEED)
            .sapling_note(20_000)
            .sapling_note(30_000)
            .build();
        let mut client = LightClient::new_for_test(wallet).await;

        // 25_000 plus the 20_000 ZIP-317 fee (two sapling spends covering
        // the change, plus the ironwood payment pair) exceeds either note
        // alone, so both are gathered and 5_000 returns as sapling change.
        let request = TransactionRequest::new(vec![Payment::without_memo(
            synthetic_wallet::external_zcash_address(PoolType::ORCHARD),
            Zatoshis::const_from_u64(25_000),
        )])
        .unwrap();
        let proposal = client
            .propose_send(request, zip32::AccountId::ZERO)
            .await
            .unwrap();
        let step = proposal.steps().first();
        let change = step.balance().proposed_change();
        assert_eq!(change.len(), 1);
        assert_eq!(u64::from(change[0].value()), 5_000);
        assert_eq!(change[0].output_pool(), zcash_protocol::PoolType::IRONWOOD,);

        let txids = client
            .wallet()
            .write()
            .await
            .calculate_transactions(proposal, zip32::AccountId::ZERO)
            .await
            .unwrap();
        assert_eq!(txids.len(), 1);

        let wallet = client.wallet();
        let wallet = wallet.read().await;
        let transaction = wallet
            .wallet_transactions
            .get(&txids[0])
            .unwrap()
            .transaction();
        let sapling_bundle = transaction
            .sapling_bundle()
            .expect("spending sapling notes produces a sapling bundle");
        assert_eq!(
            sapling_bundle.shielded_spends().len(),
            2,
            "both fabricated sapling notes are spent"
        );
        // The sapling bundle carries the spends and the change output;
        // the payment to the orchard receiver lands in the ironwood
        // bundle, and no legacy orchard bundle exists.
        assert!(
            transaction.orchard_bundle().is_none(),
            "no orchard flow, no orchard bundle"
        );
        let ironwood_bundle = transaction
            .ironwood_bundle()
            .expect("the payment to the orchard receiver produces an ironwood bundle");
        assert_eq!(
            ironwood_bundle.actions().len(),
            2,
            "payment plus dummy padding, the bundle minimum"
        );
    }

    /// Privacy invariant: spending a legacy (V5) Orchard note on a post-NU6.3
    /// chain must keep the **change** in the Orchard pool as a real Orchard
    /// output, not migrate it to Ironwood. ZIP 318 disables ordinary *payments*
    /// into the Orchard pool "while still permitting change"; the turnstile
    /// (ZIP 2006) only blocks value *entering* Orchard, and change funded by an
    /// Orchard input nets the pool *down*, so the Orchard change output is
    /// consensus-valid. Upstream's `SingleOutputChangeStrategy` already keeps
    /// change in the spent note's pool to avoid a pool-crossing (the
    /// `ShieldedPool::Ironwood` passed by the proposer is only the *fallback*
    /// for transactions with no shielded inputs, e.g. shields, ADR 0009);
    /// deliberate Orchard->Ironwood movement is the migration engine's job.
    ///
    /// The proof is at the built-transaction level, not the proposal label:
    /// the Orchard bundle carries the spend *and* the change output (its value
    /// balance nets out only the payment plus fee, so the change stays in the
    /// pool), while only the payment to the recipient's Orchard receiver routes
    /// through the Ironwood bundle (turnstiled per ZIP 318). Had the change
    /// crossed to Ironwood, the Orchard value balance would equal the whole
    /// spent note.
    #[tokio::test]
    async fn orchard_note_send_keeps_change_in_orchard_pool_post_nu6_3() {
        use zcash_client_backend::zip321::{Payment, TransactionRequest};
        use zcash_protocol::{PoolType, value::Zatoshis};

        let note_value = 200_000u64;
        let sent_value = 50_000u64;
        let wallet = SyntheticWalletBuilder::new(zingo_test_vectors::seeds::HOSPITAL_MUSEUM_SEED)
            .orchard_note(note_value)
            .build();
        let mut client = LightClient::new_for_test(wallet).await;

        let request = TransactionRequest::new(vec![Payment::without_memo(
            synthetic_wallet::external_zcash_address(PoolType::ORCHARD),
            Zatoshis::const_from_u64(sent_value),
        )])
        .unwrap();
        let proposal = client
            .propose_send(request, zip32::AccountId::ZERO)
            .await
            .unwrap();
        let step = proposal.steps().first();
        let change = step.balance().proposed_change();
        assert_eq!(change.len(), 1);
        let change_value = u64::from(change[0].value());
        assert!(change_value > 0, "the send must leave real change to place");
        assert_eq!(
            change[0].output_pool(),
            PoolType::ORCHARD,
            "the proposer must select the Orchard pool for change when spending an Orchard note"
        );

        let txids = client
            .wallet()
            .write()
            .await
            .calculate_transactions(proposal, zip32::AccountId::ZERO)
            .await
            .unwrap();
        assert_eq!(txids.len(), 1);
        let wallet = client.wallet();
        let wallet = wallet.read().await;
        let transaction = wallet
            .wallet_transactions
            .get(&txids[0])
            .unwrap()
            .transaction();

        // Orchard bundle: spends the note and holds the change output. Its
        // value balance is (note - change) = payment + fee, which is strictly
        // less than the whole note — the discriminator proving the change is a
        // real Orchard output that stayed in the pool rather than crossing to
        // Ironwood (which would leave the value balance at the full note value).
        let orchard = transaction
            .orchard_bundle()
            .expect("spending a legacy Orchard note keeps a real Orchard bundle");
        assert_eq!(
            i64::from(*orchard.value_balance()),
            i64::try_from(note_value - change_value).unwrap(),
            "Orchard value balance must net out only payment + fee, leaving the change in Orchard"
        );

        // Ironwood bundle: carries only the payment to the recipient's Orchard
        // receiver, turnstiled per ZIP 318 — never the change.
        let ironwood = transaction
            .ironwood_bundle()
            .expect("the payment to an Orchard receiver routes via Ironwood post-NU6.3");
        assert_eq!(
            i64::from(*ironwood.value_balance()),
            -i64::try_from(sent_value).unwrap(),
            "Ironwood carries only the payment value, not the change"
        );
    }

    /// Gap-3 cell of the remediation plan: the entire ZIP-320 two-step
    /// builds offline behind the seam: `zcash_client_backend` chains
    /// step one's ephemeral transparent output into step two before
    /// anything touches a network. Step two's sole transparent input
    /// spends step one's ephemeral output, and the TEX-decoded P2PKH
    /// address receives the payment. The only class left live is zebra's
    /// mempool accepting the chained unmined pair.
    #[tokio::test]
    async fn tex_two_step_chains_ephemeral_output_offline() {
        use zcash_client_backend::zip321::{Payment, TransactionRequest};
        use zcash_protocol::value::Zatoshis;
        use zcash_transparent::address::TransparentAddress;

        let payment_value = 100_000;
        let wallet = SyntheticWalletBuilder::new(zingo_test_vectors::seeds::HOSPITAL_MUSEUM_SEED)
            .orchard_note(5_000_000)
            .build();
        let mut client = LightClient::new_for_test(wallet).await;

        // A TEX destination derived from an external wallet's first
        // transparent address, as ZIP 320 prescribes.
        let taddr_bytes = synthetic_wallet::external_transparent_pubkey_hash();
        let tex_address = synthetic_wallet::external_tex_address();

        let request = TransactionRequest::new(vec![Payment::without_memo(
            zcash_address::ZcashAddress::try_from_encoded(&tex_address).unwrap(),
            Zatoshis::from_u64(payment_value).unwrap(),
        )])
        .unwrap();
        let proposal = client
            .propose_send(request, zip32::AccountId::ZERO)
            .await
            .unwrap();
        let txids = client
            .wallet()
            .write()
            .await
            .calculate_transactions(proposal, zip32::AccountId::ZERO)
            .await
            .unwrap();
        assert_eq!(txids.len(), 2, "the ZIP-320 pair builds as two steps");

        let wallet = client.wallet();
        let wallet = wallet.read().await;
        let step_one = wallet.wallet_transactions.get(&txids[0]).unwrap();
        let step_two = wallet.wallet_transactions.get(&txids[1]).unwrap();

        let step_two_transparent = step_two
            .transaction()
            .transparent_bundle()
            .expect("the transparent leg carries a transparent bundle");
        assert_eq!(step_two_transparent.vin.len(), 1);
        let prevout = step_two_transparent.vin[0].prevout();
        assert_eq!(
            *prevout.txid(),
            txids[0],
            "step two's sole input spends step one"
        );
        let step_one_bundle = step_one
            .transaction()
            .transparent_bundle()
            .expect("the shield leg pays out an ephemeral transparent output");
        let ephemeral_output = step_one_bundle
            .vout
            .get(prevout.n() as usize)
            .expect("the spent index exists among step one's outputs");
        assert_eq!(
            step_two_transparent.vout.len(),
            1,
            "the transparent leg pays the TEX destination and nothing else"
        );
        // One transparent input, one transparent output: the ZIP-317 fee
        // is the two-action grace minimum, 10_000 zats.
        assert_eq!(
            u64::from(ephemeral_output.value()),
            payment_value + 10_000,
            "step one's ephemeral output funds step two's payment plus its fee exactly"
        );

        let expected_script: zcash_transparent::address::Script =
            TransparentAddress::PublicKeyHash(taddr_bytes)
                .script()
                .into();
        let tex_payment = step_two_transparent
            .vout
            .iter()
            .find(|out| *out.script_pubkey() == expected_script)
            .expect("one of step two's outputs pays the TEX-decoded p2pkh");
        assert_eq!(u64::from(tex_payment.value()), payment_value);
    }

    /// Step one of a ZIP-320 pair moves only the payment plus step two's fee
    /// to the wallet's ephemeral address; the rest of the spent note returns
    /// as shielded change. Its value transfer must report the value moved to
    /// the ephemeral address, not the change.
    #[tokio::test]
    async fn tex_step_one_value_transfer_excludes_change() {
        use crate::perspective::value_transfer::{
            SelfSendValueTransfer, SentValueTransfer, ValueTransferKind,
        };
        use zcash_client_backend::zip321::{Payment, TransactionRequest};
        use zcash_protocol::value::Zatoshis;

        let note_value = 1_000_000_000;
        let payment_value = 100_000_000;
        // One transparent input, one transparent output: the ZIP-317 fee
        // is the two-action grace minimum, 10_000 zats.
        let step_two_fee = 10_000;
        // The builder's own notes carry fabricated nullifiers, which no built
        // transaction reveals. Inject a note with its real nullifier so step
        // one is recognised as spending it.
        let tip = 20;
        let mut wallet =
            SyntheticWalletBuilder::new(zingo_test_vectors::seeds::HOSPITAL_MUSEUM_SEED)
                .tip(tip)
                .build();
        synthetic_wallet::inject_confirmed_orchard_notes(&mut wallet, 1, note_value, tip);
        let mut client = LightClient::new_for_test(wallet).await;

        let request =
            TransactionRequest::new(vec![Payment::without_memo(
                zcash_address::ZcashAddress::try_from_encoded(
                    &synthetic_wallet::external_tex_address(),
                )
                .unwrap(),
                Zatoshis::from_u64(payment_value).unwrap(),
            )])
            .unwrap();
        let proposal = client
            .propose_send(request, zip32::AccountId::ZERO)
            .await
            .unwrap();
        let txids = client
            .wallet()
            .write()
            .await
            .calculate_transactions(proposal, zip32::AccountId::ZERO)
            .await
            .unwrap();
        assert_eq!(txids.len(), 2, "the ZIP-320 pair builds as two steps");

        let wallet = client.wallet();
        let wallet = wallet.read().await;
        let value_transfers = wallet.value_transfers(false).await.unwrap();
        let step_one_transfers = value_transfers
            .iter()
            .filter(|value_transfer| value_transfer.txid == txids[0])
            .collect::<Vec<_>>();
        assert_eq!(
            step_one_transfers.len(),
            1,
            "step one creates a single value transfer: {step_one_transfers:?}"
        );
        assert_eq!(
            step_one_transfers[0].kind,
            ValueTransferKind::Sent(SentValueTransfer::SendToSelf(
                SelfSendValueTransfer::EphemeralDeshield
            )),
        );
        assert_eq!(
            step_one_transfers[0].value,
            payment_value + step_two_fee,
            "step one's value transfer reports the value moved to the ephemeral address, \
             not the shielded change: {:?}",
            step_one_transfers[0]
        );
    }

    /// A memo-to-self spends a note and nearly all of it returns as shielded
    /// change. Its value transfer must report the value of the notes that
    /// carry the memo, not the change: a 0 ZEC memo-to-self reports 0.
    #[tokio::test]
    async fn memo_to_self_value_transfer_excludes_change() {
        use std::str::FromStr as _;
        use zcash_client_backend::zip321::{Payment, TransactionRequest};

        use zcash_protocol::memo::{Memo, MemoBytes};
        use zcash_protocol::value::Zatoshis;

        use crate::perspective::value_transfer::{
            SelfSendValueTransfer, SentValueTransfer, ValueTransferKind,
        };
        use crate::wallet::keys::unified::ReceiverSelection;

        // The builder's own notes carry fabricated nullifiers, which no built
        // transaction reveals. Inject a note with its real nullifier so the
        // transaction is recognised as spending it.
        let tip = 20;
        let mut wallet =
            SyntheticWalletBuilder::new(zingo_test_vectors::seeds::HOSPITAL_MUSEUM_SEED)
                .tip(tip)
                .build();
        synthetic_wallet::inject_confirmed_orchard_notes(&mut wallet, 1, 1_000_000_000, tip);
        // The wallet's own sapling address: an orchard receiver would route
        // the payment into Ironwood, which reads as a migration.
        let (_, own_address) = wallet
            .generate_unified_address(ReceiverSelection::sapling_only(), zip32::AccountId::ZERO)
            .unwrap();
        let own_address = own_address.encode(&wallet.chain_type());
        let mut client = LightClient::new_for_test(wallet).await;

        let memo = Memo::from_str("note to self").unwrap();
        let request = TransactionRequest::new(vec![
            Payment::new(
                zcash_address::ZcashAddress::try_from_encoded(&own_address).unwrap(),
                Some(Zatoshis::ZERO),
                Some(MemoBytes::from(memo)),
                None,
                None,
                vec![],
            )
            .unwrap(),
        ])
        .unwrap();
        let proposal = client
            .propose_send(request, zip32::AccountId::ZERO)
            .await
            .unwrap();
        let txids = client
            .wallet()
            .write()
            .await
            .calculate_transactions(proposal, zip32::AccountId::ZERO)
            .await
            .unwrap();
        assert_eq!(txids.len(), 1);

        let wallet = client.wallet();
        let wallet = wallet.read().await;
        let value_transfers = wallet.value_transfers(false).await.unwrap();
        let memo_transfers = value_transfers
            .iter()
            .filter(|value_transfer| value_transfer.txid == txids[0])
            .collect::<Vec<_>>();
        assert_eq!(
            memo_transfers.len(),
            1,
            "a memo-to-self creates a single value transfer: {memo_transfers:?}"
        );
        assert_eq!(
            memo_transfers[0].kind,
            ValueTransferKind::Sent(SentValueTransfer::SendToSelf(
                SelfSendValueTransfer::MemoToSelf
            )),
        );
        assert_eq!(memo_transfers[0].memos, vec!["note to self".to_string()]);
        assert_eq!(
            memo_transfers[0].value, 0,
            "a 0 ZEC memo-to-self reports 0, not the shielded change: {:?}",
            memo_transfers[0]
        );
    }

    /// A send to the wallet's own address without a memo spends a note and
    /// the rest of it returns as shielded change of internal scope. Its value
    /// transfer must report the payment, not the change.
    #[tokio::test]
    async fn basic_send_to_self_value_transfer_excludes_internal_change() {
        use zcash_client_backend::zip321::{Payment, TransactionRequest};
        use zcash_protocol::value::Zatoshis;

        use crate::perspective::value_transfer::{
            SelfSendValueTransfer, SentValueTransfer, ValueTransferKind,
        };
        use crate::wallet::keys::unified::ReceiverSelection;

        let payment_value = 100_000_000;
        // The builder's own notes carry fabricated nullifiers, which no built
        // transaction reveals. Inject a note with its real nullifier so the
        // transaction is recognised as spending it.
        let tip = 20;
        let mut wallet =
            SyntheticWalletBuilder::new(zingo_test_vectors::seeds::HOSPITAL_MUSEUM_SEED)
                .tip(tip)
                .build();
        synthetic_wallet::inject_confirmed_orchard_notes(&mut wallet, 1, 1_000_000_000, tip);
        // The wallet's own sapling address: an orchard receiver would route
        // the payment into Ironwood, which reads as a migration.
        let (_, own_address) = wallet
            .generate_unified_address(ReceiverSelection::sapling_only(), zip32::AccountId::ZERO)
            .unwrap();
        let own_address = own_address.encode(&wallet.chain_type());
        let mut client = LightClient::new_for_test(wallet).await;

        let request = TransactionRequest::new(vec![Payment::without_memo(
            zcash_address::ZcashAddress::try_from_encoded(&own_address).unwrap(),
            Zatoshis::from_u64(payment_value).unwrap(),
        )])
        .unwrap();
        let proposal = client
            .propose_send(request, zip32::AccountId::ZERO)
            .await
            .unwrap();
        let txids = client
            .wallet()
            .write()
            .await
            .calculate_transactions(proposal, zip32::AccountId::ZERO)
            .await
            .unwrap();
        assert_eq!(txids.len(), 1);

        let wallet = client.wallet();
        let wallet = wallet.read().await;
        let value_transfers = wallet.value_transfers(false).await.unwrap();
        let self_send_transfers = value_transfers
            .iter()
            .filter(|value_transfer| value_transfer.txid == txids[0])
            .collect::<Vec<_>>();
        assert_eq!(
            self_send_transfers.len(),
            1,
            "a send-to-self creates a single value transfer: {self_send_transfers:?}"
        );
        assert_eq!(
            self_send_transfers[0].kind,
            ValueTransferKind::Sent(SentValueTransfer::SendToSelf(SelfSendValueTransfer::Basic)),
        );
        assert_eq!(
            self_send_transfers[0].value, payment_value,
            "a send-to-self reports the payment, not the shielded change: {:?}",
            self_send_transfers[0]
        );
    }

    /// The boundary cell the tip_spend_rejection attribution isolated:
    /// a wallet synced to activation − 1 builds a transaction targeting
    /// the activation height, so it must commit to the POST-activation
    /// branch id, and to the expiry delta of that branch, `expected_delta`.
    /// `heights` must activate a branch at `boundary`, and the wallet must
    /// hold a note spendable on both sides of it.
    async fn assert_boundary_adjacent_build_uses_post_activation_branch_id(
        heights: ActivationHeights,
        boundary: u32,
        expected_delta: u32,
        wallet: SyntheticWalletBuilder,
    ) {
        let wallet = wallet.tip(boundary - 1).activation_heights(heights).build();
        let chain = wallet.chain_type();
        let pre_activation = BranchId::for_height(&chain, BlockHeight::from_u32(boundary - 1));
        let post_activation = BranchId::for_height(&chain, BlockHeight::from_u32(boundary));
        assert_ne!(
            pre_activation, post_activation,
            "the cell must sit on a real branch boundary"
        );

        let (target, expiry, branch_id) = build_one_send(wallet).await;

        assert_eq!(target, boundary);
        assert_eq!(branch_id, post_activation);
        assert_eq!(expiry, target + expected_delta);
    }

    /// The permanent unit fence for the wallet-side wrong-branch-id failure
    /// observed live at the height-5 NU6.1/6.2 co-activation.
    #[tokio::test]
    async fn boundary_adjacent_build_uses_post_activation_branch_id() {
        let boundary = 10;
        let heights = crate::testutils::mock_activation_heights_with(|era| {
            era.set_nu6_2(Some(boundary)).set_nu6_3(None).set_nu7(None)
        });
        assert_boundary_adjacent_build_uses_post_activation_branch_id(
            heights,
            boundary,
            zcash_primitives::transaction::builder::BLOSSOM_DEFAULT_TX_EXPIRY_DELTA,
            SyntheticWalletBuilder::new(zingo_test_vectors::seeds::HOSPITAL_MUSEUM_SEED)
                .orchard_note(100_000),
        )
        .await;
    }

    /// The same fence at the NU7 boundary, which mainnet crosses on
    /// 2026-11-05: an Ironwood note spent from NU7 − 1 commits to the NU7
    /// branch id, the id the previous dependency cohort did not know.
    #[tokio::test]
    async fn nu7_boundary_adjacent_build_uses_post_activation_branch_id() {
        let boundary = 10;
        let heights =
            crate::testutils::mock_activation_heights_with(|era| era.set_nu7(Some(boundary)));
        assert_boundary_adjacent_build_uses_post_activation_branch_id(
            heights,
            boundary,
            crate::wallet::expiry::NU7_TX_EXPIRY_DELTA,
            SyntheticWalletBuilder::new(zingo_test_vectors::seeds::HOSPITAL_MUSEUM_SEED)
                .ironwood_note(100_000),
        )
        .await;
    }
}

#[cfg(test)]
mod test {
    //! all tests below (and in this mod) use example wallets, which describe real-world chains.

    use zingo_test_vectors::seeds;

    use crate::{
        config::{ClientConfig, WalletConfig},
        lightclient::{LightClient, error::LightClientError},
        mocks::proposal::ProposalBuilder,
        testutils::default_test_wallet_settings,
    };

    async fn create_basic_client() -> LightClient {
        let config = ClientConfig::builder()
            .set_wallet_config(WalletConfig::MnemonicPhrase {
                mnemonic_phrase: seeds::HOSPITAL_MUSEUM_SEED.to_string(),
                no_of_accounts: 1.try_into().unwrap(),
                birthday: 419200,
                wallet_settings: default_test_wallet_settings(),
            })
            .build()
            .unwrap();
        LightClient::new(config, true).await.unwrap()
    }

    #[tokio::test]
    async fn complete_and_transmit_unconnected_error() {
        let mut lc = create_basic_client().await;
        let proposal = ProposalBuilder::default().build();
        let err = lc.send(proposal, zip32::AccountId::ZERO).await.unwrap_err();
        assert!(matches!(err, LightClientError::Offline));
    }
}

/// Migrated from libtonode `slow::t_incoming_t_outgoing_disallowed`: a
/// received transparent coin appears in the transaction summaries with its
/// height and value, and spending transparent funds through an ordinary
/// send is refused, since the wallet demands a shield first, surfacing as an
/// insufficient-funds proposal error because transparent coins are not
/// send-spendable.
#[cfg(test)]
mod transparent_policy {
    use crate::{
        lightclient::LightClient,
        lightclient::error::{LightClientError, SendError},
        testutils::lightclient::from_inputs,
        testutils::synthetic_wallet::SyntheticWalletBuilder,
        wallet::error::ProposeSendError,
    };

    #[tokio::test]
    async fn t_incoming_t_outgoing_disallowed() {
        let value = 100_000;
        let wallet = SyntheticWalletBuilder::new(zingo_test_vectors::seeds::HOSPITAL_MUSEUM_SEED)
            .transparent_coin(value)
            .build();
        let mut client = LightClient::new_for_test(wallet).await;

        let transaction = client
            .wallet()
            .read()
            .await
            .transaction_summaries(false)
            .await
            .unwrap()
            .0
            .first()
            .unwrap()
            .clone();
        // The builder confirms its first fabricated record at height 2.
        assert_eq!(transaction.blockheight, 2.into());
        assert_eq!(transaction.value, value);

        let sent_value = 20_000;
        let sent_transaction_error = from_inputs::quick_send(
            &mut client,
            vec![(zingo_test_vectors::EXT_TADDR, sent_value, None)],
        )
        .await
        .unwrap_err();
        assert!(matches!(
            sent_transaction_error,
            LightClientError::SendError(SendError::ProposeSendError(ProposeSendError::Proposal(
                zcash_client_backend::data_api::error::Error::InsufficientFunds {
                    available: _,
                    required: _
                }
            )))
        ));
    }
}

#[cfg(test)]
mod refund_address_funding {
    use nonempty::NonEmpty;
    use zcash_primitives::transaction::TxId;
    use zcash_protocol::PoolType;
    use zcash_protocol::value::Zatoshis;

    use crate::data::receivers::{Receiver, transaction_request_from_receivers};
    use crate::lightclient::LightClient;
    use crate::perspective::value_transfer::{
        SelfSendValueTransfer, SentValueTransfer, ValueTransfer, ValueTransferKind,
    };
    use crate::testutils::synthetic_wallet::{self, SyntheticWalletBuilder};
    use crate::wallet::LightWallet;
    use crate::wallet::error::{RefundAddressFundingError, ReserveRefundAddressError};
    use crate::wallet::keys::REFUND_ADDRESS_FUNDING;

    const ACCOUNT: zip32::AccountId = zip32::AccountId::ZERO;
    const TIP: u32 = 20;
    const GAP_LIMIT: u8 = 3;
    const EPHEMERAL_DESHIELD: ValueTransferKind = ValueTransferKind::Sent(
        SentValueTransfer::SendToSelf(SelfSendValueTransfer::EphemeralDeshield),
    );

    /// A wallet that holds one spendable note and discovers transparent
    /// addresses up to `gap_limit`.
    fn wallet_with_gap_limit(gap_limit: u8) -> LightWallet {
        let mut wallet =
            SyntheticWalletBuilder::new(zingo_test_vectors::seeds::HOSPITAL_MUSEUM_SEED)
                .tip(TIP)
                .build();
        synthetic_wallet::inject_confirmed_orchard_notes(&mut wallet, 1, 1_000_000_000, TIP);
        wallet
            .wallet_settings
            .sync_config
            .transparent_address_discovery
            .gap_limit = gap_limit;
        wallet
    }

    /// Reserves the next refund address of `wallet` and returns it encoded.
    fn reserve(wallet: &mut LightWallet) -> Result<String, ReserveRefundAddressError> {
        let (refund_id, _) = wallet.reserve_refund_address(ACCOUNT)?;
        Ok(wallet.transparent_addresses()[&refund_id].clone())
    }

    /// A client that holds one spendable note and one reserved refund
    /// address, with that address.
    async fn client_with_reserved_refund_address() -> (LightClient, String) {
        let mut wallet = wallet_with_gap_limit(GAP_LIMIT);
        let refund_address = reserve(&mut wallet).unwrap();
        (LightClient::new_for_test(wallet).await, refund_address)
    }

    /// A client whose wallet reserved a run of `GAP_LIMIT` refund addresses
    /// and funded none, with the newest of them.
    async fn client_with_unfunded_run() -> (LightClient, String) {
        let mut wallet = wallet_with_gap_limit(GAP_LIMIT);
        let newest = (0..GAP_LIMIT)
            .map(|_| reserve(&mut wallet).unwrap())
            .last()
            .unwrap();
        (LightClient::new_for_test(wallet).await, newest)
    }

    /// Whether the next reservation of `client` is refused for the unfunded
    /// run that ends at `newest`.
    async fn refuses_for_run(client: &LightClient, newest: &str) -> bool {
        matches!(
            reserve(&mut *client.wallet().write().await),
            Err(ReserveRefundAddressError::UnfundedRun { gap_limit: GAP_LIMIT, unfunded_address })
                if unfunded_address == newest
        )
    }

    /// Builds the transactions that pay `deposit` and fund `refund_address`.
    async fn calculate_funding(
        client: &mut LightClient,
        deposit: Option<Receiver>,
        refund_address: &str,
    ) -> NonEmpty<TxId> {
        let funding = client
            .wallet()
            .read()
            .await
            .refund_address_funding(refund_address, ACCOUNT)
            .unwrap();
        let request =
            transaction_request_from_receivers(deposit.into_iter().chain([funding]).collect())
                .unwrap();
        let proposal = client.propose_send(request, ACCOUNT).await.unwrap();
        client
            .wallet()
            .write()
            .await
            .calculate_transactions(proposal, ACCOUNT)
            .await
            .unwrap()
    }

    async fn value_transfers_of(client: &LightClient, txid: TxId) -> Vec<ValueTransfer> {
        client
            .wallet()
            .read()
            .await
            .value_transfers(false)
            .await
            .unwrap()
            .iter()
            .filter(|value_transfer| value_transfer.txid == txid)
            .cloned()
            .collect()
    }

    fn assert_funds_the_refund_address(value_transfer: &ValueTransfer) {
        assert_eq!(value_transfer.kind, EPHEMERAL_DESHIELD);
        assert_eq!(value_transfer.value, REFUND_ADDRESS_FUNDING.into_u64());
    }

    /// A deposit that carries the funding is one transaction with two value
    /// transfers: the deposit, and the funding as an ephemeral deshield.
    #[tokio::test]
    async fn a_deposit_funds_its_refund_address() {
        let (mut client, refund_address) = client_with_reserved_refund_address().await;
        let deposit_value = 100_000_000;
        let deposit = Receiver::new(
            synthetic_wallet::external_zcash_address(PoolType::TRANSPARENT),
            Zatoshis::const_from_u64(deposit_value),
            None,
        );

        let txids = calculate_funding(&mut client, Some(deposit), &refund_address).await;
        assert_eq!(txids.len(), 1);

        let value_transfers = value_transfers_of(&client, txids[0]).await;
        assert_eq!(value_transfers.len(), 2, "{value_transfers:?}");
        assert_eq!(
            value_transfers[0].kind,
            ValueTransferKind::Sent(SentValueTransfer::Send)
        );
        assert_eq!(value_transfers[0].value, deposit_value);
        assert_funds_the_refund_address(&value_transfers[1]);
        assert_eq!(value_transfers[1].pools_received, [PoolType::TRANSPARENT]);
    }

    /// A request made of the funding alone is a transaction whose one value
    /// transfer is the funding.
    #[tokio::test]
    async fn a_funding_sends_alone() {
        let (mut client, refund_address) = client_with_reserved_refund_address().await;

        let txids = calculate_funding(&mut client, None, &refund_address).await;
        assert_eq!(txids.len(), 1);

        let value_transfers = value_transfers_of(&client, txids[0]).await;
        assert_eq!(value_transfers.len(), 1, "{value_transfers:?}");
        assert_funds_the_refund_address(&value_transfers[0]);
    }

    /// The address a quote derived is refused until an order reserves it.
    #[tokio::test]
    async fn a_derived_address_is_refused() {
        let (client, _) = client_with_reserved_refund_address().await;
        let wallet = client.wallet();
        let wallet = wallet.read().await;
        let (_, derived) = wallet.derive_refund_addresses(1, ACCOUNT).unwrap()[0];
        let derived = pepper_sync::keys::transparent::encode_address(&wallet.chain_type(), derived);

        assert!(matches!(
            wallet.refund_address_funding(&derived, ACCOUNT),
            Err(RefundAddressFundingError::Unreserved(address)) if address == derived
        ));
    }

    /// A deposit that fails leaves its refund address reserved, so the
    /// retry funds the address the provider holds.
    #[tokio::test]
    async fn a_failed_funding_keeps_the_address_reserved() {
        let (mut client, refund_address) = client_with_reserved_refund_address().await;
        let txids = calculate_funding(&mut client, None, &refund_address).await;

        let wallet = client.wallet();
        let mut wallet = wallet.write().await;
        super::fail_unsent(&mut wallet, &txids, 0);

        assert!(
            wallet
                .refund_address_funding(&refund_address, ACCOUNT)
                .is_ok()
        );
    }

    /// A reservation is refused once the newest reserved refund addresses
    /// make an unfunded run as long as the gap limit. The refusal names the
    /// newest of them.
    #[tokio::test]
    async fn an_unfunded_run_refuses_the_next_reservation() {
        let (client, newest) = client_with_unfunded_run().await;

        assert!(refuses_for_run(&client, &newest).await);
    }

    /// Funding the address the refusal names ends the run, and the next
    /// reservation goes through.
    #[tokio::test]
    async fn funding_the_named_address_ends_the_run() {
        let (mut client, newest) = client_with_unfunded_run().await;

        calculate_funding(&mut client, None, &newest).await;

        assert!(reserve(&mut *client.wallet().write().await).is_ok());
    }

    /// A funding that fails leaves the run as it was.
    #[tokio::test]
    async fn a_failed_funding_leaves_the_run() {
        let (mut client, newest) = client_with_unfunded_run().await;

        let txids = calculate_funding(&mut client, None, &newest).await;
        super::fail_unsent(&mut *client.wallet().write().await, &txids, 0);

        assert!(refuses_for_run(&client, &newest).await);
    }

    /// A gap limit of zero lifts the refusal.
    #[test]
    fn a_zero_gap_limit_reserves_without_bound() {
        let mut wallet = wallet_with_gap_limit(0);

        assert!((0..=GAP_LIMIT).all(|_| reserve(&mut wallet).is_ok()));
    }
}

#[cfg(test)]
mod op_return {
    use pepper_sync::keys::transparent::TransparentScope;
    use zcash_primitives::transaction::TxId;
    use zcash_protocol::value::Zatoshis;

    use crate::data::proposal::{OpReturnProposal, ZingoProposal};
    use crate::lightclient::LightClient;
    use crate::lightclient::error::{LightClientError, SendError};
    use crate::testutils::synthetic_wallet::SyntheticWalletBuilder;
    use crate::wallet::error::WalletError;
    use crate::wallet::transparent::OpReturnData;

    const ACCOUNT: zip32::AccountId = zip32::AccountId::ZERO;

    async fn client() -> LightClient {
        let wallet = SyntheticWalletBuilder::new(zingo_test_vectors::seeds::HOSPITAL_MUSEUM_SEED)
            .orchard_note(1_000_000)
            .build();
        LightClient::new_for_test(wallet).await
    }

    async fn proposal(client: &mut LightClient) -> OpReturnProposal {
        client
            .create_op_return_proposal(
                zingo_test_vectors::EXT_TADDR,
                Zatoshis::const_from_u64(100_000),
                OpReturnData::new(b"payload".to_vec()).unwrap(),
                ACCOUNT,
            )
            .await
            .unwrap()
    }

    async fn reserved_refund_addresses(client: &LightClient) -> usize {
        client
            .wallet()
            .read()
            .await
            .transparent_addresses()
            .keys()
            .filter(|id| id.scope() == TransparentScope::Refund)
            .count()
    }

    /// A proposal whose source address another send reserved is refused.
    /// Nothing is reserved or sent. The other reservation is untouched.
    #[tokio::test]
    async fn stale_source_address_is_refused() {
        let mut client = client().await;
        let proposal = proposal(&mut client).await;
        client
            .wallet()
            .write()
            .await
            .generate_refund_addresses(1, ACCOUNT)
            .unwrap();

        let result = client.send_op_return(proposal).await;

        assert!(matches!(
            result,
            Err(LightClientError::SendError(
                SendError::OpReturnSourceAddressStale
            ))
        ));
        assert_eq!(reserved_refund_addresses(&client).await, 1);
    }

    /// A deshield that fails before transmission releases the
    /// reservation. An Indexerless client fails at preflight.
    #[tokio::test]
    async fn deshield_failure_before_transmission_releases_the_reservation() {
        let mut client = client().await;
        let proposal = proposal(&mut client).await;

        let result = client.send_op_return(proposal).await;

        assert!(matches!(result, Err(LightClientError::Offline)));
        assert_eq!(reserved_refund_addresses(&client).await, 0);
    }

    /// A proposal with a deshield txid skips the reservation and the
    /// deshield. A failure in the OP_RETURN step stores the proposal
    /// again with that txid and reports it.
    #[tokio::test]
    async fn resume_skips_the_deshield_and_reports_the_txid_on_failure() {
        let mut client = client().await;
        let deshield_txid = TxId::from_bytes([9u8; 32]);
        let proposal = proposal(&mut client)
            .await
            .with_deshield_txid(deshield_txid);

        let result = client.send_op_return(proposal).await;

        match result {
            Err(LightClientError::SendError(SendError::OpReturnAfterDeshield {
                deshield_txid: reported,
                op_return_txid,
                source,
            })) => {
                assert_eq!(reported, deshield_txid);
                assert_eq!(op_return_txid, None);
                assert!(matches!(
                    *source,
                    LightClientError::SendError(SendError::OpReturn(
                        WalletError::TransactionNotFound(_)
                    ))
                ));
            }
            other => panic!("expected OpReturnAfterDeshield, got {other:?}"),
        }
        assert_eq!(reserved_refund_addresses(&client).await, 0);
        match client.wallet().write().await.take_proposal() {
            Some(ZingoProposal::OpReturn(stored)) => {
                assert_eq!(stored.deshield_txid(), Some(deshield_txid));
            }
            other => panic!("expected the proposal stored again, got {other:?}"),
        }
    }

    /// The stale check and the release do not apply to a resumed send.
    /// Another reservation made after the deshield does not refuse it.
    #[tokio::test]
    async fn resume_ignores_the_stale_check() {
        let mut client = client().await;
        let proposal = proposal(&mut client)
            .await
            .with_deshield_txid(TxId::from_bytes([9u8; 32]));
        client
            .wallet()
            .write()
            .await
            .generate_refund_addresses(1, ACCOUNT)
            .unwrap();

        let result = client.send_op_return(proposal).await;

        assert!(matches!(
            result,
            Err(LightClientError::SendError(
                SendError::OpReturnAfterDeshield { .. }
            ))
        ));
        assert_eq!(reserved_refund_addresses(&client).await, 1);
    }
}

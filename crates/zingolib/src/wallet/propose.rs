//! creating proposals from wallet data

use zcash_address::ZcashAddress;
use zcash_client_backend::{
    data_api::{
        MaxSpendMode,
        wallet::{
            ConfirmationsPolicy,
            input_selection::{GreedyInputSelector, LockedInputPolicy, SpendPolicy},
            propose_send_max_transfer,
        },
    },
    fees::{DustAction, DustOutputPolicy},
    zip321::TransactionRequest,
};
use zcash_protocol::{
    ShieldedPool,
    consensus::{BlockHeight, NetworkUpgrade, Parameters},
    memo::{Memo, MemoBytes},
    value::Zatoshis,
};

use super::{
    LightWallet,
    error::{ProposeSendError, ProposeShieldError, WalletError},
};
use crate::{
    config::RuntimeChainType,
    data::{
        proposal::{ProportionalFeeProposal, ZingoProposal},
        receivers::{Receiver, transaction_request_from_receivers},
    },
};

/// How many times [`LightWallet::create_send_all_proposal`] proposes a
/// send-all request, the first attempt included. Each retry can surface
/// only one more fee step that the sizing pass left unpriced, and one
/// such step is known: the change output the send path always writes.
/// The remaining attempts cover a selection that shifts under the
/// reduced amount.
///
/// This may not be the best solution. The correct one would require a change upstream.
const SEND_ALL_PROPOSAL_ATTEMPTS: u32 = 4;

/// ```
/// use zcash_protocol::ShieldedPool;
/// use zcash_protocol::consensus::{NetworkUpgrade, Parameters};
/// use zingolib::config::ChainType;
/// use zingolib::wallet::propose::payment_pool;
///
/// let activation = ChainType::Testnet
///     .activation_height(NetworkUpgrade::Nu6_3)
///     .expect("testnet activates NU6.3");
/// assert_eq!(payment_pool(&ChainType::Testnet, activation), ShieldedPool::Ironwood);
/// assert_eq!(payment_pool(&ChainType::Testnet, activation - 1), ShieldedPool::Orchard);
/// ```
pub fn payment_pool(chain: &impl Parameters, chain_height: BlockHeight) -> ShieldedPool {
    if chain
        .activation_height(NetworkUpgrade::Nu6_3)
        .is_some_and(|ironwood_height| chain_height >= ironwood_height)
    {
        ShieldedPool::Ironwood
    } else {
        ShieldedPool::Orchard
    }
}

impl LightWallet {
    /// Creates a proposal from a transaction request using the wallet's base chain parameters.
    #[cfg(test)]
    pub(crate) fn create_send_proposal(
        &mut self,
        request: TransactionRequest,
        account_id: zip32::AccountId,
    ) -> Result<ProportionalFeeProposal, ProposeSendError> {
        let chain = RuntimeChainType::from_base(self.chain_type);
        self.create_send_proposal_on_chain(request, account_id, chain)
    }

    /// Creates a proposal from a transaction request against stack-scoped `chain` parameters.
    pub(crate) fn create_send_proposal_on_chain(
        &mut self,
        request: TransactionRequest,
        account_id: zip32::AccountId,
        chain: RuntimeChainType,
    ) -> Result<ProportionalFeeProposal, ProposeSendError> {
        let memo = self.change_memo_from_transaction_request(&request);
        let input_selector = GreedyInputSelector::new();
        let chain_height =
            self.sync_state
                .last_known_chain_height()
                .ok_or(ProposeSendError::Proposal(
                    zcash_client_backend::data_api::error::Error::ScanRequired,
                ))?;
        let change_strategy = zcash_client_backend::fees::zip317::SingleOutputChangeStrategy::new(
            self.effective_fee_rule(),
            Some(memo),
            payment_pool(&chain, chain_height),
            DustOutputPolicy::new(DustAction::AllowDustChange, None),
        );

        let proposal = zcash_client_backend::data_api::wallet::propose_transfer::<
            LightWallet,
            RuntimeChainType,
            GreedyInputSelector<LightWallet>,
            zcash_client_backend::fees::zip317::SingleOutputChangeStrategy<
                zcash_primitives::transaction::fees::zip317::FeeRule,
                LightWallet,
            >,
            WalletError,
        >(
            self,
            &chain,
            account_id,
            &input_selector,
            &change_strategy,
            request,
            // TODO: replace wallet min_confirmations field with confirmation policy to unify for all proposals
            ConfirmationsPolicy::new_symmetrical(self.wallet_settings.min_confirmations, false),
            &SpendPolicy::default(),
            None,
            None,
        )
        .map_err(ProposeSendError::Proposal)?;

        reject_zip219_sapling_deposit(&chain, &proposal).map_err(|err| {
            ProposeSendError::Proposal(zcash_client_backend::data_api::error::Error::DataSource(
                err,
            ))
        })?;
        Ok(proposal)
    }

    /// Creates a proposal that sends the whole shielded spendable balance,
    /// less the fee, to `address`, against stack-scoped `chain` parameters.
    ///
    /// A send-max proposal over every spendable note sizes the send. The
    /// proposal returned comes from [`Self::create_send_proposal_on_chain`], the
    /// path a plain send of the same amount takes, so the two agree on the
    /// fee and the send-all keeps the change memo.
    ///
    /// Sizing prices step 0 with no change output, while the send path
    /// always writes one, so the sized amount can overshoot what the
    /// selected notes cover. An `InsufficientFunds` answer names that
    /// shortfall, the recipient amount drops by it, and the request goes
    /// out again, up to [`SEND_ALL_PROPOSAL_ATTEMPTS`] times.
    ///
    /// If the amount never balances, the send-max proposal is returned.
    pub(crate) fn create_send_all_proposal_on_chain(
        &mut self,
        address: ZcashAddress,
        memo: Option<MemoBytes>,
        account_id: zip32::AccountId,
        chain: RuntimeChainType,
    ) -> Result<ProportionalFeeProposal, ProposeSendError> {
        let sizing = self.propose_send_max(address.clone(), memo.clone(), account_id, chain)?;
        let mut amount = recipient_amount(&sizing);

        let request = |amount: Zatoshis| {
            transaction_request_from_receivers(vec![Receiver::new(
                address.clone(),
                amount,
                memo.clone(),
            )])
        };

        for _ in 0..SEND_ALL_PROPOSAL_ATTEMPTS {
            let attempt = self.create_send_proposal_on_chain(request(amount)?, account_id, chain);
            let Err(ProposeSendError::Proposal(
                zcash_client_backend::data_api::error::Error::InsufficientFunds {
                    required,
                    available,
                },
            )) = &attempt
            else {
                return attempt;
            };
            match send_all_correction(amount, *required, *available) {
                SendAllCorrection::Retry(corrected_amount) => amount = corrected_amount,
                SendAllCorrection::NothingToSend => return attempt,
                SendAllCorrection::Unbalanced => break,
            }
        }
        Ok(sizing)
    }

    fn propose_send_max(
        &mut self,
        address: ZcashAddress,
        memo: Option<MemoBytes>,
        account_id: zip32::AccountId,
        chain: RuntimeChainType,
    ) -> Result<ProportionalFeeProposal, ProposeSendError> {
        let confirmations_policy =
            ConfirmationsPolicy::new_symmetrical(self.wallet_settings.min_confirmations, false);

        let proposal = propose_send_max_transfer::<
            LightWallet,
            RuntimeChainType,
            zcash_primitives::transaction::fees::zip317::FeeRule,
            WalletError,
        >(
            self,
            &chain,
            account_id,
            &[
                ShieldedPool::Ironwood,
                ShieldedPool::Orchard,
                ShieldedPool::Sapling,
            ],
            &self.effective_fee_rule(),
            address,
            memo,
            MaxSpendMode::MaxSpendable,
            confirmations_policy,
            &LockedInputPolicy::Exclude,
            None,
        )
        .map_err(ProposeSendError::Proposal)?;

        reject_zip219_sapling_deposit(&chain, &proposal).map_err(|err| {
            ProposeSendError::Proposal(zcash_client_backend::data_api::error::Error::DataSource(
                err,
            ))
        })?;
        Ok(proposal)
    }

    /// The shield operation consumes a proposal that transfers value
    /// into the Orchard pool, using the wallet's base chain parameters.
    #[cfg(test)]
    pub(crate) fn create_shield_proposal(
        &mut self,
        account_id: zip32::AccountId,
    ) -> Result<crate::data::proposal::ProportionalFeeShieldProposal, ProposeShieldError> {
        let chain = RuntimeChainType::from_base(self.chain_type);
        self.create_shield_proposal_on_chain(account_id, chain)
    }

    /// The shield operation consumes a proposal that transfers value
    /// into the Orchard pool, against stack-scoped `chain` parameters.
    ///
    /// The proposal is generated with this method, which operates on
    /// the balance transparent pool, without other input.
    /// In other words, shield does not take a user-specified amount
    /// to shield, rather it consumes all transparent value in the wallet that
    /// can be consumed without costing more in zip317 fees than is being transferred.
    pub(crate) fn create_shield_proposal_on_chain(
        &mut self,
        account_id: zip32::AccountId,
        chain: RuntimeChainType,
    ) -> Result<crate::data::proposal::ProportionalFeeShieldProposal, ProposeShieldError> {
        let input_selector = GreedyInputSelector::new();
        let change_strategy = zcash_client_backend::fees::zip317::SingleOutputChangeStrategy::new(
            self.effective_fee_rule(),
            None,
            ShieldedPool::Orchard,
            DustOutputPolicy::new(DustAction::AllowDustChange, None),
        );

        // TODO: store t addrs as concrete types instead of encoded
        let transparent_addresses = self
            .transparent_addresses
            .values()
            .map(|address| {
                crate::wallet::keys::transparent_address_from_encoded(
                    chain.network_type(),
                    address,
                )
            })
            .collect::<Result<Vec<_>, zcash_address::ParseError>>()?;

        let proposed_shield = zcash_client_backend::data_api::wallet::propose_shielding::<
            LightWallet,
            RuntimeChainType,
            GreedyInputSelector<LightWallet>,
            zcash_client_backend::fees::zip317::SingleOutputChangeStrategy<
                zcash_primitives::transaction::fees::zip317::FeeRule,
                LightWallet,
            >,
            WalletError,
        >(
            self,
            &chain,
            &input_selector,
            &change_strategy,
            Zatoshis::const_from_u64(10_000),
            &transparent_addresses,
            account_id,
            // TODO: replace wallet min_confirmations field with confirmation policy to unify for all proposals
            ConfirmationsPolicy::new_symmetrical(self.wallet_settings.min_confirmations, false),
            zcash_client_backend::data_api::CoinbaseFilter::AllTransparentOutputs,
            None,
        )
        .map_err(ProposeShieldError::Component)?;

        for step in proposed_shield.steps().iter() {
            if step
                .balance()
                .proposed_change()
                .iter()
                .fold(0, |total_out, output| total_out + output.value().into_u64())
                == 0
            {
                return Err(ProposeShieldError::InsufficientFunds);
            }
        }

        reject_zip219_sapling_deposit(&chain, &proposed_shield).map_err(|err| {
            ProposeShieldError::Component(zcash_client_backend::data_api::error::Error::DataSource(
                err,
            ))
        })?;

        Ok(proposed_shield)
    }

    /// Stores a proposal in the `send_proposal` field.
    /// This field must be populated in order to then construct and transmit transactions.
    pub(crate) fn store_proposal(&mut self, proposal: ZingoProposal) {
        self.send_proposal = Some(proposal);
    }

    /// Takes the proposal from the `send_proposal` field, leaving the field empty.
    pub(crate) fn take_proposal(&mut self) -> Option<ZingoProposal> {
        self.send_proposal.take()
    }

    /// The deshield txid of a stored OP_RETURN proposal that waits for
    /// `send_stored_proposal` to resume it.
    pub fn pending_op_return_deshield(&self) -> Option<zcash_protocol::TxId> {
        match &self.send_proposal {
            Some(ZingoProposal::OpReturn(proposal)) => proposal.deshield_txid(),
            _ => None,
        }
    }

    fn change_memo_from_transaction_request(&self, request: &TransactionRequest) -> MemoBytes {
        let recipient_uas = request
            .payments()
            .values()
            .filter_map(|payment| {
                payment
                    .recipient_address()
                    .clone()
                    .convert_if_network::<zcash_keys::address::Address>(
                        self.chain_type.network_type(),
                    )
                    .ok()
            })
            .filter_map(|address| match address {
                zcash_keys::address::Address::Unified(unified_address) => Some(*unified_address),
                _ => None,
            })
            .collect::<Vec<_>>();
        let uas_bytes = match zl_common::memo::create_wallet_internal_memo(
            &self.chain_type,
            recipient_uas.as_slice(),
        ) {
            Ok(packed) => {
                if packed.recorded < recipient_uas.len() {
                    log::error!(
                        "The memo field holds {} of the {} recipient addresses of this send. \
                         After a rescan the wallet will not display the sent-to address of the \
                         rest. This is a visual error only. The correct addresses were sent to.",
                        packed.recorded,
                        recipient_uas.len()
                    );
                }
                packed.bytes
            }
            Err(e) => {
                log::error!(
                    "Could not write uas to memo field: {e}\n\
        Your wallet will display an incorrect sent-to address. This is a visual error only.\n\
        The correct address was sent to."
                );
                [0; zl_common::memo::MEMO_LEN]
            }
        };
        MemoBytes::from(Memo::Arbitrary(Box::new(uas_bytes)))
    }
}

/// Enforces ZIP 219 (Sapling pool deposit closure) when NU8 is active at the
/// proposal's target height:
///
/// 1. Consensus rule: rejects any step whose Sapling outputs (recipient
///    payments + Sapling change) exceed its Sapling inputs
///    (`valueBalanceSapling < 0`).
/// 2. Wallet rule (ZIP 219): rejects any step that contains a Sapling output
///    (payment or change) together with any Orchard, Ironwood, or transparent
///    input — even if Sapling inputs alone exceed Sapling outputs.
///
/// Pure Sapling withdrawals (`sapling_outputs == 0`) and pure Sapling-to-Sapling
/// spends (only Sapling inputs, with `sapling_outputs <= sapling_inputs`)
/// remain permitted.
fn reject_zip219_sapling_deposit<NoteRef>(
    chain: &impl Parameters,
    proposal: &zcash_client_backend::proposal::Proposal<
        zcash_primitives::transaction::fees::zip317::FeeRule,
        NoteRef,
    >,
) -> Result<(), WalletError> {
    let target_height: BlockHeight = proposal.min_target_height().into();
    if !chain.is_nu_active(NetworkUpgrade::Nu8, target_height) {
        return Ok(());
    }

    for step in proposal.steps().iter() {
        let mut sapling_inputs: u64 = 0;
        let mut has_non_sapling_input = !step.transparent_inputs().is_empty();
        for note in step
            .shielded_inputs()
            .into_iter()
            .flat_map(|inputs| inputs.notes().iter())
        {
            match note.note() {
                zcash_client_backend::wallet::Note::Sapling(_) => {
                    sapling_inputs = sapling_inputs.saturating_add(u64::from(note.note().value()));
                }
                _ => {
                    has_non_sapling_input = true;
                }
            }
        }

        let payment_pools = step.payment_pools();
        let mut has_sapling_output = false;
        let mut sapling_payments: u64 = 0;
        for (idx, payment) in step.transaction_request().payments() {
            if payment_pools.get(idx) == Some(&zcash_protocol::PoolType::SAPLING) {
                has_sapling_output = true;
                if let Some(amount) = payment.amount() {
                    sapling_payments = sapling_payments.saturating_add(u64::from(amount));
                }
            }
        }

        let mut sapling_change: u64 = 0;
        for change in step.balance().proposed_change() {
            if change.output_pool() == zcash_protocol::PoolType::SAPLING {
                has_sapling_output = true;
                sapling_change = sapling_change.saturating_add(u64::from(change.value()));
            }
        }

        let sapling_outputs = sapling_payments.saturating_add(sapling_change);
        if sapling_outputs > sapling_inputs || (has_sapling_output && has_non_sapling_input) {
            return Err(WalletError::SaplingDepositsClosed);
        }
    }

    Ok(())
}

/// The amount of the first payment in a proposal's last step.
pub(crate) fn recipient_amount(proposal: &ProportionalFeeProposal) -> Zatoshis {
    proposal
        .steps()
        .last()
        .transaction_request()
        .payments()
        .get(&0)
        .and_then(|payment| payment.amount())
        .unwrap_or(Zatoshis::ZERO)
}

/// The next step of the send-all correction, once the send path has
/// refused a recipient amount.
#[derive(Debug, PartialEq, Eq)]
enum SendAllCorrection {
    /// Propose again with this recipient amount.
    Retry(Zatoshis),
    /// Balance too small to send anything.
    NothingToSend,
    /// Reducing the amount cannot help.
    Unbalanced,
}

/// Classifies the send path's refusal of `amount`, which reported the
/// selected inputs as `available` against the `required` total.
fn send_all_correction(
    amount: Zatoshis,
    required: Zatoshis,
    available: Zatoshis,
) -> SendAllCorrection {
    let Some(shortfall) = (required - available).filter(|shortfall| *shortfall > Zatoshis::ZERO)
    else {
        return SendAllCorrection::Unbalanced;
    };
    match (amount - shortfall).filter(|corrected| *corrected > Zatoshis::ZERO) {
        Some(corrected) => SendAllCorrection::Retry(corrected),
        None => SendAllCorrection::NothingToSend,
    }
}

#[cfg(test)]
mod send_all_correction {
    use zcash_protocol::value::Zatoshis;

    use super::{SendAllCorrection, send_all_correction};

    fn zats(value: u64) -> Zatoshis {
        Zatoshis::const_from_u64(value)
    }

    #[test]
    fn a_shortfall_below_the_amount_retries_with_the_amount_reduced() {
        assert_eq!(
            send_all_correction(zats(125_000), zats(155_000), zats(150_000)),
            SendAllCorrection::Retry(zats(120_000))
        );
    }

    #[test]
    fn a_shortfall_equal_to_the_amount_leaves_nothing_to_send() {
        assert_eq!(
            send_all_correction(zats(5_000), zats(155_000), zats(150_000)),
            SendAllCorrection::NothingToSend
        );
    }

    #[test]
    fn a_shortfall_above_the_amount_leaves_nothing_to_send() {
        assert_eq!(
            send_all_correction(zats(25_000), zats(1_035_000), zats(1_000_000)),
            SendAllCorrection::NothingToSend
        );
    }

    #[test]
    fn a_refusal_with_no_shortfall_is_unbalanced() {
        assert_eq!(
            send_all_correction(zats(76_000), zats(101_000), zats(160_000)),
            SendAllCorrection::Unbalanced
        );
        assert_eq!(
            send_all_correction(zats(76_000), zats(160_000), zats(160_000)),
            SendAllCorrection::Unbalanced
        );
    }
}

#[cfg(test)]
mod test {
    use zcash_protocol::{PoolType, ShieldedPool};

    use crate::testutils::lightclient::from_inputs::transaction_request_from_send_inputs;
    use crate::testutils::synthetic_wallet::{self, SyntheticWalletBuilder};
    use crate::wallet::keys::unified::ReceiverSelection;

    /// Paying a unified address must target its best receiver: Orchard
    /// whenever the UA carries an orchard receiver, Sapling only when that
    /// is the best on offer. This is the guarantee the LocalNet test
    /// `diversified_addresses_receive_funds_in_best_pool` enforced with a
    /// full zebrad+zingod network. The proposal's payment-pool map states
    /// it directly from synthetic wallet data alone.
    #[test]
    fn proposal_targets_best_pool_per_unified_address() {
        let mut wallet =
            SyntheticWalletBuilder::new(zingo_test_vectors::seeds::HOSPITAL_MUSEUM_SEED)
                .ironwood_note(100_000)
                .build();
        let chain = wallet.chain_type;

        let (_, orchard_only) = wallet
            .generate_unified_address(ReceiverSelection::orchard_only(), zip32::AccountId::ZERO)
            .unwrap();
        let (_, all_shielded) = wallet
            .generate_unified_address(ReceiverSelection::all_shielded(), zip32::AccountId::ZERO)
            .unwrap();
        let (_, sapling_only) = wallet
            .generate_unified_address(ReceiverSelection::sapling_only(), zip32::AccountId::ZERO)
            .unwrap();
        let orchard_only = orchard_only.encode(&chain);
        let all_shielded = all_shielded.encode(&chain);
        let sapling_only = sapling_only.encode(&chain);

        let request = transaction_request_from_send_inputs(vec![
            (orchard_only.as_str(), 10_000, None),
            (all_shielded.as_str(), 10_000, None),
            (sapling_only.as_str(), 10_000, None),
        ])
        .expect("valid send inputs form a request");

        let proposal = wallet
            .create_send_proposal(request, zip32::AccountId::ZERO)
            .expect("synthetic wallet data supports proposing");

        let step = proposal.steps().first();
        let pools = step.payment_pools();
        assert_eq!(
            pools[&0],
            PoolType::Shielded(ShieldedPool::Ironwood),
            "orchard-only UA must be paid in ironwood"
        );
        assert_eq!(
            pools[&1],
            PoolType::Shielded(ShieldedPool::Ironwood),
            "all-shielded UA must be paid in its best pool, ironwood"
        );
        assert_eq!(
            pools[&2],
            PoolType::Shielded(ShieldedPool::Sapling),
            "sapling-only UA must be paid in sapling"
        );
    }

    /// Migrated from libtonode `propose_orchard_dust_to_sapling`: a wallet
    /// holding an ordinary orchard note and a dust note can propose a
    /// cross-pool send to a sapling address.
    /// FIXME: does not assert dust was included in the proposal (carried
    /// over from the original).
    #[test]
    fn propose_orchard_dust_to_sapling() {
        let mut wallet =
            SyntheticWalletBuilder::new(zingo_test_vectors::seeds::HOSPITAL_MUSEUM_SEED)
                .orchard_note(100_000)
                .orchard_note(4_000)
                .build();

        let sapling_destination = synthetic_wallet::external_address(PoolType::SAPLING);

        let request = transaction_request_from_send_inputs(vec![(
            sapling_destination.as_str(),
            10_000,
            None,
        )])
        .expect("valid send inputs form a request");

        wallet
            .create_send_proposal(request, zip32::AccountId::ZERO)
            .expect("orchard funds propose cleanly to a sapling destination");
    }

    /// Proposing a spend of existing funds works from wallet data alone, with
    /// no network. Formerly `#[ignore]`d ("for some reason this does not
    /// work without network"): it loaded an example wallet fixture, and
    /// fixtures deserialize without the confirmed-transaction state
    /// proposing requires. The synthetic builder fabricates that state.
    #[test]
    fn propose_100_000_to_self() {
        let mut wallet =
            SyntheticWalletBuilder::new(zingo_test_vectors::seeds::HOSPITAL_MUSEUM_SEED)
                .orchard_note(200_000)
                .build();

        let pool = PoolType::Shielded(ShieldedPool::Orchard);
        let self_address = wallet.get_address(pool);

        let receivers = vec![(self_address.as_str(), 100_000, None)];
        let request = transaction_request_from_send_inputs(receivers)
            .expect("actually all of this logic oughta be internal to propose");

        wallet
            .create_send_proposal(request, zip32::AccountId::ZERO)
            .expect("can propose from existing data");
    }

    #[test]
    fn zip219_rejects_sapling_deposits_under_nu8_and_allows_sapling_withdrawals() {
        use zcash_protocol::consensus::{BlockHeight, NetworkUpgrade};

        use crate::config::RuntimeChainType;
        use crate::wallet::error::{ProposeSendError, WalletError};

        // Orchard -> Sapling is rejected when NU8 is active.
        let mut orchard_wallet =
            SyntheticWalletBuilder::new(zingo_test_vectors::seeds::HOSPITAL_MUSEUM_SEED)
                .orchard_note(100_000)
                .build();
        let nu8_active_chain = RuntimeChainType::with_upgrade_activation(
            orchard_wallet.chain_type,
            NetworkUpgrade::Nu8,
            BlockHeight::from_u32(1),
        );
        let sapling_dest = synthetic_wallet::external_address(PoolType::SAPLING);
        let request =
            transaction_request_from_send_inputs(vec![(sapling_dest.as_str(), 10_000, None)])
                .unwrap();

        let err = orchard_wallet
            .create_send_proposal_on_chain(request.clone(), zip32::AccountId::ZERO, nu8_active_chain)
            .unwrap_err();
        assert!(
            matches!(
                err,
                ProposeSendError::Proposal(
                    zcash_client_backend::data_api::error::Error::DataSource(
                        WalletError::SaplingDepositsClosed
                    )
                )
            ),
            "expected SaplingDepositsClosed under NU8, got {err:?}"
        );

        // Pre-NU8, the same Orchard -> Sapling send still proposes.
        let pre_nu8_chain = RuntimeChainType::from_base(orchard_wallet.chain_type);
        orchard_wallet
            .create_send_proposal_on_chain(request, zip32::AccountId::ZERO, pre_nu8_chain)
            .expect("pre-NU8 Orchard -> Sapling send still proposes");

        // Mixed Sapling (50k) + Orchard (100k) -> Sapling (80k) is a net deposit (+30k) => rejected!
        let mut mixed_wallet =
            SyntheticWalletBuilder::new(zingo_test_vectors::seeds::HOSPITAL_MUSEUM_SEED)
                .sapling_note(50_000)
                .orchard_note(100_000)
                .build();
        let nu8_mixed = RuntimeChainType::with_upgrade_activation(
            mixed_wallet.chain_type,
            NetworkUpgrade::Nu8,
            BlockHeight::from_u32(1),
        );
        let mixed_req =
            transaction_request_from_send_inputs(vec![(sapling_dest.as_str(), 80_000, None)])
                .unwrap();
        let err = mixed_wallet
            .create_send_proposal_on_chain(mixed_req, zip32::AccountId::ZERO, nu8_mixed)
            .unwrap_err();
        assert!(matches!(
            err,
            ProposeSendError::Proposal(
                zcash_client_backend::data_api::error::Error::DataSource(
                    WalletError::SaplingDepositsClosed
                )
            )
        ));

        // ZIP 219 wallet rule: 45k Sapling payment funded by 50k Sapling + 30k Ironwood
        // inputs has consensus-valid net balance (valueBalanceSapling = +5k >= 0),
        // but mixes a Sapling output with a non-Sapling input => rejected under NU8!
        let mut wallet_rule_wallet =
            SyntheticWalletBuilder::new(zingo_test_vectors::seeds::HOSPITAL_MUSEUM_SEED)
                .sapling_note(50_000)
                .ironwood_note(30_000)
                .build();
        let nu8_wallet_rule = RuntimeChainType::with_upgrade_activation(
            wallet_rule_wallet.chain_type,
            NetworkUpgrade::Nu8,
            BlockHeight::from_u32(1),
        );
        let wallet_rule_req =
            transaction_request_from_send_inputs(vec![(sapling_dest.as_str(), 45_000, None)])
                .unwrap();
        let err = wallet_rule_wallet
            .create_send_proposal_on_chain(
                wallet_rule_req.clone(),
                zip32::AccountId::ZERO,
                nu8_wallet_rule,
            )
            .unwrap_err();
        assert!(
            matches!(
                err,
                ProposeSendError::Proposal(
                    zcash_client_backend::data_api::error::Error::DataSource(
                        WalletError::SaplingDepositsClosed
                    )
                )
            ),
            "expected ZIP 219 wallet rule rejection for 45k Sapling payment with 50k Sapling + 30k Ironwood inputs, got {err:?}"
        );
        // Confirm the exact same mixed-input proposal succeeds pre-NU8 so the test
        // verifies ZIP 219 actually selected both pools rather than failing for insufficient funds.
        let pre_nu8_wallet_rule = RuntimeChainType::from_base(wallet_rule_wallet.chain_type);
        let pre_nu8_mixed = wallet_rule_wallet
            .create_send_proposal_on_chain(
                wallet_rule_req,
                zip32::AccountId::ZERO,
                pre_nu8_wallet_rule,
            )
            .expect("45k Sapling send from 50k Sapling + 30k Ironwood proposes pre-NU8");
        let pre_step = pre_nu8_mixed.steps().first();
        assert!(
            pre_step
                .shielded_inputs()
                .into_iter()
                .flat_map(|i| i.notes().iter())
                .any(|n| !matches!(n.note(), zcash_client_backend::wallet::Note::Sapling(_))),
            "test setup must pull the Ironwood note alongside the Sapling note"
        );

        // Sapling -> Orchard/Ironwood withdrawal under NU8 succeeds (change routes to Ironwood).
        let mut sapling_wallet =
            SyntheticWalletBuilder::new(zingo_test_vectors::seeds::HOSPITAL_MUSEUM_SEED)
                .sapling_note(100_000)
                .build();
        let nu8_sapling = RuntimeChainType::with_upgrade_activation(
            sapling_wallet.chain_type,
            NetworkUpgrade::Nu8,
            BlockHeight::from_u32(1),
        );
        let orchard_dest = synthetic_wallet::external_address(PoolType::ORCHARD);
        let withdraw_req =
            transaction_request_from_send_inputs(vec![(orchard_dest.as_str(), 50_000, None)])
                .unwrap();
        let proposal = sapling_wallet
            .create_send_proposal_on_chain(withdraw_req, zip32::AccountId::ZERO, nu8_sapling)
            .expect("Sapling withdrawal under NU8 must succeed");
        assert!(
            proposal.steps().first().balance().proposed_change().iter().all(|c| {
                c.output_pool() != PoolType::SAPLING
            }),
            "change from Sapling withdrawal under NU8 must not go back into Sapling"
        );
    }
}

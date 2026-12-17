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
    proposal::{MaxTransactionSize, ProposalError, Step},
    zip321::TransactionRequest,
};
use zcash_primitives::transaction::fees::zip317;
use zcash_protocol::{
    PoolType, ShieldedPool,
    consensus::{BlockHeight, NetworkUpgrade, Parameters},
    memo::{Memo, MemoBytes},
    value::Zatoshis,
};
use zl_common::memo::{Recipient, TexHash};

use super::{
    LightWallet,
    error::{ProposeSendError, ProposeShieldError, WalletError},
    fit_search::FitBounds,
    output::OutputRef,
};
use crate::{
    config::ChainType,
    data::proposal::{ProportionalFeeProposal, ZingoProposal},
};
use zcash_keys::address::TransparentReceiver;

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
pub fn payment_pool(chain: &ChainType, chain_height: BlockHeight) -> ShieldedPool {
    if chain
        .activation_height(NetworkUpgrade::Nu6_3)
        .is_some_and(|ironwood_height| chain_height >= ironwood_height)
    {
        ShieldedPool::Ironwood
    } else {
        ShieldedPool::Orchard
    }
}

fn refuse_sapling_deposit(
    chain: &ChainType,
    proposal: ProportionalFeeProposal,
) -> Result<ProportionalFeeProposal, ProposeSendError> {
    let sapling_is_closed = chain.is_nu_active(
        NetworkUpgrade::Nu8,
        BlockHeight::from(proposal.min_target_height()),
    );
    if sapling_is_closed && proposal.steps().iter().any(deposits_into_sapling) {
        Err(ProposeSendError::SaplingPoolClosed)
    } else {
        Ok(proposal)
    }
}

// same sum as the transaction builder's: Sapling outputs, change included, against Sapling spends
fn deposits_into_sapling(step: &Step<OutputRef>) -> bool {
    let spent = step
        .shielded_inputs()
        .into_iter()
        .flat_map(|inputs| inputs.notes())
        .map(|received| received.note())
        .filter(|note| note.pool() == ShieldedPool::Sapling)
        .map(|note| note.value().into_u64())
        .sum::<u64>();
    let payments = step.transaction_request().payments();
    let paid = step
        .payment_pools()
        .iter()
        .filter(|(_, pool)| **pool == PoolType::SAPLING)
        .filter_map(|(index, _)| payments.get(index)?.amount())
        .map(Zatoshis::into_u64)
        .sum::<u64>();
    let change = step
        .balance()
        .proposed_change()
        .iter()
        .filter(|change| change.output_pool() == PoolType::SAPLING)
        .map(|change| change.value().into_u64())
        .sum::<u64>();

    paid + change > spent
}

impl LightWallet {
    /// Creates a proposal from a transaction request.
    pub(crate) fn create_send_proposal(
        &mut self,
        request: TransactionRequest,
        account_id: zip32::AccountId,
    ) -> Result<ProportionalFeeProposal, ProposeSendError> {
        self.create_send_proposal_for_tex(request, account_id, Vec::new())
    }

    /// Creates a proposal from a transaction request whose change memo also
    /// records `later_tex_recipients`, the TEX addresses a later transaction
    /// pays with the funds this request moves.
    pub(crate) fn create_send_proposal_for_tex(
        &mut self,
        request: TransactionRequest,
        account_id: zip32::AccountId,
        later_tex_recipients: Vec<TexHash>,
    ) -> Result<ProportionalFeeProposal, ProposeSendError> {
        let memo = self.change_memo_from_transaction_request(&request, later_tex_recipients);
        let input_selector = GreedyInputSelector::new();
        let chain_height = self.sync_state.last_known_chain_height().ok_or_else(|| {
            ProposeSendError::Proposal(Box::new(
                zcash_client_backend::data_api::error::Error::ScanRequired,
            ))
        })?;
        let change_strategy = zcash_client_backend::fees::zip317::SingleOutputChangeStrategy::new(
            zip317::FeeRule::standard(),
            Some(memo),
            payment_pool(&self.chain_type, chain_height),
            DustOutputPolicy::new(DustAction::AllowDustChange, None),
        );
        let chain_type = self.chain_type;

        zcash_client_backend::data_api::wallet::propose_transfer::<
            LightWallet,
            ChainType,
            GreedyInputSelector<LightWallet>,
            zcash_client_backend::fees::zip317::SingleOutputChangeStrategy<
                zip317::FeeRule,
                LightWallet,
            >,
            WalletError,
        >(
            self,
            &chain_type,
            account_id,
            &input_selector,
            &change_strategy,
            request,
            // TODO: replace wallet min_confirmations field with confirmation policy to unify for all proposals
            ConfirmationsPolicy::new_symmetrical(self.wallet_settings.min_confirmations, false),
            &SpendPolicy::default(),
            MaxTransactionSize::ZIP_273_DEFAULT,
            None,
            None,
        )
        .map_err(|error| ProposeSendError::Proposal(Box::new(error)))
        .and_then(|proposal| refuse_sapling_deposit(&chain_type, proposal))
    }

    pub(crate) fn create_sendall_shielded_proposal(
        &mut self,
        address: ZcashAddress,
        memo: Option<MemoBytes>,
        account_id: zip32::AccountId,
    ) -> Result<ProportionalFeeProposal, ProposeSendError> {
        let mut best =
            self.attempt_sendall_shielded_proposal(address.clone(), memo.clone(), account_id);
        let Some(offered) = notes_beyond_a_limit(&best) else {
            return best;
        };
        let mut bounds = FitBounds::below(offered);
        while let Some(trial) = bounds.next_trial() {
            let attempt = self.offering_at_most(trial, |wallet| {
                wallet.attempt_sendall_shielded_proposal(address.clone(), memo.clone(), account_id)
            });
            let fits = notes_beyond_a_limit(&attempt).is_none();
            bounds = bounds.narrowed_by(trial, fits);
            if fits {
                best = attempt;
            }
        }
        best
    }

    fn offering_at_most<T>(&mut self, cap: usize, propose: impl FnOnce(&mut Self) -> T) -> T {
        let previous = self.offered_note_cap.replace(cap);
        let proposed = propose(self);
        self.offered_note_cap = previous;
        proposed
    }

    fn attempt_sendall_shielded_proposal(
        &mut self,
        address: ZcashAddress,
        memo: Option<MemoBytes>,
        account_id: zip32::AccountId,
    ) -> Result<ProportionalFeeProposal, ProposeSendError> {
        let chain_type = self.chain_type;
        let confirmations_policy =
            ConfirmationsPolicy::new_symmetrical(self.wallet_settings.min_confirmations, false);

        propose_send_max_transfer::<LightWallet, ChainType, zip317::FeeRule, WalletError>(
            self,
            &chain_type,
            account_id,
            &[
                ShieldedPool::Ironwood,
                ShieldedPool::Orchard,
                ShieldedPool::Sapling,
            ],
            &zip317::FeeRule::standard(),
            address,
            memo,
            MaxSpendMode::MaxSpendable,
            confirmations_policy,
            &LockedInputPolicy::Exclude,
            MaxTransactionSize::ZIP_273_DEFAULT,
            None,
        )
        .map_err(|error| ProposeSendError::Proposal(Box::new(error)))
        .and_then(|proposal| refuse_sapling_deposit(&chain_type, proposal))
    }

    /// The shield operation consumes a proposal that transfers value
    /// into the Orchard pool.
    ///
    /// The proposal is generated with this method, which operates on
    /// the balance transparent pool, without other input.
    /// In other words, shield does not take a user-specified amount
    /// to shield, rather it consumes all transparent value in the wallet that
    /// can be consumed without costing more in zip317 fees than is being transferred.
    pub(crate) fn create_shield_proposal(
        &mut self,
        account_id: zip32::AccountId,
    ) -> Result<crate::data::proposal::ProportionalFeeShieldProposal, ProposeShieldError> {
        let input_selector = GreedyInputSelector::new();
        let change_strategy = zcash_client_backend::fees::zip317::SingleOutputChangeStrategy::new(
            zip317::FeeRule::standard(),
            None,
            ShieldedPool::Orchard,
            DustOutputPolicy::new(DustAction::AllowDustChange, None),
        );
        let chain_type = self.chain_type;

        let transparent_addresses: Vec<TransparentReceiver> = self
            .transparent_addresses()
            .into_values()
            .map(TransparentReceiver::from)
            .collect();

        let proposed_shield = zcash_client_backend::data_api::wallet::propose_shielding::<
            LightWallet,
            ChainType,
            GreedyInputSelector<LightWallet>,
            zcash_client_backend::fees::zip317::SingleOutputChangeStrategy<
                zip317::FeeRule,
                LightWallet,
            >,
            WalletError,
        >(
            self,
            &chain_type,
            &input_selector,
            &change_strategy,
            Zatoshis::const_from_u64(10_000),
            &transparent_addresses,
            account_id,
            // TODO: replace wallet min_confirmations field with confirmation policy to unify for all proposals
            ConfirmationsPolicy::new_symmetrical(self.wallet_settings.min_confirmations, false),
            zcash_client_backend::data_api::CoinbaseFilter::AllTransparentOutputs,
            MaxTransactionSize::ZIP_273_DEFAULT,
            None,
        )
        .map_err(|error| ProposeShieldError::Component(Box::new(error)))?;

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

    fn change_memo_from_transaction_request(
        &self,
        request: &TransactionRequest,
        later_tex_recipients: Vec<TexHash>,
    ) -> MemoBytes {
        let (tex_recipients, unified_recipients): (Vec<_>, Vec<_>) = request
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
                zcash_keys::address::Address::Unified(unified_address) => {
                    Some(Recipient::Unified(unified_address))
                }
                zcash_keys::address::Address::Tex(hash) => Some(Recipient::Tex(hash)),
                _ => None,
            })
            .partition(|recipient| matches!(recipient, Recipient::Tex(_)));
        let recipients = later_tex_recipients
            .into_iter()
            .map(Recipient::Tex)
            .chain(tex_recipients)
            .chain(unified_recipients)
            .collect::<Vec<_>>();
        let uas_bytes = match zl_common::memo::create_wallet_internal_memo(
            &self.chain_type,
            recipients.as_slice(),
        ) {
            Ok(packed) => {
                if packed.recorded < recipients.len() {
                    log::error!(
                        "The memo field holds {} of the {} recipient addresses of this send. \
                         After a rescan the wallet will not display the sent-to address of the \
                         rest. This is a visual error only. The correct addresses were sent to.",
                        packed.recorded,
                        recipients.len()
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

fn notes_beyond_a_limit(
    attempt: &Result<ProportionalFeeProposal, ProposeSendError>,
) -> Option<usize> {
    let Err(ProposeSendError::Proposal(refusal)) = attempt else {
        return None;
    };
    let zcash_client_backend::data_api::error::Error::Proposal(refusal) = refusal.as_ref() else {
        return None;
    };
    match refusal {
        ProposalError::TransactionTooLarge {
            sapling_input_count,
            orchard_input_count,
            ironwood_input_count,
            ..
        } => Some(
            sapling_input_count
                .saturating_add(*orchard_input_count)
                .saturating_add(*ironwood_input_count),
        ),
        ProposalError::ShieldedActionLimitExceeded(exceeded) => {
            let counts = exceeded.counts();
            Some(
                counts
                    .sapling_spends()
                    .saturating_add(counts.orchard_actions())
                    .saturating_add(counts.ironwood_actions()),
            )
        }
        _ => None,
    }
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

#[cfg(test)]
mod test {
    use zcash_address::ZcashAddress;
    use zcash_client_backend::data_api::MaxSpendMode;
    use zcash_client_backend::data_api::wallet::input_selection::LockedInputPolicy;
    use zcash_client_backend::data_api::wallet::{ConfirmationsPolicy, propose_send_max_transfer};
    use zcash_client_backend::proposal::MaxTransactionSize;
    use zcash_primitives::transaction::fees::zip317;
    use zcash_protocol::{PoolType, ShieldedPool};

    use crate::config::ChainType;
    use crate::testutils::lightclient::from_inputs::transaction_request_from_send_inputs;
    use crate::testutils::synthetic_wallet::{self, SyntheticWalletBuilder};
    use crate::wallet::LightWallet;
    use crate::wallet::error::WalletError;
    use crate::wallet::keys::unified::ReceiverSelection;

    fn librustzcash_sizes_a_send_all(wallet: &mut LightWallet, destination: ZcashAddress) -> bool {
        let chain_type = wallet.chain_type();
        let confirmations =
            ConfirmationsPolicy::new_symmetrical(wallet.wallet_settings.min_confirmations, false);
        propose_send_max_transfer::<LightWallet, ChainType, zip317::FeeRule, WalletError>(
            wallet,
            &chain_type,
            zip32::AccountId::ZERO,
            &[
                ShieldedPool::Ironwood,
                ShieldedPool::Orchard,
                ShieldedPool::Sapling,
            ],
            &zip317::FeeRule::standard(),
            destination,
            None,
            MaxSpendMode::MaxSpendable,
            confirmations,
            &LockedInputPolicy::Exclude,
            MaxTransactionSize::ZIP_273_DEFAULT,
            None,
        )
        .is_ok()
    }

    #[test]
    fn a_send_all_proposes_for_every_wallet_whose_sizing_fits() {
        const NOTE_COUNTS_AROUND_THE_SIZE_LIMIT: std::ops::RangeInclusive<u32> = 85..=105;
        let destination = synthetic_wallet::external_zcash_address(PoolType::Transparent);

        let outcomes: Vec<(u32, bool)> = NOTE_COUNTS_AROUND_THE_SIZE_LIMIT
            .map(|count| (count, synthetic_wallet::fragmented_orchard_wallet(count)))
            .filter_map(|(count, mut wallet)| {
                librustzcash_sizes_a_send_all(&mut wallet, destination.clone()).then(|| {
                    let send_all = wallet.create_sendall_shielded_proposal(
                        destination.clone(),
                        None,
                        zip32::AccountId::ZERO,
                    );
                    (count, send_all.is_ok())
                })
            })
            .collect();

        let refused: Vec<u32> = outcomes
            .iter()
            .filter(|(_, proposed)| !proposed)
            .map(|(count, _)| *count)
            .collect();
        assert!(!outcomes.is_empty(), "no note count in the range fits");
        assert_eq!(
            refused,
            Vec::<u32>::new(),
            "note counts that librustzcash sizes but whose send-all is refused"
        );
    }

    /// Paying a unified address must target its best receiver: Orchard
    /// whenever the UA carries an orchard receiver, Sapling only when that
    /// is the best on offer. This is the guarantee the LocalNet test
    /// `diversified_addresses_receive_funds_in_best_pool` enforced with a
    /// full zebrad+zingod network. The proposal's payment-pool map states
    /// it directly from synthetic wallet data alone.
    #[test]
    fn proposal_targets_best_pool_per_unified_address() {
        let mut wallet = SyntheticWalletBuilder::new(
            crate::testutils::test_vectors::seeds::HOSPITAL_MUSEUM_SEED,
        )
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
        let mut wallet = SyntheticWalletBuilder::new(
            crate::testutils::test_vectors::seeds::HOSPITAL_MUSEUM_SEED,
        )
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
        let mut wallet = SyntheticWalletBuilder::new(
            crate::testutils::test_vectors::seeds::HOSPITAL_MUSEUM_SEED,
        )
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
    fn an_overflowing_change_memo_keeps_the_later_tex_recipient() {
        use zcash_protocol::memo::Memo;
        use zl_common::memo;

        const LATER_TEX_RECIPIENT: memo::TexHash = [7; memo::TEX_HASH_LEN];
        const OVERFLOWING_PAYMENT_COUNT: usize = 16;
        const PAYMENT: u64 = 10_000;
        let wallet = SyntheticWalletBuilder::new(
            crate::testutils::test_vectors::seeds::HOSPITAL_MUSEUM_SEED,
        )
        .build();
        let unified_address = synthetic_wallet::external_address(PoolType::ORCHARD);
        let request =
            transaction_request_from_send_inputs(vec![
                (unified_address.as_str(), PAYMENT, None);
                OVERFLOWING_PAYMENT_COUNT
            ])
            .expect("payments of a valid amount to a valid address form a request");

        let change_memo =
            wallet.change_memo_from_transaction_request(&request, vec![LATER_TEX_RECIPIENT]);

        let Ok(Memo::Arbitrary(encoded)) = Memo::try_from(&change_memo) else {
            panic!("the wallet's encoded memo is an arbitrary memo")
        };
        let parse =
            || memo::parse_zingo_memo(*encoded).expect("the wallet reads the memo it wrote");
        assert!(parse().into_unified_addresses().len() < OVERFLOWING_PAYMENT_COUNT);
        assert_eq!(parse().into_tex_recipients(), [LATER_TEX_RECIPIENT]);
    }
}

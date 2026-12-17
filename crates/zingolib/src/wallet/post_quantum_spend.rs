//! Wallet's ZIP 273 post-quantum outputs as inputs of a `zcash_client_backend` proposal.
//!
//! - Selection contract = `InputSource::select_spendable_pq_outputs` (largest value first, post-fee bound, byte budget)
//! - Key of each input = ZIP 333 key of `TransparentAddressBook` (no key held → output not offered)

use std::collections::BTreeSet;

use secrecy::SecretVec;
use zcash_client_backend::data_api::{CoinbaseFilter, TargetValue};
use zcash_client_backend::proposal::Proposal;
use zcash_client_backend::wallet::{Exposure, TransparentAddressMetadata, WalletTransparentOutput};
use zcash_keys::address::TransparentReceiver;
use zcash_keys::keys::transparent::pq::{PqKeyIndex, PqKeyOrigin, SeedPqSigner};
use zcash_primitives::transaction::TxVersion;
use zcash_primitives::transaction::coinbase::is_coinbase;
use zcash_primitives::transaction::fees::FeeRule;
use zcash_primitives::transaction::fees::transparent::{InputSize, InputView};
use zcash_primitives::transaction::fees::zip317;
use zcash_protocol::consensus::BlockHeight;
use zcash_protocol::value::Zatoshis;
use zcash_transparent::bundle::{OutPoint, pq::bonsai};

use pepper_sync::keys::transparent::TransparentScope;
use pepper_sync::wallet::{KeyIdInterface, OnChainTransparentOutput, OutputInterface};

use super::LightWallet;
use super::error::{PostQuantumSignerError, WalletError};

type PostQuantumInput = WalletTransparentOutput<zip32::AccountId>;

/// Prefix of `candidates` that `InputSource::select_spendable_pq_outputs` returns.
/// - `candidates` in the order they are spent (caller sorts largest value first)
/// - `fee_of_input_bytes(n)` = fee of post-quantum inputs that serialize to `n` bytes in total
pub(super) fn select_post_quantum_inputs(
    candidates: Vec<PostQuantumInput>,
    exclude: &BTreeSet<OutPoint>,
    target_value: TargetValue,
    max_input_bytes: usize,
    fee_of_input_bytes: impl Fn(usize) -> Result<Zatoshis, WalletError>,
) -> Result<Vec<PostQuantumInput>, WalletError> {
    let mut selected: Vec<PostQuantumInput> = Vec::new();
    let mut selected_value = Zatoshis::ZERO;
    let mut selected_bytes: usize = 0;

    for candidate in candidates {
        // 1. outpoint the change strategy named as dust
        if exclude.contains(candidate.outpoint()) {
            continue;
        }

        // 2. stop once the value selected, less the fee of its own inputs, reaches the target
        if let TargetValue::AtLeast(target) = target_value {
            let fee = fee_of_input_bytes(selected_bytes)?;
            let value_after_fee = (selected_value - fee).unwrap_or(Zatoshis::ZERO);
            if value_after_fee >= target {
                break;
            }
        }

        // 3. stop before the input that passes the byte budget
        let InputSize::Pq(candidate_bytes) = candidate.serialized_size(TxVersion::V7) else {
            continue;
        };
        let bytes_with_candidate = selected_bytes.saturating_add(candidate_bytes);
        if bytes_with_candidate > max_input_bytes {
            break;
        }

        // 4. take the input
        selected_value = (selected_value + candidate.value())
            .ok_or(zcash_protocol::value::BalanceError::Overflow)?;
        selected_bytes = bytes_with_candidate;
        selected.push(candidate);
    }

    Ok(selected)
}

fn passes_coinbase_filter(filter: CoinbaseFilter, funded_by_coinbase: bool) -> bool {
    match filter {
        CoinbaseFilter::AllTransparentOutputs => true,
        CoinbaseFilter::CoinbaseOnly => funded_by_coinbase,
        CoinbaseFilter::NonCoinbaseOnly => !funded_by_coinbase,
    }
}

impl LightWallet {
    pub(super) fn post_quantum_address_metadata(
        &self,
        account_id: zip32::AccountId,
        receiver: &TransparentReceiver,
    ) -> Option<TransparentAddressMetadata> {
        let address_id = self.transparent_book.id_of(receiver)?;
        if address_id.account_id() != account_id {
            return None;
        }
        if address_id.scope() != TransparentScope::PQExternal {
            return None;
        }
        let key_index = PqKeyIndex::from_u32(address_id.address_index().index())?;

        Some(TransparentAddressMetadata::pq_p2sh(
            key_index,
            Exposure::CannotKnow,
            None,
        ))
    }

    /// Unspent post-quantum outputs of `account_id` with `min_confirmations` at `target_height`
    /// and a key the wallet derives, largest value first.
    pub(super) fn spendable_post_quantum_inputs(
        &self,
        account_id: zip32::AccountId,
        target_height: BlockHeight,
        min_confirmations: u32,
        coinbase_filter: CoinbaseFilter,
    ) -> Vec<PostQuantumInput> {
        let mut inputs: Vec<PostQuantumInput> = Vec::new();
        for output in self.spendable_transparent_outputs(target_height, false, false) {
            if output.key_id().account_id() != account_id {
                continue;
            }
            let OnChainTransparentOutput::PostQuantum(post_quantum) = output.on_chain() else {
                continue;
            };
            let transaction = self.output_transaction(output);
            let Some(mined_height) = transaction.status().get_confirmed_height() else {
                continue;
            };
            if mined_height + min_confirmations > target_height {
                continue;
            }
            if !passes_coinbase_filter(coinbase_filter, is_coinbase(transaction.transaction())) {
                continue;
            }
            let Some((origin, public_key)) = self.transparent_book.pq_signing_key(output.key_id())
            else {
                continue;
            };
            let input = WalletTransparentOutput::from_pq_coin(
                output.output_id().into(),
                post_quantum.clone(),
                Some(mined_height),
                Some(account_id),
                None,
                None,
            );
            // `None` = public key not that of the output's receiver
            let Some(input) = input.with_pq_spending_key(public_key, origin.mode()) else {
                continue;
            };
            inputs.push(input);
        }
        inputs.sort_by(|a, b| {
            let largest_first = b.value().cmp(&a.value());
            largest_first.then_with(|| a.outpoint().cmp(b.outpoint()))
        });

        inputs
    }

    /// ZIP 317 fee, at `target_height`, of post-quantum inputs that serialize to `input_bytes` in total.
    pub(super) fn post_quantum_input_fee(
        &self,
        fee_rule: &zip317::FeeRule,
        target_height: BlockHeight,
        input_bytes: usize,
    ) -> Result<Zatoshis, WalletError> {
        fee_rule
            .fee_required(
                &self.chain_type,
                target_height,
                [InputSize::Pq(input_bytes)],
                std::iter::empty::<usize>(),
                0,
                0,
                0,
                0,
            )
            .map_err(WalletError::PostQuantumInputFee)
    }

    /// Signer holding the ZIP 333 key of every post-quantum input of `proposal`.
    /// `None` = `proposal` spends no post-quantum output.
    pub(super) fn post_quantum_signer<FeeRuleT, NoteRef>(
        &self,
        proposal: &Proposal<FeeRuleT, NoteRef>,
    ) -> Result<Option<SeedPqSigner>, PostQuantumSignerError> {
        let mut keys: Vec<(PqKeyOrigin, bonsai::PublicKey)> = Vec::new();
        for step in proposal.steps() {
            for input in step.transparent_inputs() {
                let receiver = input.recipient();
                if !matches!(receiver, TransparentReceiver::PqP2sh(_)) {
                    continue;
                }
                let key = self
                    .transparent_book
                    .id_of(&receiver)
                    .and_then(|address_id| self.transparent_book.pq_signing_key(address_id))
                    .ok_or(PostQuantumSignerError::KeyNotHeld)?;
                keys.push(key);
            }
        }
        if keys.is_empty() {
            return Ok(None);
        }

        let seed = self
            .mnemonic()
            .ok_or(PostQuantumSignerError::NoSeed)?
            .to_seed("");
        let mut signer = SeedPqSigner::new(SecretVec::new(seed.to_vec()))
            .map_err(PostQuantumSignerError::Seed)?;
        for (origin, public_key) in keys {
            signer.register(origin, public_key);
        }

        Ok(Some(signer))
    }
}

#[cfg(test)]
mod tests {
    use zcash_client_backend::data_api::MaxSpendMode;
    use zcash_keys::keys::transparent::pq::{pq_receiver, receiver_output};
    use zcash_primitives::transaction::TxId;
    use zcash_protocol::consensus::{NetworkType, NetworkUpgrade};
    use zcash_protocol::local_consensus::LocalNetwork;
    use zcash_transparent::bundle::pq::Scheme;
    use zl_common::engine::TransparentOutputOps;
    use zl_common::status::ConfirmationStatus;

    use pepper_sync::wallet::{OutputId, TransactionRecord, TransparentOutput};

    use super::*;
    use crate::testutils::synthetic_wallet::SyntheticWalletBuilder;

    #[test]
    fn the_wallet_offers_a_post_quantum_output_of_the_account_once_it_has_the_confirmations_asked()
    {
        // wallet at tip 20 on a chain with NU8 active, holding one post-quantum output mined at height 18
        let nu8_from_block_1 =
            LocalNetwork::new(&[(NetworkUpgrade::Nu8, BlockHeight::from_u32(1))])
                .expect("one activation step is in order");
        let mut wallet = SyntheticWalletBuilder::new(
            crate::testutils::test_vectors::seeds::HOSPITAL_MUSEUM_SEED,
        )
        .activation_heights(nu8_from_block_1)
        .tip(20)
        .build();
        let (address_id, address) = wallet
            .post_quantum_address(zip32::AccountId::ZERO)
            .expect("a seeded wallet on an NU8 chain has a post-quantum address");
        let receiver = *address
            .pq_p2sh()
            .expect("a post-quantum address holds a post-quantum receiver");
        let held_txid = TxId::from_bytes([0xC0; 32]);
        wallet.wallet_transactions.insert(
            held_txid,
            TransactionRecord::new_for_test(
                held_txid,
                ConfirmationStatus::Confirmed(BlockHeight::from_u32(18)),
            )
            .with_transparent_outputs_for_test(vec![TransparentOutput::from_parts(
                OutputId::new(held_txid, 0),
                address_id,
                OnChainTransparentOutput::PostQuantum(receiver_output(
                    &receiver,
                    Zatoshis::const_from_u64(1_000_000),
                )),
            )]),
        );
        let account_one = zip32::AccountId::try_from(1).expect("1 is an account index");
        let target_height = BlockHeight::from_u32(21);
        let offered = |account_id: zip32::AccountId, min_confirmations: u32| {
            wallet
                .spendable_post_quantum_inputs(
                    account_id,
                    target_height,
                    min_confirmations,
                    CoinbaseFilter::NonCoinbaseOnly,
                )
                .iter()
                .map(|input| input.outpoint().clone())
                .collect::<Vec<OutPoint>>()
        };

        // height 18 has 3 confirmations at target height 21, and not 4
        assert_eq!(
            offered(zip32::AccountId::ZERO, 3),
            vec![OutPoint::new([0xC0; 32], 0)]
        );
        assert_eq!(offered(zip32::AccountId::ZERO, 4), vec![]);
        assert_eq!(offered(account_one, 3), vec![]);

        // the receiver carries the metadata a proposal needs to spend from it, for its own account alone
        assert_eq!(
            wallet
                .post_quantum_address_metadata(
                    zip32::AccountId::ZERO,
                    &TransparentReceiver::PqP2sh(receiver)
                )
                .and_then(|metadata| metadata.pq_key_index()),
            Some(PqKeyIndex::ZERO)
        );
        assert_eq!(
            wallet
                .post_quantum_address_metadata(account_one, &TransparentReceiver::PqP2sh(receiver))
                .and_then(|metadata| metadata.pq_key_index()),
            None
        );
    }

    #[test]
    fn selection_takes_outputs_in_order_until_their_value_after_their_own_fee_reaches_the_target() {
        // three outputs of one ZIP 333 key, largest first: 500_000, 300_000 and 100_000 zatoshis
        let signer = SeedPqSigner::new(SecretVec::new(vec![7; 32])).expect("a 32-byte seed");
        let origin = PqKeyOrigin::zip333(
            NetworkType::Regtest,
            zip32::AccountId::ZERO,
            zip32::Scope::External,
            PqKeyIndex::ZERO,
            Scheme::BONSAI,
            bonsai::KeyMode::Regular,
        );
        let public_key = signer.public_key(&origin).expect("a ZIP 333 external key");
        let receiver = pq_receiver(&public_key);
        let output_worth = |txid_byte: u8, zatoshis: u64| {
            WalletTransparentOutput::from_pq_coin(
                OutPoint::new([txid_byte; 32], 0),
                receiver_output(&receiver, Zatoshis::const_from_u64(zatoshis)),
                Some(BlockHeight::from_u32(10)),
                Some(zip32::AccountId::ZERO),
                None,
                None,
            )
            .with_pq_spending_key(public_key, bonsai::KeyMode::Regular)
            .expect("the public key is that of the receiver")
        };
        let candidates = vec![
            output_worth(1, 500_000),
            output_worth(2, 300_000),
            output_worth(3, 100_000),
        ];
        let first = OutPoint::new([1; 32], 0);
        let second = OutPoint::new([2; 32], 0);
        // each input serializes to INPUT_BYTES, and costs 55_000 zatoshis
        const INPUT_BYTES: usize = 7_903;
        assert_eq!(
            candidates[0].serialized_size(TxVersion::V7),
            InputSize::Pq(INPUT_BYTES)
        );
        let fee = |input_bytes: usize| {
            let inputs = u64::try_from(input_bytes / INPUT_BYTES).expect("a small count");
            Ok(Zatoshis::const_from_u64(inputs * 55_000))
        };
        let selected_outpoints = |exclude: &[OutPoint], target: TargetValue, max_bytes: usize| {
            select_post_quantum_inputs(
                candidates.clone(),
                &exclude.iter().cloned().collect(),
                target,
                max_bytes,
                fee,
            )
            .expect("the fee closure returns no error")
            .iter()
            .map(|input| input.outpoint().clone())
            .collect::<Vec<OutPoint>>()
        };
        let at_least = |zatoshis: u64| TargetValue::AtLeast(Zatoshis::const_from_u64(zatoshis));

        // 500_000 - 55_000 = 445_000 reaches 400_000
        assert_eq!(
            selected_outpoints(&[], at_least(400_000), usize::MAX),
            vec![first.clone()]
        );
        // 445_000 is short of 450_000, and 800_000 - 110_000 reaches it
        assert_eq!(
            selected_outpoints(&[], at_least(450_000), usize::MAX),
            vec![first.clone(), second.clone()]
        );
        // with the first output excluded, 300_000 - 55_000 = 245_000 reaches 200_000
        assert_eq!(
            selected_outpoints(std::slice::from_ref(&first), at_least(200_000), usize::MAX),
            vec![second.clone()]
        );
        // a budget of one input stops the selection short of 450_000
        assert_eq!(
            selected_outpoints(&[], at_least(450_000), INPUT_BYTES),
            vec![first.clone()]
        );
        // no target: every output the budget of two inputs holds
        assert_eq!(
            selected_outpoints(
                &[],
                TargetValue::AllFunds(MaxSpendMode::MaxSpendable),
                2 * INPUT_BYTES
            ),
            vec![first, second]
        );
    }
}

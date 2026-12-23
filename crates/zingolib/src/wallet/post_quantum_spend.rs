//! Wallet's ZIP 273 post-quantum outputs as inputs of a `zcash_client_backend` shield proposal.
//!
//! - Key of each input = ZIP 333 key of `TransparentAddressBook` (no key held → output not offered)

use secrecy::SecretVec;
use zcash_client_backend::data_api::CoinbaseFilter;
use zcash_client_backend::proposal::Proposal;
use zcash_client_backend::wallet::{Exposure, TransparentAddressMetadata, WalletTransparentOutput};
use zcash_keys::address::TransparentReceiver;
use zcash_keys::keys::transparent::pq::{PqKeyIndex, PqKeyOrigin, SeedPqSigner};
use zcash_primitives::transaction::coinbase::is_coinbase;
use zcash_protocol::consensus::BlockHeight;
use zcash_transparent::bundle::pq::bonsai;

use pepper_sync::keys::transparent::TransparentScope;
use pepper_sync::wallet::{KeyIdInterface, OnChainTransparentOutput, OutputInterface};

use super::LightWallet;
use super::error::PostQuantumSignerError;

type PostQuantumInput = WalletTransparentOutput<zip32::AccountId>;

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
    use zcash_keys::keys::transparent::pq::receiver_output;
    use zcash_primitives::transaction::TxId;
    use zcash_protocol::consensus::NetworkUpgrade;
    use zcash_protocol::local_consensus::LocalNetwork;
    use zcash_protocol::value::Zatoshis;
    use zcash_transparent::bundle::OutPoint;
    use zl_common::engine::TransparentOutputOps;
    use zl_common::status::ConfirmationStatus;

    use pepper_sync::sync::{ScanPriority, ScanRange};
    use pepper_sync::wallet::{OutputId, SyncState, TransactionRecord, TransparentOutput};

    use super::*;
    use crate::testutils::synthetic_wallet::{self, SyntheticWalletBuilder};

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
    fn a_post_quantum_output_is_offered_only_once_no_range_that_may_hold_its_spend_awaits_a_scan() {
        const TIP: u32 = 20;
        const OUTPUT_HEIGHT: BlockHeight = BlockHeight::from_u32(10);
        let nu8_from_block_1 =
            LocalNetwork::new(&[(NetworkUpgrade::Nu8, BlockHeight::from_u32(1))])
                .expect("one activation step is in order");
        let mut wallet = SyntheticWalletBuilder::new(
            crate::testutils::test_vectors::seeds::HOSPITAL_MUSEUM_SEED,
        )
        .activation_heights(nu8_from_block_1)
        .tip(TIP)
        .build();
        let held = synthetic_wallet::inject_confirmed_post_quantum_output(
            &mut wallet,
            OUTPUT_HEIGHT,
            Zatoshis::const_from_u64(1_000_000),
        );
        let mut offered_with_the_range_above_at = |priority: ScanPriority| {
            let range = |start: BlockHeight, end: BlockHeight, priority| {
                ScanRange::from_parts(start..end, priority)
            };
            let range_above = OUTPUT_HEIGHT + 1;
            let last_range = OUTPUT_HEIGHT + 5;
            wallet.sync_state = SyncState::new_for_test(vec![
                range(BlockHeight::from_u32(1), range_above, ScanPriority::Scanned),
                range(range_above, last_range, priority),
                range(
                    last_range,
                    BlockHeight::from_u32(TIP + 1),
                    ScanPriority::Scanned,
                ),
            ]);
            wallet
                .spendable_post_quantum_inputs(
                    zip32::AccountId::ZERO,
                    BlockHeight::from_u32(TIP + 1),
                    1,
                    CoinbaseFilter::NonCoinbaseOnly,
                )
                .iter()
                .map(|input| input.outpoint().clone())
                .collect::<Vec<OutPoint>>()
        };

        // a range known to hold a transaction of the wallet, which may be the spend
        for unresolved in [ScanPriority::FoundNote, ScanPriority::Scanning] {
            assert_eq!(
                offered_with_the_range_above_at(unresolved),
                vec![],
                "{unresolved:?}"
            );
        }
        // a range scanned, or known to hold no transaction of a transparent receiver of the wallet
        for resolved in [ScanPriority::Scanned, ScanPriority::Historic] {
            assert_eq!(
                offered_with_the_range_above_at(resolved),
                vec![OutPoint::from(held)],
                "{resolved:?}"
            );
        }
    }
}

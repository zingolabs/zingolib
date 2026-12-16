//! Test tool: transparent-only V7 transaction that spends the wallet's ZIP 273 post-quantum outputs.
//!
//! - Not a wallet feature (spending arrives with upstream's proposal pipeline, zcash/librustzcash#3540)
//! - Gives the mock chain a Bonsai-signed spend to validate, and sync a spend to detect
//! - Change → receiver of first spent output (ZIP 333 initial restrictions)

use std::convert::Infallible;

use secrecy::SecretVec;
use zcash_keys::address::TransparentReceiver;
use zcash_keys::keys::transparent::pq::{PqKeyOrigin, SeedPqSigner};
use zcash_primitives::transaction::TxVersion;
use zcash_primitives::transaction::builder::Builder;
use zcash_protocol::consensus::BlockHeight;
use zcash_protocol::value::Zatoshis;
use zcash_script::script;
use zcash_transparent::builder::{PqInputInfo, TransparentSigningSet};
use zcash_transparent::bundle::{OutPoint, pq};

use pepper_sync::wallet::{
    KeyIdInterface, OnChainTransparentOutput, OutputInterface, post_quantum_output,
};

use super::LightWallet;
use super::error::{KeyError, WalletError};
use super::transparent::transparent_only_build_config;
use crate::config::ChainType;
use crate::wallet::utils;

/// Post-quantum output of the wallet with the ZIP 333 key that spends it.
struct SpendableOutput {
    outpoint: OutPoint,
    on_chain: pq::Output<Zatoshis>,
    origin: PqKeyOrigin,
    public_key: pq::bonsai::PublicKey,
}

/// How a set of outputs funds a payment (builder accepts an exact balance only).
#[derive(Debug, PartialEq, Eq)]
enum Funding {
    Exact,
    WithChange(Zatoshis),
    Short,
}

/// - `Short` also where `total` covers `fee_without_change` but leaves no change above zero at `fee_with_change`
fn funding(
    total: Zatoshis,
    amount: Zatoshis,
    fee_without_change: Zatoshis,
    fee_with_change: Zatoshis,
) -> Funding {
    let Some(cost_without_change) = amount + fee_without_change else {
        return Funding::Short;
    };
    if total == cost_without_change {
        return Funding::Exact;
    }
    let Some(cost_with_change) = amount + fee_with_change else {
        return Funding::Short;
    };
    let Some(change) = total - cost_with_change else {
        return Funding::Short;
    };
    if change == Zatoshis::ZERO {
        return Funding::Short;
    }

    Funding::WithChange(change)
}

impl LightWallet {
    /// Builds and signs a payment of `amount` to `recipient` from the
    /// post-quantum outputs of `account_id`. Returns the raw transaction
    /// bytes, and records nothing in the wallet.
    pub(crate) fn build_post_quantum_send_raw(
        &self,
        account_id: zip32::AccountId,
        recipient: &TransparentReceiver,
        amount: Zatoshis,
        target_height: BlockHeight,
    ) -> Result<Vec<u8>, WalletError> {
        // 1. outputs of `account_id`, largest first (fewest inputs: each costs 11 ZIP 317 Revision 3 actions)
        let mut spendable = self.spendable_post_quantum_outputs(account_id, target_height)?;
        spendable.sort_by(|a, b| {
            let largest_first = b.on_chain.value().cmp(&a.on_chain.value());
            largest_first.then_with(|| a.outpoint.cmp(&b.outpoint))
        });

        // 2. shortest prefix of `spendable` that funds `amount` and the fee of spending that prefix
        let fee_rule = self.effective_fee_rule();
        let mut selected: Vec<SpendableOutput> = Vec::new();
        let mut total = Zatoshis::ZERO;
        let mut funded = Funding::Short;
        for output in spendable {
            total = (total + output.on_chain.value()).ok_or_else(|| {
                WalletError::TransparentBuild("post-quantum output total out of range".to_string())
            })?;
            selected.push(output);
            let fee_without_change = self
                .post_quantum_builder(&selected, recipient, amount, None, target_height)?
                .get_fee(&fee_rule)
                .map_err(|e| WalletError::TransparentBuild(format!("fee without change: {e:?}")))?;
            let fee_with_change = self
                .post_quantum_builder(
                    &selected,
                    recipient,
                    amount,
                    Some(Zatoshis::ZERO),
                    target_height,
                )?
                .get_fee(&fee_rule)
                .map_err(|e| WalletError::TransparentBuild(format!("fee with change: {e:?}")))?;
            funded = funding(total, amount, fee_without_change, fee_with_change);
            if funded != Funding::Short {
                break;
            }
        }
        let change = match funded {
            Funding::Exact => None,
            Funding::WithChange(change) => Some(change),
            Funding::Short => {
                // loop ran to the last output → `total` = every spendable output
                return Err(WalletError::TransparentBuild(format!(
                    "post-quantum outputs worth {total:?} cannot pay {amount:?} and the fee"
                )));
            }
        };

        // 3. signer holding the key of each selected output (refuses a key whose derived public key differs)
        let seed = self
            .mnemonic()
            .ok_or(WalletError::MnemonicNotFound)?
            .to_seed("");
        let mut signer = SeedPqSigner::new(SecretVec::new(seed.to_vec()))
            .map_err(|e| WalletError::TransparentBuild(format!("post-quantum signer: {e:?}")))?;
        for output in &selected {
            signer.register(output.origin, output.public_key);
        }

        // 4. build and sign
        let builder =
            self.post_quantum_builder(&selected, recipient, amount, change, target_height)?;
        let prover = utils::LazySaplingProver::default();
        let build_result = builder
            .build(
                &TransparentSigningSet::new(),
                &signer,
                &[],
                &[],
                crate::utils::system_rng(),
                &prover,
                &prover,
                &fee_rule,
            )
            .map_err(|e| WalletError::TransparentBuild(format!("build: {e:?}")))?;

        let mut raw_tx = Vec::new();
        build_result
            .transaction()
            .write(&mut raw_tx)
            .map_err(WalletError::TransactionWrite)?;

        Ok(raw_tx)
    }

    /// Confirmed, unspent post-quantum outputs of `account_id` whose key the wallet can derive.
    fn spendable_post_quantum_outputs(
        &self,
        account_id: zip32::AccountId,
        target_height: BlockHeight,
    ) -> Result<Vec<SpendableOutput>, WalletError> {
        let mut spendable = Vec::new();
        for output in self.spendable_transparent_outputs(target_height, false, false) {
            if KeyIdInterface::account_id(&output.key_id()) != account_id {
                continue;
            }
            let OnChainTransparentOutput::PostQuantum(post_quantum) = output.on_chain() else {
                continue;
            };
            let (origin, public_key) = self
                .transparent_book
                .pq_signing_key(output.key_id())
                .ok_or(KeyError::NoSpendCapability)?;
            spendable.push(SpendableOutput {
                outpoint: output.output_id().into(),
                on_chain: post_quantum.clone(),
                origin,
                public_key,
            });
        }

        Ok(spendable)
    }

    /// V7 builder that spends `spent`, pays `amount` to `recipient` and
    /// pays `change`, where there is any, to the receiver of the first
    /// spent output.
    fn post_quantum_builder(
        &self,
        spent: &[SpendableOutput],
        recipient: &TransparentReceiver,
        amount: Zatoshis,
        change: Option<Zatoshis>,
        target_height: BlockHeight,
    ) -> Result<Builder<ChainType, ()>, WalletError> {
        let mut builder = Builder::new(
            self.chain_type,
            target_height,
            transparent_only_build_config(),
        )
        .with_expiry_height(crate::wallet::expiry::tx_expiry_height(
            &self.chain_type,
            target_height,
        ));
        builder
            .propose_version::<Infallible>(TxVersion::V7)
            .map_err(|e| WalletError::TransparentBuild(format!("version 7: {e:?}")))?;

        for output in spent {
            let body = script::Code(output.public_key.single_key_body().to_vec());
            let input =
                PqInputInfo::from_parts(output.outpoint.clone(), output.on_chain.clone(), body)
                    .map_err(|e| WalletError::TransparentBuild(format!("input: {e:?}")))?;
            builder.add_transparent_pq_input(input);
        }

        match recipient {
            TransparentReceiver::Legacy(address) => {
                builder
                    .add_transparent_output(address, amount)
                    .map_err(|e| WalletError::TransparentBuild(format!("recipient: {e:?}")))?;
            }
            TransparentReceiver::PqP2sh(receiver) => {
                builder.add_transparent_pq_output(post_quantum_output(receiver, amount));
            }
        }

        if let Some(change) = change {
            let first = spent.first().ok_or_else(|| {
                WalletError::TransparentBuild("change with no output spent".to_string())
            })?;
            builder.add_transparent_pq_output(pq::Output::new(
                change,
                first.on_chain.scheme(),
                *first.on_chain.commitment(),
            ));
        }

        Ok(builder)
    }
}

#[cfg(test)]
mod tests {
    use zcash_primitives::transaction::sighash::{V7SighashData, V7SignatureContext};
    use zcash_primitives::transaction::{Transaction, TxId};
    use zcash_protocol::consensus::BranchId;
    use zcash_protocol::local_consensus::LocalNetwork;
    use zcash_transparent::address::TransparentAddress;
    use zcash_transparent::bundle::pq::verification::BonsaiSignatureChecker;
    use zcash_transparent::sighash::TransparentSigningContext;
    use zl_common::engine::TransparentOutputOps;
    use zl_common::status::ConfirmationStatus;

    use pepper_sync::wallet::{OutputId, TransactionRecord, TransparentOutput};

    use super::*;
    use crate::testutils::synthetic_wallet::SyntheticWalletBuilder;

    #[test]
    fn outputs_fund_a_payment_only_at_an_exact_balance() {
        let amount = Zatoshis::const_from_u64(100_000);
        let fee_without_change = Zatoshis::const_from_u64(10_000);
        let fee_with_change = Zatoshis::const_from_u64(15_000);

        // outputs worth the amount and the smaller fee: no change output
        let exact = funding(
            Zatoshis::const_from_u64(110_000),
            amount,
            fee_without_change,
            fee_with_change,
        );
        assert_eq!(exact, Funding::Exact);

        // outputs worth more than the amount and the larger fee: the rest is change
        let with_change = funding(
            Zatoshis::const_from_u64(120_000),
            amount,
            fee_without_change,
            fee_with_change,
        );
        assert_eq!(
            with_change,
            Funding::WithChange(Zatoshis::const_from_u64(5_000))
        );

        // outputs worth more than the smaller fee allows and no more than the larger fee needs
        let between_the_fees = funding(
            Zatoshis::const_from_u64(115_000),
            amount,
            fee_without_change,
            fee_with_change,
        );
        assert_eq!(between_the_fees, Funding::Short);

        // outputs worth less than the amount and the smaller fee
        let too_little = funding(
            Zatoshis::const_from_u64(109_999),
            amount,
            fee_without_change,
            fee_with_change,
        );
        assert_eq!(too_little, Funding::Short);
    }

    #[test]
    fn a_post_quantum_send_pays_the_recipient_and_carries_a_valid_bonsai_signature() {
        // wallet on a chain with NU8 active, holding one post-quantum output of 1_000_000 zatoshis
        let nu8_from_block_1 = LocalNetwork::new(&[(
            zcash_protocol::consensus::NetworkUpgrade::Nu8,
            BlockHeight::from_u32(1),
        )])
        .expect("one activation step is in order");
        let mut wallet = SyntheticWalletBuilder::new(
            crate::testutils::test_vectors::seeds::HOSPITAL_MUSEUM_SEED,
        )
        .activation_heights(nu8_from_block_1)
        .tip(20)
        .build();
        let (address_id, address) = wallet
            .post_quantum_address(
                zip32::AccountId::ZERO,
                crate::wallet::keys::PublicLinking::UserAgreed,
            )
            .expect("a seeded regtest wallet holds its post-quantum receiver");
        let receiver = *address.pq_p2sh().unwrap();
        let held = post_quantum_output(&receiver, Zatoshis::const_from_u64(1_000_000));
        let held_txid = TxId::from_bytes([0xC0; 32]);
        wallet.wallet_transactions.insert(
            held_txid,
            TransactionRecord::new_for_test(
                held_txid,
                ConfirmationStatus::Confirmed(BlockHeight::from_u32(2)),
            )
            .with_transparent_outputs_for_test(vec![TransparentOutput::from_parts(
                OutputId::new(held_txid, 0),
                address_id,
                OnChainTransparentOutput::PostQuantum(held.clone()),
            )]),
        );

        // pay 100_000 zatoshis to a legacy address
        let recipient = TransparentAddress::PublicKeyHash([2; 20]);
        let target_height = BlockHeight::from_u32(21);
        let raw = wallet
            .build_post_quantum_send_raw(
                zip32::AccountId::ZERO,
                &TransparentReceiver::Legacy(recipient),
                Zatoshis::const_from_u64(100_000),
                target_height,
            )
            .unwrap();
        let transaction = Transaction::read(
            raw.as_slice(),
            BranchId::for_height(&wallet.chain_type(), target_height),
        )
        .unwrap();
        let bundle = transaction.transparent_bundle().unwrap();

        // version 7, spending the held output and no other input
        assert_eq!(transaction.version(), TxVersion::V7);
        assert_eq!(bundle.vin().len(), 0);
        assert_eq!(bundle.pq_inputs().len(), 1);
        let held_outpoint = OutPoint::new([0xC0; 32], 0);
        assert_eq!(bundle.pq_inputs()[0].prevout(), &held_outpoint);

        // the recipient is paid the amount
        assert_eq!(bundle.vout().len(), 1);
        assert_eq!(bundle.vout()[0].value(), Zatoshis::const_from_u64(100_000));
        assert_eq!(bundle.vout()[0].recipient_address(), Some(recipient));

        // change returns to the receiver of the spent output: 1_000_000 - 100_000 - fee of 11_000
        // (11 ZIP 317 Revision 3 actions for the post-quantum input, 1_000 zatoshis each from NU7)
        assert_eq!(bundle.pq_outputs().len(), 1);
        assert_eq!(bundle.pq_outputs()[0].commitment(), held.commitment());
        assert_eq!(
            bundle.pq_outputs()[0].value(),
            Zatoshis::const_from_u64(889_000)
        );

        // the input's Bonsai signature verifies against the output it spends
        let sighashes = V7SighashData::from_transaction(
            &transaction,
            &(),
            &TransparentSigningContext::new(vec![], vec![(held_outpoint, held.clone())]),
        )
        .unwrap();
        let digest = *sighashes
            .signature_hash(&V7SignatureContext::Pq { index: 0 })
            .unwrap()
            .as_ref();
        let verified = held.verify_spend(
            bundle.pq_inputs()[0].script_sig(),
            &BonsaiSignatureChecker::new(digest, transaction.lock_time(), u32::MAX),
        );
        assert!(verified.is_ok(), "{verified:?}");
    }
}

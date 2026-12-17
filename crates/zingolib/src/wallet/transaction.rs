use zcash_primitives::transaction::TxId;
use zcash_protocol::PoolType;
use zcash_protocol::value::Zatoshis;

use pepper_sync::wallet::{
    IronwoodNote, OrchardNote, OutgoingNoteInterface, OutputId, OutputInterface, SaplingNote,
    TransactionRecord, TransparentOutput,
};

use super::LightWallet;
use super::error::{FeeError, SpendError};
use super::keys::viewing::ViewingKeys;
use super::summary::data::{SendType, TransactionKind, pools_present};
use crate::get_zennies_for_zingo_address;
use crate::wallet::error::WalletError;

/// The wallet outputs spent in a single transaction, grouped by pool.
pub(crate) struct SpendsByPool<'wallet> {
    pub(crate) transparent: Vec<&'wallet TransparentOutput>,
    pub(crate) sapling: Vec<&'wallet SaplingNote>,
    pub(crate) orchard: Vec<&'wallet OrchardNote>,
    pub(crate) ironwood: Vec<&'wallet IronwoodNote>,
}

impl SpendsByPool<'_> {
    /// Pools of the wallet's outputs spent in the transaction, in protocol order
    /// (transparent, sapling, orchard, ironwood).
    ///
    /// Empty for transactions that spend no outputs known to the wallet, i.e.
    /// received transactions.
    pub(crate) fn pools(&self) -> Vec<PoolType> {
        pools_present([
            !self.transparent.is_empty(),
            !self.sapling.is_empty(),
            !self.orchard.is_empty(),
            !self.ironwood.is_empty(),
        ])
    }

    /// Whether the transaction spends none of the wallet's shielded notes.
    pub(crate) fn spends_no_shielded(&self) -> bool {
        self.sapling.is_empty() && self.orchard.is_empty() && self.ironwood.is_empty()
    }
}

impl LightWallet {
    /// Gets all outputs of a given type spent in the given `transaction`.
    ///
    /// Failing a transaction releases its inputs.
    pub(super) fn find_spends<Op: OutputInterface>(
        &self,
        transaction: &TransactionRecord,
        fail_on_miss: bool,
    ) -> Result<Vec<&Op>, SpendError> {
        let inputs = Op::transaction_inputs(transaction);
        let released = transaction.status().is_failed();
        let spends = self
            .wallet_outputs::<Op>()
            .into_iter()
            .filter_map(|output| {
                let spent_here = output
                    .spend_link()
                    .is_some_and(|link| inputs.contains(&&link));
                if released {
                    return spent_here.then_some(Ok(output));
                }
                if spent_here {
                    return Some(Ok(output));
                }
                output
                    .spending_transaction()
                    .is_some_and(|txid| txid == transaction.txid())
                    .then(|| {
                        Err(SpendError::IncorrectSpendingTransaction {
                            output_id: output.output_id(),
                            txid: transaction.txid(),
                        })
                    })
            })
            .collect::<Result<Vec<_>, SpendError>>()?;

        if fail_on_miss {
            let spend_links = spends
                .iter()
                .filter_map(|&spend| spend.spend_link())
                .collect::<Vec<_>>();

            for input in Op::transaction_inputs(transaction) {
                if !spend_links.contains(input) {
                    return Err(SpendError::SpendNotFound {
                        pool: Op::POOL_TYPE,
                        txid: transaction.txid(),
                        spend: format!("{input:?}"),
                    });
                }
            }
        }

        Ok(spends)
    }

    /// Gets all wallet outputs spent in the given `transaction`, grouped by pool.
    pub(super) fn find_spends_by_pool<'wallet>(
        &'wallet self,
        transaction: &TransactionRecord,
    ) -> Result<SpendsByPool<'wallet>, SpendError> {
        Ok(SpendsByPool {
            transparent: self.find_spends::<TransparentOutput>(transaction, false)?,
            sapling: self.find_spends::<SaplingNote>(transaction, false)?,
            orchard: self.find_spends::<OrchardNote>(transaction, false)?,
            ironwood: self.find_spends::<IronwoodNote>(transaction, false)?,
        })
    }

    /// Calculate the fee for a transaction in the wallet.
    ///
    /// Fails if transparent spends are not found in the wallet.
    // TODO: write integration test
    pub fn calculate_transaction_fee(
        &self,
        transaction: &TransactionRecord,
    ) -> Result<Zatoshis, FeeError> {
        Ok(transaction
            .transaction()
            .fee_paid(|outpoint| -> Result<Option<Zatoshis>, FeeError> {
                let outpoint = OutputId::from(outpoint);
                let prevout = self
                    .wallet_outputs::<TransparentOutput>()
                    .into_iter()
                    .find(|&output| output.output_id() == outpoint)
                    .ok_or(FeeError::SpendNotFound {
                        txid: transaction.txid(),
                        spend: format!("{outpoint:?}"),
                    })?;

                Ok(Some(
                    Zatoshis::from_u64(prevout.value()).expect("value converted from checked type"),
                ))
            })?
            .expect("fee should not be negative"))
    }

    /// Removes failed transaction with the given `txid` from the wallet.
    ///
    /// # Error
    ///
    /// Returns error if transaction is not `Failed` or does not exist in the wallet.
    pub fn remove_failed_transaction(&mut self, txid: TxId) -> Result<(), WalletError> {
        match self
            .wallet_transactions
            .get(&txid)
            .map(|tx| tx.status().is_failed())
        {
            Some(true) => {
                self.wallet_transactions.remove(&txid);
                self.save_required = true;
                Ok(())
            }
            Some(false) => Err(WalletError::RemovalError),
            None => Err(WalletError::TransactionNotFound(txid)),
        }
    }

    /// Determine the kind of transaction from the current state of wallet data.
    ///
    /// `spends` are the wallet outputs spent in `transaction`, as returned by
    /// [`Self::find_spends_by_pool`].
    pub(crate) fn transaction_kind(
        &self,
        viewing_keys: &ViewingKeys<'_>,
        transaction: &TransactionRecord,
        spends: &SpendsByPool<'_>,
    ) -> TransactionKind {
        let zfz_address = get_zennies_for_zingo_address(self.chain_type);

        let sends_no_notes = transaction.outgoing_sapling_notes().is_empty()
            && transaction.outgoing_orchard_notes().is_empty()
            && transaction.outgoing_ironwood_notes().is_empty();

        if spends.transparent.is_empty() && spends.spends_no_shielded() && sends_no_notes {
            TransactionKind::Received
        } else if !spends.transparent.is_empty()
            && spends.spends_no_shielded()
            && sends_no_notes
            && (!transaction.orchard_notes().is_empty()
                || !transaction.sapling_notes().is_empty()
                || !transaction.ironwood_notes().is_empty())
        {
            TransactionKind::Sent(SendType::Shield)
        } else if transaction
            .transaction()
            .transparent_bundle()
            .is_none_or(|bundle| bundle.output_count() == transaction.transparent_outputs().len())
            && transaction
                .outgoing_sapling_notes()
                .iter()
                .all(|outgoing_note| {
                    outgoing_note.key_id().scope == zip32::Scope::Internal
                        || viewing_keys
                            .sapling_index(&outgoing_note.note().recipient())
                            .is_some()
                        || outgoing_note
                            .encoded_recipient_full_unified_address(&self.chain_type)
                            .is_some_and(|unified_address| unified_address == *zfz_address)
                })
            && transaction
                .outgoing_orchard_notes()
                .iter()
                .all(|outgoing_note| {
                    outgoing_note.key_id().scope == zip32::Scope::Internal
                        || viewing_keys
                            .orchard_index(&outgoing_note.note().recipient())
                            .is_some()
                        || outgoing_note
                            .encoded_recipient_full_unified_address(&self.chain_type)
                            .is_some_and(|unified_address| unified_address == *zfz_address)
                })
            && transaction
                .outgoing_ironwood_notes()
                .iter()
                .all(|outgoing_note| {
                    outgoing_note.key_id().scope == zip32::Scope::Internal
                        || viewing_keys
                            .orchard_index(&outgoing_note.note().recipient())
                            .is_some()
                        || outgoing_note
                            .encoded_recipient_full_unified_address(&self.chain_type)
                            .is_some_and(|unified_address| unified_address == *zfz_address)
                })
        {
            TransactionKind::Sent(SendType::SendToSelf)
        } else {
            TransactionKind::Sent(SendType::Send)
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::testutils::test_vectors::seeds::HOSPITAL_MUSEUM_SEED;
    use pepper_sync::wallet::TransactionRecord;
    use zcash_primitives::transaction::TxId;
    use zl_common::status::ConfirmationStatus;

    use crate::{
        config::{ChainType, WalletConfig},
        testutils::default_test_wallet_settings,
        wallet::{LightWallet, error::WalletError},
    };

    fn test_wallet() -> LightWallet {
        LightWallet::new(
            ChainType::Mainnet,
            WalletConfig::MnemonicPhrase {
                mnemonic_phrase: HOSPITAL_MUSEUM_SEED.to_string(),
                no_of_accounts: 1.try_into().unwrap(),
                birthday: 419_200,
                wallet_settings: default_test_wallet_settings(),
            },
        )
        .unwrap()
    }

    #[test]
    fn remove_failed_transaction_not_found() {
        let mut wallet = test_wallet();
        let txid = TxId::from_bytes([0u8; 32]);

        let result = wallet.remove_failed_transaction(txid);

        assert!(matches!(result, Err(WalletError::TransactionNotFound(id)) if id == txid));
    }

    #[test]
    fn remove_failed_transaction_not_failed() {
        let mut wallet = test_wallet();
        let txid = TxId::from_bytes([1u8; 32]);
        let status = ConfirmationStatus::Calculated(1.into());
        wallet
            .wallet_transactions
            .insert(txid, TransactionRecord::new_for_test(txid, status));

        let result = wallet.remove_failed_transaction(txid);

        assert!(matches!(result, Err(WalletError::RemovalError)));
        assert!(wallet.wallet_transactions.contains_key(&txid));
    }

    #[test]
    fn remove_failed_transaction_success() {
        let mut wallet = test_wallet();
        let txid = TxId::from_bytes([2u8; 32]);
        let status = ConfirmationStatus::Failed(1.into());
        wallet
            .wallet_transactions
            .insert(txid, TransactionRecord::new_for_test(txid, status));

        let result = wallet.remove_failed_transaction(txid);

        assert!(result.is_ok());
        assert!(!wallet.wallet_transactions.contains_key(&txid));
        assert!(wallet.save_required);
    }
}

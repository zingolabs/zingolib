//! Types and impls for conveniently displaying information to the user or converting to JSON for interfacing with a larger stack.
/// A "snapshot" of the state of the items in the wallet at the time the summary was constructed.
/// Not to be used for internal logic in the system.
use std::cmp::Ordering;

use zcash_keys::encoding::AddressCodec;
use zcash_keys::keys::transparent::pq::output_receiver;
use zcash_protocol::consensus::Parameters;
use zcash_protocol::memo::Memo;

use pepper_sync::keys::transparent::TransparentScope;
use pepper_sync::wallet::{
    KeyIdInterface, NoteInterface, OutgoingNoteInterface, OutputInterface, TransactionRecord,
    TransparentOutput,
};
use zcash_keys::address::{Address, Receiver, TransparentReceiver, UnifiedAddress};
use zcash_transparent::address::TransparentAddress;
use zcash_transparent::bundle::OutputRef;
use zl_common::memo::{ParsedMemo, TexHash};

use super::LightWallet;
use super::error::SummaryError;
use super::transaction::SpendsByPool;
use data::{
    BasicNoteSummary, BasicTransparentOutputSummary, NoteSummaries, NoteSummary,
    OutgoingNoteSummary, OutgoingTransparentOutputSummary, Scope, SendType, TransactionKind,
    TransactionSummaries, TransactionSummary, TransparentOutputSummary,
};

pub mod data;

impl LightWallet {
    /// Returns summaries of all transactions in the wallet, sorted by confirmation status (confirmed first) and then
    /// blockheight (lowest first).
    ///
    /// `reverse_sort` will sort by unconfirmed first and then highest first.
    pub async fn transaction_summaries(
        &self,
        reverse_sort: bool,
    ) -> Result<TransactionSummaries, SummaryError> {
        let pending_spends = pepper_sync::pending_spends(&self.wallet_transactions);
        let viewing_keys = self.viewing_keys();
        let mut transaction_summaries = self
            .wallet_transactions
            .values()
            .map(|transaction| {
                let spends = self.find_spends_by_pool(transaction)?;
                let kind = self.transaction_kind(&viewing_keys, transaction, &spends);
                let value = match kind {
                    TransactionKind::Received | TransactionKind::Sent(SendType::Shield) => {
                        transaction.total_value_received()
                    }
                    TransactionKind::Sent(SendType::Send | SendType::SendToSelf) => {
                        transaction.total_value_sent()
                    }
                };
                let fee: Option<u64> = self
                    .calculate_transaction_fee(transaction)
                    .ok()
                    .map(zcash_protocol::value::Zatoshis::into_u64);
                let pools_sent_from = spends.pools();
                let ironwood_notes = transaction
                    .ironwood_notes()
                    .iter()
                    .map(|output| {
                        let spend_status = self.output_spend_status(output, &pending_spends);

                        let memo = if let Memo::Text(memo_text) = output.memo() {
                            Some(memo_text.to_string())
                        } else {
                            None
                        };

                        BasicNoteSummary::from_parts(
                            output.value(),
                            spend_status,
                            output.output_id().output_index(),
                            memo,
                            output.key_id(),
                        )
                    })
                    .collect::<Vec<_>>();
                let orchard_notes = transaction
                    .orchard_notes()
                    .iter()
                    .map(|output| {
                        let spend_status = self.output_spend_status(output, &pending_spends);

                        let memo = if let Memo::Text(memo_text) = output.memo() {
                            Some(memo_text.to_string())
                        } else {
                            None
                        };

                        BasicNoteSummary::from_parts(
                            output.value(),
                            spend_status,
                            output.output_id().output_index(),
                            memo,
                            output.key_id(),
                        )
                    })
                    .collect::<Vec<_>>();
                let sapling_notes = transaction
                    .sapling_notes()
                    .iter()
                    .map(|output| {
                        let spend_status = self.output_spend_status(output, &pending_spends);

                        let memo = if let Memo::Text(memo_text) = output.memo() {
                            Some(memo_text.to_string())
                        } else {
                            None
                        };

                        BasicNoteSummary::from_parts(
                            output.value(),
                            spend_status,
                            output.output_id().output_index(),
                            memo,
                            output.key_id(),
                        )
                    })
                    .collect::<Vec<_>>();
                let transparent_outputs = transaction
                    .transparent_outputs()
                    .iter()
                    .map(|output| {
                        let spend_status = self.output_spend_status(output, &pending_spends);

                        BasicTransparentOutputSummary::from_parts(
                            output.value(),
                            spend_status,
                            output.output_id().output_index(),
                            output.key_id(),
                        )
                    })
                    .collect::<Vec<_>>();

                let outgoing_ironwood_notes = transaction
                    .outgoing_ironwood_notes()
                    .iter()
                    .map(|note| {
                        let memo = if let Memo::Text(memo_text) = note.memo() {
                            Some(memo_text.to_string())
                        } else {
                            None
                        };

                        Ok(OutgoingNoteSummary {
                            memo,
                            value: note.value(),
                            recipient: note
                                .encoded_recipient(&self.chain_type)
                                .map_err(zcash_address::ParseError::Unified)?,
                            recipient_unified_address: note
                                .encoded_recipient_full_unified_address(&self.chain_type),
                            output_index: note.output_id().output_index(),
                            account_id: note.key_id().account_id,
                            scope: Scope::from(note.key_id().scope),
                        })
                    })
                    .collect::<Result<Vec<_>, SummaryError>>()?;
                let outgoing_orchard_notes = transaction
                    .outgoing_orchard_notes()
                    .iter()
                    .map(|note| {
                        let memo = if let Memo::Text(memo_text) = note.memo() {
                            Some(memo_text.to_string())
                        } else {
                            None
                        };

                        Ok(OutgoingNoteSummary {
                            memo,
                            value: note.value(),
                            recipient: note
                                .encoded_recipient(&self.chain_type)
                                .map_err(zcash_address::ParseError::Unified)?,
                            recipient_unified_address: note
                                .encoded_recipient_full_unified_address(&self.chain_type),
                            output_index: note.output_id().output_index(),
                            account_id: note.key_id().account_id,
                            scope: Scope::from(note.key_id().scope),
                        })
                    })
                    .collect::<Result<Vec<_>, SummaryError>>()?;
                let outgoing_sapling_notes = transaction
                    .outgoing_sapling_notes()
                    .iter()
                    .map(|note| {
                        let memo = if let Memo::Text(memo_text) = note.memo() {
                            Some(memo_text.to_string())
                        } else {
                            None
                        };

                        OutgoingNoteSummary {
                            output_index: note.output_id().output_index(),
                            memo,
                            value: note.value(),
                            recipient: note
                                .encoded_recipient(&self.chain_type)
                                .expect("infallible"),
                            recipient_unified_address: note
                                .encoded_recipient_full_unified_address(&self.chain_type),
                            account_id: note.key_id().account_id,
                            scope: Scope::from(note.key_id().scope),
                        }
                    })
                    .collect::<Vec<_>>();

                let outgoing_transparent_outputs = if kind == TransactionKind::Received {
                    Vec::new()
                } else {
                    self.outgoing_transparent_output_summaries(transaction, &spends)
                };

                // add price to transaction summary
                // takes price from the day of transaction's datetime. otherwise, current price.
                // TODO: historical prices currently unimplemented
                // let mut price = None;
                // for daily_price in self.price_list.daily_prices() {
                //     if daily_price.time > transaction.datetime() {
                //         assert!(daily_price.time - transaction.datetime() < 24 * 60 * 60);
                //         price = Some(daily_price.price_usd);
                //         break;
                //     }
                // }
                // if price.is_none() {
                //     price = self.price_list.current_price().and_then(|current_price| {
                //         if transaction.datetime() <= current_price.time
                //             && transaction.datetime() > current_price.time - 2 * 24 * 60 * 60
                //         // exchange APIs may start daily prices 2 days back
                //         {
                //             Some(current_price.price_usd)
                //         } else {
                //             None
                //         }
                //     });
                // }

                Ok(TransactionSummary {
                    txid: transaction.txid(),
                    datetime: transaction.datetime(),
                    status: transaction.status(),
                    blockheight: transaction.status().get_height(),
                    kind,
                    value,
                    fee,
                    zec_price: None,
                    pools_sent_from,
                    ironwood_notes,
                    orchard_notes,
                    sapling_notes,
                    transparent_outputs,
                    outgoing_ironwood_notes,
                    outgoing_orchard_notes,
                    outgoing_sapling_notes,
                    outgoing_transparent_outputs,
                    op_return_data: super::transparent::op_return_texts(transaction.transaction()),
                })
            })
            .collect::<Result<Vec<_>, SummaryError>>()?;

        transaction_summaries.sort_by(|summary_a, summary_b| {
            match summary_a.status.cmp(&summary_b.status) {
                Ordering::Equal => {
                    // TODO: order tex transactions correctly by checking inputs / outputs are the wallet's refund addresses
                    summary_a.txid.cmp(&summary_b.txid)
                }
                otherwise => otherwise,
            }
        });

        if reverse_sort {
            transaction_summaries.reverse();
        }

        Ok(TransactionSummaries::new(transaction_summaries))
    }

    fn outgoing_transparent_output_summaries(
        &self,
        transaction: &TransactionRecord,
        spends: &SpendsByPool<'_>,
    ) -> Vec<OutgoingTransparentOutputSummary> {
        let tex_recipients = self.tex_recipients(spends);
        let unified_recipients = transaction
            .change_memos()
            .into_iter()
            .flat_map(ParsedMemo::into_unified_addresses)
            .collect::<Vec<_>>();
        transaction
            .transaction()
            .transparent_bundle()
            .map_or(Vec::new(), |bundle| {
                bundle
                    .outputs_with_index()
                    .filter_map(|(output_index, output)| {
                        let recipient = match output {
                            OutputRef::Legacy(legacy) => match legacy.recipient_address()? {
                                TransparentAddress::PublicKeyHash(hash)
                                    if tex_recipients.contains(&hash) =>
                                {
                                    Address::Tex(hash).encode(&self.chain_type)
                                }
                                address => unified_recipient_of(&address, &unified_recipients)
                                    .map_or_else(
                                        || address.encode(&self.chain_type),
                                        |unified| unified.encode(&self.chain_type),
                                    ),
                            },
                            OutputRef::Pq(post_quantum) => {
                                Receiver::PqP2sh(output_receiver(post_quantum))
                                    .to_zcash_address(self.chain_type.network_type())
                                    .encode()
                            }
                        };

                        Some(OutgoingTransparentOutputSummary {
                            value: output.value().into_u64(),
                            recipient,
                            output_index,
                        })
                    })
                    .collect()
            })
    }

    // A send to a TEX address deshields to a refund address first, and the
    // change memo of that transaction records the TEX address. The chain
    // holds the recipient of the transaction that spends the refund coin as
    // a P2PKH script alone. A stranger can pay a refund address and attach
    // any memo to a note it sends, so only change memos are read.
    fn tex_recipients(&self, spends: &SpendsByPool<'_>) -> Vec<TexHash> {
        let spends_refund_coins_alone = spends.spends_no_shielded()
            && spends
                .transparent
                .iter()
                .all(|coin| coin.key_id().scope() == TransparentScope::Refund);
        spends
            .transparent
            .iter()
            .filter(|_| spends_refund_coins_alone)
            .filter_map(|coin| self.wallet_transactions.get(&coin.output_id().txid()))
            .flat_map(TransactionRecord::change_memos)
            .flat_map(ParsedMemo::into_tex_recipients)
            .collect()
    }

    #[must_use]
    pub fn note_summaries<N>(&self, include_spent_notes: bool) -> NoteSummaries
    where
        N: NoteInterface<KeyId = pepper_sync::keys::KeyId>,
    {
        let pending_spends = pepper_sync::pending_spends(&self.wallet_transactions);
        let note_summaries = self
            .wallet_outputs::<N>()
            .into_iter()
            .filter(|&note| {
                if include_spent_notes {
                    true
                } else {
                    note.spending_transaction().is_none()
                        && !pending_spends.contains_key(&note.output_id())
                }
            })
            .map(|note| {
                let memo = if let Memo::Text(memo_text) = note.memo() {
                    Some(memo_text.to_string())
                } else {
                    None
                };
                let transaction = self.output_transaction(note);

                NoteSummary {
                    value: note.value(),
                    status: transaction.status(),
                    block_height: transaction.status().get_height(),
                    spend_status: self.output_spend_status(note, &pending_spends),
                    memo,
                    time: transaction.datetime(),
                    txid: note.output_id().txid(),
                    output_index: note.output_id().output_index(),
                    account_id: note.key_id().account_id,
                    scope: note.key_id().scope.into(),
                }
            })
            .collect();

        NoteSummaries::new(note_summaries)
    }

    #[must_use]
    pub fn transparent_output_summaries(
        &self,
        include_spent_transparent_outputs: bool,
    ) -> Vec<TransparentOutputSummary> {
        let pending_spends = pepper_sync::pending_spends(&self.wallet_transactions);
        self.wallet_outputs::<TransparentOutput>()
            .into_iter()
            .filter(|&transparent_output| {
                if include_spent_transparent_outputs {
                    true
                } else {
                    transparent_output.spending_transaction().is_none()
                        && !pending_spends.contains_key(&transparent_output.output_id())
                }
            })
            .map(|transparent_output| {
                let transaction = self.output_transaction(transparent_output);

                TransparentOutputSummary {
                    value: transparent_output.value(),
                    status: transaction.status(),
                    block_height: transaction.status().get_height(),
                    spend_status: self.output_spend_status(transparent_output, &pending_spends),
                    time: transaction.datetime(),
                    txid: transparent_output.output_id().txid(),
                    output_index: transparent_output.output_id().output_index(),
                    account_id: transparent_output.key_id().account_id(),
                    scope: transparent_output.key_id().scope(),
                    address_index: transparent_output.key_id().address_index().index(),
                }
            })
            .collect()
    }
}

// A transparent-only unified address is paid at its transparent receiver, so
// the chain holds the bare receiver. The change memo of the send records the
// address the user typed.
fn unified_recipient_of<'a>(
    address: &TransparentAddress,
    unified_recipients: &'a [UnifiedAddress],
) -> Option<&'a UnifiedAddress> {
    unified_recipients.iter().find(|unified| {
        !unified.has_orchard()
            && !unified.has_sapling()
            && unified.transparent().and_then(TransparentReceiver::legacy) == Some(address)
    })
}

#[cfg(test)]
mod tests {
    use crate::testutils::test_vectors::seeds;
    use pepper_sync::wallet::{IronwoodNote, OrchardNote, OutputId, TransactionRecord};
    use zcash_primitives::transaction::TxId;
    use zcash_protocol::memo::Memo;
    use zl_common::status::ConfirmationStatus;

    use crate::mocks::orchard_note::OrchardCryptoNoteBuilder;
    use crate::wallet::LightWallet;

    fn regtest_wallet(mnemonic_phrase: &str) -> LightWallet {
        crate::testutils::synthetic_wallet::SyntheticWalletBuilder::new(mnemonic_phrase).build()
    }

    #[test]
    fn a_transparent_output_is_named_by_the_transparent_only_unified_address_recorded() {
        use zcash_keys::address::UnifiedAddress;
        use zcash_transparent::address::TransparentAddress;

        const PAID: TransparentAddress = TransparentAddress::PublicKeyHash([3; 20]);
        const OTHER: TransparentAddress = TransparentAddress::PublicKeyHash([4; 20]);
        const UNRECORDED: TransparentAddress = TransparentAddress::PublicKeyHash([5; 20]);
        let transparent_only = |address| {
            UnifiedAddress::from_receivers(None, None, Some(address), None, None)
                .expect("a transparent receiver suffices")
        };
        let recorded = [transparent_only(OTHER), transparent_only(PAID)];

        assert_eq!(
            super::unified_recipient_of(&PAID, &recorded),
            Some(&recorded[1])
        );
        assert_eq!(super::unified_recipient_of(&UNRECORDED, &recorded), None);
    }

    #[test]
    fn a_transparent_output_keeps_its_address_when_the_recorded_address_has_a_shielded_receiver() {
        use zcash_keys::address::UnifiedAddress;
        use zcash_transparent::address::TransparentAddress;

        const PAID: TransparentAddress = TransparentAddress::PublicKeyHash([3; 20]);
        let wallet = regtest_wallet(seeds::HOSPITAL_MUSEUM_SEED);
        let orchard = wallet
            .unified_addresses()
            .values()
            .next()
            .expect("a new wallet holds its first unified address")
            .orchard()
            .copied();
        let recorded = [
            UnifiedAddress::from_receivers(orchard, None, Some(PAID), None, None)
                .expect("an orchard receiver suffices"),
        ];

        assert_eq!(super::unified_recipient_of(&PAID, &recorded), None);
    }

    #[test]
    fn tex_recipients_are_read_from_change_memos_alone() {
        use zl_common::memo::{Recipient, TEX_HASH_LEN, create_wallet_internal_memo};

        const FROM_A_STRANGER: [u8; TEX_HASH_LEN] = [1; TEX_HASH_LEN];
        const FROM_THIS_WALLET: [u8; TEX_HASH_LEN] = [2; TEX_HASH_LEN];
        let chain_type = regtest_wallet(seeds::HOSPITAL_MUSEUM_SEED).chain_type();
        let txid = TxId::from_bytes([1; 32]);
        let notes = [
            (zip32::Scope::External, FROM_A_STRANGER),
            (zip32::Scope::Internal, FROM_THIS_WALLET),
        ]
        .into_iter()
        .zip(0..)
        .map(|((scope, hash), output_index)| {
            let memo = create_wallet_internal_memo(&chain_type, &[Recipient::Tex(hash)])
                .expect("a TEX address encodes");
            IronwoodNote::new_for_test(
                OutputId::new(txid, output_index),
                zip32::AccountId::ZERO,
                scope,
                OrchardCryptoNoteBuilder::default().build(),
                Memo::Arbitrary(Box::new(memo.bytes)),
                None,
            )
        })
        .collect();
        let record = TransactionRecord::new_for_test_with_ironwood_notes(
            txid,
            ConfirmationStatus::Confirmed(10.into()),
            notes,
            vec![],
        );

        let recorded = record
            .change_memos()
            .into_iter()
            .flat_map(zl_common::memo::ParsedMemo::into_tex_recipients)
            .collect::<Vec<_>>();
        assert_eq!(recorded, [FROM_THIS_WALLET]);
    }

    #[test]
    fn tex_recipients_are_read_only_for_a_spend_of_refund_coins_alone() {
        use pepper_sync::keys::transparent::{TransparentAddressId, TransparentScope};
        use pepper_sync::wallet::TransparentOutput;
        use zcash_keys::keys::transparent::NonHardenedChildIndex;
        use zcash_protocol::value::Zatoshis;
        use zcash_transparent::address::Script;
        use zcash_transparent::bundle::TxOut;
        use zl_common::engine::TransparentOutputOps as _;
        use zl_common::memo;

        use crate::wallet::transaction::SpendsByPool;

        const RECORDED: memo::TexHash = [2; memo::TEX_HASH_LEN];
        const OUTPUT_VALUE: Zatoshis = Zatoshis::const_from_u64(10_000);
        let mut wallet = regtest_wallet(seeds::HOSPITAL_MUSEUM_SEED);
        let funding_txid = TxId::from_bytes([1; 32]);
        let change_memo = memo::create_wallet_internal_memo(
            &wallet.chain_type(),
            &[memo::Recipient::Tex(RECORDED)],
        )
        .expect("a TEX address encodes");
        let change = IronwoodNote::new_for_test(
            OutputId::new(funding_txid, 0),
            zip32::AccountId::ZERO,
            zip32::Scope::Internal,
            OrchardCryptoNoteBuilder::default().build(),
            Memo::Arbitrary(Box::new(change_memo.bytes)),
            None,
        );
        wallet.wallet_transactions.insert(
            funding_txid,
            TransactionRecord::new_for_test_with_ironwood_notes(
                funding_txid,
                ConfirmationStatus::Confirmed(10.into()),
                vec![change],
                vec![],
            ),
        );
        let output = |scope, output_index| {
            TransparentOutput::from_parts(
                OutputId::new(funding_txid, output_index),
                TransparentAddressId::new(
                    zip32::AccountId::ZERO,
                    scope,
                    NonHardenedChildIndex::ZERO,
                ),
                TxOut::new(OUTPUT_VALUE, Script::default()),
            )
        };
        let refund_output = output(TransparentScope::Refund, 1);
        let external_output = output(TransparentScope::External, 2);
        let spends = |transparent| SpendsByPool {
            transparent,
            sapling: Vec::new(),
            orchard: Vec::new(),
            ironwood: Vec::new(),
        };

        assert_eq!(
            wallet.tex_recipients(&spends(vec![&refund_output])),
            [RECORDED]
        );
        assert_eq!(
            wallet.tex_recipients(&spends(vec![&refund_output, &external_output])),
            Vec::<memo::TexHash>::new()
        );
    }

    /// Migrated from libtonode
    /// `fast::spendable_balance_includes_notes_in_incomplete_shards`: the
    /// property is spendable-balance composition over wallet state: a
    /// confirmed, positioned note whose block has no completed orchard
    /// shard (sync state carries no orchard shard ranges, so the note lives
    /// in the trailing incomplete shard) still counts as spendable. The
    /// integration version only produced that condition incidentally via
    /// regtest's tiny tree. Here it is constructed explicitly.
    /// (Lives here to share this module's record-fabrication rig, though
    /// `spendable_balance` itself is defined in wallet/balance.rs.)
    #[test]
    fn spendable_balance_includes_notes_in_incomplete_shards() {
        use incrementalmerkletree::Position;
        use orchard::value::NoteValue;
        use pepper_sync::sync::{ScanPriority, ScanRange};
        use pepper_sync::wallet::SyncState;
        use zcash_protocol::consensus::BlockHeight;

        let mut wallet = regtest_wallet(seeds::HOSPITAL_MUSEUM_SEED);

        // Birthday..tip fully scanned; no completed orchard shards.
        wallet.sync_state = SyncState::new_for_test(vec![ScanRange::from_parts(
            BlockHeight::from_u32(1)..BlockHeight::from_u32(21),
            ScanPriority::Scanned,
        )]);

        // The anchor height is capped by the sapling tree's newest
        // checkpoint (get_target_and_anchor_heights); give it one at the
        // tip, as sync would have.
        {
            use shardtree::store::{Checkpoint, ShardStore as _};
            wallet
                .shard_trees
                .sapling
                .store_mut()
                .add_checkpoint(BlockHeight::from_u32(20), Checkpoint::tree_empty())
                .unwrap();
        }

        let txid = TxId::from_bytes([1; 32]);
        wallet.wallet_transactions.insert(
            txid,
            TransactionRecord::new_for_test_with_ironwood_notes(
                txid,
                ConfirmationStatus::Confirmed(10.into()),
                vec![IronwoodNote::new_for_test(
                    OutputId::new(txid, 0),
                    zip32::AccountId::ZERO,
                    zip32::Scope::External,
                    OrchardCryptoNoteBuilder::default()
                        .value(NoteValue::from_raw(100_000))
                        .build(),
                    Memo::Empty,
                    Some(Position::from(0)),
                )],
                vec![],
            ),
        );

        assert_eq!(
            wallet
                .spendable_balance::<pepper_sync::wallet::IronwoodNote>(
                    zip32::AccountId::ZERO,
                    false
                )
                .unwrap()
                .into_u64(),
            100_000
        );
    }

    fn unstored_sapling_receiver(seed: &str) -> sapling_crypto::PaymentAddress {
        use crate::wallet::keys::unified::ReceiverSelection;

        let (_, address) = regtest_wallet(seed)
            .generate_unified_address(ReceiverSelection::sapling_only(), zip32::AccountId::ZERO)
            .expect("a full viewing key derives a sapling address");
        *address
            .sapling()
            .expect("a sapling-only selection holds a sapling receiver")
    }

    fn wallet_with_sapling_payments(
        recipient: sapling_crypto::PaymentAddress,
        scope: zip32::Scope,
        payments: u8,
    ) -> LightWallet {
        use pepper_sync::wallet::OutgoingSaplingNote;

        use crate::mocks::SaplingCryptoNoteBuilder;

        let mut wallet = regtest_wallet(seeds::HOSPITAL_MUSEUM_SEED);
        wallet.wallet_transactions.extend((1..=payments).map(|id| {
            let txid = TxId::from_bytes([id; 32]);
            let mut paid_note = SaplingCryptoNoteBuilder::default();
            paid_note.recipient(recipient);
            let outgoing_note = OutgoingSaplingNote::new_for_test(
                OutputId::new(txid, 0),
                zip32::AccountId::ZERO,
                scope,
                paid_note.build(),
                Memo::Empty,
                None,
            );
            let record =
                TransactionRecord::new_for_test(txid, ConfirmationStatus::Confirmed(5.into()))
                    .with_outgoing_sapling_notes_for_test(vec![outgoing_note]);
            (txid, record)
        }));
        wallet
    }

    const ONE_PAYMENT: u8 = 1;
    const MANY_PAYMENTS: u8 = 20;

    async fn viewing_key_derivations(listing: impl Future<Output = usize>, listed: u8) -> usize {
        use crate::wallet::keys::viewing;

        let before = viewing::DERIVATIONS.get();
        assert_eq!(listing.await, usize::from(listed));
        viewing::DERIVATIONS.get() - before
    }

    async fn derivations_to_summarize(scope: zip32::Scope, payments: u8) -> usize {
        let recipient = unstored_sapling_receiver(seeds::HOSPITAL_MUSEUM_SEED);
        let wallet = wallet_with_sapling_payments(recipient, scope, payments);
        let listing = async {
            wallet
                .transaction_summaries(false)
                .await
                .expect("every recorded transaction has a summary")
                .0
                .len()
        };
        viewing_key_derivations(listing, payments).await
    }

    #[tokio::test]
    async fn summaries_of_a_longer_history_derive_no_more_viewing_keys() {
        assert_eq!(
            derivations_to_summarize(zip32::Scope::External, MANY_PAYMENTS).await,
            derivations_to_summarize(zip32::Scope::External, ONE_PAYMENT).await
        );
    }

    #[tokio::test]
    async fn summaries_of_change_alone_derive_no_viewing_key() {
        assert_eq!(
            derivations_to_summarize(zip32::Scope::Internal, MANY_PAYMENTS).await,
            0
        );
    }

    #[cfg(feature = "perspective")]
    #[tokio::test]
    async fn value_transfers_of_a_longer_history_derive_no_more_viewing_keys() {
        let derivations = async |payments| {
            let recipient = unstored_sapling_receiver(seeds::ABANDON_ART_SEED);
            let wallet = wallet_with_sapling_payments(recipient, zip32::Scope::External, payments);
            let listing = async {
                wallet
                    .value_transfers(false)
                    .await
                    .expect("every recorded transaction has value transfers")
                    .iter()
                    .count()
            };
            viewing_key_derivations(listing, payments).await
        };

        assert_eq!(
            derivations(MANY_PAYMENTS).await,
            derivations(ONE_PAYMENT).await
        );
    }

    #[tokio::test]
    async fn a_payment_to_my_unstored_address_is_a_send_to_self() {
        use super::data::{SendType, TransactionKind};

        let kind_of_a_payment_to = async |recipient_seed: &str| {
            let recipient = unstored_sapling_receiver(recipient_seed);
            let wallet =
                wallet_with_sapling_payments(recipient, zip32::Scope::External, ONE_PAYMENT);
            assert!(
                wallet
                    .unified_addresses()
                    .values()
                    .all(|stored| stored.sapling() != Some(&recipient))
            );
            wallet
                .transaction_summaries(false)
                .await
                .expect("every recorded transaction has a summary")
                .0
                .into_iter()
                .map(|summary| summary.kind)
                .collect::<Vec<_>>()
        };

        assert_eq!(
            [
                kind_of_a_payment_to(seeds::HOSPITAL_MUSEUM_SEED).await,
                kind_of_a_payment_to(seeds::ABANDON_ART_SEED).await,
            ],
            [
                vec![TransactionKind::Sent(SendType::SendToSelf)],
                vec![TransactionKind::Sent(SendType::Send)],
            ]
        );
    }

    /// Migrated from libtonode `slow::sapling_to_sapling_scan_together`:
    /// transaction summaries order a sapling funding receive and its
    /// subsequent spend by height, with correct txids and values, and the
    /// spend's outgoing sapling notes carry the recipient and value. The
    /// original produced these records through a LocalNet round trip. Here
    /// they are fabricated directly. (The original name hints at
    /// scan-batching, but its assertions only ever checked summary output.
    /// Scan-batching coverage belongs to pepper-sync's scan layer.)
    #[tokio::test]
    async fn sapling_to_sapling_scan_together() {
        use pepper_sync::wallet::OutgoingSaplingNote;
        use sapling_crypto::value::NoteValue;
        use zcash_keys::encoding::encode_payment_address;
        use zcash_protocol::consensus::Parameters as _;

        use crate::mocks::SaplingCryptoNoteBuilder;
        use crate::wallet::keys::unified::ReceiverSelection;

        let funding_value = 100_000;
        let spent_value = 20_000;

        let mut wallet = regtest_wallet(seeds::HOSPITAL_MUSEUM_SEED);
        let network = wallet.chain_type();

        let mut external_wallet = regtest_wallet(seeds::ABANDON_ART_SEED);
        let (_, destination_ua) = external_wallet
            .generate_unified_address(ReceiverSelection::sapling_only(), zip32::AccountId::ZERO)
            .unwrap();
        let destination = *destination_ua.sapling().unwrap();

        let funding_txid = TxId::from_bytes([1; 32]);
        let spent_txid = TxId::from_bytes([2; 32]);

        let mut funded_crypto_note = SaplingCryptoNoteBuilder::default();
        funded_crypto_note.value(NoteValue::from_raw(funding_value));
        // The spend linkage itself is not fabricated: summary derivation
        // validates a spent note against the spending transaction's actual
        // bundle nullifiers, and none of this test's assertions concern
        // spend status. (sapling_incoming_sapling_outgoing covers spend
        // status through views that read the wallet records directly.)
        let funded_note = pepper_sync::wallet::SaplingNote::new_for_test(
            OutputId::new(funding_txid, 0),
            zip32::AccountId::ZERO,
            zip32::Scope::External,
            funded_crypto_note.build(),
            Memo::Empty,
            Some(incrementalmerkletree::Position::from(0)),
        );
        wallet.wallet_transactions.insert(
            funding_txid,
            TransactionRecord::new_for_test(funding_txid, ConfirmationStatus::Confirmed(5.into()))
                .with_sapling_notes_for_test(vec![funded_note]),
        );

        let mut outgoing_crypto_note = SaplingCryptoNoteBuilder::default();
        outgoing_crypto_note.recipient(destination);
        outgoing_crypto_note.value(NoteValue::from_raw(spent_value));
        let outgoing_note = OutgoingSaplingNote::new_for_test(
            OutputId::new(spent_txid, 0),
            zip32::AccountId::ZERO,
            zip32::Scope::External,
            outgoing_crypto_note.build(),
            Memo::Empty,
            None,
        );
        wallet.wallet_transactions.insert(
            spent_txid,
            TransactionRecord::new_for_test(spent_txid, ConfirmationStatus::Confirmed(6.into()))
                .with_outgoing_sapling_notes_for_test(vec![outgoing_note]),
        );

        let transactions = wallet.transaction_summaries(false).await.unwrap().0;

        assert_eq!(transactions.first().unwrap().blockheight, 5.into());
        assert_eq!(transactions.first().unwrap().txid, funding_txid);
        assert_eq!(transactions.first().unwrap().value, funding_value);

        assert_eq!(transactions.get(1).unwrap().blockheight, 6.into());
        assert_eq!(transactions.get(1).unwrap().txid, spent_txid);
        assert_eq!(transactions.get(1).unwrap().value, spent_value);
        let expected_recipient = encode_payment_address(
            zcash_address::constants::hrp_sapling_payment_address(network.network_type()),
            &destination,
        );
        assert!(
            transactions
                .get(1)
                .unwrap()
                .outgoing_sapling_notes
                .iter()
                .any(|note| note.recipient == expected_recipient)
        );
        assert!(
            transactions
                .get(1)
                .unwrap()
                .outgoing_sapling_notes
                .iter()
                .any(|note| note.value == spent_value)
        );
    }

    /// Migrated from libtonode `slow::sapling_incoming_sapling_outgoing`:
    /// balances and note/transaction views across the three states of a
    /// sapling note's life: received and confirmed, pending spent by a
    /// transmitted transaction, and spent by a confirmed transaction. The
    /// original walked a LocalNet chain through those states. Here each
    /// state is fabricated and asserted directly.
    #[tokio::test]
    async fn sapling_incoming_sapling_outgoing() {
        use std::str::FromStr as _;

        use pepper_sync::wallet::{
            NoteInterface as _, OutgoingNoteInterface as _, OutgoingSaplingNote,
            OutputInterface as _, SaplingNote,
        };
        use sapling_crypto::value::NoteValue;

        use crate::lightclient::LightClient;
        use crate::mocks::SaplingCryptoNoteBuilder;
        use crate::wallet::keys::unified::ReceiverSelection;
        use crate::wallet::output::SpendStatus;

        let value = 100_000;
        let sent_value = 2_000;
        let outgoing_memo = "Outgoing Memo";

        let mut wallet = regtest_wallet(seeds::HOSPITAL_MUSEUM_SEED);
        let (_, own_sapling_ua) = wallet
            .generate_unified_address(ReceiverSelection::sapling_only(), zip32::AccountId::ZERO)
            .unwrap();
        let own_sapling_address = *own_sapling_ua.sapling().unwrap();

        let mut external_wallet = regtest_wallet(seeds::ABANDON_ART_SEED);
        let (_, external_ua) = external_wallet
            .generate_unified_address(ReceiverSelection::sapling_only(), zip32::AccountId::ZERO)
            .unwrap();
        let external_sapling_address = *external_ua.sapling().unwrap();

        // State 1: a confirmed incoming sapling note on the wallet's own
        // sapling receiver.
        let funding_txid = TxId::from_bytes([1; 32]);
        let mut incoming_crypto_note = SaplingCryptoNoteBuilder::default();
        incoming_crypto_note.recipient(own_sapling_address);
        incoming_crypto_note.value(NoteValue::from_raw(value));
        let incoming_note = SaplingNote::new_for_test(
            OutputId::new(funding_txid, 0),
            zip32::AccountId::ZERO,
            zip32::Scope::External,
            incoming_crypto_note.build(),
            Memo::Empty,
            Some(incrementalmerkletree::Position::from(0)),
        );
        wallet.wallet_transactions.insert(
            funding_txid,
            TransactionRecord::new_for_test(funding_txid, ConfirmationStatus::Confirmed(4.into()))
                .with_sapling_notes_for_test(vec![incoming_note]),
        );

        let client = LightClient::new_for_test(wallet).await;
        let balance = client
            .account_balance(zip32::AccountId::ZERO)
            .await
            .unwrap();
        assert_eq!(balance.total_sapling_balance.unwrap().into_u64(), value);
        assert_eq!(balance.confirmed_sapling_balance.unwrap().into_u64(), value);
        assert_eq!(balance.unconfirmed_sapling_balance.unwrap().into_u64(), 0);
        {
            let wallet = client.wallet().read().await;
            let received_note = wallet
                .wallet_transactions
                .get(&funding_txid)
                .unwrap()
                .sapling_notes()
                .first()
                .unwrap();
            assert_eq!(received_note.value(), value);
            assert_eq!(received_note.note().recipient(), own_sapling_address);
        }

        // State 2: the note is pending spent by a transmitted transaction
        // carrying an outgoing note with a memo.
        let sent_txid = TxId::from_bytes([2; 32]);
        {
            let mut wallet = client.wallet().write().await;
            wallet
                .wallet_transactions
                .get_mut(&funding_txid)
                .unwrap()
                .sapling_notes_mut()
                .first_mut()
                .unwrap()
                .set_spending_transaction(Some(sent_txid));

            let mut outgoing_crypto_note = SaplingCryptoNoteBuilder::default();
            outgoing_crypto_note.recipient(external_sapling_address);
            outgoing_crypto_note.value(NoteValue::from_raw(sent_value));
            let outgoing_note = OutgoingSaplingNote::new_for_test(
                OutputId::new(sent_txid, 0),
                zip32::AccountId::ZERO,
                zip32::Scope::External,
                outgoing_crypto_note.build(),
                Memo::from_str(outgoing_memo).unwrap(),
                None,
            );
            wallet.wallet_transactions.insert(
                sent_txid,
                TransactionRecord::new_for_test(
                    sent_txid,
                    ConfirmationStatus::Transmitted(5.into()),
                )
                .with_outgoing_sapling_notes_for_test(vec![outgoing_note]),
            );
        }
        {
            let wallet = client.wallet().read().await;
            let sapling_notes = wallet.note_summaries::<SaplingNote>(true);
            assert_eq!(wallet.wallet_outputs::<OrchardNote>().len(), 0);
            assert_eq!(
                sapling_notes
                    .iter()
                    .filter(|note| note.spend_status.is_confirmed_spent())
                    .count(),
                0
            );
            let pending_notes = sapling_notes
                .iter()
                .filter(|note| note.spend_status.is_pending_spent())
                .collect::<Vec<_>>();
            assert_eq!(pending_notes.len(), 1);
            let pending_sapling_note = pending_notes.first().unwrap();
            assert_eq!(pending_sapling_note.txid, funding_txid);
            if let SpendStatus::TransmittedSpent(txid) = pending_sapling_note.spend_status {
                assert_eq!(txid, sent_txid);
            } else {
                panic!("incorrect spend status!");
            }

            let sent_transaction = wallet.wallet_transactions.get(&sent_txid).unwrap();
            assert_eq!(wallet.wallet_transactions.len(), 2);
            assert_eq!(sent_transaction.total_value_sent(), sent_value);
            assert!(!sent_transaction.status().is_confirmed());
            assert_eq!(sent_transaction.status().get_height(), 5.into());

            let outgoing_sapling_note = sent_transaction
                .outgoing_sapling_notes()
                .iter()
                .find(|note| note.recipient() == external_sapling_address)
                .unwrap();
            if let Memo::Text(memo) = outgoing_sapling_note.memo() {
                assert_eq!(&String::from(memo.clone()), outgoing_memo);
            } else {
                panic!("no text memo");
            }
            assert_eq!(outgoing_sapling_note.value(), sent_value);
        }

        // State 3: the spending transaction confirms.
        {
            let mut wallet = client.wallet().write().await;
            wallet
                .wallet_transactions
                .get_mut(&sent_txid)
                .unwrap()
                .update_status(
                    ConfirmationStatus::Confirmed(5.into()),
                    crate::utils::now(),
                    false,
                );
        }
        {
            let wallet = client.wallet().read().await;
            let sent_transaction = wallet.wallet_transactions.get(&sent_txid).unwrap();
            assert!(sent_transaction.status().is_confirmed());
            assert_eq!(
                sent_transaction.status().get_confirmed_height().unwrap(),
                5.into()
            );
        }
    }
    /// Migrated from libtonode `slow::send_funds_to_all_pools`: per-pool
    /// balance aggregation over one confirmed note in each pool. The
    /// original asserted this balance check plus txid uniqueness across
    /// its transaction summaries. Its live funding round trips are covered
    /// by the two surviving chain_generics fixtures (the pool matrix
    /// itself is now offline in `lightclient::propose::pool_matrix`).
    #[tokio::test]
    async fn send_funds_to_all_pools() {
        use crate::check_client_balances;
        use crate::lightclient::LightClient;
        use crate::testutils::synthetic_wallet::SyntheticWalletBuilder;

        let value = 100_000;
        let wallet = SyntheticWalletBuilder::new(seeds::HOSPITAL_MUSEUM_SEED)
            .orchard_note(value)
            .ironwood_note(value)
            .sapling_note(value)
            .transparent_output(value)
            .build();
        let client = LightClient::new_for_test(wallet).await;
        check_client_balances!(client, i: value o: value s: value t: value);
    }
}

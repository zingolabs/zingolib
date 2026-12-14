use pepper_sync::keys::transparent::TransparentScope;
use zcash_protocol::PoolType;

use crate::wallet::summary::data;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum OutputRole {
    Payment,
    Change,
    Refund,
}

pub(crate) const fn note_role(scope: zip32::Scope) -> OutputRole {
    match scope {
        zip32::Scope::External => OutputRole::Payment,
        zip32::Scope::Internal => OutputRole::Change,
    }
}

pub(crate) const fn coin_role(scope: TransparentScope) -> OutputRole {
    match scope {
        TransparentScope::External => OutputRole::Payment,
        TransparentScope::Internal => OutputRole::Change,
        TransparentScope::Refund => OutputRole::Refund,
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Outputs {
    InRole(OutputRole),
    InPool(PoolType),
}

impl Outputs {
    fn admits(self, role: OutputRole, pool: PoolType) -> bool {
        match self {
            Outputs::InRole(wanted) => role == wanted,
            Outputs::InPool(wanted) => pool == wanted,
        }
    }
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub(crate) struct Selection {
    value: u64,
    pools: Vec<PoolType>,
    memos: Vec<String>,
}

impl Selection {
    pub(crate) fn value(&self) -> u64 {
        self.value
    }

    pub(crate) fn pools(&self) -> &[PoolType] {
        &self.pools
    }

    pub(crate) fn memos(&self) -> &[String] {
        &self.memos
    }
}

pub(crate) fn of(transaction: &data::TransactionSummary, outputs: Outputs) -> Selection {
    let coins: Vec<&data::BasicCoinSummary> = transaction
        .transparent_coins
        .iter()
        .filter(|coin| outputs.admits(coin_role(coin.key_id.scope()), PoolType::TRANSPARENT))
        .collect();
    let [ironwood, orchard, sapling] = transaction.shielded_notes_by_pool().map(|(notes, pool)| {
        notes
            .iter()
            .filter(|note| outputs.admits(note_role(note.key_id.scope), pool))
            .collect::<Vec<&data::BasicNoteSummary>>()
    });
    let notes = || ironwood.iter().chain(&orchard).chain(&sapling);
    Selection {
        value: coins
            .iter()
            .map(|coin| coin.value)
            .chain(notes().map(|note| note.value))
            .sum(),
        pools: data::pools_present([
            !coins.is_empty(),
            !sapling.is_empty(),
            !orchard.is_empty(),
            !ironwood.is_empty(),
        ]),
        memos: notes().filter_map(|note| note.memo.clone()).collect(),
    }
}

pub(crate) fn of_outgoing(
    notes: &[(&data::OutgoingNoteSummary, PoolType)],
    coins: &[&data::OutgoingCoinSummary],
) -> Selection {
    let has_notes_in = |pool: PoolType| notes.iter().any(|&(_, note_pool)| note_pool == pool);
    Selection {
        value: notes
            .iter()
            .map(|&(note, _)| note.value)
            .chain(coins.iter().map(|coin| coin.value))
            .sum(),
        pools: data::pools_present([
            !coins.is_empty(),
            has_notes_in(PoolType::SAPLING),
            has_notes_in(PoolType::ORCHARD),
            has_notes_in(PoolType::IRONWOOD),
        ]),
        memos: notes
            .iter()
            .filter_map(|&(note, _)| note.memo.clone())
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use pepper_sync::keys::KeyId;
    use pepper_sync::keys::transparent::{TransparentAddressId, TransparentScope};
    use zcash_protocol::{PoolType, TxId};
    use zcash_transparent::keys::NonHardenedChildIndex;
    use zl_common::status::ConfirmationStatus;

    use super::{OutputRole, Outputs, Selection};
    use crate::perspective;
    use crate::perspective::value_transfer::{
        SelfSendValueTransfer, SentValueTransfer, ValueTransferKind,
    };
    use crate::wallet::output::SpendStatus;
    use crate::wallet::summary::data;

    const PAYMENT_ZATS: u64 = 100_000_000;
    const COIN_ZATS: u64 = 25_000_000;
    const CHANGE_ZATS: u64 = 874_990_000;
    const MEMO_NOTE_ZATS: u64 = 0;
    const MEMO: &str = "note to self";
    const RECIPIENT: &str = "recipient address";
    const HEIGHT: u32 = 10;
    const OUTPUT_INDEX: u32 = 0;
    const TXID_BYTES: [u8; 32] = [0; 32];

    fn note(value: u64, scope: zip32::Scope, memo: Option<&str>) -> data::BasicNoteSummary {
        data::BasicNoteSummary::from_parts(
            value,
            SpendStatus::Unspent,
            OUTPUT_INDEX,
            memo.map(str::to_owned),
            KeyId {
                account_id: zip32::AccountId::ZERO,
                scope,
            },
        )
    }

    fn coin(value: u64, scope: TransparentScope) -> data::BasicCoinSummary {
        data::BasicCoinSummary::from_parts(
            value,
            SpendStatus::Unspent,
            OUTPUT_INDEX,
            TransparentAddressId::new(zip32::AccountId::ZERO, scope, NonHardenedChildIndex::ZERO),
        )
    }

    fn self_send(
        sapling_notes: Vec<data::BasicNoteSummary>,
        orchard_notes: Vec<data::BasicNoteSummary>,
        ironwood_notes: Vec<data::BasicNoteSummary>,
        transparent_coins: Vec<data::BasicCoinSummary>,
    ) -> data::TransactionSummary {
        data::TransactionSummary {
            txid: TxId::from_bytes(TXID_BYTES),
            datetime: 0,
            status: ConfirmationStatus::Confirmed(HEIGHT.into()),
            blockheight: HEIGHT.into(),
            kind: data::TransactionKind::Sent(data::SendType::SendToSelf),
            value: 0,
            fee: None,
            zec_price: None,
            pools_sent_from: vec![PoolType::ORCHARD],
            ironwood_notes,
            orchard_notes,
            sapling_notes,
            transparent_coins,
            outgoing_ironwood_notes: vec![],
            outgoing_orchard_notes: vec![],
            outgoing_sapling_notes: vec![],
            outgoing_transparent_coins: vec![],
            op_return_data: vec![],
        }
    }

    #[test]
    fn memo_to_self_leaves_out_change_sent_to_an_external_address() {
        let transaction = self_send(
            vec![],
            vec![
                note(MEMO_NOTE_ZATS, zip32::Scope::External, Some(MEMO)),
                note(CHANGE_ZATS, zip32::Scope::External, None),
            ],
            vec![],
            vec![],
        );
        let value_transfer = perspective::send_to_self_value_transfer(&transaction);
        assert_eq!(
            value_transfer.kind,
            ValueTransferKind::Sent(SentValueTransfer::SendToSelf(
                SelfSendValueTransfer::MemoToSelf
            ))
        );
        assert_eq!(value_transfer.value, MEMO_NOTE_ZATS);
    }

    #[test]
    fn memo_to_self_beside_a_send_leaves_out_change_sent_to_an_external_address() {
        let transaction = data::TransactionSummary {
            kind: data::TransactionKind::Sent(data::SendType::Send),
            ..self_send(
                vec![],
                vec![
                    note(MEMO_NOTE_ZATS, zip32::Scope::External, Some(MEMO)),
                    note(CHANGE_ZATS, zip32::Scope::External, None),
                ],
                vec![],
                vec![],
            )
        };
        assert_eq!(
            perspective::memo_to_self_beside_send(&transaction)
                .map(|value_transfer| value_transfer.value),
            Some(MEMO_NOTE_ZATS)
        );
    }

    #[test]
    fn memo_on_a_note_of_internal_scope_still_makes_a_memo_to_self() {
        let transaction = self_send(
            vec![],
            vec![note(CHANGE_ZATS, zip32::Scope::Internal, Some(MEMO))],
            vec![],
            vec![],
        );
        let value_transfer = perspective::send_to_self_value_transfer(&transaction);
        assert_eq!(
            value_transfer.kind,
            ValueTransferKind::Sent(SentValueTransfer::SendToSelf(
                SelfSendValueTransfer::MemoToSelf
            ))
        );
        assert_eq!(value_transfer.memos, vec![MEMO.to_owned()]);
    }

    #[test]
    fn payment_selection_leaves_change_out_of_every_field() {
        let transaction = self_send(
            vec![note(PAYMENT_ZATS, zip32::Scope::External, None)],
            vec![note(MEMO_NOTE_ZATS, zip32::Scope::External, Some(MEMO))],
            vec![note(CHANGE_ZATS, zip32::Scope::Internal, None)],
            vec![],
        );
        assert_eq!(
            super::of(&transaction, Outputs::InRole(OutputRole::Payment)),
            Selection {
                value: PAYMENT_ZATS + MEMO_NOTE_ZATS,
                pools: vec![PoolType::SAPLING, PoolType::ORCHARD],
                memos: vec![MEMO.to_owned()],
            }
        );
    }

    #[test]
    fn payment_selection_keeps_every_output_that_is_not_change() {
        let transaction = self_send(
            vec![],
            vec![
                note(PAYMENT_ZATS, zip32::Scope::External, None),
                note(CHANGE_ZATS, zip32::Scope::Internal, None),
            ],
            vec![],
            vec![coin(COIN_ZATS, TransparentScope::External)],
        );
        assert_eq!(
            super::of(&transaction, Outputs::InRole(OutputRole::Payment)),
            Selection {
                value: PAYMENT_ZATS + COIN_ZATS,
                pools: vec![PoolType::TRANSPARENT, PoolType::ORCHARD],
                memos: vec![],
            }
        );
        assert_eq!(
            super::of(&transaction, Outputs::InRole(OutputRole::Refund)),
            Selection {
                value: 0,
                pools: vec![],
                memos: vec![],
            }
        );
        assert_eq!(
            super::of(&transaction, Outputs::InRole(OutputRole::Change)).value(),
            CHANGE_ZATS
        );
    }

    #[test]
    fn pool_selection_takes_one_pool_whatever_the_role() {
        let transaction = self_send(
            vec![],
            vec![note(CHANGE_ZATS, zip32::Scope::Internal, None)],
            vec![
                note(PAYMENT_ZATS, zip32::Scope::Internal, Some(MEMO)),
                note(MEMO_NOTE_ZATS, zip32::Scope::External, None),
            ],
            vec![coin(COIN_ZATS, TransparentScope::Refund)],
        );
        assert_eq!(
            super::of(&transaction, Outputs::InPool(PoolType::IRONWOOD)),
            Selection {
                value: PAYMENT_ZATS + MEMO_NOTE_ZATS,
                pools: vec![PoolType::IRONWOOD],
                memos: vec![MEMO.to_owned()],
            }
        );
        assert_eq!(
            super::of(&transaction, Outputs::InPool(PoolType::TRANSPARENT)),
            Selection {
                value: COIN_ZATS,
                pools: vec![PoolType::TRANSPARENT],
                memos: vec![],
            }
        );
    }

    #[test]
    fn outgoing_selection_covers_the_notes_and_coins_it_is_given() {
        let memo_note = data::OutgoingNoteSummary {
            value: PAYMENT_ZATS,
            memo: Some(MEMO.to_owned()),
            recipient: RECIPIENT.to_owned(),
            recipient_unified_address: None,
            output_index: OUTPUT_INDEX,
            account_id: zip32::AccountId::ZERO,
            scope: data::Scope::External,
        };
        let outgoing_coin = data::OutgoingCoinSummary {
            value: COIN_ZATS,
            recipient: RECIPIENT.to_owned(),
            output_index: OUTPUT_INDEX,
        };
        assert_eq!(
            super::of_outgoing(&[(&memo_note, PoolType::SAPLING)], &[&outgoing_coin]),
            Selection {
                value: PAYMENT_ZATS + COIN_ZATS,
                pools: vec![PoolType::TRANSPARENT, PoolType::SAPLING],
                memos: vec![MEMO.to_owned()],
            }
        );
    }
}

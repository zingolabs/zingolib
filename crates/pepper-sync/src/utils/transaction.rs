use zcash_address::unified::{PqP2shReceiver, PqScheme};
use zcash_keys::address::TransparentReceiver;
use zcash_protocol::{ShieldedPool, TxId};
use zcash_transparent::bundle::pq;

use crate::protocol;
use crate::wallet::OutputId;

/// Returns the transaction Id
pub(crate) fn get_compact_txid(compact_tx: &protocol::CompactTx) -> TxId {
    let mut txid_bytes = [0u8; 32];
    txid_bytes.copy_from_slice(&compact_tx.txid);
    TxId::from_bytes(txid_bytes)
}

fn pq_receiver(output: &protocol::CompactPqTxOut) -> Option<TransparentReceiver> {
    if output.format != u32::from(pq::Format::V0.to_byte()) {
        return None;
    }
    let scheme = u8::try_from(output.scheme).ok()?;
    let commitment = <[u8; pq::COMMITMENT_BYTES]>::try_from(output.commitment.as_slice()).ok()?;

    Some(TransparentReceiver::PqP2sh(PqP2shReceiver::from_parts(
        PqScheme::from_u8(scheme),
        commitment,
    )))
}

pub(crate) fn pq_payments(
    compact_tx: &protocol::CompactTx,
) -> impl Iterator<Item = (OutputId, TransparentReceiver)> {
    let txid = get_compact_txid(compact_tx);
    compact_tx
        .pq_vout
        .iter()
        .filter_map(move |output| Some((OutputId::new(txid, output.index), pq_receiver(output)?)))
}

pub(crate) fn pq_spends(compact_tx: &protocol::CompactTx) -> impl Iterator<Item = OutputId> {
    compact_tx.pq_vin.iter().filter_map(|input| {
        let prevout_txid = <[u8; 32]>::try_from(input.prevout_txid.as_slice()).ok()?;
        Some(OutputId::new(
            TxId::from_bytes(prevout_txid),
            input.prevout_index,
        ))
    })
}

pub(crate) fn shielded_output_count(compact_tx: &protocol::CompactTx, pool: ShieldedPool) -> u32 {
    match pool {
        ShieldedPool::Sapling => compact_tx.outputs.len(),
        ShieldedPool::Orchard => compact_tx.actions.len(),
        ShieldedPool::Ironwood => compact_tx.ironwood_actions.len(),
    }
    .try_into()
    .expect("note commitment tree sizes are u32; a transaction cannot carry more outputs")
}

pub(crate) fn shielded_input_count(compact_tx: &protocol::CompactTx, pool: ShieldedPool) -> u32 {
    match pool {
        ShieldedPool::Sapling => compact_tx.spends.len(),
        ShieldedPool::Orchard => compact_tx.actions.len(),
        ShieldedPool::Ironwood => compact_tx.ironwood_actions.len(),
    }
    .try_into()
    .expect("note commitment tree sizes are u32; a transaction cannot carry more inputs")
}

#[cfg(test)]
pub(crate) const ALL_POOLS: [ShieldedPool; 3] = [
    ShieldedPool::Sapling,
    ShieldedPool::Orchard,
    ShieldedPool::Ironwood,
];

#[cfg(test)]
pub(crate) fn compact_tx(
    spends: usize,
    outputs: usize,
    actions: usize,
    ironwood_actions: usize,
) -> protocol::CompactTx {
    protocol::CompactTx {
        index: 0,
        txid: vec![0; 32],
        fee: 0,
        spends: vec![protocol::CompactSaplingSpend::default(); spends],
        outputs: vec![protocol::CompactSaplingOutput::default(); outputs],
        actions: vec![protocol::CompactOrchardAction::default(); actions],
        ironwood_actions: vec![protocol::CompactOrchardAction::default(); ironwood_actions],
        vin: vec![],
        vout: vec![],
        pq_vin: vec![],
        pq_vout: vec![],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_count_reads_each_pools_own_field() {
        let transaction = compact_tx(1, 2, 3, 4);
        assert_eq!(
            shielded_output_count(&transaction, ShieldedPool::Sapling),
            2
        );
        assert_eq!(
            shielded_output_count(&transaction, ShieldedPool::Orchard),
            3
        );
        assert_eq!(
            shielded_output_count(&transaction, ShieldedPool::Ironwood),
            4
        );
    }

    #[test]
    fn input_count_reads_spends_for_sapling_and_actions_for_action_pools() {
        let transaction = compact_tx(1, 2, 3, 4);
        assert_eq!(shielded_input_count(&transaction, ShieldedPool::Sapling), 1);
        assert_eq!(shielded_input_count(&transaction, ShieldedPool::Orchard), 3);
        assert_eq!(
            shielded_input_count(&transaction, ShieldedPool::Ironwood),
            4
        );
    }

    #[test]
    fn empty_transaction_counts_zero_for_every_pool() {
        let transaction = compact_tx(0, 0, 0, 0);
        for pool in ALL_POOLS {
            assert_eq!(shielded_output_count(&transaction, pool), 0);
            assert_eq!(shielded_input_count(&transaction, pool), 0);
        }
    }
}

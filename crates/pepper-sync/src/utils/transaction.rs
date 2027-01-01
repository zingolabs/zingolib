use zcash_protocol::{ShieldedPool, TxId};

use crate::protocol;

use crate::error::ServerError;

use super::block::hash_length_check;

/// Returns the transaction Id
pub(crate) fn get_compact_txid(compact_tx: &protocol::CompactTx) -> Result<TxId, ServerError> {
    //old code which does not check length
    // let mut txid_bytes = [0u8; 32];
    // txid_bytes.copy_from_slice(&compact_tx.txid);

    hash_length_check(&compact_tx.txid, "tx_id").map(TxId::from_bytes)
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

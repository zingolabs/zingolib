//! Wallet transparent coins and spends from full blocks (retrieved compact-scanned blocks, streamed tip blocks)

use zcash_protocol::consensus::BlockHeight;

use crate::{
    filter::{TransparentOutPoint, TransparentQuery},
    proto::Transaction,
};

/// Output paying a wallet script
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransparentCoin {
    pub outpoint: TransparentOutPoint,
    pub height: BlockHeight,
    pub value: u64,
    pub script: Vec<u8>,
    pub spent_at: Option<BlockHeight>,
}

/// Input spending a wallet outpoint (a coin of this sync or one the wallet already held)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TransparentSpend {
    pub outpoint: TransparentOutPoint,
    pub height: BlockHeight,
    /// Spending transaction, internal byte order
    pub txid: [u8; 32],
}

/// Coins and spends by (height, outpoint) (independent of retrieval completion order)
#[derive(Debug, Default, Clone)]
pub(crate) struct TransparentLedger {
    pub(crate) coins: Vec<TransparentCoin>,
    pub(crate) spends: Vec<TransparentSpend>,
}

fn txid(tx: &Transaction) -> Option<[u8; 32]> {
    tx.txid.as_slice().try_into().ok()
}

/// Inputs of `tx` spending `query` outpoints (coinbase = index 0, no real inputs)
fn wallet_inputs<'a>(
    tx: &'a Transaction,
    query: &'a TransparentQuery,
) -> impl Iterator<Item = TransparentOutPoint> + 'a {
    tx.vin
        .iter()
        .filter(|_| tx.index != 0)
        .filter_map(|input| {
            Some(TransparentOutPoint {
                txid: input.prevout_txid.as_slice().try_into().ok()?,
                index: input.prevout_index,
            })
        })
        .filter(|outpoint| query.has_outpoint(outpoint))
}

/// `(index, value, script)` of outputs of `tx` paying `query` scripts
fn wallet_outputs<'a>(
    tx: &'a Transaction,
    query: &'a TransparentQuery,
) -> impl Iterator<Item = (u32, u64, &'a [u8])> + 'a {
    tx.vout
        .iter()
        .enumerate()
        .filter(|(_, output)| query.has_script(&output.script_pub_key))
        .map(|(index, output)| {
            (
                u32::try_from(index).expect("transaction outputs fit u32"),
                output.value,
                output.script_pub_key.as_slice(),
            )
        })
}

/// `true` when `tx` pays a wallet script or spends a wallet outpoint
pub(crate) fn touches_wallet(tx: &Transaction, query: &TransparentQuery) -> bool {
    wallet_inputs(tx, query).next().is_some() || wallet_outputs(tx, query).next().is_some()
}

impl TransparentLedger {
    /// Records the wallet's spends then receives of each transaction in block order
    ///
    /// - received outpoints join `query` at once (spent later in the same block or after)
    /// - returns the query of only the added outpoints
    pub(crate) fn apply_block(
        &mut self,
        height: BlockHeight,
        vtx: &[Transaction],
        query: &mut TransparentQuery,
    ) -> TransparentQuery {
        let mut added = TransparentQuery::default();
        for tx in vtx {
            let Some(spending_txid) = txid(tx) else {
                continue;
            };
            for outpoint in wallet_inputs(tx, query).collect::<Vec<_>>() {
                self.record_spend(outpoint, height, spending_txid);
            }
            let received = wallet_outputs(tx, query)
                .map(|(index, value, script)| TransparentCoin {
                    outpoint: TransparentOutPoint {
                        txid: spending_txid,
                        index,
                    },
                    height,
                    value,
                    script: script.to_vec(),
                    spent_at: None,
                })
                .collect::<Vec<_>>();
            for coin in received {
                if self
                    .coins
                    .iter()
                    .any(|known| known.outpoint == coin.outpoint)
                {
                    continue;
                }
                if !query.add_outpoints([coin.outpoint]).is_empty() {
                    added.add_outpoints([coin.outpoint]);
                }
                self.coins.push(coin);
            }
        }
        self.coins.sort_by_key(|coin| (coin.height, coin.outpoint));
        self.spends
            .sort_by_key(|spend| (spend.height, spend.outpoint));
        added
    }

    /// Spend of `outpoint` by `txid` at `height` (once per outpoint and height), its coin marked spent
    pub(crate) fn record_spend(
        &mut self,
        outpoint: TransparentOutPoint,
        height: BlockHeight,
        txid: [u8; 32],
    ) {
        if !self
            .spends
            .iter()
            .any(|spend| spend.outpoint == outpoint && spend.height == height)
        {
            self.spends.push(TransparentSpend {
                outpoint,
                height,
                txid,
            });
            self.spends
                .sort_by_key(|spend| (spend.height, spend.outpoint));
        }
        if let Some(coin) = self.coins.iter_mut().find(|coin| coin.outpoint == outpoint) {
            coin.spent_at.get_or_insert(height);
        }
    }

    /// Keeps the coins and spends at heights `kept` holds for (rollback, tip range reset)
    pub(crate) fn retain(&mut self, kept: impl Fn(BlockHeight) -> bool) {
        self.coins.retain(|coin| kept(coin.height));
        self.spends.retain(|spend| kept(spend.height));
        for coin in &mut self.coins {
            if coin.spent_at.is_some_and(|spent_at| !kept(spent_at)) {
                coin.spent_at = None;
            }
        }
    }
}

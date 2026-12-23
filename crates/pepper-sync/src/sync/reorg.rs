#![forbid(unsafe_code)]

use tokio::sync::mpsc;
use zcash_primitives::block::BlockHash;
use zcash_protocol::consensus::BlockHeight;

use crate::client;
use crate::engine::SyncStateOps;
use crate::error::{ServerError, SyncError};
use crate::sync::ScanPriority;
use crate::sync::state::VerifyEnd;
use crate::utils::block;
use crate::wallet::traits::{
    SyncBlocks, SyncNullifiers, SyncOutPoints, SyncShardTrees, SyncTransactions, SyncWallet,
};

const BLOCK_ABOVE: u32 = 1;
const HIGHEST_HELD: usize = 0;
const GALLOP_FACTOR: usize = 2;
const GALLOP_STEP: usize = 1;
const HALF: usize = 2;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Evidence {
    wallet_tip: BlockHeight,
    server_tip: BlockHeight,
    held: Vec<(BlockHeight, BlockHash)>,
    highest_agreement: Option<usize>,
    lowest_difference: Option<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RewindTo(BlockHeight);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Response {
    Agrees,
    Unconfirmed { agreed_at: BlockHeight },
    Rewind(RewindTo),
    Contradicted { lowest_difference: BlockHeight },
    NothingComparable,
}

#[must_use]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Rewound {
    to: BlockHeight,
}

impl Rewound {
    pub(crate) fn to(&self) -> BlockHeight {
        self.to
    }
}

impl Evidence {
    pub(crate) fn of_wallet<W>(
        wallet: &mut W,
        wallet_tip: BlockHeight,
        server_tip: BlockHeight,
        highest_compared: BlockHeight,
        allowance: u32,
    ) -> Result<Self, W::Error>
    where
        W: SyncBlocks,
    {
        let lowest_compared = wallet_tip.saturating_sub(allowance);
        let highest_compared = highest_compared.min(server_tip);
        let held = if lowest_compared <= highest_compared {
            wallet
                .get_wallet_blocks_mut()?
                .range(lowest_compared..=highest_compared)
                .rev()
                .map(|(height, wallet_block)| (*height, wallet_block.block_hash()))
                .collect()
        } else {
            Vec::new()
        };

        Ok(Self::of_held(wallet_tip, server_tip, held))
    }

    fn of_held(
        wallet_tip: BlockHeight,
        server_tip: BlockHeight,
        held: Vec<(BlockHeight, BlockHash)>,
    ) -> Self {
        Self {
            wallet_tip,
            server_tip,
            held,
            highest_agreement: None,
            lowest_difference: None,
        }
    }

    pub(crate) fn wallet_tip(&self) -> BlockHeight {
        self.wallet_tip
    }

    fn next(&self) -> Option<usize> {
        match (self.highest_agreement, self.lowest_difference) {
            (None, None) => (!self.held.is_empty()).then_some(HIGHEST_HELD),
            (Some(_), None) => None,
            (None, Some(difference)) => {
                let lowest_held = self.held.len().checked_sub(GALLOP_STEP)?;
                let next = (difference * GALLOP_FACTOR + GALLOP_STEP).min(lowest_held);

                (next > difference).then_some(next)
            }
            (Some(agreement), Some(difference)) => {
                let middle = difference + (agreement - difference) / HALF;

                (middle > difference).then_some(middle)
            }
        }
    }

    fn record(&mut self, position: usize, server_hash: BlockHash) {
        let agrees = self
            .held
            .get(position)
            .is_some_and(|(_, wallet_hash)| *wallet_hash == server_hash);
        if agrees {
            self.highest_agreement = Some(position);
        } else {
            self.lowest_difference = Some(position);
        }
    }

    fn height_at(&self, position: Option<usize>) -> Option<BlockHeight> {
        position
            .and_then(|position| self.held.get(position))
            .map(|(height, _)| *height)
    }

    /// - Requests one block from the server for each height it compares, at most twice the base-two logarithm of the
    ///   number of blocks the wallet holds in the compared window.
    pub(crate) async fn collect(
        mut self,
        fetch_request_sender: mpsc::UnboundedSender<client::FetchRequest>,
    ) -> Result<Self, ServerError> {
        while let Some(position) = self.next() {
            let Some((height, _)) = self.held.get(position).copied() else {
                break;
            };
            let server_block =
                client::get_compact_block(fetch_request_sender.clone(), height).await?;
            self.record(position, block::get_compact_hash(&server_block));
        }

        Ok(self)
    }

    pub(crate) fn response(&self, allowance: u32) -> Response {
        let agreement = self.height_at(self.highest_agreement);
        let difference = self.height_at(self.lowest_difference);
        match (agreement, difference) {
            (Some(agreement), Some(_)) if self.wallet_tip - agreement <= allowance => {
                Response::Rewind(RewindTo(agreement))
            }
            (_, Some(lowest_difference)) => Response::Contradicted { lowest_difference },
            (Some(agreed_at), None) if self.server_tip < self.wallet_tip => {
                Response::Unconfirmed { agreed_at }
            }
            (Some(_), None) => Response::Agrees,
            (None, None) => Response::NothingComparable,
        }
    }
}

/// - Removes the wallet's blocks, transactions, nullifiers, outpoints, scan targets and shard tree data above the
///   agreement.
/// - Returns every scanned range above the agreement to be scanned again, with the first blocks set to `Verify`.
/// - Lowers the transparent scan floor to the agreement and unsets a caught up height above it.
/// - Sets the wallet's save flag.
pub(crate) fn rewind<W>(wallet: &mut W, rewind_to: RewindTo) -> Result<Rewound, SyncError<W::Error>>
where
    W: SyncWallet + SyncBlocks + SyncTransactions + SyncNullifiers + SyncOutPoints + SyncShardTrees,
{
    let RewindTo(to) = rewind_to;
    let first_reopened = to + BLOCK_ABOVE;
    super::truncate_wallet_data(wallet, to)?;
    let sync_state = wallet
        .get_sync_state_mut()
        .map_err(SyncError::WalletError)?;
    sync_state.reopen_scan_ranges_inner(first_reopened);
    let _verified_first_by_the_scanner =
        sync_state.set_verify_scan_range(first_reopened, VerifyEnd::VerifyLowest);
    sync_state.merge_scan_ranges(ScanPriority::Verify);
    sync_state.lower_transparent_scan_floor(to);
    sync_state.clear_caught_up_height_above(to);
    wallet.set_save_flag().map_err(SyncError::WalletError)?;

    Ok(Rewound { to })
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALLOWANCE: u32 = 40;
    const WALLET_TIP: u32 = 100;
    const WALLET_HASH: BlockHash = BlockHash([0; 32]);
    const OTHER_HASH: BlockHash = BlockHash([1; 32]);
    const LOWEST_HELD: u32 = WALLET_TIP - ALLOWANCE;

    fn height(height: u32) -> BlockHeight {
        BlockHeight::from_u32(height)
    }

    fn held(heights: impl DoubleEndedIterator<Item = u32>) -> Vec<(BlockHeight, BlockHash)> {
        heights
            .rev()
            .map(|held_height| (height(held_height), WALLET_HASH))
            .collect()
    }

    fn collected(
        mut evidence: Evidence,
        server_agrees_through: Option<u32>,
    ) -> (Evidence, Vec<BlockHeight>) {
        let mut compared = Vec::new();
        while let Some(position) = evidence.next() {
            let compared_height = evidence
                .height_at(Some(position))
                .expect("`next` returns a position of a block the wallet holds");
            let agrees = server_agrees_through
                .is_some_and(|agrees_through| compared_height <= height(agrees_through));
            evidence.record(position, if agrees { WALLET_HASH } else { OTHER_HASH });
            compared.push(compared_height);
        }

        (evidence, compared)
    }

    fn evidence_to_the_wallet_tip() -> Evidence {
        Evidence::of_held(
            height(WALLET_TIP),
            height(WALLET_TIP),
            held(LOWEST_HELD..=WALLET_TIP),
        )
    }

    #[test]
    fn agreement_at_the_wallet_tip_is_one_comparison_and_agrees() {
        let (evidence, compared) = collected(evidence_to_the_wallet_tip(), Some(WALLET_TIP));

        assert_eq!(compared, [height(WALLET_TIP)]);
        assert_eq!(evidence.response(ALLOWANCE), Response::Agrees);
    }

    #[test]
    fn a_difference_above_an_agreement_rewinds_to_the_agreement_at_every_depth() {
        for depth in 1..=ALLOWANCE {
            let agreement = WALLET_TIP - depth;

            let (evidence, _compared) = collected(evidence_to_the_wallet_tip(), Some(agreement));

            assert_eq!(
                evidence.response(ALLOWANCE),
                Response::Rewind(RewindTo(height(agreement))),
                "depth {depth}"
            );
        }
    }

    #[test]
    fn the_boundary_is_found_in_logarithmically_many_comparisons() {
        const DOUBLE: u32 = 2;
        let most_comparisons = usize::try_from(DOUBLE * (ALLOWANCE + 1).ilog2() + DOUBLE)
            .expect("a comparison count of a 40 block window fits a usize");

        for depth in 1..=ALLOWANCE {
            let (_evidence, compared) =
                collected(evidence_to_the_wallet_tip(), Some(WALLET_TIP - depth));

            assert!(
                compared.len() <= most_comparisons,
                "depth {depth}: {compared:?}"
            );
        }
    }

    #[test]
    fn a_shallow_difference_is_found_in_two_comparisons() {
        let (_evidence, compared) = collected(evidence_to_the_wallet_tip(), Some(WALLET_TIP - 1));

        assert_eq!(compared, [height(WALLET_TIP), height(WALLET_TIP - 1)]);
    }

    #[test]
    fn a_difference_at_every_held_block_is_contradicted_at_the_lowest() {
        let (evidence, _compared) = collected(evidence_to_the_wallet_tip(), None);

        assert_eq!(
            evidence.response(ALLOWANCE),
            Response::Contradicted {
                lowest_difference: height(LOWEST_HELD)
            }
        );
    }

    #[test]
    fn an_agreement_deeper_than_the_allowance_is_contradicted() {
        const SMALLER_ALLOWANCE: u32 = 5;
        const DEPTH: u32 = SMALLER_ALLOWANCE + 1;

        let (evidence, _compared) =
            collected(evidence_to_the_wallet_tip(), Some(WALLET_TIP - DEPTH));

        assert_eq!(
            evidence.response(SMALLER_ALLOWANCE),
            Response::Contradicted {
                lowest_difference: height(WALLET_TIP - DEPTH + 1)
            }
        );
    }

    #[test]
    fn agreement_at_a_server_tip_below_the_wallet_tip_is_unconfirmed() {
        const SERVER_TIP: u32 = WALLET_TIP - 3;
        let evidence = Evidence::of_held(
            height(WALLET_TIP),
            height(SERVER_TIP),
            held(LOWEST_HELD..=SERVER_TIP),
        );

        let (evidence, compared) = collected(evidence, Some(SERVER_TIP));

        assert_eq!(compared, [height(SERVER_TIP)]);
        assert_eq!(
            evidence.response(ALLOWANCE),
            Response::Unconfirmed {
                agreed_at: height(SERVER_TIP)
            }
        );
    }

    #[test]
    fn a_difference_at_a_server_tip_below_the_wallet_tip_rewinds_to_the_agreement() {
        const SERVER_TIP: u32 = WALLET_TIP - 3;
        const AGREEMENT: u32 = SERVER_TIP - 2;
        let evidence = Evidence::of_held(
            height(WALLET_TIP),
            height(SERVER_TIP),
            held(LOWEST_HELD..=SERVER_TIP),
        );

        let (evidence, _compared) = collected(evidence, Some(AGREEMENT));

        assert_eq!(
            evidence.response(ALLOWANCE),
            Response::Rewind(RewindTo(height(AGREEMENT)))
        );
    }

    #[test]
    fn a_wallet_that_holds_no_block_in_the_window_has_nothing_comparable() {
        let evidence = Evidence::of_held(height(WALLET_TIP), height(WALLET_TIP), Vec::new());

        let (evidence, compared) = collected(evidence, Some(WALLET_TIP));

        assert_eq!(compared, []);
        assert_eq!(evidence.response(ALLOWANCE), Response::NothingComparable);
    }

    #[test]
    fn a_gap_in_the_held_blocks_rewinds_to_the_highest_held_agreement() {
        const HELD_BELOW_THE_GAP: u32 = WALLET_TIP - 10;
        const SERVER_AGREES_THROUGH: u32 = WALLET_TIP - 4;
        let evidence = Evidence::of_held(
            height(WALLET_TIP),
            height(WALLET_TIP),
            held((LOWEST_HELD..=HELD_BELOW_THE_GAP).chain(WALLET_TIP - 1..=WALLET_TIP)),
        );

        let (evidence, _compared) = collected(evidence, Some(SERVER_AGREES_THROUGH));

        assert_eq!(
            evidence.response(ALLOWANCE),
            Response::Rewind(RewindTo(height(HELD_BELOW_THE_GAP)))
        );
    }
}

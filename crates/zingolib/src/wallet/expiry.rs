//! The transaction expiry delta.
//!
//! ZIP 203 sizes the delta in blocks for a wall-clock duration of about 50
//! minutes, and NU7's shorter block spacing rescales it (zingo-adrs
//! zingolib/0056). One rule lives here and every build site asks it, so a
//! proposal's expiry is known before the builder exists; the values are the
//! builder's own per-branch constants.

use zcash_primitives::transaction::builder::{
    BLOSSOM_DEFAULT_TX_EXPIRY_DELTA, NU7_DEFAULT_TX_EXPIRY_DELTA,
};
use zcash_protocol::consensus::{BlockHeight, BranchId, NetworkUpgrade, Parameters};

/// The expiry delta ZIP 203 recommends from NU7 activation: the 50 minutes
/// [`BLOSSOM_DEFAULT_TX_EXPIRY_DELTA`] held at the 75-second spacing, in
/// 25-second blocks.
pub const NU7_TX_EXPIRY_DELTA: u32 = NU7_DEFAULT_TX_EXPIRY_DELTA;

/// Nodes reject a transaction whose expiry is within this many blocks of the
/// next block as `tx-expiring-soon`. Sends are held when capping expiry at an
/// imminent upgrade boundary would place the transaction inside this window.
pub const TX_EXPIRING_SOON_BLOCKS: u32 = 3;

/// Returned when a pending network upgrade is too close to the target height
/// to build a transaction whose capped expiry clears the node's
/// `tx-expiring-soon` threshold.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error(
    "Transactions cannot be sent this close to the network upgrade activating at height {activation_height} (target height {target_height}). Try again after it activates."
)]
pub struct UpgradeHoldError {
    /// Target height of the proposed transaction.
    pub target_height: BlockHeight,
    /// Activation height of the imminent network upgrade.
    pub activation_height: BlockHeight,
}

/// The first scheduled upgrade activation strictly after `height`, if any.
pub fn next_activation_after(
    chain: &impl Parameters,
    height: BlockHeight,
) -> Option<BlockHeight> {
    match BranchId::for_height(chain, height).height_bounds(chain) {
        Some((_, Some(next))) => Some(next),
        _ => None,
    }
}

/// Caps `expiry_height` at the last block (`activation_height - 1`) of the
/// consensus branch active at `target_height`, refusing the send when capping
/// leaves fewer than [`TX_EXPIRING_SOON_BLOCKS`] blocks before expiry.
pub fn cap_expiry_at_branch_end(
    chain: &impl Parameters,
    target_height: BlockHeight,
    expiry_height: BlockHeight,
) -> Result<BlockHeight, UpgradeHoldError> {
    let Some(next_activation) = next_activation_after(chain, target_height) else {
        return Ok(expiry_height);
    };
    let branch_end = next_activation - 1;
    let capped = expiry_height.min(branch_end);
    if u32::from(capped) < u32::from(target_height).saturating_add(TX_EXPIRING_SOON_BLOCKS) {
        return Err(UpgradeHoldError {
            target_height,
            activation_height: next_activation,
        });
    }
    Ok(capped)
}

/// The expiry delta of a transaction targeting `target_height`:
/// [`NU7_TX_EXPIRY_DELTA`] from the NU7 activation,
/// [`BLOSSOM_DEFAULT_TX_EXPIRY_DELTA`] below it and on a chain that never
/// activates NU7.
pub fn tx_expiry_delta(chain: &impl Parameters, target_height: BlockHeight) -> u32 {
    let nu7_active = chain
        .activation_height(NetworkUpgrade::Nu7)
        .is_some_and(|activation| target_height >= activation);
    if nu7_active {
        NU7_TX_EXPIRY_DELTA
    } else {
        BLOSSOM_DEFAULT_TX_EXPIRY_DELTA
    }
}

/// The expiry height of a transaction targeting `target_height`.
pub fn tx_expiry_height(chain: &impl Parameters, target_height: BlockHeight) -> BlockHeight {
    target_height + tx_expiry_delta(chain, target_height)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ChainType;
    use crate::testutils::mock_activation_heights_with;

    const ACTIVATION: u32 = 10;

    fn chain_activating_nu7_at(height: Option<u32>) -> ChainType {
        ChainType::Regtest(mock_activation_heights_with(|era| era.set_nu7(height)))
    }

    /// The delta flips at the activation height itself, since a transaction
    /// targeting the activation block is validated under NU7.
    #[test]
    fn the_delta_triples_from_the_activation_height() {
        let chain = chain_activating_nu7_at(Some(ACTIVATION));
        assert_eq!(
            tx_expiry_delta(&chain, BlockHeight::from_u32(ACTIVATION - 1)),
            BLOSSOM_DEFAULT_TX_EXPIRY_DELTA
        );
        assert_eq!(
            tx_expiry_delta(&chain, BlockHeight::from_u32(ACTIVATION)),
            NU7_TX_EXPIRY_DELTA
        );
        assert_eq!(
            tx_expiry_height(&chain, BlockHeight::from_u32(ACTIVATION)),
            BlockHeight::from_u32(ACTIVATION + NU7_TX_EXPIRY_DELTA)
        );
    }

    /// A chain that never activates NU7 keeps the pre-NU7 delta at every height.
    #[test]
    fn a_chain_without_nu7_keeps_the_default_delta() {
        let chain = chain_activating_nu7_at(None);
        assert_eq!(
            tx_expiry_delta(&chain, BlockHeight::from_u32(u32::MAX / 2)),
            BLOSSOM_DEFAULT_TX_EXPIRY_DELTA
        );
    }

    #[test]
    fn cap_expiry_caps_at_branch_end_and_enforces_hold_window() {
        let activation = 500u32;
        let chain = chain_activating_nu7_at(Some(activation));

        // Well before activation: capped at activation - 1.
        let target = BlockHeight::from_u32(activation - 10);
        let raw_expiry = tx_expiry_height(&chain, target);
        assert_eq!(
            cap_expiry_at_branch_end(&chain, target, raw_expiry),
            Ok(BlockHeight::from_u32(activation - 1))
        );

        // Last allowed pre-upgrade target: target = activation - 4, branch_end = activation - 1
        // => 3 blocks of headroom (>= TX_EXPIRING_SOON_BLOCKS).
        let last_ok = BlockHeight::from_u32(activation - 1 - TX_EXPIRING_SOON_BLOCKS);
        assert_eq!(
            cap_expiry_at_branch_end(&chain, last_ok, tx_expiry_height(&chain, last_ok)),
            Ok(BlockHeight::from_u32(activation - 1))
        );

        // Final 3 blocks before activation (target = activation - 3..=activation - 1) are held.
        for offset in 1..=TX_EXPIRING_SOON_BLOCKS {
            let held_target = BlockHeight::from_u32(activation - offset);
            assert_eq!(
                cap_expiry_at_branch_end(
                    &chain,
                    held_target,
                    tx_expiry_height(&chain, held_target)
                ),
                Err(UpgradeHoldError {
                    target_height: held_target,
                    activation_height: BlockHeight::from_u32(activation),
                })
            );
        }

        // At activation itself, no further upgrade is scheduled: uncapped.
        let at_activation = BlockHeight::from_u32(activation);
        let post_expiry = tx_expiry_height(&chain, at_activation);
        assert_eq!(
            cap_expiry_at_branch_end(&chain, at_activation, post_expiry),
            Ok(post_expiry)
        );
    }
}

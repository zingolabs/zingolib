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
use zcash_protocol::consensus::{BlockHeight, NetworkUpgrade, Parameters};

/// The expiry delta ZIP 203 recommends from NU7 activation: the 50 minutes
/// [`BLOSSOM_DEFAULT_TX_EXPIRY_DELTA`] held at the 75-second spacing, in
/// 25-second blocks.
pub const NU7_TX_EXPIRY_DELTA: u32 = NU7_DEFAULT_TX_EXPIRY_DELTA;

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

    const ACTIVATION: u32 = 10;

    fn chain_activating_nu7_at(height: Option<u32>) -> ChainType {
        let Some(height) = height else {
            return ChainType::DEFAULT_REGTEST;
        };

        ChainType::Regtest(
            crate::LocalNetwork::new(&[
                (NetworkUpgrade::Nu6_3, BlockHeight::from_u32(1)),
                (NetworkUpgrade::Nu7, BlockHeight::from_u32(height)),
            ])
            .expect("NU7 activates at or above height 1"),
        )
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
}

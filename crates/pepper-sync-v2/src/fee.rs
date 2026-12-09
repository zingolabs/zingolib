//! ZIP 317 marginal fee a server may quote in `GetStandardFee`
//!
//! - values and heights: ZIP 317 "Revision 2" (ZIP 2009), `FEE_REDUCTION_HEIGHT` per network
//! - `zcash_primitives` carries only the pre-Revision-2 value ([`MARGINAL_FEE`]), no height rule

use zcash_primitives::transaction::fees::zip317::MARGINAL_FEE;
use zcash_protocol::{
    consensus::{BlockHeight, NetworkType},
    value::Zatoshis,
};

const REVISION_2_MARGINAL_FEE: Zatoshis = Zatoshis::const_from_u64(1_000);
const MAINNET_FEE_REDUCTION_HEIGHT: u32 = 3_590_000;
const TESTNET_FEE_REDUCTION_HEIGHT: u32 = 4_465_026;

/// ZIP 317 `marginal_fee` values for a transaction mined at `height`
///
/// - regtest: either revision's value (ZIP 317 defines no `FEE_REDUCTION_HEIGHT` for it)
fn marginal_fees(network: NetworkType, height: BlockHeight) -> &'static [Zatoshis] {
    let reduction_height = match network {
        NetworkType::Main => MAINNET_FEE_REDUCTION_HEIGHT,
        NetworkType::Test => TESTNET_FEE_REDUCTION_HEIGHT,
        NetworkType::Regtest => return &[MARGINAL_FEE, REVISION_2_MARGINAL_FEE],
    };
    match u32::from(height) < reduction_height {
        true => &[MARGINAL_FEE],
        false => &[REVISION_2_MARGINAL_FEE],
    }
}

/// `quoted` as a fee, `None` unless ZIP 317 permits it at a server whose best tip is `tip`
///
/// - permitted: the value at `tip` or at `tip + 1` (ZIP 317: a node applies the next block's height)
pub(crate) fn permitted(network: NetworkType, tip: BlockHeight, quoted: u64) -> Option<Zatoshis> {
    [tip, tip + 1]
        .into_iter()
        .flat_map(|height| marginal_fees(network, height))
        .copied()
        .find(|fee| u64::from(*fee) == quoted)
}

#[cfg(test)]
mod tests {
    use zcash_protocol::consensus::{BlockHeight, NetworkType};

    use super::permitted;

    /// `(network, server tip, quoted) → accepted` across both `FEE_REDUCTION_HEIGHT`s (ZIP 317 Revision 2)
    #[test]
    fn only_the_zip_317_marginal_fee_at_the_server_tip_is_accepted() {
        let cases = [
            (NetworkType::Main, 3_589_998, 5_000, Some(5_000)),
            (NetworkType::Main, 3_589_998, 1_000, None),
            (NetworkType::Main, 3_589_999, 5_000, Some(5_000)),
            (NetworkType::Main, 3_589_999, 1_000, Some(1_000)),
            (NetworkType::Main, 3_590_000, 1_000, Some(1_000)),
            (NetworkType::Main, 3_590_000, 5_000, None),
            (NetworkType::Main, 3_700_000, 999, None),
            (NetworkType::Main, 3_700_000, 0, None),
            (NetworkType::Main, 3_700_000, u64::MAX, None),
            (NetworkType::Test, 4_465_024, 1_000, None),
            (NetworkType::Test, 4_465_024, 5_000, Some(5_000)),
            (NetworkType::Test, 4_465_025, 1_000, Some(1_000)),
            (NetworkType::Test, 4_465_026, 5_000, None),
            (NetworkType::Test, 4_465_026, 1_000, Some(1_000)),
            (NetworkType::Regtest, 5, 5_000, Some(5_000)),
            (NetworkType::Regtest, 5, 1_000, Some(1_000)),
            (NetworkType::Regtest, 5, 2_000, None),
        ];
        for (network, tip, quoted, accepted) in cases {
            assert_eq!(
                permitted(network, BlockHeight::from_u32(tip), quoted).map(u64::from),
                accepted,
                "{network:?}, server tip {tip}, quoted {quoted}"
            );
        }
    }
}

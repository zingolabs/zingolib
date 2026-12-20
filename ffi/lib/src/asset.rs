#![forbid(unsafe_code)]

use zcash_protocol::value::{self, Zatoshis};

const ZEC_DECIMALS: u32 = value::COIN.ilog10();

const HELD_ASSETS: &[Asset] = &[Asset::Zec];

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum Chain {
    Zcash,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum Asset {
    Zec,
}

impl Asset {
    const fn description(self) -> AssetDescription {
        match self {
            Asset::Zec => AssetDescription {
                asset: self,
                chain: Chain::Zcash,
                decimals: ZEC_DECIMALS,
            },
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Record)]
pub struct AssetDescription {
    pub asset: Asset,
    pub chain: Chain,
    pub decimals: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Record)]
pub struct BaseUnits {
    pub high: u64,
    pub low: u64,
}

impl From<u64> for BaseUnits {
    fn from(low: u64) -> Self {
        BaseUnits {
            high: u64::MIN,
            low,
        }
    }
}

impl From<BaseUnits> for u128 {
    fn from(units: BaseUnits) -> Self {
        (u128::from(units.high) << u64::BITS) | u128::from(units.low)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Record)]
pub struct Amount {
    pub asset: Asset,
    pub units: BaseUnits,
}

impl From<Zatoshis> for Amount {
    fn from(zatoshis: Zatoshis) -> Self {
        Amount {
            asset: Asset::Zec,
            units: BaseUnits::from(zatoshis.into_u64()),
        }
    }
}

#[uniffi::export]
pub fn assets() -> Vec<AssetDescription> {
    HELD_ASSETS
        .iter()
        .copied()
        .map(Asset::description)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::UniFfiTag;

    const ONE_ZEC: Zatoshis = Zatoshis::const_from_u64(value::COIN);
    const ZEC_DECIMAL_PLACES: u32 = 8;
    const SMALLEST_HIGH_LIMB: u64 = 1;
    const SMALLEST_HIGH_LIMB_UNITS: u128 = 1 << u64::BITS;

    fn survives_the_wire<T>(sent: T) -> bool
    where
        T: uniffi::Lower<UniFfiTag>
            + uniffi::Lift<UniFfiTag, FfiType = <T as uniffi::Lower<UniFfiTag>>::FfiType>
            + PartialEq
            + Copy,
    {
        T::try_lift(T::lower(sent)).is_ok_and(|received| received == sent)
    }

    #[test]
    fn the_wallet_holds_zec_first() {
        assert_eq!(
            assets().first(),
            Some(&AssetDescription {
                asset: Asset::Zec,
                chain: Chain::Zcash,
                decimals: ZEC_DECIMAL_PLACES,
            })
        );
    }

    #[test]
    fn every_held_asset_is_described_once() {
        let described: Vec<Asset> = assets()
            .iter()
            .map(|description| description.asset)
            .collect();
        assert_eq!(described, HELD_ASSETS);
    }

    #[test]
    fn a_zatoshi_amount_names_zec_and_keeps_its_units() {
        let amount = Amount::from(ONE_ZEC);
        assert_eq!(amount.asset, Asset::Zec);
        assert_eq!(u128::from(amount.units), u128::from(value::COIN));
    }

    #[test]
    fn the_high_limb_counts_whole_low_limbs() {
        let units = BaseUnits {
            high: SMALLEST_HIGH_LIMB,
            low: u64::MIN,
        };
        assert_eq!(u128::from(units), SMALLEST_HIGH_LIMB_UNITS);
    }

    #[test]
    fn the_largest_units_fill_both_limbs() {
        let units = BaseUnits {
            high: u64::MAX,
            low: u64::MAX,
        };
        assert_eq!(u128::from(units), u128::MAX);
    }

    #[test]
    fn every_asset_type_survives_the_wire_encoding() {
        let amount = Amount::from(ONE_ZEC);
        assert!(survives_the_wire(Chain::Zcash));
        assert!(survives_the_wire(Asset::Zec));
        assert!(survives_the_wire(Asset::Zec.description()));
        assert!(survives_the_wire(amount.units));
        assert!(survives_the_wire(amount));
        assert!(survives_the_wire(BaseUnits {
            high: u64::MAX,
            low: u64::MAX,
        }));
    }
}

//! Sync configuration.

#[cfg(feature = "serialization")]
use std::io::{Read, Write};
use std::num::{NonZeroU8, NonZeroU32, ParseIntError};
use std::str::FromStr;

#[cfg(feature = "serialization")]
use byteorder::{ReadBytesExt, WriteBytesExt};
use zcash_keys::keys::transparent::gap_limits::GapLimits;

use crate::keys::transparent::TransparentScope;

/// Performance level.
///
/// The higher the performance level the higher the memory usage and storage.
// TODO: revisit after implementing nullifier refetching
#[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
pub enum PerformanceLevel {
    /// - output budget per scan load is quartered
    /// - nullifier map only contains chain tip
    Low,
    /// - nullifier map has a small maximum size
    /// - nullifier map only contains chain tip
    Medium,
    /// - nullifier map has a large maximum size
    #[default]
    High,
    /// - output budget per scan load is quadrupled
    /// - nullifier map has no maximum size
    ///
    /// WARNING: this may cause the wallet to become less responsive on slower systems and may use a lot of memory for
    /// wallets with a lot of transactions.
    Maximum,
}

#[cfg(feature = "serialization")]
impl PerformanceLevel {
    fn serialized_version() -> u8 {
        0
    }

    /// Deserialize into `reader`
    pub fn read<R: Read>(mut reader: R) -> std::io::Result<Self> {
        crate::serialization::read_version(
            &mut reader,
            "PerformanceLevel",
            Self::serialized_version(),
        )?;

        Ok(match reader.read_u8()? {
            0 => Self::Low,
            1 => Self::Medium,
            2 => Self::High,
            3 => Self::Maximum,
            _ => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "failed to read valid performance level",
                ));
            }
        })
    }

    /// Serialize into `writer`
    pub fn write<W: Write>(&mut self, mut writer: W) -> std::io::Result<()> {
        writer.write_u8(Self::serialized_version())?;

        writer.write_u8(match self {
            Self::Low => 0,
            Self::Medium => 1,
            Self::High => 2,
            Self::Maximum => 3,
        })?;

        Ok(())
    }
}

impl std::fmt::Display for PerformanceLevel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Low => write!(f, "low"),
            Self::Medium => write!(f, "medium"),
            Self::High => write!(f, "high"),
            Self::Maximum => write!(f, "maximum"),
        }
    }
}

/// Sync configuration.
#[derive(Default, Debug, Clone, PartialEq, Eq)]
pub struct SyncConfig {
    /// Transparent address discovery configuration.
    pub transparent_address_discovery: TransparentAddressDiscovery,
    /// Performance level
    pub performance_level: PerformanceLevel,
    /// Shutdown on completion
    ///
    /// If not set, sync will not shutdown until the consumer sets the `SyncMode` to `Shutdown` variant.
    /// The sync engine will regularly check for new blocks mined so the wallet will always be updated to the state
    /// of the latest chain.
    ///
    /// If set, sync will still check for any newly mined blocks during scanning. But when the wallet is completely
    /// up-to-date with the latest chain, a running sync will shutdown. A sync the consumer has paused stays paused,
    /// and shuts down once it is resumed and completes again.
    pub shutdown_on_completion: bool,
}

#[cfg(feature = "serialization")]
impl SyncConfig {
    fn serialized_version() -> u8 {
        2
    }

    /// Deserialize into `reader`
    pub fn read<R: Read>(mut reader: R) -> std::io::Result<Self> {
        let version = crate::serialization::read_version(
            &mut reader,
            "SyncConfig",
            Self::serialized_version(),
        )?;

        let gap_limit = GapLimit::nearest(reader.read_u8()?);
        let scopes = reader.read_u8()?;
        let performance_level = if version >= 1 {
            PerformanceLevel::read(&mut reader)?
        } else {
            PerformanceLevel::High
        };
        let shutdown_on_completion = if version >= 2 {
            reader.read_u8()? != 0
        } else {
            false
        };

        Ok(Self {
            transparent_address_discovery: TransparentAddressDiscovery {
                gap_limit,
                scopes: TransparentAddressDiscoveryScopes {
                    external: scopes & 0b1 != 0,
                    internal: scopes & 0b10 != 0,
                    refund: scopes & 0b100 != 0,
                },
            },
            performance_level,
            shutdown_on_completion,
        })
    }

    /// Serialize into `writer`
    pub fn write<W: Write>(&mut self, mut writer: W) -> std::io::Result<()> {
        writer.write_u8(Self::serialized_version())?;
        writer.write_u8(self.transparent_address_discovery.gap_limit.get())?;
        let mut scopes = 0;
        if self.transparent_address_discovery.scopes.external {
            scopes |= 0b1;
        }
        if self.transparent_address_discovery.scopes.internal {
            scopes |= 0b10;
        }
        if self.transparent_address_discovery.scopes.refund {
            scopes |= 0b100;
        }
        writer.write_u8(scopes)?;
        self.performance_level.write(&mut writer)?;
        writer.write_u8(self.shutdown_on_completion as u8)?;

        Ok(())
    }
}

#[derive(Debug, thiserror::Error)]
pub enum InvalidGapLimit {
    #[error("gap limit is not a whole number from 0 to 255: {0}")]
    NotANumber(#[from] ParseIntError),
    #[error("gap limit {0} is outside {min} to {max}", min = GapLimit::MIN, max = GapLimit::MAX)]
    OutOfBounds(u8),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct GapLimit(NonZeroU8);

impl GapLimit {
    pub const MIN: Self = Self(NonZeroU8::MIN);
    pub const DEFAULT: Self = Self(NonZeroU8::new(10).expect("10 is not zero"));
    pub const RECOVERY: Self = Self(NonZeroU8::new(20).expect("20 is not zero"));
    pub const MAX: Self = Self(NonZeroU8::new(100).expect("100 is not zero"));

    #[must_use]
    pub const fn new(limit: u8) -> Option<Self> {
        match NonZeroU8::new(limit) {
            Some(limit) if limit.get() <= Self::MAX.get() => Some(Self(limit)),
            _ => None,
        }
    }

    #[must_use]
    pub const fn get(self) -> u8 {
        self.0.get()
    }

    #[cfg(feature = "serialization")]
    fn nearest(limit: u8) -> Self {
        NonZeroU8::new(limit).map_or(Self::MIN, |limit| Self(limit.min(Self::MAX.0)))
    }
}

impl Default for GapLimit {
    fn default() -> Self {
        Self::DEFAULT
    }
}

impl std::fmt::Display for GapLimit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

impl FromStr for GapLimit {
    type Err = InvalidGapLimit;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let limit = text.parse()?;

        Self::new(limit).ok_or(InvalidGapLimit::OutOfBounds(limit))
    }
}

/// Transparent address configuration.
///
/// Sets which `scopes` will be searched for addresses in use, scanning relevant transactions, up to a given `gap_limit`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransparentAddressDiscovery {
    pub gap_limit: GapLimit,
    /// Sets the scopes for transparent address discovery.
    pub scopes: TransparentAddressDiscoveryScopes,
}

impl Default for TransparentAddressDiscovery {
    fn default() -> Self {
        Self {
            gap_limit: GapLimit::DEFAULT,
            scopes: TransparentAddressDiscoveryScopes::default(),
        }
    }
}

impl TransparentAddressDiscovery {
    #[must_use]
    pub fn minimal() -> Self {
        Self {
            gap_limit: GapLimit::MIN,
            scopes: TransparentAddressDiscoveryScopes::default(),
        }
    }

    #[must_use]
    pub fn recovery() -> Self {
        Self {
            gap_limit: GapLimit::RECOVERY,
            scopes: TransparentAddressDiscoveryScopes::recovery(),
        }
    }

    #[must_use]
    pub fn disabled() -> Self {
        Self {
            gap_limit: GapLimit::MIN,
            scopes: TransparentAddressDiscoveryScopes {
                external: false,
                internal: false,
                refund: false,
            },
        }
    }

    #[must_use]
    pub fn gap_limits(&self) -> GapLimits {
        let limit = NonZeroU32::from(self.gap_limit.0);

        GapLimits::new(limit, limit, limit, limit)
    }

    #[must_use]
    pub fn searches(&self, scope: TransparentScope) -> bool {
        match scope {
            TransparentScope::External => self.scopes.external,
            TransparentScope::Internal => self.scopes.internal,
            TransparentScope::SingleUse => self.scopes.refund,
            TransparentScope::PQExternal => true,
        }
    }
}

/// Sets the active scopes for transparent address recovery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransparentAddressDiscoveryScopes {
    /// External.
    pub external: bool,
    /// Internal.
    pub internal: bool,
    /// Refund.
    pub refund: bool,
}

impl Default for TransparentAddressDiscoveryScopes {
    fn default() -> Self {
        Self {
            external: true,
            internal: false,
            refund: true,
        }
    }
}

impl TransparentAddressDiscoveryScopes {
    /// Constructor with all all scopes active.
    #[must_use]
    pub fn recovery() -> Self {
        Self {
            external: true,
            internal: true,
            refund: true,
        }
    }
}

#[cfg(all(test, feature = "serialization"))]
mod tests {
    use super::*;

    #[test]
    fn a_gap_limit_is_from_1_to_100() {
        for limit in [1, 10, 20, 100] {
            assert_eq!(GapLimit::new(limit).map(GapLimit::get), Some(limit));
        }
        for limit in [0, 101, u8::MAX] {
            assert_eq!(GapLimit::new(limit), None);
            assert!(matches!(
                limit.to_string().parse::<GapLimit>(),
                Err(InvalidGapLimit::OutOfBounds(refused)) if refused == limit
            ));
        }
        assert!(matches!(
            "ten".parse::<GapLimit>(),
            Err(InvalidGapLimit::NotANumber(_))
        ));
    }

    #[test]
    fn a_stored_gap_limit_outside_the_bounds_is_read_as_the_nearest_bound() {
        for (stored, read) in [
            (0, GapLimit::MIN),
            (1, GapLimit::MIN),
            (20, GapLimit::RECOVERY),
            (100, GapLimit::MAX),
            (u8::MAX, GapLimit::MAX),
        ] {
            let mut bytes = Vec::new();
            SyncConfig::default()
                .write(&mut bytes)
                .expect("a write to memory does not fail");
            // byte after the version byte
            bytes[1] = stored;

            let config = SyncConfig::read(bytes.as_slice())
                .expect("only the gap limit differs from the written config");
            assert_eq!(config.transparent_address_discovery.gap_limit, read);
        }
    }

    /// Each reader is given only a serialized version above the one its type writes. A reader that refuses the
    /// version returns invalid data. A reader that read on would report the end of the input.
    #[test]
    fn readers_refuse_serialized_versions_above_their_own() {
        let newer_sync_config = [SyncConfig::serialized_version() + 1];
        let newer_performance_level = [PerformanceLevel::serialized_version() + 1];

        for (type_name, read) in [
            (
                "SyncConfig",
                SyncConfig::read(newer_sync_config.as_slice()).map(drop),
            ),
            (
                "PerformanceLevel",
                PerformanceLevel::read(newer_performance_level.as_slice()).map(drop),
            ),
        ] {
            assert_eq!(
                read.expect_err(type_name).kind(),
                std::io::ErrorKind::InvalidData,
                "{type_name}"
            );
        }
    }
}

use zcash_protocol::consensus::{BlockHeight, BranchId, NetworkUpgrade, Parameters};
use zingo_common_components::protocol::ActivationHeights;

mod tree_state;

pub use tree_state::{InvalidTreeState, Tree, TreeStateReply};

/// Compiled-in unscheduled network upgrades eligible for stateless send-time
/// activation from `GetLightdInfo`.
///
/// Mainnet NU8 is unscheduled at build time and resolves statelessly from
/// `GetLightdInfo` (with 2-of-3 public operator quorum); Testnet NU8 is
/// statically scheduled at height 4,726,000 so Testnet takes the zero-RPC
/// fast path.
pub const RPC_UPGRADE_ALLOWLIST: &[NetworkUpgrade] = &[NetworkUpgrade::Nu8];

/// The network types a lightclient can connect to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChainType {
    /// Mainnet
    Mainnet,
    /// Testnet
    Testnet,
    /// Regtest
    Regtest(ActivationHeights),
}

/// Stack-scoped [`Parameters`] for a single send, proposal, migration, or
/// pre-transmit check.
///
/// Overrides at most one allowlisted unscheduled upgrade without mutating
/// [`ChainType`] or persisting runtime activation heights.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RuntimeChainType {
    base: ChainType,
    upgrade_override: Option<(NetworkUpgrade, BlockHeight)>,
}

impl RuntimeChainType {
    /// Wraps `base` with no runtime upgrade override.
    pub const fn from_base(base: ChainType) -> Self {
        Self {
            base,
            upgrade_override: None,
        }
    }

    /// Wraps `base` with a stack-scoped activation override for `upgrade`.
    pub const fn with_upgrade_activation(
        base: ChainType,
        upgrade: NetworkUpgrade,
        activation_height: BlockHeight,
    ) -> Self {
        Self {
            base,
            upgrade_override: Some((upgrade, activation_height)),
        }
    }

    /// Returns the underlying immutable [`ChainType`].
    pub const fn base(&self) -> ChainType {
        self.base
    }

    /// Returns the overridden upgrade and activation height, if any.
    pub const fn upgrade_override(&self) -> Option<(NetworkUpgrade, BlockHeight)> {
        self.upgrade_override
    }
}

impl From<ChainType> for RuntimeChainType {
    fn from(base: ChainType) -> Self {
        Self::from_base(base)
    }
}

/// Returns the consensus upgrade immediately preceding `nu` in activation order.
pub fn preceding_upgrade(nu: NetworkUpgrade) -> Option<NetworkUpgrade> {
    match nu {
        NetworkUpgrade::Overwinter => None,
        NetworkUpgrade::Sapling => Some(NetworkUpgrade::Overwinter),
        NetworkUpgrade::Blossom => Some(NetworkUpgrade::Sapling),
        NetworkUpgrade::Heartwood => Some(NetworkUpgrade::Blossom),
        NetworkUpgrade::Canopy => Some(NetworkUpgrade::Heartwood),
        NetworkUpgrade::Nu5 => Some(NetworkUpgrade::Canopy),
        NetworkUpgrade::Nu6 => Some(NetworkUpgrade::Nu5),
        NetworkUpgrade::Nu6_1 => Some(NetworkUpgrade::Nu6),
        NetworkUpgrade::Nu6_2 => Some(NetworkUpgrade::Nu6_1),
        NetworkUpgrade::Nu6_3 => Some(NetworkUpgrade::Nu6_2),
        NetworkUpgrade::Nu7 => Some(NetworkUpgrade::Nu6_3),
        NetworkUpgrade::Nu8 => Some(NetworkUpgrade::Nu7),
    }
}

/// Returns whether consensus branch `earlier` strictly precedes `later`.
pub fn branch_precedes(earlier: BranchId, later: BranchId) -> bool {
    if earlier == later {
        return false;
    }
    let Some(later_nu) = later.network_upgrade() else {
        return false;
    };
    let Some(earlier_nu) = earlier.network_upgrade() else {
        return true; // Sprout precedes every upgrade.
    };
    let mut cursor = preceding_upgrade(later_nu);
    while let Some(nu) = cursor {
        if nu == earlier_nu {
            return true;
        }
        cursor = preceding_upgrade(nu);
    }
    false
}

/// Highest statically-known activation height on `chain` strictly preceding
/// `upgrade` (excluding `u32::MAX` inactive sentinels).
pub fn highest_known_activation_before(chain: &ChainType, upgrade: NetworkUpgrade) -> Option<u32> {
    let mut best = None;
    let mut cursor = preceding_upgrade(upgrade);
    while let Some(nu) = cursor {
        if let Some(height) = chain.activation_height(nu).map(u32::from)
            && height != u32::MAX
        {
            best = Some(best.map_or(height, |prev: u32| prev.max(height)));
        }
        cursor = preceding_upgrade(nu);
    }
    best
}

impl std::fmt::Display for ChainType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let chain = match self {
            ChainType::Mainnet => "mainnet",
            ChainType::Testnet => "testnet",
            ChainType::Regtest(_) => "regtest",
        };
        write!(f, "{chain}")
    }
}

impl TryFrom<&str> for ChainType {
    type Error = InvalidChainType;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        match value {
            "mainnet" | "main" => Ok(ChainType::Mainnet),
            "testnet" | "test" => Ok(ChainType::Testnet),
            "regtest" => Ok(ChainType::Regtest(ActivationHeights::default())),
            _ => Err(InvalidChainType(value.to_string())),
        }
    }
}

pub(crate) mod consealed {
    use zcash_protocol::consensus::{
        BlockHeight, MAIN_NETWORK, NetworkType, NetworkUpgrade, Parameters, TEST_NETWORK,
    };

    use super::{ChainType, RuntimeChainType};

    impl Parameters for ChainType {
        fn network_type(&self) -> NetworkType {
            match self {
                ChainType::Mainnet => NetworkType::Main,
                ChainType::Testnet => NetworkType::Test,
                ChainType::Regtest(_) => NetworkType::Regtest,
            }
        }

        fn activation_height(&self, nu: NetworkUpgrade) -> Option<BlockHeight> {
            match self {
                ChainType::Mainnet => MAIN_NETWORK.activation_height(nu),
                ChainType::Testnet => TEST_NETWORK.activation_height(nu),
                ChainType::Regtest(activation_heights) => match nu {
                    NetworkUpgrade::Overwinter => {
                        activation_heights.overwinter().map(BlockHeight::from_u32)
                    }
                    NetworkUpgrade::Sapling => {
                        activation_heights.sapling().map(BlockHeight::from_u32)
                    }
                    NetworkUpgrade::Blossom => {
                        activation_heights.blossom().map(BlockHeight::from_u32)
                    }
                    NetworkUpgrade::Heartwood => {
                        activation_heights.heartwood().map(BlockHeight::from_u32)
                    }
                    NetworkUpgrade::Canopy => {
                        activation_heights.canopy().map(BlockHeight::from_u32)
                    }
                    NetworkUpgrade::Nu5 => activation_heights.nu5().map(BlockHeight::from_u32),
                    NetworkUpgrade::Nu6 => activation_heights.nu6().map(BlockHeight::from_u32),
                    NetworkUpgrade::Nu6_1 => activation_heights.nu6_1().map(BlockHeight::from_u32),
                    NetworkUpgrade::Nu6_2 => activation_heights.nu6_2().map(BlockHeight::from_u32),
                    NetworkUpgrade::Nu6_3 => activation_heights.nu6_3().map(BlockHeight::from_u32),
                    NetworkUpgrade::Nu7 => activation_heights.nu7().map(BlockHeight::from_u32),
                    NetworkUpgrade::Nu8 => None,
                },
            }
        }
    }

    impl Parameters for RuntimeChainType {
        fn network_type(&self) -> NetworkType {
            self.base.network_type()
        }

        fn activation_height(&self, nu: NetworkUpgrade) -> Option<BlockHeight> {
            if let Some((overridden, height)) = self.upgrade_override
                && overridden == nu
            {
                return Some(height);
            }
            self.base.activation_height(nu)
        }
    }
}

/// Invalid chain type.
#[derive(thiserror::Error, Debug)]
#[error("Invalid chain type '{0}'. Expected one of: 'mainnet', 'testnet' or 'regtest'.")]
pub struct InvalidChainType(String);

#[cfg(test)]
mod tests {
    use super::{
        ChainType, RPC_UPGRADE_ALLOWLIST, RuntimeChainType, branch_precedes,
        highest_known_activation_before, preceding_upgrade,
    };
    use zcash_protocol::consensus::{BlockHeight, BranchId, NetworkType, NetworkUpgrade, Parameters};
    use zingo_common_components::protocol::ActivationHeights;

    #[test]
    fn runtime_chain_type_overrides_only_target_upgrade() {
        assert_eq!(RPC_UPGRADE_ALLOWLIST, &[NetworkUpgrade::Nu8]);
        assert_eq!(
            ChainType::Mainnet.activation_height(NetworkUpgrade::Nu8),
            None
        );
        assert_eq!(
            ChainType::Testnet.activation_height(NetworkUpgrade::Nu8),
            Some(BlockHeight::from_u32(4_726_000))
        );

        let regtest = ChainType::Regtest(ActivationHeights::builder().set_nu7(None).build());
        assert_eq!(regtest.activation_height(NetworkUpgrade::Nu7), None);
        assert_eq!(regtest.activation_height(NetworkUpgrade::Nu8), None);

        let override_height = BlockHeight::from_u32(12_345);
        let runtime =
            RuntimeChainType::with_upgrade_activation(regtest, NetworkUpgrade::Nu8, override_height);
        assert_eq!(runtime.network_type(), NetworkType::Regtest);
        assert_eq!(runtime.base(), regtest);
        assert_eq!(
            runtime.upgrade_override(),
            Some((NetworkUpgrade::Nu8, override_height))
        );
        assert_eq!(
            runtime.activation_height(NetworkUpgrade::Nu8),
            Some(override_height)
        );
        assert_eq!(
            runtime.activation_height(NetworkUpgrade::Nu6_3),
            regtest.activation_height(NetworkUpgrade::Nu6_3)
        );
        // Base ChainType remains completely immutable.
        assert_eq!(regtest.activation_height(NetworkUpgrade::Nu8), None);
    }

    #[test]
    fn branch_ordering_and_floor_helpers() {
        assert_eq!(preceding_upgrade(NetworkUpgrade::Overwinter), None);
        assert_eq!(
            preceding_upgrade(NetworkUpgrade::Nu7),
            Some(NetworkUpgrade::Nu6_3)
        );
        assert_eq!(
            preceding_upgrade(NetworkUpgrade::Nu8),
            Some(NetworkUpgrade::Nu7)
        );
        assert!(branch_precedes(BranchId::Sprout, BranchId::Overwinter));
        assert!(branch_precedes(BranchId::Nu6_3, BranchId::Nu7));
        assert!(branch_precedes(BranchId::Nu7, BranchId::Nu8));
        assert!(!branch_precedes(BranchId::Nu8, BranchId::Nu7));
        assert!(!branch_precedes(BranchId::Nu8, BranchId::Nu8));
        assert!(!branch_precedes(BranchId::Overwinter, BranchId::Sprout));

        let nu7_main = ChainType::Mainnet
            .activation_height(NetworkUpgrade::Nu7)
            .map(u32::from);
        assert_eq!(
            highest_known_activation_before(&ChainType::Mainnet, NetworkUpgrade::Nu8),
            nu7_main
        );
    }

    #[test]
    fn test_chaintypes_from_strings() {
        assert_eq!(
            ChainType::try_from("mainnet").expect("'mainnet' names the main network"),
            ChainType::Mainnet
        );
        assert_eq!(
            ChainType::try_from("testnet").expect("'testnet' names the test network"),
            ChainType::Testnet
        );
        // the following 2 variants match the string from get_lightd_info, from the LightdInfo struct
        // as referenced in librustzcash/zcash_client_backend/src/proto/service.rs 17a4830c70
        // and provided by an indexer (previously called lightwallet)
        assert_eq!(
            ChainType::try_from("main").expect("'main' names the main network"),
            ChainType::Mainnet
        );
        assert_eq!(
            ChainType::try_from("test").expect("'test' names the test network"),
            ChainType::Testnet
        );
        assert_eq!(
            ChainType::try_from("regtest").expect("'regtest' names the regtest network"),
            ChainType::Regtest(ActivationHeights::default())
        );
        assert!(ChainType::try_from("invalid").is_err());
        let err = ChainType::try_from("badvalue").expect_err("'badvalue' names no network");
        assert_eq!(err.0, "badvalue");
        assert!(ChainType::try_from("").is_err());
        assert!(ChainType::try_from("Mainnet").is_err());
        assert!(ChainType::try_from("MAINNET").is_err());
        assert!(ChainType::try_from("Testnet").is_err());
        assert!(ChainType::try_from("Regtest").is_err());
        assert!(ChainType::try_from("mainnet ").is_err()); // trailing space
        assert!(ChainType::try_from(" mainnet").is_err()); // leading space
        assert!(ChainType::try_from("regtест").is_err()); // lookalike chars
    }
}

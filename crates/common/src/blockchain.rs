use std::ops::Range;

use zcash_protocol::consensus::{self, BlockHeight, NetworkUpgrade};
use zcash_protocol::local_consensus::LocalNetwork;

mod tree_state;

pub use tree_state::{InvalidTreeState, Tree, TreeStateReply};

/// The network types a lightclient can connect to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChainType {
    /// Mainnet
    Mainnet,
    /// Testnet
    Testnet,
    /// Regtest
    Regtest(LocalNetwork),
}

impl ChainType {
    /// Regtest on [`Self::DEFAULT_REGTEST_NETWORK`].
    pub const DEFAULT_REGTEST: ChainType = ChainType::Regtest(Self::DEFAULT_REGTEST_NETWORK);

    /// Every network upgrade through NU6.3 active from block 1 and no later one.
    pub const DEFAULT_REGTEST_NETWORK: LocalNetwork =
        match LocalNetwork::new(&[(NetworkUpgrade::Nu6_3, BlockHeight::from_u32(1))]) {
            Ok(network) => network,
            Err(_) => panic!("one activation step is in order"),
        };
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
            "regtest" => Ok(ChainType::DEFAULT_REGTEST),
            _ => Err(InvalidChainType(value.to_string())),
        }
    }
}

pub(crate) mod consealed {
    use zcash_protocol::consensus::{
        BlockHeight, MAIN_NETWORK, NetworkType, NetworkUpgrade, Parameters, TEST_NETWORK,
    };

    use super::ChainType;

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
                ChainType::Regtest(local_network) => local_network.activation_height(nu),
            }
        }
    }
}

#[cfg(any(test, feature = "test-features"))]
#[must_use]
pub const fn local_network(
    steps: &[(zcash_protocol::consensus::NetworkUpgrade, u32)],
) -> zcash_protocol::local_consensus::LocalNetwork {
    use zcash_protocol::consensus::BlockHeight;
    use zcash_protocol::local_consensus::{ActivationOrderError, LocalNetwork};

    const fn in_order(network: Result<LocalNetwork, ActivationOrderError>) -> LocalNetwork {
        match network {
            Ok(network) => network,
            Err(_) => panic!("the steps activate the upgrades in order"),
        }
    }

    let mut network = in_order(LocalNetwork::new(&[]));
    let mut i = 0;
    while i < steps.len() {
        let (upgrade, height) = steps[i];
        network = in_order(network.activating_through(upgrade, BlockHeight::from_u32(height)));
        i += 1;
    }
    network
}

/// Invalid chain type.
#[derive(thiserror::Error, Debug)]
#[error("Invalid chain type '{0}'. Expected one of: 'mainnet', 'testnet' or 'regtest'.")]
pub struct InvalidChainType(String);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PqScanRule {
    first_required: Option<BlockHeight>,
}

impl PqScanRule {
    #[must_use]
    pub fn of(consensus_parameters: &impl consensus::Parameters, birthday: BlockHeight) -> Self {
        Self {
            first_required: consensus_parameters
                .activation_height(NetworkUpgrade::Nu8)
                .map(|activation| activation.max(birthday)),
        }
    }

    #[must_use]
    pub fn required_in(&self, heights: Range<BlockHeight>) -> Option<Range<BlockHeight>> {
        let start = heights.start.max(self.first_required?);

        (start < heights.end).then_some(start..heights.end)
    }
}

#[cfg(test)]
mod tests {
    use zcash_protocol::consensus::{BlockHeight, NetworkUpgrade};

    use super::{ChainType, PqScanRule, local_network};

    const NU8_ACTIVATION: u32 = 100;
    const BLOCKS_READ: u32 = 10;
    const BIRTHDAY_BELOW_NU8: u32 = 1;
    const BIRTHDAY_ABOVE_NU8: u32 = NU8_ACTIVATION + BLOCKS_READ;

    fn rule_with_nu8() -> PqScanRule {
        PqScanRule {
            first_required: Some(BlockHeight::from_u32(NU8_ACTIVATION)),
        }
    }

    fn heights(start: u32, end: u32) -> std::ops::Range<BlockHeight> {
        BlockHeight::from_u32(start)..BlockHeight::from_u32(end)
    }

    #[test]
    fn a_chain_without_nu8_requires_no_post_quantum_scan() {
        let rule = PqScanRule::of(
            &ChainType::DEFAULT_REGTEST_NETWORK,
            BlockHeight::from_u32(BIRTHDAY_BELOW_NU8),
        );

        assert_eq!(rule.required_in(heights(1, NU8_ACTIVATION)), None);
    }

    #[test]
    fn the_rule_reads_the_nu8_activation_height_of_the_chain() {
        let network = local_network(&[(NetworkUpgrade::Nu8, NU8_ACTIVATION)]);

        let rule = PqScanRule::of(&network, BlockHeight::from_u32(BIRTHDAY_BELOW_NU8));

        assert_eq!(rule, rule_with_nu8());
    }

    #[test]
    fn no_height_below_the_birthday_is_required() {
        let network = local_network(&[(NetworkUpgrade::Nu8, NU8_ACTIVATION)]);
        let rule = PqScanRule::of(&network, BlockHeight::from_u32(BIRTHDAY_ABOVE_NU8));

        assert_eq!(rule.required_in(heights(1, BIRTHDAY_ABOVE_NU8)), None);
        assert_eq!(
            rule.required_in(heights(1, BIRTHDAY_ABOVE_NU8 + BLOCKS_READ)),
            Some(heights(
                BIRTHDAY_ABOVE_NU8,
                BIRTHDAY_ABOVE_NU8 + BLOCKS_READ
            ))
        );
    }

    #[test]
    fn heights_below_nu8_require_no_post_quantum_scan() {
        assert_eq!(
            rule_with_nu8().required_in(heights(1, NU8_ACTIVATION)),
            None
        );
    }

    #[test]
    fn heights_that_span_nu8_are_required_from_its_activation() {
        assert_eq!(
            rule_with_nu8().required_in(heights(1, NU8_ACTIVATION + BLOCKS_READ)),
            Some(heights(NU8_ACTIVATION, NU8_ACTIVATION + BLOCKS_READ))
        );
    }

    #[test]
    fn every_height_from_nu8_on_is_required() {
        let above = heights(NU8_ACTIVATION + 1, NU8_ACTIVATION + BLOCKS_READ);

        assert_eq!(rule_with_nu8().required_in(above.clone()), Some(above));
    }

    #[test]
    fn an_empty_range_of_heights_requires_no_post_quantum_scan() {
        assert_eq!(
            rule_with_nu8().required_in(heights(NU8_ACTIVATION + 1, NU8_ACTIVATION + 1)),
            None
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
            ChainType::DEFAULT_REGTEST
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

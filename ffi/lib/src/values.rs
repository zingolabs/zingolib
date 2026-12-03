#![forbid(unsafe_code)]

use zingolib::config::ChainType;
use zingolib::perspective::sync_progress;

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum Chain {
    Main,
    Test,
    Regtest,
}

impl From<ChainType> for Chain {
    fn from(chain: ChainType) -> Self {
        match chain {
            ChainType::Mainnet => Self::Main,
            ChainType::Testnet => Self::Test,
            ChainType::Regtest(_) => Self::Regtest,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Record)]
pub struct BlockHeight {
    pub value: u32,
}

#[derive(Clone, Debug, PartialEq, uniffi::Record)]
pub struct SyncSessionReport {
    pub sync_start_height: BlockHeight,
    pub sync_end_height: BlockHeight,
    pub blocks_scanned: u32,
    pub sapling_outputs_scanned: u32,
    pub orchard_outputs_scanned: u32,
    pub ironwood_outputs_scanned: u32,
    pub percentage_total_outputs_scanned: f32,
    pub total_outputs_scanned: u64,
    pub total_outputs: u64,
}

impl From<sync_progress::SessionReport> for SyncSessionReport {
    fn from(report: sync_progress::SessionReport) -> Self {
        let result = report.result;
        Self {
            sync_start_height: BlockHeight {
                value: u32::from(result.sync_start_height),
            },
            sync_end_height: BlockHeight {
                value: u32::from(result.sync_end_height),
            },
            blocks_scanned: result.blocks_scanned,
            sapling_outputs_scanned: result.sapling_outputs_scanned,
            orchard_outputs_scanned: result.orchard_outputs_scanned,
            ironwood_outputs_scanned: result.ironwood_outputs_scanned,
            percentage_total_outputs_scanned: report.percentage_total_outputs_scanned,
            total_outputs_scanned: result.total_outputs_scanned,
            total_outputs: result.total_outputs,
        }
    }
}

#[derive(Clone, Debug, PartialEq, uniffi::Enum)]
pub enum SyncPoll {
    NotLaunched,
    Running,
    Complete { report: SyncSessionReport },
}

#[derive(Clone, Debug, PartialEq, uniffi::Record)]
pub struct SyncCaughtUp {
    pub caught_up: bool,
    pub percent: Option<f32>,
}

impl From<Option<sync_progress::SyncProgress>> for SyncCaughtUp {
    fn from(published: Option<sync_progress::SyncProgress>) -> Self {
        published.map_or(
            Self {
                caught_up: false,
                percent: None,
            },
            |progress| Self {
                caught_up: progress.status.is_complete(),
                percent: Some(progress.percentage_total_outputs_scanned),
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use std::fmt::Debug;

    use zcash_protocol::consensus;
    use zingolib::config::ChainType;
    use zingolib::perspective::sync_progress;
    use zingolib::{SyncResult, SyncStatus};

    use super::{BlockHeight, Chain, SyncCaughtUp, SyncPoll, SyncSessionReport};
    use crate::UniFfiTag;

    const START_HEIGHT: u32 = 1_000;
    const END_HEIGHT: u32 = 1_009;
    const BLOCKS: u32 = END_HEIGHT - START_HEIGHT + 1;
    const SAPLING_OUTPUTS: u32 = 1;
    const ORCHARD_OUTPUTS: u32 = 2;
    const IRONWOOD_OUTPUTS: u32 = 3;
    const OUTPUTS_SCANNED: u64 = 15;
    const OUTPUTS: u64 = 60;
    const PERCENT_SCANNED: f32 = 25.0;
    const NEVER_STARTED: u32 = 0;
    const NO_PROGRESS: f32 = 0.0;

    fn session_report() -> SyncSessionReport {
        SyncSessionReport {
            sync_start_height: BlockHeight {
                value: START_HEIGHT,
            },
            sync_end_height: BlockHeight { value: END_HEIGHT },
            blocks_scanned: BLOCKS,
            sapling_outputs_scanned: SAPLING_OUTPUTS,
            orchard_outputs_scanned: ORCHARD_OUTPUTS,
            ironwood_outputs_scanned: IRONWOOD_OUTPUTS,
            percentage_total_outputs_scanned: PERCENT_SCANNED,
            total_outputs_scanned: OUTPUTS_SCANNED,
            total_outputs: OUTPUTS,
        }
    }

    fn status(sync_start_height: u32) -> SyncStatus {
        SyncStatus {
            scan_ranges: Vec::new(),
            sync_start_height: consensus::BlockHeight::from_u32(sync_start_height),
            session_blocks_scanned: BLOCKS,
            total_blocks_scanned: BLOCKS,
            total_blocks: BLOCKS,
            session_sapling_outputs_scanned: 0,
            total_sapling_outputs_scanned: 0,
            session_orchard_outputs_scanned: 0,
            total_orchard_outputs_scanned: 0,
            session_ironwood_outputs_scanned: 0,
            total_ironwood_outputs_scanned: 0,
            total_outputs_scanned: OUTPUTS_SCANNED,
            total_outputs: OUTPUTS,
        }
    }

    fn crosses_the_wire<T>(value: T)
    where
        T: uniffi::Lower<UniFfiTag> + uniffi::Lift<UniFfiTag> + Clone + Debug + PartialEq,
    {
        let buffer = <T as uniffi::Lower<UniFfiTag>>::lower_into_rust_buffer(value.clone());
        let lifted = <T as uniffi::Lift<UniFfiTag>>::try_lift_from_rust_buffer(buffer)
            .expect("a value this crate lowered lifts again");
        assert_eq!(lifted, value);
    }

    #[test]
    fn each_chain_type_maps_to_its_chain() {
        assert_eq!(Chain::from(ChainType::Mainnet), Chain::Main);
        assert_eq!(Chain::from(ChainType::Testnet), Chain::Test);
    }

    #[test]
    fn a_session_report_keeps_every_field_of_the_sync_result() {
        let result = SyncResult {
            sync_start_height: consensus::BlockHeight::from_u32(START_HEIGHT),
            sync_end_height: consensus::BlockHeight::from_u32(END_HEIGHT),
            blocks_scanned: BLOCKS,
            sapling_outputs_scanned: SAPLING_OUTPUTS,
            orchard_outputs_scanned: ORCHARD_OUTPUTS,
            ironwood_outputs_scanned: IRONWOOD_OUTPUTS,
            total_outputs_scanned: OUTPUTS_SCANNED,
            total_outputs: OUTPUTS,
            nullifier_retrieval_pending: false,
        };
        assert_eq!(
            SyncSessionReport::from(sync_progress::SessionReport::from(result)),
            session_report()
        );
    }

    #[test]
    fn no_published_status_is_not_caught_up_and_has_no_percent() {
        assert_eq!(
            SyncCaughtUp::from(None),
            SyncCaughtUp {
                caught_up: false,
                percent: None,
            }
        );
    }

    #[test]
    fn a_status_with_every_range_scanned_is_caught_up() {
        let progress = sync_progress::SyncProgress::from(status(START_HEIGHT));
        assert_eq!(
            SyncCaughtUp::from(Some(progress)),
            SyncCaughtUp {
                caught_up: true,
                percent: Some(PERCENT_SCANNED),
            }
        );
    }

    #[test]
    fn a_status_of_a_session_that_never_started_is_not_caught_up() {
        let progress = sync_progress::SyncProgress::from(status(NEVER_STARTED));
        assert_eq!(
            SyncCaughtUp::from(Some(progress)),
            SyncCaughtUp {
                caught_up: false,
                percent: Some(NO_PROGRESS),
            }
        );
    }

    #[test]
    fn every_value_crosses_the_wire_unchanged() {
        crosses_the_wire(Chain::Main);
        crosses_the_wire(Chain::Test);
        crosses_the_wire(Chain::Regtest);
        crosses_the_wire(SyncPoll::NotLaunched);
        crosses_the_wire(SyncPoll::Running);
        crosses_the_wire(SyncPoll::Complete {
            report: session_report(),
        });
        crosses_the_wire(SyncCaughtUp {
            caught_up: false,
            percent: None,
        });
        crosses_the_wire(SyncCaughtUp {
            caught_up: true,
            percent: Some(PERCENT_SCANNED),
        });
    }
}

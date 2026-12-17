use zcash_pool_migration::engine;

#[deny(clippy::disallowed_methods, clippy::disallowed_types)]
pub(crate) mod driver;
pub(crate) mod immediate;
#[deny(clippy::disallowed_methods, clippy::disallowed_types)]
mod snapshot;
#[deny(clippy::disallowed_methods, clippy::disallowed_types)]
pub(crate) mod store;
#[deny(clippy::disallowed_methods, clippy::disallowed_types)]
pub(crate) mod transmission;

pub use driver::{EngineError, Outlook, plan_hash};
pub use immediate::{ImmediateMigrationPlan, ImmediateMigrationTx};
pub use transmission::{
    PartTransmissionError, TransmissionClient, TransmissionReceipt, TransmissionRoute,
};
pub use zcash_pool_migration::engine::MigrationPlan;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Migration {
    pub account: zip32::AccountId,
    pub state: engine::MigrationState,
}

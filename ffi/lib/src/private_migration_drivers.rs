#![cfg(feature = "unstable")]
#![forbid(unsafe_code)]

use std::panic::UnwindSafe;
use std::sync::Arc;

use json::object;
use zip32::AccountId;

use zingolib::lightclient::LightClient;
use zingolib::lightclient::error::LightClientError;
use zingolib::lightclient::migrate;
use zingolib::wallet::migration;

use super::FailureKind;
use super::ZingolibError;

type Rendered = Result<json::JsonValue, LightClientError>;

fn pretty(rendered: Rendered) -> Result<String, ZingolibError> {
    rendered
        .map_err(super::ffi_error)
        .map(|json| json.pretty(2))
}

/// - Takes the lightclient write lock for the whole call.
fn write_json<F>(f: F) -> Result<String, ZingolibError>
where
    F: AsyncFnOnce(&mut LightClient) -> Rendered + UnwindSafe,
{
    super::with_initialized_lightclient(|lightclient| pretty(super::RT.block_on(f(lightclient))))
}

fn hash32_to_hex(hash: &[u8; 32]) -> String {
    hash.iter().map(|b| format!("{:02x}", b)).collect()
}

fn hex_to_hash32(hex_str: &str) -> Option<[u8; 32]> {
    hex::decode(hex_str).ok()?.try_into().ok()
}

fn outcome_json(outcome: &migrate::AdvanceOutcome) -> json::JsonValue {
    match outcome {
        migrate::AdvanceOutcome::Paused(migration::Outlook::Waiting { next }) => object! {
            "kind" => "waiting",
            "next_height" => next.map(u32::from),
        },
        migrate::AdvanceOutcome::Paused(migration::Outlook::SyncRequired) => {
            object! { "kind" => "sync_required" }
        }
        migrate::AdvanceOutcome::Paused(migration::Outlook::ReplanRequired) => {
            object! { "kind" => "replan_required" }
        }
        migrate::AdvanceOutcome::Paused(migration::Outlook::Complete { residual }) => object! {
            "kind" => "complete",
            "residual" => *residual,
        },
        migrate::AdvanceOutcome::Refused { txid, error } => object! {
            "kind" => "refused",
            "txid" => txid.to_string(),
            "error" => error.to_string(),
        },
    }
}

#[derive(uniffi::Object)]
pub struct PrivateMigrationDriver;

#[uniffi::export]
impl PrivateMigrationDriver {
    #[uniffi::constructor]
    pub fn new() -> Arc<Self> {
        Arc::new(Self)
    }

    /// - Takes the lightclient read lock for the whole plan.
    pub fn plan(&self) -> Result<String, ZingolibError> {
        super::with_initialized_lightclient_read(|lightclient| {
            pretty(super::RT.block_on(async {
                let plan = lightclient.plan_ironwood_migration(AccountId::ZERO).await?;
                Ok(object! {
                    "preparation_layers" => plan.preparation_layer_count(),
                    "preparation_transactions" => plan.preparation_tx_count(),
                    "transfers" => plan
                        .crossing_values()
                        .iter()
                        .map(|value| value.into_u64())
                        .collect::<Vec<_>>(),
                    "value_migrated" => plan.value_migrated().into_u64(),
                    "residual" => plan.residual().into_u64(),
                    "plan_hash" => hash32_to_hex(&migration::plan_hash(&plan)),
                })
            }))
        })
    }

    /// - Takes the lightclient write lock and marks the wallet for saving.
    pub fn start(&self, plan_hash_hex: String) -> Result<String, ZingolibError> {
        let hash = hex_to_hash32(&plan_hash_hex)
            .ok_or_else(|| FailureKind::InvalidInput.with("invalid plan hash"))?;
        write_json(async |lightclient| {
            lightclient
                .start_ironwood_migration(AccountId::ZERO, hash)
                .await?;
            Ok(object! { "started" => true })
        })
    }

    /// - Takes the lightclient write lock for the whole call.
    /// - Proves and broadcasts every migration transaction that is due.
    pub fn advance(&self) -> Result<String, ZingolibError> {
        write_json(async |lightclient| {
            let report = lightclient.advance_ironwood_migration().await?;
            Ok(object! {
                "sent" => report.sent.iter().map(ToString::to_string).collect::<Vec<_>>(),
                "outcome" => outcome_json(&report.outcome),
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_hash_round_trips_through_hex_and_back() {
        let hash: [u8; 32] = core::array::from_fn(|i| i as u8);
        let hex = hash32_to_hex(&hash);
        assert_eq!(hex.len(), 64);
        assert_eq!(hex_to_hash32(&hex), Some(hash));
    }

    #[test]
    fn uppercase_hex_decodes_to_the_same_hash() {
        let hash = [0xabu8; 32];
        let hex = hash32_to_hex(&hash).to_uppercase();
        assert_eq!(hex_to_hash32(&hex), Some(hash));
    }

    #[test]
    fn anything_but_64_hex_digits_is_rejected() {
        let valid = hash32_to_hex(&[0u8; 32]);
        let rejected = [
            String::new(),
            valid[..62].to_string(),
            valid[..63].to_string(),
            format!("{valid}00"),
            format!("zz{}", &valid[2..]),
            format!("+a{}", &valid[2..]),
            format!("é{}", &valid[2..]),
        ];
        for input in rejected {
            assert_eq!(
                hex_to_hash32(&input),
                None,
                "{input:?} must be rejected, not coerced into a consent hash"
            );
        }
    }

    #[test]
    fn plan_fails_typed_without_a_client() {
        let error = PrivateMigrationDriver::new()
            .plan()
            .expect_err("no test initializes the global lightclient, so plan cannot succeed");
        assert!(
            matches!(error, ZingolibError::LightclientNotInitialized),
            "plan must fail with the typed uninitialized variant: {error}"
        );
    }

    #[test]
    fn a_bad_plan_hash_is_refused_before_the_lock_is_taken() {
        let error = PrivateMigrationDriver::new()
            .start("zz".to_string())
            .expect_err("two non-hex characters are not a consent hash");
        assert!(
            crate::failed_as(&error, FailureKind::InvalidInput),
            "{error}"
        );
    }
}

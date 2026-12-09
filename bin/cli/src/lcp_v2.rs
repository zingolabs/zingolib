//! Startup sync through the light client protocol v2 client

use std::time::Duration;

use crate::commands::render_error_chain as chain;

use zingolib::lightclient::LightClient;
use zingolib::lightclient::sync_lcp_v2::{SyncOptions, SyncReport, TipMode};

/// `GetBlock` delay bound, ms (unset = no delay)
const RETRIEVAL_MAX_DELAY_MS_VAR: &str = "ZINGO_LCP_V2_RETRIEVAL_MAX_DELAY_MS";

/// `1`: `GetBlock` retrievals over an in-process Nym client (build feature `lcp-v2-nym`, https indexer)
const MIXNET_VAR: &str = "ZINGO_LCP_V2_MIXNET";

/// Comma-separated indexer Nym addresses: whole sync over Nym call framing, no exit (build feature
/// `lcp-v2-nym`); first = the session's index, all = the `GetBlock` pool
const NYM_VAR: &str = "ZINGO_LCP_V2_NYM";

fn mixnet_requested() -> bool {
    std::env::var_os(MIXNET_VAR).is_some_and(|value| value == "1")
}

#[cfg(feature = "lcp-v2-nym")]
async fn sync_over_mixnet(
    lightclient: &LightClient,
    options: SyncOptions,
) -> Result<SyncReport, String> {
    use zingolib::lightclient::sync_lcp_v2::GrpcTransport;
    use zingolib::netutils::nym::{NymClient, NymConfig};

    let server = lightclient
        .indexer_uri()
        .ok_or("no indexer is bound to the session")?;
    let nym = NymClient::start(NymConfig::default());
    // one GetBlock = one Channel = one connector call = next exit: no exit or indexer can link two
    // retrievals (decoys included) or learn the wallet's IP
    let transport = GrpcTransport::with_connector(vec![server], nym.exit_connector())
        .map_err(|error| chain(&error));
    let outcome = match transport {
        Ok(transport) => lightclient
            .sync_lcp_v2_via(options, transport)
            .await
            .map_err(|error| chain(&error)),
        Err(error) => Err(error),
    };
    nym.disconnect().await;
    outcome
}

#[cfg(not(feature = "lcp-v2-nym"))]
async fn sync_over_mixnet(
    _lightclient: &LightClient,
    _options: SyncOptions,
) -> Result<SyncReport, String> {
    Err(format!(
        "{MIXNET_VAR}=1 needs a build with the `lcp-v2-nym` feature"
    ))
}

#[cfg(feature = "lcp-v2-nym")]
async fn sync_over_nym(
    lightclient: &LightClient,
    options: SyncOptions,
    addresses: &str,
) -> Result<SyncReport, String> {
    use zingolib::lightclient::sync_lcp_v2::IndexerServer;
    use zingolib::netutils::nym::{NymClient, NymConfig, Recipient};

    let mut servers = addresses
        .split(',')
        .map(|address| address.trim().parse::<Recipient>())
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| format!("{NYM_VAR}: {error}"))?
        .into_iter();
    let index = servers.next().ok_or(format!("{NYM_VAR}: no address"))?;
    let started = std::time::Instant::now();
    let nym = NymClient::start(NymConfig::default());
    nym.ready()
        .await
        .map_err(|error| format!("nym: {}", chain(&error)))?;
    eprintln!("lcp v2 nym client up in {:?}", started.elapsed());
    let server = IndexerServer::new(nym.clone(), index, servers.collect());
    let outcome = lightclient
        .sync_lcp_v2_over_nym(options, server)
        .await
        .map_err(|error| chain(&error));
    nym.disconnect().await;
    outcome
}

#[cfg(not(feature = "lcp-v2-nym"))]
async fn sync_over_nym(
    _lightclient: &LightClient,
    _options: SyncOptions,
    _addresses: &str,
) -> Result<SyncReport, String> {
    Err(format!(
        "{NYM_VAR} needs a build with the `lcp-v2-nym` feature"
    ))
}

/// Catch-up options (startup sync runs to completion before the prompt), env overrides applied
fn options() -> Result<SyncOptions, String> {
    let mut options = SyncOptions {
        tip: TipMode::UntilTip,
        ..SyncOptions::default()
    };
    if let Some(ms) = std::env::var_os(RETRIEVAL_MAX_DELAY_MS_VAR) {
        let ms = ms.to_str().and_then(|ms| ms.parse::<u64>().ok());
        let ms = ms.ok_or_else(|| format!("{RETRIEVAL_MAX_DELAY_MS_VAR}: not a u64 of ms"))?;
        options.retrieval_max_delay = Duration::from_millis(ms);
    }
    Ok(options)
}

/// - runs [`LightClient::sync_lcp_v2_with`] to completion with [`options`] (store loaded, resumed, saved)
/// - [`MIXNET_VAR`]`=1`: [`LightClient::sync_lcp_v2_via`] with retrievals over the mixnet instead
/// - [`NYM_VAR`] set: [`LightClient::sync_lcp_v2_over_nym`], the whole sync to those Nym addresses
/// - prints the report or the error, then the stored balance, to stderr
pub(crate) async fn sync(lightclient: &LightClient) {
    let options = match options() {
        Ok(options) => options,
        Err(error) => return eprintln!("lcp v2 sync error: {error}"),
    };
    let nym = std::env::var(NYM_VAR)
        .ok()
        .filter(|addresses| !addresses.is_empty());
    let outcome = if let Some(addresses) = nym {
        sync_over_nym(lightclient, options, &addresses).await
    } else if mixnet_requested() {
        sync_over_mixnet(lightclient, options).await
    } else {
        lightclient
            .sync_lcp_v2_with(options)
            .await
            .map_err(|error| chain(&error))
    };
    match outcome {
        Ok(report) => {
            let [sapling, orchard, ironwood] = report.unspent_values();
            let spent = report
                .notes
                .iter()
                .filter(|note| note.spent_at.is_some())
                .count();
            let memos = report
                .notes
                .iter()
                .filter(|note| note.memo.is_some())
                .count();
            let transparent_unspent = report
                .transparent_coins
                .iter()
                .filter(|coin| coin.spent_at.is_none())
                .map(|coin| coin.value)
                .sum::<u64>();
            eprintln!(
                "lcp v2 sync: deep blocks {:?}, tip {} ({} streamed, {} rollbacks), outputs sapling {} \
                 orchard {} ironwood {}, notes {} ({} spent, {} memos), unspent zat sapling {} orchard {} \
                 ironwood {} transparent {}, anchor {:?}, witnesses verified {}, transparent hits {:?} \
                 ({} filters matched, {} absent), coins {} spends {}, retrieved {} blocks in {} batches, \
                 mempool {:?}, phases {:?}",
                report.scan_range,
                report.tip,
                report.tip_blocks,
                report.rollbacks,
                report.sapling_outputs,
                report.orchard_outputs,
                report.ironwood_outputs,
                report.notes.len(),
                spent,
                memos,
                sapling,
                orchard,
                ironwood,
                transparent_unspent,
                report.anchor,
                report.witnesses_verified,
                report.transparent_hits,
                report.filters_matched,
                report.filters_absent,
                report.transparent_coins.len(),
                report.transparent_spends.len(),
                report.blocks_retrieved,
                report.retrieval_batches,
                report.mempool,
                report.timings,
            );
        }
        Err(error) => eprintln!("lcp v2 sync error: {error}"),
    }
    match lightclient.lcp_v2_store().await {
        Ok(Some(store)) => {
            let balance = store.balance();
            eprintln!(
                "lcp v2 stored balance at tip {:?}: sapling {} orchard {} ironwood {} transparent {} zat \
                 (resume at {:?}, {})",
                store.latest().tip,
                balance.sapling,
                balance.orchard,
                balance.ironwood,
                balance.transparent,
                store.resume_height(),
                lightclient.lcp_v2_store_path().display(),
            );
        }
        Ok(None) => eprintln!("lcp v2 store: none saved yet"),
        Err(error) => eprintln!("lcp v2 store error: {error}"),
    }
}

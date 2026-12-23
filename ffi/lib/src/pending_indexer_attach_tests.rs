use std::time::{Duration, Instant};

use super::*;

const LOCK_PROBE_INTERVAL: Duration = Duration::from_millis(20);
const TIMER_SLACK: Duration = Duration::from_secs(1);

fn longest_write_lock_hold(work: impl FnOnce() + Send + 'static) -> Duration {
    let worker = std::thread::spawn(work);
    let mut held_since: Option<Instant> = None;
    let mut longest = Duration::ZERO;
    while !worker.is_finished() {
        let held = LIGHTCLIENT.try_read().is_err();
        match (held, held_since) {
            (true, None) => held_since = Some(Instant::now()),
            (false, Some(since)) => {
                longest = longest.max(since.elapsed());
                held_since = None;
            }
            (true, Some(_)) | (false, None) => {}
        }
        std::thread::sleep(LOCK_PROBE_INTERVAL);
    }
    if let Some(since) = held_since {
        longest = longest.max(since.elapsed());
    }
    worker
        .join()
        .expect("the work under measurement returns without a panic");
    longest
}

#[test]
fn attaching_the_pending_indexer_holds_the_client_lock_within_the_dial_timeout() {
    let _serial = lock_discipline_tests::serialized();
    lock_discipline_tests::init_offline_wallet();
    let port = probe_server_tests::serve(probe_server_tests::never_answer);
    let silent_indexer: http::Uri = format!("http://127.0.0.1:{port}")
        .parse()
        .expect("a loopback address with a port is a uri");
    *PENDING_INDEXER_URI
        .write()
        .expect("no serialized test panics while it holds the pending uri lock") =
        Some(silent_indexer);

    let held = longest_write_lock_hold(attach_pending_indexer);
    reset_lightclient();

    assert!(
        held > Duration::ZERO,
        "the dial probe never connected, so the attach never took the client lock"
    );
    assert!(
        held <= PENDING_INDEXER_DIAL_TIMEOUT + TIMER_SLACK,
        "the attach held the client write lock for {held:?}, past the \
         {PENDING_INDEXER_DIAL_TIMEOUT:?} bound"
    );
}

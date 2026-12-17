use std::time::Duration;

use super::{
    Call, Dial, Limits, Observations, Path, PathChange, Server, Severity, Target, UplinkStatus,
    derive,
};

const fn ms(millis: u64) -> Duration {
    Duration::from_millis(millis)
}

/// Path outranks server, server outranks speed; each status = one label and one severity
#[test]
fn status_is_the_path_verdict_first_then_the_servers() {
    let good = Path::Good { rtt: Some(ms(100)) };
    let answering = Server::Answering { think: ms(100) };
    let clearnet = Limits::CLEARNET;
    let rows = [
        (Path::Down, answering, clearnet, UplinkStatus::NoConnection),
        (Path::Lossy, answering, clearnet, UplinkStatus::Intermittent),
        (Path::Slow, answering, clearnet, UplinkStatus::Slow),
        (
            Path::Down,
            Server::Offline,
            clearnet,
            UplinkStatus::NoConnection,
        ),
        (
            Path::Lossy,
            Server::Overloaded,
            clearnet,
            UplinkStatus::Intermittent,
        ),
        (Path::Slow, Server::Offline, clearnet, UplinkStatus::Slow),
        (
            Path::Unknown,
            Server::Unknown,
            clearnet,
            UplinkStatus::Connecting,
        ),
        (good, Server::Unknown, clearnet, UplinkStatus::Connecting),
        (good, Server::Offline, clearnet, UplinkStatus::ServerOffline),
        (
            good,
            Server::Overloaded,
            clearnet,
            UplinkStatus::ServerOverloaded,
        ),
        (good, Server::Degraded, clearnet, UplinkStatus::Degraded),
        (good, answering, clearnet, UplinkStatus::Fast),
        (
            Path::Good { rtt: Some(ms(200)) },
            answering,
            clearnet,
            UplinkStatus::Connected,
        ),
        (
            Path::Good { rtt: None },
            answering,
            clearnet,
            UplinkStatus::Connected,
        ),
    ];
    for (path, server, limits, status) in rows {
        assert_eq!(
            derive(path, server, limits),
            status,
            "{path:?} + {server:?}"
        );
    }

    let shown = [
        (UplinkStatus::Connecting, "Connecting", Severity::Warn),
        (UplinkStatus::Fast, "Fast ⚡", Severity::Good),
        (UplinkStatus::Connected, "Connected", Severity::Good),
        (UplinkStatus::Degraded, "Degraded", Severity::Warn),
        (UplinkStatus::Slow, "Slow", Severity::Warn),
        (UplinkStatus::Intermittent, "Intermittent", Severity::Warn),
        (
            UplinkStatus::ServerOverloaded,
            "Server Overloaded",
            Severity::Bad,
        ),
        (UplinkStatus::ServerOffline, "Server Offline", Severity::Bad),
        (UplinkStatus::NoConnection, "No Connection", Severity::Bad),
    ];
    for (status, label, severity) in shown {
        assert_eq!(
            (status.to_string(), status.severity()),
            (label.to_string(), severity)
        );
    }
}

#[derive(Debug, Clone, Copy)]
enum Sample {
    Os(PathChange),
    Rtt(Duration),
    Dial(Target, Dial),
    Call(Call),
}

fn statuses(samples: &[Sample]) -> Vec<UplinkStatus> {
    let mut observations = Observations::new(Limits::CLEARNET);
    samples
        .iter()
        .map(|sample| {
            match *sample {
                Sample::Os(change) => observations.path_changed(change),
                Sample::Rtt(rtt) => observations.rtt(rtt),
                Sample::Dial(to, outcome) => observations.dial(to, outcome),
                Sample::Call(call) => observations.call(call),
            }
            observations.status()
        })
        .collect()
}

/// Four clearnet sessions, the status after every sample:
/// - phone on a failing cellular link: slow, then gone; the server never blamed; traffic outranks the OS report
/// - server trouble on a healthy link: overloaded, recovered, failing, offline, answering again
/// - server answering slowly from the first call
/// - reference dials failing now and then on an answering server
#[test]
fn samples_roll_into_the_status_a_user_sees() {
    let rtt = |millis| Sample::Rtt(ms(millis));
    let answered = |think| Sample::Call(Call::Answered { think: ms(think) });
    let server_dialled = Sample::Dial(Target::Server, Dial::Connected);
    let reference = |outcome| Sample::Dial(Target::Reference, outcome);

    let failing_link = [
        Sample::Os(PathChange::Available),
        server_dialled,
        rtt(60),
        answered(80),
        rtt(900),
        Sample::Call(Call::Failed),
        reference(Dial::Failed),
        Sample::Os(PathChange::Unavailable),
        server_dialled,
        answered(80),
        Sample::Os(PathChange::Available),
    ];
    assert_eq!(
        statuses(&failing_link),
        [
            UplinkStatus::Connecting,
            UplinkStatus::Connecting,
            UplinkStatus::Connecting,
            UplinkStatus::Fast,
            UplinkStatus::Slow,
            UplinkStatus::Slow,
            UplinkStatus::NoConnection,
            UplinkStatus::NoConnection,
            UplinkStatus::Connecting,
            UplinkStatus::Connected,
            UplinkStatus::Connecting,
        ],
        "failing cellular link"
    );

    let server_trouble = [
        server_dialled,
        rtt(250),
        answered(100),
        Sample::Call(Call::Overloaded),
        answered(100),
        answered(100),
        answered(100),
        Sample::Call(Call::Failed),
        reference(Dial::Connected),
        Sample::Call(Call::Failed),
        reference(Dial::Connected),
        Sample::Call(Call::Failed),
        answered(100),
    ];
    assert_eq!(
        statuses(&server_trouble),
        [
            UplinkStatus::Connecting,
            UplinkStatus::Connecting,
            UplinkStatus::Connected,
            UplinkStatus::ServerOverloaded,
            UplinkStatus::ServerOverloaded,
            UplinkStatus::ServerOverloaded,
            UplinkStatus::Connected,
            UplinkStatus::Degraded,
            UplinkStatus::Degraded,
            UplinkStatus::Degraded,
            UplinkStatus::Degraded,
            UplinkStatus::ServerOffline,
            UplinkStatus::Degraded,
        ],
        "server trouble on a healthy link"
    );

    let slow_server = [server_dialled, rtt(40), answered(2_000)];
    assert_eq!(
        statuses(&slow_server),
        [
            UplinkStatus::Connecting,
            UplinkStatus::Connecting,
            UplinkStatus::ServerOverloaded,
        ],
        "slow server"
    );

    let flaky_reference = [
        server_dialled,
        answered(100),
        reference(Dial::Failed),
        answered(100),
        reference(Dial::Connected),
        reference(Dial::Connected),
        reference(Dial::Connected),
        reference(Dial::Connected),
    ];
    assert_eq!(
        statuses(&flaky_reference),
        [
            UplinkStatus::Connecting,
            UplinkStatus::Connected,
            UplinkStatus::Intermittent,
            UplinkStatus::Intermittent,
            UplinkStatus::Intermittent,
            UplinkStatus::Intermittent,
            UplinkStatus::Intermittent,
            UplinkStatus::Connected,
        ],
        "one reference dial in four failing = lossy, one in five = not"
    );
}

/// Live: this host's own interfaces, no traffic
#[tokio::test]
async fn path_watch_reads_the_hosts_interfaces_and_rereads_on_a_host_report() {
    use netwatch::netmon::State;

    use super::watch::{PathWatch, path};

    let routable = State::fake();
    let unroutable = State {
        have_v4: false,
        have_v6: false,
        ..State::fake()
    };
    assert_eq!(
        [path(&routable), path(&unroutable)],
        [PathChange::Available, PathChange::Unavailable]
    );

    let watch = PathWatch::start().await.expect("OS monitor starts");
    let read_directly = path(&State::new().await);
    assert_eq!(watch.current(), read_directly);
    watch.os_reported_change().await.expect("monitor running");
    assert_eq!(
        watch.current(),
        read_directly,
        "unchanged interfaces = no new status"
    );
}

/// Loopback only: h2c indexer + a reference listener
/// - answering → fast; `UNAVAILABLE` → overloaded; gone with the reference up → offline after three contacts
/// - second uplink, server and reference both gone → no connection: the server never blamed
#[tokio::test]
async fn uplink_blames_the_server_only_while_the_reference_answers() {
    use std::convert::Infallible;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    use crate::lightwallet_protocol::LightdInfo;
    use http_body_util::StreamBody;
    use hyper::body::{Bytes, Frame, Incoming};
    use hyper_util::rt::{TokioExecutor, TokioIo};
    use tokio::net::TcpListener;
    use tokio::task::JoinSet;

    use super::{Uplink, UplinkConfig, UplinkError};
    use crate::Indexer as _;

    let overloaded = Arc::new(AtomicBool::new(false));
    let server = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let server_address = server.local_addr().expect("bound");
    let mut serving = JoinSet::new();
    serving.spawn({
        let overloaded = overloaded.clone();
        async move {
            let mut connections = JoinSet::new();
            loop {
                let (socket, _) = server.accept().await.expect("accept");
                let overloaded = overloaded.clone();
                let answer = hyper::service::service_fn(move |_call: http::Request<Incoming>| {
                    let (status, frames) = match overloaded.load(Ordering::SeqCst) {
                        true => ("14", vec![]),
                        false => {
                            let mut trailers = http::HeaderMap::new();
                            trailers.insert("grpc-status", http::HeaderValue::from_static("0"));
                            // one uncompressed empty message = `LightdInfo::default()`
                            let message = Frame::data(Bytes::from_static(&[0, 0, 0, 0, 0]));
                            ("0", vec![message, Frame::trailers(trailers)])
                        }
                    };
                    let frames = frames.into_iter().map(Ok::<_, Infallible>);
                    let mut response =
                        http::Response::new(StreamBody::new(tokio_stream::iter(frames)));
                    let headers = response.headers_mut();
                    headers.insert(
                        "content-type",
                        http::HeaderValue::from_static("application/grpc"),
                    );
                    if status != "0" {
                        headers.insert("grpc-status", http::HeaderValue::from_static(status));
                    }
                    async move { Ok::<_, Infallible>(response) }
                });
                connections.spawn(
                    hyper::server::conn::http2::Builder::new(TokioExecutor::new())
                        .serve_connection(TokioIo::new(socket), answer),
                );
            }
        }
    });
    let reference = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let reference_address = reference.local_addr().expect("bound");

    let config = UplinkConfig {
        indexer: format!("http://{server_address}").parse().expect("uri"),
        nym: None,
    };
    let uplink = Uplink::start_referring_to(config.clone(), vec![reference_address]);
    let status = uplink.status();
    let mut indexer = uplink.indexer().expect("http URI");
    assert_eq!(
        *status.borrow(),
        UplinkStatus::Connecting,
        "nothing dialled yet"
    );

    let info = indexer.get_lightd_info(Duration::from_secs(5)).await;
    assert_eq!(
        (info.expect("answered"), *status.borrow()),
        (LightdInfo::default(), UplinkStatus::Fast)
    );

    overloaded.store(true, Ordering::SeqCst);
    let refused = indexer.get_lightd_info(Duration::from_secs(5)).await;
    assert_eq!(
        (refused.map_err(|status| status.code()), *status.borrow()),
        (
            Err(tonic::Code::Unavailable),
            UplinkStatus::ServerOverloaded
        )
    );

    serving.shutdown().await;
    let mut after_each_failure = vec![];
    for _ in 0..3 {
        let failed = indexer.get_lightd_info(Duration::from_secs(5)).await;
        after_each_failure.push((failed.is_err(), *status.borrow()));
    }
    assert_eq!(
        after_each_failure,
        [
            (true, UplinkStatus::ServerOverloaded),
            (true, UplinkStatus::ServerOverloaded),
            (true, UplinkStatus::ServerOffline),
        ]
    );
    reference.accept().await.expect("reference dialled");
    assert_eq!(*status.borrow(), UplinkStatus::ServerOffline);

    assert!(matches!(
        uplink.get(config.indexer.clone()).await,
        Err(UplinkError::NotHttps)
    ));
    uplink.shutdown().await;

    drop(reference);
    let cut_off = Uplink::start_referring_to(config, vec![reference_address]);
    let mut status = cut_off.status();
    let failed = cut_off
        .indexer()
        .expect("http URI")
        .get_lightd_info(Duration::from_secs(5))
        .await;
    assert!(failed.is_err());
    let no_connection = status.wait_for(|status| *status == UplinkStatus::NoConnection);
    tokio::time::timeout(Duration::from_secs(5), no_connection)
        .await
        .expect("reference dial refused at once")
        .expect("uplink alive");
    cut_off.shutdown().await;
}

/// Live: zec.global over clearnet
#[tokio::test]
async fn uplink_reports_a_good_status_for_the_default_indexer() {
    use super::{Uplink, UplinkConfig};
    use crate::Indexer as _;
    use crate::default_indexer::MAINNET_DEFAULT_INDEXER;

    let uplink = Uplink::start(UplinkConfig {
        indexer: MAINNET_DEFAULT_INDEXER.parse().expect("uri"),
        nym: None,
    });
    let mut indexer = uplink.indexer().expect("https URI");
    let info = indexer.get_lightd_info(Duration::from_secs(10)).await;
    let status = *uplink.status().borrow();
    assert_eq!(
        (
            info.expect("answered").chain_name.as_str(),
            status.severity()
        ),
        ("main", Severity::Good),
        "{status}"
    );

    let page = uplink
        .get(MAINNET_DEFAULT_INDEXER.parse().expect("uri"))
        .await;
    assert!(
        matches!(page, Err(super::UplinkError::SenderExposed)),
        "mixnet off = no GET: {page:?}"
    );
    uplink.shutdown().await;
}

/// Live: Nym mainnet + zec.global, mixnet on
#[cfg(feature = "nym")]
#[tokio::test(flavor = "multi_thread")]
async fn live_nym_uplink_transmits_and_fetches_through_exits() {
    use super::{NymConfig, SendRoute, Uplink, UplinkConfig};
    use crate::Indexer as _;
    use crate::default_indexer::MAINNET_DEFAULT_INDEXER;
    use crate::time::ROUTED_RPC_TIMEOUT;

    let _one_at_a_time = crate::nym::LIVE_TEST.lock().await;
    let uplink = Uplink::start(UplinkConfig {
        indexer: MAINNET_DEFAULT_INDEXER.parse().expect("uri"),
        nym: Some(NymConfig::default()),
    });

    let mut transmitter = uplink.transmitter().expect("https URI");
    let info = transmitter
        .indexer
        .get_lightd_info(ROUTED_RPC_TIMEOUT)
        .await;
    assert_eq!(
        (
            transmitter.route,
            info.expect("answered through an exit").chain_name.as_str()
        ),
        (SendRoute::NymExit, "main")
    );

    let page = uplink
        .get(MAINNET_DEFAULT_INDEXER.parse().expect("uri"))
        .await;
    assert!(page.is_ok(), "GET through a fresh exit: {page:?}");
    uplink.shutdown().await;
}

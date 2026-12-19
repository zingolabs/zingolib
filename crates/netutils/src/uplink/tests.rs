use std::time::Duration;

use super::{
    Call, Dial, Limits, PathChange, PathObservations, PathStatus, ServerObservations, ServerStatus,
    Severity, UplinkStatus,
};

const fn ms(millis: u64) -> Duration {
    Duration::from_millis(millis)
}

/// Path outranks server, server outranks speed; each label = one severity
#[test]
fn the_label_is_the_path_verdict_first_then_the_servers() {
    let good = PathStatus::Good { rtt: Some(ms(100)) };
    let answering = ServerStatus::Answering { think: ms(100) };
    let rows = [
        (PathStatus::Down, answering, UplinkStatus::NoConnection),
        (PathStatus::Lossy, answering, UplinkStatus::Intermittent),
        (PathStatus::Slow, answering, UplinkStatus::Slow),
        (
            PathStatus::Down,
            ServerStatus::Offline,
            UplinkStatus::NoConnection,
        ),
        (
            PathStatus::Lossy,
            ServerStatus::Overloaded,
            UplinkStatus::Intermittent,
        ),
        (PathStatus::Slow, ServerStatus::Offline, UplinkStatus::Slow),
        (
            PathStatus::Unknown,
            ServerStatus::Unknown,
            UplinkStatus::Connecting,
        ),
        (good, ServerStatus::Unknown, UplinkStatus::Connecting),
        (good, ServerStatus::Offline, UplinkStatus::ServerOffline),
        (
            good,
            ServerStatus::Overloaded,
            UplinkStatus::ServerOverloaded,
        ),
        (good, ServerStatus::Degraded, UplinkStatus::Degraded),
        (good, answering, UplinkStatus::Fast),
        (
            PathStatus::Good { rtt: Some(ms(200)) },
            answering,
            UplinkStatus::Connected,
        ),
        (
            PathStatus::Good { rtt: None },
            answering,
            UplinkStatus::Connected,
        ),
    ];
    for (path, server, label) in rows {
        assert_eq!(
            UplinkStatus::of(path, server, Limits::CLEARNET),
            label,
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
        assert_eq!(status.to_string(), label);
        assert_eq!(status.severity(), severity, "{label}");
    }
}

#[derive(Debug, Clone, Copy)]
enum PathSample {
    Os(PathChange),
    Rtt(Duration),
    Proven,
    Reference(Dial),
}

fn path_statuses(samples: &[PathSample]) -> Vec<PathStatus> {
    let mut observations = PathObservations::new(Limits::CLEARNET);
    samples
        .iter()
        .map(|sample| {
            match *sample {
                PathSample::Os(change) => observations.path_changed(change),
                PathSample::Rtt(rtt) => observations.rtt(rtt),
                PathSample::Proven => observations.proven(),
                PathSample::Reference(outcome) => observations.reference(outcome),
            }
            observations.status()
        })
        .collect()
}

/// Two devices, the path status after every sample:
/// - phone on a failing cellular link: slow, then gone; traffic outranks the OS report; a new
///   network starts from nothing
/// - reference dials failing now and then while servers answer
#[test]
fn path_samples_roll_into_the_devices_path_status() {
    let failing_link = [
        PathSample::Os(PathChange::Available),
        PathSample::Proven,
        PathSample::Rtt(ms(60)),
        PathSample::Rtt(ms(900)),
        PathSample::Reference(Dial::Failed),
        PathSample::Os(PathChange::Unavailable),
        PathSample::Proven,
        PathSample::Os(PathChange::Available),
    ];
    assert_eq!(
        path_statuses(&failing_link),
        [
            PathStatus::Unknown,
            PathStatus::Good { rtt: None },
            PathStatus::Good { rtt: Some(ms(60)) },
            PathStatus::Slow,
            PathStatus::Down,
            PathStatus::Down,
            PathStatus::Good { rtt: None },
            PathStatus::Unknown,
        ],
        "failing cellular link"
    );

    let flaky_reference = [
        PathSample::Proven,
        PathSample::Reference(Dial::Failed),
        PathSample::Proven,
        PathSample::Reference(Dial::Connected),
        PathSample::Reference(Dial::Connected),
        PathSample::Reference(Dial::Connected),
        PathSample::Reference(Dial::Connected),
    ];
    assert_eq!(
        path_statuses(&flaky_reference),
        [
            PathStatus::Good { rtt: None },
            PathStatus::Down,
            PathStatus::Lossy,
            PathStatus::Lossy,
            PathStatus::Lossy,
            PathStatus::Lossy,
            PathStatus::Good { rtt: None },
        ],
        "newest sample a failed reference = down; one in four failing = lossy, one in five = not"
    );
}

#[derive(Debug, Clone, Copy)]
enum ServerSample {
    Dial(Dial),
    Call(Call),
}

fn server_statuses(samples: &[ServerSample]) -> Vec<ServerStatus> {
    let mut observations = ServerObservations::new(Limits::CLEARNET);
    samples
        .iter()
        .map(|sample| {
            match *sample {
                ServerSample::Dial(outcome) => observations.dial(outcome),
                ServerSample::Call(call) => observations.call(call),
            }
            observations.status()
        })
        .collect()
}

/// Two servers, the server status after every contact (failures = ones the path was proven for):
/// - overloaded, recovered, failing, offline after three in a row, answering again
/// - answering slowly from the first call
#[test]
fn server_contacts_roll_into_that_servers_status() {
    let answered = |think| ServerSample::Call(Call::Answered { think: ms(think) });
    let answering = ServerStatus::Answering { think: ms(100) };

    let trouble = [
        ServerSample::Dial(Dial::Connected),
        answered(100),
        ServerSample::Call(Call::Overloaded),
        answered(100),
        answered(100),
        answered(100),
        ServerSample::Call(Call::Failed),
        ServerSample::Call(Call::Failed),
        ServerSample::Call(Call::Failed),
        answered(100),
    ];
    assert_eq!(
        server_statuses(&trouble),
        [
            ServerStatus::Unknown,
            answering,
            ServerStatus::Overloaded,
            ServerStatus::Overloaded,
            ServerStatus::Overloaded,
            answering,
            ServerStatus::Degraded,
            ServerStatus::Degraded,
            ServerStatus::Offline,
            ServerStatus::Degraded,
        ],
        "server trouble"
    );

    let slow = [ServerSample::Dial(Dial::Connected), answered(2_000)];
    assert_eq!(
        server_statuses(&slow),
        [ServerStatus::Unknown, ServerStatus::Overloaded],
        "slow server"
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
/// - answering → fast; `UNAVAILABLE` → overloaded; gone with the reference up → server offline
///   after three contacts, the path still good
/// - second uplink, server and reference both gone → path down, the server never charged
#[tokio::test]
async fn a_failed_contact_is_charged_to_the_server_only_while_the_reference_answers() {
    use std::convert::Infallible;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    use crate::lightwallet_protocol::LightdInfo;
    use http_body_util::StreamBody;
    use hyper::body::{Bytes, Frame, Incoming};
    use hyper_util::rt::{TokioExecutor, TokioIo};
    use tokio::net::TcpListener;
    use tokio::task::JoinSet;

    use super::{HttpGetError, NetworkAccess};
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

    let indexer_uri: http::Uri = format!("http://{server_address}").parse().expect("uri");
    let access = NetworkAccess::start_referring_to(None, vec![reference_address]);
    let channel = access.grpc(indexer_uri.clone()).expect("http URI");
    let mut server_status = channel.status().expect("observed channel");
    let mut indexer = crate::GrpcIndexer::over_channel(channel);
    assert_eq!(
        *server_status.borrow(),
        ServerStatus::Unknown,
        "nothing dialled yet"
    );
    assert_eq!(access.status().borrow().nym, None, "mixnet off");

    let info = indexer.get_lightd_info(Duration::from_secs(5)).await;
    assert_eq!(info.expect("answered"), LightdInfo::default());
    let answering =
        server_status.wait_for(|status| matches!(status, ServerStatus::Answering { .. }));
    tokio::time::timeout(Duration::from_secs(5), answering)
        .await
        .expect("answering once the call is recorded")
        .expect("access alive");
    assert!(matches!(
        access.status().borrow().path,
        PathStatus::Good { .. }
    ));

    overloaded.store(true, Ordering::SeqCst);
    let refused = indexer.get_lightd_info(Duration::from_secs(5)).await;
    assert_eq!(
        refused.map_err(|status| status.code()),
        Err(tonic::Code::Unavailable)
    );
    assert_eq!(*server_status.borrow_and_update(), ServerStatus::Overloaded);

    serving.shutdown().await;
    for _ in 0..3 {
        let failed = indexer.get_lightd_info(Duration::from_secs(5)).await;
        assert!(failed.is_err(), "server gone");
    }
    let offline = server_status.wait_for(|status| *status == ServerStatus::Offline);
    tokio::time::timeout(Duration::from_secs(5), offline)
        .await
        .expect("three failures charged once the reference answered for each")
        .expect("uplink alive");
    reference.accept().await.expect("reference dialled");
    let path = access.status().borrow().path;
    assert!(
        matches!(path, PathStatus::Good { .. }),
        "path proven by the reference: {path:?}"
    );

    assert!(matches!(
        access.get(indexer_uri.clone()).await,
        Err(HttpGetError::NotHttps)
    ));
    assert!(matches!(
        access.nym_grpc(indexer_uri.clone()),
        Err(crate::GetClientError::MixnetOff)
    ));
    access.shutdown().await;

    drop(reference);
    let cut_off = NetworkAccess::start_referring_to(None, vec![reference_address]);
    let mut status = cut_off.status();
    let channel = cut_off.grpc(indexer_uri).expect("http URI");
    let server_status = channel.status().expect("observed channel");
    let failed = crate::GrpcIndexer::over_channel(channel)
        .get_lightd_info(Duration::from_secs(5))
        .await;
    assert!(failed.is_err());
    let down = status.wait_for(|status| status.path == PathStatus::Down);
    tokio::time::timeout(Duration::from_secs(5), down)
        .await
        .expect("reference dial refused at once")
        .expect("access alive");
    assert_eq!(
        *server_status.borrow(),
        ServerStatus::Unknown,
        "a dead path charges the server nothing"
    );
    cut_off.shutdown().await;
}

/// Live: zec.global over clearnet
#[tokio::test]
async fn access_reports_a_good_status_for_the_default_indexer() {
    use super::{HttpGetError, NetworkAccess};
    use crate::Indexer as _;
    use crate::default_indexer::MAINNET_DEFAULT_INDEXER;

    let uri: http::Uri = MAINNET_DEFAULT_INDEXER.parse().expect("uri");
    let access = NetworkAccess::start(None);
    let channel = access.grpc(uri.clone()).expect("https URI");
    let mut server = channel.status().expect("observed channel");
    let mut indexer = crate::GrpcIndexer::over_channel(channel);
    let info = indexer.get_lightd_info(Duration::from_secs(10)).await;
    assert_eq!(info.expect("answered").chain_name.as_str(), "main");
    let answering = server.wait_for(|status| matches!(status, ServerStatus::Answering { .. }));
    tokio::time::timeout(Duration::from_secs(5), answering)
        .await
        .expect("answering once the call is recorded")
        .expect("access alive");
    let label = UplinkStatus::of(
        access.status().borrow().path,
        *server.borrow(),
        Limits::CLEARNET,
    );
    assert_eq!(label.severity(), Severity::Good, "{label}");

    let page = access.get(uri).await;
    assert!(
        matches!(page, Err(HttpGetError::SenderExposed)),
        "mixnet off = no GET: {page:?}"
    );
    access.shutdown().await;
}

/// Live: Nym mainnet + zec.global, mixnet on
#[cfg(feature = "nym")]
#[tokio::test(flavor = "multi_thread")]
async fn live_nym_access_reaches_the_indexer_and_fetches_through_exits() {
    use super::{NetworkAccess, NymConfig};
    use crate::Indexer as _;
    use crate::default_indexer::MAINNET_DEFAULT_INDEXER;
    use crate::time::ROUTED_RPC_TIMEOUT;

    let _one_at_a_time = crate::nym::LIVE_TEST.lock().await;
    let uri: http::Uri = MAINNET_DEFAULT_INDEXER.parse().expect("uri");
    let access = NetworkAccess::start(Some(NymConfig::default()));

    let channel = access.nym_grpc(uri.clone()).expect("https URI");
    assert!(channel.status().is_none(), "exit channels unobserved");
    let info = crate::GrpcIndexer::over_channel(channel)
        .get_lightd_info(ROUTED_RPC_TIMEOUT)
        .await;
    assert_eq!(
        info.expect("answered through an exit").chain_name.as_str(),
        "main"
    );

    let page = access.get(uri).await;
    assert!(page.is_ok(), "GET through a fresh exit: {page:?}");
    access.shutdown().await;
}

/// Mixnet off: `http` refused before anything else, an oversized POST before the mixnet check,
/// then every https call refused (the host would see the wallet's IP)
#[tokio::test]
async fn mixnet_off_refuses_every_get_and_post() {
    use hyper::body::Bytes;

    use super::{HttpGetError, NetworkAccess, POST_REQUEST_LIMIT};

    let access = NetworkAccess::start_referring_to(None, vec![]);
    let deadline = Duration::from_secs(5);
    let http: http::Uri = "http://light.zcash.me/zns-testnet".parse().expect("uri");
    let https: http::Uri = "https://light.zcash.me/zns-testnet".parse().expect("uri");
    let json = "application/json";

    let get = access.get_with_timeout(http.clone(), deadline, 1024).await;
    assert!(matches!(get, Err(HttpGetError::NotHttps)), "{get:?}");
    let post = access
        .post_with_timeout(http, Bytes::from_static(b"{}"), json, deadline)
        .await;
    assert!(matches!(post, Err(HttpGetError::NotHttps)), "{post:?}");

    let too_large = Bytes::from(vec![b' '; POST_REQUEST_LIMIT + 1]);
    let post = access
        .post_with_timeout(https.clone(), too_large, json, deadline)
        .await;
    assert!(
        matches!(post, Err(HttpGetError::RequestTooLarge(POST_REQUEST_LIMIT))),
        "{post:?}"
    );

    let get = access.get_with_timeout(https.clone(), deadline, 1024).await;
    assert!(matches!(get, Err(HttpGetError::SenderExposed)), "{get:?}");
    let at_limit = Bytes::from(vec![b' '; POST_REQUEST_LIMIT]);
    let post = access
        .post_with_timeout(https, at_limit, json, deadline)
        .await;
    assert!(matches!(post, Err(HttpGetError::SenderExposed)), "{post:?}");
    access.shutdown().await;
}

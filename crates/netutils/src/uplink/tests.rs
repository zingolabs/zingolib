use std::time::Duration;

use super::{
    Call, Dial, Limits, PathStatus, PathSummary, ServerObservations, ServerStatus, Severity,
    UplinkStatus,
};

const fn ms(millis: u64) -> Duration {
    Duration::from_millis(millis)
}

#[test]
fn a_declared_length_fails_early_only_when_it_is_over_the_limit() {
    use super::access::declares_more_than;
    use http_body::SizeHint;

    const LIMIT: usize = 1024;
    let over = SizeHint::with_exact(1025);
    let at = SizeHint::with_exact(1024);
    let undeclared = SizeHint::default();
    assert!(declares_more_than(&over, LIMIT));
    assert!(!declares_more_than(&at, LIMIT));
    assert!(!declares_more_than(&undeclared, LIMIT));
    assert!(!declares_more_than(&undeclared, 0));
    assert!(declares_more_than(&SizeHint::with_exact(1), 0));
}

#[test]
fn a_content_length_passes_only_when_it_is_the_bytes_of_the_body() {
    use super::access::{HttpError, check_content_length};

    const BODY_BYTES: usize = 3;
    let declaring = |values: &[&'static str]| {
        let mut headers = http::HeaderMap::new();
        for value in values {
            headers.append(
                http::header::CONTENT_LENGTH,
                http::HeaderValue::from_static(value),
            );
        }
        headers
    };
    let refused_as = |values: &[&'static str], declared: Option<u64>| {
        matches!(
            check_content_length(&declaring(values), BODY_BYTES),
            Err(HttpError::ContentLengthMismatch { declared: found, actual: BODY_BYTES })
                if found == declared
        )
    };

    assert!(matches!(
        check_content_length(&declaring(&[]), BODY_BYTES),
        Ok(())
    ));
    assert!(matches!(
        check_content_length(&declaring(&["3"]), BODY_BYTES),
        Ok(())
    ));
    assert!(matches!(
        check_content_length(&declaring(&["3", "3"]), BODY_BYTES),
        Ok(())
    ));
    assert!(refused_as(&["4"], Some(4)));
    assert!(refused_as(&["2"], Some(2)));
    assert!(refused_as(&["3", "5"], Some(5)));
    assert!(refused_as(&["three"], None));
    assert!(refused_as(&["+3"], None));
    assert!(refused_as(&["3, 3"], None));
    assert!(refused_as(&[""], None));
}

#[test]
fn a_size_refusal_carries_the_status_of_the_response_it_refuses() {
    use super::access::{HttpError, HttpLimits, check_size_limits};
    use http::StatusCode;
    use http_body::SizeHint;

    const LIMITS: HttpLimits = HttpLimits {
        timeout: ms(1000),
        max_headers: 64,
        max_body: 1024,
    };
    let fits = SizeHint::with_exact(1024);
    let over = SizeHint::with_exact(1025);

    assert!(matches!(
        check_size_limits(StatusCode::CREATED, 64, false, &fits, LIMITS),
        Ok(())
    ));
    assert!(matches!(
        check_size_limits(StatusCode::CREATED, 65, false, &fits, LIMITS),
        Err(HttpError::HeadersTooLarge {
            limit: 64,
            status: StatusCode::CREATED
        })
    ));
    assert!(matches!(
        check_size_limits(StatusCode::CREATED, 64, false, &over, LIMITS),
        Err(HttpError::BodyTooLarge {
            limit: 1024,
            status: StatusCode::CREATED
        })
    ));
    assert!(matches!(
        check_size_limits(StatusCode::TOO_MANY_REQUESTS, 65, false, &over, LIMITS),
        Err(HttpError::HeadersTooLarge {
            limit: 64,
            status: StatusCode::TOO_MANY_REQUESTS
        })
    ));
    assert!(matches!(
        check_size_limits(StatusCode::NOT_MODIFIED, 64, true, &over, LIMITS),
        Ok(())
    ));
}

#[test]
fn only_a_route_without_a_mixnet_payload_sends_over_nakednet() {
    use super::Route;

    assert!(!Route::Mixnet(()).sends_over_nakednet());
    assert!(Route::<()>::Nakednet.sends_over_nakednet());
}

#[test]
fn a_route_lends_its_mixnet_payload_and_a_nakednet_route_has_none() {
    use super::Route;

    assert_eq!(Route::Mixnet(true).mixnet(), Some(&true));
    assert_eq!(Route::<bool>::Nakednet.mixnet(), None);
}

#[test]
fn map_changes_the_mixnet_payload_and_keeps_the_route() {
    use super::Route;

    assert_eq!(Route::Mixnet(false).map(|sent| !sent), Route::Mixnet(true));
    assert_eq!(
        Route::<bool>::Nakednet.map(|sent| !sent),
        Route::<bool>::Nakednet
    );
}

fn nym_with_a_cache() -> super::NymConfig {
    super::NymConfig {
        cache: Some(std::path::PathBuf::from("nym-cache")),
        ..super::NymConfig::default()
    }
}

#[test]
fn with_nym_replaces_the_configuration_of_a_mixnet_route_only() {
    use super::SendRoute;

    assert_eq!(
        SendRoute::default().with_nym(nym_with_a_cache()),
        SendRoute::Mixnet(nym_with_a_cache())
    );
    assert_eq!(
        SendRoute::Nakednet.with_nym(nym_with_a_cache()),
        SendRoute::Nakednet
    );
}

#[test]
fn the_default_route_is_the_mixnet_with_the_default_nym_configuration() {
    use super::{NymConfig, SendRoute};

    assert_eq!(
        SendRoute::default(),
        SendRoute::Mixnet(NymConfig::default())
    );
}

#[tokio::test]
async fn an_access_without_a_nym_client_transmits_over_nakednet() {
    use super::{NetworkAccess, Route};
    use crate::TransmitterRoute;

    let access = NetworkAccess::start(Route::Nakednet);
    let uri: http::Uri = "https://indexer.test:443"
        .parse()
        .expect("the literal is a well-formed URI");

    let route = access
        .transmitter(uri)
        .map(|transmitter| transmitter.route());

    assert!(matches!(route, Ok(TransmitterRoute::Nakednet)));
    assert!(access.sends_over_nakednet());
    access.shutdown().await;
}

/// Path outranks server, server outranks speed (its median answer time); each label = one severity
#[test]
fn the_label_is_the_path_verdict_first_then_the_servers() {
    let up = PathStatus::Up;
    let answering = |answer| ServerStatus::Answering { answer: ms(answer) };
    #[rustfmt::skip]
    let rows = [
        (PathStatus::Down,    answering(100),           UplinkStatus::NoConnection),
        (PathStatus::Down,    ServerStatus::Offline,    UplinkStatus::NoConnection),
        (PathStatus::Unknown, ServerStatus::Unknown,    UplinkStatus::Connecting),
        (PathStatus::Unknown, ServerStatus::Offline,    UplinkStatus::ServerOffline),
        (up,                  ServerStatus::Unknown,    UplinkStatus::Connecting),
        (up,                  ServerStatus::Offline,    UplinkStatus::ServerOffline),
        (up,                  ServerStatus::Overloaded, UplinkStatus::ServerOverloaded),
        (up,                  ServerStatus::Degraded,   UplinkStatus::Degraded),
        (up,                  answering(5_000),         UplinkStatus::Slow),
        (up,                  answering(1_000),         UplinkStatus::Slow),
        (up,                  answering(999),           UplinkStatus::Connected),
        (up,                  answering(300),           UplinkStatus::Connected),
        (up,                  answering(299),           UplinkStatus::Fast),
    ];
    for (path, server, label) in rows {
        assert_eq!(
            UplinkStatus::of(path, server, Limits::NAKEDNET),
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
enum ServerSample {
    Dial(Dial),
    Call(Call),
}

fn server_statuses(samples: &[ServerSample]) -> Vec<ServerStatus> {
    let mut observations = ServerObservations::default();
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

/// Three servers, the server status after every contact:
/// - overloaded, recovered, failing, offline after three in a row, answering again
/// - slow answers = a slow link, never an overloaded server (only its own word says that)
/// - answer time = median of its calls (one slow call ≠ a slow server, a slow run clears)
#[test]
fn server_contacts_roll_into_that_servers_status() {
    let answered = |took| ServerSample::Call(Call::Answered { took: ms(took) });
    let answering = |answer| ServerStatus::Answering { answer: ms(answer) };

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
            answering(100),
            ServerStatus::Overloaded,
            ServerStatus::Overloaded,
            ServerStatus::Overloaded,
            answering(100),
            ServerStatus::Degraded,
            ServerStatus::Degraded,
            ServerStatus::Offline,
            ServerStatus::Degraded,
        ],
        "server trouble"
    );

    let slow_link = [ServerSample::Dial(Dial::Connected), answered(2_000)];
    assert_eq!(
        server_statuses(&slow_link),
        [ServerStatus::Unknown, answering(2_000)],
        "slow link"
    );

    let one_slow_call = [answered(100), answered(2_000), answered(100)];
    assert_eq!(
        server_statuses(&one_slow_call),
        [answering(100), answering(2_000), answering(100)],
        "median of [100], [100, 2000], [100, 2000, 100]"
    );

    let slow_run_then_fast: Vec<ServerSample> = [2_000; 8]
        .into_iter()
        .chain([80; 8])
        .map(answered)
        .collect();
    let statuses = server_statuses(&slow_run_then_fast);
    assert_eq!(statuses[7], answering(2_000), "eight slow answers");
    assert_eq!(
        statuses[15],
        answering(80),
        "slow run out of the 8-contact window"
    );
}

/// Live: this host's own interfaces, no traffic
#[tokio::test]
async fn path_watch_reads_the_hosts_interfaces_and_rereads_on_a_host_report() {
    use netwatch::netmon::State;

    use super::watch::{PathWatch, path};

    let routable = State::fake();
    let unaddressed = State {
        have_v4: false,
        have_v6: false,
        ..State::fake()
    };
    let route_gone = State {
        default_route_interface: None,
        ..State::fake()
    };
    assert_eq!(
        [path(&routable), path(&unaddressed), path(&route_gone)],
        [PathStatus::Up, PathStatus::Down, PathStatus::Unknown],
        "no default route read = unknown (netwatch misses policy routes, iOS cellular)"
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

/// Loopback h2c indexer: answering → answering; `UNAVAILABLE` → overloaded; gone → offline after
/// three contacts
#[tokio::test]
async fn a_channels_calls_roll_into_its_servers_status() {
    use std::convert::Infallible;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    use crate::lightwallet_protocol::LightdInfo;
    use http_body_util::StreamBody;
    use hyper::body::{Bytes, Frame, Incoming};
    use hyper_util::rt::{TokioExecutor, TokioIo};
    use tokio::net::TcpListener;
    use tokio::task::JoinSet;

    use super::NetworkAccess;
    use super::Route;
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
    let indexer_uri: http::Uri = format!("http://{server_address}").parse().expect("uri");
    let access = NetworkAccess::start(Route::Nakednet);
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

    overloaded.store(true, Ordering::SeqCst);
    let refused = indexer.get_lightd_info(Duration::from_secs(5)).await;
    assert!(
        matches!(&refused, Err(crate::IndexerError::Answered(status)) if status.code() == tonic::Code::Unavailable),
        "server's own status: {refused:?}"
    );
    assert_eq!(*server_status.borrow_and_update(), ServerStatus::Overloaded);

    serving.shutdown().await;
    for _ in 0..3 {
        let failed = indexer.get_lightd_info(Duration::from_secs(5)).await;
        assert!(
            matches!(failed, Err(crate::IndexerError::Unreached(_))),
            "server gone = nothing sent: {failed:?}"
        );
    }
    assert_eq!(
        *server_status.borrow_and_update(),
        ServerStatus::Offline,
        "three failures in a row, recorded as they happen"
    );

    assert!(access.nym().is_none());
    access.shutdown().await;
}

/// Loopback h2c indexer, one failure per method: each comes back as the [`crate::IndexerError`]
/// variant naming what happened (a body ending without `grpc-status` = cut, never a clean end)
#[tokio::test]
async fn an_indexer_failure_names_how_far_the_call_got() {
    use std::convert::Infallible;

    use http_body_util::StreamBody;
    use hyper::body::{Bytes, Frame, Incoming};
    use hyper_util::rt::{TokioExecutor, TokioIo};
    use tokio::net::TcpListener;
    use tokio::task::JoinSet;

    use super::{NetworkAccess, Route};
    use crate::lightwallet_protocol::{BlockId, BlockRange, CompactBlock};
    use crate::{Indexer as _, IndexerError};

    let server = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let server_address = server.local_addr().expect("bound");
    let mut serving = JoinSet::new();
    serving.spawn(async move {
        let mut connections = JoinSet::new();
        loop {
            let (socket, _) = server.accept().await.expect("accept");
            let answer = hyper::service::service_fn(|call: http::Request<Incoming>| async move {
                let method = call
                    .uri()
                    .path()
                    .rsplit('/')
                    .next()
                    .unwrap_or_default()
                    .to_owned();
                // one uncompressed empty message = the reply type's default
                let message = || Frame::data(Bytes::from_static(&[0, 0, 0, 0, 0]));
                let mut ok = http::HeaderMap::new();
                ok.insert("grpc-status", http::HeaderValue::from_static("0"));
                let (trailers_only, frames) = match method.as_str() {
                    "GetLightdInfo" => (Some("5"), vec![]),
                    "GetLatestBlock" => (None, vec![message(), Frame::trailers(ok)]),
                    "GetBlockRange" | "GetBlock" => (None, vec![message()]),
                    _ => {
                        tokio::time::sleep(Duration::from_secs(60)).await;
                        (None, vec![])
                    }
                };
                let frames = frames.into_iter().map(Ok::<_, Infallible>);
                let mut response = http::Response::new(StreamBody::new(tokio_stream::iter(frames)));
                let headers = response.headers_mut();
                headers.insert(
                    "content-type",
                    http::HeaderValue::from_static("application/grpc"),
                );
                if let Some(status) = trailers_only {
                    headers.insert("grpc-status", http::HeaderValue::from_static(status));
                }
                Ok::<_, Infallible>(response)
            });
            connections.spawn(
                hyper::server::conn::http2::Builder::new(TokioExecutor::new())
                    .serve_connection(TokioIo::new(socket), answer),
            );
        }
    });
    let indexer_uri: http::Uri = format!("http://{server_address}").parse().expect("uri");
    let access = NetworkAccess::start(Route::Nakednet);
    let mut indexer = crate::GrpcIndexer::over_channel(access.grpc(indexer_uri).expect("http URI"));
    let bound = Duration::from_secs(5);

    let tip = indexer.get_latest_block(bound).await;
    assert_eq!(tip.expect("message + grpc-status 0"), BlockId::default());

    let refused = indexer.get_lightd_info(bound).await;
    assert!(
        matches!(&refused, Err(IndexerError::Answered(status)) if status.code() == tonic::Code::NotFound),
        "trailers-only grpc-status: {refused:?}"
    );

    let cut = indexer.get_block(BlockId::default(), bound).await;
    assert!(
        matches!(cut, Err(IndexerError::Lost(_))),
        "unary reply, no grpc-status: {cut:?}"
    );

    let mut blocks = indexer
        .get_block_range(BlockRange::default(), bound)
        .await
        .expect("headers");
    assert_eq!(
        blocks.next().await.expect("first block"),
        Some(CompactBlock::default())
    );
    let cut = blocks.next().await;
    assert!(
        matches!(cut, Err(IndexerError::Lost(_))),
        "stream end, no grpc-status: {cut:?}"
    );

    let silent = indexer
        .get_tree_state(BlockId::default(), Duration::from_millis(200))
        .await;
    assert!(
        matches!(silent, Err(IndexerError::Deadline(_))),
        "no answer in time: {silent:?}"
    );

    serving.shutdown().await;
    let gone = indexer.get_latest_block(bound).await;
    assert!(
        matches!(gone, Err(IndexerError::Unreached(_))),
        "server gone: {gone:?}"
    );
    access.shutdown().await;
}

/// Stress finding A4: OS path change → the next call on any clone dials once, on the new network
/// (connections counted at a loopback h2c server answering `UNAVAILABLE`, which keeps them open)
#[tokio::test]
async fn a_path_change_redials_once_for_every_clone_of_a_channel() {
    use std::convert::Infallible;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use hyper::body::Incoming;
    use hyper_util::rt::{TokioExecutor, TokioIo};
    use tokio::net::TcpListener;
    use tokio::sync::watch;

    use super::IndexerChannel;
    use crate::Indexer as _;

    let server = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let address = server.local_addr().expect("bound");
    let accepted = Arc::new(AtomicUsize::new(0));
    let serving = tokio::spawn({
        let accepted = accepted.clone();
        async move {
            loop {
                let (socket, _) = server.accept().await.expect("accept");
                accepted.fetch_add(1, Ordering::SeqCst);
                let unavailable = hyper::service::service_fn(|_call: http::Request<Incoming>| {
                    let mut response =
                        http::Response::new(http_body_util::Empty::<hyper::body::Bytes>::new());
                    let headers = response.headers_mut();
                    headers.insert(
                        "content-type",
                        http::HeaderValue::from_static("application/grpc"),
                    );
                    headers.insert("grpc-status", http::HeaderValue::from_static("14"));
                    async move { Ok::<_, Infallible>(response) }
                });
                tokio::spawn(
                    hyper::server::conn::http2::Builder::new(TokioExecutor::new())
                        .serve_connection(TokioIo::new(socket), unavailable),
                );
            }
        }
    });

    let uri: http::Uri = format!("http://{address}").parse().expect("uri");
    let (path, path_summaries) = watch::channel(PathSummary {
        status: PathStatus::Up,
        changes: 0,
    });
    let resolver = crate::dns::NetworkResolver::new(path_summaries.clone());
    let channel = IndexerChannel::redialled(uri, resolver, path_summaries).expect("http URI");
    let mut first = crate::GrpcIndexer::over_channel(channel.clone());
    let mut second = crate::GrpcIndexer::over_channel(channel);
    let call = Duration::from_secs(5);

    assert!(first.get_lightd_info(call).await.is_err(), "UNAVAILABLE");
    assert!(second.get_lightd_info(call).await.is_err(), "UNAVAILABLE");
    assert_eq!(
        accepted.load(Ordering::SeqCst),
        1,
        "clones share one connection"
    );

    path.send_modify(|path| path.changes += 1);
    assert!(second.get_lightd_info(call).await.is_err(), "UNAVAILABLE");
    assert!(first.get_lightd_info(call).await.is_err(), "UNAVAILABLE");
    assert!(first.get_lightd_info(call).await.is_err(), "UNAVAILABLE");
    assert_eq!(
        accepted.load(Ordering::SeqCst),
        2,
        "one redial per change, shared"
    );
    serving.abort();
}

/// Live: zec.global over nakednet
#[tokio::test]
async fn access_reports_a_good_status_for_the_default_indexer() {
    use super::NetworkAccess;
    use super::Route;
    use crate::Indexer as _;
    use crate::default_indexer::MAINNET_DEFAULT_INDEXER;

    let uri: http::Uri = MAINNET_DEFAULT_INDEXER.parse().expect("uri");
    let access = NetworkAccess::start(Route::Nakednet);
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
        Limits::NAKEDNET,
    );
    assert_eq!(label.severity(), Severity::Good, "{label}");

    assert!(access.nym().is_none());
    access.shutdown().await;
}

/// Live: Nym mainnet + zec.global, mixnet on
#[tokio::test(flavor = "multi_thread")]
async fn live_nym_access_reaches_the_indexer_and_fetches_through_exits() {
    use super::{HttpLimits, NetworkAccess, SendRoute};
    use crate::Indexer as _;
    use crate::default_indexer::MAINNET_DEFAULT_INDEXER;
    use crate::time::ROUTED_RPC_TIMEOUT;

    let _one_at_a_time = crate::nym::LIVE_TEST.lock().await;
    let uri: http::Uri = MAINNET_DEFAULT_INDEXER.parse().expect("uri");
    let access = NetworkAccess::start(SendRoute::default());

    let nym = access
        .nym()
        .expect("the access was started with a Nym configuration");
    let channel = nym
        .exit_channel(uri.clone())
        .expect("the default indexer URI has the https scheme")
        .into_channel();
    assert!(channel.status().is_none(), "exit channels unobserved");
    let info = crate::GrpcIndexer::over_channel(channel)
        .get_lightd_info(ROUTED_RPC_TIMEOUT)
        .await;
    assert_eq!(
        info.expect("answered through an exit").chain_name.as_str(),
        "main"
    );

    let limits = HttpLimits {
        timeout: ROUTED_RPC_TIMEOUT,
        max_headers: 1 << 14,
        max_body: 1 << 20,
    };
    let page = nym.get(uri.clone(), http::HeaderMap::new(), limits).await;
    assert!(page.is_ok(), "GET through a fresh exit: {page:?}");
    let json = http::HeaderMap::from_iter([(
        http::header::CONTENT_TYPE,
        http::HeaderValue::from_static("application/json"),
    )]);
    let posted = nym
        .post(uri, json, hyper::body::Bytes::from_static(b"{}"), limits)
        .await;
    assert!(posted.is_ok(), "POST through a fresh exit: {posted:?}");
    access.shutdown().await;
}

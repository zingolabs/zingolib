use std::collections::HashSet;
use std::io::ErrorKind;
use std::time::Duration;

use nym_sdk::mixnet::{
    AnonymousSenderTag, InputMessage, Recipient, ReconstructedMessage, TransmissionLane,
};
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::sync::mpsc;

use super::frame::{self, FrameError, Reply};
use super::{Conns, ExitClient, ExitError, ExitFailure, Exits, Pings, lock, remote_address, route};
use crate::time::{
    MIXNET_EXIT_SILENCE, MIXNET_KEEPALIVE_INTERVAL, MIXNET_PING_DEADLINE, MIXNET_REPLY_GAP,
};

/// Mainnet network requesters (2026-11-24 scout), parsed only, never dialled
const EXITS: [&str; 3] = [
    "CFFGMEnMstVykUtmEp3UPxiKTiXdEDBgp8oBQnVcfnhk.HpEdxppvt954Y78Jw3VXcSYuJ4UcuAoBdTqSofVZ3q5f@99GVRrTQcqzyk21y4kmeKrKRo4r9AEGHLdjLVPtWyJZv",
    "F6j8qKdS8cKUdodZqCoio2oFvSbU9UjAWx8s3RrK4ue.7BDvhSn9EakvyLk1jt6hgKBTDhRVT8cMKJ7MhkdbuShY@CzV93WXG7uGH9a3Jxq35hw8nRWDmJqkwpi4MFqctaTYv",
    "6TyukzQUgQfvQavHLEPo6cgkCCZEx5Z7TgQiFgRrMAz5.FxqsfLEoTexAm6JGG9F3UXhe1EWfA8KN8LhtcwpUhMqj@8kBPNofsWntjaJ2TKiqRNvR7WrxTW1txWFUvC5NLjvj4",
];

// fake-exit infrastructure: the nym client = its two channels, driven by the test

fn exits() -> Vec<Recipient> {
    EXITS
        .iter()
        .map(|exit| exit.parse().expect("valid recipient"))
        .collect()
}

/// [`fake_mixnet`] for the supervisor's tests: requests receiver dropped = the nym client gone
pub(in crate::nym) fn fake_client(seed: u64) -> (ExitClient, mpsc::Receiver<InputMessage>) {
    let (mixnet, requests, _conns) = fake_mixnet(seed);
    (mixnet, requests)
}

/// Supervisor tests' mixnet: `ping` (a request of [`fake_client`]) delivered back to `mixnet`
pub(in crate::nym) fn pong(mixnet: &ExitClient, ping: InputMessage) {
    let InputMessage::Regular { data, .. } = ping else {
        panic!("expected a self-ping, got {ping:?}");
    };
    let message = ReconstructedMessage {
        message: data,
        sender_tag: None,
    };
    route(&mixnet.0.conns, &mixnet.0.pings, message);
}

fn fake_mixnet(seed: u64) -> (ExitClient, mpsc::Receiver<InputMessage>, Conns) {
    let (outbound, requests) = mpsc::channel(64);
    let conns = Conns::default();
    let walk = Exits::new(exits(), StdRng::seed_from_u64(seed)).expect("non-empty");
    let (address, pings) = (exits()[0], Pings::default());
    let mixnet = ExitClient::from_parts(address, outbound, conns.clone(), pings, walk, None);
    (mixnet, requests, conns)
}

/// Exit's side of the wire format (layout pinned by the golden bytes in the wire-format test)
#[derive(Debug, PartialEq)]
enum Request {
    Connect {
        conn_id: u64,
        remote: String,
    },
    Send {
        conn_id: u64,
        seq: u64,
        closed: bool,
        data: Vec<u8>,
    },
}

fn decode_request(bytes: &[u8]) -> Request {
    assert_eq!(bytes[..3], [3, 1, 3], "versioned provider data");
    let conn_id = u64::from_be_bytes(bytes[4..12].try_into().expect("8 bytes"));
    match bytes[3] {
        0 => Request::Connect {
            conn_id,
            remote: String::from_utf8(bytes[14..].to_vec()).expect("utf-8 remote"),
        },
        1 => Request::Send {
            conn_id,
            seq: u64::from_be_bytes(bytes[13..21].try_into().expect("8 bytes")),
            closed: bytes[12] != 0,
            data: bytes[21..].to_vec(),
        },
        flag => panic!("unknown request flag {flag}"),
    }
}

fn network_data(conn_id: u64, seq: u64, closed: bool, bytes: &[u8]) -> Vec<u8> {
    let mut message = vec![3, 1, 3, 1, u8::from(closed)];
    message.extend_from_slice(&conn_id.to_be_bytes());
    message.extend_from_slice(&seq.to_be_bytes());
    message.extend_from_slice(bytes);
    message
}

fn connection_error(conn_id: u64, reason: &str) -> Vec<u8> {
    let mut message = vec![3, 1, 3, 2];
    message.extend_from_slice(&conn_id.to_be_bytes());
    message.extend_from_slice(reason.as_bytes());
    message
}

/// One request as the exit sees it
#[derive(Debug, PartialEq)]
struct Seen {
    exit: Recipient,
    surbs: u32,
    lane: TransmissionLane,
    request: Request,
}

async fn next_request(requests: &mut mpsc::Receiver<InputMessage>) -> Seen {
    match requests.recv().await.expect("mixnet input open") {
        InputMessage::Anonymous {
            recipient,
            data,
            reply_surbs,
            lane,
            ..
        } => Seen {
            exit: recipient,
            surbs: reply_surbs,
            lane,
            request: decode_request(&data),
        },
        other => panic!("non-anonymous send (would expose our address): {other:?}"),
    }
}

fn data(conns: &Conns, conn_id: u64, seq: u64, closed: bool, bytes: &[u8]) {
    let message = network_data(conn_id, seq, closed, bytes);
    let message = ReconstructedMessage {
        message,
        sender_tag: None,
    };
    route(conns, &Pings::default(), message);
}

fn refuse(conns: &Conns, conn_id: u64, reason: &str) {
    let message = ReconstructedMessage {
        message: connection_error(conn_id, reason),
        sender_tag: None,
    };
    route(conns, &Pings::default(), message);
}

fn conn_of(seen: &Seen) -> u64 {
    match &seen.request {
        Request::Connect { conn_id, .. } => *conn_id,
        other => panic!("expected Connect, got {other:?}"),
    }
}

fn connect(conn_id: u64, remote: &str) -> Request {
    Request::Connect {
        conn_id,
        remote: remote.into(),
    }
}

fn send(conn_id: u64, seq: u64, closed: bool, bytes: &[u8]) -> Request {
    Request::Send {
        conn_id,
        seq,
        closed,
        data: bytes.to_vec(),
    }
}

fn mixnet_error(error: std::io::Error) -> ExitError {
    *error
        .into_inner()
        .expect("io::Error wraps a source")
        .downcast::<ExitError>()
        .expect("source = ExitError")
}

// scenarios

#[test]
fn wire_format_matches_nym_socks5_requests_both_directions() {
    for (uri, expected) in [
        ("https://zec.rocks", Some("zec.rocks:443")),
        ("http://example.com", Some("example.com:80")),
        (
            "https://na.zec.rocks:9067/path?q",
            Some("na.zec.rocks:9067"),
        ),
        ("https://[2001:db8::1]:443", Some("[2001:db8::1]:443")),
        ("grpc://host", None),
        ("/relative", None),
    ] {
        let remote = remote_address(&uri.parse().expect("parses"));
        assert_eq!(remote.as_deref(), expected, "{uri}");
    }

    let ours = frame::connect(0x0102_0304_0506_0708, "zec.rocks:443").expect("short remote");
    assert_eq!(
        decode_request(&ours),
        connect(0x0102_0304_0506_0708, "zec.rocks:443")
    );
    assert_eq!(ours[..14], [3, 1, 3, 0, 1, 2, 3, 4, 5, 6, 7, 8, 0, 13]);
    assert_eq!(ours[14..], *b"zec.rocks:443");
    let too_long = "a".repeat(usize::from(u16::MAX) + 1);
    assert_eq!(frame::connect(1, &too_long), None);

    let ours = frame::send(7, 9, true, b"hi");
    assert_eq!(decode_request(&ours), send(7, 9, true, b"hi"));
    assert_eq!(
        ours,
        [
            3, 1, 3, 1, 0, 0, 0, 0, 0, 0, 0, 7, 1, 0, 0, 0, 0, 0, 0, 0, 9, b'h', b'i'
        ]
    );

    let network_data = network_data(7, 9, true, b"yo");
    assert_eq!(
        network_data,
        [
            3, 1, 3, 1, 1, 0, 0, 0, 0, 0, 0, 0, 7, 0, 0, 0, 0, 0, 0, 0, 9, b'y', b'o'
        ]
    );
    let reply = Reply::Data {
        seq: 9,
        closed: true,
        data: b"yo".to_vec(),
    };
    assert_eq!(frame::decode(&network_data), Ok((7, reply)));
    let refused = connection_error(7, "denied");
    assert_eq!(refused[..12], [3, 1, 3, 2, 0, 0, 0, 0, 0, 0, 0, 7]);
    assert_eq!(
        frame::decode(&refused),
        Ok((7, Reply::Refused("denied".into())))
    );

    for (bytes, expected) in [
        (&[][..], FrameError::Truncated),
        (&network_data[..20], FrameError::Truncated),
        (&[1, 7, 0][..], FrameError::Prefix([1, 7, 0])),
        (&[3, 0, 3, 1][..], FrameError::Prefix([3, 0, 3])),
        (&[3, 1, 3, 3, 0][..], FrameError::Flag(3)),
        (
            &[3, 1, 3, 2, 0, 0, 0, 0, 0, 0, 0, 7, 0xff][..],
            FrameError::Utf8,
        ),
    ] {
        assert_eq!(frame::decode(bytes), Err(expected), "{bytes:?}");
    }
}

#[tokio::test(start_paused = true)]
async fn stream_reorders_keeps_alive_and_closes_both_ways() {
    let (mixnet, mut requests, conns) = fake_mixnet(1);
    let mut stream = mixnet
        .open("https://zec.rocks".parse().unwrap())
        .await
        .unwrap();

    let opened = next_request(&mut requests).await;
    let conn = conn_of(&opened);
    assert!(exits().contains(&opened.exit));
    assert_eq!(
        opened,
        Seen {
            exit: opened.exit,
            surbs: 20,
            lane: TransmissionLane::ConnectionId(conn),
            request: connect(conn, "zec.rocks:443"),
        }
    );

    stream.write_all(b"ping").await.unwrap();
    let write = next_request(&mut requests).await;
    assert_eq!(
        (write.exit, write.surbs, write.request),
        (opened.exit, 3, send(conn, 0, false, b"ping"))
    );

    data(&conns, conn, 1, false, b"world");
    data(&conns, conn, 0, false, b"hello ");
    let mut hello = [0; 11];
    stream.read_exact(&mut hello).await.unwrap();
    assert_eq!(&hello, b"hello world", "seq order, not arrival order");

    tokio::time::advance(MIXNET_KEEPALIVE_INTERVAL).await;
    let keepalive = next_request(&mut requests).await.request;
    assert_eq!(keepalive, send(conn, 1, false, b""), "keepalive");

    stream.shutdown().await.unwrap();
    let close = next_request(&mut requests).await.request;
    assert_eq!(close, send(conn, 2, true, b""), "local close");
    assert!(
        stream.write_all(b"late").await.is_err(),
        "write after shutdown"
    );

    data(&conns, conn, 3, true, b"!");
    data(&conns, conn, 2, false, b"bye");
    let mut rest = Vec::new();
    stream.read_to_end(&mut rest).await.unwrap();
    assert_eq!(
        rest, b"bye!",
        "remote close: everything up to its seq, then EOF"
    );
    tokio::task::yield_now().await;
    assert!(lock(&conns).is_empty(), "closed stream deregistered");
    assert!(
        requests.try_recv().is_err(),
        "nothing sent once both halves closed"
    );
}

#[tokio::test(start_paused = true)]
async fn concurrent_streams_through_distinct_exits_are_demuxed() {
    let (mixnet, mut requests, conns) = fake_mixnet(2);
    let mut a = mixnet
        .open("https://a.example".parse().unwrap())
        .await
        .unwrap();
    let mut b = mixnet
        .open("https://b.example:9067".parse().unwrap())
        .await
        .unwrap();
    let (opened_a, opened_b) = (
        next_request(&mut requests).await,
        next_request(&mut requests).await,
    );
    let (conn_a, conn_b) = (conn_of(&opened_a), conn_of(&opened_b));
    assert_ne!(opened_a.exit, opened_b.exit, "fresh exit per stream");
    assert_ne!(conn_a, conn_b);
    assert_eq!(opened_b.request, connect(conn_b, "b.example:9067"));

    let tagged = network_data(conn_a, 0, false, b"tagged");
    let sender_tag = Some(AnonymousSenderTag::from_bytes([7; 16]));
    let tagged = ReconstructedMessage {
        message: tagged,
        sender_tag,
    };
    route(&conns, &Pings::default(), tagged);
    let junk = ReconstructedMessage {
        message: b"junk".to_vec(),
        sender_tag: None,
    };
    route(&conns, &Pings::default(), junk);
    data(&conns, conn_a ^ conn_b, 0, false, b"stray conn_id");

    data(&conns, conn_b, 0, false, b"for b");
    data(&conns, conn_a, 0, false, b"for a");
    let (mut read_a, mut read_b) = ([0; 5], [0; 5]);
    b.read_exact(&mut read_b).await.unwrap();
    a.read_exact(&mut read_a).await.unwrap();
    assert_eq!(
        (&read_a, &read_b),
        (b"for a", b"for b"),
        "tagged, junk and stray replies dropped"
    );

    drop((a, b));
    let mut closes = vec![
        next_request(&mut requests).await,
        next_request(&mut requests).await,
    ];
    closes.sort_by_key(|seen| seen.exit != opened_a.exit);
    let closes: Vec<_> = closes
        .into_iter()
        .map(|seen| (seen.exit, seen.request))
        .collect();
    assert_eq!(
        closes,
        [
            (opened_a.exit, send(conn_a, 0, true, b"")),
            (opened_b.exit, send(conn_b, 0, true, b"")),
        ],
        "dropped without shutdown: closed at its own exit"
    );
}

/// - silent past the client's round trip (link-stretched) or refused → next exit, replayed, with no
///   cap while the client lives; within the round trip = still waited for
/// - client gone → `Disconnected`; refused after a reply → no failover
#[tokio::test(start_paused = true)]
async fn pre_reply_exit_failures_walk_exits_until_one_answers() {
    let (mixnet, mut requests, conns) = fake_mixnet(3);
    // all advances < MIXNET_KEEPALIVE_INTERVAL (no keepalive interleaved)
    let slow_link = MIXNET_PING_DEADLINE + std::time::Duration::from_secs(5);
    mixnet.set_round_trip(slow_link);
    let mut stream = mixnet
        .open("https://zec.rocks".parse().unwrap())
        .await
        .unwrap();
    let mut opened = next_request(&mut requests).await;
    stream.write_all(b"client hello").await.unwrap();
    let hello = next_request(&mut requests).await.request;
    assert_eq!(hello, send(conn_of(&opened), 0, false, b"client hello"));

    let mut tried = vec![opened.exit];
    for attempt in 1..=7 {
        let conn = conn_of(&opened);
        if attempt % 2 == 0 {
            tokio::time::advance(slow_link).await;
            let release = next_request(&mut requests).await;
            let expected = (opened.exit, send(conn, 1, true, b""));
            assert_eq!(
                (release.exit, release.request),
                expected,
                "silent exit released"
            );
        } else {
            refuse(&conns, conn, "connection refused");
        }
        opened = next_request(&mut requests).await;
        let next = conn_of(&opened);
        assert_eq!(
            opened.request,
            connect(next, "zec.rocks:443"),
            "attempt {attempt}"
        );
        let replay = next_request(&mut requests).await;
        let expected = (opened.exit, send(next, 0, false, b"client hello"));
        assert_eq!((replay.exit, replay.request), expected, "attempt {attempt}");
        tried.push(opened.exit);
    }
    let first_round: HashSet<_> = tried[..EXITS.len()]
        .iter()
        .map(ToString::to_string)
        .collect();
    assert_eq!(
        first_round.len(),
        EXITS.len(),
        "every exit once per round: {tried:?}"
    );
    assert_eq!(lock(&conns).len(), 1, "only the live attempt registered");

    tokio::time::advance(MIXNET_PING_DEADLINE).await;
    tokio::task::yield_now().await;
    assert!(
        requests.try_recv().is_err(),
        "silent past the floor, within the client's round trip: still waited for"
    );
    data(&conns, conn_of(&opened), 0, false, b"server hello");
    let mut hello = [0; 12];
    stream.read_exact(&mut hello).await.unwrap();
    assert_eq!(&hello, b"server hello", "eighth exit answers");

    let mut orphaned = mixnet
        .open("https://zec.rocks".parse().unwrap())
        .await
        .unwrap();
    next_request(&mut requests).await;
    orphaned.write_all(b"q").await.unwrap();
    next_request(&mut requests).await;
    lock(&conns).clear();
    let error = orphaned.read(&mut [0; 8]).await.unwrap_err();
    assert_eq!(error.kind(), ErrorKind::ConnectionAborted, "client gone");

    let mut late = mixnet
        .open("https://zec.rocks".parse().unwrap())
        .await
        .unwrap();
    let conn = conn_of(&next_request(&mut requests).await);
    late.write_all(b"q").await.unwrap();
    next_request(&mut requests).await;
    data(&conns, conn, 0, false, b"a");
    late.read_exact(&mut [0]).await.unwrap();
    refuse(&conns, conn, "reset by peer");
    let error = late.read(&mut [0; 8]).await.unwrap_err();
    assert_eq!(
        error.kind(),
        ErrorKind::ConnectionRefused,
        "after a reply: no failover"
    );
    let error = mixnet_error(error);
    assert!(
        matches!(&error, ExitError::Exit { attempts: 1, last: ExitFailure::Refused(reason) } if reason == "reset by peer"),
        "{error:?}"
    );
}

/// - exit frames carrying no in-order remote byte (keepalive, reply past a gap) = no reply
/// - close before the remote's first byte = the exit's failure, three in a row = the remote's
#[tokio::test(start_paused = true)]
async fn exits_that_deliver_no_remote_byte_are_walked_past() {
    let (mixnet, mut requests, conns) = fake_mixnet(5);
    let mut stream = mixnet
        .open("https://zec.rocks".parse().unwrap())
        .await
        .unwrap();
    let first = next_request(&mut requests).await;
    let conn = conn_of(&first);
    stream.write_all(b"client hello").await.unwrap();
    next_request(&mut requests).await;

    data(&conns, conn, 0, false, b"");
    data(&conns, conn, 2, false, b"past a gap");
    tokio::time::advance(MIXNET_PING_DEADLINE).await;
    let release = next_request(&mut requests).await;
    assert_eq!(
        (release.exit, release.request),
        (first.exit, send(conn, 1, true, b"")),
        "keepalive + out-of-order reply: still silent, released"
    );
    let second = next_request(&mut requests).await;
    let conn = conn_of(&second);
    assert_ne!(second.exit, first.exit);
    let replay = next_request(&mut requests).await.request;
    assert_eq!(replay, send(conn, 0, false, b"client hello"));

    data(&conns, conn, 0, true, b"");
    let third = next_request(&mut requests).await;
    let conn = conn_of(&third);
    assert_eq!(
        third.request,
        connect(conn, "zec.rocks:443"),
        "connect failure (close at seq 0): next exit, nothing to release"
    );
    let replay = next_request(&mut requests).await.request;
    assert_eq!(replay, send(conn, 0, false, b"client hello"));

    data(&conns, conn, 0, false, b"");
    data(&conns, conn, 1, true, b"");
    let fourth = next_request(&mut requests).await;
    let conn = conn_of(&fourth);
    assert_eq!(fourth.request, connect(conn, "zec.rocks:443"));
    next_request(&mut requests).await;

    data(&conns, conn, 0, true, b"");
    let error = stream.read(&mut [0; 8]).await.unwrap_err();
    assert_eq!(error.kind(), ErrorKind::ConnectionReset);
    let error = mixnet_error(error);
    assert!(
        matches!(
            error,
            ExitError::Exit {
                attempts: 4,
                last: ExitFailure::Closed
            }
        ),
        "third close in a row: {error:?}"
    );
    tokio::task::yield_now().await;
    assert!(lock(&conns).is_empty(), "failed stream deregistered");
}

/// After the remote's first byte: a reply gap or a silent exit fails the stream, an idle one lives
#[tokio::test(start_paused = true)]
async fn replied_stream_fails_on_a_reply_gap_or_a_silent_exit() {
    let (mixnet, mut requests, conns) = fake_mixnet(6);

    let mut gapped = mixnet
        .open("https://zec.rocks".parse().unwrap())
        .await
        .unwrap();
    let conn = conn_of(&next_request(&mut requests).await);
    gapped.write_all(b"q").await.unwrap();
    next_request(&mut requests).await;
    data(&conns, conn, 0, false, b"a");
    data(&conns, conn, 2, false, b"c");
    gapped.read_exact(&mut [0]).await.unwrap();
    let started = tokio::time::Instant::now();
    let error = gapped.read(&mut [0; 8]).await.unwrap_err();
    assert_eq!(started.elapsed(), MIXNET_REPLY_GAP);
    assert_eq!(error.kind(), ErrorKind::TimedOut);
    let error = mixnet_error(error);
    assert!(
        matches!(error, ExitError::Exit { attempts: 1, last: ExitFailure::Gap(gap) } if gap == MIXNET_REPLY_GAP),
        "{error:?}"
    );

    let mut idle = mixnet
        .open("https://zec.rocks".parse().unwrap())
        .await
        .unwrap();
    let conn = conn_of(&next_request(&mut requests).await);
    idle.write_all(b"q").await.unwrap();
    next_request(&mut requests).await;
    data(&conns, conn, 0, false, b"a");
    idle.read_exact(&mut [0]).await.unwrap();
    tokio::time::advance(MIXNET_EXIT_SILENCE - Duration::from_secs(1)).await;
    data(&conns, conn, 1, false, b"");
    tokio::time::advance(MIXNET_EXIT_SILENCE - Duration::from_secs(1)).await;
    data(&conns, conn, 2, false, b"b");
    let mut late = [0];
    idle.read_exact(&mut late).await.unwrap();
    assert_eq!(&late, b"b", "exit keepalives kept the idle stream");
    let started = tokio::time::Instant::now();
    let error = idle.read(&mut [0; 8]).await.unwrap_err();
    assert_eq!(started.elapsed(), MIXNET_EXIT_SILENCE);
    let error = mixnet_error(error);
    assert!(
        matches!(error, ExitError::Exit { attempts: 1, last: ExitFailure::Silent(silence) } if silence == MIXNET_EXIT_SILENCE),
        "{error:?}"
    );
}

#[test]
fn exit_walk_is_a_fresh_permutation_every_round() {
    assert!(Exits::new(Vec::new(), StdRng::seed_from_u64(0)).is_none());
    let mut walk = Exits::new(exits(), StdRng::seed_from_u64(4)).unwrap();
    let rounds: Vec<Vec<Recipient>> = (0..4)
        .map(|_| (0..EXITS.len()).map(|_| walk.next()).collect())
        .collect();
    let all: HashSet<_> = EXITS.iter().map(ToString::to_string).collect();
    for round in &rounds {
        let round: HashSet<_> = round.iter().map(ToString::to_string).collect();
        assert_eq!(round, all, "{rounds:?}");
    }
    let reshuffled = rounds.windows(2).any(|pair| pair[0] != pair[1]);
    assert!(reshuffled, "reshuffled when spent: {rounds:?}");
}

/// Nym mainnet + the default mainnet indexer: two [`GrpcIndexer::over_nym`] clients, so two exits
/// - each answers `GetLightdInfo` for mainnet at a plausible height (TLS + h2 held through the exit)
#[tokio::test(flavor = "multi_thread")]
async fn live_nym_grpc_indexer_reaches_the_default_indexer_through_two_exits() {
    use crate::default_indexer::MAINNET_DEFAULT_INDEXER;
    use crate::time::ROUTED_RPC_TIMEOUT;
    use crate::uplink::SendRoute;
    use crate::{GrpcIndexer, Indexer as _, NetworkAccess};

    let _one_at_a_time = crate::nym::LIVE_TEST.lock().await;
    let access = NetworkAccess::start(SendRoute::default());
    let uri: http::Uri = MAINNET_DEFAULT_INDEXER.parse().expect("valid uri");

    let mut answers = Vec::new();
    for _ in 0..2 {
        let channel = access
            .nym()
            .expect("the access was started with a Nym configuration")
            .exit_channel(uri.clone())
            .expect("the default indexer URI has the https scheme");
        let mut indexer = GrpcIndexer::over_channel(channel.into_channel());
        let info = indexer
            .get_lightd_info(ROUTED_RPC_TIMEOUT)
            .await
            .expect("GetLightdInfo over the mixnet");
        answers.push((info.chain_name, info.block_height > 3_000_000));
    }

    assert_eq!(
        answers,
        [("main".to_string(), true), ("main".to_string(), true)]
    );
    access.shutdown().await;
}

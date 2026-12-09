use std::sync::{Arc, Mutex};

use zcash_protocol::{ShieldedPool, consensus::BlockHeight};

use super::{
    BlockTransport as _, GrpcTransport, MessageStream, SubtreeRoot, collect_subtree_roots,
    compact_block_range_request,
};
use crate::{error::SyncError, proto::GetSubtreeRootsResponse};

#[tokio::test]
async fn routed_transport_needs_https_and_dials_once_per_get_block() {
    // route that dies at once: loopback peer hangs up, TLS handshake fails, nothing reaches a server
    let dead_end = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dead_end_address = dead_end.local_addr().unwrap();
    tokio::spawn(async move { while dead_end.accept().await.is_ok() {} });
    let dialled = Arc::new(Mutex::new(Vec::<http::Uri>::new()));
    let connector = {
        let dialled = Arc::clone(&dialled);
        tower::service_fn(move |uri: http::Uri| {
            dialled.lock().unwrap().push(uri);
            tokio::net::TcpStream::connect(dead_end_address)
        })
    };

    let empty = GrpcTransport::with_connector(Vec::new(), connector.clone());
    assert!(matches!(empty, Err(SyncError::InvalidUri(_))), "{empty:?}");
    let servers = vec![
        "https://a.example".parse().unwrap(),
        "http://b.example:9067".parse().unwrap(),
    ];
    let plain = GrpcTransport::with_connector(servers, connector.clone());
    assert!(
        matches!(&plain, Err(SyncError::InvalidUri(reason)) if reason.contains("http://b.example:9067")),
        "{plain:?}"
    );

    let server: http::Uri = "https://indexer.example:443".parse().unwrap();
    let transport = GrpcTransport::with_connector(vec![server.clone()], connector).unwrap();
    for requests in 1..=2 {
        let status = transport.get_block(7).await.unwrap_err();
        assert_eq!(status.code(), tonic::Code::Unavailable, "{status:?}");
        let dialled = dialled.lock().unwrap().clone();
        assert_eq!(
            dialled,
            vec![server.clone(); requests],
            "one route per GetBlock"
        );
    }
}

struct Roots(std::collections::VecDeque<GetSubtreeRootsResponse>);

impl MessageStream<GetSubtreeRootsResponse> for Roots {
    async fn message(&mut self) -> Result<Option<GetSubtreeRootsResponse>, tonic::Status> {
        Ok(self.0.pop_front())
    }
}

/// Wallet holding 3 Orchard roots asks from index 3:
/// - roots 3 and 4 returned with their completing blocks; an empty stream = nothing new
/// - a stream from another index, a gap, a short root or a short block hash is refused at that root
#[tokio::test]
async fn subtree_roots_continue_the_held_ones_in_index_order() {
    const HELD: u32 = 3;
    let served = |index: u32| GetSubtreeRootsResponse {
        index,
        root: vec![index as u8; 32],
        completing_hash: vec![0xb0 + index as u8; 32],
        completing_height: 2_000_000 + u64::from(index),
    };
    let root = |index: u32| SubtreeRoot {
        root: [index as u8; 32],
        completing_height: BlockHeight::from(2_000_000 + index),
    };
    let cases = [
        (
            "next two roots",
            vec![served(3), served(4)],
            Ok(vec![root(3), root(4)]),
        ),
        ("nothing new", vec![], Ok(vec![])),
        (
            "starts below the held count",
            vec![served(0), served(1)],
            Err(0),
        ),
        ("gap", vec![served(3), served(5)], Err(5)),
        (
            "31-byte root",
            vec![
                served(3),
                GetSubtreeRootsResponse {
                    root: vec![4; 31],
                    ..served(4)
                },
            ],
            Err(4),
        ),
        (
            "empty block hash",
            vec![GetSubtreeRootsResponse {
                completing_hash: Vec::new(),
                ..served(3)
            }],
            Err(3),
        ),
    ];
    for (case, stream, expected) in cases {
        let roots = collect_subtree_roots(ShieldedPool::Orchard, HELD, Roots(stream.into()))
            .await
            .map_err(|error| match error {
                SyncError::InvalidSubtreeRoot {
                    pool: ShieldedPool::Orchard,
                    index,
                } => index,
                other => panic!("{case}: {other}"),
            });
        assert_eq!(roots, expected, "{case}");
    }
}

#[test]
fn block_range_requests_name_the_last_block_and_refuse_empty_ranges() {
    let reversed = std::ops::Range { start: 7, end: 5 };
    let requested = [3..5, 4..5, 5..5, 0..0, reversed].map(|heights| {
        compact_block_range_request(heights)
            .map(|request| (request.start_height, request.end_height))
            .map_err(|status| status.code())
    });
    assert_eq!(
        requested,
        [
            Ok((3, 4)),
            Ok((4, 4)),
            Err(tonic::Code::InvalidArgument),
            Err(tonic::Code::InvalidArgument),
            Err(tonic::Code::InvalidArgument),
        ]
    );
}

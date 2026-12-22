# zl-netutils

*Test counts reflect the `dev` branch and update on each push.*

![unit tests](https://img.shields.io/endpoint?url=https://gist.githubusercontent.com/zancas/56329b760b39044631c42c0b36dcb2e5/raw/unit.json)
![doc tests](https://img.shields.io/endpoint?url=https://gist.githubusercontent.com/zancas/56329b760b39044631c42c0b36dcb2e5/raw/doc.json)
![integration tests](https://img.shields.io/endpoint?url=https://gist.githubusercontent.com/zancas/56329b760b39044631c42c0b36dcb2e5/raw/integration.json)

A complete `Indexer` abstraction for communicating with Zcash chain indexers
(`zingod`).

## Organizing principle

This crate defines the **`Indexer` trait** -- the sole interface a Zcash
wallet or tool needs to query, sync, and broadcast against a chain indexer.
The trait is implementation-agnostic: production code uses the provided
`GrpcIndexer` (gRPC over tonic), while tests can supply a mock implementor
with no network dependency.

All proto types are generated at build time from the definitions of
[`zcash/lightwallet-protocol`](https://github.com/zcash/lightwallet-protocol),
copied unchanged into `proto/walletrpc` at commit `04ebce12` (`main` of
2026-12-14, after tag `v0.6.0`), and are public in the
`lightwallet_protocol` module. To move to a later protocol revision,
replace the two `.proto` files with those of its commit or tag.

## Usage

```rust
use std::time::Duration;

use zl_netutils::{GrpcIndexer, Indexer};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

let uri: http::Uri = "https://zec.global:443".parse()?;
let mut indexer = GrpcIndexer::new(uri).await?;

let info = indexer.get_lightd_info(REQUEST_TIMEOUT).await?;
let tip = indexer.get_latest_block(REQUEST_TIMEOUT).await?;
```

`GrpcIndexer::new` validates the URI and connects. The scheme must be `http`
or `https`, and the authority must be present. It returns
`Result<Self, GetClientError>`, so a `GrpcIndexer` always holds a channel.
`GrpcIndexer::new_lazy` validates the URI and connects on the first request.
`new_with_resolver` and `new_lazy_with_resolver` take a `dns::Resolver`.

Every method takes a `Duration` as its timeout, except the two that open a
stream with no natural end: `get_mempool_stream` and
`get_taddress_balance_stream`.

## The generated client

Code that needs a raw `CompactTxStreamerClient<Channel>` can obtain one:

```rust
let client = indexer.get_nakednet_client().await;
```

## Feature gates

All features are **off by default**.

| Feature | What it enables |
|---|---|
| `globally-public-transparent` | `TransparentIndexer` sub-trait: t-address balance, transaction history, and UTXO queries. Requires `tokio-stream`. |
| `ping-very-insecure` | `Indexer::ping()` method. Name mirrors the server-side `--ping-very-insecure` CLI flag. Testing only. |
| `nym` | `nym::NymClient`, the in-process Nym client (nym-sdk 4.0): TCP streams through public exits, which an `Uplink` uses for transmissions and HTTPS GETs. |
| `diag-serde` | Serialization of the `diag` types. |
| `experimental-testutils` | Never shipped. `time::test`, the temporal parameters that tests own, the localhost certificate, and the server stubs for mock indexers. |
| `experimental-nakednet` | Never shipped. A direct connection for a send from an access that runs no Nym client. |
| `experimental` | Never shipped. Both of the features above. |

## Error handling

A connection that cannot be made gives `GetClientError`. `InvalidScheme`,
`InvalidAuthority` and `NoIndexerUri` are deterministic. `Transport` may be
transient.

Every method of `Indexer` and of `TransparentIndexer` gives `tonic::Status`
as its error, with one exception. `send_transaction` gives
`SendTransactionError`, which has two variants:

- `Rejected(SendRejection)`: the indexer answered the send with a reply
  that holds a nonzero `error_code`. `SendRejection` has the fields `code`
  and `message`, which carry the `error_code` and the `error_message`.
- `Rpc(tonic::Status)`: the call ended in a gRPC status.

A call that passes its timeout gives a `tonic::Status` that holds
`TimeoutExpired` in its chain of sources.

## Building docs

Docs must be built with `--all-features` so intra-doc links to
feature-gated items resolve:

```sh
RUSTDOCFLAGS="-D warnings" cargo doc --all-features --document-private-items
```

## TLS

HTTPS connections use rustls with the webpki root certificates of the
`webpki-roots` crate. No system OpenSSL installation is required. A
connection is plaintext only for an `http://` URI, and never as a fallback.

## gRPC endpoint audit

The table shows each `CompactTxStreamer` RPC of `walletrpc/service.proto`
that the traits cover, and the method that calls it. The first fifteen
methods belong to `Indexer`, and the last six belong to `TransparentIndexer`.

| # | Proto RPC | Trait method | Output |
|---|---|---|---|
| 1 | `GetLightdInfo(Empty)` | `get_lightd_info` | `LightdInfo` |
| 2 | `GetStandardFee(Empty)` | `get_standard_fee` | `StandardFee` |
| 3 | `GetLatestBlock(ChainSpec)` | `get_latest_block` | `BlockId` |
| 4 | `SendTransaction(RawTransaction)` | `send_transaction` | `String` |
| 5 | `GetTreeState(BlockID)` | `get_tree_state` | `Self::TreeState` |
| 6 | `GetBlock(BlockID)` | `get_block` | `CompactBlock` |
| 7 | `GetBlockNullifiers(BlockID)` | `get_block_nullifiers` | `CompactBlock` |
| 8 | `GetBlockRange(BlockRange)` | `get_block_range` | `Streaming<CompactBlock>` |
| 9 | `GetBlockRangeNullifiers(BlockRange)` | `get_block_range_nullifiers` | `Streaming<CompactBlock>` |
| 10 | `GetTransaction(TxFilter)` | `get_transaction` | `RawTransaction` |
| 11 | `GetMempoolTx(GetMempoolTxRequest)` | `get_mempool_tx` | `Streaming<CompactTx>` |
| 12 | `GetMempoolStream(Empty)` | `get_mempool_stream` | `Streaming<RawTransaction>` |
| 13 | `GetLatestTreeState(Empty)` | `get_latest_tree_state` | `Self::TreeState` |
| 14 | `GetSubtreeRoots(GetSubtreeRootsArg)` | `get_subtree_roots` | `Streaming<SubtreeRoot>` |
| 15 | `Ping(Duration)` | `ping` | `PingResponse` |
| 16 | `GetTaddressTxids(TABF)` | `get_taddress_txids` | `Streaming<RawTransaction>` |
| 17 | `GetTaddressTransactions(TABF)` | `get_taddress_transactions` | `Streaming<RawTransaction>` |
| 18 | `GetTaddressBalance(AddressList)` | `get_taddress_balance` | `Balance` |
| 19 | `GetTaddressBalanceStream(stream Address)` | `get_taddress_balance_stream` | `Balance` |
| 20 | `GetAddressUtxos(GetAddressUtxosArg)` | `get_address_utxos` | `GetAddressUtxosReplyList` |
| 21 | `GetAddressUtxosStream(GetAddressUtxosArg)` | `get_address_utxos_stream` | `Streaming<GetAddressUtxosReply>` |

`TABF` is `TransparentAddressBlockFilter`. Three methods are deprecated:
`get_block_nullifiers`, `get_block_range_nullifiers` and
`get_taddress_txids`.

### Where a method differs from its RPC

| Trait method | What differs | Why |
|---|---|---|
| `get_lightd_info`, `get_standard_fee`, `get_mempool_stream`, `get_latest_tree_state` | The method hides the `Empty` argument. | A unit request adds no information. |
| `get_latest_block` | The method hides the `ChainSpec` argument. | The same reason. |
| `send_transaction` | The method gives the txid as a `String`, or a `SendTransactionError`. | The caller does not read the `SendResponse`. |
| `get_tree_state`, `get_latest_tree_state` | The output is the associated type `TreeState`. | The implementor chooses the vocabulary of its tree state. |
| `get_taddress_balance_stream` | The method takes a `Vec<Address>`. | The implementor makes the client stream. |
| `ping` | The argument is `ProtoDuration`. | The name does not collide with `std::time::Duration`. |

## License

[MIT](LICENSE-MIT)

# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Removed
- **Breaking:** the `ping-very-insecure` feature and the `Indexer::ping`
  method it compiled. No crate in the workspace enabled the feature, and the
  mobile app does not use it. A consumer that called `Indexer::ping` has no
  replacement.

### Added
- `NymClient::unary_json(server, method, request, timeout)`: any unary
  lightwallet-protocol method over a fresh Nym exit, proto3 JSON in and out,
  failing with `JsonCallError`. `timeout` bounds the whole call as given.
- **Breaking:** the `experimental` feature, which replaces
  `testutils`. It is never part of a shipped build. It exposes what
  `testutils` exposed. A consumer that enabled `testutils` must enable
  `experimental`.
- With the `experimental` feature, `SendRoute::Nakednet` exists, and an
  access started with that route runs no Nym client and sends a transaction
  over a direct connection. An access started with `SendRoute::Mixnet` runs a
  Nym client, as it does without the feature. Without the feature, every
  access runs a Nym client. A `GET` exists only on a `NymClient`, in every
  build.
- `Route<N>`, a send route that carries `N` on the mixnet: `Mixnet(N)`, or
  `Nakednet` in an `experimental` build. `Route::map` changes the
  carried value and keeps the route, `Route::mixnet` lends the value, and
  `Route::sends_over_nakednet` reports the route. The default is `Mixnet`
  with the default `N`.
- `SendRoute`, an alias of `Route<NymConfig>`: the route a caller chooses
  when it starts a `NetworkAccess`. `SendRoute::with_nym` returns the route
  with a new Nym configuration, and it returns a nakednet route unchanged.
  `NetworkAccess::sends_over_nakednet` reports the route of the access.
- `Transmitter`, the one value that sends a transaction, and
  `TransmitterRoute`, the route it sends over. `NetworkAccess::transmitter`
  makes one over the route the access was started with: through a Nym exit
  for `SendRoute::Mixnet`, direct for `SendRoute::Nakednet`. A
  `Transmitter` also asks the indexer for a transaction by id.
  `TransmitterRoute::Nakednet` exists only in a build with
  `experimental`, as `SendRoute::Nakednet` does.
  `TransmitterRoute::is_mixnet` reads the route in every build, so a
  dependent crate needs no feature gate to tell the two routes apart.
- `NetworkAccess::nym`, the Nym client that the access started, or `None`.
- `NymClient::transmitter`, `NymClient::get(url, limits)` and
  `NymClient::post(url, body, content_type, limits)`, which always use a Nym
  exit.
- `parse_send_response` is public.
- `NetworkAccess`: `start(route)`, `grpc(uri)`, `transmitter(uri)`, `nym()`,
  `status()`, `os_reported_change()`, `shutdown()`. One per session, any
  number of servers, one Nym client.
- `uplink::HttpLimits { timeout, max_headers, max_body }`: the caller's bounds on a
  `get`/`post`, taken as given. `uplink::HttpError` names each failure
  (`BodyTooLarge`, `Deadline`, `SenderExposed`, ...).
- Attributed status: `PathStatus` on `NetworkAccess::status`, `ServerStatus`
  on `IndexerChannel::status`; `UplinkStatus::of` joins them into one label.
- `nym::NymClient` (`nym` feature), an in-process nym-sdk 4.0 client that
  restarts itself and publishes a `NymStatus`. `Ready` means a self-ping
  crossed the mixnet and returned. No key is written to disk.

### Changed
- **Breaking:** `NymClient::get(url, headers, limits)` and
  `NymClient::post(url, headers, body, limits)` take the caller's request
  headers as an `http::HeaderMap`. The `content_type` argument of `post` is
  gone: a caller that sends a body passes `content-type` in `headers`.
- **Breaking:** `uplink::HttpResponse` carries `headers`, every response
  header as the host sent it.
- **Breaking:** `HttpLimits` has a new field, `max_headers`: the caller's bound
  on the bytes of the response header names and values. A response over it
  fails with the new `HttpError::HeadersTooLarge { limit, status }` before the
  body is read. The HTTP library refuses a larger header block first, as
  `HttpError::Lost`: over about 400 kB on HTTP/1.1 and over 16 kB on HTTP/2.
- A response that declares a `Content-Length` over `HttpLimits::max_body`
  fails with `HttpError::BodyTooLarge` before the body is read. The count of
  the bytes that arrive still applies. A response that has ended when its
  headers arrive, such as a `304 Not Modified`, is returned whatever length
  it declares.
- **Breaking:** `HttpError::HeadersTooLarge` and `HttpError::BodyTooLarge`
  are struct variants, `{ limit, status }`. `status` is the status of the
  response that was refused. Both arrive after the host has answered, and
  `Lost` and `Deadline` can arrive after the host has acted, so a caller
  repeats only an idempotent request after any of the four. Only `NotHttps`,
  `SenderExposed` and `Unreached` mean that nothing was sent.
- **Breaking:** `HttpError::Request` is gone. A request is built from parts
  that are already valid, so that failure cannot occur.
- **Breaking:** `HttpError::ContentLengthMismatch { declared, actual }` is a
  new variant. A request whose `Content-Length` header is not the byte count
  of its body is refused before anything is sent. `declared` is `None` when
  the header is not a plain number. A request with no `Content-Length`, or
  with the true count, is sent as the caller wrote it.
- zingolib inspects no other request header and refuses none by name. The
  caller owns three duties. A header that names the device, such as
  `Forwarded`, `Via`, `X-Forwarded-For` or `X-Real-IP`, reaches the host and
  tells it the address the mixnet hides: never pass one. A `Host` header can
  contradict the URL: never pass one. A `Connection`, `Transfer-Encoding` or
  other hop-by-hop header can contradict the framing of the request: never
  pass one.
- Privacy of request headers. zingolib adds no header, stores no header
  between calls, and follows no redirect, so a header reaches only the host of
  the URL. The exit sees the request's encrypted length, which grows with the
  headers. A header whose value is the same on every call lets the host link
  those calls across fresh exits: a key shared by every user of an app narrows
  the caller to that app, and a value unique to an install or a user is a
  lasting pseudonym. A `Cookie` or an `If-None-Match` that the caller sends
  back links calls the same way. zingolib reads no header name, so a caller
  must not put the device's address in any header.
- Request and response header values are marked sensitive, so the `Debug`
  output of a header map shows no value.
- The `nym` feature builds on Nym 4.0.0 with aws-lc-rs and no longer links
  `ring`.
- Indexer sockets set TCP keepalive and `TCP_USER_TIMEOUT`, so the kernel
  drops a half-open connection within about 30 seconds.
- BREAKING: `PathStatus` is the OS's report only: `Unknown`, `Down`, `Up`.
  `Down` = no address; an address with no default route read = `Unknown`.
- BREAKING: speed is each server's median answer time,
  `ServerStatus::Answering { answer }`; `Overloaded` only when the server
  says so. `ServerRecorder::new` is now `default()`.
- Nym is `Ready` after two self-pings in a row back within 10 s; a later one
  shows `Stalled`. Only two not back within 30 s replace the client, so a slow
  link no longer restarts it.
- Each Nym start that times out gives the next one 60 s more, up to 180 s.
- Nym client tuning: loop cover 1/s (default 5/s), ack wait 6 s (default
  1.5 s), at most 10 resends per packet (default: forever).
- BREAKING: `Indexer` and `TransparentIndexer` return `IndexerError`
  (`Unreached`, `Lost`, `Deadline`, `Answered`), and streams come back as
  `IndexerStream`. A stream cut before the server's `grpc-status` is `Lost`
  (it never ends cleanly). `Streaming` and `TimeoutExpired` are no longer
  re-exported.
- BREAKING: `SendTransactionError::Rpc` is `Failed(IndexerError)`;
  `GetClientError::Unreachable` is `ProbeFailed(IndexerError)`;
  `HttpError::Fetch`/`Body` are `Unreached` (nothing sent) / `Lost`.
- BREAKING: `NymConfig.request_timing`: `RequestTiming::Hidden` (default,
  constant-rate sending hides when the wallet talks) or `Immediate`. On a
  slow link Nym stretches `Hidden`'s rate itself: the gateway socket's send
  buffer is held at 64 KiB so Nym sees the link (not on Windows). Three
  of the last 8 self-pings late or lost restart it at the slow rate (160 ms
  per packet, from 20), shown as `Starting`; the fast rate is tried again
  after 10 min, doubled per slowdown. It never falls back to `Immediate`.
- Routed waits follow the client's round trip (4 × median self-ping, 10–30 s):
  an exit's first reply, dial attempts, the whole connect, and each RPC (a
  caller's shorter deadline raised to 3 round trips). BREAKING:
  `time::EXIT_FIRST_REPLY_DEADLINE` removed.
- A mixnet stream keeps its one exit: an exit that refuses, stays silent, or
  leaves a reply gap fails the stream (`ExitError::Exit(ExitFailure)`), and the
  indexer dial or the caller tries again on a fresh exit.
- Every Nym start uses the cached directory while its rotation is valid, even
  after a failed start (the client refreshes its topology from nym-api).
- The Nym client routes only through gateways at 95% performance or more (nym
  default 50% admitted lossy gateways that stalled a fresh client).
- An OS path change redials `grpc` channels and restarts the Nym client at
  once; with no network the client waits for one instead of retrying.

### Deprecated

### Removed
- BREAKING: the `nym` feature. Every build compiles the in-process Nym
  client and its `nym-sdk` dependencies. The `nym` module, `NymClient`,
  `NymConfig` and `NymStatus` exist in every build. The uninhabited
  `NymConfig`, `NymClient` and `NymStatus` of a build without the feature
  are gone. A consumer that named the feature must drop it.
- BREAKING: `time::NYM_EPOCH`, and `time::test`'s `SETTLE_POLL_INTERVAL`,
  `MEMPOOL_INGEST_BOUND`, `MEMPOOL_STREAM_BOUND` and `SIMULATED_TRANSMIT`:
  nothing used them.
- BREAKING: `Indexer::send_transaction`. Send with a `Transmitter`.
- BREAKING: `NetworkAccess::nym_grpc`. Use `NetworkAccess::transmitter`.
- BREAKING: `NetworkAccess::get` and `HttpGetError::SenderExposed`. Call
  `NymClient::get` on `NetworkAccess::nym`, so no `GET` can be written
  without a Nym client.
- BREAKING: `GrpcIndexer::get_nakednet_client`. `IndexerChannel` is no longer
  a `tower::Service`, so no generated client can be built over one.
- BREAKING: `GrpcIndexer::{new, new_with_resolver, new_lazy,
  new_lazy_with_resolver, over_nym}`. Use `GrpcIndexer::over_channel` with
  a channel from `NetworkAccess` or `indexer_channel`.
- BREAKING: the Nym proxy stack: the `nym-proxy` binary, `NymProxy`,
  `Socks5Indexer`, `ConduitDial`, `ProxyHosting`, the `exit`, `provider` and
  `arm_race` modules, the `socks5-transmit` and `socks5-fetch` features, and
  the `zingolib-nym-proxy-ffi` crate.
- BREAKING: `diag::NetOpStage::{ProxyLaunch, LocalProxyConnect, SocksHandshake}`.
- BREAKING: the reference dials to 1.1.1.1 and 8.8.8.8, with `PathRecorder`,
  `PathChange`, `PathObservations`, `UplinkStatus::Intermittent` and
  `NymClient::{start, network_changed}` (`NetworkAccess` starts the client).

### Fixed
- `NymClient::get` / `post`: an exit that stays silent, refuses or closes before
  the request is sent is replaced by a fresh one within `limits.timeout`, as
  routed gRPC dials already were. The request is still sent at most once.
- Nym exits are only nodes that run a network requester (`declared_role.exit_nr`):
  mixnodes and entry-only gateways, about 1 in 10 of the list, never answered.
- A Nym start after a network change no longer hangs about 30 s on a nym-api
  socket from the old network: each start gets its own nym-api client and
  DNS resolver, used by the mixnet client too, with 3 retries.
- `grpc` channels resolve names on the current network: `NetworkAccess`
  rebuilds its encrypted resolver on each OS-reported change.

## [8.0.0] - 2026-12-17

### Added
- The `wire` module. The trait `wire::Vocabulary` names the type a consumer
  receives for a reply, and one total function maps the generated reply to
  that type. Its first reply is the tree state. `wire::Generated` is the
  vocabulary that returns each generated type unchanged. `GrpcIndexer` takes
  a vocabulary as a type parameter, which defaults to `wire::Generated`.
  `GrpcIndexer::with_vocabulary` returns the same connection with another
  vocabulary.
- `ConduitDial::fetch_response`, under the `socks5-fetch` feature, GETs a
  URL through the conduit and returns `socks5_fetch::HttpResponse`: the HTTP
  status code and the body as text. Every status is a response. A body over
  the caller's limit is `socks5_fetch::HttpResponseError::BodyTooLarge`, and
  a request that fails at a typed stage is `Transport`.
- `NetworkAccess`, the wallet's access to the network as a type: the
  Session Indexer URI (zingo-adrs zingolib/0063) a session attaches to
  as `indexer_uri`, beside `indexer`, the live `GrpcIndexer`, which is
  `Some` only while online. `offline(uri)` holds a URI without dialing,
  `online(uri)` dials it, `go_online` dials the held `indexer_uri` and
  returns it, `go_offline` drops `indexer` and keeps `indexer_uri`,
  `connect_to` and `connect_to_lazy` replace both together, and
  `is_online`, `indexer_uri`, `indexer` and `connected` read them.
  `indexer_uri` and `indexer` change only together, and a failed dial
  changes nothing.
- `GetClientError::NoIndexerUri`, the refusal when a `NetworkAccess` that
  holds no URI is asked to go online.
- `TESTNET_DEFAULT_INDEXER`, `https://testnet.zec.rocks:443`: testnet's
  Default Indexer, a zec.rocks host allowed until a zingolabs testnet host
  exists (zingo-adrs zingolib/0063, amended 2026-11-06).
- The `diag` module, the network failure taxonomy: `NetOpStage`,
  `NetOpFailure` and `chain_texts`, moved from the `zl-net-diag` crate
  (released as `zingo-net-diag` 0.1.0), which no longer exists. It is
  compiled in every build, and the `diag-serde` feature derives serde's
  `Serialize` and `Deserialize` on the two types.
- `Indexer::get_standard_fee` and `Socks5Indexer::get_standard_fee`, the
  `GetStandardFee` RPC beside `get_lightd_info` on both transport routes.
  It returns the backend's `StandardFee`: the ZIP 317 marginal fee,
  zatoshis per logical action, the backend's `getstandardfee` RPC reports,
  with the fee-estimator version. Backends predating the RPC answer
  `Unimplemented`. The trait method is new and required, so out-of-tree
  `Indexer` implementors must add it.
- The `dns` module. `dns::lookup(host)` resolves a host name over
  DNS-over-HTTPS and DNS-over-TLS alone, against Cloudflare and Quad9 dialed
  by IP address, with one answer cache shared by the process. It never asks
  the system resolver and has no plaintext fallback. IP literals, `localhost`
  and hosts-file names answer without a query. `dns::hyper_resolver(resolver)`
  is the lookup as a hyper resolver. `dns::EncryptedResolver`, under the
  `socks5-fetch` feature, is the encrypted lookup as a reqwest resolver.
- `dns::Resolver`, with the variants `Encrypted` and `System`. `Encrypted` is
  the default. `System` is an opt-in that sends a lookup to the operating
  system's resolver, as plaintext DNS, so that a host name only the local
  network can answer resolves. `dns::lookup_through(resolver, host)` looks a
  name up through either. `GrpcIndexer::new_with_resolver` and
  `GrpcIndexer::new_lazy_with_resolver` take the resolver for one indexer
  connection; `GrpcIndexer::new` and `GrpcIndexer::new_lazy` keep `Encrypted`.
- `request` module: `block_id`, `block_range` and `tx_filter` build the
  three requests that a caller made as struct literals.
- `NymProxy::bind(exit_node)` connects a proxy to one Exit Node, bounded
  by `time::PER_ATTEMPT_CONNECT_TIMEOUT`. A bind that fails returns
  `NymProxyError::ExitNodeBind`, which carries one `diag::NetOpFailure`:
  the stage, the shortened Exit Node name and the cause chain. An identity
  that is not a Nym address returns the new
  `NymProxyError::MalformedExitNode` before any network use.

### Changed
- **Breaking:** `lightwallet_protocol` is a module of this crate, generated
  at build time from the `.proto` files of `zcash/lightwallet-protocol`
  in `proto/walletrpc`, taken at commit `04ebce12`: `main` after v0.6.0,
  with the post-quantum transparent messages (`CompactPqTxOut`,
  `CompactTx.pq_vin` and `pq_vout`, `PoolType::PqTransparent`,
  `LightdInfo.pq_transparent_support` and `pq_compact_support`,
  `PqOutputData`, `GetAddressUtxosReply.pq`). It was a re-export of the
  `lightwallet-protocol` crate, which this crate no longer depends on. The
  same files produced that crate's code, so every message, the client and
  their paths are unchanged, except that the nested path
  `lightwallet_protocol::cash::z::wallet::sdk::rpc` is gone. The server
  items `CompactTxStreamer` and `CompactTxStreamerServer` exist only under
  the `testutils` feature. The build needs no `protoc`.
- The `nym` feature builds on the Nym 3.0.1 release. `nym-sdk` and its
  thirteen pinned sibling crates move from 1.21.6 to 3.0.1. No public
  item of this crate changes.
- `time::SENTINEL_BUDGET` falls from 3500 milliseconds to 2555. The
  `birth-trial` workbench tool measured 130 births against mainnet on
  2026-12-02, in four runs. The 123 Sentinel round trips averaged 1043
  milliseconds with a standard deviation of 378, and the slowest took
  2455. The budget is the mean plus four deviations, with no rounding.
  The new constants `time::OBSERVED_SENTINEL_MEAN`,
  `time::OBSERVED_SENTINEL_DEVIATION` and `time::SENTINEL_DEVIATIONS`
  record the measurement.
- `time::OBSERVED_ANNOUNCEMENT_MEAN` is 5142 milliseconds, and
  `time::OBSERVED_ANNOUNCEMENT_DEVIATION` is 516, from the same births
  over 128 announcements. `time::EXIT_ANNOUNCEMENT_GRACE` rises from 7000
  milliseconds to 7206, which is the mean plus four deviations, with no
  rounding. The slowest announcement took 6805 milliseconds.
- `time::SPEED_ACQUISITION_DEADLINE` falls from 105 seconds to 72.06. It
  counts ten births, each one grace long, and no longer adds a Sentinel
  budget to each.
- BREAKING: `Indexer::send_transaction` gives the new
  `SendTransactionError`, where it gave `tonic::Status`. The variant
  `Rejected` holds a `SendRejection`. Its fields `code` and `message`
  carry the `error_code` and the `error_message` of a reply that refuses
  the transaction. The variant `Rpc` holds the `tonic::Status` of a call
  that ended in a gRPC status. A refusal that an indexer sends as a gRPC
  status is an `Rpc`. `tonic::Status::from` gives the status that the
  method gave before.
- BREAKING: `Indexer` has the associated type `TreeState`.
  `get_tree_state` and `get_latest_tree_state` return it in place of
  `lightwallet_protocol::TreeState`. An out-of-tree `Indexer` implementor
  must name the type.
- Every host name netutils dials directly resolves through `dns`: the
  `GrpcIndexer` connection and the untunneled `socks5_fetch` request.
  Neither sends a plaintext DNS query, where both asked the operating
  system's resolver before. Requests through the SOCKS5 conduit still
  resolve at the exit. The crate depends on `hickory-resolver`.
- BREAKING: a host name that only the local network can answer no longer
  resolves. A LAN name, an mDNS `.local` name, a Tailscale MagicDNS name and
  a Docker Compose service name all went to the operating system's resolver
  before; each now goes to Cloudflare and Quad9, which answer that the name
  is absent. Dial such an indexer by IP address, give the name an entry in
  the hosts file, or build its `GrpcIndexer` with `dns::Resolver::System`.
- BREAKING: the package is `zl-netutils` and its library
  `zl_netutils`, renamed from `zingo-netutils` and `zingo_netutils`.
- BREAKING: `GrpcIndexer::get_clear_net_client` is renamed
  `GrpcIndexer::get_nakednet_client`.
- BREAKING: `default_indexer` returns `http::Uri` in place of
  `Option<http::Uri>`, since every `IndexerChain` now has a Default Indexer.
- BREAKING: `GrpcIndexer` no longer carries the URI it was dialed from, so
  `GrpcIndexer::uri` is removed. The value is connected by construction and
  holds the live client alone; the URI lives in the `NetworkAccess` beside
  it.
- `GrpcIndexer` now connects to IPv6 literal hosts (`https://[::1]:9067`).
- BREAKING: `NymProxy::discover_exit_nodes` returns `Vec<exit::ExitNodeId>`
  in place of `Vec<String>`, and `NymProxy::exit_node` returns
  `&exit::ExitNodeId` in place of `&str`. Each identity renders as the
  address the string held.
- BREAKING: `exit::NodeHealthIndex` holds convictions only. `convict` and
  `convicted` replace `remember`, `epoch_proven`, `epoch_failed` and
  `proven_until`, on `exit::ExitPool` too. A conviction lasts one
  `time::NYM_EPOCH`.
- `exit::ExitPool::draw_exit` draws uniformly from the Exit Nodes that are
  neither issued nor convicted, where it preferred proven nodes. It draws
  a convicted node only when no other unissued node is left.
- BREAKING: `provider::ProxyHosting::start_transport` and
  `provider::HostedProvider::start_transport` take one `&ExitNodeId` in
  place of a slice. A host binds the one Exit Node it is given.
- BREAKING: the `nym-proxy` binary takes exactly one `--exit <identity>`.
  It refuses a spawn that names no exit, where it drew its own, and a
  spawn that names two, where it raced them. `--discover` is unchanged. Its
  status narration is the one line `binding the drawn exit`.

### Removed
- BREAKING: every `NymProxy` constructor but `NymProxy::bind`:
  `start`, `start_observed`, `start_over`, `start_over_observed`,
  `start_with_exit_node` and `start_with_config`. A proxy binds one Exit
  Node that its caller names, and it races nothing. Pass `NymProxy::bind`
  an identity that `NymProxy::discover_exit_nodes` returned.
- BREAKING: `NymProxy::reconnect` and `NymProxy::reconnect_observed`. A
  caller that wants another Exit Node disconnects and binds a new proxy.
- BREAKING: `BootstrapEvent`, the `arm_race` module, `time::HEDGE_INTERVAL`
  and `time::test::PLANNER_HEDGE`, which served the race.
- BREAKING: `NymProxyError::AttemptsExhausted`.
  `NymProxyError::ExitNodeBind` replaces it.
- BREAKING: `exit::ExitNodeHealthVerdict` and `exit::Observation`. No
  record says that an Exit Node is proven.

### Fixed
- Exit Node discovery admits only nodes that declare the exit role with a
  network requester. Every node publishes a network requester address, so
  discovery formerly admitted nodes that declare only mixing or entry, and
  those nodes carry no exit traffic.
- `GrpcIndexer` no longer resumes TLS sessions to prevent server from
  fingerprinting across a wifi->cellular ip switch

## [7.0.0] - 2026-10-27

### Added
- `default_indexer`, the Default Indexer per chain: `default_indexer(chain)`
  answers the zingolabs endpoint a session attaches to when the consumer
  goes online without naming one, `MAINNET_DEFAULT_INDEXER`
  (`https://zec.global:443`) for mainnet and nothing for
  testnet until a zingolabs testnet host exists (zingo-adrs zingolib/0063).

### Changed

- BREAKING: `IndexerChain` lives in `default_indexer`, the table of Default
  Indexers keyed by chain, now that the census module it partitioned is gone
  (zingo-adrs zingolib/0063).
- `Indexer::get_mempool_stream` takes no timeout. The stream is a
  subscription the server ends at the next block, so a call deadline only
  ever cut it short. `GrpcIndexer` sends no `grpc-timeout` on it, and the
  connection it opens on stays bounded by `time::INDEXER_CONNECT_TIMEOUT`.
- The crate, its verifier shim and the proxy crate are members of the root
  workspace, which holds one lockfile for the wallet and nym stacks; the
  crate's own workspace and lockfile are gone (zingo-adrs zingolib/0011,
  amended 2026-10-21). Members consume the crate with `nym` off; only the
  proxy crate turns it on.
- `time::HEAVY_UNARY_TIMEOUT` is `time::FINITE_STREAM_TIMEOUT`, 120 s in
  place of 20 s. Every caller was a finite server stream (a block range,
  the subtree roots, a transparent address's transactions) and the bound
  covers the whole download, which the old value cut short on a slow
  server or link. A stall between messages is still caught by
  `time::STREAM_MSG_TIMEOUT`.

### Removed

- BREAKING: the `indexers` module: the census `Indexer`, `INDEXERS`, the
  uptime leaderboard `MOST_UP_INDEXER_URIS`, `active`, `mixnet_eligible`,
  and `Indexer::operator`. A session attaches to one indexer, the chain's
  Default Indexer or the one the consumer names, so no table of foreign
  endpoints remains to draw from (zingo-adrs zingolib/0063).
- BREAKING: `time::SERVER_RANKING_TIMEOUT`, which only the retired
  nakednet server-selection probe read.
- BREAKING: `live_indexer_discovery` and the `live-indexer-discovery` bin. The
  over-mixnet census survey retired with zingo-adrs zingolib/0063.
- BREAKING: `indexers::MIXNET_HEALTH_INDEXER`. The attach readiness round trip reaches
  the Session Indexer, not a census member.
- BREAKING: `time::TRANSMISSION_HEDGE_INTERVAL`. The send's hedged race across
  Destinations retired with zingo-adrs zingolib/0063.
- `time::test::WALLET_RECORD_LAG_BOUND`, behind `testutils`. The live test
  that bounded the sender's wallet record reaching the mempool retired
  with the regtest removal, and no other test enforced the bound.

## [6.0.0] - 2026-10-15

### Added

- The crate re-exports tonic's `TimeoutExpired` beside `Status`, the marker
  tonic leaves in a status's source chain when the client's own request
  deadline fired, so a consumer tells a timed-out request apart from a
  verdict the indexer returned.
- `test_tls`, behind `testutils`: the committed localhost certificate and
  key. A `Socks5Indexer` in a `testutils` build also trusts that
  certificate, so a test can serve a Destination over TLS behind a loopback
  SOCKS5 relay and run the real tunneled path offline. A build without
  `testutils` trusts the webpki roots alone, as before.

- `nym_proxy::BootstrapEvent` and the observed lifecycle entries
  `NymProxy::start_observed`, `NymProxy::start_over_observed`, and
  `NymProxy::reconnect_observed`: every acquisition race — the first
  bootstrap and each reconnect after a proxy death — reports its steps as
  typed events naming the Exit Node each concerns, while `start`,
  `start_over`, and `reconnect` remain thin silent renderings over the same
  path, so the two narrations cannot drift. `PullFailed` carries the pull's
  whole typed `zingo_net_diag::NetOpFailure` — the stage, the target, and
  the cause chain — rather than a line rendered for a human, so a
  diagnostics surface renders structure instead of parsing prose.
- The `socks5-fetch` feature and the `socks5_fetch` module: one HTTP request
  carried through a conduit, classified into a typed `zingo_net_diag`
  failure. `ConduitDial::fetch_text` is the entry, and it is the first
  operation a conduit performs rather than describes, so a caller reaches the
  wire by holding the guard instead of by reading an address out of it.
- The classification table's fabricated-input tests, which `docs/agents/net-diag-design.md`
  has mandated since the table was written and which nothing had ever
  supplied. One case reaches each stage the table can produce, and two more
  pin where the implementation diverges from the design's rows: the TLS arm
  fires on chain text without the `is_connect()` conjunct the design
  requires, and it outranks `is_status()`, so a status error whose chain
  names a certificate never reaches `RemoteHttp`.
- `provider::HostedProvider::rotation_verdict`: the host's answer on
  spending a rotation's bootstrap now, reaching the wallet through the
  provider so the host itself stays below the seam.
- `time::CONDUIT_DRAIN_BUDGET` and `time::CONDUIT_DRAIN_POLL`: how long a
  superseded conduit may hold its transport open for work already dialed
  through it, and how often that work is rechecked. The budget is
  `MIGRATION_SUBMIT_TIMEOUT`, the longest bounded operation that work can
  be, so a guard outliving it is a leak rather than slow work.
- `conduit::ConduitDial` and `conduit::ConduitState`: a conduit counts its
  outstanding uses, so a superseded transport retires the moment its work
  drains rather than after a guessed interval (ADR 0048). `ConduitState`
  orders `Serving`, `Superseded`, `Retired`, which is the order a conduit's
  life runs in, and it is derived from the count so retirement cannot be
  claimed while work is outstanding.
- `provider::RotationVerdict` and `ProxyHosting::rotation_verdict`: the
  resource-constrained rotation policy a platform states, since only it sees
  the battery, the foreground state, and the radio (ADR 0048).
  `provider::rotation_interval` draws the randomised cadence, and
  `time::CLIENT_ROTATION_MIN` and `time::CLIENT_ROTATION_MAX` bound it.
- `provider::ProxyHosting`, `provider::HostedProvider`,
  `provider::HostedTransport`, and `provider::HostRefusal`: the mixnet
  provider a platform host supplies, moved down from zingolib (ADR 0046).
  `HostedProvider` holds the supplied host, so the dynamic dispatch a
  host requires stays below the seam and the wallet names a concrete
  type. The provider names no async runtime: its methods block, and a
  caller on a runtime hands them to a blocking thread.
- `conduit::MixnetConduit`: what a wallet holds when it has somewhere to
  send mixnet traffic, asked for by role (ADR 0046). It replaces
  zingolib's `SlotTunnel`, which it also retires the term "tunnel" with.
  Its address accessor stays public until the dialers that take a bare
  `SocketAddr` accept a conduit instead.
- `exit::ExitNodeId` and the Exit Pool, moved from zingolib so the wallet
  crate stops owning Nym's vocabulary (ADR 0046).
- `time::NYM_EPOCH`: one Nym network epoch, the hourly topology rotation
  that bounds how long an observation about an Exit Node stays meaningful.
- `time::OBSERVED_ANNOUNCEMENT_MEAN`, `time::OBSERVED_ANNOUNCEMENT_DEVIATION`,
  and `time::ANNOUNCEMENT_DEVIATIONS`: the measured exit-announcement
  latency the readiness grace is now derived from.

- `sentinel` module (with the `socks5-transmit` feature): `probe_sentinel`
  carries an ordinary DNS lookup of a constant name to a reliable public
  resolver through a SOCKS5 tunnel, and reports `ExitEvidence` — whether the
  bound Exit Node carried a round trip at all. A survey uses it to tell an
  exit that carries nothing from indexers that will not answer; binding an
  exit proves neither, because the mixnet client reports success against a
  dead exit. `time::SENTINEL_BUDGET` bounds the probe.

- `Socks5Indexer::get_latest_block`: the `GetLatestBlock` tip fetch through
  the local SOCKS5 proxy, the lightest liveness probe an indexer answers,
  used by the attach readiness round trip and by live-indexer discovery.
- `time::TRANSMISSION_HEDGE_INTERVAL` names the send escalation's
  silence interval, derived as `PER_ATTEMPT_CONNECT_TIMEOUT +
  MIXNET_ROUND_TRIP_BOUND` so a responsive Destination's confirmed
  delivery beats the first hedge (ADR 0040).

### Changed

- BREAKING: `rand` 0.10. `provider::rotation_interval` takes a `rand` 0.10
  generator, and the exit tiers shuffle with the thread-local generator
  where they drew `rand::rngs::OsRng`, a type `rand` 0.10 removed.
- `lightwallet-protocol` moves from 0.3.0 to 0.4.0, whose committed
  bindings carry the Ironwood proto fields.
- `time::MEMPOOL_DRAIN_SETTLE` is raised from 200 ms to 750 ms, and
  `time::MEMPOOL_DRAIN_CEILING` from 1 s to 1.5 s to keep the settle window
  inside it. zaino polls the validator's mempool every 500 ms by default, so
  a 200 ms window let a sync session end before a transaction the validator
  had just accepted was streamed to the wallet, leaving it in `Transmitted`
  status until the next session.
- `socks5_fetch::fetch_text_untunneled` no longer sits behind the
  `testutils` feature. It carries the nakednet price fetch a switched-off
  Mixnet Mode consents to (ADR 0011, amendment 2026-08-26), where it used
  to serve tests alone.
- The `socks5-fetch` feature enables neither reqwest's `cookies` nor its
  `json`. A price leg is a single stateless GET against a public quote
  endpoint, so there is no session for a cookie jar to carry, and the fetch
  reads the body as text and hands it to the source's own parser, so it never
  touches reqwest's json surface. Both features came across with the fetch
  when it moved out of zingo-price, where they had been inherited rather than
  chosen. Dropping them takes `cookie`, `cookie_store`, `psl-types`,
  `publicsuffix`, and `time-macros` out of the wallet workspace's graph
  entirely, and leaves this crate's own standalone lockfile gaining `reqwest`
  alone where it had gained seven packages.
- BREAKING: `provider::RotationVerdict` gains a `Never` variant, which a
  platform answers when rotation is ruled out for the session's whole life
  rather than merely postponed. `Defer` used to carry both meanings, so a
  desktop that will never rotate had to say so by repeating a ten-minute
  deferral forever; the wallet now retires its rotation watchdog instead of
  parking it on a cadence whose answer cannot change.

- BREAKING: `conduit::MixnetConduit` is no longer `Copy`, and its `socks5`
  accessor is gone. Dialing takes a `ConduitDial` guard from `dial()`, whose
  `socks5` is the only way to reach the address, so a use cannot be made
  without being counted (ADR 0047, ADR 0048).
- `time::EXIT_ANNOUNCEMENT_GRACE` falls from 25 seconds to 7. It was one
  connect attempt plus a hedge interval, a bound chosen without measurement.
  The `birth-trial` workbench tool measured thirty pinned births against
  mainnet on 2026-08-18 and found announcement latency averaging 4637
  milliseconds with a standard deviation of 549, and a slowest sample of
  5604. Seven seconds is the four-deviation figure rounded up to a whole
  second. `time::SPEED_ACQUISITION_DEADLINE` derives from the grace and so
  falls with it, from 285 seconds to 105.

- `time::PROGRESS_HEARTBEAT_INTERVAL` settles on a ten-second cadence. The
  two-second value was a temporary diagnostic aid for the silent-phase
  reports, and its narration crowded the interactive session it served.
- BREAKING: an acquisition's clutch grows from three Exit Node reservations
  to four, and a racing arm now wins by carrying a round trip rather than by
  binding a socket. Building a mixnet client never contacts the exit, so a
  dead exit won the race as readily as a live one. Under the speed priority
  each arm carries a Sentinel round trip before it can win, and an arm
  whose exit stays silent loses the race.

- BREAKING: the free functions `send_transaction_via_socks5`,
  `get_lightd_info_via_socks5`, and `transaction_known_via_socks5` are
  replaced by the `Socks5Indexer` struct. `Socks5Indexer::new` groups
  the proxy address, the indexer URI, and the round-trip bound once,
  and the methods `send_transaction`, `get_lightd_info`, and
  `transaction_known` run the operations through one private
  dial-and-bound pipeline. Every operation still opens its own SOCKS5
  tunnel.
- BREAKING: `NymProxy::socks5_addr` returns a `std::net::SocketAddr`
  instead of a `String`. The proxy announces the loopback address it
  bound, so a caller dials the typed address it is handed and never
  parses one out of text.

- BREAKING: `send_transaction_via_socks5`, `get_lightd_info_via_socks5`,
  and `transaction_known_via_socks5` take the SOCKS5 proxy address as a
  `std::net::SocketAddr` instead of a `&str`. The one dial-string
  rendering now happens inside the connector, so callers pass the typed
  address they already hold and never render it.

- BREAKING: the `arm_race` planner speaks ADR 0035's pull vocabulary.
  `PullFailure` (was `ArmFailure`) carries an `arm` field (was
  `candidate`), `RaceEvent::PullFailed` replaces `RaceEvent::ArmFailed`,
  `RaceAction::Launch`'s field is `arm`, and
  `RaceAction::SetHedgeTimer` replaces `RaceAction::ArmHedgeTimer`
  (whose "arm" was the verb, colliding with the bandit noun).
  `RaceState::new` names its first parameter `arms`.
- BREAKING: an acquisition races a Clutch the parent draws, never a crawl
  it filters itself. `NymProxy::start_over` replaces
  `start_with_progress` and takes the drawn exits; `NymProxy::start`
  draws its own for a standalone run. The proxy binary takes repeated
  `--exit <identity>` arguments in place of `--exclude-exit`, and gains
  `--discover`, which prints the directory's Exit Nodes and exits — the
  parent's one window onto a population it cannot query itself.
  `MAX_EXIT_NODE_ATTEMPTS` and `NymProxyError::AllExitsExcluded` are
  removed, the clutch being the race's whole width.
- BREAKING: the census has no default server. `DEFAULT_INDEXER_URI`,
  `DEFAULT_INDEXER_URI_TESTNET`, the `Indexer::default` field, and
  `default_uri` are removed; a session either pins a server explicitly
  or lets the Server-Selection Sweep select one.
- BREAKING: the spawned binary's health gate is deleted. The bound Exit
  Node and the SOCKS5 address are announced at bind time, end-to-end
  verification belongs to the session's sweep, and `MIXNET_HEALTH_DRAWS`
  and `indexers::MIXNET_HEALTH_INDEXER` are removed.
- BREAKING: the periodic probe convention is retired. Attach readiness
  and the recurring check are loopback dials only; the timing constants
  rename accordingly: `LISTENER_MONITOR_INTERVAL` (was
  `LIVENESS_PROBE_INTERVAL`), `ATTACH_WATCHDOG_INTERVAL` (was
  `ATTACH_PROBE_INTERVAL`), and `ATTACH_LISTENER_RETRY_PAUSE` (was
  `ATTACH_HEALTH_RETRY_PAUSE`), and `ATTACH_READINESS_BUDGET` retunes
  from 61 s to 11 s.
- BREAKING: the Exit Node vocabulary replaces "provider" throughout the
  proxy API (ADR 0038's glossary; "provider" is Loopix's word for the
  gateway role, a false friend). `NymProxy::exit_node`,
  `NymProxy::start_with_exit_node`, and `NymProxy::discover_exit_nodes`
  replace `exit_provider`, `start_with_provider`, and
  `discover_exit_providers`. `NymProxyError::NoExitNode` replaces
  `NoProvider`, and the `AttemptTimeout` and `AttemptsExhausted`
  `Display` renderings now say "exit node" where they said "provider".
  `DiscoveredIndexer` and `DiscoveryFailure` carry `exit_node` (was
  `exit_provider`).

### Removed

- BREAKING: `live_indexer_discovery::DiscoveredIndexer` carries `tip: BlockId`
  where it carried `info: LightdInfo`, because discovery now probes the tip.

### Fixed

- `conduit::MixnetConduit::in_flight` counts guards rather than references
  to the shared core, so cloning a conduit no longer reads as using it. A
  session holds one conduit and hands clones to every surface, and under
  the previous derivation each of those clones inflated the count, leaving
  a superseded conduit permanently short of `Retired`.

## [5.0.1] - 2026-06-08

### Changed

- `Indexer` and `TransparentIndexer` traits:
  - methods now return `tonic::Status` error to be more compatible as drop-in replacement for ComapctTxStreamerClient
  - methods take a `&mut self` to allow for re-use of client instead of forcing creation of client for each rpc call
  - method returns constrained to impl `Send`
- `GprcIndexer` struct:
  - implementations updated for changes to `Indexer` and `TransparentIndexer` traits
  - `new` constructor is now async
  - `get_client` method renamed `get_clear_net_client`. naming chosen to distinguish against nym enabled clients which will also be held by `Grpcndexer`


### Removed

- `GprcIndexer::get_zcb_client`: crate now unified to use `lightwallet_protocol` types throughout

## [4.0.0]

### Added

- `Indexer` trait covering the full `CompactTxStreamer` gRPC service:
  `get_info`, `get_latest_block`, `send_transaction`, `get_tree_state`,
  `get_block`, `get_block_range`, `get_transaction`, `get_mempool_tx`,
  `get_mempool_stream`, `get_latest_tree_state`, `get_subtree_roots`.
- `TransparentIndexer: Indexer` sub-trait in `src/globally_public.rs`
  for transparent address methods: `get_taddress_txids` (deprecated),
  `get_taddress_transactions`, `get_taddress_balance`,
  `get_taddress_balance_stream` (client-streaming via `Vec<Address>`),
  `get_address_utxos`, `get_address_utxos_stream`.
- `Indexer::ping()` method for server latency testing.
- Per-method error enums for every trait method (`src/error.rs`), each
  with `GetClientError` (connection) and a method-specific `tonic::Status`
  variant. `SendTransactionError` adds `SendRejected`. All bounded by
  `std::error::Error`.
- `TransparentIndexer` per-method error enums in `error::transparent`
  submodule (gated by `globally-public-transparent`).
- Unit test suite for every error enum variant (`error::tests`,
  `error::transparent::tests`).
- Doc-test on every error enum proving the contract (`From` conversions,
  variant matching). Feature-gated doc-tests use `#[cfg]` so
  `cargo test --doc` passes with or without features.
- `GrpcIndexer` struct implementing `Indexer` (and `TransparentIndexer`)
  over gRPC. Validates URI at construction (`new` returns `Result`) and
  pre-builds the TLS endpoint.
- `get_client` inherent method on `GrpcIndexer` returning
  `CompactTxStreamerClient<Channel>` from `lightwallet_protocol`.
- `pub use lightwallet_protocol` re-export so consumers can access proto
  types via `zingo_netutils::lightwallet_protocol::*`.
- Feature gates (all off by default):
  - `globally-public-transparent` — `TransparentIndexer` sub-trait and
    `GrpcIndexer` implementation. Pulls in `tokio-stream`.
  - `ping-very-insecure` — `Indexer::ping()`. Name mirrors the
    lightwalletd `--ping-very-insecure` CLI flag required server-side.
  - `back_compatible` — `GrpcIndexer::get_zcb_client()` returning
    `zcash_client_backend`'s `CompactTxStreamerClient<Channel>` for
    pepper-sync compatibility.
- Deprecated trait methods: `get_block_nullifiers`,
  `get_block_range_nullifiers`, `get_taddress_txids`.
- Compile-time proto agreement tests (`src/proto_agreement.rs`): 20
  dead-code async functions that reference both the generated client
  method and the trait method with explicit type annotations. If either
  side drifts, compilation fails.
- Integration test `get_block_range_supports_descending_order` verifying
  descending block range ordering against a public indexer.

### Changed

- **Breaking:** Replace `zcash_client_backend` with `lightwallet-protocol`
  for all proto-generated types. Consumers must update imports.
- **Breaking:** `GrpcIndexer::new(uri)` now returns `Result<Self, GetClientError>`
  (validates scheme and authority at construction).
- **Breaking:** `uri()` returns `&http::Uri` (not `Option`).
- **Breaking:** Per-method error types (`GetInfoError`, `GetLatestBlockError`,
  `SendTransactionError`, `GetTreeStateError`) replace the single
  `GrpcIndexerError`.
- **Breaking:** Renamed `get_trees` to `get_tree_state`; now takes
  `BlockId` instead of `u64`, matching the proto (`GetTreeState(BlockID)`).
- **Breaking:** Renamed `GetTreesError` to `GetTreeStateError`.
- `get_block_range` documents both ascending (`start <= end`) and
  descending (`start > end`) ordering per the proto spec.
- Bump `tonic` to `0.14`, `lightwallet-protocol` to `0.3`.
- `hyper`, `hyper-rustls`, `hyper-util` moved from dependencies to
  dev-dependencies.
- `cargo doc` requires `--all-features` for intra-doc links to
  feature-gated items (`TransparentIndexer`, `Indexer::ping`,
  `GrpcIndexer::get_zcb_client`).

### Removed

- `zcash_client_backend` dependency (available optionally via
  `back_compatible`).
- `set_uri`, `disconnect`, `disconnected` methods.
- `GrpcIndexerError` unified error type.
- `GetClientError::NoUri` variant.
- `Option<http::Uri>` internal state — `GrpcIndexer` always holds a valid URI.
- `client` module, `GrpcConnector`, `UnderlyingService`, free `get_client`
  function.
- Direct dependencies on `tower`, `webpki-roots`, `zebra-chain`.

## [1.1.0]

NOT PUBLISHED

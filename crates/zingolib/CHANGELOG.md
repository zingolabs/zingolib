# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added
- `LightClient::sync_session` returns a `lightclient::sync::SyncSession`:
  `Idle`, `Running`, `Paused`, `Stopping` or `Finished`. The client holds
  one sync task for each session, and the state is read from that task.
  `Finished` means that the task ended and its result waits for `poll_sync`
  or `await_sync`. `LightClient::sync_mode` reads `NotRunning` in that
  state.
- `LightClient::sync_with_indexer` launches a sync session that reads the
  chain through an indexer the caller gives, in place of the indexer of the
  client. The session is the one sync task of the client, so `sync_session`,
  `stop_sync`, `request_sync_mode`, `poll_sync` and `await_sync` apply to
  it, and the client pauses it for its own proposals. A consumer with its
  own transport calls it in place of `pepper_sync::sync`. It launches on a
  client that is offline.
- `netutils::TransparentIndexer` is re-exported, because the bound of
  `sync_with_indexer` names it.
- `LightClient::grpc_json`: one unary lightwallet-protocol call to any server
  over Nym, proto3 JSON in and out. `LightClientError::JsonCallError` and
  `netutils::JsonCallError` carry its failure.
- `ClientConfigBuilder::send_over_nakednet`, which exists only in a build with
  the `experimental` feature. It opts the client in to nakednet
  sends, and the choice is fixed when the client is built. A later
  `ClientConfigBuilder::set_nym` leaves the opt-in in place.
- `ClientConfig::send_route`, the `netutils::SendRoute` the client sends
  over. It replaces `ClientConfig::nym`.
- `LightClient::new_for_test_with`, which exists only in a build with the
  `experimental` feature. It wraps a wallet that is already built
  and takes the indexer, the send route and the wallet path from a
  `ClientConfig`. `LightClient::new_for_test` keeps its signature and now
  builds its session from a default `ClientConfig`.
- `LightClient::sends_over_nakednet`, which is true only when the build
  compiles `experimental` and the client opted in. While the session
  is online, the answer is the route of its `NetworkAccess`.
- **Breaking:** a build with `experimental` no longer sends over
  nakednet by itself. A client that does not call
  `ClientConfigBuilder::send_over_nakednet` starts a Nym client and sends
  through the mixnet, as a default build does. A consumer that relied on the
  feature alone must add the call.
- `LightClient::network_status`, a watch on
  `netutils::NetworkStatus { indexer, nym }`, `None` while offline.
- `LightClient::os_reported_change`, for a host-reported network change.
- The `netutils::SendRoute` re-export, the route a `NetworkAccess` is started
  with. Its `Nakednet` variant exists only in a build with the
  `experimental` feature.
- `LightClient::go_online_over`, in an `experimental` build only. It
  takes the session online over a `NetworkAccess` the caller built.
- With the `experimental` feature, a client can opt in to nakednet sends. A
  session of such a client starts no Nym client, and it sends, shields and
  transmits migration parts over a direct connection. The price fetch takes a
  `NymClient`, so such a session cannot fetch a price.
- `data::parsed_address::ParsedAddress` implements `FromStr` and reads an
  encoded address into its chain and its `ParsedAddressKind`. A unified
  address carries its ZIP 316 revision, its receivers, the typecodes of its
  unknown receivers and its expiry metadata. `TransparentReceiverKind` tells
  P2PKH, P2SH and post-quantum P2SH apart. A failure is a
  `ParseAddressError`. `parse_address_json` renders the answer of the
  `parse_address` commands.
- `LightClient::https_get` and `https_post`: HTTPS through a fresh Nym exit,
  bounded by the caller's `HttpLimits`. The returned future holds no borrow.
- **Breaking:** `update_current_price(limits)` races every source again until
  the caller's `limits.timeout`; its future holds no borrow. `REQUEST_TIMEOUT`
  and `PriceError::TimedOut` are gone (a timeout is
  `RequestFailed(HttpError::Deadline)`).

### Changed
- **Breaking:** `LightClient::https_get(url, headers, limits)` and
  `https_post(url, headers, body, limits)` take the caller's request headers
  as an `http::HeaderMap`, and the `content_type` argument of `https_post` is
  gone. The `HttpResponse` they return carries every response header.
  zingolib does not inspect the names of the request headers: the caller must
  not pass one that names the device, `Host`, or a hop-by-hop header. The
  `zl-netutils` changelog states what a request header reveals to the host.
- **Breaking:** `netutils::HttpLimits` has a new field, `max_headers`, and
  `netutils::HttpError` has a new variant, `HeadersTooLarge`. The price race
  treats that variant as a fixed refusal and does not retry it.
  `HeadersTooLarge` and `BodyTooLarge` are struct variants, `{ limit, status }`,
  that carry the status of the response they refused.
  `netutils::HttpError::ContentLengthMismatch` is a new variant: `https_get`
  and `https_post` refuse a `Content-Length` header that is not the byte
  count of the body, before anything is sent. The price race treats it as a
  fixed refusal.
- **Breaking:** `SendError::Unroutable` is a new variant. It carries the
  `GetClientError` of a session that is online and cannot make a
  `Transmitter` for its indexer, for example a mixnet route to an `http`
  indexer. A send, a shield and a stored-proposal confirm return it before
  any transaction is built, where they returned
  `TransmissionError::TransmissionFailed`. A quick `OP_RETURN` send that is
  refused this way releases the refund address it reserved.
- **Breaking:** the `testutils` feature is renamed `experimental`.
  It is off by default and is never part of a shipped build. It compiles the
  test scaffolding and the nakednet send route. A consumer that enabled
  `testutils` must enable `experimental`.
- **Breaking:** in a default build, which has no `experimental`
  feature, every online session runs a Nym client, and a send, a shield and a
  migration part go through the mixnet, where they transmitted over nakednet.
  Such a build cannot name the nakednet route, so it holds no code that
  transmits over a direct connection.
- **Breaking:** `price::race` and `price::get_source_price` take a
  `NymClient` in place of a `NetworkAccess`.
- **Breaking:** `GrpcTransmissionClient::new` is no longer public.
- **Breaking:** the `nym` feature builds the in-process nym-sdk 4.0 client in
  place of the SOCKS5 proxy. `update_current_price` refuses with
  `PriceError::SenderExposed` unless the uplink sends through Nym.
- **Breaking:** `set_indexer_uri` returns `GetClientError`; an error changes
  nothing. It drops a stored proposal and restarts a running or paused sync,
  running, on the new indexer. `ChooseIndexerError::Resync` is gone.
- **Breaking:** `LightClientError::IndexerError` carries `netutils::IndexerError`.
  `update_current_price` returns at once when every source is refused before
  sending (e.g. mixnet off).
- BREAKING: `LightClient::request_sync_mode` takes a `SyncModeRequest`,
  `Pause` or `Resume`, in place of `pause_sync` and `resume_sync`, which
  were one transition written twice.
- `LightClient::sync_mode` reads `NotRunning` exactly when the client holds
  no sync task that still runs. A session that returned, failed or was
  aborted reads `NotRunning` without a call to `poll_sync` or `await_sync`.
  A pause, a resume or a stop request to such a session fails as it does
  when no session exists.
- `LightClient::wait_for_sync` takes `&self`, so `stop_sync` and
  `request_sync_mode` reach the session during the wait. It waits for the
  engine to end the session and then for the task to end, and it leaves
  the result for `poll_sync` or `await_sync`, so `poll_sync` then answers
  with the result and never with `NotReady`.
- `LightClient::shutdown_sync`, `rescan`, `go_offline` and
  `sync_to_tip_and_await` await the sync task where the client holds it. A
  caller that drops one of these futures leaves the task with the client,
  and the next call waits for the same engine. `sync_to_tip_and_await` no
  longer fails with `SyncModeError::SyncStopping` after such a drop.
- BREAKING: `LightClient::sync` and `pause_sync_scoped` fail with
  `SyncModeError::SyncStopping` while a session shuts down, where they
  failed with `SyncAlreadyRunning`. `sync` no longer waits for the engine
  to start, and it no longer returns `SyncLaunchError`.
- BREAKING: `LightClientError::SyncResultUncollected` is a new variant.
  `LightClient::sync` fails with it when the last session has returned and
  no call to `poll_sync` or `await_sync` has collected its result. The
  result stays with the client. A launch never discards it.
- BREAKING: `LightClient::pause_sync_scoped` and `SyncPauseGuard` are
  private to the crate. No public function takes the guard. A consumer
  pauses and resumes the engine with `LightClient::request_sync_mode`. The
  guard pauses the session of the client alone, so a consumer that ran
  `pepper_sync::sync` itself received a guard that paused nothing. Such a
  consumer launches with `LightClient::sync_with_indexer`.
- `LightClient` makes a `pepper_sync::wallet::SyncModeHandle` and its
  `SyncSessionGuard` for each session. It gives the guard to the engine
  and holds the handle with the task of that session, so the engine is
  notified of each pause, resume and stop request. The sync
  launch, `await_sync` and `rescan` await the engine in place of polling it
  at 50 ms and 500 ms.
- **Breaking:** the type a call returns is named with one of four suffixes,
  and each suffix has one meaning. An `Outcome` is an enum of the ways a call
  ended. A `Report` is a struct of facts about what a call did. A `Verdict`
  is a judgement about existing state, where the call did nothing. A
  `Summary` is a read-only view of state that already exists, so the types of
  `wallet::summary` keep their names. The suffix `Result` is retired, because
  it collided with `std::result::Result`, as in `Result<PrepareResult, E>`.
  The two migration types named `Summary` describe what a call did, so they
  become `Report`. Two types named `Report` are views of existing state, so
  they become `Summary`. A field that holds such a value is named for it. The
  renames change no behaviour and no variant.
  - `pepper_sync::sync::SyncResult` is `SyncReport`.
  - `wallet::migration::parts::PrepareResult` is `PrepareOutcome`.
  - `lightclient::migrate::PartSendResult` is `PartSendOutcome`.
  - `lightclient::migrate::MigrationSummary` is `MigrationReport`.
  - `lightclient::migrate::ImmediateMigrationSummary` is
    `ImmediateMigrationReport`.
  - `data::PollReport` is `PollOutcome`, because it is an enum.
  - `lightclient::migrate::PartOutcome` is `PartReport`, because it is a
    struct. Its field `result` is `outcome`.
  - `lightclient::migrate::BatchReport::outcomes` is `part_reports`.
  - `wallet::migration::WindowReport` is `WindowSummary`.
  - `wallet::fees::StandardFeeReport` is `StandardFeeSummary`.
- **Breaking:** `price::PriceError` gains `StalePrice { age_seconds }`.
  `price::get_source_price` refuses a price whose time is more than thirty
  minutes before the device clock, so a quiet market cannot win the race
  with an old trade.
- A trades answer that holds more than eleven trades yields the median of its
  first eleven. It yielded the sixth-lowest price of the whole answer.

### Deprecated

### Removed
- **Breaking:** `price::PriceSource::Gemini` and `price::PriceSource::GateIo`.
  The hosts `api.gemini.com` and `api.gateio.ws` negotiate TLS 1.2 only, and
  TLS 1.2 has no post-quantum key exchange.
- **Breaking:** `price::PriceSource::Kucoin`. Its endpoint takes no count of
  trades and answers with a hundred, so each fetch pulled about nine times
  the eleven trades that the median reads through the mixnet.
- **Breaking:** `price::PriceSource::CoinGecko`. The host `api.coingecko.com`
  refuses a request that carries no `User-Agent` header, and a `User-Agent`
  names the software that asks. The price fetch sends no header beyond the
  host.
- **Breaking:** `price::RACED_SOURCES` still holds nine sources, but four of
  them are new. `price::PriceSource` gains `Bitget` (ZEC/USDT), `Poloniex`
  (ZEC/USDT), `Htx` (ZEC/USDT) and `BinanceUs` (ZEC/USD). The Bitget,
  Poloniex and Binance.US endpoints are asked for eleven trades. The HTX
  endpoint is asked for eleven batches, and a batch holds one trade or more,
  so its answer can hold more than eleven trades. Every host of the nine completes a TLS 1.3
  handshake that offers only the hybrid group `X25519MLKEM768`, and answers
  a request that carries no header beyond the host.
- **Breaking:** `LightClient::set_nym`. The Nym setting of a client is fixed
  when the client is built, through `ClientConfigBuilder::set_nym`. A session
  keeps the network access it started until it goes offline.
- **Breaking:** `LightClient::nym`. A consumer that asked it whether the
  mixnet is on calls `LightClient::sends_over_nakednet`.
- **Breaking:** `ClientConfig::nym`. A consumer reads the Nym setting from
  the `SendRoute::Mixnet` that `ClientConfig::send_route` returns.
- **Breaking:** the optional Nym setting. `ClientConfigBuilder::set_nym` takes
  a `NymConfig`. The default is `NymConfig::default()`. A build without
  `experimental` therefore starts a Nym client in every online
  session, and such a session can always transmit. A build with
  `experimental` starts none, so it transmits only over a direct
  connection and `LightClient::update_current_price` always answers
  `PriceError::SenderExposed`. A consumer that passed `None` must drop the
  argument's `Option`.
- **Breaking:** the `nym` feature. Every build compiles the in-process Nym
  client. The `price` module, `PriceFetch`, `PriceError`,
  `LightClientError::PriceError`, `LightClient::update_current_price` and
  the `netutils::nym` re-export exist in every build. The `testnet` feature
  no longer turns another feature on. A consumer that named the feature
  must drop it.
- **Breaking:** the `mixnet` module and `LightClient::fetch_over_mixnet`.
  `netutils::NetworkAccess` replaces them.
- **Breaking:** `netutils::UplinkStatus::Intermittent` (the path is the OS's
  report alone).

### Fixed
- A send to a transparent-only unified address (`tu`) with a P2PKH or P2SH
  receiver names that address in its value transfer, read from the change
  memo, where it named the bare transparent address.
- A migration part and the price fetch take their route from the running
  session, as a send does. After `LightClient::set_nym(None)` on a session
  that ran the mixnet, a part went over nakednet while a send still used a
  Nym exit. A nakednet send dials its own channel.

## [9.0.0] - 2026-12-17

### Added
- `testutils::test_vectors`, under the `testutils` feature, holds the seeds,
  addresses and txid that tests share.
- `BasicNoteSummary::key_id` and `BasicTransparentOutputSummary::key_id` identify the key
  each wallet-received output of a `TransactionSummary` belongs to: account
  and scope for a note, and account, scope and address index for a transparent output.
  Their JSON carries `account_id` and `scope`, and a transparent output's carries
  `address_index`.
- `testnet` feature, off by default. It turns on `nym` and builds the
  testnet cells of `tests/testnet.rs`, which moved here from the
  `libtonode-tests` crate. The cells dial the public testnet, spend from
  one shared testnet wallet, and wait for real blocks, so no consumer has
  a reason to turn the feature on.
- `LightClient::fetch_over_mixnet(url, timeout)` GETs one `https` URL on
  port 443 over the mixnet and returns `mixnet::fetch::MixnetFetch`: the
  HTTP status, the body as text, the local SOCKS5 endpoint it traveled
  through, and the round trip. Every HTTP status is a response, so the
  caller reads the status. The call makes one attempt and refuses in every
  mixnet state but ready, with no nakednet leg. A session that can create
  clients uses a client created for the call. `timeout` is the deadline of
  the whole call, client creation included. A consumer fetches its own
  third-party data (a forex table) through it instead of asking this crate
  for more currencies.
- `mixnet::fetch::MixnetFetchError` and `LightClientError::MixnetFetch` type
  the fetch's failures: `Ineligible` for a URL outside the exit policy's
  shape, `ZeroTimeout`, `DeadlineExceeded` for a deadline that elapsed
  before the request started, `Transport` for a client that could not be
  acquired, `Request` for a request that failed at a typed stage, and
  `BodyTooLarge` for a body over `mixnet::fetch::FETCH_BODY_LIMIT` (1 MiB).
- `LightWallet::invariant_violations` reports every violated wallet
  invariant: outputs stored under foreign txids, spends recorded on
  transactions that do not carry the input, spends released by failed
  transactions, and balance lines that disagree with the raw notes. The
  zingolib-cli `doctor` command prints the list and its remedy.
- `ValueTransfer::op_return_data` and `TransactionSummary::op_return_data`
  carry the UTF-8 text of each OP_RETURN output of the transaction, in output
  order, and their JSON carries it as `op_return_data`. A Maya or THORChain
  payout to a transparent address arrives with `OUT:<inbound hash>` there, and
  a refund with `REFUND:<inbound hash>`.
- `LightClient::is_online` reports whether the client's `NetworkAccess`
  holds a live `indexer`, the one posture question.
- `LightClient::connected_indexer_uri` reports the URI of the indexer the
  client is connected to, or `None` while offline: what `indexer_uri`
  answered before this release.
- `LightClient::go_online` connects to the Session Indexer and returns the
  URI it bound: the one the consumer named, else the chain's Default Indexer
  (zingo-adrs zingolib/0063). A chain without a Default Indexer, and no
  named URI, refuses with `ChooseIndexerError::NoDefaultIndexer`.
- `UnifiedKeyStore::determine_nth_valid_sapling_diversifier` is public.
- `price` module, built with the `nym` feature: `PriceError`, `PriceSource`,
  `RACED_SOURCES`, `get_source_price`, `first_quote`, `RacedPrice`,
  `PriceRaceFailure`, `REQUEST_TIMEOUT` and `CONNECT_TIMEOUT`, the ZEC price
  fetch. The items came from the `zl-price` crate (released as
  `zingo-price` 0.3.0), which is retired, so `zingolib` no longer depends on
  it. `zingolib` enables the `socks5-fetch` feature of `zl-netutils`
  under `nym`.
- The `GetStandardFee` RPC: at every connect (`go_online`,
  `set_indexer_uri`, and construction against a configured indexer) the
  client fetches the backend's standard fee report once and caches it in
  wallet state, and `LightClient::standard_fee` reads the report back, or
  `None` before first contact. Every proposal, shield, OP_RETURN send, and
  migration now prices with the effective fee rule, whose marginal fee is
  the backend's reported standard fee clamped between the ZIP 317 standard
  marginal fee in force at the expected mining height and the weight-ratio
  cap over it, so the wallet never pays below the standard and never pays
  past the point where extra fee stops buying inclusion. The revision in
  force follows ZIP 2009: Revision 1 prices at 5,000 zatoshi per logical
  action with a weight-ratio cap of 4 (20,000), and Revision 2 prices at
  1,000 zatoshi with a cap of 10 (10,000) from Mainnet block 3,590,000
  (expected 19 November 2026); Testnet and a regtest chain reduce with
  NU7 itself. A wallet that cannot name the mining height, a report whose
  fee-estimator version is not the static one, a backend that does not
  answer `GetStandardFee` (an old lightwalletd answers `Unimplemented`),
  and any fetch failure all keep the revision's standard rule, and where
  8.0.0 priced every transaction by the standard rule alone this release
  keeps that posture: the connect itself never fails on the fee, and
  there is no retry loop, the next connect fetches again.
  Where 8.0.0 priced by `FeeRule::standard()`, a backend reporting above
  5,000 now raises the marginal fee to its report, at most to 20,000.
- `netutils::dns`, the `zl-netutils` resolver that answers over
  DNS-over-HTTPS and DNS-over-TLS alone, so a consumer's own lookups take the
  same path as the wallet's.
- `netutils::SendTransactionError` and `netutils::SendRejection`, the
  `zl-netutils` types of a send that failed.
  `netutils::Indexer::send_transaction` gives the first, and its variant
  `Rejected` holds the second.
- `mixnet::ROLE_EXIT_COUNT`, the number of Exit Nodes a boot proves, one
  for each role.
- The `runtime-sapling-params` feature reads the Sapling proving parameters
  from a directory the consumer names with `wallet::sapling_params::set_directory`
  and checks each file's length and BLAKE2b digest. A mobile build ships
  without the 51 MB of parameters and its build makes no network fetch. The
  consumer fetches the files: `SaplingParamFile::ALL` lists them, `file_name`
  names each and `verify` checks downloaded bytes before they are written.
  `proves_sapling` tells the consumer whether a proposal needs the parameters,
  to fetch them before it signs. A send that spends, pays or changes to
  Sapling loads them first and reports a missing or altered file as
  `CalculateTransactionError::SaplingParams`, which carries a
  `SaplingParamsError`.
- `LightWallet::address_ownership` takes a `zcash_address::ZcashAddress` and
  returns the `wallet::keys::AddressOwnership` of an address the wallet's
  keys derive, or `None` for any other address. An address of another network
  is a `KeyError::AddressConversion`. `AddressOwnership::to_json` renders an
  owned address as the JSON object `check_address` prints, and
  `AddressOwnership::json` renders an `Option` of one, where `None` is
  `{"is_wallet_address": false}`.
- `LightWallet::unified_address_ownership` returns the
  `wallet::keys::ownership::UnifiedAddressOwnership` of a unified address:
  `Mine` when the wallet owns every receiver, `Mixed` when it owns some, and
  `NotMine` when it owns none. A receiver with an unknown typecode counts as a
  receiver that the wallet does not own.

### Changed
- `LightClient::propose_send_all_shielded_funds`, its preview and `max_send_value`
  no longer fail for a wallet whose notes do not fit one transaction. The proposal
  spends the most valuable notes that fit the 320,000-byte relay limit of ZIP 273
  and the action limits of ZIP 218. The other notes stay in the wallet, so such a
  wallet needs more than one send to empty it, and `max_send_value` is the amount
  that one send pays.
- **Breaking:** `LightClient::propose_send_all` is
  `propose_send_all_shielded_funds`, and `LightClient::preview_send_all` is
  `preview_send_all_shielded_funds`. The new names say what the methods always
  did: they send the shielded funds and leave the transparent funds in the
  wallet.
- The `testutils` feature no longer depends on `zingo_test_vectors` or
  `zaino-proto`. The mock indexer takes `tonic` and `prost` directly.
- **Breaking:** `config::ChainType::Regtest` holds a `zcash_protocol`
  `LocalNetwork`, which the crate re-exports where it re-exported
  `ActivationHeights`. The crate no longer depends on
  `zingo_common_components`. `ChainType::DEFAULT_REGTEST` replaces
  `ChainType::Regtest(ActivationHeights::default())`.
- **Breaking:** `testutils::mock_activation_heights_with` is removed. A test
  builds its regtest heights with `LocalNetwork::new` from activation steps
  in order, which refuses heights out of activation order.
- **Breaking:** `testutils::chain_generics::fixtures::create_various_value_transfers`
  takes the pool of the address that the sender pays itself with a memo. A
  chain with NU8 active passes `ShieldedPool::Orchard`, because it accepts no
  payment into Sapling from the funds the fixture gives the sender.
- **Breaking:** the wallet keeps its transparent receivers in a
  `TransparentAddressBook`, which `LightWallet::transparent_address_book`
  returns. `LightWallet::transparent_addresses` returns an owned map of the
  addresses handed out or found in use, where it returned a reference. A
  refund address released after a failed send stays if a confirmed
  transaction paid it. A key error from the book is
  `KeyError::TransparentAddressBook`. The wallet file is unchanged.
- **Breaking:** "coin" is "transparent output" in every name.
  `wallet::summary::data::CoinSummary`, `BasicCoinSummary`,
  `OutgoingCoinSummary`, `BasicCoinSummaries` and `OutgoingCoinSummaries` are
  `TransparentOutputSummary`, `BasicTransparentOutputSummary`,
  `OutgoingTransparentOutputSummary`, `BasicTransparentOutputSummaries` and
  `OutgoingTransparentOutputSummaries`. `LightWallet::coin_summaries` is
  `transparent_output_summaries`. The JSON of a `TransactionSummary` carries
  `transparent_outputs` and `outgoing_transparent_outputs`, where it carried
  `transparent_coins` and `outgoing_transparent_coins`.
- **Breaking:** `LightClient::propose_send_with_op_return` and
  `quick_send_with_op_return` take the recipient as a
  `zcash_address::ZcashAddress`, where they took a string.
- **Breaking:** `ProposeSendError::Proposal`, `ProposeShieldError::Component`
  and `CalculateTransactionError::Calculation` hold the
  `zcash_client_backend` error in a `Box`. The alignment of that error rose
  from 8 to 16 in the cohort, which padded every error that holds it. A
  caller that matched the error inside one of these variants now binds the
  box and matches its contents.
- **Breaking:** `WalletWrite::put_blocks` on `LightWallet` returns
  `PutBlocksError`, the error type the cohort's trait names.
- A unified address's transparent receiver is read as a wallet address only
  when it is a legacy P2PKH or P2SH receiver.
- The dust line and the fee tables read the ZIP 317 Revision 1 marginal fee
  from `wallet::fees`, in place of `zip317::MARGINAL_FEE`, which the cohort
  deprecates. The value, 5,000 zatoshi, is unchanged.
- **Breaking:** the Zcash stack moves to the librustzcash NU8 release
  cohort on crates.io: `zcash_client_backend` 0.26.0, `zcash_keys` 0.18.1,
  `zcash_primitives` 0.32.1, `zcash_proofs` 0.32.0, `zcash_protocol` 0.12.1,
  `zcash_address` 0.15.1, `zcash_transparent` 0.13.1, `zcash_encoding` 0.6.0,
  `zcash_pool_migration` 0.3.0, `zip321` 0.11.0, `orchard` 0.17.0 and
  `sapling-crypto` 0.10.0.
  `zcash_protocol` 0.12.1 sets the NU8 mainnet activation height, 3,685,000,
  so a mainnet session crosses NU8 on the network's schedule and commits to
  the NU8 branch id `0x42E13092` above it. Every type these crates export
  through zingolib's public API moves with them, so a consumer depends on
  the same cohort. The transparent key types (`AccountPrivKey`, `AccountPubKey`,
  `NonHardenedChildIndex`, `TransparentKeyScope`) are now those of
  `zcash_keys::keys::transparent`, where 8.0.0 used `zcash_transparent::keys`.
  A regtest chain has no NU8 activation height unless its `LocalNetwork` names
  one.
- A send proposal is refused with `ProposalError::TransactionTooLarge` when no
  selection of notes keeps each of its transactions within an estimated 320,000
  bytes, the size ZIP 273 asks nodes to relay. At 8.0.0 the limit was the block
  size, 2,000,000 bytes, so a proposal between the two was built and then could
  not be broadcast.
- From NU7 activation on, a send proposal is refused with
  `ProposalError::ShieldedActionLimitExceeded`
  when no selection of notes keeps its transaction within the shielded action
  limits of ZIP 218.
- **Breaking:** `SelfSendValueTransfer::Refund` is renamed
  `SelfSendValueTransfer::TexDeshield` and displays as `tex-deshield` in place
  of `refund`. The old name read as receiving a refund, where the transfer
  sends the wallet's own funds to one of its refund addresses.
- **Breaking:** `BasicNoteSummary::from_parts` and
  `BasicCoinSummary::from_parts` take the output's `key_id` as a last
  argument.
- A Sync Session requests a wallet transaction from the Indexer together
  with every other transaction of its block. The Indexer learns which block
  holds a wallet transaction and no longer learns which transaction it is. A
  sync makes more transaction requests than at 8.0.0.
- **Breaking:** `mixnet::Indicator::PreviouslyProvenThisEpoch` is removed,
  with its wire token `previously_proven_this_epoch`. `Indicator::ALL`
  holds five states. A client whose transport is ready reads
  `Indicator::Ready`, and a parser refuses the retired token.
- The Standing Client's exit is no longer probed when its proof is one Nym
  epoch old. The Sentinel is probed only after a task through the exit
  fails.
- A client birth no longer probes the Sentinel, and no birth trusts an exit
  that an earlier client proved. The first task of a client proves its
  exit. For the client that `enable_mixnet` births for the Session Indexer,
  the first task is a health round trip to that indexer. A later birth
  opens its round trip to the indexer that the session is bound to at that
  time. When the session has no indexer, the first task is a Sentinel
  probe. For a price or `fetch_over_mixnet` client, it is the lookup.
- The health round trip of a birth makes one attempt. The Sentinel is
  probed when that attempt fails, or when it has run for
  `EXIT_ANNOUNCEMENT_GRACE`. An attempt that completes while the Sentinel
  is probed proves the exit. A Sentinel answer lets the birth stand at
  once, and Sentinel silence convicts the exit at once.
- The Sentinel arbitrates a failed task. An answer charges the Destination
  and leaves the exit unconvicted. A birth logs a warning when it charges
  the Session Indexer. Silence convicts the exit for one Nym epoch. A
  failed price run or fetch no longer convicts its exit without that
  probe. A fetch is arbitrated only when its request failed in transit. A
  client that has no local address is retired with its exit unconvicted. A birth draws a convicted exit only when no other unissued
  exit is left.
- Enabling Mixnet Mode proves two Exit Nodes, one for each role. The
  spare client that boot proved and held is removed. The client proven for
  the price fetch stays held until a price fetch takes it. A session whose
  directory answer holds two Exit Nodes can now enable Mixnet Mode. A role
  whose exit fails takes one fresh birth, and that birth draws an Exit
  Node that no client of the session holds.
- **Breaking:** `mixnet::acquire::ProxyHosting::start_transport` takes one
  `&ExitNodeId` in place of a slice. A host binds the one Exit Node it is
  given. The spawned `nym-proxy` child receives one `--exit` argument.
- **Breaking:** `TransmissionError::TransmissionFailed` holds the fields
  `detail` and `reject`, where it held one `String`. `reject` is a
  `netutils::SendRejection`. Its fields `code` and `message` carry the
  `error_code` and the `error_message` of the indexer's reply. `reject` is
  `Some` when the indexer answers the send with a reply that holds a
  nonzero `error_code`, on the nakednet and on the mixnet. zingod refuses
  a transaction with such a reply. The wallet sends a transaction more
  than once, and `reject` is the latest refusal of any attempt. A send
  whose attempts all end in a gRPC status, a transport failure or a
  timeout gives `None`. The text of `detail` changes for a refusal by
  reply: its cause reads `code -25: <message>`, where it read as a gRPC
  status with the code `Unknown`. The text of every other failure is the
  same. A caller reads `reject` and does not parse `detail`.
- Indexer connections, the untunneled price fetch and the sync-server
  probe resolve host names over DNS-over-HTTPS and DNS-over-TLS through
  `netutils::dns`, where they asked the operating system's resolver. No
  lookup the wallet makes goes out as plaintext DNS.
- **Breaking:** the pepper-sync type `WalletTransaction` is renamed to
  `TransactionRecord`, and every zingolib signature that named it names
  `TransactionRecord` now, the `LightWallet::wallet_transactions` field
  included. A consumer replaces the type name; no field or method changes.
- **Breaking:** `mixnet::speed::WAVE_WIDTH` is
  `mixnet::speed::MAX_CONCURRENT_REQUESTS`. The value is unchanged: four
  requests in flight through one Nym client.
- **Breaking:** `wallet::migration::MigrationState::reserved_output_ids`
  returns a `HashSet<OutputId>` in place of a `Vec<OutputId>`, so note
  selection checks a reservation in constant time. A consumer that indexed
  or sorted the vector collects the set first.
- `InputSource::select_spendable_notes` on `LightWallet` returns each pool's
  notes in the order note selection takes them, which depends only on the
  notes' values and output ids. It followed the iteration order of the
  wallet's transaction map, which differed from run to run. A consumer that
  shows the notes of a proposal sees a stable order.
- Testnet has a Default Indexer, `https://testnet.zec.rocks:443`, so
  `IndexerChoice::Default` resolves on testnet and an offline testnet client
  that named no indexer holds it undialed for `go_online`.
  `ChooseIndexerError::NoDefaultIndexer` is now reachable only on regtest.
- BREAKING: `LightClient::indexer_uri` reports the Session Indexer URI the
  client holds whether or not it is online, where it answered `None` for an
  offline client. An offline mainnet client now answers the chain's Default
  Indexer, undialed. Consumers that tested posture with `indexer_uri` read
  `is_online` instead.
- `LightClient::go_offline` drops `indexer` but keeps the Session
  Indexer URI, so `go_online` dials the same indexer again, and
  `choose_indexer(IndexerChoice::Offline)` is the same act. A failed
  `set_indexer_uri` or `choose_indexer` leaves the client as it was. The
  client holds a `zl_netutils::NetworkAccess`, which owns `indexer_uri`
  and `indexer` together.
- A pending transaction's spends of the wallet's notes derive from the
  transaction's inputs each time they are read (`pepper_sync::pending_spends`),
  and `spending_transaction` on a note records only a spend the scanner saw
  in a scanned block. Balances, note selection, and the spend-status listings
  read the two together, so a pending send shows its inputs spent until the
  transaction confirms or fails, where 8.0.0 stored the pending spend on the
  notes and every failure path erased it again.
- `ChainType`, `InvalidChainType`, `ReadableWriteable`, `UnifiedKeyStore`,
  `UnifiedAddressId`, `ReceiverSelection`, `encode_ufvk` and `KeyError` come
  from the new `zl-common` crate. `WalletSettings`, `RecoveryInfo`,
  `ChainMismatch`, `read_string` and `write_string` come from the new
  `zl-file-format` crate, which also holds the wallet file reader and
  writer that `LightWallet` calls. `zingolib` re-exports each item at its old
  path.
- `wallet::utils::write_string` takes `&str` where it took `&String`.
- **Breaking:** `sync::ConfirmationStatus` re-exports
  `zl_common::status::ConfirmationStatus` where it re-exported
  `zingo_status::confirmation_status::ConfirmationStatus`, and the
  `LightWallet::price_list` field is a `zl_common::price::PriceList` where
  it was a `zingo_price::PriceList`. The wallet's memo is written with
  `zl_common::memo`, whose encoding is the one `zingo-memo` 0.3.0 wrote. A
  consumer that names either type through `zingo-status` or `zingo-price`
  names it through `zingolib` or `zl-common`.

### Fixed
- **Breaking:** `ProposeSendError::SaplingPoolClosed` is a new variant. From
  NU8 activation on, a send or a send-all that would move funds into the
  Sapling pool fails with it when it is proposed, previewed or measured by
  `LightClient::max_send_value`. The consensus rules of NU8 allow no
  transaction to add value to that pool. A Sapling balance that covers the
  payment and its fee can still pay a Sapling address.
- A payment to a post-quantum transparent address appears in the transaction
  summaries and value transfers with its recipient and value. The recipient is
  a unified address that holds the post-quantum receiver alone.
- The spendable balance no longer drops to zero, and a proposal no longer
  fails for lack of funds, each time a block is mined while the wallet is
  syncing. A newly mined block made every note and coin unspendable until it
  was scanned. A block mined after the wallet scanned the chain tip now
  counts against an output only once it is scanned and holds a spend of it.
  This covers at most 10 unscanned blocks above the height the wallet caught
  up to, and never a block mined while the wallet was not syncing.
- A memo-to-self value transfer of a send-to-self transaction has the value
  of the notes that carry a memo. Its value added the shielded change, so a
  0 ZEC memo-to-self read as nearly the whole spent note.
- A send-to-self value transfer without a memo has the value of the
  transparent coins and the external-scope notes the wallet received. Its
  value added the internal-scope notes, which are change, so a 1 ZEC payment
  to the wallet's own address from a 10 ZEC note read as nearly 10 ZEC.
  Change that another wallet or an earlier version of this one sent to an
  external address is still counted.
- Step one of a send to a TEX address or of an OP_RETURN send, which pays
  one of the wallet's own refund (ephemeral) addresses, is a
  `SelfSendValueTransfer::TexDeshield` value transfer whose value is the
  amount paid to that address. It was a
  `SelfSendValueTransfer::Basic` whose value added the shielded change, so a
  1 ZEC send from a 10 ZEC note read as nearly 10 ZEC.
- A transaction the wallet believes failed, whose block later reaches the
  wallet, lands as a spent note with no phantom unspent copy beside it: the
  failure releases the input by status alone and the scan that sees the block
  records the spend once. 8.0.0 reset the recorded spend on failure, so a
  send mined at a height the wallet had already scanned (its block invisible
  to a forward scan after a fork) left the spent note standing in the balance
  as spendable.
- Reading a wallet file below version 32 returns an `InvalidData` or
  `UnexpectedEof` error where it panicked, when the file stores a corrupt
  orchard nullifier, sapling rseed, sapling diversifier, address string or
  witness-cache height, when a note is truncated, and when the wallet holds no
  viewing key for a stored note's pool.
- **Breaking:** `CalculateTransactionError::SaplingParams` carries a
  `wallet::sapling_params::SaplingParamsError` in place of a `String`.
- A send to a TEX address shows the `tex1…` address the user paid as the
  recipient in the transaction summaries and the value transfers. 8.0.0
  showed the `t1…` address of the same key. The change memo of the
  transaction that funds the refund address records the TEX address in a
  version 3 memo, so the recipient is read back after a rescan or a restore
  from seed. An OP_RETURN send to a TEX address is recorded the same way.
  Every other send keeps writing the memo versions 8.0.0 reads. 8.0.0 cannot
  read a version 3 memo, so it shows the bare receiver of a unified address
  paid in the same send as a TEX address. A TEX send made with 8.0.0 keeps
  showing the `t1…` address.
- `LightWallet::address_ownership` reports a unified address as the wallet's
  own only when the wallet owns every receiver in it. One owned shielded
  receiver was enough before. A wallet that lacks the viewing key of one
  receiver reports the address as not its own.
- `LightWallet::address_ownership` reports a unified address that holds only a
  transparent receiver of the wallet as `AddressOwnership::Transparent`.
- A payment to an address that the wallet's keys derive, but that the wallet
  does not store, is a send to self.

### Removed
- **Breaking:** `utils::conversion::address_from_str` and
  `wallet::keys::transparent_address_from_encoded`. Parse with
  `zcash_address::ZcashAddress::try_from_encoded`.
- **Breaking:** the `wallet::keys::legacy` module, which held the key
  readers of the wallet file layouts below version 32, and the
  `ReadableWriteable` impls for
  `zingo_status::confirmation_status::ConfirmationStatus`,
  `sapling_crypto::Note` and `orchard::note::Note`, which read the records of
  those layouts. The `legacy` feature of `zl-file-format` holds these
  readers as private functions, and `zingolib` exposes them at no path.
- The `append-only-vec`, `bip32`, `bs58`, `prost`, `zingo-memo` and
  `zingo-status` dependencies.
- **Breaking:** `LightWallet::is_address_derived_by_keys` and
  `wallet::keys::WalletAddressRef`. `LightWallet::address_ownership` answers
  the same question with a `wallet::keys::AddressOwnership`, which has the
  same four variants and fields.
- **Breaking:** `LightWallet::is_wallet_address`, which looked an encoded
  address up in the wallet's stored address lists. The wallet's value
  transfers were its one caller.
- **Breaking:** `LightWallet::is_orchard_address_in_unified_addresses`,
  `LightWallet::is_sapling_address_in_unified_addresses`,
  `LightWallet::is_orchard_address_derived_from_fvks`,
  `LightWallet::is_sapling_address_derived_from_fvks` and
  `LightWallet::is_transparent_wallet_address`. Each checked one receiver
  alone. Use `LightWallet::address_ownership`.

## [8.0.0] - 2026-10-28

### Added
- `ClientConfig::migrated_from` reports the legacy path a wallet file was
  copied from by `ClientConfigBuilder::build`, so a consumer can tell its user.
- `wallet::keys::transparent_address_from_encoded` decodes a transparent
  address the wallet stores encoded, for a network. `zcash_transparent` 0.11.0
  dropped the `TryFromAddress` conversion that did this inline.
- `LightWallet::pending_op_return_deshield` reports the deshield txid of a
  stored OP_RETURN proposal that waits for `send_stored_proposal` to resume
  it.
- `SendError::OpReturnResumePending`: `propose_send_with_op_return` returns it
  while such a proposal is stored, since a new proposal would drop the one
  the resume needs.
- `testutils::mock_indexer::MockChain::mine_filler_orchard_block` mines a block
  of orchard actions no wallet decrypts, so a scan task over the mock chain
  splits into loads by output count.
- `LightWallet::birthday_adjusted_from` reports the height a wallet was given
  when the wallet raised it to Sapling activation. It lives in memory for the
  process lifetime. `RecoveryInfo` and the FFI viewing-key report carry it as
  `birthday_adjusted_from` when it is set.
- `data::PollReport::from_join` maps a tokio join outcome to a `PollReport`: a
  finished task is `Ready`, a panicked task is `Panicked` with the panic's
  message, and a cancelled task is `Panicked` with tokio's description.
- `data::panic_text` renders a panic payload, `&str` or `String`, as text.
- `LightClientError::SyncPanicked(String)` reports a sync task that panicked
  from `await_sync` and from the launch wait in `sync`.
- `config::IndexerChoice`, the typed three-way indexer choice `Offline`,
  `Default`, or `Named(uri)`, with `resolve(chain)` answering the URI a
  session attaches to and `config::NoDefaultIndexer` when the chain has
  no Default Indexer. `ClientConfigBuilder::set_indexer_choice` takes it,
  `set_indexer_uri` is now `set_indexer_choice(Named(uri))`, and
  `ClientConfigError::NoDefaultIndexer` is the build-time refusal.
  `config::default_indexer_for(chain)` answers the chain's Default Indexer
  (zingo-adrs zingolib/0063).
- `LightClient::choose_indexer`, which applies an `IndexerChoice` to a
  running session: `Offline` goes offline, `Default` and `Named` replace
  the indexer connection, with `lightclient::ChooseIndexerError` naming
  the missing default or the failed connection.
- The crate re-exports `zingo_netutils::default_indexer`.
- `mixnet::speed::WAVE_WIDTH`, the fixed width of every speed-priority wave,
  which the retired `lightclient::select::SURVEY_WAVE_WIDTH` carried.
- `mixnet::MixnetProxyError::NoSessionIndexer`: the typed refusal of an attach
  or a hosted enable on a session that holds no Session Indexer.
- `LightClient::preview_send`, `preview_send_all` and `preview_shield` create
  the proposal the matching `propose_*` would store and return it without
  storing it or pausing sync, the display-only reads beside `max_send_value`
  for a consumer that shows a fee while its user is still deciding. A consumer
  that proposed only to show a fee left the stored proposal's pause on a
  continuous sync session with nothing to resume it (#3104). The
  `lightclient::propose` module docs now state the contract: a stored proposal
  holds sync paused until the consumer settles it, confirming with
  `send_stored_proposal` or `calculate_stored_proposal`, or declining with
  `clear_proposal`.
- `data::proposal::ProportionalFeeProposal` and `ProportionalFeeShieldProposal`,
  the aliases `propose_send`, `propose_shield` and the previews return, are
  public, so a consumer can name them.

### Changed
- **Breaking:** the Zcash stack moves to the librustzcash NU7 release cohort,
  pinned exactly: `zcash_client_backend` 0.25.0, `zcash_keys` 0.17.0, `zcash_primitives` 0.31.0, `zcash_proofs` 0.31.0, `zcash_protocol` 0.11.0, `zcash_address` 0.14.0, `zcash_transparent` 0.11.0, and `zcash_pool_migration` 0.2.0, replacing their
  pre-releases. The cohort sets the NU7 mainnet activation height, 3,543,405,
  so a mainnet session crosses NU7 on the network's schedule and commits to
  the NU7 branch id `0x77190AD9` above it. Every type these crates export
  through zingolib's public API moves with them, so a consumer pins the same
  cohort.
- A unified address encodes with every receiver it carries, so a shielded
  address with a transparent receiver renders with it again in the address
  listing's `encoded_address` and wherever a wallet address is shown.
  `zcash_keys` 0.17.0 restored that to `UnifiedAddress::encode`; 7.0.0 had
  followed the pre-release, which omitted it.
- A proposal places change only in a pool the account's viewing key receives
  in, with transparent change as a P2PKH output: `LightWallet` answers the new
  `InputSource::get_change_receivers` from the account's unified viewing key,
  and the change strategies consult it. The greedy input selector also
  spends from a later shielded pool when the preferred pool's change alone
  would be dust, where it reported insufficient funds.
- `InputSource::select_spendable_notes` on `LightWallet` selects from the
  pools the input selector names alone. In 7.0.0 a request those pools could
  not cover was topped up from Sapling, Orchard and Ironwood in that order,
  and all-funds selection drew on every pool whatever the request named. The
  greedy input selector rejects a note from a pool it did not name, so the
  shortfall now reaches the consumer as insufficient funds.
- `wallet::expiry::NU7_TX_EXPIRY_DELTA` is `zcash_primitives`'
  `NU7_DEFAULT_TX_EXPIRY_DELTA` and the pre-NU7 delta is its
  `BLOSSOM_DEFAULT_TX_EXPIRY_DELTA`; the values, 120 and 40 blocks, are
  unchanged, and the builder's own default now agrees with the wallet's.
- `data::transaction_request_from_receivers` returns
  `Zip321Error::SproutRecipient` for a Sprout recipient, which ZIP 321
  forbids and `zip321` 0.10.0 refuses.
- **Breaking:** the pool migration schedule follows ZIP 318's NU7 scaling
  (zingo-adrs zingolib/0056, amended). Bucket boundaries are the chain's
  ZIP 318 grid, the multiples of `M` below the NU7 activation and of `3·M`
  from it, the transfer delays are drawn in reference blocks, and the
  canonical expiry grid spans three times as many blocks from activation,
  so every duration keeps its length in time at 25-second blocks. A bucket
  index is now the ordinal of a grid boundary, which equals `height / M`
  below the activation and departs from it above: the new
  `migration::BucketGrid`, built by `MigrationParams::grid` from the chain,
  answers `index_of` and `boundary_of` where `migration::bucket_index` took
  a modulus, and that function is gone; `TransmissionWindow` and
  `WindowReport` keep their `bucket_index` with the new meaning. The window
  times they estimate count 25 seconds a block from activation. A part
  whose window straddles the activation, the last bucket below it, is built
  against the activation height once the chain has crossed it, so its
  transaction commits to the branch the network validates; the heights a
  part was built against travel with the proof as `migration::ProvedPart`
  and are recorded unchanged. `MigrationParams` moves to version 3. A
  migration section written before this release is renumbered at read: an
  index below the activation is unchanged, a window above it that the grid
  does not open moves to the next boundary, and such an anchor is redrawn.
- A part that slipped past its window counts as within tolerance for two
  hours of chain time, 96 reference blocks, rather than 96 blocks.
- **Breaking:** `LightClient::attach_mixnet` and
  `LightClient::enable_mixnet_via_host` require a Session Indexer. The attach
  readiness round trip reaches the Session Indexer instead of the census
  member `zec.rocks`, so an Indexerless session refuses typed with
  `MixnetProxyError::NoSessionIndexer` before it dials anything (zingo-adrs
  zingolib/0063).
- Boot proves three exits, not four. The roles are PriceFetch,
  IndexerClient, and Spare, assigned in the order the exits confirm; the
  IndexerSweep role retired with the Server-Selection Sweep (zingo-adrs
  zingolib/0063). An online session whose exit directory offers fewer than
  three exits still refuses the enable.
- **Breaking:** every Transmission and every migration part goes to the Session
  Indexer over the resolved wire, as one pull under the existing retry policy
  (zingo-adrs zingolib/0063), over one transmit target for the whole send:
  the session's live indexer client on nakednet, or one SOCKS5 client over
  the mixnet. The Destination draw, the hedged race across Destinations, and
  the per-Destination Health filter are gone. An Indexerless session refuses
  a send, and a migration part, with `LightClientError::Offline` on every
  wire, where a ready mixnet once carried it to drawn Destinations; a
  bootstrapping or dead mixnet still refuses both with `MixnetNotReady`.
- **Breaking:** `lightclient::indexer_history::FaultDomain` and the attribution
  of a failed attempt move from `destination::health`, which is removed. The
  history no longer folds attempts into a Health.
- `LightClient::probe_destinations` probes the Session Indexer when no target
  is named, in place of the census's mixnet-reachable entries. An Indexerless
  session refuses with `LightClientError::Offline`, and a Session Indexer
  outside the `https` port 443 shape refuses with
  `LightClientError::IneligibleProbeTarget`, as a named target always did,
  where the probe used to answer with an empty list.
- `wallet::legacy::MAX_REORG` follows `pepper_sync::sync::MAX_REORG_ALLOWANCE`
  to 1000, so a legacy witness tree keeps 1000 checkpoints, and
  `LightWallet::clear_all` re-targets only the transactions confirmed more
  than 1000 blocks below the last known chain height.
- **Breaking:** `LightWallet::new` and `LightWallet::read` raise a birthday
  below Sapling activation to the activation height instead of failing, and a
  raise on read marks the wallet for saving. `WalletError::BirthdayBelowSapling`
  is removed.
- **Breaking:** `git_description`, and with it the Binding Layer's
  `get_version`, returns `zl_<crate version>_<sixteen characters>` on every
  commit, where the sixteen characters are the prefix of the Published Commit
  that the Maven version of the Android Prebuilt Bundle also carries. A build
  from a modified tree still appends `_dirty`. The five-character abbreviation
  is gone, and so is the release form `zl_<tag version>` that a `zingolib_v*`
  tag at HEAD produced. A consumer that parses or matches the descriptor must
  accept the new form. The build script and the workbench take the length and
  the abbreviation from one source file, `zingolib/short_commit.rs`.
- **Breaking:** `config::construct_indexer_uri` completes a server string
  without a scheme to `https://`, and a URI without a port to its scheme's
  default port (`:443` for `https`, `:80` for `http`), named by the new
  `config::HTTPS_DEFAULT_PORT`, `config::HTTP_DEFAULT_PORT`, and
  `config::DEFAULT_INDEXER_SCHEME` constants. The old completion to `http://`
  and `:9067` is gone: a bare `host` now reaches the indexer the census
  lists instead of a dead legacy port, and an explicit port is never
  rewritten.
- **Breaking:** `data::PollReport` gains the `Panicked(String)` variant, which
  `poll_sync` returns when the sync task panicked and tokio contained the
  panic. Every exhaustive match on `PollReport` needs an arm for it.
- **Breaking:** `LightClient::start_mixnet_session` returns
  `Result<mixnet::SessionStarted, mixnet::SessionStartError>` in place of
  `Result<(), TransportError>`. `SessionStarted` reports what the driver did:
  `OptedOut`, `Spawned { resolution }` with the `ProxyResolution` the one
  precedence rule chose, or `Attached { socks5_addr }`. `SessionStartError`
  carries the same provenance beside its cause, as `Spawn { resolution,
  source }` or `Attach { socks5_addr, source }`, so a consumer names the path
  and the rung of the precedence that chose it without resolving the path a
  second time.
- **Breaking:** `mixnet::provision::resolve_proxy_path` returns a
  `ProxyResolution`, the chosen path with its `ProxySource` (`Explicit`,
  `Environment`, `Bundled`, or `PathLookup { bundled_dir }`), in place of the
  bare path. `ProxyResolution` renders the path and its provenance through
  `Display`, and the `PathLookup` rendering names every source that was empty.

### Removed
- **Breaking:** the `zingolib::indexers` and `zingolib::netutils::indexers`
  re-exports of the indexer census, and the `destination::Correspondable`
  implementation for its `Indexer` entry. The census is deleted; the
  Default Indexer table in `zingo_netutils::default_indexer` replaces it,
  and `config::default_indexer_for` reads it (zingo-adrs zingolib/0063).
- `lightclient::select`, the Server-Selection Sweep runner:
  `LightClient::run_server_selection_sweep`, `ServerSelectionError`,
  `SweepProgress`, `SWEEP_HEIGHT_TOLERANCE`, `MAX_SWEEP_EXIT_DRAWS`, and
  `SURVEY_WAVE_WIDTH`; and `mixnet::sweep`, its pure judgment: `Selection`,
  `LiveCandidate`, `SurveyResult`, `RefusalTally`, `SweepError`,
  `live_cohort`, `select`, `healthy_draw_verdict`, `assigned_selection`, and
  `wave_order`. The Session Indexer receives every operation, so no survey
  selects one (zingo-adrs zingolib/0063).
- `destination::Operator`, which only the sweep's one-ticket-per-operator
  draw consumed.
- The `sweep_harness` test target.
- **Breaking:** `destination::servers` (`DestinationServerSet`, `IndexerConfig`,
  `Trust`, `Role`, `Location`, `Transport`, `Draw`, `NoEligibleDestinations`),
  `destination::rotation`, `destination::health`, and
  `destination::same_operator`; the `config::{IndexerConfig, Location, Role,
  Trust}` re-exports; `ClientConfigBuilder::{add_indexer,
  set_remote_indexer_trust, set_migration_transmission_uri}` and
  `ClientConfig::{indexers, remote_indexer_trust, migration_transmission_uri}`;
  `LightClient::{add_indexer, set_destination_servers_for_tests}`; and
  `LightClientError::{NoEligibleDestination,
  MigrationTransmissionTargetIsSyncEndpoint}` (zingo-adrs zingolib/0063).
- **Breaking:** remove `wallet::keys::legacy::extended_transparent` from the public API. The module is crate-private: its `ExtendedPrivKey` and `ExtendedPubKey` hold the 32 secret-key bytes or the 33 compressed-point bytes and the 32-byte chain code the wallet file stores, and each reader validates the scalar or the point through the `zcash_transparent` account key types before the wallet loads. `Debug` prints a BLAKE2b digest of both fields. The derivation API (`KeyIndex`, `with_seed`, `derive_private_key`, `derive_public_key`, `get_ext_taddr_from_bip39seed`), which nothing called, is gone. zingolib no longer depends on `secp256k1`, `hmac` or `sha2` directly.

### Fixed
- On Linux and other non-macOS, non-Windows desktops, a wallet left in the
  legacy default directory `~/.zcash` is found again. The default moved to the
  user's data directory (`~/.local/share/.zcash`) and nothing carried existing
  wallets over, so a consumer updating past that change failed to open them
  with `ENOENT`. `ClientConfigBuilder::build`, when it uses the default
  directory, copies the named wallet file over from `~/.zcash` (with its chain's
  subdirectory) when it is only there. Only that file is copied, never the
  directory, which zcashd also uses. The copy is staged and renamed into place,
  and the original is kept.
- `poll_sync`, the save poll, `shutdown_save_task` and the wallet write no
  longer `expect` on a task's join handle. Under `panic = "unwind"` tokio
  contains a task's panic, the join yields an error, and the old `expect`
  re-raised the panic on the caller's thread, under the FFI's client lock,
  which poisoned the lock for the rest of the session. A panicked save task
  restarts, as a failed one does, and the poll reports the panic as an
  `io::Error`.
- `migrate_to_ironwood` reconciles once more after its last part confirms,
  so the migration it returns reports the `Complete` phase. Reconciliation
  judges completion on the persisted part states, and the pass that promotes
  the parts to `Confirmed` cannot also complete the migration, so the one-call
  returned with the phase still `PartsScheduled`.
- The two-phase migration twin mines the mock chain to the first Ironwood-era
  transmission window before the one-call and two buckets past each block that
  confirms transactions, the spans the state machine requires between the
  activation, a note's confirmation and a part that anchors on it. The twin's
  regtest ancestor was ignored and never ran.

## [7.0.0] - 2026-10-15

### Added

- `perspective::sync_progress`, the sync-progress editorial types.
  `SyncProgress`, built from a `pepper_sync::sync::SyncStatus`, derives the
  total block and output percentages the engine reported before: the exact
  ratio on a percentage scale, clamped, reading complete over an empty span
  once sync has started and one step short while nullifiers await retrieval.
  `SessionReport`, built from a `pepper_sync::sync::SyncResult`, derives the
  session's total output percentage by the same rule. Both render the
  `Display` text and the `json::JsonValue` document pepper-sync rendered
  before, with `total_blocks` added to the status document and the two
  output totals added to the result document.
- `wallet::expiry`, the transaction expiry delta: `tx_expiry_delta` and
  `tx_expiry_height` answer for a target height, and `NU7_TX_EXPIRY_DELTA` is
  the delta from NU7 activation.
- `testutils::mock_activation_heights` and `mock_activation_heights_with`, the
  era the in-process tests run under: every network upgrade through NU7 at
  height 1. `testutils::mock_indexer::MockChain::new` and
  `SyntheticWalletBuilder` take it in place of `ActivationHeights::default`,
  which leaves NU7 off.
- `utils::system_rng`, the one constructor of the operating system's
  randomness every signing and proving site draws from.
- `wallet::keys::unified::encode_ufvk`, the string encoding of a unified full
  viewing key for a chain.
- Add `data::ServerInfo::from_lightd_info`, the mapping from an indexer's `LightdInfo` to a `ServerInfo` that `LightClient::info` carried inline, so a consumer holding a `LightdInfo` from its own request builds the same record.
- The `netutils` funnel re-exports `TimeoutExpired`, the marker tonic leaves in a status's source chain when the client's own request deadline fired, so a consumer tells a timed-out request apart from a verdict the indexer returned.
- Add `LightWallet::read_chain`, the chain a wallet file was written for, read from the header of version 32 and later files and by a full read under each chain for older ones.
- Add `wallet::disk::ChainMismatch`, carried inside the `io::Error` that reading a wallet file for another chain returns, so the failure can be told apart without its message.
- Add `LightClient::sync_to_tip_and_await`, which syncs to the chain tip and returns whatever the stored `shutdown_on_completion` setting is. The override applies to that sync only and the stored sync config is not modified. A running or paused sync is stopped and awaited first, and is not relaunched.
- Add `mixnet::TransmitPolicy` (`Mixnet`, `Nakednet`), the per-session send route choice, with `LightClient::transmit_policy` and `set_transmit_policy`. Every session starts under `Mixnet`; `MixnetStartPolicy::OptedOutThisSession` sets `Nakednet`, and `enable_mixnet`, `enable_mixnet_via_host`, and `attach_mixnet` set `Mixnet` before the transport exists, so sends refuse during the bootstrap. A failed enable restores the policy the session had before.
- Add `mixnet::resolve_mixnet_only_route` and `LightClient::mixnet_only_route`, the route of the price fetch and the liveness probe: the conduit while `Ready`, a typed refusal otherwise.
- Add `mixnet::resolve_send_route` and `LightClient::send_route`, the route of a transmission under the transmit policy: nakednet at once under `Nakednet`, the mixnet-only outcome under `Mixnet`.
- Add continuous sync (ADR 0051) via pepper-sync's `SyncConfig::shutdown_on_completion`. With it unset, sync stays running after reaching the chain tip and scans newly mined blocks until `SyncMode::Shutdown` is set.
- Add `wallet::keys::WalletKind` and `LightWallet::kind`, the wallet's key material as one of `Mnemonic`, `SpendingKey`, `ViewingKey` with the receivers the key holds, or `NoKeys`, or `KeyError::NoAccountKeys` for a wallet without account zero. zingo-cli and the FFI each computed this themselves.

### Changed

- `SaplingParams` is a plain struct whose `SPEND` and `OUTPUT` constants are
  the embedded Sapling proving parameters, read by `include_bytes!` straight
  from the parameter cache the build script downloads into. `SaplingParams::get`
  and the `rust-embed` dependency are gone, the build script no longer writes
  into the source tree, and `zingolib/zcash-params/` is no longer a tracked
  stub; delete any stale copy there by hand.
- The Sapling prover is parsed from the embedded parameters on the first
  Sapling proof of a transaction build and dropped with the build. A build
  with no Sapling spend and no Sapling output never parses it, which removes
  about a second from every Orchard-only and Ironwood-only send. A build with
  one parses about 51 MB of parameters and frees them when the build ends.
  Before, every build parsed the parameters, after copying them to the heap.
- A transaction targeting a height at or above the NU7 activation expires 120
  blocks past its target, the delta ZIP 203 and ZIP 218 recommend for
  25-second blocks, where it expired 40 blocks past. Below the activation,
  and on a chain that never activates NU7, the delta stays 40. Every build
  site passes the delta explicitly: sends, the transparent op_return send,
  migration note splitting, and the cap of the offline-signing lift. A
  proposal holding a step shaped like a canonical ZIP 318 crossing leaves the
  expiry to the backend, which gives such a step the ZIP's rolling expiry and
  refuses any other. The canonical expiry of a ZIP 318 migration part is
  unchanged.
- A receiver that sync discovers at an address index keeps the stored
  address's expiry height and expiry time when it is merged into that
  address. The merge rebuilt the address from its receivers alone and dropped
  the metadata, which the wallet's addresses carry none of today.
- The change memo of a send records recipient unified addresses through
  `zingo_memo::create_wallet_internal_memo`, so a ZIP 316 Revision 2 recipient
  is recorded with its revision and metadata in a version 2 memo, and every
  other send keeps writing the version 1 memo earlier releases read. The memo
  no longer records refund address indexes, which no reader consumed. When
  the recipients outgrow the memo field, the memo records those that fit and
  an error is logged naming how many it holds; the send proceeds either way.
- **Breaking:** the Zcash stack moves to the librustzcash NU7 pre-release
  cohort, pinned exactly: `zcash_client_backend` 0.25.0-pre.1, `zcash_keys` 0.17.0-pre.1, `zcash_primitives` 0.31.0-pre.1, `zcash_proofs` 0.31.0-pre.1, `zcash_protocol` 0.11.0-pre.0, `zcash_address` 0.14.0-pre.1, `zcash_transparent` 0.11.0-pre.1, `zcash_encoding` 0.5, `zcash_note_encryption` 0.5, `zcash_script` 0.6, `orchard` 0.16, `sapling-crypto` 0.9, `incrementalmerkletree` 0.9, `shardtree` 0.8, `zip32` 0.3, `bip32` 0.6, `jubjub` 0.11, `secp256k1` 0.33, `rand` 0.10, and `zcash_pool_migration` 0.2.0-pre.1.
  The cohort knows NU7 on testnet (activation height 4,465,026, consensus
  branch id `0x77190AD9`), so a testnet transaction built above that height
  now carries the branch id the network accepts. Mainnet has no NU7 height
  in this cohort. Every type these crates export through zingolib's public
  API moves with them, so a consumer pins the same cohort.
- **Breaking:** `ChainType::activation_height` answers `NetworkUpgrade::Nu7`
  on a regtest chain from `ActivationHeights::nu7`.
- The wallet draws transaction randomness from `utils::system_rng`, the
  operating system's generator unwrapped, where it passed `rand::rngs::OsRng`.
  `rand` 0.10 removed that type and made the system generator fallible.
- `wallet::keys::unified::UnifiedKeyStore` serializes a unified full viewing
  key through `encode_ufvk`, which encodes at ZIP 316 Revision 0 when that
  revision can carry the key and at Revision 2 otherwise.
- A `migration` value transfer now carries the sum of the Ironwood notes the transaction delivered to the wallet, the amount migrated, where it carried the whole self-received sum including any Orchard change. The FFI spliced this value in after the fact; the value transfer now states it directly.
- `lightwallet-protocol` moves to 0.4.0, the upstream rev whose committed
  bindings carry the Ironwood proto fields. No workspace enables
  `rebuild-proto` any longer, so a build of zingolib no longer needs protoc.
- **Breaking:** the term clearnet is renamed nakednet in every public name. The `Clearnet` variant of `MixnetRoute`, `TransmitRoute`, `AttemptRoute`, `Transport`, `TransmissionRoute` and `MigrationWire` is now `Nakednet`. `LightClient::consent_to_clearnet_for_tests` and `LightClient::new_clearnet_consented` are now `consent_to_nakednet_for_tests` and `new_nakednet_consented`.
- `LightClient::go_offline` stops an in-flight sync as `stop_sync` does and waits for the engine to return, where it used to abort the sync task. An abort could cancel the engine partway through a batch and leave the wallet holding part of that batch's updates. `go_offline` now returns after the engine has processed its current batch.
- `LightClient::pause_sync`, `stop_sync`, `resume_sync`, `pause_sync_scoped` and the pause guard's drop move the sync mode through `SyncMode::transition` and `SyncMode::apply`, one atomic exchange each, so a `Shutdown` the engine sets at completion between the read and the write is kept instead of overwritten.
- The Zcash stack moves to its latest releases: `zcash_client_backend` 0.24.0,
  `zcash_primitives` 0.30.1, `zcash_protocol` 0.10.6, `zip321` 0.9.0, and
  `zcash_pool_migration` 0.1.0, which the ZIP 318 movement tripwire now adjudicates.
  Every move stays inside the semver range the manifests already allowed, so a
  consumer need not change.
- `migrate_to_ironwood` and `migrate_immediately` sync with `sync_to_tip_and_await`, so they return when the wallet is configured for continuous sync. A running sync is stopped first and is not relaunched; the caller relaunches it with `LightClient::sync`.
- `max_send_value` is for display only. To send the whole balance, call `propose_send_all` and then `send_stored_proposal`. A `propose_send` request for the reported amount can be refused by the input selector.
- **Breaking:** `update_current_price` is mixnet-only again. `Indicator::SwitchedOff` refuses it as `MixnetNotReady::Unattached` and the transmit policy has no effect on it.
- **Breaking:** transmissions and migration parts follow the transmit policy rather than `Indicator::SwitchedOff`. `consent_to_nakednet_for_tests` sets the policy instead of switching the transport off.
- **Breaking:** `MixnetNotReady::Unattached` no longer offers switching off as a remedy in its message.
- Default wallet settings (`ClientConfigBuilder::default` and wallets read from files without stored settings) use `TransparentAddressDiscovery::default()` instead of `minimal()`, and set `shutdown_on_completion` to `false`, so sync runs continuously by default.
- Wallet file serialized version bumped to 44; the stored `SyncConfig` now includes `shutdown_on_completion`. Versions up to 44 are read.
- Wallet file serialized version bumped to 45; the stored `SyncState` now includes the transparent scan floor. Versions up to 45 are read.
- Reading a wallet file fails with an `InvalidData` error when a pepper-sync, zingo-status or zingo-price type in it has a serialized version above the one this build writes. A change to one of those versions no longer takes a new wallet file version.
- zingolib sets `shutdown_on_completion` to `false` by default. Wallet files from earlier versions, which lack the `shutdown_on_completion` byte, read it as `false`, so existing wallets also sync continuously. Consumers must set the sync config accordingly before each call to sync. Otherwise, awaiting a sync that is expected to return at the chain tip will wait indefinitely.
- **Breaking:** `testutils::mock_indexer::MockNet::client` takes an `Option<WalletSettings>`; `None` uses `default_test_wallet_settings`, which now sets `shutdown_on_completion` to `true`.
- **Breaking:** the values of `LightWallet::outpoint_map`, and the scan
  targets `LightWallet::clear_all` and the legacy wallet import add, are
  `pepper_sync::wallet::ScanTarget` with private fields, constructed through
  `ScanTarget::new(block_height, Option<TxId>)` and read through its
  accessors. A wallet file written before the change still loads.

### Removed

- **Breaking:** remove `LightWallet::get_filtered_balance_mut`, which no code called with a mutating filter. Use `LightWallet::get_filtered_balance`, which keeps its `Fn` bound.
- **Breaking:** remove the `zennies_for_zingo` parameter from `LightClient::propose_send_all` and `LightClient::max_send_value`, since upstream send-max cannot carry a second payment.
- **Breaking:** remove `mixnet::resolve_route` and `LightClient::mixnet_route`, replaced by the two resolvers above.
- **Breaking:** remove the `sync::sync_status` re-export of `pepper_sync::sync_status`. Use `LightClient::latest_sync_status` or `pepper_sync::sync_status` directly.
- **Breaking:** remove `PriceFetchRoute::Nakednet` and `LightClientError::ProbeRequiresMixnet`, both unreachable once the price fetch and the probe are mixnet-only.

### Fixed

- `LightWallet::spendable_balance` and note selection require the anchor's
  shard to be scanned as well as the note's. The witness path's right-hand
  siblings are computed from the anchor's shard up to the anchor, so a note in
  a scanned shard could count as spendable while its witness could not be
  built. `InputSource::anchor_computable` checks the anchor's shard, where it
  checked the birthday shard, which is what the backend's canonical crossing
  proposal asks of it. (#2953)

## [6.0.0] - 2026-09-07

### Added
- Add `LightClient::from_bytes` to build a client from in-memory wallet bytes.
- Add ZIP 318 Orchard to Ironwood migration in `lightclient::migrate`: `plan_immediate_migration`, `quick_immediate_migration`, `plan_note_split`, `quick_split`, `plan_ironwood_migration`, `start_ironwood_migration`, `execute_due_parts`, `transmit_due_parts`, `auto_transmit_if_due`, `reconcile_migration`, `catch_up_migration`, `reschedule_parts`, `cancel_ironwood_migration`, `migration_status`, `window_timeline`, `split_progress_handle`, `batch_progress_handle`.
- Add `wallet::migration` (plans, parts, denominations, buckets, schedule, persisted state). The wallet file's migration section carries its own version, 4.
- Add `ironwood_notes`, `outgoing_ironwood_notes` and `is_orchard_to_ironwood_migration` to summaries.
- Add `mixnet` module and the off-by-default `nym` feature for Nym mixnet transport.
- Add `LightClient::enable_mixnet`, `enable_mixnet_via_host` (via `mixnet::acquire::ProxyHosting`) and `attach_mixnet`, all returning `mixnet::acquire::TransportError`.
- Add `mixnet::Indicator` with six states, including `PreviouslyProvenThisEpoch`, and `LightClient::read_mixnet_indicator`.
- Add `mixnet::MixnetConduit`, `LightClient::mixnet_conduit`, `mixnet::resolve_route` and `MixnetRoute`.
- Add Proven Client acquisition: every client must complete a Sentinel check before first use. When all attempts fail, acquisition returns `TransportError::NoProvenExit`.
- Add `NodeHealthIndex` of per-exit `Proven` / `Failed` observations to order Clutch draws.
- Add Standing Client failover and a rotation watchdog on `[CLIENT_ROTATION_MIN, CLIENT_ROTATION_MAX]`, driven by `rotation_verdict` on `ProxyHosting` and `TransportAcquirable`.
- Add `client_rotation_min` and `client_rotation_max` to `MixnetTiming`.
- Add `mixnet::speed` (`SpeedPrioritized`, `run_speed_prioritized`, `MAX_SPEED_EXIT_DRAWS`) and `lightclient::select::SURVEY_WAVE_WIDTH`.
- Add the Server-Selection Sweep: an unpinned online session selects its sync indexer from the indexers that responded as healthy. `go_offline` aborts it.
- Add `SurveyResult::refusal` and `SweepError::EmptyCohort::causes`.
- Add `zingolib::destination` module: `Correspondable`, `Host`, `Operator`, `NoEligibleDestinations`, and the session Exit Pool.
- Add hedged send escalation: `TRANSMISSION_HEDGE_INTERVAL`, at most `RESERVATION_CLUTCH_SIZE` pulls in flight, six Destinations at most.
- Add `OutputLockStore` implementation for `LightWallet`.
- Add `lightclient::SaveShutdown` (`ShutDown`, `NotRunning`).
- Add `LightClientError::ProbeRequiresMixnet` and `MixnetProxyError::NoExits`.
- Add typed `mixnet::ExitNodeId` (`parse`, `TryFrom<String>`, `BlankExitNodeId`).
- Add `MixnetPriceFetch::route: PriceFetchRoute` (`Mixnet` or `Nakednet`).
- Add `NetOpStage::ProxyLaunch` death detail for a `nym-proxy` that dies before its stdout protocol.
- Add `zingo_netutils::Socks5Indexer::get_latest_block`.
- Add `perspective` feature (off by default) and `zingolib::perspective` module.

### Changed
- **Breaking:** bump `zcash_primitives` and `zcash_proofs` to 0.30, `zcash_transparent` to 0.10, `zcash_keys` to 0.16, `zcash_client_backend` to 0.24.0-rc.7, and `zcash_pool_migration` to the published 0.1.0-rc.7.
- **Breaking:** source ZIP 318 constants from `zcash_protocol::zip318`, set `ANCHOR_AGE_CAP` to 4, and set the transfer-delay mean to 66 blocks.
- **Breaking:** rename `MIGRATION_MAX_DENOMINATION_ZEC` to `DENOM_CAP` and `RESIDUAL_MIGRATION_MIN` to `MAX_RESIDUAL_VALUE`, both `Zatoshis`.
- **Breaking:** rename "broadcast" / "witness" to "transmission" / "destination": `migration_broadcast_uri` to `migration_transmission_uri`, `BroadcastClient` to `TransmissionClient`, `BroadcastError` to `PartTransmissionError`, `BroadcastWindow` to `TransmissionWindow`, `SplitStep::RoundBroadcast` to `RoundTransmitted`, `MigrationBroadcastTargetIsSyncEndpoint` to `MigrationTransmissionTargetIsSyncEndpoint`, `NoEligibleBroadcastIndexer` to `NoEligibleDestination`, `probe_broadcast_indexers` to `probe_destinations`, `broadcast_due_parts` to `transmit_due_parts`, `auto_broadcast_if_due` to `auto_transmit_if_due`, `TransmitRoute::Mixnet::witness` to `destination`, `mixnet::broadcast` to `mixnet::destination_rotation`, `lightclient::migrate::{broadcast_grpc, broadcast_route}` to `{transmission_grpc, transmission_route}`.
- **Breaking:** remove the default server: `config::construct_indexer_uri` takes `String`.
- **Breaking:** rename `mixnet::MixnetMode` to `mixnet::Indicator`, `UnknownMixnetModeToken` to `UnknownIndicatorToken`, `LightClient::mixnet_mode` to `read_mixnet_indicator`.
- **Breaking:** rename `MAX_DIARY_ATTEMPTS` to `MAX_HISTORY_ATTEMPTS`.
- **Breaking:** route `LightClient::update_current_price` over nakednet when Mixnet Mode is switched off, and refuse with `MixnetNotReady` in `Unattached`, `Bootstrapping` and `Died`.
- **Breaking:** stop writing the fetched price to the wallet. The price is returned only in `MixnetPriceFetch`.
- **Breaking:** compile the price fetch only with the `nym` feature.
- **Breaking:** move `ProxyHosting`, `HostedTransport`, `HostRefusal` and `HostedProvider` to `zingo_netutils::provider`, re-exported from `mixnet::acquire`.
- **Breaking:** make `wallet::migration::parts::ProveOnce` a struct, held as `Box<ProveOnce>` in `PrepareResult::Ready::prove`.
- **Breaking:** type the SOCKS5 endpoint as `std::net::SocketAddr` throughout, including `switch_on_mixnet_for_tests`, and indexer endpoints as `destination::Host`.
- **Breaking:** carry error sources as `source()` links instead of embedded text in `LightClientError`, `SendError`, `PriceError` and `TransportError`.
- **Breaking:** reduce `lightclient::select::ServerSelectionError` to `Speed` and `Selection`.
- **Breaking:** add `PriceError::Speed`.
- **Breaking:** move `ValueTransfer`, the finsight rollups and the `value_transfers` / `messages_containing` / `finsight` / `do_total_*` methods to `zingolib::perspective`. The `testutils` feature enables `perspective`.
- **Breaking:** keep Health always on, in memory and session-scoped. `IndexerAttempt` gains `phase`.
- **Breaking:** bind one exclusive exit per Transmission pull on a spawned session.
- Change `config::ClientConfigBuilder::build` to return a `Result`.
- Change the wallet file format to version 42. Versions 32 to 43 are read.
- Classify a transport failure whose text says its deadline elapsed as a timeout.

### Removed
- **Breaking:** remove the on-disk indexer diary, the `nym-diary` feature, `LightClient::set_indexer_diary`, `IndexerHistoryHandle::{beside_wallet, is_recording}` and `IndexerAttempt::exit`.
- **Breaking:** remove responsiveness classes: the type parameter on `enable_mixnet`, and the `mixnet` re-export of `PrioritisePrivacy`, `PrioritiseSpeed`, `Responsiveness`.
- **Breaking:** remove Destination Pool member-keeping and go-online background refills.
- **Breaking:** remove `DEFAULT_INDEXER_URI` and `DEFAULT_INDEXER_URI_TESTNET`.
- Remove `LightClientError::PriceFetchRequiresMixnet`.
- Remove `MixnetRoute::socks5_proxy`.
- Remove `mixnet::IP_CORRELATION_DISCLAIMER`.
- Remove `mixnet::sweep::{indexer_lanes, opening_wave_timed_out}`.
- Remove `wallet::LightWallet::update_current_price`.
- Remove `TransactionSummary::balance_delta`, `TransactionSummaries::paid_fees` and `TransactionSummaries::txids` (#2612).

## [5.0.0] - 2026-06-10

### Added
- `lightclient::LightClient::poll_sync_recovery()` — polls the sync task and,
  if it failed, returns `(SyncRecoveryObservables, String)` with the recommended
  recovery action and error description. Primary entry point for consumers
  (CLI, mobile, PC) to handle sync failures.
- impl TryFrom<&str> for `config::ChainType`
- `config::InvalidChainType`
- `lightclient::WalletMeta`: new public struct wrapping `LightWallet` with metadata and immutable wallet data
  stored outside the lock.
- `lightclient::LightClient`:
  - `chain_type` method: lock-free access to `ChainType`
  - `birthday` method: lock-free access to wallet birthday as `u32`
  - `mnemonic_phrase` method: lock-free access to the wallet's mnemonic phrase
  - `wallet_path` method returns wallet file path
  - `wallet_dir` method returns path to directory which holds wallet file
  - `wallet` method: returns `&Arc<RwLock<LightWallet>>`, replacing the former public field
  - `indexer: GrpcIndexer` field: owning the indexer connection directly
  - `backup_wallet_file` method to replace `ZingoConfig` method
  - updated `Debug` impl
- re-export `zingo_common_components::protocol::ActivationHeights` so test crates can unify zingo common types with
  zingolib lightclient construction
- `wallet::utils`: added `get_zcash_params_path` fn to replace `ZingoConfig` method.
- `config::WalletConfig` enum: replaces functionality of `wallet::WalletBase`. now encapsulates all wallet config for creation
  of a `wallet::Lightwallet` for each variant i.e. from seed or ufvk
- `testutils::default_test_wallet_settings`
- `wallet::WalletSettings`: `default` impl

### Changed
- Upgraded `zingo-netutils` from 3.0.0 to 5.0.1:
  - proto types now come from `lightwallet-protocol` via `zingo_netutils::lightwallet_protocol`.
  - `globally-public-transparent` feature gates are enabled.
- `lightclient::LightClient`:
  - `new` now installs the rustls ring crypto provider (idempotent) since
    `GrpcIndexer::new` pre-builds a TLS endpoint at construction time.
  - `indexer_uri` now returns `&http::Uri` instead of `Option<&http::Uri>`.
  - `set_indexer_uri` now returns `Result<(), zingo_netutils::GetClientError>` and
    constructs a new `GrpcIndexer` internally (`set_uri` was removed upstream).
  - `server_uri`: renamed `indexer_uri`
  - `set_server`: renamed `set_indexer_uri`
  - `pub wallet: Arc<RwLock<LightWallet>>` field is now private. replaced by `wallet` method.
  - `new` constructor: removed `chain_height` parameter which is now within the config
- `lightclient::error::LightClientError`: removed `TorClientError` variant.
- `config` module:
  - `ChainType`:
    - `Regtest` activation heights tuple variant field changed from zebra type to zingo common components type.
    - `fmt::Display` impl changed to give full network type names.
    - `zcash_protocol::consensus::Parameters` impl is no longer public to constrain external types in public API.
  - `ZingoConfig`:
    - renamed: `ClientConfig`
    - `wallet_settings` and `no_of_accounts` fields replaced by `wallet_config` field
    - `network_type` field renamed `chain_type`
    - reworked. public fields now private with public getter methods to constrain public API:
      - `wallet_dir` replaces `get_zingo_wallet_dir`
      - `chain_type` method replaces `chain` field
      - `indexer_uri` method replaces `lightwalletd_uri` field and `get_lightwalletd_uri` method
      - `build` renamed `builder`
      - `wallet_settings` and `no_of_accounts` methods replaced by `wallet_config` method
      - `get_zcash_params_path` replaced by `utils::get_zcash_params_path` fn
      - `backup_existing_wallet` replaced by `LightClient::backup_wallet_file`
  - `ClientConfigBuilder::build`: default `indexer_uri` is now `DEFAULT_INDEXER_URI`
    (`https://zec.rocks:443`) instead of an empty URI, since `GrpcIndexer::new`
    validates the scheme at construction.
  - `ZingoConfigBuilder`:
    - renamed: ClientConfigBuilder
    - reworked. public fields now private with public setter methods to constrain public API:
      - `create` renamed `build`
  - `DEFAULT_LIGHTWALLETD_SERVER` const: renamed `DEFAULT_INDEXER_URI`
  - `DEFAULT_TESTNET_LIGHTWALLETD_SERVER` const: renamed `DEFAULT_INDEXER_URI_TESTNET`
  - `DEVELOPER_DONATION_ADDRESS` const: moved to lib.rs
  - `ZENNIES_FOR_ZINGO_DONATION_ADDRESS` const: moved to lib.rs
  - `ZENNIES_FOR_ZINGO_TESTNET_ADDRESS` const: moved to lib.rs
  - `ZENNIES_FOR_ZINGO_REGTEST_ADDRESS` const: moved to lib.rs
  - `ZENNIES_FOR_ZINGO_AMOUNT` const: moved to lib.rs
  - `get_donation_address_for_chain` fn moved to lib.rs and renamed `get_zennies_for_zingo_address`
      now takes `ChainType` instead of `&ChainType`
  - `construct_lightwalletd_uri` fn: now returns result for handling URI errors
- `wallet::LightWallet`:
  - `pub network: ChainType` field is now private. Use `LightClient::chain_type()`.
  - `pub birthday: BlockHeight` field is now private. Use `LightClient::birthday()`.
  - `new` constructor:
    - `network` parameter renamed `chain_type`
    - `wallet_base`, `birthday` and `wallet_settings` fields replaced by `wallet_config` field
  - new wallet serialization version 41 due to changes to chain type fmt::Display. chain type is now encoded as u8 and output indexes changed to u32.
  - `update_current_price` method no longer takes `tor_client` parameter.
- `wallet::keys::unified::UnifiedKeyStore`:
  - `new_from_seed` method: `network` parameter renamed `chain_type` and now takes `ChainType` instead of `&ChainType`
  - `new_from_mnemonic` method: `network` parameter renamed `chain_type` and now takes `ChainType` instead of `&ChainType`
  - `new_from_ufvk` method: `network` parameter renamed `chain_type` and now takes `ChainType` instead of `&ChainType`
- `wallet::disk`:
  - serialized version incremented to 41 for serializing output indexes as u32 and chain types as u8 instead of string.
  - `read` module: `network` parameter renamed `chain_type`
- `wallet::error::WalletError`: added `WalletAlreadyCreated` variant
- `wallet::error::KeyError`: added `InvalidMnemonicPhrase` variant
- `wallet::summary::data`:
  - `NoteSummary`: `output_index` field is now u32.
  - `OutgoingNoteSummary`: `output_index` field is now u32.
  - `CoinSummary`: `output_index` field is now u32.
  - `OutgoingCoinSummary`: `output_index` field is now u32.
- `wallet::output::OutputRef`: `output_index` method now returns u32.

### Removed
- `regtest` feature: production binaries can now be tested in regtest mode.
- `config` module:
  - `DEFAULT_LOGFILE_NAME` constant
  - `ZingoConfig`:
    - `logfile_name` method
    - `get_log_config` method
    - `get_log_path` method
    - `create_testnet` method
    - `create_mainnet` method
    - `create_unconnected` method
  - `ZingoConfigBuilder`:
    - `set_logfile_name` method
  - `ChainFromStingError`: replaced by `InvalidChainType` error struct.
  - `chain_from_str`: replaced by impl TryFrom<&str> for `ChainType`
  - `ZingoConfig`:
    - `get_wallet_with_name_pathbuf`
    - `get_wallet_with_name_path`
    - `wallet_with_name_path_exists`
    - `get_wallet_pathbuf`
    - `wallet_exists(`
  - `DEFAULT_LOGFILE_NAME` constant.
  - `ZingoConfig`:
    - `logfile_name` field
    - `logfile_name()` method
    - `get_log_config()` method
    - `get_log_path()` method
  - `ZingoConfigBuilder::set_logfile_name()` method.
  - `load_clientconfig`: replaced by zingo config builder pattern (`ZingoConfigBuilder`)
- `wallet::LightWallet`: `mnemonic` method.
- `testutils::lightclient::new_client_from_save_buffer`
- `wallet::WalletBase`: no longer public. public functionality replaced by `config::WalletConfig`
- `lightclient::LightClient`:
  - `create_from_wallet` constructor: no longer needed as now covered by `new` due to config rework
  - `create_from_wallet_path` constructor: no longer needed as now covered by `new` due to config rework
  - `tor_client` method. Tor no longer supported. To be replaced by nym in coming release.
  - `create_tor_client` method.
  - `remove_tor_client` method.
- `testutils::build_fvk_client`

## [4.0.0] - 2026-06-05

### Changed
- `lightclient::error::LightClientError`: added `SyncLaunchErrror` variant.
- `data::Receiver`: From impl for Payment is now a TryFrom

## [3.0.1] - 2026-03-26

## [3.0.0] - 2026-03-02

### Added
- `lightclient::error::TransmissionError`: moved from `wallet::error` and simplified to much fewer variants more specific
to transmission.
- `wallet`: publicly re-exported `pepper_sync::config::{PerformanceLevel, SyncConfig, TransparentAddressDiscovery, TransparentAddressDiscoveryScopes}`

### Changed
- `lightclient::LightClient::new`: no longer recommends the `chain_height` parameter to actually be {chain height - 100}. consumers should input the current chain height.
- `lightclient::error::LightClientError`:
  - `SyncError` fmt display altered
  - `SendError` variant added
  - `FileError` removed From impl for std::io::error
- `lightclient::error::SendError` - now includes all error types related to sending such as transmission and proposal errors.
- `wallet::LightWallet`:
  - removed `send_progress` field
  - `remove_unconfirmed_transactions` method renamed to `remove_failed_transactions` and now only removes transactions with the
new `Failed` status. Also now returns `wallet::error::WalletError`. No longer resets spends as spends are now reset when
a transaction is updated to `Failed` status. Transactions are automatically updated to `Failed` if transmission fails 4 times or
if the transaction expires before it is confirmed. Spends locked up in unconfirmed transactions for 3 blocks will also be reset
to release the funds, restoring balance and allowing funds to be spent in another transaction.
  - added `clear_proposal` method for removing an unconfirmed proposal from the wallet.
- `wallet::error::WalletError`:
  - added `ConversionFailed` variant
  - added `RemovalError` variant
  - added `TransactionNotFound` variant
  - added `TransactionRead` variant
  - added `BirthdayBelowSapling` variant
  - `TransactionWrite` removed From impl for std::io::error
  - `CalculateTxScanError` include fmt display of underlying error in fmt display
  - `ShardTreeError` fmt display altered
- `wallet::error::ProposeShieldError` - renamed `Insufficient` variant to `InsufficientFunds`
- `wallet::utils::interpret_memo_string`: changed name to `memo_bytes_from_string`. No longer decodes hex. Memo text will be displayed as inputted by the user.

### Removed
- `lightclient::LightClient::resend` - replaced by automatic retries due to issues with the current `resend` or `remove` user flow.
- `lightclient::LightClient::send_progress`
- `lightclient::error::QuickSendError`
- `lightclient::error::QuickShieldError`
- `lightclient::send_with_proposal` module - contents moved to `send` (parent) module.
- `wallet::send::SendProgress`
- `wallet::error::RemovalError` - variants added to `WalletError`
- `wallet::error::TransmissionError` - moved to `lightclient::error` module
- `error` module - unused

## [2.1.2] - 2026-01-14

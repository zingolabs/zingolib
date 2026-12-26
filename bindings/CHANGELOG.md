# Binding Layer changelog

The workbench tool `binding-changelog` writes every section below, one per entry
of `bindings/published.toml`, from the lines that the entry's audited crate changelogs
gained after its `Since` commits, up to the entry's commit, which the
section heading names, each under the headings it sits beneath in its
changelog. The `Since` commits of an entry are the earlier entries that
are ancestors of its commit and of no other such entry (the first entry
names its own). A release line candidate therefore follows the candidate
it fixes, not the last entry, and the first entry after the line merges
back follows both the line's candidate and the last entry of `dev`, with
the lines that neither had. The check in CI regenerates every section
and fails when the committed file differs. The
audited crates of an entry are the two Binding Layer crates and their
direct dependencies in this repository at the entry's commit, as the
publish workflow recorded them from `cargo metadata`; each section names them
in its `Audited` line. A change in another crate of this repository appears
only where one of those changelogs records it.

## 113b4aab8def24c452ccfea3e3aab47bc20bb812

Since c75d5c0c3073a929ac3b6a2cee57f2e6c78d1aff.

Audited `zingolib-ffi`, `zingolib`.

### zingolib-ffi

#### [Unreleased]

##### Changed
- **Breaking:** `nym_http_get(url, headers, limits)` and
  `nym_http_post(url, headers, body, limits)` take the request headers as a
  list of `HttpHeader { name, value }`. The `content_type` argument of
  `nym_http_post` is gone: pass `content-type` in `headers`. A repeated name
  is sent once per entry. The entries of one name keep the order given. They
  are sent together, at the place of the first entry of that name.
- **Breaking:** `HttpLimits` has a new field, `max_headers`: the bound on the
  bytes of the response header names and values. A response over it fails with
  the new `NymRequestError::HeadersTooLarge { limit, status }` before the body
  is read. A response that declares a `Content-Length` over `max_body` fails
  with `BodyTooLarge { limit, status }` before the body is read. **Breaking:**
  `status` is new on both: the status of the response that was refused. Both
  arrive after the host has answered, and `Lost` and `Deadline` can arrive
  after the host has acted, so repeat only an idempotent request after any of
  the four. A response that has ended when
  its headers arrive, such as a `304 Not Modified`, is returned whatever
  length it declares.
- **Breaking:** `HttpResponse` carries `headers`, every response header the
  host sent. The headers are grouped by name: the names stand in the order of
  their first appearance, and the values of one name keep the order the host
  sent them. The order between headers of different names is not the order
  on the wire. Names are lowercase. A value that is not UTF-8
  has each invalid byte replaced by U+FFFD.
- `NymRequestError::InvalidHeader { index, fault }` reports a header that is
  not legal HTTP by its position in the list, and never shows its text.
  It fails before anything is sent.
- **Breaking:** `NymRequestError::ContentLengthMismatch { declared, actual }`
  is a new variant. A request whose `Content-Length` header is not the byte
  count of its body fails before anything is sent. `declared` is absent when
  the header is not a plain number. Count the bytes of the body, not the
  characters of a string, or pass no `Content-Length`.
- The library inspects no other request header and refuses none by name that
  is legal HTTP. The app owns that duty: never pass a header that
  names the device (`Forwarded`, `Via`, `X-Forwarded-For`, `X-Real-IP` and
  their kind), `Host`, or a hop-by-hop header. A header that names the device
  tells the host the address the mixnet hides.
- Privacy of request headers. The library adds no header, stores no header
  between calls, and follows no redirect. A header whose value is the same on
  every call lets the host link those calls across fresh exits: a key shared
  by every user of an app narrows the caller to that app, and a value unique
  to an install or a user is a lasting pseudonym. Sending back a `Set-Cookie`
  or an `ETag` links calls the same way. The Rust `Debug` output of
  `HttpHeader` hides the value, but the Kotlin and Swift text forms of the
  record print it, so do not log a header.

### zingolib

#### [Unreleased]

##### Changed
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

## c75d5c0c3073a929ac3b6a2cee57f2e6c78d1aff

Since 994eb73c1605cdaf30fd166cbe04117dc9cc656a.

Audited `zingolib-ffi`, `zingolib`.

### zingolib-ffi

#### [Unreleased]

##### Added
- `nym_http_get`, `nym_http_post` and `nym_grpc_call` send a request to any
  server over Nym and fail with the typed `NymRequestError`. `nym_grpc_call`
  calls any unary lightwallet-protocol method by its path, with proto3 JSON in
  and out.

##### Changed
- A send, a shield or a migration part on a session that runs no Nym client
  fails, where it transmitted over nakednet. The Binding Layer does not
  enable zingolib's `experimental` feature, and it always sets the
  mixnet, so a
  session it builds is not affected.
- **Breaking:** `change_server` restarts a running or paused sync, running, on
  the new indexer and drops a stored proposal. Do not call `stop_sync` before
  it or `run_sync` after it.

##### Removed
- **Breaking:** `UplinkStatus.Intermittent`. The path is the OS's report
  (down or up); a lossy link shows as its server's status.

### zingolib

#### [Unreleased]

##### Added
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
- The `netutils::SendRoute` re-export, the route a `NetworkAccess` is started
  with. Its `Nakednet` variant exists only in a build with the
  `experimental` feature.
- `LightClient::go_online_over`, in an `experimental` build only. It
  takes the session online over a `NetworkAccess` the caller built.
- With the `experimental` feature, a client can opt in to nakednet sends. A
  session of such a client starts no Nym client, and it sends, shields and
  transmits migration parts over a direct connection. The price fetch takes a
  `NymClient`, so such a session cannot fetch a price.
- `LightClient::https_get` and `https_post`: HTTPS through a fresh Nym exit,
  bounded by the caller's `HttpLimits`. The returned future holds no borrow.
- **Breaking:** `update_current_price(limits)` races every source again until
  the caller's `limits.timeout`; its future holds no borrow. `REQUEST_TIMEOUT`
  and `PriceError::TimedOut` are gone (a timeout is
  `RequestFailed(HttpError::Deadline)`).

##### Changed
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
- **Breaking:** `set_indexer_uri` returns `GetClientError`; an error changes
  nothing. It drops a stored proposal and restarts a running or paused sync,
  running, on the new indexer. `ChooseIndexerError::Resync` is gone.
- **Breaking:** `LightClientError::IndexerError` carries `netutils::IndexerError`.
  `update_current_price` returns at once when every source is refused before
  sending (e.g. mixnet off).

##### Removed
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
  `netutils::NetworkAccess` replaces them.
- **Breaking:** `netutils::UplinkStatus::Intermittent` (the path is the OS's
  report alone).

##### Fixed
- A migration part and the price fetch take their route from the running
  session, as a send does. After `LightClient::set_nym(None)` on a session
  that ran the mixnet, a part went over nakednet while a send still used a
  Nym exit. A nakednet send dials its own channel.

## 994eb73c1605cdaf30fd166cbe04117dc9cc656a

Since a71bd053d4d5d177d787066d9abaf2552ec1753d.

Audited `zingolib-ffi`, `zingolib`.

### zingolib

#### [Unreleased]

##### Fixed
- A send to a transparent-only unified address (`tu`) with a P2PKH or P2SH
  receiver names that address in its value transfer, read from the change
  memo, where it named the bare transparent address.

## a71bd053d4d5d177d787066d9abaf2552ec1753d

Since c50a0bdf1c393eca7a7b9431d723c273582206e2.

Audited `zingolib-ffi`, `zingolib`.

### zingolib-ffi

#### [Unreleased]

##### Added
- `parse_address` answers `can_receive_memo` for every address and
  `transparent_receiver` (`p2pkh`, `p2sh` or `pq_p2sh`) for a transparent
  address, a TEX address and a unified address that holds one. A unified
  address also carries `revision` (`r0` or `r2`), `unknown_receivers`,
  `expiry_height` and `expiry_time`, the last two null when the address has
  no expiry.

### zingolib

#### [Unreleased]

##### Added
- `data::parsed_address::ParsedAddress` implements `FromStr` and reads an
  encoded address into its chain and its `ParsedAddressKind`. A unified
  address carries its ZIP 316 revision, its receivers, the typecodes of its
  unknown receivers and its expiry metadata. `TransparentReceiverKind` tells
  P2PKH, P2SH and post-quantum P2SH apart. A failure is a
  `ParseAddressError`. `parse_address_json` renders the answer of the
  `parse_address` commands.

## c50a0bdf1c393eca7a7b9431d723c273582206e2

Since 1b088d2c63fb798e92799186a2061bcae17260d1.

Audited `zingolib-ffi`, `zingolib`.

### zingolib-ffi

#### [Unreleased]

##### Added
- `network_status()` answers `NetworkStatus { indexer, nym }`, absent while
  offline: `indexer` is an `UplinkReport { status, label, severity }` and
  `nym` a `NymStatus`. The library restarts a lost Nym client by itself.
- `os_reported_change()` tells the uplink the host's network changed.
- **Breaking:** `IndexerConnection.nym_cache_dir`, an optional directory
  where the Nym client keeps its state between sessions.

##### Changed
- The Swift package links the `Network` framework and `libresolv` beside
  `SystemConfiguration`, because the in-process Nym client reads the device's
  network interfaces and DNS servers. An app that takes the package needs no
  change. An app that links `Zingolib.xcframework` by itself must add both.
- **Breaking:** the package is `zingolib-ffi`, renamed from `zingo`.
- The iOS Prebuilt Bundle ships one archive, `Zingolib.xcframework`, and

##### Removed
- **Breaking:** `attach_mixnet`, `enable_mixnet`, `disable_mixnet`,
  `mixnet_indicator`, `mixnet_bootstrap_detail`, `mixnet_fetch`,
  `ZingolibError.Mixnet`, and the `zingolib-nym-proxy-ffi` feature.

### zingolib

#### [Unreleased]

##### Added
- `LightClient::network_status`, a watch on
  `netutils::NetworkStatus { indexer, nym }`, `None` while offline.
- `LightClient::os_reported_change`, for a host-reported network change.

##### Changed
- **Breaking:** the `nym` feature builds the in-process nym-sdk 4.0 client in
  place of the SOCKS5 proxy. `update_current_price` refuses with
  `PriceError::SenderExposed` unless the uplink sends through Nym.
- **Breaking:** `set_indexer_uri` returns `LightClientError` and restarts a
  running sync on the new indexer once it answers.

##### Removed
- **Breaking:** the `mixnet` module and `LightClient::fetch_over_mixnet`.
  `netutils::uplink::Uplink` replaces them.

## 1b088d2c63fb798e92799186a2061bcae17260d1

Since 0d1c32abfb7055814a7fe30e151b4e1d82ca3081.

Audited `zingolib-ffi`, `zingolib`, `zingolib-nym-proxy-ffi`, `zl-netutils`.

### zingolib-ffi

#### [Unreleased]

##### Added
- `preview_send(send_json)`, `preview_send_all_shielded_funds(address, memo)`
  and `preview_shield()` answer exactly what `send`,
  `send_all_shielded_funds` and `shield` answer, without storing a proposal or pausing sync. They are the calls for
- `decline()` drops the proposal `send`, `send_all_shielded_funds` or
  `shield` stored, without transmitting it, and lets sync resume: the counterpart of

##### Changed
- `send_all_shielded_funds`, `preview_send_all_shielded_funds` and
  `get_spendable_balance_with_address` no longer fail for a wallet with more
  notes than one transaction holds. They cover the most valuable notes that fit,
  and the other notes stay in the wallet. `amount` is what that one send pays, so
  a consumer must not tell the user that the send empties the wallet.
- **Breaking:** `send_all` is `send_all_shielded_funds`, and
  `preview_send_all` is `preview_send_all_shielded_funds`. The new names say
  what the calls always did: they send the shielded funds and leave the
  transparent funds in the wallet. The arguments and the answers are
  unchanged.
- BREAKING: moves to the librustzcash release cohort zingolib requires
  (`zcash_client_backend` 0.26.0, `zcash_keys` 0.18.1,
  `zcash_primitives` 0.32.1, `zcash_protocol` 0.12.1 and

### zingolib

#### [9.0.0] - 2026-12-17

##### Added
- `LightWallet::unified_address_ownership` returns the
  `wallet::keys::ownership::UnifiedAddressOwnership` of a unified address:
  `Mine` when the wallet owns every receiver, `Mixed` when it owns some, and
  `NotMine` when it owns none. A receiver with an unknown typecode counts as a
  receiver that the wallet does not own.

##### Changed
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
- **Breaking:** the Zcash stack moves to the librustzcash NU8 release
  cohort on crates.io: `zcash_client_backend` 0.26.0, `zcash_keys` 0.18.1,
  `zcash_primitives` 0.32.1, `zcash_proofs` 0.32.0, `zcash_protocol` 0.12.1,
  `zcash_address` 0.15.1, `zcash_transparent` 0.13.1, `zcash_encoding` 0.6.0,
  `zcash_pool_migration` 0.3.0, `zip321` 0.11.0, `orchard` 0.17.0 and
  `sapling-crypto` 0.10.0.
  `zcash_protocol` 0.12.1 sets the NU8 mainnet activation height, 3,685,000,
  through zingolib's public API moves with them, so a consumer depends on
  the same cohort. The transparent key types (`AccountPrivKey`, `AccountPubKey`,
- A send proposal is refused with `ProposalError::TransactionTooLarge` when no
  selection of notes keeps each of its transactions within an estimated 320,000
  bytes, the size ZIP 273 asks nodes to relay. At 8.0.0 the limit was the block
  size, 2,000,000 bytes, so a proposal between the two was built and then could
  not be broadcast.
- From NU7 activation on, a send proposal is refused with
  `ProposalError::ShieldedActionLimitExceeded`
  when no selection of notes keeps its transaction within the shielded action
  limits of ZIP 218.

##### Fixed
- `LightWallet::address_ownership` reports a unified address as the wallet's
  own only when the wallet owns every receiver in it. One owned shielded
  receiver was enough before. A wallet that lacks the viewing key of one
  receiver reports the address as not its own.
- `LightWallet::address_ownership` reports a unified address that holds only a
  transparent receiver of the wallet as `AddressOwnership::Transparent`.
- A payment to an address that the wallet's keys derive, but that the wallet
  does not store, is a send to self.

##### Removed
- **Breaking:** `LightWallet::is_orchard_address_in_unified_addresses`,
  `LightWallet::is_sapling_address_in_unified_addresses`,
  `LightWallet::is_orchard_address_derived_from_fvks`,
  `LightWallet::is_sapling_address_derived_from_fvks` and
  `LightWallet::is_transparent_wallet_address`. Each checked one receiver
  alone. Use `LightWallet::address_ownership`.

## 0d1c32abfb7055814a7fe30e151b4e1d82ca3081

Since 2e639c63f853059febf88cd0afe0c4b2877d98aa.

Audited `zingolib-ffi`, `zingolib`, `zingolib-nym-proxy-ffi`, `zl-netutils`.

### zingolib-ffi

#### [Unreleased]

##### Changed
- The schedule of a `regtest:<schedule>` chain hint accepts the key `nu8`.
  A schedule out of activation order now fails when it is parsed: an upgrade
  below an earlier one, or an upgrade scheduled above one that is `off`.
  The key `all` still stops at NU6.3.
- **Breaking:** the JSON of a transaction summary names its transparent
  outputs `transparent_outputs` and `outgoing_transparent_outputs`, where it
  named them `transparent_coins` and `outgoing_transparent_coins`.
- BREAKING: moves to the librustzcash revision zingolib pins, `main` of
  2026-12-15 (`zcash_client_backend` 0.25.0, `zcash_keys`
  0.18.0, `zcash_primitives` 0.32.0, `zcash_protocol` 0.12.0 and
  their siblings), which sets the NU7 mainnet activation height, 3,543,405,
  and the NU8 mainnet activation height, 3,685,000. The viewing key parser lists a P2SH

### zingolib

#### [Unreleased]

##### Added
- `testutils::test_vectors`, under the `testutils` feature, holds the seeds,
  addresses and txid that tests share.
- `BasicNoteSummary::key_id` and `BasicTransparentOutputSummary::key_id` identify the key
  and scope for a note, and account, scope and address index for a transparent output.
  Their JSON carries `account_id` and `scope`, and a transparent output's carries
- `LightWallet::address_ownership` takes a `zcash_address::ZcashAddress` and
  returns the `wallet::keys::AddressOwnership` of an address the wallet's
  keys derive, or `None` for any other address. An address of another network
  is a `KeyError::AddressConversion`. `AddressOwnership::to_json` renders an
  owned address as the JSON object `check_address` prints, and
  `AddressOwnership::json` renders an `Option` of one, where `None` is
  `{"is_wallet_address": false}`.

##### Changed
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
- **Breaking:** the Zcash stack moves to librustzcash `main` of 2026-12-15,
  184 commits past the `zcash_protocol-0.12.0` tag, pinned by git revision: `zcash_client_backend` 0.25.0, `zcash_keys` 0.18.0, `zcash_primitives` 0.32.0, `zcash_proofs` 0.32.0, `zcash_protocol` 0.12.0, `zcash_address` 0.15.0, `zcash_transparent` 0.13.0, `zcash_encoding` 0.6.0, `zcash_pool_migration` 0.2.0, `zip321` 0.11.0, `orchard` 0.17.0 and `sapling-crypto` 0.10.0.
  `zcash_protocol` 0.12.0 sets the NU8 mainnet activation height, 3,685,000,
  so a mainnet session crosses NU8 on the network's schedule and commits to
  the NU8 branch id `0x42E13092` above it. Every type these crates export
  through zingolib's public API moves with them, so a consumer pins the same
  revision. The transparent key types (`AccountPrivKey`, `AccountPubKey`,
  `NonHardenedChildIndex`, `TransparentKeyScope`) are now those of
  `zcash_keys::keys::transparent`, where 8.0.0 used `zcash_transparent::keys`.
  A regtest chain has no NU8 activation height unless its `LocalNetwork` names
  one.

##### Fixed
- **Breaking:** `ProposeSendError::SaplingPoolClosed` is a new variant. From
  NU8 activation on, a send or a send-all that would move funds into the
  Sapling pool fails with it when it is proposed, previewed or measured by
  `LightClient::max_send_value`. The consensus rules of NU8 allow no
  transaction to add value to that pool. A Sapling balance that covers the
  payment and its fee can still pay a Sapling address.
- A payment to a post-quantum transparent address appears in the transaction
  summaries and value transfers with its recipient and value. The recipient is
  a unified address that holds the post-quantum receiver alone.

##### Removed
- **Breaking:** `utils::conversion::address_from_str` and
  `wallet::keys::transparent_address_from_encoded`. Parse with
  `zcash_address::ZcashAddress::try_from_encoded`.
- **Breaking:** `LightWallet::is_address_derived_by_keys` and
  `wallet::keys::WalletAddressRef`. `LightWallet::address_ownership` answers
  the same question with a `wallet::keys::AddressOwnership`, which has the
  same four variants and fields.
- **Breaking:** `LightWallet::is_wallet_address`, which looked an encoded
  address up in the wallet's stored address lists. The wallet's value
  transfers were its one caller.

### zl-netutils

#### [Unreleased]

##### Changed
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

## 2e639c63f853059febf88cd0afe0c4b2877d98aa

Since 846ae80a36629b04dbc2e0a04d2867779d249693.

Audited `zingolib-ffi`, `zingolib`, `zingolib-nym-proxy-ffi`, `zl-netutils`.

### zingolib-ffi

#### [Unreleased]

##### Added
  `IndexerConnection.chain_hint` takes, and an unknown hint is an
  `Initialization` failure.
  step failed, it answers a `SendAfterDeshield` failure and the proposal
- `Failure::SendAfterDeshield`, the kind of the answer above. Its `detail`
- `FailureKind::WalletChainMismatch`: `init_from_bytes` returns a failure of
  this kind, in place of `Initialization`, when the wallet bytes were written
  for another chain.

##### Changed
- **Breaking:** `ZingolibError` exposes its fields to Kotlin and Swift. Every
  variant that held a `String` is now the one variant `Failed`. `Failed` has
  two fields. `failure` is a value of the new enum `FailureKind`, and it names
  the kind of failure with the name the variant had, such as `Sync`, `Read`
  or `InvalidInput`. `detail` is the `String`. A consumer that caught
  `InvalidInput` catches `Failed` and reads `failure`. The variants that
  held no `String`, such as `Offline`, are unchanged. The method `text()`
  gives the whole text, such as `Error: send: ...`, in Kotlin and in Swift.
  That text is unchanged for every error except a failed transmission. The
  next entry gives the new text of a failed transmission.
  - `message` in Kotlin was the whole text. It is `failure=..., detail=...`
    for `Failed`, and the empty string for a variant with no field, such as
    `Offline`. `toString()` in Kotlin is the exception class and `message`.
  - In Swift, `localizedDescription`, string interpolation and
    `String(describing:)` give the case and its fields.
- **Breaking:** a failed transmission gives
  `ZingolibError::Transmission { detail, reject }`, where it gave `Failed`
  with the `failure` `Send`. Its `text()` is `Error: transmission: ...`,
  where it was `Error: send: ...`. A consumer that matched the prefix
  `Error: send:` to find a failed transmission catches the variant
  `Transmission`. `reject` is a `NodeReject { code, reason }` when
  the indexer answers the send with a reply that holds a nonzero
  `error_code`. zingod and lightwalletd refuse a transaction with such a
  reply. `code` is that `error_code`, which zingod fills with the JSON-RPC
  code of the node, such as `-25`. `reason` is the `error_message`. The
  wallet sends a transaction more than once, and `reject` is the latest
  refusal of any attempt. A send whose attempts all end in a gRPC status,
  a transport failure or a timeout gives a `Transmission` with no `reject`.
  The text of `detail` changes for a refusal by reply: its cause reads
  `code -25: <message>`, where it read as a gRPC status with the code
  `Unknown`. A consumer reads `reject.code` and `reject.reason` and does
  not parse `detail`.
  Two errors of the transmit step are not a `Transmission`. A transaction
  that the wallet holds in the wrong state gives `Failed` with the
  `failure` `Wallet`, and the wallet sent nothing. A txid from the indexer
  that differs from the txid of the wallet gives `Failed` with the
  `failure` `Indexer`. The indexer accepted that transaction, so a
  consumer must not send it again.
  `Default` attaches to the chain's Default Indexer, failing
  `Initialization` on a chain without one; `chain_hint`; and `sync`) in
  place of the four loose arguments, and `set_config_wallet_to_prod` takes
  one `SyncSettings` record
  `init_*` calls failed `Initialization` and `change_server` failed
  `InvalidInput`.

##### Fixed
- `get_value_transfers` answers a memo-to-self with the value of the notes
  that carry a memo. Its value added the shielded change.
- `get_value_transfers` answers a send-to-self without a memo with a value
  that leaves out internal-scope notes, which are change.
- `get_value_transfers` answers step one of a send to a TEX address or of an
  OP_RETURN send with kind
  `tex-deshield` and the amount paid to the wallet's ephemeral address as its
  value. It answered `send-to-self` with a value that added the shielded
  change.
- `run_sync` gives `Offline` for a wallet with no indexer, and `Panic` when
  the sync task panics at launch. `run_sync` gave `Sync` for both, so a
  handler for `Offline` or `Panic` never ran.
- `run_rescan` gives `Offline` for a wallet with no indexer. It gave
  `Rescan`, so a handler for `Offline` never ran.

### zingolib

#### [Unreleased]

##### Added
- `BasicNoteSummary::key_id` and `BasicCoinSummary::key_id` identify the key
  each wallet-received output of a `TransactionSummary` belongs to: account
  and scope for a note, and account, scope and address index for a coin.
  Their JSON carries `account_id` and `scope`, and a coin's carries
  `address_index`.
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

##### Changed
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

##### Fixed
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

### zingolib-nym-proxy-ffi

#### [Unreleased]

##### Added
- `discover_exit_nodes` returns the identities of the Exit Nodes that the
  Nym directory declares. A host passes one of them to
  `MixnetProxyHandle::start`.

##### Changed
- **Breaking:** `MixnetProxyHandle::start` takes the Exit Node to bind as
  its first argument, `exit_node`. It no longer queries the Nym directory
  and no longer races several Exit Nodes. A bind that fails raises
  `ProxyFfiError::Connect` after one attempt. A blank `exit_node` raises
  the new `ProxyFfiError::BlankExitNode`. An `exit_node` that is not a Nym
  address raises the new `ProxyFfiError::MalformedExitNode`.
- **Breaking:** `ProxyFfiError` gains the variants `Directory`,
  `BlankExitNode` and `MalformedExitNode`.

### zl-netutils

#### [Unreleased]

##### Added
- `NymProxy::bind(exit_node)` connects a proxy to one Exit Node, bounded
  by `time::PER_ATTEMPT_CONNECT_TIMEOUT`. A bind that fails returns
  `NymProxyError::ExitNodeBind`, which carries one `diag::NetOpFailure`:
  the stage, the shortened Exit Node name and the cause chain. An identity
  that is not a Nym address returns the new
  `NymProxyError::MalformedExitNode` before any network use.

##### Changed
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

##### Removed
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

##### Fixed
- Exit Node discovery admits only nodes that declare the exit role with a
  network requester. Every node publishes a network requester address, so
  discovery formerly admitted nodes that declare only mixing or entry, and
  those nodes carry no exit traffic.

## 846ae80a36629b04dbc2e0a04d2867779d249693

Since bb149ecae37607151c6c51ef186880dcb884a0b9.

Audited `zingolib-ffi`, `zingolib`, `zingolib-nym-proxy-ffi`, `zl-netutils`.

### zingolib-ffi

#### [Unreleased]

##### Added
- `mixnet_fetch(url, timeout_ms)` GETs one `https` URL on port 443 over the
  mixnet and answers `{ status, body, via_socks5, rtt_ms }`. Every HTTP
  status is a response, so the caller reads `status`. The call makes one
  attempt, and `timeout_ms` is the deadline of the whole call, client
  creation included. A session that can create clients uses a client
  created for this call, so the fetch does not share the client that
  carries wallet traffic. A URL outside that shape or a zero timeout is an
  `InvalidInput` error. A transport that is not ready, a missed deadline, a
  failed request, or a body over 1 MiB is a `Mixnet` error. No nakednet leg
  exists.
  `resolved` addresses the probe used, looked up over DNS-over-HTTPS or
  DNS-over-TLS. `noAnswer` names the bound that fired

##### Changed
  `https://zec.global:443`; a chain without one fails
- Indexer connections and the untunneled price fetch resolve host names over
  DNS-over-HTTPS and DNS-over-TLS, where they asked the operating system's
  resolver, so no lookup goes out as plaintext DNS.

##### Fixed
- An error message no longer repeats a cause that an outer error prints
  before other text of its own. It already did not repeat a cause printed at
  the end of the outer text.

### zingolib

#### [Unreleased]

##### Added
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
- `UnifiedKeyStore::determine_nth_valid_sapling_diversifier` is public.
- `price` module, built with the `nym` feature: `PriceError`, `PriceSource`,
  `RACED_SOURCES`, `get_source_price`, `first_quote`, `RacedPrice`,
  `PriceRaceFailure`, `REQUEST_TIMEOUT` and `CONNECT_TIMEOUT`, the ZEC price
  fetch. The items came from the `zl-price` crate (released as
  `zingo-price` 0.3.0), which is retired, so `zingolib` no longer depends on
  it. `zingolib` enables the `socks5-fetch` feature of `zl-netutils`
  under `nym`.
- `netutils::dns`, the `zl-netutils` resolver that answers over
  DNS-over-HTTPS and DNS-over-TLS alone, so a consumer's own lookups take the
  same path as the wallet's.

##### Changed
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

##### Removed
- **Breaking:** the `wallet::keys::legacy` module, which held the key
  readers of the wallet file layouts below version 32, and the
  `ReadableWriteable` impls for
  `zingo_status::confirmation_status::ConfirmationStatus`,
  `sapling_crypto::Note` and `orchard::note::Note`, which read the records of
  those layouts. The `legacy` feature of `zl-file-format` holds these
  readers as private functions, and `zingolib` exposes them at no path.
- The `append-only-vec`, `bip32`, `bs58`, `prost`, `zingo-memo` and
  `zingo-status` dependencies.

### zl-netutils

#### [Unreleased]

##### Added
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
- The `diag` module, the network failure taxonomy: `NetOpStage`,
  `NetOpFailure` and `chain_texts`, moved from the `zl-net-diag` crate
  (released as `zingo-net-diag` 0.1.0), which no longer exists. It is
  compiled in every build, and the `diag-serde` feature derives serde's
  `Serialize` and `Deserialize` on the two types.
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

##### Changed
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
- BREAKING: `GrpcIndexer::get_clear_net_client` is renamed
  `GrpcIndexer::get_nakednet_client`.
- `GrpcIndexer` now connects to IPv6 literal hosts (`https://[::1]:9067`).

##### Fixed
- `GrpcIndexer` no longer resumes TLS sessions to prevent server from
  fingerprinting across a wifi->cellular ip switch

#### [7.0.0] - 2026-10-27

##### Added
  (`https://zec.global:443`) for mainnet and nothing for

## bb149ecae37607151c6c51ef186880dcb884a0b9

Since bb4b42def2f9be982f4bed4e231b8dd1148b2cd3.

Audited `zingolib-ffi`, `pepper-sync`, `zingolib`, `zingolib-nym-proxy-ffi`, `zl-netutils`.

### zingolib-ffi

#### [Unreleased]

##### Changed
- **Breaking:** the package is `zingolib-ffi`, renamed from `zingo`, and its
  proxy feature is `zingolib-nym-proxy-ffi`, renamed from `zingo-nym-proxy-ffi`.
  The `[lib]` table pins the library name `zingo`, so the built libraries
  (`libuniffi_zingo.so` on Android, `libzingo.a` on iOS), the UniFFI namespace
  `zingo`, the Kotlin load name `uniffi_zingo`, the Kotlin package
  `uniffi.zingo` and the Swift source `zingo.swift` with the `zingoFFI` module
  are unchanged.
- `default_indexer("mainnet")` moved from `mainnet.zainod.zingolabs.dev` to `zec.global`.

### pepper-sync

#### [Unreleased]

##### Added
- `pending_spends` reports the wallet's outputs that its pending transactions
  spend, derived from each pending transaction's inputs every time it is
  called.

##### Changed
- BREAKING: the crate depends on `zl-memo`, `zl-status` and
  `zl-netutils`, renamed from `zingo-memo`, `zingo-status` and
  `zingo-netutils`. A consumer that names a type of those crates moves to
  the new package names.
- `scan_pending_transaction` records no spend on the wallet's outputs. A
  pending transaction's spends derive through `pending_spends` from its
  inputs, so `set_transactions_failed` releases them by the record's status
  alone, and only the scan that finds a mined block records a spend on an
  output. Truncation still resets recorded spends: it rescans the affected
  blocks.

##### Fixed
- A Sync Session with `shutdown_on_completion` set no longer runs forever
  after its last scan range is scanned. The scanner set the loader's
  loading flag after it sent the scan task, so a loader that finished the
  task first left the flag set, and the scan never completed. The scanner
  alone now records the load it awaits from the loader, and the loader is
  loading until that load arrives. The scan workers follow the same rule
  for the scan results the scanner awaits from each of them.

### zingolib

#### [Unreleased]

##### Added
- `LightWallet::invariant_violations` reports every violated wallet
  invariant: outputs stored under foreign txids, spends recorded on
  transactions that do not carry the input, spends released by failed
  transactions, and balance lines that disagree with the raw notes. The
  zingolib-cli `doctor` command prints the list and its remedy.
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

##### Changed
- **Breaking:** `wallet::migration::MigrationState::reserved_output_ids`
  returns a `HashSet<OutputId>` in place of a `Vec<OutputId>`, so note
  selection checks a reservation in constant time. A consumer that indexed
  or sorted the vector collects the set first.
- `InputSource::select_spendable_notes` on `LightWallet` returns each pool's
  notes in the order note selection takes them, which depends only on the
  notes' values and output ids. It followed the iteration order of the
  wallet's transaction map, which differed from run to run. A consumer that
  shows the notes of a proposal sees a stable order.
  client holds a `zl_netutils::NetworkAccess`, which owns `indexer_uri`
- A pending transaction's spends of the wallet's notes derive from the
  transaction's inputs each time they are read (`pepper_sync::pending_spends`),
  and `spending_transaction` on a note records only a spend the scanner saw
  in a scanned block. Balances, note selection, and the spend-status listings
  read the two together, so a pending send shows its inputs spent until the
  transaction confirms or fails, where 8.0.0 stored the pending spend on the
  notes and every failure path erased it again.
- `default_indexer_for(Mainnet)` moved from `mainnet.zainod.zingolabs.dev` to `zec.global`.

##### Fixed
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

### zingolib-nym-proxy-ffi

#### [Unreleased]

##### Changed
- **Breaking:** the package is `zingolib-nym-proxy-ffi`, renamed from
  `zingo-nym-proxy-ffi`. The `[lib]` table pins the library name
  `zingo_nym_proxy_ffi`, so the Android library `libzingo_nym_proxy_ffi.so`, the
  UniFFI namespace `zingo_nym_proxy_ffi`, the Kotlin package
  `uniffi.zingo_nym_proxy_ffi` and the Swift source `zingo_nym_proxy_ffi.swift`
  with the `zingo_nym_proxy_ffiFFI` module are unchanged.

### zl-netutils

#### [Unreleased]

##### Added
- `Indexer::get_standard_fee` and `Socks5Indexer::get_standard_fee`, the
  `GetStandardFee` RPC beside `get_lightd_info` on both transport routes.
  It returns the backend's `StandardFee`: the ZIP 317 marginal fee,
  zatoshis per logical action, the backend's `getstandardfee` RPC reports,
  with the fee-estimator version. Backends predating the RPC answer
  `Unimplemented`. The trait method is new and required, so out-of-tree
  `Indexer` implementors must add it.

##### Changed
- BREAKING: the package is `zl-netutils` and its library
  `zl_netutils`, renamed from `zingo-netutils` and `zingo_netutils`.
- `MAINNET_DEFAULT_INDEXER` moved from `mainnet.zainod.zingolabs.dev` to `zec.global`.

## bb4b42def2f9be982f4bed4e231b8dd1148b2cd3

Since 81d799775f11e882896e8710e8af12d6d4d29a41.

Audited `zingo`, `pepper-sync`, `zingolib`, `zingo-nym-proxy-ffi`, `zingo-netutils`.

### zingo

#### [Unreleased]

##### Added
- `get_value_transfers` answers each value transfer with `op_return_data`, the
  UTF-8 text of its transaction's OP_RETURN outputs.

##### Changed
- Testnet has a Default Indexer, `https://testnet.zec.rocks:443`.
  `default_indexer` answers it for a testnet hint, where it answered nothing,
  and `IndexerChoice::Default` on testnet attaches to it, where the four
  `init_*` calls failed `Init` and `change_server` failed `InvalidInput`.
  Regtest is the one chain left without a Default Indexer.

### zingolib

#### [Unreleased]

##### Added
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

##### Changed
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
  client holds a `zingo_netutils::NetworkAccess`, which owns `indexer_uri`
  and `indexer` together.

### zingo-netutils

#### [Unreleased]

##### Added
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

##### Changed
- BREAKING: `default_indexer` returns `http::Uri` in place of
  `Option<http::Uri>`, since every `IndexerChain` now has a Default Indexer.
- BREAKING: `GrpcIndexer` no longer carries the URI it was dialed from, so
  `GrpcIndexer::uri` is removed. The value is connected by construction and
  holds the live client alone; the URI lives in the `NetworkAccess` beside
  it.

## 81d799775f11e882896e8710e8af12d6d4d29a41

Since d496bea8c7c476f2dd54f437674f7b4d1cc19b87.

Audited `zingo`, `pepper-sync`, `zingolib`, `zingo-nym-proxy-ffi`, `zingo-netutils`.

## d496bea8c7c476f2dd54f437674f7b4d1cc19b87

Since 3fb32d277ef956e75da124c1442526fb4d91d97a.

Audited `zingo`, `pepper-sync`, `zingolib`, `zingo-nym-proxy-ffi`, `zingo-netutils`.

### zingo

#### [Unreleased]

##### Added
- The committed `src/exported_surface.snapshot.txt` pins the exported surface: every
- `preview_send(send_json)`, `preview_send_all(address, memo)` and
  `preview_shield()` answer exactly what `send`, `send_all` and `shield`
  answer, without storing a proposal or pausing sync. They are the calls for
  a screen that shows a fee while the user is still deciding. A proposal
  made only to show a fee held a continuous sync session paused with nothing
  to resume it (zingolib#3104). They answer on the read lock.
- `decline()` drops the proposal `send`, `send_all` or `shield` stored,
  without transmitting it, and lets sync resume: the counterpart of
  `confirm`. It succeeds with no proposal stored. A stored proposal holds
  sync paused until `confirm` or `decline` settles it, and the docs of the
  three proposing calls now say so.

### zingolib

#### [Unreleased]

##### Added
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

## 3fb32d277ef956e75da124c1442526fb4d91d97a

Since 755c3adaea5906cf55357e69ad1b0a27d746cdb8.

Audited `zingo`, `pepper-sync`, `zingolib`, `zingo-nym-proxy-ffi`, `zingo-netutils`.

### zingo

#### [Unreleased]

##### Changed
- **BREAKING** The private migration's driving functions `plan_ironwood_migration`,
  `start_ironwood_migration`, `continue_note_splitting`, `quick_split`,
  `split_status`, `reschedule_parts`, `window_timeline`, `execute_due_parts` and
  `execute_due_parts_status` are now the methods `plan`, `start`,
  `continue_splitting`, `quick_split`, `reschedule_parts`, `window_timeline`,
  `execute_due_parts` and `progress` of the object `PrivateMigrationDriver`,
  which the module `private_migration_drivers` exports only under the
  non-default feature `unstable`. `progress` answers `{ split, batch }`, the
  two polls in one, since the write lock lets only one of them run at a time. The published Binding Sets are
  built without that feature and no longer carry them; zingo-mobile offers only
  the drain. `migration_status`, `reconcile_migration` and
  `cancel_ironwood_migration` stay, since the mobile client cancels a private
  migration a beta build left in flight.

## 755c3adaea5906cf55357e69ad1b0a27d746cdb8

Since 625f617b63070855d1a4b2a2f61d071cb27c6f82.

Audited `zingo`, `pepper-sync`, `zingolib`, `zingo-nym-proxy-ffi`, `zingo-netutils`.

### zingolib

#### [Unreleased]

##### Added
- `ClientConfig::migrated_from` reports the legacy path a wallet file was
  copied from by `ClientConfigBuilder::build`, so a consumer can tell its user.

##### Changed
- `InputSource::select_spendable_notes` on `LightWallet` selects from the
  pools the input selector names alone. In 7.0.0 a request those pools could
  not cover was topped up from Sapling, Orchard and Ironwood in that order,
  and all-funds selection drew on every pool whatever the request named. The
  greedy input selector rejects a note from a pool it did not name, so the
  shortfall now reaches the consumer as insufficient funds.

##### Fixed
- On Linux and other non-macOS, non-Windows desktops, a wallet left in the
  legacy default directory `~/.zcash` is found again. The default moved to the
  user's data directory (`~/.local/share/.zcash`) and nothing carried existing
  wallets over, so a consumer updating past that change failed to open them
  with `ENOENT`. `ClientConfigBuilder::build`, when it uses the default
  directory, copies the named wallet file over from `~/.zcash` (with its chain's
  subdirectory) when it is only there. Only that file is copied, never the
  directory, which zcashd also uses. The copy is staged and renamed into place,
  and the original is kept.

## 625f617b63070855d1a4b2a2f61d071cb27c6f82

Since c060a45041adeeb3f36571bbbdc645a582701bcc.

Audited `zingo`, `pepper-sync`, `zingolib`, `zingo-nym-proxy-ffi`, `zingo-netutils`.

### zingo

#### [Unreleased]

##### Added
- `stop_sync()` asks the running session to stop after its next batch, without
  waiting for it; `poll_sync` tells when it has ended. Stopping when nothing
  runs answers "Sync already stopped." rather than failing.
- `sync_caught_up()` answers `{ caught_up, percent }` from the engine's
  published status alone: false with a null percent until the session has
  published one. Unlike `status_sync`, it never reads a stale wallet as
  complete.
- `default_indexer(chain_hint)` answers the chain's Default Indexer as the URI
  text a consumer passes back as `IndexerChoice::Named`, or nothing for a chain
  without one (testnet, regtest). The hint takes the spellings
  `IndexerConnection.chain_hint` takes, and an unknown hint is an `Init` error.
  The value is zingolib's `MAINNET_DEFAULT_INDEXER`, so a consumer no longer
  restates it.

##### Changed
- Sync is continuous: wallets are created and loaded with
  `shutdown_on_completion: false`, so a session launched by `run_sync` stays at
  the chain tip and never ends on its own. `poll_sync` answers "Sync task is
  not complete." for as long as it runs; relaunching on that answer is no
  longer needed. Loading overrides the stored settings, so wallets saved by
  earlier releases sync continuously too.
- Wallets are created and loaded with `TransparentAddressDiscovery::default()`
  (gap limit 10) in place of `minimal()` (gap limit 1), wallets saved by
  earlier releases included.
- Every `init_*` stops the replaced client's sync session. Dropping a client
  never ended its engine, which kept scanning against the old server.
- `change_server` stops the running session, which keeps the indexer it was
  launched with; the next `run_sync` uses the new one.
- `status_sync` answers with the status the engine last published, and
  computes it from the wallet only when none has been published.
- The `bucket_index` of a migration window (`migration_status`'s
  `upcoming_windows`, `window_timeline`) numbers the chain's ZIP 318 grid,
  whose boundaries sit three times as many blocks apart from NU7 activation,
  and the window times count 25 seconds a block from there (zingo-adrs
  zingolib/0056, amended). Below the activation nothing changes.
- BREAKING: moves to the librustzcash NU7 release cohort zingolib pins
  (`zcash_client_backend` 0.25.0, `zcash_keys` 0.17.0, `zcash_primitives`
  0.31.0, `zcash_protocol` 0.11.0 and their siblings), which sets the NU7
  mainnet activation height, 3,543,405. The viewing key parser lists a P2SH
  viewing key item as `transparent` beside a P2PKH one, and a shielded
  unified address with a transparent receiver is rendered with that
  receiver.
- BREAKING: `change_server(choice: IndexerChoice)` takes the uniffi enum
  `IndexerChoice` of `Offline`, `Default`, and `Named { uri }` in place of a
  `serveruri: String`. `Offline` disconnects the session through
  `go_offline` instead of binding a never-dialed placeholder URI, `Default`
  attaches to the chain's Default Indexer (mainnet's is
  `InvalidInput`), and `Named` carries the URI the string carried before
  (zingo-adrs zingolib/0063). `get_latest_block_server` keeps its argument
  label `serveruri`, so the Swift label stays `serveruri:`.
  `init_from_bytes` take one `IndexerConnection` record (`indexer`, an
  `IndexerChoice` where `Offline` replaces the empty server string and
  `Default` attaches to the chain's Default Indexer, failing `Init` on a
  chain without one; `chain_hint`; and `sync`) in place of the four loose
  arguments, and `set_config_wallet_to_prod` takes one `SyncSettings` record
  (`performance_level` and `min_confirmations`).

##### Fixed
  the strategy the proxy library already used in its former workspace. The
  iOS app links both static archives into one binary, and

### pepper-sync

#### [Unreleased]

##### Changed
- BREAKING: the Zcash stack moves to the librustzcash NU7 release cohort:
  `zcash_client_backend` 0.25.0, `zcash_keys` 0.17.0, `zcash_primitives` 0.31.0, `zcash_proofs` 0.31.0, `zcash_protocol` 0.11.0, `zcash_address` 0.14.0, `zcash_transparent` 0.11.0, replacing their pre-releases. The cohort sets the NU7 mainnet
  activation height, 3,543,405.
- The anchor-checkpoint retention policy runs on the chain's block spacing
  (`zcash_protocol::zip318::BlockSpacing`): from NU7 activation the ZIP 318
  anchor grid's boundaries sit three times as many blocks apart, and the
  retained checkpoints and the retention window, measured in reference
  blocks, follow them.

### zingolib

#### [Unreleased]

##### Added
- `wallet::keys::transparent_address_from_encoded` decodes a transparent
  address the wallet stores encoded, for a network. `zcash_transparent` 0.11.0
  dropped the `TryFromAddress` conversion that did this inline.

##### Changed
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
  (zingo-adrs zingolib/0063), over one transmit target for the whole send:
  the session's live indexer client on nakednet, or one SOCKS5 client over
  the mixnet. The Destination draw, the hedged race across Destinations, and
  the per-Destination Health filter are gone. An Indexerless session refuses
  a send, and a migration part, with `LightClientError::Offline` on every
  wire, where a ready mixnet once carried it to drawn Destinations; a
  bootstrapping or dead mixnet still refuses both with `MixnetNotReady`.

### zingo-nym-proxy-ffi

#### [Unreleased]

##### Changed
- The Binding Layer builder compiles the Android library and the wallet
  library into one target directory, `target/binding-layer/android`, where
  each had its own, so the crates the two share compile once per ABI and sit
  once in the CI cache. The library now lands at
  `target/binding-layer/android/<triple>/mobile/libzingo_nym_proxy_ffi.so`,
  where `android/proxy/` held it. The host plan merges the same way under
  `target/binding-layer/host`. The two cargo invocations stay separate, so
  each crate keeps its own feature set. A workbench test pins the Android
  builds to one directory.
- The crate joins the root workspace, with zingo-netutils and its verifier
  shim. Its own lockfile, `[patch]` stanza and nextest configuration are
  gone; the root lockfile resolves it, and the root CI's nym feature job
  tests it without `live-mixnet` (zingo-adrs zingolib/0011, amended
  2026-10-21).

### zingo-netutils

#### [Unreleased]

##### Changed
- The crate, its verifier shim and the proxy crate are members of the root
  workspace, which holds one lockfile for the wallet and nym stacks; the
  crate's own workspace and lockfile are gone (zingo-adrs zingolib/0011,
  amended 2026-10-21). Members consume the crate with `nym` off; only the
  proxy crate turns it on.

## c060a45041adeeb3f36571bbbdc645a582701bcc

Since 4f04d38c16cb032edffe1823d07bfc75bcf9103b.

Audited `zingo`, `pepper-sync`, `zingolib`, `zingo-nym-proxy-ffi`, `zingo-netutils`.

### zingo

#### [Unreleased]

##### Changed
- The iOS Prebuilt Bundle ships one archive. `Zingolib.xcframework` now
  carries the proxy crate's UniFFI surface beside the wallet's, built under
  the crate's new `zingo-nym-proxy-ffi` feature, and
  `ZingoNymProxyFFI.xcframework` is gone. The app then links one Rust std
  and one `rust_eh_personality` beside its C++ and Objective-C personality
  routines, the three that compact unwind encodes. Two archives brought two,
  and the linker of Xcode 26.3 refused the app's link with "Too many
  personality routines for compact unwind to encode". The `ZingoBindings`
  product, which the app imports, is unchanged.

##### Removed
- BREAKING: `set_broadcast_candidates`. Migration parts go to the Session
  Indexer like every Transmission (zingo-adrs zingolib/0063), so there is no
  dedicated migration transmission endpoint to set.

##### Fixed
- `send_swap_deposit` answers `InvalidInput` for a malformed or a
  non-transparent `vault_address`. It answered `Send`, the class a consumer
  retries.

### pepper-sync

#### [Unreleased]

##### Fixed
- The mempool stream is opened without a call deadline. It was opened with
  the 20 s bound meant for a finite download, sent to the server as
  `grpc-timeout`, so on mainnet almost every stream ended with
  `DEADLINE_EXCEEDED` before the next block, logged a warning, and was
  reopened with the whole mempool resent. The stream now ends when the
  server ends it at the next block, which is the signal the monitor
  already treats as a mined block.
- The finite streams (block ranges, subtree roots, transparent address
  transactions) are bounded at 120 s for the whole download in place of
  20 s. A stall between messages is still caught after 15 s.

### zingolib

#### [Unreleased]

##### Added
- `mixnet::speed::WAVE_WIDTH`, the fixed width of every speed-priority wave,
  which the retired `lightclient::select::SURVEY_WAVE_WIDTH` carried.
- `mixnet::MixnetProxyError::NoSessionIndexer`: the typed refusal of an attach
  or a hosted enable on a session that holds no Session Indexer.

##### Changed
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
  (zingo-adrs zingolib/0063). The Destination draw, the hedged race across
  Destinations, and the per-Destination Health filter are gone. An Indexerless
  session refuses a send with `LightClientError::Offline` on every wire, where
  a ready mixnet once carried it to drawn Destinations.
- **Breaking:** `lightclient::indexer_history::FaultDomain` and the attribution
  of a failed attempt move from `destination::health`, which is removed. The
  history no longer folds attempts into a Health.
- `LightClient::probe_destinations` probes the Session Indexer when no target
  is named, in place of the census's mixnet-reachable entries. An Indexerless
  session refuses with `LightClientError::Offline`, and a Session Indexer
  outside the `https` port 443 shape refuses with
  `LightClientError::IneligibleProbeTarget`, as a named target always did,
  where the probe used to answer with an empty list.
- A send builds one transmit target for the whole send, the session's live
  indexer client on nakednet or one SOCKS5 client over the mixnet, where it
  opened a fresh lazy connection to the Session Indexer per transaction.
- A migration part resolves its wire exactly as a send does, so an
  Indexerless session with a bootstrapping or dead mixnet refuses the part
  with `MixnetNotReady` as it refuses a send, where it answered `Offline`.

##### Removed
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
- **Breaking:** `mixnet::sweep::Selection::transmit_candidates`. The sweep no
  longer computes the cohort minus the sync operator, because no transmitting
  surface draws from it (zingo-adrs zingolib/0063).

### zingo-nym-proxy-ffi

#### [Unreleased]

##### Changed
- The Android library builds under the workspace's `mobile` profile, the one
  profile of the Binding Layer, and the `proxy` profile is gone. The nym stack
  beneath the crate now compiles with the same size optimization and overflow
  checks on both platforms, where the one-archive iOS build had left it checked
  on iOS and wrapping on Android. A plain-operator overflow in a nym crate is a
  panic on both platforms, which ends its tokio task and leaves the process
  running.
- On iOS the crate ships inside `Zingolib.xcframework`, the one archive of the
  `ZingoBindings` package, which the wallet crate builds with its
  `zingo-nym-proxy-ffi` feature. `ZingoNymProxyFFI.xcframework` is gone. The
  app then links one Rust std and one `rust_eh_personality` beside its C++
  and Objective-C personality routines, the three that compact unwind
  encodes. Two archives brought two, and the linker of Xcode 26.3 refused
  the app's link. The `ZingoBindings` product, which the app imports, is
  unchanged.

### zingo-netutils

#### [Unreleased]

##### Changed
- BREAKING: `IndexerChain` lives in `default_indexer`, the table of Default
  Indexers keyed by chain, now that the census module it partitioned is gone
  (zingo-adrs zingolib/0063).
- `Indexer::get_mempool_stream` takes no timeout. The stream is a
  subscription the server ends at the next block, so a call deadline only
  ever cut it short. `GrpcIndexer` sends no `grpc-timeout` on it, and the
  connection it opens on stays bounded by `time::INDEXER_CONNECT_TIMEOUT`.
- `time::HEAVY_UNARY_TIMEOUT` is `time::FINITE_STREAM_TIMEOUT`, 120 s in
  place of 20 s. Every caller was a finite server stream (a block range,
  the subtree roots, a transparent address's transactions) and the bound
  covers the whole download, which the old value cut short on a slow
  server or link. A stall between messages is still caught by
  `time::STREAM_MSG_TIMEOUT`.

##### Removed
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

## 4f04d38c16cb032edffe1823d07bfc75bcf9103b

Since d4ac5772d7fc5d4ca621e57523d28f1b24ac24c5.

Audited `zingo`, `pepper-sync`, `zingolib`, `zingo-nym-proxy-ffi`, `zingo-netutils`.

### zingo

#### [Unreleased]

##### Added
- `send_swap_deposit(vault_address, amount, memo_hex)` pays a swap deposit that
  carries a memo: a deshield to a reserved wallet-owned transparent address,
  then that address paying the vault with the memo in an OP_RETURN. It sends
  outright and answers `{ txids }` in order, the vault payment last, the shape
  `confirm` answers with. When the deshield was transmitted and the OP_RETURN
  step failed, it answers `ZingolibError::SendAfterDeshield` and the proposal
  stays stored with the deshield's txid: `confirm` resumes it and answers the
  vault payment's txid alone, and proposing again is refused until then.
- `ZingolibError::SendAfterDeshield(String)`, the answer above. Its text
  names the deshield's txid.
- `reserve_refund_address()` reserves the wallet's next refund address and
  reports it in the shape of `create_new_transparent_address`, for a swap
  provider to refund a deposit to.
- `derive_refund_address()` reports that same address without reserving it,
  for a quote to name while the swap is still being chosen: a dropped quote
  leaves the refund index where it was, and the commit reserves it.

##### Changed
- BREAKING: `IndexerConnection.server_uri: String` is now
  `IndexerConnection.indexer: IndexerChoice`, a uniffi enum of `Offline`,
  `Default`, and `Named { uri }`. `Offline` replaces the empty string,
  `Default` attaches to the chain's Default Indexer (mainnet's is
  `https://mainnet.zainod.zingolabs.dev:443`; a chain without one fails
  `Init`), and `Named` carries the URI the string carried before.
- BREAKING: `change_server(serveruri: String)` is now
  `change_server(choice: IndexerChoice)`. `Offline` disconnects the
  session through `go_offline` instead of binding a never-dialed
  placeholder URI, and a `Default` on a chain without a Default Indexer
  fails `InvalidInput` (zingo-adrs zingolib/0063).

### pepper-sync

#### [Unreleased]

##### Changed
- `sync::MAX_REORG_ALLOWANCE` is 1000, following zebra's
  `MAX_BLOCK_REORG_HEIGHT`, which zebra 5.2.0 raised from 100 and has kept
  since. A re-org up to 1000 blocks deep is truncated and scanned again,
  where a re-org deeper than 100 blocks cleared the wallet's chain data
  before. The wallet keeps the wallet blocks and, through
  `SHARDTREE_CHECKPOINT_ROLLING_WINDOW_SIZE` and `MAX_SHARDTREE_CHECKPOINTS`,
  the shard tree checkpoints of the last 1000 scanned blocks, and
  transparent address discovery searches the 1000 blocks below the last
  known chain height at the start of a sync session. A wallet whose last
  known chain height is more than 1000 blocks above the server's chain
  height returns `SyncError::ChainError`, where the bound was 100.
- BREAKING: `wallet::traits::SyncShardTrees::update_shard_trees` takes the
  session's chain height and the wallet's highest scanned block as of the
  task's selection, in place of the wallet's highest scanned block at
  processing time. A load's rolling checkpoint window hangs from the chain
  height, so only the loads inside the top window of the chain place it,
  whatever task they belong to. Every load also places a checkpoint at its
  own last block, so a session stopped after it anchors a spend there, and
  the anchor retention boundaries as of that block or the highest scanned
  block when that is higher, so such a session anchors a pool crossing
  too. Before, every load of a task above the highest scanned height placed
  a full window hanging from its own last block, which the next load's
  inserts pruned, and the scan and the update could disagree once another
  task moved the wallet's highest scanned block between a load's scan and
  its update.
- A block hash that disagrees more than `MAX_REORG_ALLOWANCE` below the
  chain height the wallet's scanned state was formed against is a
  different chain: the wallet is cleared and
  `ServerError::ChainVerificationError` returned, as for a re-org deeper
  than the allowance. The depth was measured from the wallet's highest
  scanned block, so a wallet stopped between the loads of a task that met
  such a disagreement attempted a truncation, found no checkpoint at the
  fork, and was cleared with `SyncError::TruncationError` instead.
- Scanning places a shard tree checkpoint only on the blocks the wallet
  will hold one for: the top `SHARDTREE_CHECKPOINT_ROLLING_WINDOW_SIZE`
  blocks of a range scanned above the highest scanned height, the blocks of
  a lower range inside that window, and the anchor retention boundaries
  inside their window. Every other block's checkpoint was built, inserted
  and pruned from each pool's tree for nothing, a fixed cost per block per
  active pool that grew with the ironwood pool. The window was sized by
  `MAX_SHARDTREE_CHECKPOINTS` before, which counts the pinned anchor
  boundaries the rolling budget excludes, so the bottom six blocks of every
  window were checkpointed and pruned as well. The heights come from one function,
  `witness::checkpoint_heights`, which the shard tree update also uses to
  decide the checkpoints it adds for blocks that leave a pool's tree
  unchanged, so the two sides agree. A scan task carries the wallet's
  highest scanned height from its selection for this.

### zingolib

#### [Unreleased]

##### Added
- `LightWallet::pending_op_return_deshield` reports the deshield txid of a
  stored OP_RETURN proposal that waits for `send_stored_proposal` to resume
  it.
- `SendError::OpReturnResumePending`: `propose_send_with_op_return` returns it
  while such a proposal is stored, since a new proposal would drop the one
  the resume needs.
- `testutils::mock_indexer::MockChain::mine_filler_orchard_block` mines a block
  of orchard actions no wallet decrypts, so a scan task over the mock chain
  splits into loads by output count.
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

##### Changed
- `wallet::legacy::MAX_REORG` follows `pepper_sync::sync::MAX_REORG_ALLOWANCE`
  to 1000, so a legacy witness tree keeps 1000 checkpoints, and
  `LightWallet::clear_all` re-targets only the transactions confirmed more
  than 1000 blocks below the last known chain height.

### zingo-netutils

#### [Unreleased]

##### Added
- `default_indexer`, the Default Indexer per chain: `default_indexer(chain)`
  answers the zingolabs endpoint a session attaches to when the consumer
  goes online without naming one, `MAINNET_DEFAULT_INDEXER`
  (`https://mainnet.zainod.zingolabs.dev:443`) for mainnet and nothing for
  testnet until a zingolabs testnet host exists (zingo-adrs zingolib/0063).

## d4ac5772d7fc5d4ca621e57523d28f1b24ac24c5

Since 502a453fe3329ecded1872f0c856b56f141c8d6a.

Audited `zingo`, `pepper-sync`, `zingolib`, `zingo-nym-proxy-ffi`, `zingo-netutils`.

### zingo

#### [Unreleased]

##### Fixed
- The `mobile` profile of the root workspace builds with `panic = "unwind"`,
  the strategy the standalone zingo-netutils workspace already uses for the
  proxy library. The iOS app links both static archives into one binary, and
  the two copies of std resolve to one panic runtime, so the abort runtime of
  `libzingo.a` ended the app on every panic inside a tokio task of the proxy,
  which Nym's SOCKS5 tasks raise on a closed input channel (#2926). tokio
  now contains such a panic to its task, and UniFFI returns a panic at the
  FFI boundary as an error.
- `poll_sync` returns `Panic` with the panic's message when the sync task
  panicked, instead of re-raising the panic under the client lock and
  poisoning it for the rest of the session.
- The panic hook writes each panic's message, location and backtrace to the
  `log` sink and to stderr, where it stored the report in silence before. On
  iOS the two Binding Layer archives share one std and so one hook, so the
  proxy's panics are logged by it as well. The hook is installed on the
  first exported call of any kind; UniFFI offers no hook at library load.
- The last panic's report lives in a thread-local, so a panic on another
  thread, such as a Nym SOCKS5 task, no longer overwrites the report that the
  `Panic` error of a guarded call carries.
- The recovery contract after `Panic` or `LightclientLockPoisoned`: a panic
  under the client's write guard poisons the lock, every later call fails
  with `LightclientLockPoisoned`, and the next `init_*` call clears the
  poison. A consumer recovers by re-initializing from its saved wallet bytes,
  as a relaunch did under `panic = "abort"`. A lock-discipline test pins the
  sequence.

### pepper-sync

#### [Unreleased]

##### Fixed
- The scan results of a task's loads are processed in block height order.
  The loads of a scan range are scanned concurrently and returned in
  completion order, so a load could be processed before a lower load of the
  same range. When the nullifier map is capped by the performance level,
  every processed load of a range above unscanned ranges is scanned without
  mapping, and a note found in the lower load then recorded the higher load
  as a range whose nullifiers must be re-fetched before the note is known to
  be unspent. That re-fetch only runs once every range below is scanned, so a
  note received at the chain tip stayed unspendable for the whole historic
  sync. A result arriving above an unprocessed lower load of its task is now
  held back until that load arrives, and a worker takes a new load only while
  the scanning workers and held results together stay within the worker pool,
  so the loads in memory never exceed the pool.

### zingolib

#### [Unreleased]

##### Added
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

##### Changed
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

##### Fixed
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

## 502a453fe3329ecded1872f0c856b56f141c8d6a

Since ba7336710419c9ac1e9362ac1b4e5b0073ff477e.

Audited `zingo`, `pepper-sync`, `zingolib`, `zingo-nym-proxy-ffi`, `zingo-netutils`.

### zingo

#### [Unreleased]

##### Added
- `status_sync` reports `total_blocks`, the block span from the wallet birthday
  to the last known chain height, beside the `total_blocks_scanned` count. The
  `sync_complete` document of `poll_sync` reports `total_outputs_scanned` and
  `total_outputs`, the session's final output totals. Every other key is
  unchanged; both documents are now rendered by
  `zingolib::perspective::sync_progress`.

### pepper-sync

#### [0.6.0] - 2026-10-15

##### Added
- `sync::SyncStatus::total_blocks`, the block span from the wallet birthday to
  the last known chain height, the denominator `sync_status` already divided
  by and never reported.
- `sync::SyncStatus::nullifier_retrieval_pending`, whether any scan range still
  awaits nullifier mapping or refetching.
- `sync::SyncResult::total_outputs_scanned`, `sync::SyncResult::total_outputs`,
  and `sync::SyncResult::nullifier_retrieval_pending`, copied from the final
  sync status of the session, so a consumer can derive the session's total
  progress from the result alone.
- BREAKING: `error::ScanError::TransactionNotServed` variant, returned when
  the server does not serve a transaction that its own data placed in the
  chain: one the sync engine discovered through trial decryption, spend
  detection or transparent address discovery. The served data is inconsistent,
  so the error recommends `SyncRecoveryObservables::ServerUnavailable`, and
  the consumer should switch to a different server and sync again. A
  transaction a consumer's scan target names is not covered: that target is
  dropped instead.
- `wallet::ScanTarget::new`, the one constructor of a consumer's scan target
  from a block height and an optional txid, and the `block_height` and `txid`
  accessors.

##### Changed
- `sync::sync_status`: the session counts saturate against a stale initial
  sync state, whose previously scanned counts stand at or above the wallet's
  whole span, instead of underflowing. The pool totals and the block span are
- The ironwood subtree roots are fetched on every chain. The wallet checks the
  lightwallet protocol version to ensure ironwood is served, so a server that
  does not serve them is an error rather than a chain without NU6.3.
- BREAKING: `wallet::ScanTarget` has private fields. A consumer constructs a
  target through `ScanTarget::new(block_height, Option<TxId>)` and reads it
  through its accessors; the `narrow_scan_area` flag and the all-zero txid
  standing for "no transaction" are gone. Two targets naming the same block
  height and txid are the same target, and adding one merges it into the one
  the sync state holds. A target also records, internally, the shielded pools
  its transaction was found to hold notes of and whether the sync engine or
  the consumer added it. `ScanTarget` is serialized as version 1, carrying the
  optional txid, the pools and the origin; a version 0 target is read as a
  consumer's target with no pool, a zero txid becoming none. (#2862)
- The narrow range of blocks prioritised around a scan target is 1,000 blocks,
  down from 10,000. A detected spend prioritises the narrow range around the
  spending transaction rather than the whole shard of the spent note's pool: a
  spent note needs no witness, and a change note in the spending transaction
  prioritises its own pool's shard when it is found.
- A pool rescan targets the wallet's transactions above the rescan height as
  the sync engine's own rather than as a consumer's, since the wallet's
  records of the pool are wrong and the chain's are not, so one the server no
  longer serves is reported as an inconsistency.

##### Removed
- **Breaking.** `sync::SyncStatus::percentage_total_blocks_scanned`,
  `sync::SyncStatus::percentage_total_outputs_scanned`, and
  `sync::SyncResult::percentage_total_outputs_scanned`. The engine reports the
  counts and spans the percentages were derived from; the derivation, with its
  clamp, its reading of an empty span as complete, and its one-step-short
  reading while nullifiers await retrieval, now lives in
  `zingolib::perspective::sync_progress`.
- **Breaking.** The `Display` and `From<_> for json::JsonValue` implementations
  of `sync::SyncStatus` and `sync::SyncResult`. `zingolib::perspective::sync_progress`
  renders both, with the same text and the same JSON keys. pepper-sync no longer
  depends on the `json` crate.
- **Breaking.** `sync::SyncStatus::percentage_session_blocks_scanned` and
  `sync::SyncStatus::percentage_session_outputs_scanned`. These were the only fields whose
  computation could abort the process, and no consumer read them: the CLI's progress
  surfaces take `total_outputs_scanned`, `total_outputs`, and `is_complete()`, and
  `SyncResult` carries the total percentage only. A consumer that wants a session
  percentage computes it from the session and total counts the struct still reports. The
  two fields also leave the `json::JsonValue` rendering of a sync status.

##### Fixed
- `sync` makes the server requests of its session start, the chain height,
  the tree states that bound the session and the subtree roots, with the
  wallet lock released, and takes the lock only to apply what they return. A
  consumer reading the wallet, including `sync_status` and a save, no longer
  waits for a slow server to answer them. Against zaino, whose
  `GetSubtreeRoots` serves one block per subtree, a fresh wallet held the lock
  for the whole fetch. (#2961)
- `sync` observes a `SyncMode::Shutdown` request while a session-start server
  request is pending, abandons the request and returns its result, instead of
  shutting down only once the request is answered or fails. The abandoned
  request is left to the fetcher, which is aborted at shutdown rather than
  joined. (#2962)
- A transaction request that zaino refuses with "retry with a fresh snapshot",
  because it fell between two mempool snapshots, is sent again, at most three
  times, instead of ending the sync session with a server error.
- `sync` fetches subtree roots from the newest recorded shard range rather than
  the shard tree's stored shard count. Scanning advances that count past the
  roots the server holds, so after the first sync session the fetch returned
  nothing and the shard range list never grew: every shard the wallet completed
  by scanning had no shard range, and the trailing "incomplete shard" the
  spendability check and the chain tip priority range start from reached back
  to a root that could be months old. The ranges are now rebuilt from the fetch
  index, so range `i` belongs to subtree root `i`, and the newest recorded root
  is fetched again every session, which corrects a range whose completing block
  a re-org moved. An existing wallet catches up on its next session. (#2951)
- A fetched subtree root completing at or below the recorded newest height adds
  no shard range. After a shard tree rollback refetched its bare roots, the
  root completing at the recorded height pushed a degenerate one-block range.
  Shard ranges are contiguous: each spans at least two blocks, each starts at
  the completing block of the one before, and their ends strictly increase.
  (#2952)
- A fetched subtree root for a shard that scanning populated but left with a
  gap becomes the cached annotation of the shard's root node, so the shard's
  root is computable before the gap is scanned and the leaves scanned in
  afterwards are checked against it. The root used to be skipped, leaving a
  shard that completed on chain while partially scanned without a computable
  root, and a witness that needed it failed although the note's shard and the
  anchor's shard were scanned. (#2954)
- The scan ranges prioritised around a scan target at the start of a sync
  session follow the pools the target's transaction holds notes of, recorded
  when the notes are found: the whole shard of each such pool, and the narrow
  range of blocks around a target with none. Every target used to be
  prioritised as an ironwood target, which `determine_block_range` resolved to
  the orchard shard before NU6.3 and the ironwood shard after, so a sapling
  note's shard, or an orchard note's shard once ironwood had completed shards,
  could be left at `Historic` behind the whole unscanned history. (#2957)
- A scan target that recorded a pool is kept until, for every such pool, its
  block lies below the completing block of the pool's newest recorded shard
  and every recorded shard range holding the block is scanned through its
  completing block. The target used to be dropped as soon as the fully scanned
  height passed it, so the rest of a shard mined while the wallet was closed
  arrived as `Historic` with nothing left to prioritise it. A target on the
  newest completing block is kept, as that block also holds the first
  commitments of the incomplete shard. (#2958)
- A consumer's scan target whose transaction the server does not serve is
  dropped with a warning and the scan continues, where it used to fail every
  scan of its range. A consumer's target whose block height lies below the
  wallet birthday or above the chain height is dropped at the start of the
  session. Network weather on any target is reported as the transient failure
  it is and drops nothing. (#2959)
- A re-org truncation removes the scan targets above the truncation height
  with the wallet's blocks, transactions, nullifiers and outpoints. A target
  above it names a transaction in a block the wallet no longer holds and asked
  the server for it when the replacing blocks were scanned. (#2960)

### zingolib

#### [Unreleased]

##### Removed
- **Breaking:** remove `wallet::keys::legacy::extended_transparent` from the public API. The module is crate-private: its `ExtendedPrivKey` and `ExtendedPubKey` hold the 32 secret-key bytes or the 33 compressed-point bytes and the 32-byte chain code the wallet file stores, and each reader validates the scalar or the point through the `zcash_transparent` account key types before the wallet loads. `Debug` prints a BLAKE2b digest of both fields. The derivation API (`KeyIndex`, `with_seed`, `derive_private_key`, `derive_public_key`, `get_ext_taddr_from_bip39seed`), which nothing called, is gone. zingolib no longer depends on `secp256k1`, `hmac` or `sha2` directly.

#### [7.0.0] - 2026-10-15

##### Added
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

##### Changed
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
- **Breaking:** the values of `LightWallet::outpoint_map`, and the scan
  targets `LightWallet::clear_all` and the legacy wallet import add, are
  `pepper_sync::wallet::ScanTarget` with private fields, constructed through
  `ScanTarget::new(block_height, Option<TxId>)` and read through its
  accessors. A wallet file written before the change still loads.

##### Fixed
- `LightWallet::spendable_balance` and note selection require the anchor's
  shard to be scanned as well as the note's. The witness path's right-hand
  siblings are computed from the anchor's shard up to the anchor, so a note in
  a scanned shard could count as spendable while its witness could not be
  built. `InputSource::anchor_computable` checks the anchor's shard, where it
  checked the birthday shard, which is what the backend's canonical crossing
  proposal asks of it. (#2953)

### zingo-netutils

#### [Unreleased]

##### Removed
- `time::test::WALLET_RECORD_LAG_BOUND`, behind `testutils`. The live test
  that bounded the sender's wallet record reaching the mempool retired
  with the regtest removal, and no other test enforced the bound.

#### [6.0.0] - 2026-10-15

##### Added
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

##### Changed
- `lightwallet-protocol` moves from 0.3.0 to 0.4.0, whose committed
  bindings carry the Ironwood proto fields.

## ba7336710419c9ac1e9362ac1b4e5b0073ff477e

Since 6d037df7a4f4f72f219fbadd8c6fe34d8c8ea97c.

Audited `zingo`, `pepper-sync`, `zingolib`, `zingo-nym-proxy-ffi`, `zingo-netutils`.

### zingo

#### [Unreleased]

##### Added
- The committed `src/exported_surface.txt` pins the exported surface: every
  uniffi item in the crate's sources, the `uniffi.toml` settings, the locked
  uniffi version and the package name. A test fails when the crate and the
  file differ, and a second test fails when a `macro_rules!` body emits uniffi
  items the first test does not expand.
- `probe_server(server_uri)` checks an indexer without a wallet and reports
  how far it got as JSON. The `outcome` is `unresolved`, `unreachable`,
  `noAnswer`, `refused` or `verified`, beside the `host`, `port` and
  `resolved` addresses the probe used. `noAnswer` names the bound that fired
  in `after_seconds`, whether the connection or the request ran out of time.
  `unreachable` covers a connection that failed or broke under the request,
  and `refused` is reserved for a status the indexer itself returned. A
  `verified` report carries the server's `details` as an object with the
  fields `LightClient::info` reports. An address without a host is an
  `InvalidInput` error.
- `read_wallet_chain` returns the chain a wallet file was written for
  (`main`, `test` or `regtest`), so a consumer can compare it with the
  server's before opening the wallet.
- `ZingolibError::WalletChainMismatch`: `init_from_bytes` returns it, in
  place of `Init`, when the wallet bytes were written for another chain.

##### Changed
- **Breaking:** the bindings come from `#[uniffi::export]` attributes and the
  uniffi derives on uniffi 0.32.2 in place of `zingo.udl`. The UDL, the
  `build.rs` and the crate's `uniffi-bindgen` binary target are gone, and
  `zingo-uniffi-bindgen` generates the Kotlin and Swift bindings in library
  mode from the compiled library. `uniffi.toml` pins the Kotlin load name
  `uniffi_zingo`, so the Android loader does not change. A consumer regenerates
  its bindings; the old generated files do not load the new library.
- **Breaking:** `init_new`, `init_from_seed`, `init_from_ufvk` and
  `init_from_bytes` take one `IndexerConnection` record (`server_uri`,
  `chain_hint` and `sync`) in place of the four loose arguments, and
  `set_config_wallet_to_prod` takes one `SyncSettings` record
  (`performance_level` and `min_confirmations`). `get_latest_block_server` and
  `change_server` keep their UDL argument label `serveruri`, so the Swift label
  stays `serveruri:`.
- BREAKING: moves to the librustzcash NU7 pre-release cohort zingolib
  pins. The viewing key parser lists a P2SH viewing key item as `transparent`
  beside a P2PKH one.
- **Breaking:** `get_version` returns zingolib's `zl_` descriptor alone. The
  consumer's `zm_` half, the `ZINGO_MOBILE_DESCRIPTOR` variable and the
  `zm_description` build script are gone; a consumer computes its own
  descriptor and joins the two itself.
- The crate joins the root workspace. Its manifest names the features its old
  workspace carried (`nym` and `perspective` on zingolib, `lightwalletd-tonic`
  on zcash_client_backend, the runtime features on tokio), and its release
  profile is the root workspace's `[profile.mobile]`, which the builder ships.

### pepper-sync

#### [Unreleased]

##### Added
- `sync::ScanRange::encloses` and `sync::ScanRange::overlaps`, the geometry of
  a scan range against a block range, and `sync::ScanPriority::in_flight`, the
  priority the wallet holds a selected range at while its scan task runs.

##### Changed
- Scanning reads version 2 zingo memos, which carry a recipient's unified
  address with its ZIP 316 revision and metadata, through
  `ParsedMemo::into_unified_addresses`.
- BREAKING: the Zcash stack moves to the librustzcash NU7 pre-release cohort:
  `zcash_client_backend` 0.25.0-pre.1, `zcash_keys` 0.17.0-pre.1, `zcash_primitives` 0.31.0-pre.1, `zcash_proofs` 0.31.0-pre.1, `zcash_protocol` 0.11.0-pre.0, `zcash_address` 0.14.0-pre.1, `zcash_transparent` 0.11.0-pre.1, `zcash_encoding` 0.5, `zcash_note_encryption` 0.5, `zcash_script` 0.6, `orchard` 0.16, `sapling-crypto` 0.9, `incrementalmerkletree` 0.9, `shardtree` 0.8, `zip32` 0.3, `bip32` 0.6, `jubjub` 0.11, `secp256k1` 0.33, `rand` 0.10. `LocalNetwork` gains its `nu7` field, the note-size constants
  come from `orchard::note_encryption` and `sapling_crypto::note_encryption`
  where `zcash_note_encryption` exported them, and the `ShieldedOutput` bound
  loses its ciphertext-size parameter.
- A note's recipient full unified address is encoded with every receiver it
  carries, in the wallet file and through
  `OutputInterface::encoded_recipient_full_unified_address`. `zcash_keys`
  0.17 made `UnifiedAddress::encode` omit the transparent receiver of a
  shielded address, which is the sharing form and not the recorded one.

##### Fixed
- `sync` makes every server request that the processing of scan results
  depends on before it updates the wallet, so a failed request leaves the
  wallet as it was. Spend detection only reads the wallet's nullifier and
  outpoint maps, and a spend stays mapped until the cleanup drops it behind the
  fully scanned height, so recording a spend on its note or coin can be
  repeated. A failed request for a spending transaction used to remove the
  spend from the map with the note left unspent, and a later sync session
  could miss the spend. A pool rescan fetches its frontier before it clears
  the pool's records, where a failed request used to remove the pool's
  transactions with their scan ranges still recorded as scanned. (#2834)
- Scan results of a load whose scan range a re-org truncated or re-prioritised
  while it was being scanned, or over which a later scan task was selected, are
  discarded, and the blocks of the load the wallet still holds for that task
  are scanned again. The decision is per task: a load names the task it belongs
  to, and the engine keeps the tasks in flight in selection order. When the
  server reported a chain height below the wallet's during a sync session with
  a scan of the chain tip range in flight, the wallet truncated the range and
  then panicked while processing the scan results. An error returned by such a
  scan is discarded in the same way, where it ended the sync session before.
- Re-org handling resets the blocks of the failed `Verify` load within
  whichever wallet range holds them, so the loader splits a `Verify` scan task
  at a load budget like any other. Before, the reset panicked when the loader
  had split the range, and a `Verify` task scanned as one load bypassed the
  output and nullifier budgets.

### zingolib

#### [Unreleased]

##### Added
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
- Add `wallet::keys::WalletKind` and `LightWallet::kind`, the wallet's key material as one of `Mnemonic`, `SpendingKey`, `ViewingKey` with the receivers the key holds, or `NoKeys`, or `KeyError::NoAccountKeys` for a wallet without account zero. zingo-cli and the FFI each computed this themselves.

##### Changed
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

### zingo-nym-proxy-ffi

#### [Unreleased]

##### Changed
- **Breaking:** the uniffi pin moves from 0.28 to 0.32.2, the root workspace's
  pin, and `zingo-uniffi-bindgen` generates the crate's bindings in library
  mode from the compiled library. A consumer regenerates its bindings; the
  generated files of an older uniffi do not load the new library.
- The crate joins the zingo-netutils workspace. Its own lockfile, `[patch]`
  stanza and nextest configuration move to that workspace, whose CI job tests
  the crate without `live-mixnet`.

### zingo-netutils

#### [Unreleased]

##### Added
- The crate re-exports tonic's `TimeoutExpired` beside `Status`, the marker
  tonic leaves in a status's source chain when the client's own request
  deadline fired, so a consumer tells a timed-out request apart from a
  verdict the indexer returned.

##### Changed
- BREAKING: `rand` 0.10. `provider::rotation_interval` takes a `rand` 0.10
  generator, and the exit tiers shuffle with the thread-local generator
  where they drew `rand::rngs::OsRng`, a type `rand` 0.10 removed.
- `lightwallet-protocol` moves to 0.4.0, the upstream rev whose committed
  bindings carry the Ironwood proto fields. The workspace no longer enables
  `rebuild-proto`, so a build of zingo-netutils no longer runs protoc.

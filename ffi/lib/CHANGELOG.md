# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added
- `nym_http_get`, `nym_http_post` and `nym_grpc_call` send a request to any
  server over Nym and fail with the typed `NymRequestError`. `nym_grpc_call`
  calls any unary lightwallet-protocol method by its path, with proto3 JSON in
  and out.
- `network_status()` answers `NetworkStatus { indexer, nym }`, absent while
  offline: `indexer` is an `UplinkSummary { status, label, severity }` and
  `nym` a `NymStatus`. The library restarts a lost Nym client by itself.
- `os_reported_change()` tells the uplink the host's network changed.
- `parse_address` answers `can_receive_memo` for every address and
  `transparent_receiver` (`p2pkh`, `p2sh` or `pq_p2sh`) for a transparent
  address, a TEX address and a unified address that holds one. A unified
  address also carries `revision` (`r0` or `r2`), `unknown_receivers`,
  `expiry_height` and `expiry_time`, the last two null when the address has
  no expiry.
- **Breaking:** `IndexerConnection.nym_cache_dir`, an optional directory
  where the Nym client keeps its state between sessions.
- `get_value_transfers` answers each value transfer with `op_return_data`, the
  UTF-8 text of its transaction's OP_RETURN outputs.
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
  `IndexerConnection.chain_hint` takes, and an unknown hint is an
  `Initialization` failure.
  The value is zingolib's `MAINNET_DEFAULT_INDEXER`, so a consumer no longer
  restates it.
- `send_swap_deposit(vault_address, amount, memo_hex)` pays a swap deposit that
  carries a memo: a deshield to a reserved wallet-owned transparent address,
  then that address paying the vault with the memo in an OP_RETURN. It sends
  outright and answers `{ txids }` in order, the vault payment last, the shape
  `confirm` answers with. When the deshield was transmitted and the OP_RETURN
  step failed, it answers a `SendAfterDeshield` failure and the proposal
  stays stored with the deshield's txid: `confirm` resumes it and answers the
  vault payment's txid alone, and proposing again is refused until then.
- `Failure::SendAfterDeshield`, the kind of the answer above. Its `detail`
  names the deshield's txid.
- `reserve_refund_address()` reserves the wallet's next refund address and
  reports it in the shape of `create_new_transparent_address`, for a swap
  provider to refund a deposit to.
- `derive_refund_address()` reports that same address without reserving it,
  for a quote to name while the swap is still being chosen: a dropped quote
  leaves the refund index where it was, and the commit reserves it.
- `status_sync` reports `total_blocks`, the block span from the wallet birthday
  to the last known chain height, beside the `total_blocks_scanned` count. The
  `sync_complete` document of `poll_sync` reports `total_outputs_scanned` and
  `total_outputs`, the session's final output totals. Every other key is
  unchanged; both documents are now rendered by
  `zingolib::perspective::sync_progress`.
- The committed `src/exported_surface.snapshot.txt` pins the exported surface: every
  uniffi item in the crate's sources, the `uniffi.toml` settings, the locked
  uniffi version and the package name. A test fails when the crate and the
  file differ, and a second test fails when a `macro_rules!` body emits uniffi
  items the first test does not expand.
- `probe_server(server_uri)` checks an indexer without a wallet and reports
  how far it got as JSON. The `outcome` is `unresolved`, `unreachable`,
  `noAnswer`, `refused` or `verified`, beside the `host`, `port` and
  `resolved` addresses the probe used, looked up over DNS-over-HTTPS or
  DNS-over-TLS. `noAnswer` names the bound that fired
  in `after_seconds`, whether the connection or the request ran out of time.
  `unreachable` covers a connection that failed or broke under the request,
  and `refused` is reserved for a status the indexer itself returned. A
  `verified` report carries the server's `details` as an object with the
  fields `LightClient::info` reports. An address without a host is an
  `InvalidInput` error.
- `read_wallet_chain` returns the chain a wallet file was written for
  (`main`, `test` or `regtest`), so a consumer can compare it with the
  server's before opening the wallet.
- `FailureKind::WalletChainMismatch`: `init_from_bytes` returns a failure of
  this kind, in place of `Initialization`, when the wallet bytes were written
  for another chain.
- `preview_send(send_json)`, `preview_send_all_shielded_funds(address, memo)`
  and `preview_shield()` answer exactly what `send`,
  `send_all_shielded_funds` and `shield` answer, without storing a proposal or pausing sync. They are the calls for
  a screen that shows a fee while the user is still deciding. A proposal
  made only to show a fee held a continuous sync session paused with nothing
  to resume it (zingolib#3104). They answer on the read lock.
- `decline()` drops the proposal `send`, `send_all_shielded_funds` or
  `shield` stored, without transmitting it, and lets sync resume: the counterpart of
  `confirm`. It succeeds with no proposal stored. A stored proposal holds
  sync paused until `confirm` or `decline` settles it, and the docs of the
  three proposing calls now say so.

### Changed
- **Breaking:** the four ways to load a wallet (`init_new`, `init_from_seed`,
  `init_from_ufvk`, `init_from_bytes`) answer the same in the same
  circumstance. Three new `FailureKind` values take cases that were
  `Initialization`: `InitServer` for a server address that cannot work and a
  chain without a default server, `InitKey` for a seed or viewing key that does
  not parse or belongs to another network, and `InitWalletFile` for wallet
  bytes that do not decode. `Initialization` keeps every other failure. They
  come after `WalletChainMismatch`, so the wire index of every existing kind
  stays the same.
- **Breaking:** a server that does not answer no longer stops `init_new`,
  `init_from_seed` or `init_from_ufvk`, as it already did not stop
  `init_from_bytes`. The wallet loads without an indexer and `run_sync` dials
  the URI again. A create whose dial or chain tip request fails starts at the
  Library Birthday. `init_from_bytes` no longer does this for a URI with an
  unknown scheme or no authority: that is `InitServer`.
- An offline `init_from_bytes` reads the chain from the wallet header and opens
  under that chain alone, in place of trying `main`, `test` and `regtest` in
  turn, so a wallet that does not decode reports the failure under its own
  chain.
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
- A send, a shield or a migration part on a session that runs no Nym client
  fails, where it transmitted over nakednet. The Binding Layer does not
  enable zingolib's `experimental` feature, and it always sets the
  mixnet, so a
  session it builds is not affected.
- **Breaking:** `change_server` restarts a running or paused sync, running, on
  the new indexer and drops a stored proposal. Do not call `stop_sync` before
  it or `run_sync` after it.
- The Swift package links the `Network` framework and `libresolv` beside
  `SystemConfiguration`, because the in-process Nym client reads the device's
  network interfaces and DNS servers. An app that takes the package needs no
  change. An app that links `Zingolib.xcframework` by itself must add both.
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
- The schedule of a `regtest:<schedule>` chain hint accepts the key `nu8`.
  A schedule out of activation order now fails when it is parsed: an upgrade
  below an earlier one, or an upgrade scheduled above one that is `off`.
  The key `all` still stops at NU6.3.
- **Breaking:** the JSON of a transaction summary names its transparent
  outputs `transparent_outputs` and `outgoing_transparent_outputs`, where it
  named them `transparent_coins` and `outgoing_transparent_coins`.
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
- **Breaking:** the package is `zingolib-ffi`, renamed from `zingo`.
  The `[lib]` table pins the library name `zingo`, so the built libraries
  (`libuniffi_zingo.so` on Android, `libzingo.a` on iOS), the UniFFI namespace
  `zingo`, the Kotlin load name `uniffi_zingo`, the Kotlin package
  `uniffi.zingo` and the Swift source `zingo.swift` with the `zingoFFI` module
  are unchanged.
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
- BREAKING: moves to the librustzcash release cohort zingolib requires
  (`zcash_client_backend` 0.26.0, `zcash_keys` 0.18.1,
  `zcash_primitives` 0.32.1, `zcash_protocol` 0.12.1 and
  their siblings), which sets the NU7 mainnet activation height, 3,543,405,
  and the NU8 mainnet activation height, 3,685,000. The viewing key parser lists a P2SH
  viewing key item as `transparent` beside a P2PKH one, and a shielded
  unified address with a transparent receiver is rendered with that
  receiver.
- The iOS Prebuilt Bundle ships one archive, `Zingolib.xcframework`, and
  `ZingoNymProxyFFI.xcframework` is gone. The app then links one Rust std
  and one `rust_eh_personality` beside its C++ and Objective-C personality
  routines, the three that compact unwind encodes. Two archives brought two,
  and the linker of Xcode 26.3 refused the app's link with "Too many
  personality routines for compact unwind to encode". The `ZingoBindings`
  product, which the app imports, is unchanged.
- BREAKING: `change_server(choice: IndexerChoice)` takes the uniffi enum
  `IndexerChoice` of `Offline`, `Default`, and `Named { uri }` in place of a
  `serveruri: String`. `Offline` disconnects the session through
  `go_offline` instead of binding a never-dialed placeholder URI, `Default`
  attaches to the chain's Default Indexer (mainnet's is
  `https://zec.global:443`; a chain without one fails
  `InvalidInput`), and `Named` carries the URI the string carried before
  (zingo-adrs zingolib/0063). `get_latest_block_server` keeps its argument
  label `serveruri`, so the Swift label stays `serveruri:`.
- **Breaking:** the bindings come from `#[uniffi::export]` attributes and the
  uniffi derives on uniffi 0.32.2 in place of `zingo.udl`. The UDL, the
  `build.rs` and the crate's `uniffi-bindgen` binary target are gone, and
  `zingo-uniffi-bindgen` generates the Kotlin and Swift bindings in library
  mode from the compiled library. `uniffi.toml` pins the Kotlin load name
  `uniffi_zingo`, so the Android loader does not change. A consumer regenerates
  its bindings; the old generated files do not load the new library.
- **Breaking:** `init_new`, `init_from_seed`, `init_from_ufvk` and
  `init_from_bytes` take one `IndexerConnection` record (`indexer`, an
  `IndexerChoice` where `Offline` replaces the empty server string and
  `Default` attaches to the chain's Default Indexer, failing
  `Initialization` on a chain without one; `chain_hint`; and `sync`) in
  place of the four loose arguments, and `set_config_wallet_to_prod` takes
  one `SyncSettings` record
  (`performance_level` and `min_confirmations`).
- **Breaking:** `get_version` returns zingolib's `zl_` descriptor alone. The
  consumer's `zm_` half, the `ZINGO_MOBILE_DESCRIPTOR` variable and the
  `zm_description` build script are gone; a consumer computes its own
  descriptor and joins the two itself.
- The crate joins the root workspace. Its manifest names the features its old
  workspace carried (`nym` and `perspective` on zingolib, `lightwalletd-tonic`
  on zcash_client_backend, the runtime features on tokio), and its release
  profile is the root workspace's `[profile.mobile]`, which the builder ships.
- Testnet has a Default Indexer, `https://testnet.zec.rocks:443`.
  `default_indexer` answers it for a testnet hint, where it answered nothing,
  and `IndexerChoice::Default` on testnet attaches to it, where the four
  `init_*` calls failed `Initialization` and `change_server` failed
  `InvalidInput`.
  Regtest is the one chain left without a Default Indexer.
- Indexer connections and the untunneled price fetch resolve host names over
  DNS-over-HTTPS and DNS-over-TLS, where they asked the operating system's
  resolver, so no lookup goes out as plaintext DNS.
- **Breaking:** `execute_due_parts`, which exists only in a build with the
  `unstable` feature, answers with new JSON keys. The list `outcomes` is
  `part_reports`, and the key `result` of each entry is `outcome`. Zingolib
  now names an enum of the ways a call ended an `Outcome` and a struct of
  facts about what a call did a `Report`, and retires the suffix `Result`.
  The keys follow the renamed `BatchReport::part_reports`
  and `PartReport::outcome`. The values under each key are unchanged.

### Removed
- **Breaking:** `attach_mixnet`, `enable_mixnet`, `disable_mixnet`,
  `mixnet_indicator`, `mixnet_bootstrap_detail`, `mixnet_fetch`,
  `ZingolibError.Mixnet`, and the `zingolib-nym-proxy-ffi` feature.
- BREAKING: `set_broadcast_candidates`. Migration parts go to the Session
  Indexer like every Transmission (zingo-adrs zingolib/0063), so there is no
  dedicated migration transmission endpoint to set.
- **Breaking:** `UplinkStatus.Intermittent`. The path is the OS's report
  (down or up); a lossy link shows as its server's status.

### Fixed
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
- An error message no longer repeats a cause that an outer error prints
  before other text of its own. It already did not repeat a cause printed at
  the end of the outer text.
- `send_swap_deposit` answers `InvalidInput` for a malformed or a
  non-transparent `vault_address`. It answered `Send`, the class a consumer
  retries.
- The `mobile` profile of the root workspace builds with `panic = "unwind"`,
  the strategy the proxy library already used in its former workspace. The
  iOS app links both static archives into one binary, and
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

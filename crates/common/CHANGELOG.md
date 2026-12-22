# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added
- `UnifiedKeyStore::holds_transparent_key` says whether the key store can
  derive transparent addresses.
- `address_book::ReceiverIds` looks up the id of a receiver in a set of book
  entries.
- `TransparentScope::scheme` gives the `DerivationScheme` of a scope: `Bip44`
  with its `zcash_keys` `TransparentKeyScope`, or `Zip333` with its
  `zip32::Scope`. `TransparentScope::purpose` gives its `Purpose`: `External`,
  `Internal` or `Refund`.

### Changed
- **Breaking:** `config::TransparentAddressDiscovery::gap_limit` is a
  `config::GapLimit`, from 1 to 100, where it was a `u8`. `GapLimit::new`
  returns `None` outside those bounds, and parsing one from text fails with
  `InvalidGapLimit`. `TransparentAddressDiscovery::disabled` has a gap limit
  of 1, where it had 0, and still searches no BIP 44 scope. A stored config
  with a gap limit outside the bounds is read with the nearest bound.
- **Breaking:** `config::TransparentAddressDiscovery::gap_limits` returns
  `GapLimits`, where it returned an `Option` that was `None` for a gap limit of
  zero.
- **Breaking:** `TransparentScope` names its ephemeral BIP 44 scope `SingleUse`,
  where it was `Refund`. It gains `PQExternal`, the hd_keychain of an
  account's ZIP 333 post-quantum receivers, whose address index is the ZIP 333
  key index. `derive_address` returns a `DeriveAddressError`, where it returned
  a `bip32::Error`.
- **Breaking:** `TransparentAddressBook::new` takes an optional `PqKeySource`,
  which derives the ZIP 333 keys of each account from the wallet seed. The
  book holds the post-quantum receivers in the `PQExternal` hd_keychain, in the
  external scope, with the Bonsai scheme and the regular mode. The book holds
  the receiver of key index 0 of each account and no other, as the "Initial
  restrictions" of ZIP 333 recommend. No gap limit applies to it, and use of
  the receiver moves no window. `post_quantum_receiver` gives that receiver
  and its id. `reserve_next` fails with `BookError::UnsupportedScope` for the
  scope, and an id with another key index fails with
  `BookError::PostQuantumIndexNotZero`. `pq_signing_key`
  gives the key origin and public key of a receiver. A book without a key
  source holds no post-quantum receiver, and `post_quantum_receiver` fails with
  `BookError::NoPostQuantumKeySource`. The book accepts a Mainnet key source,
  and zingolib gives it none.
- **Breaking:** a `wallet::TransparentOutput`, the wallet's record of an
  output it owns, holds an `OnChainTransparentOutput`, the output as its
  transaction carries it: a legacy `TxOut` or a ZIP 273 post-quantum output.
  `on_chain` returns it. `legacy_txout` returns the legacy `TxOut` as an
  `Option` and replaces `txout`. `TransparentOutputOps::from_parts` takes an
  `OnChainTransparentOutput`. `OnChainTransparentOutput::receiver` gives the
  receiver that the output pays, and
  `wallet::post_quantum_output` gives the post-quantum output that pays a
  receiver. The record is written as version 3, which stores the output
  format. Versions 1 and 2 still read, and an earlier release refuses a
  version 3 record.
- `engine::TransactionRecordOps` gains `with_transparent_outputs_of`, which
  gives a transaction record the transparent outputs that only a second scan
  of the same transaction found.

### Deprecated

### Removed
- **Breaking:** `TransparentAddressBook::discovery`.
- **Breaking:** the conversion of a `TransparentScope` into a `zcash_keys`
  `TransparentKeyScope`, which no post-quantum scope has. Read
  `TransparentScope::scheme`.

### Fixed

## [0.1.0] - 2026-12-17

### Added
- The crate holds the types a zingo wallet file stores and a consumer needs
  without the wallet, split out of `zingolib`. `zingolib` re-exports each at
  its old path.
- `blockchain` module: `ChainType` and `InvalidChainType`. It also holds the
  tree state that an indexer serves, as `TreeStateReply`. The height is a
  `BlockHeight` and the hash is a `BlockHash`, or the `InvalidTreeState` that
  names the field. The tree of each pool is a `Tree`, which is `Omitted`,
  `Served` with its bytes, or `Malformed` with the hex error. The crate
  depends on `hex` for these types.
- `blockchain::local_network`, behind the `test-features` feature: a `const`
  constructor of a `zcash_protocol::local_consensus::LocalNetwork` from
  `(NetworkUpgrade, height)` activation steps. The feature turns on
  `zcash_protocol/local-consensus`.
- `keys` module: `UnifiedKeyStore`, `UnifiedAddressId`, `ReceiverSelection`,
  `KeyError`, `encode_ufvk` and the `KEY_TYPE_EMPTY`, `KEY_TYPE_VIEW` and
  `KEY_TYPE_SPEND` constants. `UnifiedKeyStore::determine_nth_valid_sapling_diversifier`
  is public.
- `address_book` module: `TransparentAddressBook`, the watch set
  and reservation state of a wallet's transparent receivers, with `BookError`,
  `NewlyWatched` and `Reserved`. `TransparentScope::ALL` lists the scopes, and
  a `zcash_keys` `TransparentKeyScope` converts to a `TransparentScope` or
  fails with `UnsupportedTransparentKeyScope`.
- `serialization` module: the `ReadableWriteable` trait, its implementations
  for the legacy orchard and sapling key types, and `read_version`, which
  reads a serialized version byte and refuses one above the given version.
- `status` module: `ConfirmationStatus` and its codec, which were the
  `confirmation_status` module of `zingo-status` 0.3.0. That crate is
  retired.
- `memo` module: the encoding of the wallet's addresses in a memo field,
  `ParsedMemo`, `PackedMemo`, `MEMO_LEN`, `create_wallet_internal_memo`, the
  deprecated `create_wallet_internal_memo_version_1`, `parse_zingo_memo`
  and the readers and writers of the raw unified address encodings, which
  were the whole of `zingo-memo` 0.3.0. That crate is retired. The bytes of
  memo versions 0, 1 and 2 are unchanged. The module adds memo version 3,
  a list of tagged records with one record per recipient, where a reader
  skips a record whose typecode it does not know. A record holds a unified
  address or a TEX address: `Recipient`, `ParsedMemo::Version3`,
  `ParsedMemo::into_tex_recipients`, `TexHash` and `TEX_HASH_LEN`.
  `create_wallet_internal_memo` takes a list of `Recipient` in place of a
  list of unified addresses, and writes version 3 when the list holds a TEX
  address.
- `price` module: `Price` and `PriceList` with the codec of the price list,
  which were part of `zingo-price` 0.3.0. The price fetch is the
  `price` module of `zingolib`, built with its `nym` feature.
- The wallet data that the sync engine of `pepper-sync` writes, split out of
  `pepper-sync`, which re-exports each item at its old path. The `wallet`
  module holds `ScanTarget`, `TreeBounds`, `OutputId`, `NullifierMap`,
  `WalletBlock`, `TransactionRecord`, `WalletNote`, `OutgoingNote`,
  `TransparentOutput`, `ShardTrees`, the note and shard store aliases, the
  output traits, `PoolActivation`, `pool_upgrade`, `MAX_REORG_ALLOWANCE` and
  `SHARDTREE_CHECKPOINT_ROLLING_WINDOW_SIZE`. The `keys` module gains `KeyId`,
  `AddressIndex` and the
  `keys::transparent` module with `TransparentAddressId`, `TransparentScope`
  and `derive_address`. The `shardtree_ext` module holds the domain-typed
  wrappers over the boolean operations of shardtree.
  `wallet::parse_encoded_memos` reads the wallet's encoded memos from a list
  of notes, and `TransactionRecord::change_memos` reads them from the
  notes of a transaction that were received on an internal key.
- `sync` module: the progress record of the sync engine of `pepper-sync`,
  split out of `pepper-sync`, which re-exports each item at its old path. It
  holds `SyncState` with its scan-range logic, `InitialSyncState`,
  `ScanRange`, `ScanPriority` and `add_scan_targets`, and re-exports
  `MAX_REORG_ALLOWANCE` and `SHARDTREE_CHECKPOINT_ROLLING_WINDOW_SIZE`.
- `config` module: `SyncConfig`, `PerformanceLevel`,
  `TransparentAddressDiscovery` and `TransparentAddressDiscoveryScopes`, the
  `config` module of `pepper-sync` 0.7.0, which re-exports it at its old
  path.
- `engine` module, which holds the operations that the sync engine of
  `pepper-sync` runs on the wallet data and the progress record. The module
  is public only because the engine lives in another crate. It is hidden
  from the documentation and `pepper-sync` does not re-export it, but a
  crate that imports one of its traits can still call the operations, and a
  call from outside the engine can break the invariants of the progress
  record. It holds one sealed extension trait per type, which no other crate
  can implement:
  `SyncStateOps`, `InitialSyncStateOps`, `ScanTargetOps`, `WalletBlockOps`,
  `TransactionRecordOps`, `TransparentOutputOps`, `WalletNoteOps`,
  `OutgoingNoteOps`, `KeyIdOps` and `ShardTreesOps`. It also holds
  `ScanTargetOrigin`, `VerifyEnd`, `empty_shard_tree`, `overlaps`,
  `encode_orchard_receiver`, `SHARD_HEIGHT` and `VERIFY_BLOCK_RANGE_SIZE`.
  `WalletBlockParts`, `TransactionRecordParts` and `InitialSyncStateParts`
  name the fields that the `from_parts` constructor of each record takes.
  The other modules expose the paths and the inherent methods that
  `pepper-sync` 0.7.0 exposed.
- `serialization` feature, on by default in the crate and enabled by the
  `wallet_essentials` feature of `pepper-sync`. It adds the
  `wallet::serialization` module with the `read` and `write` codecs of the
  wallet data and `write_string`, the codecs of `SyncState` and of the
  `config` types, and the `jubjub` and `zcash_client_backend` dependencies.
  The codecs of the key store are in every build.
- `test-features` feature, which exposes the test constructors of the wallet
  types and of `SyncState`, the `*_for_test` methods and
  `shardtree_ext::assert_raw_boolean_calls_confined`, which fails when the
  sources of a crate call a shardtree boolean operation outside the wrapper.
- `SyncState::caught_up_height` reports the chain height the wallet last
  caught up to during the current sync session. It is held in memory only
  and is not written to the wallet file.

### Changed
- **Breaking:** `blockchain::ChainType::Regtest` holds a `zcash_protocol`
  `local_consensus::LocalNetwork`, where it held the `ActivationHeights` of
  `zingo_common_components`. The crate no longer depends on
  `zingo_common_components`. A regtest chain can activate NU8: its heights
  are built with `LocalNetwork::new` from activation steps in order.
  `ChainType::DEFAULT_REGTEST` and
  `ChainType::DEFAULT_REGTEST_NETWORK` give the chain that the name
  `regtest` parses to: every network upgrade through NU6.3 at block 1.
- **Breaking:** `keys::KeyError` gains `TransparentAddressBook`, which holds a
  `BookError`, and `PostQuantumReceiverUnsupported`.
- `config::TransparentAddressDiscovery::gap_limits` gives the lookahead
  window of the searched scopes as `zcash_keys` `GapLimits`, or `None` when
  the gap limit is zero. `searches` says whether a scope is searched. A
  `TransparentAddressBook` is built from a `TransparentAddressDiscovery`,
  which `discovery` returns and `set_discovery` replaces.
- `TransparentAddressBook::add_account` adds an account's viewing key, and
  `reserved_count` gives how many receivers of a chain are handed out or
  found in use. `BookError` gains `AccountExists`.
- **Breaking:** the Zcash stack moves to the librustzcash NU8 release
  cohort on crates.io: `zcash_client_backend` 0.26.0, `zcash_keys` 0.18.1,
  `zcash_primitives` 0.32.1, `zcash_protocol` 0.12.1, `zcash_address` 0.15.1,
  `zcash_transparent` 0.13.1, `zcash_encoding` 0.6.0, `orchard` 0.17.0 and
  `sapling-crypto` 0.10.0. Every type these crates export through this
  crate's API is the type of that cohort.
- `ChainType` gives the NU8 activation height that `zcash_protocol` 0.12.1
  sets: 3,685,000 on mainnet and 4,726,000 on testnet. A regtest chain has one
  when its `LocalNetwork` names it.
- The memo codec reads a receiver of typecode `0x04` as
  `Receiver::PqP2sh`, the ZIP 273 post-quantum receiver, where it read
  `Receiver::Unknown`. The bytes written for it are unchanged.
- A unified spending key that lacks a pool's key converts to
  `KeyError::NoSpendCapability` for that pool.

### Fixed
- `SyncState::read` keeps no scan range that holds no block. A wallet file
  with a range such as `5..5` gave the sync engine a range with nothing to
  scan, and `SyncState::highest_scanned_height` read the block below such a
  range as scanned.

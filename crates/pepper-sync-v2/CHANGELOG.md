# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added
- `sync_with_transport(request, transport)` syncs a wallet over
  `zcash.lightclient.v2.IndexService`. It scans the tip range first, follows
  `StreamTip` (`TipMode::Continuous` by default, `TipMode::UntilTip` to stop
  at the tip), then scans history oldest first, and returns a `SyncReport`
  with the `WalletStore` to save for the next sync.
- `SyncRequest.progress` takes a bounded `tokio::sync::mpsc::Sender` and
  receives the `WalletStore` each time more of the chain is settled, so an
  interrupted sync resumes from the last one saved.
- `BlockTransport` carries the `GetBlock` retrievals, sent in batches of four
  with decoys. `GrpcTransport::new` dials each request directly and
  `GrpcTransport::with_connector` sends each over a fresh connector stream.
  A failed retrieval is sent again up to three times.
- `WalletStore::load` and `WalletStore::save` read and atomically write the
  stored state; `balance`, `latest` and `resume_height` read it.
- The `nym` feature adds `IndexerServer`, which runs the whole sync over Nym
  call framing.

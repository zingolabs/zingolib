# NU8 Emergency Branch Integration Notes (`zingolib`)

This branch (`feat/nu8-emergency-branch-id`, stacked on `feat/stateless-rpc-upgrade-activation`) prepares `zingolib` for **NU8 (`BranchId::Nu8 = 0x42e13092`)** with:

- **Testnet activation height wired statically:** `TestNetwork::activation_height(NetworkUpgrade::Nu8) = Some(BlockHeight(4_726_000))` (zero extra RPCs on Testnet).
- **Mainnet activation height unscheduled (`None`):** resolved statelessly per send/propose/migration/transmit via `GetLightdInfo` (`upgradeName`/`upgradeHeight` pre-activation with expiry capping + 3-block hold window including canonical ZIP 318 crossings, and cold-boot `consensusBranchId = 42e13092` post-activation). Public mainnet catalog servers enforce 2-of-3 independent operator quorum within 5 blocks drift (with 1-block activation-boundary tolerance); Nym mixnet (strictly fail-closed when not ready), proxied, offline, canonical migration, non-Mainnet, and custom endpoints stay `PinnedSingleServer` (zero clearnet peer probes).
- **ZIP 219 Sapling deposit closure (consensus + wallet rule):** proposals (including `create_send_proposal_on_chain`, `create_send_all_proposal_on_chain`, and `create_shield_proposal_on_chain`) reject both net Sapling deposits (`valueBalanceSapling < 0`) and any step combining a Sapling output (payment or change) with any Orchard, Ironwood, or transparent input when NU8 is active; `zcash_primitives::transaction::builder::Builder` also enforces `valueBalanceSapling >= 0` as defense-in-depth. Pure Sapling withdrawals and pure Sapling-to-Sapling spends remain permitted.
- **`pepper-sync` interim v7 resilience:** unparseable future-version transactions (e.g. v7 wire format) are logged and skipped in mempool monitoring, transparent address discovery (`get_transparent_address_transactions`), and confirmed transaction scanning (`scan_transactions`) so sync does not wedge prior to landing a full v7 reader.
- **ADR 0020 compliance:** `zcash_pool_migration = "=0.2.0"` remains untouched and its lockfile tripwire (`upstream_version_is_the_adjudicated_one`) passes unchanged.

## Required `[patch.crates-io]` for `zingo-mobile` & Downstream Embedders

Cargo **only honors `[patch.crates-io]` in the top-level workspace root `Cargo.toml`**. Until upstream publishes `zcash_protocol 0.11.1` and `zcash_primitives 0.31.1` on crates.io, `zingo-mobile` and any other downstream workspace consuming this `zingolib` branch **must** add the exact pinned `rev` entries below to its own root `Cargo.toml` (pin by immutable `rev`, not mutable `branch`):

```toml
[patch.crates-io]
# Keep existing rustls-platform-verifier patch if present, and add:
zcash_protocol = { git = "https://github.com/zcashlabs/librustzcash.git", rev = "261a2564098728cd9fa3466ad5cb310e5c9c4f33" }
zcash_primitives = { git = "https://github.com/zcashlabs/librustzcash.git", rev = "261a2564098728cd9fa3466ad5cb310e5c9c4f33" }
```

Note that the backport preserves crate versions `zcash_protocol = "0.11.0"` and `zcash_primitives = "0.31.0"` and keeps `LocalNetwork` struct fields source-compatible, so `zingolib`'s exact `=0.11.0` / `=0.31.0` pins and unpatched upstream crates (`zcash_client_backend`, `zcash_pool_migration`, `zcash_keys`, `zcash_proofs`, `zcash_transparent`, `zcash_address`) all resolve without conflict.

### `pczt` Consumer Caveat

`zingolib` does not pull in `pczt`. However, downstream workspaces that **also** depend on `pczt 0.10.0` alongside `zingolib` cannot use `nu8-branch-id-0.31` alone because `pczt 0.10.0` exhaustively matches `BranchId` and will fail to compile against `BranchId::Nu8`. Workspaces pulling `pczt` must patch from the `nu8-branch-id-0.31-pczt` branch (or wait for the upstream `librustzcash` point release).

## Operational Caveats & Known Limitations

1. **Offline (`Indexerless`) signing on Mainnet post-NU8:** Because `Mainnet::activation_height(NetworkUpgrade::Nu8)` is compiled as `None`, offline (`Indexerless`) signing has no indexer metadata and signs against the statically known branch (`BranchId::Nu7`). Once Mainnet activates NU8, `transmit_calculated` will detect the stale `Nu7` branch against the fresh indexer tip and fail the pre-signed transaction rather than broadcasting it. Users who need offline signing across or after Mainnet NU8 activation should either sign online or upgrade to a release with the locked Mainnet NU8 height compiled in.
2. **Wallet-file downgrade incompatibility:** Once a wallet syncs or records transactions serialized under `BranchId::Nu8` (`0x42e13092`), downgrading to an older `zingolib` binary that lacks `BranchId::Nu8` will fail to deserialize those stored transactions. Treat upgrading to an NU8-capable wallet release as one-way once NU8 blocks/transactions are persisted.
3. **Regtest FFI `ActivationHeights`:** The FFI regtest activation-heights bridge does not yet expose a separate `nu8` field (keeping `LocalNetwork` source-compatible with upstream `0.11.0`). Regtest FFI callers testing NU8 behavior should use `Testnet` (`4_726_000`) or Rust-level `RuntimeChainType::with_upgrade_activation(..., NetworkUpgrade::Nu8, ...)`.
4. **Per-call `GetLightdInfo` on Mainnet while NU8 is unscheduled:** While `Mainnet::Nu8 == None`, each online `propose_*`, `preview_*`, `send`, and `transmit_*` call resolves `GetLightdInfo` (and quorum peers if NU8 is advertised on a public catalog server) without caching. On Testnet (where `Nu8 = 4_726_000` is compiled in) and once Mainnet's NU8 height is statically compiled in, this path is completely dormant with zero extra RPCs.

## `zingod` / Indexer Coordination

- `zingod` pins the same `zcash_protocol 0.11.0` / `zcash_primitives 0.31.0` cohort and needs the same 2-crate `[patch.crates-io]` block pinned to `rev = "261a2564098728cd9fa3466ad5cb310e5c9c4f33"` (or upstream point release) paired with an NU8-aware `zebrad` backend so `GetLightdInfo` serves:
  - Pre-activation: `upgradeName = "NU8"` and `upgradeHeight = <activation_height>`
  - Post-activation: `consensusBranchId = "42e13092"`
- At least 2 of the 3 reviewed mainnet operator groups (`zec.stardust.rest`, `zec.rocks`, `fastz.cash`) must advertise matching NU8 metadata within 5 blocks of each other for public mainnet quorum confirmation to succeed.

## Pre-Activation Prerequisite: Read-Only ZIP 248 v7 Transaction Parser

- **Required before v7 funds can be received or spent:** Although `pepper-sync` skips unparseable confirmed and mempool v7 transactions so a v7 coinbase or dust payment cannot brick sync, incoming v7 payments (shielded or transparent) **will not be credited or spendable** until a read-only ZIP 248 v7 transaction parser lands in `zcash_primitives` (planned as follow-up PR 3 / upstream NU8 `librustzcash` release). Do not treat v7 parsing as optional for full post-NU8 functionality; this emergency branch ensures safe branch-ID signing, ZIP 219 compliance, and non-wedging sync while v7 wire support is finalized upstream.

# NU8 Emergency Branch Integration Notes (`zingolib`)

This branch (`feat/nu8-emergency-branch-id`, stacked on `feat/stateless-rpc-upgrade-activation`) prepares `zingolib` for **NU8 (`BranchId::Nu8 = 0x42e13092`)** with:

- **Testnet activation height wired statically:** `TestNetwork::activation_height(NetworkUpgrade::Nu8) = Some(BlockHeight(4_726_000))` (zero extra RPCs on Testnet).
- **Mainnet activation height unscheduled (`None`):** resolved statelessly per send/propose/migration/transmit via `GetLightdInfo` (`upgradeName`/`upgradeHeight` pre-activation with expiry capping + 3-block hold window, and cold-boot `consensusBranchId = 42e13092` post-activation). Public mainnet catalog servers enforce 2-of-3 independent operator quorum within 5 blocks drift; Nym mixnet, proxied, offline, non-Mainnet, and custom endpoints stay strictly `PinnedSingleServer` (zero clearnet peer probes).
- **ZIP 219 Sapling deposit closure:** proposals and transaction builder reject net Sapling deposits (`valueBalanceSapling < 0`) when NU8 is active while allowing Sapling withdrawals and pure Sapling-to-Sapling spends.
- **`pepper-sync` mempool kill-switch fix:** unparseable foreign mempool transactions (e.g. future v7 or unknown branch IDs) are logged and skipped instead of aborting continuous sync.
- **ADR 0020 compliance:** `zcash_pool_migration = "=0.2.0"` remains untouched and its lockfile tripwire (`upstream_version_is_the_adjudicated_one`) passes unchanged.

## Required `[patch.crates-io]` for `zingo-mobile` & Downstream Embedders

Cargo **only honors `[patch.crates-io]` in the top-level workspace root `Cargo.toml`**. Until upstream publishes `zcash_protocol 0.11.1` and `zcash_primitives 0.31.1` on crates.io, `zingo-mobile` and any other downstream workspace consuming this `zingolib` branch **must** add the two patch entries below to its own root `Cargo.toml` (pointed at the published git URL/rev or local checkout of `nu8-branch-id-0.31`):

```toml
[patch.crates-io]
# Keep existing rustls-platform-verifier patch if present, and add:
zcash_protocol = { git = "https://github.com/<org>/librustzcash", branch = "nu8-branch-id-0.31" }
zcash_primitives = { git = "https://github.com/<org>/librustzcash", branch = "nu8-branch-id-0.31" }
```

*(For local workspace builds next to `zingolib-librustzcash-nu8`, use `{ path = "../zingolib-librustzcash-nu8/components/zcash_protocol" }` and `{ path = "../zingolib-librustzcash-nu8/zcash_primitives" }`.)*

Note that the backport preserves crate versions `zcash_protocol = "0.11.0"` and `zcash_primitives = "0.31.0"` and keeps `LocalNetwork` struct fields source-compatible, so `zingolib`'s exact `=0.11.0` / `=0.31.0` pins and unpatched upstream crates (`zcash_client_backend`, `zcash_pool_migration`, `zcash_keys`, `zcash_proofs`, `zcash_transparent`, `zcash_address`) all resolve without conflict.

## `zingod` / Indexer Coordination

- `zingod` pins the same `zcash_protocol 0.11.0` / `zcash_primitives 0.31.0` cohort and will need the same 2-crate `[patch.crates-io]` block (or upstream point release) paired with an NU8-aware `zebrad` backend so `GetLightdInfo` serves:
  - Pre-activation: `upgradeName = "NU8"` and `upgradeHeight = <activation_height>`
  - Post-activation: `consensusBranchId = "42e13092"`
- At least 2 of the 3 reviewed mainnet operator groups (`zec.stardust.rest`, `zec.rocks`, `fastz.cash`) must advertise matching NU8 metadata within 5 blocks of each other for public mainnet quorum confirmation to succeed.

## Optional Follow-Up (PR 3)

- **Read-only ZIP 248 v7 transaction parser** in `zcash_primitives` for parsing incoming v7 payments / coinbases if/when v7 transactions appear on the network. In the meantime, PR 1 ensures foreign unparseable v7 mempool transactions cannot kill continuous sync.

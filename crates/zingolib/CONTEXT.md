# zingolib Domain Glossary

> This file is a pure glossary. No implementation details, no specs, no plans.

---

## Chain

**ChainType** — The network a wallet connects to: `Mainnet`, `Testnet`, or `Regtest`. `Regtest` carries a `zcash_protocol` `LocalNetwork` to configure protocol upgrade heights locally.

**Block Height** — A `u32`-compatible integer identifying a block's position on the chain. Used as the primary ordering key for sync progress.

**Birthday** — The earliest block height at which a wallet may have received funds. Scanning begins here on first sync. Birthday is a property of a wallet, never of a pool or an upgrade: a pool begins at its Pool Activation, and a network upgrade has an activation height. *Avoid*: pool birthday.

**Library Birthday** — A per-ChainType block height baked into each zingolib release, chosen so that it had already been mined when the release was cut. Any wallet a given release creates necessarily post-dates the release, so this height is a safe Birthday for a NewSeed wallet created while Indexerless, where no Indexer can report the chain height. It never applies to restores: a restored seed or viewing key may predate the library, so restoring always requires a caller-supplied Birthday. The caller passes it explicitly; the library only publishes the value.

**Chain Tip** — The range of blocks at the top of the blockchain starting from the lowest block containing the last note commitment to the most recent shard, up to the current chain height. Distinct from "chain height" (highest known block).

**Spend-Evidence Ceiling** — The block height through which the wallet's evidence of spends and transaction inclusion is complete: every block at or below it has been scanned with its nullifiers mapped, so a note spent or a transaction mined at or below this height is provably visible. Distinct from chain height (highest known header, which may exceed what scanning has reached) and from the highest scanned block (scan ranges complete out of order, and a scanned-but-unmapped block still lacks spend evidence). Judgments that condemn bind to the Spend-Evidence Ceiling. Declaring a transaction expired-unmined or a migration part dead is such a judgment. Judgments that plan forward may use chain height. Counted from the wallet birthday upward, where the Spend-Evidence Floor is counted from the chain height downward. *Avoid*: Spend-Evidence Height, the name this term carried until 2026-11-19.

**Spend-Evidence Floor** — The lowest block height from which the wallet's evidence of spends is complete up to the chain height. For a shielded note, every block at or above the floor has been scanned. A scanned block may still await its nullifier mapping, so the absence of a recorded spend proves a shielded note unspent when two conditions hold: the note is mined at or above the floor, and every block range whose nullifiers the wallet must refetch for the note has been scanned with its nullifiers mapped. For a transparent transparent output the floor sits lower, because the wallet learns every transaction that spends its transparent transparent outputs before scanning begins. There, the floor is the lowest height above which no block range the wallet has prioritised for scanning remains unscanned, and a transparent output mined at or above it with no recorded spend is unspent. A note mined below the floor may have a spend in an unscanned block above it, even when the note sits at or below the Spend-Evidence Ceiling. Judgments that vouch bind to the Spend-Evidence Floor. Declaring a note spendable with certainty is such a judgment. *Avoid*: spend horizon, the name this term carried in code until 2026-11-19.

**Re-org** — A chain reorganisation. The sync engine detects this by checking block hash continuity in a verification window at the top of the locally known chain.

---

## Pools and Outputs

**Pool** — A shielding protocol or address type. Four pools exist: `Transparent`, `Sapling`, `Orchard`, and `Ironwood`. The Ironwood pool activates at NU6.3 and succeeds Orchard; the Orchard→Ironwood migration (ZIP 318) moves value between them.

**Pool Activation** — The block height at which a shielded pool begins to exist on the chain, derived solely from the chain's consensus parameters through a single pool-to-network-upgrade mapping: Sapling activates at the Sapling upgrade, Orchard at NU5, Ironwood at NU6.3. Every height clamp involving a pool's existence — the witness guard's clamp of the wallet Birthday to the Pool Activation, the migration schedule's activation floor — is a derivation from Pool Activation, never an independent mapping. A pool is never said to have a Birthday (see Birthday).

**Ironwood** — The shielded pool introduced by NU6.3. An Ironwood note is addressed through the same receiver as an Orchard note: the Ironwood receiver of a Unified Address *is* its Orchard receiver. Under the ZIP 318 Turnstile, ordinary payments into the old Orchard pool are disabled after NU6.3 activation, so new payments to that receiver travel as Ironwood.

**Turnstile** — The ZIP 318 consensus mechanism that, from NU6.3 activation, constrains old-Orchard-pool spends to spends-plus-change and disables ordinary payments into that pool. It makes the Orchard→Ironwood migration effectively mandatory and bounds circulating supply as value crosses pools.

**Migration** — The ZIP 318 retirement of the Orchard pool into its Ironwood successor: the consensus event, enforced by the Turnstile from NU6.3, that disables ordinary payments into old-Orchard and forces its value across to Ironwood. It names a specific protocol event for one fixed pool pair (Orchard→Ironwood), not a generic movement of funds between pools — moving value between any other pools is an ordinary Send. A wallet migrates either by the private, scheduled two-phase flow (note splitting, then canonical Parts) or by the immediate, non-private Drain. *Avoid*: "migrate" for a user-chosen cross-pool sweep (that is a Send, not a Migration).

**Drain** — The immediate, non-private migration path (ZIP 318's "migrate immediately" option): spend every Orchard note worth more than the Sweep Minimum straight into Ironwood in one round of no-change transactions, accepting that the on-chain amounts are the wallet's real values and so correlate. Unlike the private path's Parts, a Drain is *transmitted* over the ordinary send connection, never over the decoupled Migration Transmission Endpoint. Its destination is fixed at Ironwood, because Migration retires exactly one pool. *Avoid*: "migrate" unqualified for this path (the private scheduled flow is equally a Migration; a Drain is specifically the immediate, non-private one).

**Sweep Minimum** — The ZIP 318 migration policy threshold (provisionally twice the ZIP-317 marginal fee). Migration never selects a note worth at most the Sweep Minimum: the policy demands a note return strictly more than a safety factor over its true marginal spend cost, not merely break even. Distinct from Dust, which is a smaller, balance-level threshold.

**Stranded** — Value a migration plan leaves behind in the Orchard pool because moving it is not worthwhile. This covers notes worth at most the Sweep Minimum, pooled balance too small to fund the smallest denomination, and balance that would arrive at or below the Sweep Minimum after fees. A plan reports its stranded value explicitly; value is never dropped silently.

**Denomination** — A canonical value permitted for a migration Part's Ironwood output, drawn from a small standard set fixed by ZIP 318 and shared by every migrating wallet, so migrated amounts collide across the whole population instead of fingerprinting a wallet. Value below the smallest Denomination cannot cross the Turnstile as a standard note. *Avoid*: "bucket" for a value quantum (the early Shielded Labs migration writing used it that way); in this repo a Bucket is a scheduling window only.

**Part** — One canonical pool-crossing migration transfer: a transaction with exactly one Orchard spend and one Ironwood output worth a single Denomination, no change output, and the canonical fee. A migration is a set of Parts, each pre-funded by an exactly-sized note so no Part waits on another's change.

**Note splitting** — Phase 1 of the private Migration: Orchard→Orchard self-sends that reshape a wallet's arbitrary Orchard notes into notes worth exactly one Denomination plus a Part fee, so each later Part spends one note with no change. Both ends are shielded, so it reveals no value and may run before NU6.3 activation; it is *transmitted* over the ordinary connection, never over the Migration Transmission Endpoint. It both merges fragments and divides large notes (see Round). *Avoid*: "splitting" for the fan-out alone.

**Round** — One group of independent Note-splitting transactions built and transmitted together. Rounds are sequential: a Round's shielded outputs must confirm and be witnessed before the next Round can spend them, because a later Round's inputs are an earlier Round's outputs. A wallet needs about log₃₂(N) Rounds and most need one. A consumer drives Phase 1 one Round per call. Distinct from a Batch, which is a group of Phase 2 Parts, and from a Bucket, which is the window a Batch transmits in; neither is a splitting step.

**Bucket** — A migration scheduling window: the span of consecutive block heights between one Boundary and the next. A Part assigned to a Bucket is transmitted while the chain tip is inside that window. A Bucket says only when a Part is sent, never what it proves against: the anchor comes from a separate draw at proving time (see Anchor age). Buckets are windows in chain time, never value quanta (see Denomination).

**Batch** — The Parts assigned to one Bucket: the group a user signs and transmits together in a single visit, since one visit while the window is open sends all of them. Batch membership falls out of the Poisson schedule's drawn transmission heights; nothing sizes Batches toward a visit target. Distinct from a Round, which is a Phase 1 splitting step, and from a Cohort, which spans wallets instead of collecting one wallet's own Parts.

**Boundary** — A block height divisible by the ratified bucket modulus. Boundaries delimit Buckets and are identical for every wallet on the network, so a migration transaction anchored at a Boundary reveals nothing about when its wallet planned or signed it. Every Part's anchor is a Boundary, but never the one that opens the Bucket it transmits in (see Anchor age).

**Anchor age** — How many Boundaries below the most recent Boundary a Part's anchor sits, counted at proving time. Drawn per Part when it proves and never zero, so a Part's anchor is always a Boundary the chain has already passed and whose Cohort has had time to accumulate before the Part proves against it. Small ages are the likeliest and the draw is capped, so anchors stay recent without ever being the newest tree state in existence.

**Anchor draw** — The canonical random choice, made for each Part when it proves, of the Boundary that Part proves against. The drawn Boundary sits one or more Anchor ages below the Part's transmission window, small ages are the likeliest, the age is capped, and the draw repeats until the Boundary is one the Part may legally use: at or above the Ironwood activation, and no earlier than the confirmation of the note the Part spends. The rule is the same for every migrating wallet, so a Part's anchor places it in a Cohort instead of fingerprinting its wallet. When no legal Boundary exists the window is too early for the Part, which is a scheduling fact rather than a passing failure. *Avoid*: "anchor selection" for the same act, and never describe the draw as choosing when a Part transmits; that is its Bucket.

**Cohort** — The Parts, across all wallets on the network, that prove against the same anchor Boundary. A Cohort is the anonymity set the anchor draw exists to build: the more Parts have accumulated at a Boundary, the less a Part's anchor distinguishes the wallet that sent it. *Avoid*: Cohort for one wallet's own Parts sharing a transmission window — that is a Batch.

**Note** — A shielded output belonging to the Sapling, Orchard, or Ironwood pool.

**Transparent Output** — An output in the transparent pool (UTXO). `OnChainTransparentOutput` is the output as its transaction carries it, in the legacy or the post-quantum format; `TransparentOutput` is the wallet's record of one it owns. *Avoid*: coin, txout.

**Output** — General term for either a Note or a Transparent Output. Identified by `OutputId` (txid + output index) and tagged with `PoolType`.

**Nullifier** — A one-time token derived from a Note that, when seen on-chain, proves the Note was spent.

**Outpoint** — A reference to a Transparent Output (txid + output index) used to detect transparent spends.

---

## Keys and Addresses

**Unified Key Store** — The wallet's key hierarchy. Derives keys for all supported pools from a single BIP-39 seed phrase under ZIP-32.

**Unified Address (UA)** — A single address encoding receivers for multiple pools (Orchard, Sapling, Transparent). Defined by ZIP-316.

**Receiver Selection** — The subset of pools enabled for a given Unified Address.

**Account** — A ZIP-32 account within the key store, identified by `zip32::AccountId`. A wallet may hold multiple accounts, each with its own derived `UnifiedKeyStore`. Accounts are created sequentially; the limit is the 31-bit `AccountId` ceiling (effectively unreachable).

**Spending Wallet** — A wallet created from a mnemonic phrase or Unified Spending Key. Has full spend capability: can propose transactions, calculate them, and sign them for Transmission. Returns `RecoveryInfo` on request.

**View-only Wallet** — A wallet created from a Unified Full Viewing Key. Can scan the chain, detect received funds, and report balances, but cannot sign transactions. Has no `RecoveryInfo`.

**RecoveryInfo** — The minimum data needed to restore a Spending Wallet on a new device: seed phrase, birthday, and account count. Not available for View-only Wallets.

**Transparent Address Discovery** — The process of scanning for transactions related to transparent addresses up to a configured gap limit.

---

## Wallet

**LightWallet** — The wallet's internal data store. Holds keys, wallet transactions, shard trees, and sync state. Not part of the public contract — all external access is intended to go through `LightClient` passthrough methods. Direct access via the temporary `LightClient::wallet()` escape hatch is pending removal as the passthrough API is completed.

**TransactionRecord** — An on-chain transaction containing wallet-relevant Notes, Transparent Outputs, and spend data as decoded by the sync engine. *Avoid*: WalletTransaction (the name of the type before the rename).

**WalletBlock** — A compact record of a scanned block, retained only at scan range bounds or when it contains wallet-relevant transactions.

**Shard Tree** — An incremental Merkle tree structure used to build note commitment tree witnesses required for spending Notes.

**Frontier** — The right edge of a note commitment tree: the newest commitment plus the minimal set of subtree roots needed to keep appending and to compute the current root. A Frontier locates the tree's end — its position is what a Checkpoint records — but proves nothing about interior commitments; witnesses come from scanned subtrees, not Frontiers. Serving a Frontier at a height is how a wallet joins the chain at its Birthday without scanning prior history.

**Checkpoint** — An association between a Block Height and the state a Shard Tree had at that height: the position of its Frontier, or emptiness. Checkpoints are the only height-indexed data in a Shard Tree; they anchor witnesses to specific heights and bound how far a Re-org can roll the tree back. Appending a checkpoint stamps the *current* Frontier at a new highest height; checkpoints for past heights must instead travel with the historical tree state they describe.

**WalletSettings** — Runtime configuration embedded in the wallet: sync config and minimum confirmations.

---

## LightClient

**LightClient** — The user-facing entry point. Owns the connection to the Indexer, manages the sync lifecycle, and exposes operations such as send, shield, rescan, and balance.

**Indexer** — Any gRPC server that serves compact blocks and transaction data to the LightClient. Abstracted behind `zl_netutils::GrpcIndexer`. The implementation this repo targets is **zingod** (Rust, part of the zaino project); public-server deployments such as `zec.rocks:443` speak the same lightwallet gRPC protocol. This repo's test suites run zingod exclusively (the Core stack — see the test-infrastructure glossary). _Avoid_: zainod, the daemon's obsolete name.

**ClientConfig** — Construction-time configuration for `LightClient`: indexer URI (optional), chain type, and wallet directory.

**Indexerless** — The state of a `LightClient` that has no configured Indexer. An Indexerless client can create and restore wallets, load wallet files, read balances and history from stored state, and propose and sign transactions, yielding Calculated Transactions for later Transmission; sync, Transmission, and mempool observation require an Indexer and return `LightClientError::Offline`. The state *may* be transitional — configuring an Indexer via `set_indexer_uri()` exits it — but a consumer may equally remain Indexerless for an entire session. The default configuration starts Indexerless. See [zingo-adrs zingolib/0001](https://github.com/zingolabs/zingo-adrs/blob/dev/zingolib/0001-offline-by-default.md). Indexerless describes the Indexer connection only: a client with a Migration Transmission Endpoint configured is Indexerless yet still emits network traffic when transmitting migration parts. *Avoid*: offline client, serverless ("Offline mode" names the CLI session concept below).

**Offline mode** — The zingolib-cli session mode, committed at argument-parse time by the `--offline` flag, in which the session never configures any network endpoint — neither an Indexer nor a Migration Transmission Endpoint. The contract is zero network traffic for the life of the session, and no in-session act can lift it: the session does not offer the `network` command or any other network-requiring command, and the only exit is relaunching without `--offline` (ratified 2026-08-05). Every capability of the Indexerless state is available at the prompt. Contrast a default session, which connects to an Indexer and may still pass through the Indexerless state before connecting, and an unconsented first-boot session, which runs without an Indexer but still offers `network on` as its in-session Connectivity Consent act. *Avoid*: serverless mode, standalone wallet (retired names for this concept).

**Last Known** — The minted prefix for any zingolib-cli report rendered from stored wallet state without probing the network (the Last Known height, the Last Known ranked servers). A Last Known report states its own vintage from stored data only — the mined time of the Last Known block where the wallet holds it — and never emits traffic to freshen itself. The phrase matches the sync engine's own vocabulary (`last_known_chain_height`). Ratified 2026-08-05.

**Connectivity Consent** — The user's explicit act of taking a session online, the outer tier of the wallet's two consent tiers (ratified 2026-07-28). On first boot every consumer — zingolib-cli, zingo-mobile, and zingo-pc — starts offline; going online happens only by this explicit act, and the user may store the choice as a standing consent so later sessions attach to the network automatically. Connectivity Consent is therefore persistable, in deliberate contrast to the inner tier — the per-session transport consent that Mixnet Mode's switched-off state records — which is never persisted. The stored choice is fail-closed: an absent or unrecognized record withholds the connection, so corruption can keep a session offline but never take one online. The absence of Connectivity Consent is the ground state, not a preference: an Unattached Mixnet Mode or an Indexerless client implies nothing about the user's intent to go online. zingolib owns the record and its predicate; consumers render the prompt and pass the acts in (in zingolib-cli: `--online`, `--remember-online`, `--forget-online`, an explicit `--server`, or the in-session `network on`, which grants for the session only; `network off` revokes for the session only, tearing down every connection without touching the stored record — see [zingo-adrs zingolib/0032](https://github.com/zingolabs/zingo-adrs/blob/dev/zingolib/0032-network-off-is-zero-emission-teardown.md)). zingo-mobile and zingo-pc adopt the stored choice in their convergence phases. The doctrine extends the offline-by-default decision to every consumer's first boot; see `zingo-adrs zingolib/0025` and [zingo-adrs zingolib/0001](https://github.com/zingolabs/zingo-adrs/blob/dev/zingolib/0001-offline-by-default.md).

**Migration Transmission Endpoint** — Retired 2026-10-13: named an optional endpoint, distinct from the Indexer, that received Ironwood migration parts so the synchronization server could not correlate them with sync (ZIP 318). Migration parts go to the Session Indexer like every Transmission, and that correlation is accepted (see **Session Indexer**); an Indexerless session refuses a part with `LightClientError::Offline`. Renamed from Migration Broadcast Endpoint 2026-08-07 (see **Broadcast**). _Avoid_: Migration Broadcast Endpoint, and the term itself for any live endpoint.

**WalletConfig** — Specifies how a `LightClient` should initialise its wallet. Five variants:
- `NewSeed` — generate a fresh wallet from a new random mnemonic.
- `MnemonicPhrase` — restore a wallet from an existing 24-word BIP-39 seed phrase.
- `Ufvk` — create a view-only wallet from a Unified Full Viewing Key (no spend capability).
- `Usk` — create a wallet from a Unified Spending Key.
- `Read` — load an existing wallet from the file at the configured wallet directory (see **Wallet File**).

---

## Sync

**pepper-sync** — A published crates.io library owned by ZingoLabs. Provides the sync engine for zingolib: non-linear scanning, spend-before-sync, pause/resume/stop, and fixed-memory batching. Developed inside this workspace (path dependency during development, versioned releases for consumers).

**Sync Span** — The interval a sync task spends inside `pepper_sync::sync`, timed by that task itself and bracketed in the log by the minted markers `SYNC_SPAN=open` and `SYNC_SPAN=close`, the closing one carrying the elapsed milliseconds. The Sync Span covers the scan and only the scan: a session's proxy spawn and role proof finish before it opens. It is a tracing span, never a range of block heights — a range of heights is a **Scan Range**. Ratified 2026-08-20.

**Scan Range** — A contiguous range of block heights assigned a priority (e.g. `ChainTip`, `Historic`, `Verify`, `Scanned`).

**Fully Scanned Height** — The highest block height at or below which the wallet has completed scanning all blocks.

**Nullifier Map** — A map of all nullifiers collected during scanning, used to detect shielded spends.

**Outpoint Map** — A map of all outpoints collected during scanning, used to detect transparent spends.

**SyncMode** — The current state of the sync engine: `NotRunning`, `Running`, `Paused`, or `Shutdown`.

**SyncPauseGuard** — A guard that holds the sync engine paused — actively paused or not running — for as long as the value lives. `LightClient::pause_sync_scoped` is the sole constructor: it pauses a running engine, and dropping the guard restores the prior sync mode. The Orchard→Ironwood drain demands the guard as a parameter, so planning under a running sync is unrepresentable for that path; the Two-phase Send holds one internally beside the stored Proposal, giving the shipped propose/send protocol the same guarantee without a signature change.

**SyncConfig** — Configuration for the sync engine: performance level and transparent address discovery settings.

**Performance Level** — Controls batch size and nullifier map scope: `Low`, `Medium`, `High`, or `Maximum`.

---

## Send Flow

**Proposal** — A pre-computed spend plan produced by `LightWallet::create_send_proposal`. Stores the selected inputs and outputs but does not yet build the transaction. Exposed intentionally so callers can inspect fees before committing.

**ZingoProposal** — A proposal paired with the account it spends from, stored in the wallet between proposal creation and transaction calculation while the user decides whether to accept the fee. Consumed (removed from the wallet) only when `send_stored_proposal` reaches its calculation step or `calculate_stored_proposal` signs offline; an Indexerless send attempt fails typed before consuming it, so it survives for retry once an Indexer is configured. The slot is process-lifetime state: wallet reads reset it (see the proposal-persistence non-goal in ADR 0006). See ADR 0006.

**ConfirmationStatus** — The lifecycle state of a transaction. Ordered for sorting (confirmed first): `Confirmed(height)` → `Mempool(target_height)` → `Transmitted(target_height)` → `Calculated(target_height)` → `Failed(height)`. For non-confirmed states the embedded height is the chain height at time of creation + 1 (the intended target block), not an actual confirmation height. `Failed` is a permanent terminal state — failed transactions remain in the wallet as a record. Consumers filter them out at the display layer using `ConfirmationStatus`.

**Calculated Transaction** — A fully built and signed but not yet transmitted transaction. Status: `Calculated`. One calculated while Indexerless has its expiry retargeted to the last height of the current consensus epoch: it remains transmittable until the next scheduled network upgrade, the outer limit for any pre-signed Zcash transaction. See [zingo-adrs zingolib/0008](https://github.com/zingolabs/zingo-adrs/blob/dev/zingolib/0008-offline-expiry-by-retarget.md).

**Transmission** — One targeted request of exactly one Destination for a service, agnostic about the service requested: a Calculated Transaction's submission, an Indexer query such as `GetLightdInfo`, or a service from another provider. The shape — one chosen endpoint, one request, one answer — makes an act a Transmission; the payload never does. A transaction-submitting Transmission additionally verifies that the server-reported txid matches the locally calculated txid; an Ironwood migration part travels the same path to the Session Indexer with no txid echo check (the distinct **Migration Transmission Endpoint** retired 2026-10-13). The verb is *transmit*, the noun *Transmission* — a grammatically complete pair, where "broadcast" served both roles in one ambiguous form. A Sync Session is not a Transmission: sync is a ratified stream with its own tunnel and vocabulary. Ratified 2026-08-07, deliberately breaking with ZIP 318's word "broadcast" for part submission; generalized beyond transaction submission 2026-08-08; see **Broadcast**.

**Broadcast** — Reserved for genuinely many-recipient delivery, per the networking convention the word's "broad" announces. No submission path in this wallet broadcasts: every path discloses to the Session Indexer alone, and a failure is reported rather than escalated to any other party (the bounded failure escalation retired 2026-10-13 with the Destination draw). Ratified 2026-08-07; the code and docs sweep retiring the old uses landed the same day. _Avoid_: broadcast for any targeted submission (the ZIP 318 sense is inherited spec language, departed from deliberately).

**Two-phase Send** — The standard send path: `propose_send` (or `propose_shield`) followed by `send_stored_proposal`. Allows the caller to inspect the Proposal (e.g. fees) before committing. Proposing pauses the sync engine and the client holds that pause (a **SyncPauseGuard**) while the Proposal is stored, so the state proposed against cannot shift before the send builds it. The pause ends with the Proposal: `send_stored_proposal(resume_sync: true)` and `clear_proposal` (the decline path) restore the engine's prior mode, `resume_sync: false` leaves it paused for the caller, and a proposing call that fails restores the engine on its way out. An indexer switch drops the Proposal (built against the old Indexer's chain) and restarts sync running. `quick_send` / `quick_shield` are single-shot convenience wrappers that hold the pause for the span of one call. The pause's stop-and-resume is externally observable and today carries send timing; the de-correlation requirement is tracked as issue #2615.

**Narration** — Human-facing progress reporting emitted while a long-running operation is in flight: the transmit path's latest progress line, a migration batch's build/send counts, server probing. Narration is presentation, never data: it carries no parse contract, its wording may change in any release, and in zingolib-cli it travels only on stderr, because stdout carries exactly the command's result (see `docs/adr/zingolib/0031`). The library publishes narration pull-style through progress handles; each frontend decides its own cadence and rendering. *Avoid*: parsing narration lines (typed frontends poll the progress handles; machine consumers read the stdout result).

**Transmit Heartbeat** — zingolib-cli's liveness tick during a Transmission, migration-part transmission, drain, or split: while the operation blocks the session, the heartbeat prints the latest Narration line with elapsed time at a fixed cadence, proving the process is alive so a user does not kill a slow mixnet send mid-transmission. An operation that finishes before the first tick stays silent, and a tick with no progress line yet available still fires with a generic line: the contract is liveness first, Narration when it exists.

---

## Balance

**AccountBalance** — A per-account snapshot of spendable funds, broken down by pool (Orchard, Ironwood, Sapling, Transparent) and confirmation state (confirmed, unconfirmed, total). `None` for a pool means the account has no view key for that pool. Dust outputs are excluded from all figures. Coinbase transparent outputs require 100 confirmations before appearing as spendable (ZIP-213 `COINBASE_MATURITY`).

**Zatoshis** — The atomic unit of ZEC. 1 ZEC = 100,000,000 zatoshis.

**Spendable** — Said of a shielded note that the wallet can spend at a given anchor and has proven unspent: the note is confirmed at or below the anchor, belongs to the account, holds a nullifier and a commitment tree position, can be witnessed, has no recorded spend, and every block that could hold its spend has been scanned. The absence of a recorded spend is then proof.

**Potentially Spendable** — Said of a shielded note that is Spendable, or that meets every condition of Spendable except the last: some block that could hold its spend is not yet scanned. The wallet has no record of a spend and cannot yet rule one out. Every Spendable note is Potentially Spendable.

**Dust** — Outputs whose value is strictly below the ZIP-317 marginal fee. Excluded from balances and not eligible as inputs. Distinct from Stranded value: the migration Sweep Minimum sits above the Dust threshold, so a note can be spendable in the ordinary send path yet still be Stranded by migration.

---

## Transparent Protocol Extensions

**TEX Transaction** — A Transparent-Exposed Transaction (ZIP-230). A two-step flow that moves shielded funds to a publicly visible transparent address by routing through an ephemeral Refund Address first.

**Refund Address** — An ephemeral transparent address (`TransparentScope::SingleUse`) generated by the wallet for the first step of a TEX transaction. Not intended for direct use by senders; used internally to bridge the shielded-to-transparent path.

---

## Summary / Display

**Perspective** — The library's single editorial reading of wallet history: the layer that derives presentation-facing statements (ValueTransfers, rollup totals) from the canonical record. The singular is load-bearing — one house perspective, many renderers: consumers render its statements and never re-derive them, and its outputs never feed wallet logic. Distinct from the canonical record it reads (TransactionSummary and the wallet's own state). *Avoid*: viewmodel (invites an MVVM misreading), opinions.

**TransactionSummary** — A snapshot of a single wallet transaction for display purposes. Not used for internal wallet logic.

**ValueTransfer** — A single directional movement of funds within a transaction: received, sent, shielded, or self-sent.

**TransactionSummaries / ValueTransfers** — Ordered collections of their respective types.

---

## Donation

**Zennies for Zingo** — An opt-in donation feature. The library exposes hardcoded addresses (`ZENNIES_FOR_ZINGO_DONATION_ADDRESS`, per chain type) and a suggested amount (1,000,000 zatoshis = 0.01 ZEC). Callers include this address as a recipient when constructing a send request to donate. Nothing is added automatically.

**Developer Donation Address** — A separate hardcoded address for developer donations, also opt-in.

---

## Privacy

**Tor** — A former opt-in privacy layer (`zcash_client_backend`'s `tor::Client`), only ever wired to price fetching, never to sync or Transmission. Removed in June 2026 over dependency conflicts. Not the project's privacy direction; IP obfuscation is taken up on the Nym mixnet instead. See [zingo-adrs zingolib/0011](https://github.com/zingolabs/zingo-adrs/blob/dev/zingolib/0011-nym-mixnet-transmission.md).

**Nym mixnet** — The mix network chosen as the privacy transport for IP obfuscation: it hides the client's IP from the services it contacts by routing traffic through a multi-layer network, so a service sees only a mixnet exit, never the client. Carries the send (Transmission) and price-fetch surfaces. Distinct from **NymVPN**, Nym's lower-latency VPN product, which is an acceptable but user-provided (system-level, not embedded) transport for the sync surface. See [zingo-adrs zingolib/0011](https://github.com/zingolabs/zingo-adrs/blob/dev/zingolib/0011-nym-mixnet-transmission.md).

**Lockfile Split** — Retired 2026-10-21: named the build invariant that the Nym mixnet stack and the wallet's Zcash cryptography stack never shared one `Cargo.lock`, because their `crypto-common` requirements could not be reconciled in one resolution, so `zingo-netutils` stood outside the workspace as its own resolution unit. The zcash 0.31 cohort lifted the pin and PR #3037 made netutils a member, so one lockfile holds both stacks; members still build with the mixnet feature off, and only the proxy turns it on. The Nym client has run inside the wallet process since 2026-12-16. _Avoid_: the term for any live constraint on the lockfile. See [zingo-adrs zingolib/0011](https://github.com/zingolabs/zingo-adrs/blob/dev/zingolib/0011-nym-mixnet-transmission.md).

**Network access** — One online session's way out of the device (`zl_netutils::NetworkAccess`), from go-online to go-offline. It owns the path watch and the Nym client, and opens channels to any server. Sync reads the Session Indexer over a nakednet channel. _Avoid_: Uplink (retired 2026-12-17), transport, slot.

**Route** — The wire one Transmission or price fetch takes (`Session::route`): Mixnet through the Nym client while the running Network access has it on, Nakednet otherwise. A pending mixnet setting never reroutes. With the mixnet on, nothing falls back to nakednet, and with it off the price fetch refuses.

**Nym client** — The in-process, self-supervising client of the Nym mixnet that a Network access owns while the mixnet is on. A failed start or a lost client is restarted with backoff until go-offline, and each stream takes a fresh Exit Node. _Avoid_: proxy, tunnel, conduit.

**Network status** — An online session's network facts, never merged: the device path as the OS reports it (unknown, down, up), each observed server's status, and the Nym client state (starting, ready, reconnecting, stopped; absent with the mixnet off). An offline session has none. _Avoid_: Mixnet Mode, indicator.

**Exit Node** — The mixnet egress of one stream: a Nym node running a network requester. Streams walk the Exit Nodes in shuffled order, and one that refuses or stays silent is skipped. _Avoid_: exit provider, gateway (nym-internal vocabulary).

**Retired mixnet vocabulary** — Retired by 2026-12-16, the last of them with the SOCKS5 Nym proxy and `zingolib::mixnet`: Mixnet Mode, Mixnet Session, Host Refusal, Exit-Proven, Sentinel, Survey Wave, Survey Lane, Shared Exit Node, Exit Pool, Exit Node Reservation, Exit Recycling, Exit Role, Third-Party exit, Session Indexer exit, MixnetConduit, Clutch, Acquisition Race, spare exit, IndexerSweep exit, PriceFetch exit, IndexerClient exit. _Avoid_: each term for any live mechanism.

**Session Indexer** — The one indexer a session holds, which serves every operation on every transport: sync, every Transmission, migration parts, and the boot health round trip. The consumer sets it, replaces it, or clears it, and that is the only indexer choice a session offers; one party therefore observes all of a session's indexer traffic, which is accepted. Ruled 2026-10-13, pending review. _Avoid_: sync indexer (names one job of several), Destination Indexer, bare Indexer (the netutils trait).

**Default Indexer** — The built-in endpoint for a chain, which becomes the Session Indexer when a consumer goes online without naming one. Mainnet's is `https://zec.global:443`, operated by zingolabs. Testnet's is `https://testnet.zec.rocks:443`, a foreign operator allowed until a zingolabs testnet host exists (ruled 2026-11-06). Regtest has none, so a regtest consumer names a URI or gets a typed refusal. On mainnet the library attaches to no other operator's endpoint unless the consumer names it. Ruled 2026-10-13, pending review. _Avoid_: default server, census, registry, curated list.

**Destination Selection** — Retired 2026-10-13: named the random draw that chose a Transmission's Destination under the sync-operator exclusion. The Session Indexer receives every Transmission, so no draw remains. _Avoid_: the term for any live mechanism.

**Destination** — The served party a Transmission is submitted to: an Indexer that receives a transaction and relays or suppresses it, a Price Source that answers a quote — whoever answers the one targeted request and thereby learns it was made. Replaces "witness" in the send-privacy vocabulary (ratified 2026-08-07), because a witness is by definition not a party, while the Destination is a principal — served, acting, and held to account by the delivery check. The role was first minted from banking's correspondent — the institution that acts on another's behalf at a remove — and renamed to the plain Destination 2026-08-25 (ADR 0036 amendment). Of the anonymity literature's rejected candidates, "counterparty" collides with a payment's payee, and "observer" names a watching adversary rather than a served party. Bare "witness" remains the Merkle authentication path inside sync code, and only there. _Avoid_: witness (for this role), Correspondent, broadcast witness, observer.

**Destination Rotation** — Retired 2026-10-13: named the hedged race that widened a Transmission across distinct Destinations on evidence of a stall. The Session Indexer receives every Transmission, so no draw remains. _Avoid_: the term for any live mechanism.

**Health** — Retired 2026-10-13: named the wallet's per-indexer judgment of whether an endpoint would answer, derived from the recorded contact attempts and their age, which governed the Destination draw as a binary eligibility filter under a floor. The Session Indexer receives every Transmission, so no draw remains to filter and no judgment is kept. The session's indexer history still records every attempt with its fault domain, in memory only, so the record of which indexers this wallet contacted never survives the process (ruled 2026-08-17, retiring both the at-rest export and the term _Indexer Diary_ that named it). Exit Nodes are still judged by the NodeHealthIndex's Observations. Ratified 2026-08-08; the charge rule, the filter-under-floor, and the memory-first posture ruled 2026-08-09. _Avoid_: the term for any live indexer judgment; liveness for the retired judgment (kept only for process-liveness senses such as the Transmit Heartbeat); warmth in any sense.

**Correspondable** — Something that can be corresponded with over the mixnet: the party a Transmission addresses, never the path that carries it. The Indexer and the Price Source are the Correspondable kinds; a mixnet node — mix, gateway, or Exit Node — is infrastructure and is never Correspondable. Every Correspondable is addressed by an https URI and carries an accountable operator where one is known. Ratified 2026-08-08; the name deliberately survives the 2026-08-25 Correspondent→Destination sweep (ruled 2026-08-25).

**Indexer Operator** — The party in administrative control of an indexer endpoint, derived as the endpoint host's registrable domain: one domain is one administrative authority, so endpoints sharing a domain share an operator. The derivation is sound in that direction only — distinct domains are merely the absence of evidence of common control, never proof of it — and policies that need operator disjointness lean on that weaker direction; where a pairing is privacy-critical, distinctness deserves recorded attestation, and infrastructure correlations (a shared custom build, a shared certificate chain) count against it. Ratified 2026-08-04. See [zingo-adrs zingolib/0029](https://github.com/zingolabs/zingo-adrs/blob/dev/zingolib/0029-a-maintained-mixnet-indexer-pool-replaces-server-selection.md).

**Server-Selection Sweep** — Retired 2026-10-13: named the per-Sync-Session mixnet survey of the census that qualified candidates by median height and drew the sync indexer by operator. The Session Indexer receives every Transmission, so no draw remains. _Avoid_: the term for any live mechanism.

**Sync Session** — One sync run, from start to quiescence, against the Session Indexer. The sync traffic rides the session route, never a transport a Transmission holds. Ratified 2026-07-28; the per-session sweep and draw that once opened it were retired 2026-10-13 (see Session Indexer).

**Sync Indexer Selection** — Retired 2026-10-13: named the per-session draw of the sync indexer from a curated list, disjoint from every Destination. The Session Indexer receives every Transmission, so no draw remains. _Avoid_: the term for any live mechanism.

**Destination Indexer** — Retired 2026-10-13: named an Indexer used only as a Transmission target, drawn from a list that excluded the sync operator. The Session Indexer receives every Transmission, so no draw remains. _Avoid_: the term for any live mechanism.

---

## Persistence

**Wallet File** — The serialized wallet state, stored as `zingo-wallet.dat` inside the wallet directory. zingolib owns all file I/O: consumers provide a directory path and zingolib opens and writes the file itself.

**Save Flow** — Wallet state changes set an internal dirty flag. The `LightClient` save task wakes periodically, detects the dirty flag, serialises the wallet, and atomically writes to disk (temp file → rename, power-safe). Consumers that need an immediate one-shot flush call `LightClient::flush()`.

**Dirty Flag** — An internal boolean on `LightWallet` that records whether unsaved changes exist. Set automatically by all mutating operations; cleared after a successful write. Exposed to external code via `LightWallet::mark_dirty()`.

**Wallet Version** — The number leading a Wallet File that identifies its layout. A Wallet Version, once used by any revision that reached users, is burned: it is never reassigned to a different layout. That rule states the going-forward contract; history violated it repeatedly (23 and 24 were each minted twice, 40 was minted once per branch, 42 names five layouts on dev's line alone, and 43 shipped for a day with today's 42 grammar before being renumbered back), which is why a format's identity is its Defining Commit, never its Wallet Version.

**Format Recognition** — The judgment at the front of wallet ingestion that determines which Shipped Format, if any, a candidate Wallet File's bytes conform to, before any field of the file is interpreted. Recognition is a pure, total function of the complete byte string: it structurally parses the whole file under every candidate layout, and no prefix or single discriminator byte is ever sufficient evidence (version 42's discriminating evidence sits at end of file). Recognition establishes conformance, never authorship: it can prove that bytes conform to a Shipped Format or to none, not that this repository's code wrote them. Recognition is likewise identification, never a promise of readability: a recognized verdict names the Shipped Format the bytes conform to, whether or not the running build retains a reader for that format (user ruling, 2026-07-29). Recognition precedes every load unconditionally — it is never a fallback consulted after a failed read, because a misparse can succeed wrongly and silently, and only a verdict rendered first can choose the right reader (user ruling, 2026-07-29).

**Recognition Verdict** — The complete outcome of Format Recognition, exactly one of: recognized (the bytes conform to exactly one Shipped Format), ambiguous (they conform to more than one, and the load refuses rather than guesses, leaving Recovery Salvage available), or non-conforming (they conform to no Shipped Format, with the evidence of each candidate's failure).

**Format Census** — The enumeration of every discriminable writer grammar in the linear (first-parent) histories of dev and stable, derived by iterating every commit from genesis to tip of dev that changes the bytes the wallet writer produces — including the inherited lineage at the start of that history and grammar changes that shipped without a Wallet Version bump — then walking stable's line the same way and inserting any writer state the dev walk did not cover. Each discriminable grammar is one arm of Format Recognition's complete enum; commits whose outputs cannot be told apart by their bytes share an arm. A writer state that existed only on branches other than dev or stable is not a mint. Discriminability is judged on byte structure, never on meaning: a commit that changes a field's semantics without changing the written structure shares its arm.

**Defining Commit** — The dev commit at which a format's grammar became what the wallet writer produced. The Defining Commit's hash is the format's identity; the Wallet Version number is only a field its grammar contains, and (as versions 40 and 42 show) does not identify a format.

**Discriminator** — The per-format judgment that uniquely identifies its format's byte strings, entitled to parse the entire file (see Format Recognition). Every Discriminator is pinned by tests proving it tells its format apart from the preceding and the following format in dev's linear history.

**Shipped Format** — A Wallet File layout that has landed in dev. Landing in dev is the shipping event — there is no later release gate protecting dev builders — and every Shipped Format at or above the readability floor (`cc78c2358`, October 2022, the oldest grammar today's reader ever opened) remains readable, and the wallet writable, forever after. A Shipped Format below the floor is promised Format Recognition and Recovery Salvage, never a resurrected reader. See ADR 0015 as amended.

**Recovery Salvage** — The last-resort read that recovers the seed phrase, birthday, and account count from the stable prefix of a Wallet File whose full parse fails. A backstop beneath the Shipped Format guarantee, not a substitute for it: restoring from seed forfeits local transaction metadata and forces a rescan.

---

## Consumers

**zingolib** is a Rust library. Its primary integration surface is the `LightClient` API, consumed directly by other Rust crates and programs. One known consumer is **zingo-mobile**, which wraps `zingolib` via the Binding Layer. `zingolib-cli` is a power-user/developer CLI built on the same library.

**Reference Consumer** — A consumer whose charter is to prove zingolib's consumer surface sufficient, not to serve users: it holds no funds and makes no product promises, and its own code is confined to a typed one-to-one projection of the surface, a provisioning adapter, and a renderer — no wallet logic, no policy, no minted strings. It builds against the workspace at HEAD so that a surface change which breaks the consumer contract fails in the merging pull request's CI rather than weeks later in another repo, and it is for that reason the one consumer exempt from ADR 0024's rev-pinning rule, which disciplines external consumers. The first Reference Consumer is the planned `zingo-tauri` desktop app. Ratified 2026-08-03. See `zingo-adrs zingolib/0028`.

**Binding Layer** — The foreign-language projection of zingolib's consumer surface: the UniFFI wallet crate, the Swift and Kotlin Binding Sets generated from it, thin idiomatic wrappers over those Binding Sets, and the platform packaging that ships them. It knows no UI framework, so any mobile consumer, zingo-mobile today or a future Edge integration, can link it unchanged. Ruled 2026-09-23, pending review. *Avoid*: FFI (ambiguous between one Rust crate and the whole layer), the mobile Rust. See `zingo-adrs zingolib/0054`.

**RN Bridge** — A React Native app's native modules and app shell, which marshal calls between JavaScript and the Binding Layer. It owns nothing of the mixnet (the Nym client runs inside the wallet library). Each React Native consumer keeps its own RN Bridge in its own repository. Ruled 2026-09-23, pending review. *Avoid*: native modules (names the mechanism, not the role), FFI. See `zingo-adrs zingolib/0054`.

**Prebuilt Bundle** — The compiled and packaged Binding Layer for one platform, which zingolib builds and publishes and a consumer fetches without rebuilding it. The Android Prebuilt Bundle is a Maven repository directory holding one AAR, which carries the four ABIs' native libraries and the compiled Kotlin Binding Sets, and the POM that declares the AAR's dependencies, so a consumer adds the directory as a repository and declares the AAR by its coordinate; the iOS Prebuilt Bundle is the `ZingoBindings` Swift package holding one XCFramework, `Zingolib.xcframework`, whose one archive carries both crates, and the Swift Binding Sets. Ruled 2026-09-23 as a loose `.so` set or XCFramework; restated 2026-10-12 to the packaged form that #2833 publishes; restated 2026-10-15 to the Maven layout, so the POM carries the JNA dependency; restated 2026-10-22 to one XCFramework, so the app links one Rust std. *Avoid*: bundle alone, and never "bundle" for grouping changes into one pull request. See `zingo-adrs zingolib/0054` and `zingolib/0057`.

**Binding Set** — The generated source code that projects one Binding Layer crate into one language: the Kotlin or the Swift output of UniFFI for the wallet crate. A Prebuilt Bundle carries the Binding Set for its platform. Ruled 2026-10-12. *Avoid*: the bindings (ambiguous between one Binding Set and the whole Binding Layer).

**Binding Layer Endpoint** — One function or method that the Binding Layer exports to foreign code, such as `get_version`. A consumer's RN Bridge adds one native method per Binding Layer Endpoint it uses. Ruled 2026-10-12. *Avoid*: binding alone, FFI call.

**Bundle Pin** — A consumer's fixed choice of zingolib's Prebuilt Bundles: one zingolib commit, and the digest of that commit's bundle for each platform the consumer uses, kept in one lock file in the consumer's repository. The commit's tag in the registry never moves, and the pin holds the commit to its recorded digests. Ruled 2026-10-12. *Avoid*: the submodule pin (the pin zingo-mobile held before #2930), the lock alone.

**Published Commit** — The zingolib commit a Prebuilt Bundle was built from, and the one identity of a published build: every other reference to the build derives from it or is recorded against it, and no record, pin, check or message names a build by anything else. Ruled 2026-10-20. *Avoid*: the version, the build, the tag (the registry's spelling of the commit), the descriptor.

**Descriptor** — The display spelling of a build that `get_version` returns and a consumer shows beside its own: the zingolib crate version and the same sixteen-character prefix of the Published Commit that the Coordinate's version carries, on a release as on any other commit. A derived string for humans, never a reference, spelled by the one abbreviation rule the Coordinate uses. Ruled 2026-10-20. *Avoid*: the version string, git describe.

**Coordinate** — The Maven `group:artifact:version` of the Android Prebuilt Bundle, whose version is the zingolib crate version and a prefix of the Published Commit. A derived literal that Gradle must see before any fetch, which the Bundle Pin therefore holds, never a reference. Ruled 2026-10-20. *Avoid*: the Maven version alone, the dependency string. See `zingo-adrs zingolib/0057`.

**Publication Record** — zingolib's own record of the Prebuilt Bundles it has published, one entry per Published Commit with the digest of each platform's bundle and the crates the build audited, kept in the repository and reconciled against the registry by a required check. A consumer never reads it; the registry is the one source a consumer reads. Ruled 2026-10-20. *Avoid*: the manifest (which names the registry's OCI image manifest, where a bundle's digest and annotations live), the ledger, `published.toml` in prose.

---

## Decision Records

**zingo-adrs** — The `zingolabs/zingo-adrs` repository: the one append-only home of architecture decision records for every zingolabs code repository. A code repository checks in a submodule pointer to it and none of its content. *Avoid*: "the ledger", "the ADR repo".

**Org-scoped record** — A record that binds every zingolabs code repository. It lives at the top level of zingo-adrs. *Avoid*: global ADR, shared ADR.

**Repo-scoped record** — A record that binds exactly one code repository. It lives in that repository's subdirectory of zingo-adrs (`zingolib/` for zingolib). *Avoid*: local ADR, project ADR.

**Record citation** — A reference to a zingo-adrs record, in the form its medium requires. The [zingo-adrs README](https://github.com/zingolabs/zingo-adrs#citing-a-record) defines each form. *Avoid*: bare numbers across scopes, checkout paths.

**Record status** — The first line under a record's `## Status` heading, one of `proposed`, `accepted`, or `superseded by` a record citation. Prose after that line may narrow a partial supersession; the line itself is the whole record's standing. *Avoid*: draft, deprecated, retired, "no longer applies".

---

## Testing

**Testnet cells** — Chain-bound tests in `crates/zingolib/tests/testnet.rs`, behind the non-default `testnet` feature of `zingolib`, that drive the wallet in-process through `LightClient` against the zingolabs zingod testnet node. They lived in the `libtonode-tests` crate until November 2026, when that crate folded into `zingolib`. The regtest suite of that crate, and the `zcash_local_net` network combos it ran against, left with the regtest removal of October 2026; every guarantee that suite pinned now lives in a mock-chain twin, a testnet cell, or zaino's own suite, per `docs/testing/regtest-removal-ledger.md`. The vocabulary (testnet cell, twin, guarantee, mock chain) is defined in `docs/testing/CONTEXT.md`.

**darkside-tests** — Deterministic reorg and edge-case tests that inject arbitrary blocks without mining. Their authoritative home is the mock-indexer darkside module inside zingolib, which runs offline; the standalone `darkside-tests` crate (driving the legacy indexer's "darkside" mode) is retired by the package-simplification work, its nine tests having been long ignored.

---

## Utility Crates

**zl-common** — A published crates.io library split out of zingolib and pepper-sync. Holds `ChainType`, the Unified Key Store, the `ReadableWriteable` serialization trait and the wallet data the sync engine writes (`WalletBlock`, `TransactionRecord`, the notes and transparent outputs, `NullifierMap`, `ShardTrees`, `ScanTarget`, the key identifiers) with its codecs, which both the wallet and the Wallet File reader use. It also holds `ConfirmationStatus`, the confirmation state of a transaction, in `status`, the encoding of the wallet's addresses in a memo field in `memo`, and the stored price data `Price` and `PriceList` in `price`. The `sync` module holds the progress record of the sync engine (`SyncState` with its scan-range logic, `InitialSyncState`, `ScanRange`, `ScanPriority`) and the `config` module holds `SyncConfig`, each with its codec.

**zl-file-format** — A published crates.io library split out of zingolib. Holds the Wallet File as one data type with the readers of every Wallet Version and the writer of the current one.

**price module** — The ZEC price fetch: the price sources, their parsers and one source's fetch over the session's Uplink. It is the `price` module of zingolib. The `Price` and `PriceList` it fetches into live in zl-common.

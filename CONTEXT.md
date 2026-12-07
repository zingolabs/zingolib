# zingolib

A Rust Zcash light-wallet library. The vocabulary below covers the
migration domain (ZIP 318, Orchard → Ironwood), which follows the ZIP's
language with gaps filled from the Shielded Labs migration-security
recommendations, and the session's network posture.

## Language

### Network vocabulary

**Nym / mixnet (the seam rule)** (ratified 2026-08-11):
The local SOCKS5 seam divides the vocabulary. Below the seam, "Nym"
names the vendor stack: nym-sdk, the Nym directory and gateways, the
`nym-proxy` binary, the `nym` cargo feature that compiles that stack
in, and the `network` CLI command where a user names the network they
trust. Above the seam, "mixnet" names the wallet's transport domain:
`zingolib::mixnet`, Mixnet Mode, the slot, the route, the status
channel, the probes, and the consent semantics.
_Avoid_: "nym" for the wallet-side domain; "mixnet" for the vendor stack

**Transmit policy** (ratified 2026-09-11):
The client's per-session choice of where a transaction travels,
`Mixnet` or `Nakednet`, held beside the transport slot and never in it.
Read by the send route alone: the price fetch and the probe are
mixnet-only and never consult it.
_Avoid_: "switched off" for the nakednet choice; that names a transport
state, which both routes read as a missing transport

**Mobile platform** (ratified 2026-08-11):
The embedding application layer on a subprocess-forbidding OS — the
mobile app hosting the proxy shim — which implements `ProxyHost` below
the seam and hands the wallet a ready SOCKS5 endpoint.
_Avoid_: bare "platform" for this sense; the bare word stays only for
the generic OS sense and for the desktop-or-mobile provisioning axis
(ADR 0041's platform-typed session)

**Exit-Proven** (ratified 2026-08-13):
The one validation an Exit Node carries: a completed round trip
through it — it carried a task, or it answered the Sentinel
(`proves_the_exit`) when a failed task called for an arbiter. The only
rung; readiness proves nothing about the exit.
_Avoid_: "Exit-Bound" as a validation rung (deleted); "healthy" for
this fact

**EpochProven** (retired 2026-12-02):
Named the Exit-Proven fact as a stored verdict, trusted for one Nym
epoch, that ordered later draws and let a later client inherit it. The
session now remembers convictions only, so a completed round trip is
a present fact about one client and is stored nowhere.
_Avoid_: the term for any live verdict; bare "Proven"

**PreviouslyProvenThisEpoch** (retired 2026-12-02):
Named the Mixnet Mode of a Standing Client born trusting an earlier
client's proof. No proof is inherited, so no client is ever up on a
proof it did not earn.
_Avoid_: the term for any live mode

**ProofAcquisition** (ratified 2026-08-14; amended 2026-12-02):
One adjudication of the Standing Client's exit: an arbiter Sentinel
exchange dialed into its tunnel, and on silence a conviction followed
by a fresh birth. Fired by suspicion alone: an exit-implicating
failure. No deadline fires it, because no proof lapses.

**Proven Client** (ratified 2026-08-13; amended 2026-12-02):
A client whose exit is Exit-Proven by its own completed round trip:
its first task, or an arbiter Sentinel's answer. Proof is never
inherited from an earlier client.
_Avoid_: "ShownHealthy", "ProvenHealthy"

**Standing Client** (ratified 2026-08-14):
The session's one long-lived Proven Client — the transport every
operation but the price fetch multiplexes over, born at go-online and
holding its bound exit's lease for its life.
_Avoid_: "session tunnel", "slot tunnel" for the client itself; "the
tunnel" names only its local SOCKS5 face

**Observation** (ratified 2026-08-13; amended 2026-12-02):
One exit's conviction with its timestamp: the arbiter Sentinel met
silence through it. A conviction lapses after one Nym epoch, so a
convicted node stands trial again once the topology that convicted it
has rotated away. The role an exit last carried is a separate record
(see Exit Role in the wallet-library glossary).

**NodeHealthIndex** (ratified 2026-08-13; amended 2026-12-02):
The session's memory of convictions, one per Exit Node, consulted
only to exclude: the draw is uniform over unconvicted exits and
reaches a convicted exit only at exhaustion.

**Indexer classification** (retired 2026-10-13):
Named the role, trust, and location every indexer carried so a draw could pick Destinations. A session now holds one Session Indexer, so nothing is classified.
_Avoid_: role, trust, or location for an indexer.

**Destination Server set** (retired 2026-10-13):
Named the per-session set of indexers a Transmission could be drawn to. Every Transmission now goes to the Session Indexer.
_Avoid_: "Destination pool", "curated Destination list".

**IndexerConnection** (ratified 2026-10-09):
The uniffi record that the Binding Layer's four init functions take in
place of loose arguments: a typed three-way indexer choice (Offline, the
chain's Default Indexer, or a named URI; ruled 2026-10-13, replacing the
`server_uri` string whose empty value meant Offline), the `chain_hint`,
and the `sync` settings (`SyncSettings`: performance level and minimum
confirmations). The name carries the domain so the record never collides
with a consumer's own `Connection` type in Swift or Kotlin.
_Avoid_: bare "Connection" for the record; "WalletConnection"; an empty
string or any other magic string for the indexer choice.

### Command classes

**Readiness budget**:
The bounded time a transmitting command waits for a bootstrapping mixnet
to become ready before the typed refusal stands.

### Migration paths

**Immediate migration**:
The non-private ZIP 318 option ("migrate immediately"): every spendable
Orchard note swept into one Ironwood output per transaction, real amounts
visible on-chain, transmitted at once.
_Avoid_: drain

**Scheduled migration**:
The private ZIP 318 flow: note splitting into denominations, then parts
transmitted across buckets.

**Note splitting**:
Phase 1 of the scheduled flow: Orchard self-sends that resize notes to
exactly denomination + part fee.
_Avoid_: note preparation (upstream's synonym; splitting is our term)

**Consolidation**:
Merging fragmented notes into fewer notes without crossing pools. Within
note splitting, the round that merges fragments before sizing.
_Avoid_: reduction

### Amounts

**Denomination**:
A canonical migration amount, {1, 2, 5} × 10^k ZEC. What the Shielded Labs
document calls amount "buckets". Never use bucket for amounts here.

**Part**:
One scheduled pool-crossing transaction carrying exactly one denomination.

**Residual**:
Value the migration abandons: notes at or below the sweep minimum, plus
balance below the smallest denomination (`MAX_RESIDUAL_VALUE`).
_Avoid_: stranded, dust floor

**Sweep minimum**:
The selection floor: a note worth at most this is never selected, an output
worth at most this is never created.

### Scheduling

**Bucket**:
A time window of M consecutive blocks (ZIP 318 sense). Never an amount.

**Boundary**:
The block height that opens a bucket, also the anchor height of the
bucket's parts. The multiples of M below the NU7 activation and of 3·M from
it, so a bucket keeps its length in time (ZIP 318 scales its block counts
by ZIP 218's spacing ratio).

**Window timeline**:
The chain's windows around the tip, each carrying the schedule's
confirmation progress there. Exists with or without a migration; the
current window is always present.

**Expiry bucket**:
The 30-day `EXPIRY_MODULUS` period a transfer's canonical expiry is
computed from; distinct from (and an exact multiple of) anchor buckets.

## Zingolib
[![license](https://img.shields.io/github/license/zingolabs/zingolib)](LICENSE) [![coverage](https://img.shields.io/endpoint?url=https://zingolabs.org/zingolib/coverage/badge.json)](https://zingolabs.org/zingolib/coverage/)
zingolib is an API that provides high-level abstractions for Zcash light
wallet developers.

It includes Prebuilt Bundles suitable for consumption in both Swift and Kotlin
environments. The bindings are matched, so a React Native developer finds the
same API on both platforms.

zingo-cli is a full-featured command-line application, suitable for development
and for other terminal-driven projects.

### Known consumers
* [zingo-mobile](https://github.com/zingolabs/zingo-mobile)
* [Edge](https://github.com/EdgeApp/edge-react-gui)
* [zingo-pc](https://github.com/zingolabs/zingo-pc)
* [zingo-tui](https://github.com/zingolabs/zingolib-tui)
* [zingo-cli](bin/cli/README.md)
* [Zingo Delegator (mobile)](https://github.com/zingolabs/crosslink-mobile-client)
* [zingo-desktop-delegator](https://github.com/zingolabs/zingo-desktop-delegator)

## Networking reliability

zingolib redials, restarts the Nym client, and backs off by itself. A consumer
does four things:

1. **Android only:** register `ConnectivityManager.registerDefaultNetworkCallback`
   and call `os_reported_change()` from `onAvailable`, `onLost`,
   `onCapabilitiesChanged` and `onLinkPropertiesChanged`. Android forbids the
   route monitor zingolib uses everywhere else. Without these calls, a network
   move goes unnoticed.
2. **Show** `network_status()`: `indexer.label` with `indexer.severity` for the
   indexer link, `nym` for the mixnet (`None` with the mixnet off). Read it again
   after each `os_reported_change()` and on a timer.
3. **Switch indexers** with `change_server(choice)` alone. A running or paused
   sync restarts, running, on the new indexer, and a stored proposal is dropped
   (propose again). Do not call `stop_sync` before it or `run_sync` after it.
4. **Give Nym a cache:** set `IndexerConnection.nym_cache_dir` to a persistent
   app directory, so later starts skip the directory download.

Do not retry, time out or restart network work yourself. A lost Nym client
shows as `Reconnecting` and comes back on its own; with no network it waits
for one.

**Design floor:** slow cellular. That is 500 kbit/s each way, 1% loss and
10 s handover gaps, at a round trip of a few hundred milliseconds. On a link at
least that good, Nym reaches `Ready`, and every sync and send made while it is
`Ready` completes, slowly if the link is slow: zingolib asks again when a
connection fails. Below that floor (a 2 s round trip at the edge of coverage,
for one) it is mostly `Stalled` or `Reconnecting`.

**Rate hiding:** Nym sends at a constant rate, so even a global observer cannot
tell when the wallet is active. On a slow link Nym slows that rate by itself
(not on Windows, where a slow link backs up instead). If its self-pings still
come back late, zingolib restarts Nym at a slower constant rate (about 7 s,
shown as `Starting`) and tries the faster one again after 10 minutes (longer
each time) once nothing is in flight. The constant rate is never dropped. That
is `RequestTiming::Hidden`, the default. `Immediate` sends with no constant
rate: servers still never see the device's IP, but an observer of its link
sees when the wallet sends.

`LightClient::https_get` and `https_post` (Rust) are the exception: they take your
`HttpLimits { timeout, max_headers, max_body }` as given and never send a
request twice. Until the request is sent, an exit that stays silent, refuses or
closes is replaced by a fresh one, for as long as the timeout allows. Pick a
timeout the floor can meet; a fetch at the floor takes 30–90 s. zingolib sets no minimum
and no maximum on the timeout, so the choice is yours: a slow host holds the
call and its exit until the timeout ends. Retry on
`HttpError::Unreached` (nothing was sent). After `Lost` or `Deadline` the host
may have acted on the request, so repeat only an idempotent one. After
`HeadersTooLarge` or `BodyTooLarge` the host has answered: each carries the
`status` of the response it refused, so read that status before you repeat a
request.

Both calls send the request headers you pass and return every response header.
zingolib adds no header, keeps none between calls, and follows no redirect. It
refuses a `Content-Length` that is not the byte count of the body
(`HttpError::ContentLengthMismatch`, nothing was sent). It inspects no other
name you pass: never pass a header that names the device
(`Forwarded`, `X-Forwarded-For`, `X-Real-IP` and their kind), `Host`, or a
hop-by-hop header. A header with
the same value on every call lets the host link those calls across exits: an
API key shared by every user of an app narrows the caller to that app, and a
value unique to one user is a pseudonym.

Rust consumers use the same calls on `LightClient`: `network_status()` (a
`watch` that spans reconnects), `os_reported_change()` and `set_indexer_uri()`.

## Layout

```mermaid
flowchart TD
    cli["bin/cli<br/>zingolib-cli"] --> zingolib
    ffi["ffi/lib<br/>zingolib-ffi"] --> zingolib
    zingolib["crates/zingolib<br/>zingolib"] --> ff
    zingolib --> ps
    ps["crates/pepper-sync<br/>pepper-sync"] --> net["crates/netutils<br/>zl-netutils"]
    ps --> common
    subgraph nonet["no network code"]
        ff["crates/file-format<br/>zl-file-format"] --> common["crates/common<br/>zl-common"]
    end
```

An arrow means "depends on". The diagram shows the five library crates and the
two crates that consume them in this workspace. It leaves out a direct
dependency that a path of arrows already implies: `zingolib`, for example, also
depends directly on `zl-common` and `zl-netutils`. It also leaves out the helper
crates.

# Security Vulnerability Disclosure

If you believe you have discovered a security issue, please contact us at:

zingodisclosure@proton.me

## Zingo CLI
zingo-cli is a command line indexer client. Its own README,
[bin/cli/README.md](bin/cli/README.md), holds everything specific to it:
the one procedure that builds it, and how to launch it, take it online, choose a network (regtest included),
create or restore a wallet, and set its session options. Releases are currently
only provisional, we will update the README as releases come out.

## Privacy
* While all the keys and transaction detection happens on the client, the server can learn what blocks contain your shielded transactions.
* The server also learns other metadata about you like your ip address etc...
* Also remember that t-addresses are publicly visible on the blockchain.
* Price information is retrieved over the Nym mixnet from Kraken, Coinbase, Bitfinex, OKX, MEXC, Bitget, Poloniex, HTX and Binance.US.

### Note Management
Zingo-CLI does automatic note and utxo management, which means it doesn't allow you to manually select which address to send outgoing transactions from. It follows these principles:
* Defaults to sending shielded transactions, even if you're sending to a transparent address
* Can select funds from multiple shielded addresses in the same transaction
* Will automatically shield your sapling funds at the first opportunity
    * When sending an outgoing transaction to a shielded address, Zingo-CLI can decide to use the transaction to additionally shield your sapling funds (i.e., send your sapling funds to your own orchard address in the same transaction)
* Transparent funds are only spent via explicit shield operations

## Mobile releases

zingolib supports React Native mobile development. A mobile app links the
Binding Layer, the uniffi-exported wallet crate with its Kotlin
and Swift Binding Sets, and consumes it as Prebuilt Bundles published from
commits of `dev`. [bindings/README.md](bindings/README.md) explains how a
zingolib developer builds the Binding Layer locally and how a publication
runs, from the workflow dispatch to the Publication Record.

## Architecture decision records

Architecture decision records live in
[zingo-adrs](https://github.com/zingolabs/zingo-adrs), and zingolib's own
records sit under `docs/adr/zingolib/` once the submodule is initialised. The
[zingo-adrs README](https://github.com/zingolabs/zingo-adrs#pointing-a-code-repository-at-zingo-adrs) explains how to read them, advance the pointer,
and propose a record.

## Testing
`run_workspace_tests.sh` script may be used as a helper to run all tests in one invocation.

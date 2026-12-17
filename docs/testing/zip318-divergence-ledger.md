# ZIP 318 divergence ledger

This ledger records every deliberate divergence between this wallet's
migration behavior and ZIP 318, and the places where the wallet chooses a
value the ZIP leaves open. A divergence absent from this ledger is a defect.

## Delegated to `zcash_pool_migration`

The scheduled migration runs on librustzcash's engine, at the revision the
workspace pins. The engine owns the denominations, the note preparation,
the transfer shape and fee, the shuffled schedule, the anchor buckets, the
expiry, the reorg handling and the decision to plan again. The wallet
supplies its notes, its tree, its proofs and its network route, and it
stores the engine's state.

Four divergences that earlier releases recorded here are closed by that
delegation: the padded Ironwood bundle and its 20 000 zatoshi fee, the
largest-first order of the transfers, the independent draw of each
transfer's delay, and the undelayed preparation broadcasts.

## Chosen by the wallet (the ZIP standardizes no value)

The depth at which a mined transaction counts as settled against a reorg is
`WakeupParams::DEFAULT.settle_margin()`, the margin the engine's own
wake-up planning uses.

A preparation transaction is proved against the anchor that the wallet's
minimum-confirmations setting gives, once that anchor covers every note the
transaction spends.

The threshold at which the engine asks for a new plan is
`ReplanThreshold::DEFAULT`.

`SWEEP_MIN` (twice the ZIP 317 marginal fee) bounds the notes the immediate
migration moves: the ZIP defers small-note economics to ZIP 317
(<https://zips.z.cash/zip-0318#amountselectioncanonicalquantization>).

The immediate migration has no canonical shape, and upstream implements no
immediate path. Each immediate transaction spends at most
`PREP_TX_ACTIONS - 1` notes beside its single Ironwood output, so it fits
the action count of a canonical preparation transaction.

## Open

An ordinary send may spend a note that a pending migration transaction
spends. The engine then finds the transaction unsatisfiable and asks for a
new plan.

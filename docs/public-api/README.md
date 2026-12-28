# Public API baselines

Generated snapshots of the exported Rust surface for each workspace crate. They
exist so that a change to what nanobook exports shows up as a text diff during
code review, rather than being noticed after release. See [SEMVER.md](../../SEMVER.md)
for what they do and do not promise — they are a review aid, not a 1.0 stability
contract.

## Regenerating

```sh
cargo install cargo-public-api --locked
for c in nanobook nanobook-broker nanobook-risk nanobook-rebalancer nanobook-python; do
    cargo public-api -p "$c" --all-features --simplified > "docs/public-api/$c.txt"
done
```

`--all-features` matters: without it the feature-gated modules (`portfolio`,
`scenarios`, `persistence`, and the broker backends) are missing entirely.

Regenerate as part of release preparation — the step is in
[RELEASING.md](../../RELEASING.md). A stale baseline is worse than none,
because it reads as a guarantee while describing an API that has moved on.

## Provenance

Checked 2026-12-28 for nanobook 0.20.1, broker 0.11.1 and rebalancer 0.11.1, with
the same tool and toolchain as below: no list changed.

The lists of nanobook-broker, nanobook-risk and nanobook-rebalancer were regenerated on
2026-12-26 for broker 0.11.0, risk 0.9.0 and rebalancer 0.11.0, with the same tool and
toolchain as below. The changelog names what was removed. The list of nanobook-risk did
not change.

Last regenerated 2026-12-25 for the 0.20.0 bump, with `cargo-public-api` 0.52.0
on `nightly-2026-08-05` (rustc 1.99.0-nightly). Nothing was removed from any
crate. Only `nanobook.txt` has real additions: the backtest execution records
(`ExecutionRecord`, `ExecutionKind`, and the new fields of
`BacktestBridgeOptions` and `BacktestBridgeResult`), the event kinds
`SubmitLimitWithOwner` and `SetStpPolicy`, and
`OrderBook::can_fully_fill_under`. All other changed lines are rendering: the
methods of derived traits now print the concrete type instead of `Self`.
Since 0.19.3, one existing signature has changed: `stats::deflated_sharpe` takes
two more arguments. The list already had that change.

Record the tool version when you regenerate. The output format is not stable
across `cargo-public-api` releases: the 0.52 line above dropped argument names
from function signatures and renders standard-library paths differently
(`core::io::error::Result` where an earlier version wrote
`std::io::error::Result`). Mixing versions produces diffs full of churn that
hide the real change. The regeneration that produced these files moved roughly
1,300 lines while removing nothing — the growth is `scenarios` and `indicators`
arriving in v0.17.0, plus that rendering change.

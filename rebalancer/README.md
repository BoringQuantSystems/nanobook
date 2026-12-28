# nanobook-rebalancer

Command-line rebalancer that moves an Interactive Brokers (IBKR) account to a
set of target portfolio weights. It reads the targets from a JSON file, gets
live positions and prices from IB Gateway or TWS, computes the orders, runs the
[nanobook-risk](https://crates.io/crates/nanobook-risk) pre-trade checks, and
sends limit orders. Each run is recorded in a JSONL audit log.

## Install

```bash
cargo install nanobook-rebalancer
```

This installs the `rebalancer` command. For any run that sends orders, install it with
both safety features:

```bash
cargo install nanobook-rebalancer --features write_ahead_logging,guaranteed_kill_switch
```

- `write_ahead_logging`: `rebalancer recover` can ask the broker what became of an
  order that was sent, or about to be sent, and has no known end in the log.
- `guaranteed_kill_switch`: `rebalancer kill` connects to the broker, cancels the open
  orders of the configured client id and checks that they are gone. Without this
  feature, `kill` stops the program and reads the audit log only. Unix only.

## What is not fully tested

**This version was never run against a real broker account, live or paper. Every
test uses a simulated broker.** Do not use it for live orders before you have tested it
yourself with a paper account.

These parts depend on the real one and are not proved:

- sending, filling and cancelling with TWS or IB Gateway, including its daily restart;
- `recover`, which needs the order list and the executions of the current day;
- the second phase of `kill`, which logs in again with the client id of the program
  that it stopped;
- a cash account: the check counts the money of the planned sales, but a broker can
  hold that money back until the sales are settled;
- prices: all order sizes come from the prices at the start of a run. In a long run the
  last orders use older prices, and the limit price then decides if they fill;
- prices when the market is closed or a share is halted: which prices the real gateway
  then sends is an assumption.

Tests with random events cover `run`, `recover`, the second phase of `kill` and a part of
both adapters: the order messages and lookups of IBKR, and limit orders of Binance to buy.
They do not cover:

- the first phase of `kill`: the signal, the PID file, the lock files and a program that
  starts another rebalancer. It has fixed tests only, in `src/kill.rs`, `src/process.rs`
  and `src/pid_file.rs`;
- a `kill` during a live run, and a `kill` with a full disk;
- several processes that write one log at the same time;
- reading the target and the configuration, and the risk limits. They have fixed tests
  only, for example `tests/config_unknown_field.rs` here and `tests/check_order_tests.rs`
  in the risk crate.

The README of the broker crate names the parts of the adapters that they do not cover.

Known limits:

- **One directory for each account.** The lock against a second run is a file in the
  working directory. Two runs for one account from two directories do not see each
  other, and both can buy. Always start the rebalancer in the same directory.
- The working directory must be on a local disk that keeps a new file after a power cut.
  Nothing can check that promise. When the disk refuses to store a new name, as some network
  disks do, `run`, `recover` and `settle` stop with an error; on Windows not even that.
- The account can hold US-dollar stocks only. With an option, a bond, a stock in another
  currency or a symbol of more than 8 bytes, `run`, `positions` and `reconcile` stop and
  name that position. `recover` leaves it out, with a warning in the log.
- **After a crash, an order can reach the broker late.** While the log has an order of the
  account without a known end, no run starts, also not with `--force`. `recover` asks the
  broker for the end in a build with the `write_ahead_logging` feature. Without it, when the
  log of an older version has no id for the order, or when the broker does not list it, only
  a person can decide, with `rebalancer settle`. When that person is wrong, a second order
  for the same shares can follow: with `--force`, a run looks for open orders only once. So
  look for open orders in TWS before you settle, and again before the next run. An audit log
  that was moved or deleted cannot stop a run.
- With the `guaranteed_kill_switch` feature, `rebalancer kill` looks for open orders twice,
  three seconds apart. Then it asks the broker for the end of each order that has none in the
  log, and fails when one is left: that order can still arrive. The default build does not ask
  the broker at all: its exit code 0 says only that the log has no order without a known end.
  It cancels only the orders of its own client id. Orders of TWS and of other programs
  stay open, and `kill` gives a warning with their number, or says that it could not
  read them. Client id 0 is an exception: when TWS gave an order from its own window an
  order id of the API, that order counts as one of client 0, and `kill` cancels it.
- Whole shares only. A fraction of a share stays in the account, is not in the plan and
  gives a warning in the log.

On Windows, `kill` does not work. Do not send orders from Windows.

## Steps of a run

1. Read the target weights from `target.json`.
2. Connect to IB Gateway or TWS for positions, prices and account data.
3. Compute the share quantities and limit prices that move the account to the targets.
4. Run the pre-trade risk checks: position limits, leverage, short exposure, and
   enough cash (cash account) or buying power (margin account).
5. Show the plan and ask for confirmation (`--force` skips the prompt).
6. Send limit orders one after the other, trades that close a position first. Cancel
   what is left of an order after the timeout and wait for the confirmation.
7. Compare the result with the targets and write it to the audit log.

A run does not start, or stops before the first order, when:

- the account has an open order in a symbol of the run, from any program or by hand,
  also one that IBKR holds as inactive;
- the audit log has an order of the account without a known end;
- the open orders, the positions or a price cannot be read;
- a quote is older than `quote_staleness_threshold_sec`, also after the prompt. Without
  a live bid or ask, the time of the last trade counts;
- trading in a symbol of the run is halted;
- the account holds a position that the rebalancer cannot handle.

A change from long to short, or from short to long, is two orders: one closes the
position, and one opens the new position after all closing trades. Both count for
`max_orders_per_run`.

Between two orders:

- An order with an unknown end stops the run. It is never sent again. The audit log
  gets `order_unconfirmed`. The next run does not start before the end is known: use
  `rebalancer recover` (it needs the `write_ahead_logging` feature to ask the broker), and
  `rebalancer settle` when the broker cannot tell.
- When a trade that closes a position does not fill completely, no new position is
  opened in this run (`order_skipped`).
- When an order is refused, cancelled or partly filled, the run goes on, but it ends
  with an error, and `--cron-mode` does not count the window as done.

## Commands

```bash
rebalancer status                       # Check the IBKR connection
rebalancer positions                    # Show current positions
rebalancer run target.json --dry-run    # Show the plan only
rebalancer run target.json              # Plan, confirm, execute
rebalancer run target.json --force      # No confirmation prompt (automation)
rebalancer reconcile target.json        # Compare actual and target positions
rebalancer recover target.json          # Recover after a crash from the audit log
rebalancer settle                       # Say which orders without a known end are over
rebalancer kill                         # Stop a running rebalancer and check for open orders
```

All commands read `config.toml` from the current directory; `--config <path>`
selects another file. `config.toml.example` in this crate lists every setting:
connection, account, order pacing, risk limits, costs and logging. Port 4002 is
the IB Gateway paper-trading account.

## Exit codes

- `0` — success
- `1` — general error (config, connection, order, and the rest)
- `2` — a pre-trade risk check failed
- `3` — aborted: kill-switch failure, a run stopped by SIGTERM before its
  first order or after the broker confirmed the end of the last one, or the confirmation prompt could not run

A run exits with 1 when an order was refused, cancelled, partly filled or skipped, and
when the end of an order is unknown.

`rebalancer kill` exits 3 when an order of its own client id stays open, or when an order
has no known end. The default build looks for that end in the log only; a build with
`guaranteed_kill_switch` also asks the broker. Open orders of TWS or of other programs
give a warning only.
In the default build, it also exits 3 when the process does not exit in time; a build with
`guaranteed_kill_switch` stops such a process by force and goes on. When no rebalancer
runs, the default build also exits 3. A build with `guaranteed_kill_switch` then still
cancels the open orders at the broker, and exits 0 when none of its own client id is left
and each order in the log is over. When only the broker shows the end of such an order,
the log still does not have it: the next run then needs `rebalancer recover` (or `settle`)
first.

`rebalancer kill` also exits 3 when the rebalancer had another configuration file, with
another account, gateway, client id or audit log. It stops that rebalancer, but looks for
orders only where its own configuration points.

## PID file

`rebalancer run` writes `rebalancer.pid` in the working directory when it starts and
removes that file when it exits, including after an error. A second file,
`rebalancer.pid.scope`, has the account, gateway, client id and audit log of that run.
`rebalancer kill` reads both, and a lock tells whether that process still is a rebalancer.
After a crash both files stay. A crash in the middle of a start can leave only the second
one, or none. The second one also stays while the audit log has an order without a known
end, also after a successful `kill`. `run`, `recover` and `settle` with another
configuration then stop with exit code 3, until `recover` or `settle` with that
configuration has found an end for each of its orders. When the second file is missing or cannot be read, no configuration can do that:
look at the broker first, until each order of that run is over, then remove both files.
Version 0.10.2 and older have neither, so this `kill` cannot stop them: stop the old
rebalancer and check its open orders **before** you upgrade.

## Limit prices

A buy, including covering a short, is limited at mid plus the offset in
`limit_offset_bps`. A sell, including closing a long, is limited at mid minus
the offset. A quote price of 0 or less stops the whole run before any order is sent.

## Audit money fields

`limit`, `avg_cost` and `equity` in the audit JSONL are dollars. Recovery and
kill convert them back to cents with rounding (`160.25` → `16025`).

## target.json

```json
{
  "timestamp": "2026-02-08T15:30:00Z",
  "targets": [
    { "symbol": "AAPL", "weight": 0.40 },
    { "symbol": "MSFT", "weight": 0.30 },
    { "symbol": "SPY",  "weight": -0.10 },
    { "symbol": "QQQ",  "weight": 0.20 }
  ],
  "constraints": {
    "max_position_pct": 0.40,
    "max_leverage": 1.5
  }
}
```

A positive weight is a long position and a negative weight is a short position.
The rebalancer closes positions in the account whose symbol is not in the
targets.

A value in `constraints` replaces the value of `config.toml` for this run, also when it
is **less strict**. `min_trade_usd` can be set there too. Whoever writes this file can
raise these limits, so treat it like the config.

## Disclaimer

This software is provided "as is", without warranty of any kind. To the extent
permitted by law, the authors and contributors are not liable for any damage, loss
or claim arising from its use or misuse. You are responsible for how you use it and
for following the laws and rules that apply to you. The full terms are in
[LICENSE](LICENSE).

nanobook is not financial advice and is not a broker. Trading can lose money,
including more than you put in, and backtests do not predict future results. The
broker adapters and the rebalancer send real orders: test them with a paper account
first and use them at your own risk. nanobook is not affiliated with or endorsed by
Interactive Brokers or Binance; their names are trademarks of their owners.

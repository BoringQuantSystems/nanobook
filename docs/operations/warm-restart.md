# Warm Restart

Warm restart is the rebalancer recovery path for a process crash, host restart, broker disconnect, or TWS/Gateway restart. It reconstructs the last known run state from the audit log, compares that state with broker state, and recommends whether to restart, resume, roll back, or stop for manual review.

## When to use it

Use warm restart after any interrupted rebalance run, including:

- the process was killed or crashed before `run_completed`;
- TWS/Gateway restarted while orders were active;
- network loss occurred after an order was submitted;
- the audit log contains an intent event without the matching result event;
- broker positions/open orders do not match operator expectations.

## Audit log inputs

The recovery system reads JSONL audit events. Each event should include enough data to order events and identify the broker operation being recovered.

Common fields:

| Field | Purpose |
| --- | --- |
| `event` | Event name, such as `run_started`, `order_intent`, or `run_completed` |
| `ts` | UTC timestamp |
| `sequence_number` | Monotonic event ordering within a run |
| `checkpoint` | Optional checkpoint name for crash recovery |
| `data` | Event-specific payload, such as positions, target orders, or broker IDs |

Recovery requires sequence numbers to be monotonic. Gaps, duplicated sequence numbers, or malformed JSON should be treated as audit-log corruption and escalated to manual review.

A loss of power can leave half a line at the end of the log. `run` and `recover` then stop with an error that names the line. A run writes an order to the log and to the disk before it sends it. So on a disk that keeps what it stored, such a half line never is the only record of a sent order. Nothing can check that a disk does: look at the broker too. Keep a copy of the log, remove the half line and run recovery again.

## Recovery actions

| Action | Meaning | Operator response |
| --- | --- | --- |
| `Restart` | No broker-side state appears ambiguous | Start a new run after a normal sanity check |
| `Resume` | An order was announced and its end is not in the log | Recovery asks the broker (`write_ahead_logging` feature). Without a broker or the feature this becomes `ManualReview` |
| `ManualReview` | Submitted/cancelled/filled state is ambiguous | Inspect broker state and decide manually |
| `Rollback` | Broker state contains orphan or unexpected orders | Cancel/resolve broker orders before restarting |

Recovery reads the last run of the configured account: the next run reads the real positions itself. An order of an earlier run without a known end also counts, until the log has its end.

**No run starts while the log has an order of the account without a known end**, also not with `--force` or `--cron-mode`. The error names the order: side, shares, symbol, limit, the order number of IBKR if the log has it, the client order id and the time. That the broker shows no open order does not end it: it can still be on its way, and IBKR lists only the orders of the current day. A new run would plan the same trade again. A dry run only warns.

Recovery waits three seconds before it reads the open orders, because such an order can arrive just then.

For each order that was sent, or about to be sent, without a known end in the log, recovery asks the broker with the client order id of that order, never by quantity:

- An open order or an execution with this id is from another API client: it proves nothing about the order in the log, so recovery ends with an error. A run of this version gives its orders ids that no rebalancer with another configuration uses. An older version did not, and IBKR does not name the client of a completed order. When two rebalancers of an older version traded one account with one target, look up such orders by hand.
- The log has no client order id for the order, because an older version wrote it: the broker is not asked, nothing is added, and the result is `ManualReview`. Look the order up in the broker's own interface.
- The order is live, or IBKR holds it as inactive: `order_submitted` is added to the log if it is missing, and the result is `ManualReview`. Run recovery again when the order is over.
- The order ended: `order_filled` with the filled quantity is added, and `order_submitted` if it is missing.
- The log says that the broker accepted the order, but the broker does not list it any more: recovery ends with an error that names the order.
- The log does not say that, and the broker does not list the order: recovery ends with an error that names the order. It was never sent, it is still on its way, or its record is from an earlier day. An unchanged position does not tell which.
- The broker does not answer: recovery ends with an error.

After such an error, nothing is added for that order. When the broker only did not answer, run recovery again. Else a person must settle the order.

### Settle an order

1. Look for the order in TWS or in the broker's own reports. Look at the positions too.
2. If it is open, cancel it or let it finish.
3. If it is not there, make sure that it cannot arrive any more: TWS is connected to IBKR again, and enough time has passed. If you are not sure, wait, and look again. A "no" costs nothing.
4. Run `rebalancer settle`. It asks about each order without a known end and needs a terminal. For each "yes", it adds `order_settled` to the log. That counts for this one order, not for a later one in the same symbol. A "no" changes nothing.
5. Look for open orders in TWS once more before the next run.

`settle` does not ask the broker. When the answer is wrong and the order arrives late, a second order for the same shares can go out. A run stops for an open order in a symbol that it trades, or in one that cannot be read, when the broker shows it at the start of the run and, without `--force`, right after the prompt. With `--force`, it does not look a second time. So do not start a run with `--force` right after `settle`.

### Limits of recovery

Recovery compares the log with every live order of the account, also those of TWS and of other API clients. An order that is live at the broker while the log does not know it, or says that it is over, needs a manual review.

When recovery cannot connect to the broker, it reads the log only. It then never says that a restart is safe: look for open orders in the broker's own interface first. The next run does not start while an order has no known end, and it asks the broker for open orders before it sends one.

With `--dry-run`, recovery does not ask the broker about single orders and adds nothing to the log.

`rebalancer kill` also stops a `recover` that is running: recovery uses the same client id, and the gateway accepts only one connection for it. A recovery that was interrupted can run again. It adds only what is missing.

Recovery never sends an order. It was tested with a simulated broker only.

Broker state is authoritative. If the audit log says one thing and the broker says another, trust the broker and preserve both records for investigation.

## Recovery workflow

1. Stop scheduled rebalancer runs.
2. Preserve the audit log and application logs.
3. Inspect broker open orders, recent fills, positions, and account equity.
4. Run recovery in dry-run mode when available:

   ```bash
   rebalancer recover target.json --dry-run
   ```

5. Compare the recovered state with broker state.
6. If any order or position is ambiguous, keep automation disabled and resolve it manually.
7. Restart automation only after broker state and target state are reconciled.

## Broker-state checks

### Open orders

Look for orders that are:

- present at the broker but absent from the audit log;
- present in the audit log but missing from broker open orders;
- still submitted after the run should have completed;
- partially filled with remaining quantity outstanding.

Unexpected open orders should usually be cancelled before another rebalance run.

### Positions

Compare broker positions against the last audited positions and expected fills. A position mismatch may be normal if an order filled after the process crashed, but it must be explained before restarting.

### Account equity and cash

Confirm account equity/cash are consistent with fills and commissions. If equity changed outside the rebalancer, re-run sizing from fresh account state.

## Worked examples

### Crash before order submission

Last checkpoint is before any `order_intent` or `order_submitted` event. No broker order should exist.

Expected action: `Restart`, after confirming the broker has no unexpected open orders.

### Crash after order submission

Audit log includes `order_submitted`, but no fill or completion event.

Expected action: `ManualReview`. With the `write_ahead_logging` feature and a broker, `recover` without `--dry-run` looks the order up first and adds its end to the log, and the action is `Restart` when it is over. An order without a client order id in the log cannot be looked up and stays in `ManualReview`. Otherwise [settle the order](#settle-an-order). If it is still open and not wanted, cancel it first.

### Broker has an orphan order

Broker open orders include an order ID that the audit log does not know about.

Expected action: `Rollback` or `ManualReview`. Cancel or otherwise resolve the orphan order before another automated run.

### Completed run

Audit log ends with `run_completed`, final reconciliation succeeded, and broker state matches.

Expected action: no recovery needed. If the operator still suspects drift, start the next run from fresh positions and quotes.

## Related documentation

- [Write-ahead audit logging](write-ahead-audit-logging.md)
- [Rebalancer operations hardening](rebalancer-ops-hardening.md)
- [Kill switch](kill-switch.md)

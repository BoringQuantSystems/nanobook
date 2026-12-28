# Kill Switch

The rebalancer kill switch is the emergency stop path for an active rebalance. It stops the runner first. When built with the `guaranteed_kill_switch` feature, it then connects to the broker, cancels the open orders of the configured client id and checks that they are gone.

The broker phase is tested with a simulated broker only. This version was never run against a real gateway. After every kill, look at the open orders in the broker's own interface.

## Platform support

**The kill switch works on Unix only.** It stops the runner with `SIGTERM`, and
Windows has no equivalent. On Windows `rebalancer kill` refuses immediately and
returns an error rather than reporting a stop it did not perform — but that
means there is no automated emergency stop on that platform. If you run the
rebalancer on Windows, stop it through Task Manager or `taskkill /PID <pid> /F`
and then cancel any open orders in the broker's own interface, because nothing
in the audit log will do it for you.

The crate compiles on Windows and everything except the kill switch behaves
normally. Treat live execution on Windows as unsupported until this gap closes.

## Upgrade from 0.10.2 or older

**`kill` cannot stop a rebalancer of version 0.10.2 or older.** That version takes no lock and writes no PID file, so this `kill` finds no runner. When a PID file from another source names a live process without the lock, `kill` sends it nothing, says so and fails. Before you install a new version:

1. Stop the scheduler and the running rebalancer.
2. Check in the broker's own interface that no order is open.
3. Replace the program for `run`, `recover` and `kill` at the same time.

When you go back to an older version, there is one more step. The older version starts also when the audit log has an order without a known end, and can send that order again. An empty list at the broker is no proof: the order can still be on its way. So, after step 1, run `rebalancer recover` or `rebalancer settle` of the **new** version until each order in the log has its end. Only then go on with the steps 2 and 3.

## Use the configuration of the rebalancer

`kill` looks for orders only where its own configuration points: one account, gateway, client id and audit log. The rebalancer writes the ones that it uses to `rebalancer.pid.scope`. When they differ, `kill` still stops the rebalancer, then fails and names them. The orders of that rebalancer were not checked. Look in the broker's own interface, then:

- with `guaranteed_kill_switch`, run `kill` again with the configuration file of that rebalancer;
- in the default build, run `rebalancer recover` with that file.

A rebalancer that crashed, or that was stopped by force, leaves `rebalancer.pid` and `rebalancer.pid.scope`. One that ended by itself leaves the second file while its audit log has an order without a known end. A crash in the middle of a start can leave the second file alone, or nothing: no order was sent then. For what is left:

- `kill` with `guaranteed_kill_switch` compares them in the same way. When `rebalancer.pid.scope` is missing or cannot be read, it cannot compare, so it fails too.
- `run`, `recover` and `settle` with another configuration refuse to start and name the one of that run. Its orders can still be open, and nothing else would say so.
- `recover` or `settle` with the configuration of that run removes the files, when its log has an end for each order. So does the next run with that configuration, under the same condition. A successful `kill` with `guaranteed_kill_switch` removes `rebalancer.pid`. It removes the second file only when the log has an end for each order, because a run with another audit log would know nothing of the others.
- When a file cannot be removed, for example because the directory is read-only, the log of the program has a warning and the file stays. `kill` and a start with another configuration then fail, although nothing is open.
- When you do not have that configuration any more, when `rebalancer.pid.scope` cannot be read, or after such a warning, start nothing yet. In the broker's own interface, cancel what is open, and make sure that each order of the earlier rebalancer is over. An empty list alone is no proof, because an order that was sent just before the end can still arrive: check as you would for [`rebalancer settle`](warm-restart.md#settle-an-order). Only then remove both files by hand. They hold back a start with another audit log, which knows nothing of these orders.

A comparison of text decides: `localhost` and `127.0.0.1` count as two gateways.

## Modes

### Graceful-only mode

The default behavior is to signal the running process and let the graceful shutdown path end the current order, skip queued orders, and write a completion event. The command then reads the audit log. **It does not ask the broker.** It fails when an order in the log has no known end or when a line of the log cannot be read. An order of an earlier run counts too, until `rebalancer recover` finds its end or a person ends it with `rebalancer settle`. Success therefore says only that the log has no such order. It does not say that nothing is open at the broker.

Expected audit sequence:

```text
kill_requested(method=graceful)
kill_completed(method=graceful)
```

### Two-phase mode

When the forceful kill feature is enabled, `rebalancer kill` uses a two-phase workflow.

1. **Graceful phase**
   - Read the runner PID from the PID file.
   - Append `kill_requested` and phase-start events.
   - Send SIGTERM to the runner.
   - Wait for the configured timeout.
   - If the process does not exit in time, stop it with SIGKILL. A hung runner could send more orders, and the gateway accepts a client id only once.
   - The lock on `rebalancer.pid.lock` decides if a runner is alive. A stale PID file never causes a signal to another process.
   - A second lock, `rebalancer.pid.start.lock`, is held for a moment while a runner starts and while `kill` looks. So `kill` never sees a new runner together with the PID of an old one. When a process holds this lock for more than five seconds, it hangs in its start: `kill` then fails with an error and does not ask the broker. Stop that process by hand.
   - One `kill` works in a directory at a time. It holds `rebalancer.pid.kill.lock` until it is done, and a second `kill` fails at once and does nothing. The first one holds the lock of the stopped runner, and the second one could take it for a live runner. When the first `kill` hangs, stop it and run `kill` again.
   - A `recover` that is running also holds the lock, so `kill` stops it too. It can run again later.
   - On Linux, both signals go through a handle of the process, so they cannot reach a program that got the same process number later. When Linux has handles but cannot give one, for example because too many files are open, `kill` sends nothing and fails with an error.
   - macOS, Linux before 5.3 and a sandbox that forbids the call have no such handle. There, `kill` checks the lock and the PID file again right before each signal. A very short gap stays.
   - When a scheduler starts the next runner during the kill, stop that one too. After five runners in a row, `kill` fails and does not ask the broker: stop the scheduler first.

2. **Forceful broker-cancel phase**
   - Runs also after a clean exit and when no runner was alive. It does not run when the graceful phase ended with an error: then nothing was cancelled, and a runner can still be alive and send orders. Stop the scheduler and the runner by hand, make sure that no runner is left, and only then cancel the open orders in the broker's own interface.
   - Holds the run lock from the end of the last runner on, so that no new run can start in the meantime.
   - Connect directly to the broker using configured connection settings.
   - Query cancellable open orders, including those that IBKR holds as inactive.
   - Cancel each order and verify cancellation with retry/backoff.
   - Wait three seconds and look again: the last order of the stopped runner can arrive late. When this look finds an order, look once more, five times at most.
   - Account for each order in the log. A run logs an order before it sends it, so an order that is still on its way is in the log. When the log has no end for it, `kill` asks the broker with the id of the order. If the broker does not list it, or shows it as live, `kill` fails and names it: look in TWS, cancel what is open there, then run `rebalancer recover`, or [settle the order](warm-restart.md#settle-an-order). `kill_phase2_completed` has these orders in `orders_not_over`. When the broker shows that the order is over, `kill` can succeed, but it does not add that end to the log: the next run still needs `rebalancer recover` or `rebalancer settle` first.
   - Append phase-completion and final `kill_completed` events. The method is `forced` when an order was cancelled or the runner had to be stopped by force.
   - Count the live orders of other API clients and of TWS in the account. IBKR lets only their sender cancel them, so `kill` leaves them open and gives a warning. `kill_phase2_completed` has their number in `orders_of_others_count`, or `null` when they could not be read. With client id 0, an order that a person entered in TWS counts as one of others only as long as it has no order id of the API. Once TWS gave it one, it is an order of client 0, and `kill` cancels it.
   - Fail when an order of this client id remains, when a cancel is not confirmed, when neither the log nor the broker shows the end of an order in the log, or when the order list or the log cannot be read.

In both modes, a kill goes on when it cannot write the audit log, for example on a full disk. At the end it fails with an error that says what it did and that the log is incomplete.

## Timeout configuration

Timeout precedence:

1. CLI option: `rebalancer kill --timeout-secs N`
2. Environment variable: `NANOBOOK_KILL_TIMEOUT_SECS=N`
3. Config file: `[kill] timeout_secs = N`

The recommended default is 30 seconds. Zero or invalid values should be rejected or ignored in favor of the next valid source.

Example config:

```toml
[kill]
timeout_secs = 30
```

## Audit events

Graceful success:

```text
kill_requested(method=two_phase)
kill_phase1_started
kill_phase1_completed
kill_phase2_started
kill_phase2_completed
kill_completed(method=graceful)
```

Graceful timeout followed by broker cancellation:

```text
kill_requested(method=two_phase)
kill_phase1_started
kill_runner_forced
kill_phase2_started
kill_phase2_completed
kill_completed(method=forced)
```

If broker cancellation partially fails, `kill_phase2_completed` and `kill_completed` should report non-zero remaining-order counts and list remaining order IDs where possible.

## Monitoring signals

Recommended signals:

- kill command success rate;
- phase-1 success rate;
- phase-2 success rate;
- phase-1 duration p95 relative to configured timeout;
- phase-2 broker cancellation duration p95;
- total kill duration p95;
- audit write failures during kill;
- remaining order IDs after kill completion.

Treat any remaining broker order after a kill attempt as safety-critical until manually resolved.

## Rollback criteria

Rebuild or redeploy without forceful kill behavior if any of these occur repeatedly:

- PID-file handling cannot identify the runner reliably;
- phase 1 cannot signal the runner due to permission or stale-PID errors;
- phase 2 cannot connect to the broker often enough to be trusted;
- forceful cancellation leaves orders open;
- kill audit events cannot be written reliably.

Rollback preserves graceful-only behavior; it does not remove the need to manually resolve broker state.

## Incident response

If the kill switch reports remaining orders or cannot connect to the broker:

1. Check whether the rebalancer process is still running and whether the PID file is stale.
2. Verify broker connectivity from the host running the kill command.
3. Cancel remaining orders manually in the broker UI if any order IDs remain or broker state is uncertain.
4. Preserve audit and application logs.
5. Investigate why graceful shutdown timed out or broker cancellation failed.
6. Re-enable forceful kill only after reproducing and fixing the failure mode in a safe environment.

## Related documentation

- [Graceful shutdown](graceful-shutdown.md)
- [Warm restart](warm-restart.md)
- [Write-ahead audit logging](write-ahead-audit-logging.md)

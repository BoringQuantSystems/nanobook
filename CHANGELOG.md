# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## Unreleased

## [0.20.2] - 2026-12-30

### Fixed

- Backtests using next-bar fills without a separate fill schedule now record trades on the bar where they execute. For example, a signal on bar 0 fills on bar 1. The first close still shows the initial cash, and the execution record has `period_index = 1`.
- Trade budgets, stops and closing balances now use that same execution bar. The final signal remains in `skipped_rebalances` when there is no following bar.
- Fixed and trailing stops now start at the entry fill. A position can trigger a stop at its first close, including when you supply a separate fill schedule.

Rerun affected backtests before comparing results across versions. Signal-bar closes and explicitly aligned fill schedules keep their previous timing.

## [0.20.1] - 2026-12-28

This release brings the rebuilt order handling to the Python package. The order book, the
backtest engine and the statistics do not change.

### Python package

The Python package 0.20.0 contains the **old** broker code, with the faults that the
sections below describe. Do not send orders with `IbkrBroker` from 0.20.0 or older.
Version 0.20.1 contains the new code.

**Not fully tested.** Every test uses a simulated broker. `IbkrBroker` was never run
against a real account, live or paper. Test it with your own paper account before you send
live orders. The tests of the Python package cover submit, status, cancel, a lost link and
a login with two accounts. The rest is tested in Rust only.

The methods and their arguments stay the same. Their behavior changes:

- `order_status` now returns the real state, the filled shares and the average price.
  Before, it always returned `Submitted` with no filled shares.
- `order_status` can return the new state `Held`: IBKR holds the order as inactive, and it
  can still fill. Treat it as a live order.
- `cancel_order` now waits until IBKR confirms the end of the order. This can take about 12
  seconds. Without a confirmation it raises `RuntimeError`, and the order may still be live.
  Look at your open orders in TWS before you send a new one.
- `submit_order` raises `RuntimeError` after the gateway lost its link, until you call
  `connect` again. It also refuses a quantity or a price of zero.
- `positions`, `account` and `quote` raise `RuntimeError` when an answer is incomplete.
- `submit_order`, `positions` and `account` raise `RuntimeError` for a login with more than
  one account. Before, an order went out without an account, and the other two mixed the
  accounts. The Python package has no way to select an account yet.

`BinanceBroker` is not in the wheels on PyPI, in this version and in earlier ones. It exists
only in a build with the `binance` feature. The type stub no longer declares it, so a type
checker now finds its use with a wheel from PyPI.

### nanobook-broker 0.11.1, nanobook-rebalancer 0.11.1

- An order that IBKR refused could show `OrderState::Held` for ever instead of `Rejected`,
  when the program asked for the status only after the refusal. `execute_limit_order` could
  return `OrderUnconfirmed` for such an order.
- When several reports waited together, for example because the program was slow, broker
  0.11.0 could read the refusal of an order before older reports. For an order that IBKR
  held before, `execute_limit_order` could then return `OrderRejected`, or too few filled
  shares, although more shares had filled. The adapter now applies a refusal in its
  true place between the statuses of the order.
- `cancel_order` returned success, and sent no cancel, when only a notice said that the
  order was over or when its reports disagreed. `order_status` could still show the order as
  open. The cancel now goes out unless a status proves the end. Without such a status, the
  result is `OrderUnconfirmed`; an order that IBKR only refused still counts as over.
- After a first refusal, the adapter could lose the later notices of the same order. When
  IBKR accepted the order after all and then refused it again, `order_status` could show
  `Held` for ever.
- When a fill arrived while earlier reports still disagreed, the adapter did not wait the
  full two seconds for the final status. The same happened after a correction of only the
  price. In very rare cases it returned `OrderUnconfirmed` too early.
- An order without a chosen account went out for a login with several accounts, and the
  adapter did not say which account trades. Such an order is now refused before it is sent.
  `positions` and `account_summary` refuse too, also when the answer names only one account.
  Set the account with `restricted_to`. The client asks the gateway for the accounts once
  for each connection. The rebalancer always names its account and was not affected.
- When the connection was lost at a bad moment, broker 0.11.0 could return a wrong number of
  shares as the final result, without an error. The result is now `ConnectionLost`. There
  were two cases:
  - IBKR held an order as inactive and then refused it, and a last fill was still on its way.
    The result had **too few** filled shares. A program that orders the missing shares again
    then holds too many.
  - All shares were filled, and IBKR corrected one of these fills to fewer shares. The
    result said that the order was filled completely, with **too many** shares.
- After a refusal, `Inactive` counted as the end of the order, but a fill above its number of
  shares did not count as a contradiction. The result could then come before the last
  report. It is now `OrderUnconfirmed`, or `ConnectionLost` without a connection, until a
  later status names all shares.

Not proved: IBKR sends its messages in order, and each status names the shares that filled
so far. So the adapter takes `Inactive` after a refusal as the end and returns at once. We
found no IBKR document that says that no fill can be reported after it. When a held order is
refused and no status follows, the result is `OrderUnconfirmed`, and `order_status` still
shows `Held`: look at the order in TWS.

The faults with a wrong number of shares can lead to a wrong next order. We found them
in tests with simulated messages and in reviews of the code. The one with the lost
connection is very rare there. The one with the waiting reports comes easily when a held
order is refused and the program reads late. If you use broker 0.11.0, update. After a
refusal of a held order or a lost connection, compare the positions with TWS before the
next order. The rebalancer has no change of its own: its new version makes sure that
every installation gets this broker.

### nanobook-broker 0.11.0, nanobook-risk 0.9.0, nanobook-rebalancer 0.11.0

The order handling of the broker adapters and the rebalancer is rebuilt. These three
crates now need `nanobook` 0.20. The `nanobook` crate itself does not change.

**Not fully tested.** Every test uses a simulated broker. This version was never run
against a real broker account, live or paper, and not against the test network of
Binance. Test it with your own paper account before you send live orders. Not proved:

- the real TWS or IB Gateway and the real Binance service: their timing, daily restarts,
  and the orders that they refuse;
- `rebalancer recover` and the second phase of `rebalancer kill` with a real gateway;
- a cash account that holds back the money of a sale until it is settled: the new cash
  check counts planned sales as money;
- a long run: all order sizes come from the prices at its start;
- the prices that a real gateway sends for a halted share or a closed market.

Tests with random events cover `run`, `recover`, the second phase of `kill` and a part of both
adapters: the order messages and lookups of IBKR, and limit orders of Binance to buy. They
do not cover the first phase of `kill` (the signal, the PID file and the lock files), a
`kill` during a live run or with a full disk, several processes on one log, Binance sells,
market orders, balances, quotes and its websocket, connecting to IBKR and its account values,
positions and quotes, the risk limits, the target and configuration files, or the Python
bindings. The READMEs of the crates name the tests that those parts have.

Known limits: two runs for one account from two different directories do not see each other,
so always start the rebalancer in the same directory. A fraction of a share is not in the
plan. After a crash, an order can reach the broker late. No `run` starts before the log has
the end of that order. When the broker has no record of it, a person decides with
`rebalancer settle`. When that person is wrong, a second order for the same shares can
follow, above all with `--force`, which does not look a second time. So look for open orders
in TWS before you settle, and again before the next run. `kill` knows only the orders in the
log and those that the broker shows, and the default build does not ask the broker. With
`restricted_to`, `cancel_order` of the IBKR client cannot cancel an order that this
connection did not send or list while IBKR does not answer the request for the open orders.
The websocket client for Binance is a building block, not a complete feed.

`rebalancer kill` asks the broker only in a build with the `guaranteed_kill_switch`
feature, and does not work on Windows. Binance orders have whole-number quantities, and
prices with two decimals.

#### Fixed: IBKR orders

- After a timeout, an order was reported as cancelled without a confirmation, so it could
  still fill. The adapter now waits for the end of the order, and returns
  `OrderUnconfirmed` when the broker does not confirm it.
- A refused order looked like an order without fills. It is now `OrderRejected`, with the
  reason of the broker.
- Fills could count twice or get lost, because status messages repeat. Fills now count
  from the execution reports, each one once. Commission and average price come from them.
- A lost connection during an order was not reported, also when the gateway only lost its
  link to the servers. New orders are now refused until the connection is good again.
- Messages about an order of another program with the same number could change the state
  of our order.
- `order_status` and `open_orders` returned made-up or incomplete answers. They now come
  from the broker. A list that cannot be read is an error, not an empty list.
- `cancel_order` returned success when the request was sent. It now waits for the
  confirmation.
- Account values and positions could come from another account of the same login, in
  another currency, or from an incomplete answer. `restricted_to` selects the account, and
  closes a connection that is open for a different one.
- An order id could be used twice after orders of other programs were seen. A new id is
  now above every id in the reports.
- Broker messages went to the log with the account number in them. The number is now
  replaced by `<account>`.
- `order_status` showed the last known state after the connection was lost. It is now an
  error, unless the end of the order is known.
- A cancel notice without a status counted as the end of the order, although it does not
  say how many shares filled. The adapter now waits for the status, and returns
  `OrderUnconfirmed` when it does not come.
- An old status could bring back the price or the quantity from before a correction of
  the broker. The corrected reports now count, and an order whose reports disagree ends
  as `OrderUnconfirmed`.
- After a disconnect, the fill of an order was guessed from the position, without the
  side of the order and without the shares held before it. An order without any fill, and
  one that filled completely, were called partly filled.
- An old end marker in the list of open orders could make the list look empty while orders
  were live. An old position update could be part of a new answer.
- Positions, account values and quotes that came while the gateway had lost its link to
  the servers were accepted. They are now an error.
- A quote had the time of its arrival, also when its only price was that of an old trade.
  It now has the time of that trade, and a halted share has no quote.
- `positions` left out some positions without a way to see them. The new `all_positions`
  names them.
- `find_order` took an order of another API client with the same client order id for the one
  that it was asked for. It is now an error when an open order or an execution is from another
  client. IBKR does not name the client of a completed order, so use each id for one client.
- `find_order` mixed the fills of two finished orders with the same client order id. That
  is now an error, also for two open orders. It no longer counts the fills of another
  account of the same login, or of an option or a stock in another currency. An order that
  arrived, filled or ended during the lookup got a wrong or an old answer. The lookup now
  reads the open orders before and after the other lists, and reads all again when the
  order moved. When not every execution is known, the average price is 0, not that of a part.
  An open order whose price IBKR corrected gets the corrected price. An order that IBKR
  lists as open is never called filled because of its executions alone.
- A fill that came after a first refusal did not overrule it. The adapter then reported a
  partly filled order as ended while the rest was live.
- Late, repeated or lost messages of IBKR gave wrong results in rare cases: a corrected fill
  was counted twice or not at all, an order was called filled while a correction was on its
  way, or a refused order lost its fills or their commission. The adapter now waits up to two
  seconds for the rest when the messages do not agree, also when the final status itself
  comes late. It returns `OrderUnconfirmed` when they still contradict each other about the
  shares or the average price. A final status with more shares than the executions is no
  contradiction when IBKR corrected nothing: an execution report is missing, and the shares
  and the price of the status count.
- An order that IBKR refused at first and then held as inactive was called refused. It is now
  cancelled, and the end is reported when IBKR confirms it.
- An order that IBKR holds as inactive looked refused, although it can still fill. It now
  has the state `OrderState::Held` and counts as live, until the broker lists it no more.
- `cancel_order` could cancel an order of another account of the login, when an earlier
  connection with the same client id had sent it. With `restricted_to`, that is now refused.
- After a failed `reconnect`, the broker still said that it was connected.
- An order could still go out when the stop request came while the call waited for the
  connection. It now returns the new error `Stopped`, and nothing is sent.
- A cancel notice that came late could double the wait for the end of the order to 20
  seconds. The 10 seconds now count from the first cancel request.
- `IbkrClient::restricted_to` kept the orders of the earlier account within reach. It now
  closes the connection when the account changes after an order was sent.
- Orders without a quantity, or with a price of zero or less, went to the broker. Both
  adapters now refuse them.

#### Fixed: Binance orders

- After an unclear answer (timeout, server error, codes -1006 and -1007) an order counted
  as failed, so a caller could send it again. The adapter now looks it up, and returns
  `OrderUnconfirmed` when the exchange cannot tell.
  An older order with the same client order id does not count as the answer. To tell them
  apart, `submit_order` first asks the exchange for its time. This is one more request for
  each order. Without the time, the order is not sent.
- `open_orders` was always empty and `cancel_order` was always refused. Both work now, and
  open orders are read from the endpoint that has them.
- Numbers that could not be read became 0. They are now errors. So is the end of an order
  that filled a fraction of a coin: it was cut off to a whole number before.
- Order ids of Binance are unique in one trading pair only. An id that this program saw in
  two pairs is now refused. The new `cancel_order_in` takes the pair too.
  `reconcile_state` checks both orders.
- `reconcile_state` did not check an order that a poll of the open orders no longer
  listed. It now asks Binance how that order ended.
  An end that `find_order` or `order_status` found settles such an order too.
- The cached state of an order was found by its id alone, which can be an order of another
  pair. `update_cached_order_status` now takes the symbol too, and `Discrepancy` names the
  pair.
- An order that Binance refused as a duplicate gave its sequence number free, so the next
  attempt could go out with a new id. The number now stays taken.
- Two brokers or programs with one audit log could both use a sequence number at the same
  time. The first one in the file now has it, and a refused order frees only its own
  attempt.
- After a restart, `cancel_order` could cancel the order of another pair with the same id,
  because the loaded cache did not say in which pairs an id was used. The same could happen
  after a failed `cancel_order_in`.
- `load_cache_from_disk` forgot the live orders that were not in the file. They now stay on
  record.
- Two threads could send one client order id at the same time. An id that Binance refused
  as a duplicate could be sent again.
- An asset with a name of more than 8 bytes was missing from the positions without a
  notice. It is now an error.
- The client now refuses an address without encryption (`http://`).
- A failed setup of the encryption, or a panic in another thread, ended the program. The
  first is now an error of `connect`. After the second, the adapter keeps what it knows
  about the orders.
- The websocket ignored the `testnet` setting and connected to the live stream, its
  reconnect never gave up, and more than 64 attempts overflowed the delay. A closed stream
  looked like success, and a silent one blocked for ever. Both are now errors.

#### Fixed: rebalancer

- An order could go out twice: after a timeout or a lost connection it was sent again.
  Only an order that was certainly not sent is now sent again. An order with an unknown
  end stops the run and is logged as `order_unconfirmed`.
- A run started although other orders were open in the same symbols, and traded on top of
  them. It now reads all open orders of the account and refuses to start.
- Purchases could go out before the sales that pay for them, or without them. Trades that
  close a position now go first, and nothing is opened after one that did not fill.
- A change from long to short, or from short to long, was one order that counted as
  closing. It is now two orders: one closes the position, and one opens the new position
  after all closing trades are done. `max_orders_per_run` counts both.
- Nothing checked cash or buying power. The new "Funding" check does.
- A symbol without a price was left out of the plan, and the run looked complete. It is
  now an error. Prices, open orders and positions are checked again after the confirmation
  prompt.
- A run with failed or partly filled orders ended as a success, and `--cron-mode` counted
  the window as done. It now ends with an error, and the window stays open.
- When every order had filled but the check after it failed, `--cron-mode` ran the window
  again. The window is now done as soon as the last order filled.
- An account with positions that the rebalancer cannot handle, such as options or stocks in
  another currency, was traded as if they did not exist, so a run could exceed its limits.
  It now stops and names them.
- Old prices of a halted share or a closed market counted as fresh. The run now stops.
- "AAPL" and "aapl" counted as two targets. A target symbol must now be in capital letters.
- A run stopped by SIGTERM ended as a success. It now cancels the current order, waits
  for the confirmation and exits with code 3. When the broker does not confirm the end,
  the code is 1. A failed kill also exits with 3, not 0.
- `kill` could signal a process that has nothing to do with the rebalancer when the PID
  file was old, and reported success when the broker could not be read. With
  `guaranteed_kill_switch`, it now checks the broker too, also after a clean exit and
  without a runner. A runner that hangs is stopped by force first. On Linux, the signal
  goes to that process only, also when its process number was given to another program.
- `recover` matched an order at the broker by its quantity. It now uses the client order id.
  It reports an error when the connected broker does not answer. When the broker does not
  list the order, that is an error too: before, `recover` took it for an order that was
  never sent. An order of an earlier run without a known end stays in view until `recover`
  finds its end or a person settles it. `kill` uses the same rule. An interrupted `recover`
  can run again.
- `recover` could call it safe to start again when a later run had stopped while it read
  the account, although an earlier order had no known end. That is now a manual review.
- A fill without a usable order id could settle another order in `recover` and `kill`. It
  now settles only the order that it names, or the newest one with that id.
- When two accounts shared one audit log and one target, the answer for an order of one
  account could settle the order of the other in `kill`, and `--cron-mode` skipped the
  window for the second account. Every record in the log now names its account, and each
  account counts only its own orders and windows.
- `recover` used one answer of the broker for two orders with the same id,
  also when they came from different runs. That is now a manual review.
- `recover` could write down an end for an order that IBKR still held as inactive.
- `recover` compared the log only with the open orders of its own client id, and could call
  it safe to start again while an order of TWS or of another program was live. It now reads
  every open order of the account. Without a broker, it no longer says "safe".
- `reconcile_incomplete_intents`, called from your own code, did not know the account of the
  orders. The recovered state now names it.
- `recover` ignored an order that it could not read in the log, an order that the log did
  not announce, and a cancel request without an answer when a later one had its answer.
  Each of them now needs a manual review. A position that only the broker has is reported.
- The second phase of `kill` trusted one empty list of open orders. The last order of a
  stopped run could still arrive after it. `kill` now looks again after three seconds, and
  once more when it finds an order then. An order that comes even later is in the log
  already: `kill` fails when neither the log nor the broker shows the end of each logged
  order, and names those that are left. When only the broker shows that end, `kill` can
  succeed, but does not add the end to the log: before the next run, `rebalancer recover`
  (or `settle`) is then still needed.
- A `kill` with another configuration file than the rebalancer stopped it, then looked for
  orders at its own account, gateway, client id and audit log, and could succeed while the
  orders of that rebalancer were live. The new file `rebalancer.pid.scope` says which ones
  the rebalancer uses. `kill` still stops it, but then fails and names them. The file
  stays after a crash, and while the log has an order without a known end. It then stops
  `run`, `recover` and `settle` with another configuration, because the orders of the
  earlier run need a look first.
- Two rebalancers with one target in one account, but with other client ids or audit logs,
  gave their orders the same client order ids. `recover` and `kill` could then take the end of
  the order of one for the end of the order of the other. The ids now differ.
- After a power cut, a new audit log (also the one of the Binance adapter) or
  `rebalancer.pid.scope` could be missing, because only the file was brought to the disk and
  not its name in the directory. When a disk refuses that for the log, `run` and
  `submit_order_with_sequence` send no order. The other calls of the Binance adapter use no
  log. On Windows there is no such call, so nothing changes there.
- With an audit log path such as `gone/../logs`, where `gone` did not exist, `run` looked for old
  orders under a name without a file, then wrote to the real log. So it could send an order
  a second time. The path is now resolved once, before anything reads it. A path that is not
  valid UTF-8 is refused.
- On Windows, a `kill` with `guaranteed_kill_switch` that found no rebalancer asked the broker
  to cancel orders, although `kill` does not work there. It now does nothing and says so.
- The audit log could be made outside the working directory with a path such as
  `new/../../logs`, when `new` did not exist yet, or with a link to a missing file.
- A `kill` that could not write the audit log, for example on a full disk, ended before it
  cancelled the orders. It now does all its work, and ends with an error that says that the
  log is incomplete. `cancel_order_with_write_ahead` too cancels before it reports the log.
- An order without a known end was reported as an error of the audit log when that could not
  be written. The run now says that the order may be live or filled.
- `kill` waited for the rebalancer to end, but another one could start before the kill was
  done. `kill` now keeps the lock. When another rebalancer was faster, `kill` stops that one
  too, and only then looks for open orders.
- `kill` could read the old process number from before a crash while a new run was starting,
  and signal a program that has this number now. A start and a look at the runner now
  exclude each other, with a second lock file, `rebalancer.pid.start.lock`. A process that
  hangs in its start makes `kill` fail after five seconds.
- A second `kill` in the same directory could take the lock that the first one held for the
  lock of a live rebalancer. When the PID file was from before a crash, it could stop a
  program that has this number now. One `kill` now works at a time, with the lock file
  `rebalancer.pid.kill.lock`. A second one fails at once and does nothing.
- `kill` called a PID file stale although its process was alive. When that process does not
  hold the lock, `kill` now says so and does not end as a success, also in the log.
- When a run stopped or lost the connection just after it sent an order, the order could
  still be on its way. The next run then saw no open order and could send a second one, and
  `recover` could call a restart safe. An empty list proves nothing about such an order. So
  no run starts now, also not with `--force`, while the log has an order of the account
  without a known end. The error names each order. In a build with `write_ahead_logging`,
  `recover` asks the broker for its end. When that cannot tell, look in TWS, then run the
  new command `rebalancer settle`. It asks about each order, and each answer counts for one
  order only.
- A run reads the open orders before its cash and its positions, so a fill in between is in
  both.
- A successful `kill` did not tell that orders of other programs were still open in the
  account. It cannot cancel them, but it now counts them in the log and gives a warning.
- With client id 0, `kill` failed when an order from TWS without an order id of the API was
  open. IBKR does not let the API cancel it, so `kill` now counts it as one of others. An
  order from TWS that has such an id is one of client 0, and `kill` cancels it.
- On Windows, a part of `kill` took a live process for one that had ended.
- The record of an order now reaches the disk before the order goes out, also in a build
  without `write_ahead_logging`.
- `run` did not write `rebalancer.pid`, so `kill` found nothing. Two runs could also start
  at the same time.
- Trades that close a position had a limit price on the wrong side of the middle price,
  and a limit of 0 when no price was known.
- `recover` and `kill` read prices in the audit log as cents. They are dollars.
- The audit log had an average price of 0 when the broker provided none. It is now `null`.
- `constraints.min_trade_usd` in `target.json` had no effect, and `constraints` accepted
  values without a sense, such as a negative leverage.
- An event that was logged after a line cut off by a crash or a full disk became part of
  that line. Long events of a runner and of `kill` could mix in one line.
- The id of a cron window could change with the Rust version, so a window could run twice.
  It now has a fixed definition. Windows that 0.10.2 completed are still recognised, and
  0.10.2 recognises the windows that this version completed. For that, the log gets one
  `cron_completed` record for each of the two ids.

#### Fixed: risk

- The "Weight allocation" line printed `-0.0%` for an empty side.

#### Before you upgrade the rebalancer

- **Stop the old rebalancer and its scheduler, and check at the broker that no order is
  open.** Version 0.10.2 and older take no lock and write no PID file, so the new `kill`
  cannot find or stop them. Replace the program for `run`, `recover` and `kill` at the same
  time.
- Before you go back to an older broker crate with an audit log of Binance, settle every
  order in it that has no known end. The older version ignores them and could use their
  sequence numbers again.

- The first `run` can stop because of an old order in the audit log. Look at the broker,
  then run `rebalancer settle`.
- The rebalancer 0.10.2 and older never writes `rebalancer.pid`, so a normal upgrade finds
  none. When your own program wrote one there, for example with `write_pid_file`, every start
  and `kill` fail until it is gone. Look at the broker first, cancel what is open there and
  make sure that each order is over, then remove `rebalancer.pid`.
- Before you go back to an older rebalancer, run `rebalancer recover` or `rebalancer settle`
  of this version until each order in the audit log has its end. The older version ignores an
  order without a known end and can send it again.
- Two rebalancers of an older version in one account with one target gave their orders the same
  client order ids, and IBKR does not name the client of a completed order. So `recover` can
  take a cancelled order of the one for an order of the other that has no known end. When you
  used two like that, look up such orders by hand.
- Keep the working directory on a local disk. When the disk refuses to store the name of a
  new file, as some network disks do, `run`, `recover` and `settle` now stop, and `kill` goes
  on. This is no check that the disk keeps files after a power cut. Windows has no such call.
- Give each account its own working directory. Two accounts in one directory can block each
  other (see below).

#### Changed: check your code if

- you start `run` from a scheduler: after an order without a known end, it now fails until
  `recover` or `settle` has ended that order in the log;
- you use more than one configuration in one directory, for example for two accounts: while
  the files of an earlier run are left there, `run`, `recover` and `settle` with another
  account, gateway, client id or audit log fail with exit code 3. The files are left after a
  crash or a forced stop, and while an order of that run has no known end. `recover` or
  `settle` with the configuration of that run removes them, when each of its orders is over;
- you write or copy `rebalancer.pid` yourself: when `rebalancer.pid.scope` is missing or
  cannot be read, `run`, `recover`, `settle` and `kill` fail. Look at the broker, until each
  order of the earlier run is over, then remove both files;
- you call `derive_client_order_id`: it also takes the sender. The client order ids of a run
  now depend on its account, gateway, client id and audit log;
- you call `PidFileGuard::create`: it now also fails while a `rebalancer.pid.scope` is there.
  `PidFileGuard::create_for` is new and takes the configuration;
- you build a `DanglingOrder`: it has the new field `client_order_id`;
- you implement `BrokerGateway`: `open_orders` is new, and `execute_limit_order` has the
  new last argument `stop`;
- you implement `Broker` and use `recover`: `all_open_orders` is new. Without it, `recover`
  ends with an error;
- you match on `OrderState`: `Held` is new. `OrderState::is_live` tells if an order can still
  fill;
- you call `BinanceBroker::update_cached_order_status`: it takes the symbol too. You match on
  `Discrepancy` of Binance: it has the new field `pair`;
- you build a `ForcefulCancelReport`: it has the new fields `orders_of_others` and
  `orders_not_over`. A `DanglingOrder` has the new fields `account` and `client_order_id`, and
  a `RecoveredOrder` has the new field `sent_at`;
- you match on `BrokerError`: `OrderRejected`, `OrderUnconfirmed` and `Stopped` are new. The
  rebalancer has the new `Error::OrderUnconfirmed`;
- you call `BinanceBroker::with_sequence_number`: it is gone, because it had no effect. Give
  the number to `submit_order_with_sequence`;
- you call `BinanceClient::new`: it returns a `Result`. You build an `OrderResponse` of
  Binance: it has the new field `time`;
- you build a `RecoveredState`: it has the new fields `account`, `positions_known` and
  `unclear_orders`;
- you build a `BrokerOrderStatus`: it has the new fields `symbol` and `client_order_id`;
- you call `IbkrClient::execute_limit_order`: it takes the client order id and `stop`;
- you call `ibkr::orders::submit_order`, `execute_limit_order`, `cancel_order` or
  `reconcile_partial_fill`, or `IbkrClient::inner`: they are gone. Use the methods of
  `IbkrClient`;
- you call `risk::check_risk` or `execute_order_with_write_ahead` of the rebalancer: they
  take more arguments;
- you read the exit code of `rebalancer run`: an incomplete run is no longer 0;
- you use a time of these crates, such as `TargetSpec::timestamp`, `AuditEvent::ts` or
  `CachedOrder::submitted_at`: its type is now `time::OffsetDateTime`. The text of the times
  in the audit log of the rebalancer and in client order ids is the same as before. Times in
  the audit log of `BinanceBroker` now end with `Z` instead of `+00:00`. The `timestamp` in
  `target.json` must now follow RFC 3339, such as `2026-02-08T15:30:00Z`. Looser forms, such
  as `2026-02-08 15:30:00 UTC`, are an error;
- you call `fetch_account_summary_with_write_ahead`: it is now
  `fetch_balances_with_write_ahead`.

#### Security

- The rebalancer showed the full account number in the terminal and in its program log. It
  now shows the last four characters. The audit log keeps the full number, because
  `recover` needs it.
- `chrono`, which is no longer maintained (RUSTSEC-2026-0543), is replaced by `time`.

#### Added

- `Broker::find_order` looks up an order by client order id, `BrokerError::order_may_be_live`
  tells if it may still be active, and `IbkrClient::all_open_orders` lists the open orders of
  the whole account. `Broker::open_orders_of_others` lists those that you cannot cancel.
- `run_with_client` runs a rebalance with your own broker and confirmation.

## [0.20.0] - 2026-12-25

- **Correction, 2026-12-28:** the Python package 0.20.0 contains the old `IbkrBroker`, with known faults in its order handling. Do not send orders with it. Use 0.20.1.

- Only `nanobook` and the Python package get a new version. The published `nanobook-broker` 0.10.1, `nanobook-risk` 0.8.1 and `nanobook-rebalancer` 0.10.2 still need `nanobook` 0.19, and their types do not match the types of `nanobook` 0.20. If you use one of these crates from crates.io, stay on `nanobook` 0.19 until they get a new version.

- Made the order book, the backtest engine and the rolling metrics faster, with the same results. An order ID now is an index into pages of orders, with a hash map for IDs that lie far apart, the backtest indexes its prices once per bar, and rolling windows are computed eight at a time. The largest gains are in long sessions and in backtests with many symbols. On the measured machine, a long session is about 3.7 times faster. A small rebalance through the order book became 5 % slower, and to change or cancel an order in a book with 100 price levels takes 1 to 3 % longer. Cloning a book can take longer: up to about ten times when the order IDs lie 2 to 300 apart, and up to 2.8 times with consecutive IDs at 10,000 to 100,000 orders. With wide gaps between the IDs, a book with 1,000 or more orders needs at most 2.7 times the memory of before in our measurements. A book with about 100 orders can need up to 7.4 times the memory, because a page has a fixed size.
- Fixed matching that could run for ever after a caller stored orders under its own IDs with `add_order`. A generated ID could equal a stored one, and a finished order then replaced the resting order. Generated IDs now continue after the largest stored ID, and matching removes a resting entry that can no longer trade. An order stored without quantity ends as cancelled and does not enter a price level. `next_order_id` panics when no larger ID is left; before, the counter could wrap to 0.
- Corrected `deflated_sharpe` (Rust) and `py_deflated_sharpe` (Python) to follow Bailey and López de Prado (2014). **The signature changes:** both now also take the number of returns and the variance of the Sharpe ratios across the trials. With one trial the result is the probabilistic Sharpe ratio against zero, not the raw Sharpe ratio.
- Improved the normal distribution used by `deflated_sharpe`: its error falls from about 1e-7 to below 1e-12.
- Fixed modified orders losing their owner and failing self-trade prevention; trades from modification now update the last trade price and trigger stop orders.
- Recorded owned limit submissions and self-trade policy changes as new event kinds so replay reproduces live trades. Existing ownerless logs still load unchanged. A log that contains the new kinds does not load in 0.19.3 or older. Exhaustive matches on `Event` must handle `SubmitLimitWithOwner` and `SetStpPolicy`.
- Fixed an overflow in trailing stops when the price change does not fit in `i64`; the change now saturates.
- Fixed the ITCH parser reading the symbol of a Stock Directory message from the wrong bytes: it returned part of the tracking number and the timestamp instead of the symbol. A message too short to hold the symbol is now an error.
- Fixed `Symbol` deserialization from readers while preserving the eight-byte length error.

- Removed the unsafe UTF-8 skip in `Symbol::as_str` and forbade unsafe code in the workspace.

- The published crate now holds only the sources, tests, benchmarks, Rust examples and user documents. The repository keeps the rest.
- The examples in the documentation of `persistence`, `portfolio::strategy`, `portfolio::sweep`, `CostModel` and event replay are now compiled by the tests, and all but the file-writing one also run. The event replay example needs the `event-log` feature.

- Added machine-checked proofs of the matching engine in Lean 4 (`verification/lean/`). Eleven laws of the order book are proved about a Lean model of the engine: book shape, no crossed book, quantity conservation, price-time priority, trade prices, termination, all-or-nothing fill-or-kill, the four self-trade policies, local cancels, the tombstone queue matching plain FIFO lists, and order records matching their status. CI (`.github/workflows/lean.yml`) rebuilds the proofs, restricts them to Lean's three standard axioms, rechecks them with `leanchecker --fresh`, replays the golden corpus in Lean against the recorded Rust trades, and runs both engines on 1000 random event logs. The fixes below came out of this work.

- Moved the developer reference from the README to `docs/reference.md`. The README now leads with the verification and keeps the overview, install, examples, and performance sections.

- Fixed fill-or-kill orders under self-trade prevention. The fill-or-kill check counted the owner's own resting orders, so the order could pass the check and then be stopped by self-trade prevention: it could be partly filled, cancel the owner's resting order without trading, or be stored as cancelled. The check now counts only size the order could trade under its self-trade policy, and a short order is rejected without changing the book. `OrderBook::can_fully_fill` is unchanged; the new `OrderBook::can_fully_fill_under` takes the owner and the policy.

- Fixed cancels that removed the wrong order. After the front of a price queue had filled, or after `compact`, cancelling an order could mark a different order at that price, leaving queued orders that could not match and could stall matching. A partially filled IOC or self-trade-cancelled order now reads as `Cancelled` with no remaining quantity from `get_order` and can no longer be cancelled; `SubmitResult.status` is unchanged.

- Fixed resting quantities whose sum exceeds `u64::MAX`. A level dropped its remaining orders after its total saturated, and sums across levels overflowed, which panicked in debug builds and made fill-or-kill checks wrong in release builds. Level totals are now exact; `total_quantity`, `quantity_at_or_better`, and snapshot totals cap at `u64::MAX`, `BookSnapshot::imbalance` uses exact side sums, and `Trade::vwap` returns `None` when the quantity sum does not fit.

- Added `OrderBook::can_fully_fill_under`, which checks if an order can fill completely under a given owner and self-trade policy.

- Added `reference_price` (unimpacted cents per share) and `reference_notional` (cents at the final filled quantity, using the engine's truncation and i64 clamp) to Rust and Python execution records. Stop references use the current close, including on hold days without rebalance fill bars. Slippage cost is `notional - reference_notional` for buys and `reference_notional - notional` for sells, up to truncation; `cost` remains commission only. The extra calculation runs only when recording is enabled; execution arithmetic and existing outputs are unchanged.

- Added opt-in backtest execution records through Rust's `BacktestBridgeOptions.record_executions` and Python's `record_executions=True`. Results include `initial_cash`, actual `executions` (including stop exits and trimmed buys), and period-close `cash_snapshots`. Quantity is signed raw micro-shares (1 share = 1,000,000; positive buys, negative sells), with Python `side` (`buy`/`sell`); price is effective cents per share; all other monetary fields are cents. Notional truncates toward zero after scaling and clamps to i64; cash fields reflect actual balance changes, including saturation. Ledgers are `None` by default and empty for enabled empty/rejected runs. Existing calls and financial calculations are unchanged. The Python stubs for `backtest_weights` now match the runtime signature.

### Security

- **Dependency updates for RustSec advisories.** `serde_json` 1.0.154 → 1.0.157
  (RUSTSEC-2026-0649, RUSTSEC-2026-0650, RUSTSEC-2026-0659) and `url`
  2.5.8 → 2.5.9 (RUSTSEC-2026-0592) in `Cargo.lock`.
- Updated the Rust and Python dependencies and the pinned versions of the workflow actions. The minimum versions stay at Rust 1.88 and Python 3.11.

## [0.19.3] - 2026-10-31

nanobook and the Python package move from 0.19.2 to 0.19.3, and
nanobook-rebalancer from 0.10.1 to 0.10.2. nanobook-broker and nanobook-risk do
not change and are not republished. The library code and the public API do not
change.

### Security

- **Dependency updates for RustSec advisories.** The lock file now pins
  quinn-proto 0.11.19 (RUSTSEC-2026-0338 to RUSTSEC-2026-0342), rustls 0.23.46
  (RUSTSEC-2026-0346 to RUSTSEC-2026-0349), rustls-webpki 0.103.16
  (RUSTSEC-2026-0382), webpki-root-certs 1.0.11 (RUSTSEC-2026-0383), ctutils
  0.4.7 (RUSTSEC-2026-0385) and tokio 1.54.1 (RUSTSEC-2026-0386). The Python
  wheels and the default builds of the crates do not contain these packages.
  Only nanobook-broker built with the `binance` feature uses them. Users of that
  feature get the fixed versions when they update their own lock file.

### Fixed

- **Windows timing in the nanobook-rebalancer tests.**
  `test_recovery_time_realistic_order_counts` timed the writing of its audit
  log together with the recovery. It now times only the recovery. The limit is
  unchanged.

## [0.19.2] - 2026-10-12

nanobook and the Python package move from 0.19.1 to 0.19.2, nanobook-risk from
0.8.0 to 0.8.1, and nanobook-rebalancer from 0.10.0 to 0.10.1. nanobook-broker
does not change and is not republished. The library code and the public API do
not change.

### Added

- **READMEs for nanobook-risk and nanobook-rebalancer.** `risk/README.md` and
  `rebalancer/README.md` describe each crate and carry the disclaimer of the
  main README. The crates.io pages of both crates showed only the one-line
  package description and no disclaimer; they show the READMEs from this
  release on.

### Fixed

- **Install snippets in the README.** Three snippets in `README.md` still said
  `nanobook = "0.10.0"`. They now say `nanobook = "0.19"`, and the crates.io
  page shows the new lines.
- **`test_recovery_time_typical_scenarios` timed the file setup.** The timer
  started before the test wrote its temporary audit log, so the 1 s limit also
  covered the file writes. A Windows CI runner took 1.55 s. The timer now starts
  just before `reconstruct_state`, and the 1 s limit is unchanged.
- **Changelog gaps.** The changelog had no section for 0.15.2 and no compare
  links for 0.18.1 and 0.19.0. It now has both.

## [0.19.1] - 2026-10-10

nanobook-broker moves from 0.10.0 to 0.10.1 and the Python package from 0.19.0
to 0.19.1. nanobook-risk and nanobook-rebalancer do not change and are not
republished.

### Added

- **Disclaimer on the broker and Python package pages.** `broker/README.md`
  and `python/README.md` now carry the disclaimer that the main README gained
  in 0.19.0: no warranty, not financial advice, not a broker, and the broker
  adapters and the rebalancer send real orders at the user's own risk. The
  crates.io page of nanobook-broker and the PyPI page of nanobook show it from
  this release on. The code and the public API do not change.

## [0.19.0] - 2026-10-09

The member crates move with the core because they depend on nanobook 0.19:
nanobook-broker 0.9.0 to 0.10.0, nanobook-risk 0.7.0 to 0.8.0,
nanobook-rebalancer 0.9.0 to 0.10.0.

### Added

- **Panel indicators over a time-by-name close array.** `sma`, `ema`, `rsi`,
  `macd`, `bbands` and `atr` compute every name of a row-major panel in one
  call; the `*_by_column` variants walk one name at a time. The Python binding
  exposes the `py_*_panel` functions and the `sma_panel` and `ema_panel`
  wrappers. Tests check each panel column against the one-dimensional
  indicator.
- **License text in every published package.** nanobook-broker,
  nanobook-risk and nanobook-rebalancer now ship `LICENSE`, and the Python
  wheel records `License-File: LICENSE`. Earlier releases of those packages
  carried only the SPDX identifier.
- README: a Disclaimer section. nanobook is not financial advice and not a
  broker; live orders are at the user's own risk.

### Security

- **`rustls` 0.23.42 → 0.23.45** (RUSTSEC-2026-0285, TLS 1.3 handshake
  messages accepted across encryption levels), with `aws-lc-rs` 1.18.1,
  `aws-lc-sys` 0.45.0 and `rustls-webpki` 0.103.15. `chacha20` moves from the
  yanked 0.10.1 to 0.10.2. This changes the lock file, so it reaches the Python
  wheels and release binaries; crates.io users resolve their own versions.

## [0.18.1] - 2026-09-17

### Fixed

- **`py_backtest_weights` raises when a still-open lot has no positive fill or
  close price.** It no longer records a −100% week and then drops later
  returns. A true zero-equity bar still emits one return per period.

## [0.18.0] - 2026-09-05

The member crates move with the core because they now depend on nanobook 0.18
and its fractional `Position.quantity`: nanobook-broker 0.8.1 to 0.9.0,
nanobook-risk 0.6.4 to 0.7.0, nanobook-rebalancer 0.8.4 to 0.9.0. Their
published predecessors still pin nanobook 0.17.

**Breaking (nanobook 0.17.2 → 0.18.0):**

- `Position.quantity` is `Shares`, not `i64`.
- The Python `Position.quantity` getter returns a float.
- `backtest_weights_with_options` takes new optional fields on
  `BacktestBridgeOptions`; existing calls keep compiling, and every new default
  is a strict no-op.

### Added

- **Optional `fill_schedule` on `backtest_weights` / `py_backtest_weights`.**
  Callers that decide on a coarse calendar (monthly rebalances) but want to
  fill on the real next trading bar can pass a parallel bar schedule. When
  supplied, `NextBarOpen` / `NextBarTypical` read `fill_schedule[i]` instead
  of `price_schedule[i+1]`; an empty entry means no fill for that period.
  When omitted, behaviour is unchanged. `SignalBarClose` ignores it.

### Changed

- **BREAKING: position quantities are fractional.** `Position.quantity` becomes
  `Shares`, a newtype over `i64` counting micro-shares (1e-6), and `Portfolio`
  gains `quantity_step` in the same unit — `1_000_000` for whole shares
  (default), `1_000` for 0.001, `1` for effectively continuous. Whole shares
  were not a rounding detail at small size: $1,000 spread over 20 names priced
  near $219 rounds every target to zero and the portfolio holds nothing. A
  newtype rather than an alias so the compiler flags every call site instead of
  letting them silently mean something 1e6 different; fixed point rather than
  `f64` so results stay reproducible regardless of summation order. `notional`
  goes through `i128` before narrowing, since micro-shares of a large position
  exceed `i64`. The order book is untouched — `Quantity = u64` still drives
  matching, because a limit order book matches whole lots.
- **BREAKING (Python): `Position.quantity` returns a float.** It called
  `Shares::whole()`, so a position of 0.4 shares reported 0 and was invisible
  from Python. `quantity_micro` gives the exact integer and `quantity_whole`
  the old truncated value.
- **The monthly value budget is an exact cap, not an approximation.** Each
  order was tightened against the budget remaining at the *start* of a period,
  so every order looked compliant alone while the period overspent — three
  positions each fitting under a $20,000 budget spent $30,000 of it. It is now
  a running sum over the priority-sorted orders. This matters because
  transaction volume relative to portfolio size is a criterion that can
  reclassify a private investor as a professional trader for tax, and a cap
  that can be exceeded by half again is not a cap.
- **CI now lints the whole workspace.** `cargo clippy` ran without
  `--workspace`, so only the root crate was checked and broker, risk and
  rebalancer accumulated 141 unchecked findings. Clearing them was mostly
  mechanical: 46 were the `100_00` = $100.00 digit-grouping convention, which
  the root crate had declared crate-wide but the other two had not — now set
  once per crate in `[lints.clippy]`, which reaches integration tests as well
  (each file under `tests/` is its own crate root, so a `lib.rs` attribute
  cannot). Another 38 were machine-applied by `cargo clippy --fix`. The
  remainder were dead-code warnings on shared test mocks: `mock_binance.rs`
  and `mock_tws.rs` are each pulled into four test binaries, so a method one
  binary drives looks dead to the other three.
- **Public API baselines regenerated** (`docs/public-api/`) — they were eight
  releases out of date. Nothing was removed; the growth is `scenarios` and
  `indicators` arriving in v0.17.0, plus a rendering change in newer
  `cargo-public-api`. Regeneration is now a step in `RELEASING.md`, and
  `docs/public-api/README.md` records the tool version, since the output
  format is not stable across releases of it.
- **`rebalancer kill` states plainly that it does nothing on Windows.** It
  already refused there, but with a bare "not fully supported"; it now names
  the manual steps (`taskkill`, then cancel open orders at the broker) so an
  operator is not left assuming an emergency stop happened.
  `docs/operations/kill-switch.md` marks live execution on Windows unsupported.
- **`ibapi` major bumps are now ignored by dependabot**, with the reasoning in
  `.github/dependabot.yml`. 3.x removes the arm that detects IBKR disconnects
  mid-execution; it needs its own change driven by the mock-TWS drills rather
  than arriving as a weekly PR. Minor and patch bumps still come through.

### Fixed

- **Buys never spend cash the account does not have.** `execute_fill` deducted
  an unaffordable buy with `saturating_sub`, so cash went negative and the
  portfolio held more than its equity — leverage financed by an overdraft no
  broker extends. On a $1,000 account (10 equal-weight names, US-equities-tiered
  costs) that stabilised around cash −$5.30 / invested 100.55%. Buys are now
  truncated to the largest `quantity_step` multiple whose notional plus
  `CostModel::compute_cost` fits in cash; a quantity that snaps to zero is
  skipped entirely (no zero-notional fill that would still charge
  `min_commission`). Sell quantities are never reduced, but a sell whose
  `min_commission` exceeds cash plus proceeds is skipped whole — reducing it
  would only make the floor worse. The buy-side trim is observable through
  `trimmed_fill_count` and `trimmed_shortfall_cents` so the portfolio cannot
  quietly diverge from the strategy with nothing recording why. Additive
  accessors only — `new`, `with_quantity_step`, `rebalance_simple`, and the
  `execute_fill` call sites keep their signatures.
### Added

- **Execution constraints on `Portfolio`, as parameters rather than policy:**
  `no_trade_band_bps` (leave a position alone until it is off target by more
  than this), `min_order_value` (never place an order below this notional),
  `max_trades_per_rebalance`, `max_order_value` (truncates the order rather
  than dropping it, the way a desk works a large order down) and
  `max_rebalance_notional`. Which values are right depends on the account and
  the venue, so they are something to sweep or solve for, not to hardcode.

  These exist because of what fractional shares uncovered. A portfolio with
  *constant* target weights and *flat* prices placed 360 orders across 36
  rebalances of 10 positions; the correct answer is 10, the initial buy. The
  loop is driven by commission itself — a rebalance pays commission, equity
  falls, every target value falls with it, so next period every position reads
  as marginally over target and gets corrected, which costs more commission.
  Whole-share rounding used to mask this as an accidental no-trade band. A band
  of one basis point brings it back to 10 orders, which is the measure of how
  little those other 350 were correcting.

  Defaults (`0`, `0.0`, `None`) are a strict no-op and reproduce the previous
  behaviour exactly. When a cap binds, the surviving orders are those furthest
  from target with ties broken by symbol, so the result never depends on hash
  iteration order.
- **Windowed trade budgets on the backtest bridge:** `max_trades_per_day`,
  `max_trades_per_month`, `max_traded_value_per_month`. They live in the bridge
  because `Portfolio` has no concept of dates and does not gain one. The bridge
  has no dates either, so the caller supplies `period_day_ordinal` and
  `period_month_ordinal` — plain monotonic integers. That keeps a calendar
  library out of this crate, since the only questions asked are "same day?" and
  "same month?", and it makes 24/7 venues fall out for free: several periods
  sharing a day ordinal simply share the daily budget. A budget is **inert**
  unless both the budget and its ordinal array are supplied — a cap can never
  be enforced against a calendar the caller did not provide, so absent ordinals
  fail open to no constraint rather than to a guessed one. Mismatched ordinal
  length is an error, not a silent truncation.
- **`last_rebalance_order_count` and `last_rebalance_notional`** report what a
  rebalance actually executed, after every filter. Additive accessors rather
  than a changed `rebalance_simple` signature, which is published API.
- **`quantity_step` is settable from Python**, so fractional sizing is
  reachable through the bindings; `Position` also exposes `quantity_micro`
  (exact) and `quantity_whole` (truncated).
- **Frozen reference test for the native ChaCha20 Monte Carlo path**
  (`native_mc_matches_frozen_reference`). The existing reproducibility test
  compares two runs inside one build, so it passes whether or not an RNG
  upgrade moves the stream — the `rand` 0.8 → 0.10 bump in 0.17.1 had to be
  checked by hand. The comparison is relative to 1e-12 rather than bitwise,
  because the terminal math goes through `exp`/`ln` whose last ulp is
  libm-dependent across platforms; any real stream change moves the numbers by
  whole percent.

## [0.17.2] - 2026-07-26 - Release-gate fix

0.17.1 reached PyPI and the GitHub release but never reached crates.io: the
publish gate ran the workspace test suite and one test failed on the runner.
This release carries the same contents as 0.17.1 plus the fix, and is the
version to use. Crate versions: `nanobook` 0.17.2, `nanobook-broker` 0.8.1,
`nanobook-risk` 0.6.4, `nanobook-rebalancer` 0.8.4.

### Changed

- **MSRV raised from 1.86 to 1.88** across all four crates. The 1.86 claim was
  already false for `nanobook-broker`, `nanobook-risk` and
  `nanobook-rebalancer`: the 0.17.1 dependency sweep pulled `time` to 0.3.54
  (via `ibapi` and `tracing-appender`), which requires 1.88. Declaring 1.88
  everywhere keeps one number across the workspace. Cargo's resolver is
  MSRV-aware, so a consumer on an older toolchain resolves to an earlier
  version rather than failing to build.
- Nested `if let` blocks in `level`, `price_levels`, `stop`, `exchange`,
  `backtest_bridge` and two examples are now let-chains, which 1.88 permits.
  Machine-applied and semantically identical; the suite is unchanged at 1134
  passing.

### Fixed

- **`nanobook-rebalancer` did not compile on Windows.** The `#[cfg(windows)]`
  arm of the kill switch opened with `use windows::Win32::System::Console::…`
  for symbols it never referenced, and the `windows` crate was never declared
  as a dependency. The import is removed; the arm already returned "Kill
  switch not fully supported on Windows yet" unconditionally, so behaviour is
  unchanged. Every published version of this crate has been broken on Windows.
- **`test_reconciliation_blocks_submission` no longer calls the live Binance
  API.** It opened a real connection as setup, so it failed with
  `451 Unavailable For Legal Reasons` on runners in regions Binance
  restricts. `submit_order` checks the reconciliation flag before it requires
  a client, so the connection was never needed for the assertion; the test
  still fails if that check order is ever reversed.
- **CI ran `cargo test --all-features` without `--workspace`**, so it only
  ever tested the root crate — the broker, risk and rebalancer suites were
  invisible to it apart from three explicitly-named failure-injection drills.
  That is why a test making live network calls survived unnoticed. The test
  job now runs the whole workspace.

## [0.17.1] - 2026-07-26 - Dependency sweep and MSRV 1.86

**Superseded by 0.17.2.** Published to PyPI and GitHub releases only; the
crates.io publish did not run. See 0.17.2 for the reason.

A maintenance release. No public API changed in any crate, and no numerical
output moved. The one behavioural change is the TLS trust store used by the
optional Binance HTTPS client, which is why `nanobook-broker` takes a minor
bump while everything else is a patch.

**Breaking (nanobook-broker 0.7.2 → 0.8.0):**

- **The `rustls` TLS backend now uses the OS trust store, not a bundled one.**
  `reqwest` 0.13 renamed its `rustls-tls` feature to `rustls` and changed what
  it pulls in: `rustls-platform-verifier` (system trust anchors) and `aws-lc-rs`
  replace the previously vendored `webpki-roots` and `ring`. The
  `nanobook-broker` feature names (`rustls`, `native-tls`) are unchanged, so no
  manifest edit is needed — but a minimal container image that ships no CA
  bundle will now fail the TLS handshake to Binance where it previously
  succeeded. Install `ca-certificates`, or select `native-tls` instead. Only
  affects builds with the `binance` feature enabled; `nanobook-risk` and
  `nanobook-rebalancer` do not enable it.

### Changed

- **MSRV raised from 1.85 to 1.86.** `criterion` 0.8 requires rustc 1.86, and
  holding the benchmark harness three majors back to preserve 1.85 was the worse
  trade. The library itself uses no 1.86-only features, so this is a floor
  change rather than a code change; let-chains still need 1.88 and remain
  written out longhand. Cargo's resolver has been MSRV-aware since 1.84, so a
  toolchain still on 1.85 resolves to 0.17.0 rather than failing to build.
- **Dependencies brought current** — GitHub Actions: `checkout` 7.0.1,
  `setup-python` 7.0.0, `setup-uv` 9.0.0, `action-gh-release` 3.0.2,
  `gh-action-pypi-publish` 1.14.1. Cargo: `serde` 1.0.229, `criterion` 0.8,
  `toml` 1.1, `dialoguer` 0.12, `nix` 0.31, `signal-hook` 0.4,
  `tokio-tungstenite` 0.30, `reqwest` 0.13, and `sha2` 0.11 with `hmac` 0.13
  (the digest 0.11 generation — `new_from_slice` moved from `Mac` to
  `KeyInit`). Binance request signing is unchanged; the known-signature vector
  still matches.
- **`rand` 0.8 → 0.10** (with `rand_chacha` 0.3 → 0.10 and `rand_distr` 0.4 →
  0.6). The only affected call site is the `seed=None` helper in
  `scenarios`; seeded Monte Carlo output was compared before and after the
  upgrade for a fixed seed and is bit-identical to 17 significant digits.
- **Patch versions**: `nanobook` and `nanobook-python` to 0.17.1,
  `nanobook-risk` to 0.6.3, `nanobook-rebalancer` to 0.8.3. `ibapi` stays on
  the 2.x line deliberately; the 3.x migration changes disconnect-detection
  semantics in live order placement and is scoped as its own change.

## [0.17.0] - 2026-07-25 - TA-Lib indicators + Monte Carlo scenarios

### Added

- **Technical-analysis indicators (TA-Lib parity)** — 25 curated indicators implemented in
  pure Rust with golden parity against pinned TA-Lib outputs: trend and momentum (`rsi`,
  `macd`, `stoch`, `stochf`, `stochrsi`, `willr`, `cci`, `roc`, `rocp`, `rocr`, `mom`,
  `ultosc`), the directional family (`adx`, `dx`, `plus_di`, `minus_di`), volatility (`atr`,
  `natr`, `trange`, `bbands`), and volume (`obv`, `ad`, `adosc`). Wilder smoothing for the
  RSI/ATR/ADX family and population standard deviation for Bollinger bands. A JSON indicator
  registry drives golden generation alongside the Rust and Python parity tests, and
  `list_supported()` exposes the contract (`has_parity` marks golden-backed entries). No
  runtime dependency on the TA-Lib C library; the remaining functions are classified and
  explicitly deferred in `docs/ta-lib-full-coverage-matrix.md`. See
  `docs/adr/0005-ta-indicators-scope.md`.

- **Native ChaCha20 Monte Carlo hot path** — the default Python `monte_carlo_stock_valuation`
  now draws with native Rust ChaCha20 and no NumPy RNG round-trip; the NumPy-bridge path is
  retained as `monte_carlo_stock_valuation_parity` for frozen audit and CI. Terminal prices
  return zero-copy as a NumPy array, and runs of 50k paths or more parallelise. See
  `docs/adr/0007-scenarios-chacha20-hot-path.md`.

- **Rust Monte Carlo scenarios** — Core terminal valuation (simple GBM and advanced
  multi-driver) lives in `src/scenarios.rs` behind the `scenarios` feature. The
  Python extension draws with NumPy PCG64 and runs math/stats in Rust for frozen
  parity (`rel_tol=1e-9`). A native ChaCha20 Rust API is available for Rust-only
  callers. Pure-Python fallback remains for `random.Random` seeds and no-numpy
  environments. See `docs/adr/0006-scenarios-rust-port-rng.md`.

- **Pure-Python Monte Carlo scenarios** — `nanobook.scenarios` exposes
  `monte_carlo_stock_valuation`, `MonteCarloResult`, and helpers with stdlib-only
  runtime (optional numpy acceleration when installed). Includes frozen numpy parity
  fixtures, hypothesis property tests, and an e2e path into `backtest_weights`.
  See `python/examples/scenario_backtest.py`.

- **IBKR resting STOP / STOP_LIMIT orders** — `IbkrBroker.submit_order` accepts a
  new optional `stop_price_cents` and routes `order_type="stop"` / `"stop_limit"`
  through ibapi's `stop` / `stop_limit` order builders (`aux_price` = stop trigger,
  `limit_price` = limit for stop-limit). Previously only market/limit were encodable.
  Additive and backward-compatible: existing market/limit calls are unchanged and the
  new parameter is last and optional. Enables broker-resting protective stops.

### Security

- **Dependency advisories cleared** — upgraded `pyo3` and `numpy` 0.27 → 0.29
  (RUSTSEC-2026-0176, out-of-bounds read in `PyList`/`PyTuple` `nth`/`nth_back`;
  RUSTSEC-2026-0177, missing `Sync` bound on `PyCFunction::new_closure`); bumped
  `quinn-proto` to 0.11.16 (RUSTSEC-2026-0185, remote memory exhaustion) and
  `crossbeam-epoch` to 0.9.20 (RUSTSEC-2026-0204, invalid pointer dereference).
  The pyo3 bump adds explicit `from_py_object` opt-in to the `Clone`-deriving
  `#[pyclass]` types; behaviour is unchanged. Also cleared the two remaining
  unsoundness advisories by bumping `anyhow` to 1.0.104 (RUSTSEC-2026-0190,
  `Error::downcast_mut`) and `memmap2` to 0.9.11 (RUSTSEC-2026-0186, unchecked
  pointer offset). `cargo audit` and `cargo deny check` are both clean.

### Fixed

- **Python `__version__` drift** — the binding hardcoded `0.9.1` while the wheel
  shipped as `0.16.2`. It is now taken from the crate manifest via
  `env!("CARGO_PKG_VERSION")`, and `test_version` asserts it against the
  installed distribution metadata so the two cannot diverge again.
- **CI toolchain and lints** — pinned `dtolnay/rust-toolchain` to the known-good
  stable SHA, applied `cargo fmt --all`, and resolved `clippy -D warnings`
  (manual memcpy, range/counter loops) in the indicators module. Bumped the
  pinned GitHub Actions (setup-python, upload-artifact, setup-uv, codecov).

## [0.16.2] - 2026-06-11 - MSRV fix + repository metadata

Patch release. No behavior changes.

### Fixed

- **MSRV regression**: v0.16.1 did not compile on Rust 1.85 despite
  declaring `rust-version = "1.85"` — `src/backtest_bridge.rs` used a
  let-chain, stabilized only in Rust 1.88. Rewritten as nested `if let`.
- `examples/itch-replay/download.sh` failed on a fresh checkout (resolved
  the `data/` path by `cd`-ing into it before creating it).

### Changed

- Repository moved to the BoringQuantSystems organization; all
  `repository`/`homepage` metadata and links updated.
- CI: GitHub Actions pinned to commit SHAs, Dependabot enabled for
  actions, `ocaml/setup-ocaml` bumped to v3, uv smoke jobs create a venv
  before installing dependencies.

## [0.16.1] - 2026-05-20 - Position arithmetic overflow fix

Patch release. Replaces bare integer arithmetic in `Position` with
saturating variants, matching the pattern already used in
`Portfolio::execute_fill`. Found by `fuzz_execute_fill` (added in v0.16.0
as part of the property-based testing pass after the v0.16.0 ship).

### Fixed

- **`Position::market_value` overflow** (`src/portfolio/position.rs:95`):
  `self.quantity * price` previously panicked on `i64` overflow.
  Replaced with `saturating_mul`. Reachable via the public
  `Portfolio::rebalance_simple` API; crash artifact preserved at
  `fuzz/artifacts/fuzz_execute_fill/crash-330fb9097052e84d78571d06b840334680573582`.
- **`Position::unrealized_pnl` overflow** (`position.rs:104`): same root
  cause; both the subtraction and multiplication now saturate.
- **`Position::apply_fill` overflow** (lines 55, 58, 69, 80, 87): all
  intermediate products/sums switched to saturating variants. Real-world
  trigger requires extreme quantity × price products; bug was latent
  pre-v0.16.0 but only surfaced after the fuzz harness was added.
- **`Portfolio::total_equity_from_price_map` overflow** (`src/portfolio/mod.rs:430-435`):
  bare `.sum()` over `pos.market_value(price)` and bare `self.cash + position_value`
  could panic when many large positions accumulated. Replaced with `saturating_*`.
  Found by `fuzz_execute_fill` re-run after the position.rs fix landed (crash artifact
  `crash-6bafbd4544cfff56e4ac3e2d68e18ebeecf6c2d7`).
- **`Portfolio::rebalance_simple` arithmetic** (`src/portfolio/mod.rs:238, 285, 346, 385`):
  defensive `saturating_*` replacements at five other i64 arithmetic sites in
  the rebalance / equity / price-mid paths. Each was a latent overflow risk
  reachable through the public API under extreme inputs.
- **`Portfolio::snapshot` `total_realized_pnl` overflow** (`src/portfolio/mod.rs:397`)
  [Inference]: bare `.sum()` over `pos.realized_pnl` fields — same pattern as the
  `total_equity_from_price_map` bug; replaced with `saturating_add` fold. Not in the
  original fuzz crash path but reachable from the same extreme-input scenarios.

### Added

- **`tests/regression_position_overflow.rs`**: integration tests that
  assert each previously-crashing input sequence now returns a saturated
  i64 instead of panicking. Replays the libfuzzer crash artifact by hand.

## [0.16.0] - 2026-05-19 - Backtest fill realism

Breaking-change release driven by an audit of the portfolio backtester (`nanotrade/docs/audit/2026-05-19-nanobook-fill-model.md`). The Python binding `backtest_weights` is replaced in-place per ADR-0004; the only Python caller is nanotrade, which bumps to 0.6.0 in lockstep.

### Added

- **`BarPrices` struct** (`src/backtest_bridge.rs`): `{ open, high, low, close: i64 }` replaces the single-price `i64` previously used in `price_schedule`. Enables fill policies that need bars other than close. See `docs/adr/0001-backtest-bar-prices.md`.
- **`FillPolicy` enum** (`src/backtest_bridge.rs`): `SignalBarClose` (parity / true MoC), `NextBarOpen` (default — realistic EOD fill), `NextBarTypical` ((H+L+C)/3 of t+1). Final-bar rebalances under `NextBarOpen`/`NextBarTypical` are skipped with a returned diagnostic rather than silently falling back. See `docs/adr/0002-fill-policy.md`.
- **`BacktestBridgeResult.skipped_rebalances: Vec<usize>`**: indices in the schedule that the simulator could not fill (e.g. last-bar `NextBarOpen` with no `t+1`). Empty when nothing was skipped.
- **Decision records**: `docs/adr/0001-backtest-bar-prices.md`, `0002-fill-policy.md`, `0003-cost-model-semantics.md`, `0004-binding-breaking-change.md`.
- **Test coverage**: parity test (`signal_bar_close_parity_with_degenerate_ohlc`), fill-policy proofs (`next_bar_open_fills_at_open_t_plus_1`, `next_bar_typical_fill_price_is_hlc3`), last-bar edge case (`last_bar_skip_with_next_bar_open`), CostModel parity (`parity_no_slippage_matches_old_formula`), and matching Python tests in `python/tests/test_fill_policy.py`.

### Changed

- **BREAKING: `CostModel` struct** (`src/portfolio/cost_model.rs`): three fields with corrected types and semantics.
  - `commission_bps: f64` (was `u32`) — fractional bps allowed; commission billed as cash charge subject to `min_commission` floor.
  - `slippage_bps: f64` (was `u32`) — now applied as **price impact** in `Portfolio::execute_fill` (fill price adjusted before recording the position), no longer collapsed into the cash charge.
  - `min_commission: i64` (renamed from `min_trade_fee`) — floor on commission, preserves the prior `max()` semantics with an unambiguous name.
- **BREAKING: Python binding `backtest_weights`** (`python/src/backtest_bridge.rs`): replaces `cost_bps: u32` with `cost_model: CostModel`; adds `fill_policy: FillPolicy`; changes `price_schedule` element type from `(str, i64)` to `(str, BarPrices)`. Returned dict gains `skipped_rebalances`.
- **`compute_cost` formula**: `max(|notional| * commission_bps / 10_000, min_commission)`. Slippage is no longer summed in; it lives in `execute_fill`.

### Fixed

- **Slippage attribution**: Previously, slippage was deducted from cash alongside commission, leaving per-position cost basis unchanged. After this release, position cost basis reflects slippage (matching TradingView's `strategy(slippage=N)` semantics and live broker microstructure).
- **Hardwired `slippage_bps=0`, `min_trade_fee=0` in Python binding**: the old `backtest_weights` PyFunction silently zeroed two `CostModel` fields. Half-implemented feature now fully exposed.

### Migration

- nanotrade 0.6.0 bumps the `nanobook` pin to `>=0.16,<0.17` and rewrites `calc/nb_backtest.py:run_backtest_nb` to call the new binding. No other Python callers exist.

## [0.15.2] - 2026-05-18 - Public documentation

Documentation-only tag. The `v0.15.2` and `v0.15.1` tags point to the same
commit (`1d559f2`), and the package versions in that commit are 0.15.1. No 0.15.2
package exists on crates.io or PyPI.

### Added

- **Public documentation set**: Versioning policy, ubiquitous language, event-log schema, API-surface audit, public API baselines, oracle design, ITCH replay learnings, portfolio parity learnings, and unsafe-code audit summary.
- **Operations documentation index**: `docs/README.md` plus public rebalancer operations docs for write-ahead audit logging, warm restart, graceful shutdown, kill switch, and operations hardening.

### Changed

- **Operations docs**: Public pages under `docs/operations/` replaced the internal phase documents.

## [0.15.1] - 2026-05-17 - Ops Hardening & Optimization

This patch release bundles the post-v0.15 reliability work, Python cleanup, and the simplify/optimization pass across the workspace. It keeps behavior stable while making rebalancer execution safer and several hot paths leaner.

### Added

- **HRP optimizer**: Added a Hierarchical Risk Parity optimizer following López de Prado 2016, with review follow-ups for critical and lower-priority issues.
- **Portfolio research/reporting APIs**: Added backtest attribution decomposition, standard indicator APIs, walk-forward analysis, drawdown analytics, OHLC realized-volatility estimators, and tear-sheet reporting payloads.
- **Rebalancer production hardening**: Added write-ahead audit checkpoints for orders, positions, quotes, and account/cancel flows; broker-state reconciliation during recovery; feature-flagged rollout support; crash-injection validation; and complete checkpoint coverage fixtures.
- **Operational safety tooling**: Added graceful shutdown, guaranteed/two-phase kill-switch workflows, forceful open-order cancellation, startup validators, tracing spans/log output, and paper-trading preflight/runner/reporting artifacts.

### Changed

- **Patch versions**: Bumped `nanobook` and `nanobook-python` to 0.15.1. Internal workspace crates with code changes are patch-bumped as `nanobook-broker` 0.7.1, `nanobook-risk` 0.6.1, and `nanobook-rebalancer` 0.8.1.
- **Python package metadata**: Brought `python/pyproject.toml` forward to 0.15.1 so Python packaging matches the v0.15 patch line.
- **Live-evidence accounting**: Kept remaining paper-live evidence requirements blocked on real IBKR paper-trading evidence instead of claiming completion prematurely.

### Fixed

- **Complete deprecation cleanup**: Removed Python wrapper functions for `garch_forecast`, `optimize_cvar`, and `optimize_cdar` that were accidentally left in place during the v0.15.0 release. The Rust implementations were removed but the Python wrappers remained, causing runtime failures. Users should use the replacement functions: `garch_ewma_forecast`, `inverse_cvar_weights`, and `inverse_cdar_weights`.
- **Binance and verification cleanup**: Improved Binance client error handling and fixed verification failures around Binance signing tests, backtest stop semantics, formatting, and clippy warnings.
- **Write-ahead recovery edge cases**: Fixed recovery edge cases found during the write-ahead rollout and extended coverage for incomplete intents, retries, broker reconciliation, and audit-log parsing.

### Performance

- **Portfolio price-map reuse**: Reduced redundant portfolio price-map rebuilds and reused one price map per `run_backtest` bar. Criterion evidence improved the portfolio benchmark from roughly 396 µs to 353 µs, then to about 291 µs in the follow-up pass.
- **Workspace simplify/optimization pass**: Simplified or optimized each code area with small commits: broker mock fill status handling, rebalancer quote pricing and symbol collection, risk position-map construction, Python symbol-schedule parsing/profile generation, examples report helpers, sanitizer iteration, and LOB price-map construction.

### Testing

- **Stop loss integration tests**: Added 10 comprehensive integration tests for stop loss functionality, covering ATR-based stops, short position behavior, multiple symbols, config sanitization, position flips, and interactions with rebalancing. Total backtest_bridge tests increased from 8 to 18.
- **Stop loss test cleanup**: Removed 6 low-quality stop-loss tests with ambiguous or incorrect behavior (mixed concerns, unclear validation semantics, implementation detail tests).
- **Release verification**: Current release gate passes `cargo fmt --all -- --check`, `cargo check --workspace --all-features`, `cargo test --workspace --all-features`, `cargo clippy --workspace --all-features -- -W clippy::perf -W clippy::complexity`, and Python byte-compilation for `python/`, `examples/`, and `scripts/`.

## [0.15.0] - 2026-05-13 - Documentation & Infrastructure

This release focuses on documentation completeness, infrastructure hardening, and release process improvements. No new user-facing features — all changes are either documentation, CI improvements, or cleanup of deprecated APIs.

### Removed

- Removed the deprecated `garch_forecast`, `optimize_cvar`, and `optimize_cdar`
  Rust APIs, along with their Python exports. Use `garch_ewma_forecast`,
  `inverse_cvar_weights`, and `inverse_cdar_weights` instead.

### Added

**Documentation:**
- **`docs/staying-0x.md`**: Central argument why nanobook stays pre-1.0, covering solo maintenance constraint, evolving abstractions, learning phase, and fork-at-tag path. Conditions to revisit 1.0: ≥3 maintainers, ≥6 months stable schema, demonstrated users.
- **`SEMVER.md`**: Explicit pre-1.0 versioning policy (0.x means minor versions MAY break), public API scope, breaking change categories, and practical guidance for users.
- **`docs/api-surface-audit.md`**: Comprehensive inventory of all public items across 5 crates, identifying operational items exposed publicly and Python deprecation patterns.
- **`docs/public-api/`**: cargo-public-api baselines for all workspace crates (nanobook, nanobook-broker, nanobook-risk, nanobook-rebalancer, nanobook-python). These are documentation and review aids, not a 1.0 stability contract.
- **Rustdoc examples**: Added rustdoc examples to core APIs (OrderBook, Exchange, Order, Trade, Portfolio, RiskEngine, Broker trait) and broker/risk modules.

**Infrastructure:**
- **`docs/event-log-schema.md`**: Formalized schema versioning policy with breaking change rules, CI requirements, field stability classification, and migration path for schema changes.
- **CI matrix row**: Added Rust 1.85 (MSRV) testing to CI matrix to ensure MSRV compliance.

### Changed

**Breaking (nanobook 0.14.0 → 0.15.0):**
- Removed deprecated v0.9.3 APIs: `garch_forecast`, `optimize_cvar`, `optimize_cdar`

**Breaking (nanobook-broker 0.6.0 → 0.7.0):**
- Audit-driven breaking change to align public API surface with operational needs

**Breaking (nanobook-risk 0.5.0 → 0.6.0):**
- Audit-driven breaking change — first substantive change since v0.10

**Breaking (nanobook-rebalancer 0.7.0 → 0.8.0):**
- Audit-driven breaking change to align public API surface with operational needs

**Breaking (nanobook-python 0.14.0 → 0.15.0):**
- Follows upstream breaking changes from nanobook and workspace crates

### Fixed

- **Python library name collision**: Renamed python library from "nanobook" to "nanobook_python" in python/Cargo.toml to resolve rustdoc documentation collision with the main nanobook crate.

### Implementation Notes

- **Per-crate semver**: This release uses per-crate semantic versioning, not a unified workspace bump. Synchronizing all crates to a single 0.15.0 would be marketing, not semver — risk has had effectively one change in seven releases.
- **No 1.0 tag**: nanobook remains pre-1.0 per docs/staying-0x.md.
- **Public API baselines**: The cargo-public-api baselines in docs/public-api/ are documentation and review aids, not a 1.0 stability contract. During 0.x, breaking changes remain allowed but should be visible in baseline diffs and called out in CHANGELOG.md.

## [0.14.0] - 2026-05-13 - OCaml Oracle

This release adds an OCaml reference implementation of the limit-order-book engine for differential testing against the Rust implementation. The oracle serves dual purposes: (1) detecting wrong-but-consistent bugs that fuzzing misses, and (2) signaling commitment to correctness via dual-language implementation. Both engines produce byte-identical output on a comprehensive golden corpus of 18 LOB edge cases.

### Added

**OCaml Oracle (oracle-ocaml/):**
- **`lib/price.ml`**: Int64 Price.t newtype (cents, matches Rust)
- **`lib/side.ml`**: Side = Buy | Sell
- **`lib/order.ml`**: Order variant with Limit/Market, TIF GTC/IOC/FOK, optional owner, STP policy (Off, CancelNewest, CancelOldest, DecrementAndCancel)
- **`lib/book.ml`**: Sorted association lists for price levels (O(n) insert/remove/find, correctness-focused)
- **`lib/matching.ml`**: Exhaustive pattern matching on every event variant, STP variants explicitly cased, FOK no-match/partial-cross behavior
- **`lib/replay.ml`**: Event replay with JSONL I/O, order lifecycle management
- **`lib/json.ml`**: JSON serialization/deserialization with schema_version support
- **`bin/replay_bin.ml`**: CLI binary for JSONL event log → JSONL trades conversion
- **`test/oracle_ocaml_tests.ml`**: 10 unit tests covering core invariants and order lifecycle
- **`bench/bench.ml`**: Performance benchmarks (throughput, market sweep, large book, cancellation)
- **Golden corpus**: 18 hand-curated LOB edge cases in `test/corpus/` (simple-cross, no-cross, market-order-sweep, fok variants, ioc, fifo, cancels, owner, stp policies, min/max prices)

**Documentation:**
- **`docs/event-log-schema.md`**: Formalized schema with schema_version field (optional), added owner and stp_policy fields, documented STP policy behavior
- **`docs/ocaml-oracle-v0.15-summary.md`**: Comprehensive implementation summary (CLI module loading fix, infinite loop fix, FOK partial-cross bug fix, order owner support, STP policy implementation)
- **`docs/solutions/oracle-design.md`**: Oracle design document explaining dual purpose (technical bug-finding + Jane Street signaling), triage protocol for divergence, and implementation invariants
- **`oracle-ocaml/test/corpus/README.md`**: Test case catalog

**CI:**
- **`.github/workflows/oracle.yml`**: OCaml CI job that installs OCaml 5.4 via opam-installer (cached), builds oracle, runs golden corpus, verifies byte-identical output between Rust and OCaml engines
- **Sanity-check job**: Confirms `cargo add nanobook` does NOT pull OCaml (oracle is CI-only, zero Python-surface change)

### Changed

- **Event-log schema**: Added optional `schema_version` field for future versioning, added `owner` field (optional int) for order ownership, added `stp_policy` field (Off, CancelNewest, CancelOldest, DecrementAndCancel) for self-trade prevention

### Fixed

- **CLI module loading**: Fixed runtime "Unbound module Price" errors by renaming library from `oracle` to `oracle_lib` and adding `(wrapped false)` to lib/dune
- **Infinite loop in matching**: Fixed `Matching.match_order` while loop that ran forever when no liquidity or prices didn't cross (added `continue_matching` flag and 1000-iteration safety limit)
- **FOK partial-cross bug**: Fixed FOK orders allowing partial fills (added `calculate_available_liquidity` to check liquidity before matching)
- **STP CancelNewest terminal state**: Fixed CancelNewest calling `Order.fill` before `Order.cancel` causing terminal state error

### Implementation Notes

- **Independence**: OCaml oracle written from spec only, NOT by reading Rust source
- **Type safety**: OCaml's type system and exhaustive pattern matching prevent entire classes of bugs
- **Minimal dependencies**: Uses stdlib-only (~800 LOC target), no Base/Core
- **CI-only**: OCaml oracle is repo-internal tooling, NOT published to crates.io
- **Python surface unchanged**: Zero Python API changes in this release

## [0.13.0] - 2026-05-13 - Ops Hardening

This release completes the v0.13 ops-hardening program with failure-injection testing for 9 failure modes (F1-F9) covering IBKR and Binance broker adapters, warm-restart recovery, cron idempotency, and kill-switch safety. All failure modes are now validated with end-to-end integration tests and documented operational procedures.

### Added

**Failure Mode Testing (F-series):**
- **F6 (IBKR TWS restart drill)**: Connection state tracking, heartbeat mechanism, exponential backoff reconnect (1s, 2s, 4s, 8s, 16s max, 5 attempts), open orders query via `all_open_orders()`, local order cache, state reconciliation with discrepancy detection (orphan orders, missing orders, status mismatches, position mismatches), reconciliation safety checks blocking submission when discrepancies detected, 30s target for full reconnect+reconcile cycle, 23 integration tests in `broker/tests/ibkr_*.rs`
- **F-bin1 (Binance idempotency proof)**: Order cache with JSON persistence, UUID-based client order ID generation (`nanobook-{16-char-uuid}-{sequence_number}`), duplicate detection based on client_order_id, audit log integration in JSONL format, sequence-based double-fire detection, 37 integration tests in `broker/tests/binance_*.rs`
- **F-bin2 (Binance reconnect drill)**: WebSocket implementation with connection state tracking, heartbeat mechanism (10s default), exponential backoff reconnect, account info query with position/order comparison, REST API fallback with 5s polling interval, connection mode enum (WebSocket, Rest, Auto), 24 integration tests in `broker/tests/binance_*.rs`
- **F9 (process crash mid-rebalance + warm restart)**: Audit-log → state reconstruction protocol in `rebalancer/src/recovery.rs`, `run_recover()` subcommand with reconstructed state output, broker state comparison for discrepancy detection, 5 integration tests in `rebalancer/tests/recovery.rs`
- **F8 (kill switch)**: `--kill` subcommand that cancels all open orders via broker, safety checks (confirmation prompt, dry-run mode), 4 integration tests in `rebalancer/tests/kill.rs`
- **F7 (cron double-fire)**: `--cron-mode` flag with idempotency checks, sequence-based audit log collision detection, 3 integration tests in `rebalancer/tests/cron.rs`
- **F5 (clock skew)**: Clock skew detection between strategy host and exchange via `clock_skew_ms()` in broker adapters, 2 integration tests
- **F4 (stale market data)**: Stale market data detection via timestamp comparison, 2 integration tests
- **F3 (partial fill + disconnect)**: Partial fill handling followed by disconnect simulation, state reconciliation verification, 2 integration tests
- **F2 (cancel reject race)**: Cancel reject handling with fill race detection, 2 integration tests
- **F1 (duplicate order-status callbacks)**: Duplicate callback deduplication, 2 integration tests

**Operational Documentation:**
- **`docs/operations/rebalancer-ops-hardening.md`**: Consolidated learnings from operational failure modes, categorizing existing defenses, newly hardened gaps, and operator takeaways
- **`docs/operations/warm-restart.md`**: Audit-log → state reconstruction protocol with worked examples for operators, documenting what to do after a crash (how to read audit log, confirm position state matches broker view, when to manually intervene)

**CI:**
- **`failure-injection` job**: GitHub Actions job running all failure-injection tests (IBKR F6, Binance F-bin1, Binance F-bin2) on every PR

### Changed

**Breaking (nanobook-rebalancer 0.6.0 → 0.7.0):**
- **`--cron-mode` flag**: New flag for cron-scheduled idempotent execution, adds sequence-based collision detection to prevent double-fire
- **`--kill` subcommand**: New subcommand that cancels all open orders via broker with safety checks (confirmation prompt, dry-run mode)

**Breaking (nanobook-broker 0.5.0 → 0.6.0):**
- **Binance WebSocket**: Added WebSocket connection mode with automatic fallback to REST polling
- **Connection mode enum**: New `ConnectionMode` (WebSocket, Rest, Auto) with `connection_mode` field on `BinanceBroker`
- **REST polling**: Added `poll_account_info()` and `poll_open_orders()` methods with 5s interval enforcement

### Fixed

- **IBKR reconnect logic**: Fixed connection state tracking to properly detect disconnects and trigger reconnect with backoff
- **Binance idempotency**: Fixed duplicate order detection via client_order_id cache and audit log sequence checks
- **State reconciliation**: Fixed discrepancy detection to properly identify orphan orders, missing orders, status mismatches, and position mismatches
- **Clock skew detection**: Fixed timestamp comparison logic to detect skew between strategy host and exchange
- **Stale data detection**: Fixed market data staleness checks with configurable thresholds

### Performance

- **Reconnect target**: IBKR and Binance reconnect drills target 30s for full reconnect+reconcile cycle (measured via integration tests)
- **WebSocket vs REST**: WebSocket mode provides real-time updates; REST fallback ensures reliability when WebSocket unavailable; Auto mode selects best of both
- **Audit log performance**: JSONL audit log with sequence-based collision detection adds minimal overhead to order submission

## [0.12.0] - 2026-05-12 - Backtest + Positioning

This release adds a momentum backtest case study demonstrating nanobook's portfolio simulator with parity validation against vectorbt, and completes the competitive positioning in the README.

### Added

- **`examples/momentum-backtest/report.py`**: HTML report generator with equity curve, drawdown plots, and performance metrics (Sharpe, Sortino, max drawdown)
- **`examples/momentum-backtest/COMPARISON.md`**: Line-by-line comparison of nanobook vs vectorbt covering signal generation, execution models, valuation approaches, and cost modeling
- **`docs/solutions/portfolio-sim-parity-learnings.md`**: Learnings from parity check including snapshot timing, API usage, unit conversion, architectural differences, and cost model implementation differences
- **`examples/momentum-backtest/strategy.py --output`**: JSON export flag for report generation integration
- **`examples/momentum-backtest/vectorbt_parity.py --cost-bps`**: Cost model parity check support with configurable transaction costs (default 5 bps)
- **CI momentum-backtest-smoke job**: GitHub Actions job that runs backtest on cached price data with zero costs for validation

### Changed

- **README competitive positioning**: Competitive table already present and meets v0.12 requirements (honest positioning with strengths/weaknesses)
- **examples/momentum-backtest/requirements.txt**: Added matplotlib>=3.7.0 for report plotting

### Performance

- **Parity validation**: 0.0818% max difference vs vectorbt for 2020-2022-11 (zero cost)
- **Cost model parity**: Expected differences when costs enabled due to fundamentally different cost implementations (nanobook: separate commission per share + slippage per leg; vectorbt: percentage-of-trade-value fees + percentage slippage)
- **Epsilon adjustment**: Parity check epsilon adjusted from 0.1% to 1% for cost-enabled comparisons to account for expected cost model differences
- **Known limitation**: 0.4-2.0% differences for 2022-12+ due to architectural differences (snapshot-based vs continuous valuation)
- **Strategy**: Cross-sectional momentum on S&P 100 (12-month lookback, top/bottom decile, equal-weight, monthly rebalance)

## [0.11.0] - 2026-05-12 - Replay

This release introduces a reproducible ITCH replay harness for measuring end-to-end parsing and order-book update performance on real NASDAQ TotalView-ITCH data. The focus is on honest performance measurement with proper warmup exclusion and full reproducibility documentation.

### Added

- **`examples/itch-replay/` replay harness**: End-to-end ITCH replay example that downloads NASDAQ TotalView-ITCH data, slices to a 1-minute window, runs deterministic replay, and generates performance reports
- **`examples/itch-replay/report.py`**: HTML report generator with latency histograms, message-rate timeline, spread distribution, and book reconstruction snapshots
- **`REPRODUCIBILITY.md`**: Comprehensive reproducibility guide with exact data sources, command sequences, reference environment specifications, measured performance numbers, and verification methodology
- **`docs/solutions/itch-replay-learnings.md`**: First entry in docs/solutions/ capturing learnings from ITCH replay implementation (warmup methodology, JSON corruption handling, performance characteristics)
- **`--warmup N` flag**: Exclude first N events from latency measurements (default N=1000) to avoid warmup inflation in performance numbers
- **`--snapshot-every N` flag**: Gate book snapshot generation to every Nth event (default N=1000) to reduce JSONL output size
- **CI smoke job**: GitHub Actions `examples-smoke` job that downloads ITCH data, runs replay, generates report, and validates output on every push

### Changed

- **README performance section**: Updated with measured end-to-end ITCH replay performance (p50=83ns/p95=125ns/p99=250ns parse, p50=208ns/p95=833ns/p99=3,000ns book-update on Apple M1 Pro, 16GB RAM, N=974,288 events, warmup excluded)
- **README methodology footnotes**: Added footnote ¹ for end-to-end ITCH replay (measured on real data) and footnote ² for kernel microbenchmarks (synthetic) to clearly distinguish measurement methodologies
- **README report path**: Updated from `replay-smoke` to `replay-v2` to reflect the new warmup-aware measurement methodology

### Fixed

- **Null-safety filters in report.py**: Added `isinstance(value, int) and not isinstance(value, bool)` checks to exclude boolean values from latency calculations (Python's `isinstance(True, int)` returns `True`)
- **JSON file corruption**: Documented incomplete JSON line issue on replay interrupt and added atomic file writes as candidate future work

## [0.10.0] - 2026-04-22 - Hardening Release

This release focuses on security hardening, supply-chain
improvements, test-rigor uplift, and honesty in the published
performance claims. No new user-facing features — every change
is either a safety improvement, a defense-in-depth layer, or a
correctness regression test.

**Workspace version bumps:**
- `nanobook` 0.9.3 → 0.10.0
- `nanobook-broker` 0.4.0 → 0.5.0 (breaking: default TLS flip,
  `Trade::notional` signature)
- `nanobook-risk` 0.4.1 → 0.5.0 (breaking: `RiskEngine::new`
  returns `Result`)
- `nanobook-rebalancer` 0.5.0 → 0.6.0 (breaking: audit-path
  sandboxing rejects out-of-workdir configs)

**Scope of work in this release:**
- **N-series (numerical / correctness)**: N1-N19. Welford
  variance, CVaR/Sortino defaults, FOK ghost-id contract, STP
  policy, trace-relative ridge, `periods_per_year` guard,
  `project_simplex` fallibility, `min_variance` convergence
  diagnostics, reference-parity golden fixture, and a
  deny_unknown_fields audit.
- **S-series (security)**: S1-S9. Rustls default, NaN/overflow-
  safe f64 conversions, ITCH `io::Error` in place of `unwrap`,
  checked price × quantity, `RiskEngine::new` fallibility,
  broker parse-or-warn consolidation, PII log demotion +
  `0o600` audit file, audit path sandboxing, zeroize-on-drop
  for broker credentials.
- **I-series (infra / supply chain)**: I1-I3. CI permissions
  lockdown + pinned tool versions, cargo-fuzz harness for
  matching + ITCH, cargo-mutants baseline at 89.76 %.
- **D-series (delivery)**: D0, D1, D2. Pre-tag bench
  comparison, this release commit, README honesty-revise.

For per-item migration notes and detailed rationale, see the
consolidated entries below.

### Changed (Breaking, security)

- **`nanobook-rebalancer` audit path sandboxing (S8)**:
  `AuditLog::open` now refuses to write to a path that
  canonicalizes outside the current working directory.
  `canonicalize` is symlink-aware, so a `./logs → /tmp/shared`
  symlink or a `../elsewhere` traversal is rejected with a new
  `Error::AuditPathOutsideWorkdir { path }` variant. The primary
  defense is against symlink-assisted audit-data exfiltration.
  - `AuditLog::open_in(path, workdir)` is a new variant that
    lets callers specify an explicit workdir (used by tests and
    intended for a future `--workdir` CLI flag).
  - Configs with an absolute `logging.dir` outside CWD will
    error at audit open. Migration: move the audit directory
    under CWD, or use a process-level workdir switch such as
    `cd <config-root> && rebalancer …`.

- **`nanobook_risk::RiskEngine::new` (S5)**: Signature changes
  from `-> Self` (panicking) to `-> Result<Self, RiskError>`.
  The old implementation panicked on invalid config — bad for
  Python callers (kills the interpreter with a stack trace) and
  for any code that loads configs from files. New
  `RiskError::InvalidConfig(String)` carries the offending-field
  message suitable for display to a user. Migration: callers
  with static configs use `.expect("config")`; callers with
  user-supplied configs propagate the error.
  - `rebalancer::check_risk` routes the error into the existing
    `RiskReport` failing-check channel (signature unchanged).
  - `python.RiskEngine.__init__` now raises `ValueError` on
    invalid config instead of panicking the interpreter.

- **`Trade::notional` (S4)**: Signature changes from
  `-> i64` to `-> Result<i64, ValidationError>`. The old method
  silently wrapped on `price.0 * (quantity as i64)` overflow,
  turning a large positive product into a negative `i64` (via
  two's-complement wrap) and propagating a financially-absurd
  value into P&L and risk accounting. The new implementation uses
  `checked_mul`; overflow becomes a new
  `ValidationError::NotionalOverflow { price, quantity }` variant
  that carries the offending operands.
- **`Trade::vwap`**: Signature unchanged (`-> Option<Price>`),
  but the internal notional sum is now checked at both the
  per-trade product and the running-sum stage. Any overflow
  returns `None` instead of wrapping silently.
- **Out of scope for this commit** (flagged for a follow-up S
  item): `src/portfolio/position.rs:95,104` have analogous
  `quantity * price` patterns that are not yet checked.

### Changed (Docs)

- **README performance claim (D2)**: The "120 ns submit /
  8M ops/sec" figures were aspirational — v0.9.3 itself
  measured 131 ns, and v0.10.0 measures ~155 ns after N8's
  self-trade prevention added the `Order::owner` field and
  a per-trade STP branch. The README now reports the measured
  v0.10.0 numbers (~155 ns, ~6M ops/sec) with links to
  `benches/README.md` (methodology) and
  `benches/v0.10-comparison.md` (delta). `cargo doc
  --all-features --no-deps -p nanobook -p nanobook-broker
  -p nanobook-risk -p nanobook-rebalancer` runs clean under
  `-D rustdoc::broken_intra_doc_links`; the python binding
  is excluded because its `nanobook` lib name collides with
  the main crate on docs output — tracked as a follow-up.

### Added

- **`benches/v0.10-comparison.md` (D0)**: Pre-tag benchmark
  delta against the v0.9.3 release commit (`bc4c48f`). Nine
  benchmarks crossed the plan's +5 % regression threshold;
  the largest is `submit_no_match` at +18 %, attributable to
  N8's Order-struct growth (`owner: Option<OrderOwner>`,
  +8 bytes) and the per-trade STP branch in the matcher. The
  README's "120 ns submit" claim was already aspirational in
  v0.9.3 (measured 131 ns then, 155 ns now) — scheduled for
  honesty revision under D2. Six benchmarks showed apparent
  large speedups (30 to 56 %) that the report attributes to
  noisy baseline measurement; flagged for re-bench on a
  quiet machine.

- **`fuzz/mutants-baseline.md` (I3)**: First mutation-testing
  baseline for the matching engine using `cargo-mutants` v27.0.0
  against `src/matching.rs`, `src/exchange.rs`, `src/level.rs`.
  Kill rate **89.76 %** (114 / 127 testable mutants) — clears the
  plan's ≥85 % bar. Six regression tests added this commit closed
  7 of the 20 original survivors; the 13 remaining are all
  accessor-equivalent mutations documented in the baseline
  report. Reproduce with
  `cargo mutants -p nanobook --file <file> --timeout 60
  --jobs 4 --all-features`.

- **`fuzz/` cargo-fuzz harness (I2)**: Two libFuzzer targets in a
  new nightly-only workspace isolated from the main workspace via
  `exclude = ["fuzz"]`.
  - `fuzz_submit` drives a fresh `Exchange` with arbitrary
    `SubmitLimit`, `SubmitMarket`, `Cancel`, and `Modify`
    actions; asserts no panic, book never crossed, and order
    IDs strictly monotonic with submission order (including
    FOK-rejected ghost IDs per N7).
  - `fuzz_itch` drains arbitrary bytes through `ItchParser` up
    to 64 messages per input; asserts the S3 "never panic on
    malformed input" contract under coverage-guided
    exploration.
  - Both targets run clean for 50k iterations each in local
    smoke testing; designed for long local soaks and NOT
    CI-gated. `fuzz/README.md` documents manual invocation.

### Fixed (Security)

- **GitHub Actions hardening (I1)**:
  - `ci.yml` and `release.yml` now declare
    `permissions: contents: read` at workflow scope; jobs that
    need elevated permissions (e.g., `release` needing
    `contents: write`) override at job scope. Least-privilege
    by default, regardless of the org's baseline `GITHUB_TOKEN`
    policy.
  - Tool installs are pinned:
    `cargo install cargo-deny --version 0.19.4 --locked`,
    `cargo install cargo-audit --version 0.22.1 --locked`,
    `cargo install cargo-llvm-cov --version 0.8.5 --locked`.
    Supply-chain attacks via a compromised publisher account
    can no longer slip into CI via a floating version.
  - `release.yml`'s `cargo publish || true` is replaced with a
    version-gated helper that skips only when crates.io already
    reports the current version, and surfaces all other errors
    (network, auth, malformed manifest).
  - `wheels.yml` now declares `attestations: true` on the PyPI
    publish step for readability; the default was already
    `true` under trusted publishing, but making it explicit
    signals intent.

- **`nanobook-broker` credential scrubbing (S9)**:
  `BinanceBroker` and its internal `BinanceClient` now derive
  [`zeroize::ZeroizeOnDrop`](https://docs.rs/zeroize/latest/zeroize/trait.ZeroizeOnDrop.html).
  On drop, the heap bytes backing `api_key` and `secret_key` are
  overwritten with zeros before the allocator can reclaim them,
  closing the post-free memory-inspection window. Replaces the
  ad-hoc `impl Drop` on `BinanceClient` with the idiomatic
  derive. `#[zeroize(skip)]` is applied to non-credential fields
  (reqwest client, base URL, testnet flag, quote asset) — the
  reqwest `Client` has no `Zeroize` impl and holds no secrets.
  - New `broker/README.md` documents the three things
    zeroization does NOT protect against: runtime reads,
    intermediate buffers in crypto libraries, and the PyO3
    `&str → PyString` caveat. Recommends passing credentials
    via environment variables on the Rust side to avoid
    transiting a `PyString` at all.
  - `IbkrClient` is deliberately NOT `ZeroizeOnDrop` — TWS
    authenticates at the socket layer via `(host, port,
    client_id)` and no credentials live in process memory.

- **`nanobook-rebalancer` audit file (S7)**: The JSONL audit
  file is now created with mode `0o600` on Unix (owner
  read/write only), protecting the position / equity / order
  trail from leaks through shared filesystems, misconfigured
  backups, or lax umask defaults. The mode is applied at file
  creation; pre-existing audit files keep their current
  permissions. On Windows, permissions inherit from the parent
  directory and are not restricted — the audit-file doc-comment
  flags this.
- **`nanobook-broker` IBKR logs (S7)**: Equity, cash,
  buying-power, and position-count `info!` log lines are
  demoted to `debug!`. Financial PII no longer flows to
  aggregated info-level sinks by default; set `RUST_LOG=debug`
  locally when you need the visibility. Connection-status
  logs (`"Connecting to …"`, `"Connected (client_id=…)"`) stay
  at `info!` since they carry no PII.

- **`nanobook-broker` (S6)**: Consolidated the five inline
  "parse f64 string, warn on failure, fall back to 0" blocks
  introduced by S2 into a single `parse::parse_f64_or_warn`
  helper. All warn messages now share a uniform shape
  (`"{field}: failed to parse {raw:?} as f64 ({err}); using 0"`)
  making log-scraping and alert rules simpler. Field tags are
  module-qualified (`"binance balance.free"`,
  `"ibkr account.NetLiquidation"`) so a malformed integration
  partner is identifiable at a glance. No behavior change.

- **`nanobook::itch` (S3)**: NASDAQ ITCH 5.0 message parser no
  longer panics on malformed input. Every `try_into().unwrap()`
  slice read was replaced with a fallible helper
  (`read_u16_be`, `read_u32_be`, `read_u48_be`, `read_u64_be`)
  that returns `io::Error` of kind `InvalidData` on a short
  slice, carrying the field name. The existing `min_payload`
  fast-fail gate is preserved. A proptest covers 1000 randomized
  byte sequences and asserts the parser never panics — important
  because ITCH data comes from external transports where a
  panic is a DoS vector.

- **`nanobook-broker` (S2)**: Float-to-cents conversions at every
  IBKR and Binance boundary are now NaN/overflow-safe. The pattern
  `(value * 100.0) as i64` silently produced `0` on `NaN`,
  `i64::MAX` on `+Inf`, and `i64::MIN` on `-Inf`; garbage upstream
  fields became plausible-looking positions and balances
  downstream. A new `broker::types::f64_cents_checked` (and
  `f64_to_fixed_checked` for other scales like satoshis) rejects
  non-finite and out-of-range inputs as
  `BrokerError::NonFiniteValue` / `BrokerError::ValueOutOfRange`,
  each carrying the upstream field name. Rounding switches from
  truncation to `f64::round` for consistency with N6 and to avoid
  a systematic downward bias on positive money.

### Changed (Breaking, security)

- **`nanobook-broker` (S1)**: Default TLS backend is now `rustls`
  (pure Rust, no `openssl` transitive dependency). The `binance`
  feature no longer activates `native-tls-vendored` on its own.
  New mutually-independent feature flags `rustls` (default) and
  `native-tls` select the backend.
  - Migration:
    - Default users get rustls — no action needed.
    - Callers that relied on system OpenSSL (custom CA bundles via
      `OPENSSL_CONF`, enterprise roots managed through OpenSSL)
      should build with
      `--no-default-features --features "binance native-tls"`.
    - The removal of `native-tls-vendored` also drops the vendored
      OpenSSL source tree from every broker build, so openssl CVEs
      no longer require a broker rebuild-and-republish.

## [0.9.3] - 2026-04-21 - Honesty Release

### Fixed (Security)

- **IBKR market-order encoding** (`nanobook-broker` 0.4.0, Security-C1):
  Market orders previously encoded as a `$999,999.99` buy / `$0.01` sell
  aggressive limit. On halts, auction crosses, or dark-pool routes this
  could fill at the nominal limit. The IBKR adapter now uses true market
  orders when enabled and removes the sentinel-price shim. A quote-bounded
  encoder remains for explicit fallback behavior, returning
  `BrokerError::NoQuoteForMarketOrder` when no NBBO quote is available.
  Strict rejection mode is available via `--features strict-market-reject`.

### Changed (Breaking)

- **`nanobook-broker` 0.4.0 (Security-H4)**:
  `BrokerOrder` now carries an optional
  `client_order_id: Option<ClientOrderId>`. Deterministic client order IDs
  are derived from `(scope, symbol, side, qty)` and threaded into IBKR
  `orderRef` and Binance `newClientOrderId` for broker-side deduplication
  on retry.
- **`nanobook-rebalancer` 0.5.0**:
  Rebalancer target/config structs and risk config now use
  `#[serde(deny_unknown_fields)]`. Typos in config files, for example
  `max_leverage_pct` instead of `max_leverage`, now error at parse time
  instead of silently using the default. Audit your config files.

### Deprecated

- `nanobook::optimize::optimize_cvar` / `optimize_cdar` are renamed to
  `inverse_cvar_weights` / `inverse_cdar_weights`. The old names continue
  to work with a `DeprecationWarning` / `#[deprecated]` attribute and will
  be removed in 0.11. Migration:
  `sed -i 's/optimize_cvar/inverse_cvar_weights/g; s/optimize_cdar/inverse_cdar_weights/g' <your_files>`.
- `nanobook::garch::garch_forecast` is renamed to `garch_ewma_forecast`.
  The old name gave the false impression of an MLE-fitted model; the
  implementation uses fixed EWMA-style parameters.

### Added

- `nanobook-broker` 0.4.0: deterministic `ClientOrderId` tagged into IBKR
  `orderRef` and Binance `newClientOrderId`.
- `nanobook-broker` 0.4.0: `strict-market-reject` feature flag.
- Python 3.14-compatible PyO3 bindings and CI/wheel coverage.
- Tracked Rust and Python lockfiles for repeatable CI/test dependency
  resolution.

### Docs

- Added "What nanobook is NOT" block in README to clarify scope versus
  NautilusTrader, LEAN, Hummingbot, CCXT, vectorbt, and Riskfolio-Lib.
- Added `benches/README.md` documenting exact latency-measurement
  methodology and noting that README latency numbers are not end-to-end
  live-trading latencies.

## [0.9.2] - 2026-02-12

### Added

- **Risk engine hard caps** (`nanobook-risk` 0.4.0):
  - `max_order_value_cents` — per-order notional limit (single-order and batch checks)
  - `max_batch_value_cents` — aggregate batch notional limit
  - Config validation for both fields
  - Python bindings: `RiskEngine(max_order_value_cents=..., max_batch_value_cents=...)`
- **Rebalancer execution guardrail** (`nanobook-rebalancer` 0.4.0):
  - `enforce_max_orders_per_run()` — aborts rebalance when generated orders exceed `max_orders_per_run` config
  - Config validation: `max_orders_per_run` must be > 0

### Changed

- **Rebalancer risk centralization** (`nanobook-rebalancer` 0.4.0):
  - Replaced ~140 lines of hand-rolled risk checks with delegation to `nanobook-risk` crate
  - Re-exports `RiskReport`/`RiskCheck`/`RiskStatus` from shared risk crate
- **Broker abstraction** (`nanobook-rebalancer` 0.4.0):
  - New `BrokerGateway` trait decouples execution from IBKR internals
  - `connect_ibkr()` returns `Box<dyn BrokerGateway>` instead of concrete `IbkrClient`
  - `as_connection_error()` helper replaces repeated `.map_err(...)` chains

### Removed

- **CI: MIRI job** — removed from CI pipeline (stale nightly cache issues; core matching engine already well-tested via property tests and integration tests)

### Fixed

- **README**: documented that `max_drawdown_pct` is validated at construction but not yet enforced at execution time

## [0.9.1] - 2026-02-11

### Fixed

- **CI: Linux wheels** — switched `reqwest` to `native-tls-vendored` (statically linked OpenSSL); eliminates system OpenSSL dependency in manylinux containers and avoids `ring` aarch64 cross-compilation issues
- **CI: Windows wheels** — pinned Python to 3.13 and replaced `--find-interpreter` with explicit `--interpreter python3.13`; PyO3 0.24.x does not support Python 3.14
- **CI: crates.io publish** — made publish step idempotent (`|| true` per crate) so already-published versions don't fail the job
- **Clippy** — fixed `needless_range_loop` and `excessive_precision` warnings in `src/optimize.rs`

## [0.9.0] - 2026-02-10

### Added

- **GARCH(1,1) volatility forecasting** (`src/garch.rs`):
  - `garch_forecast()` — maximum-likelihood GARCH fit with multi-step ahead forecast
  - Python binding: `py_garch_forecast()`
- **Long-only portfolio optimizers** (`src/optimize.rs`):
  - `optimize_min_variance` — minimum-variance portfolio
  - `optimize_max_sharpe` — maximum Sharpe ratio portfolio
  - `optimize_risk_parity` — risk-parity (equal risk contribution) portfolio
  - `optimize_cvar` — CVaR (Conditional Value at Risk) minimization
  - `optimize_cdar` — CDaR (Conditional Drawdown at Risk) minimization
  - All exposed to Python via PyO3
- **Extended backtest bridge** for downstream Python integrations:
  - `py_capabilities()` — feature probing contract
  - Stop-aware `backtest_weights(..., stop_cfg=...)` with stop-loss/trailing support
  - Backtest payload extensions: `holdings`, `symbol_returns`, `stop_events`
- **Python v0.9 aliases** in `__init__.py` for clean import paths

### Fixed

- Mock broker order IDs now monotonically increase across calls

## [0.8.0] - 2026-02-09

### Added

- **Analytics module**: Technical indicators replacing ta-lib dependency
  - `rsi()` — Relative Strength Index (14-period default)
  - `macd()` — Moving Average Convergence Divergence with signal line
  - `bollinger_bands()` — Bollinger Bands (mean ± 2 std)
  - `atr()` — Average True Range for volatility measurement
- **Statistics module**: Statistical functions replacing scipy
  - `spearman()` — Spearman rank correlation with p-value (custom beta implementation)
  - `quintile_spread()` — Cross-sectional quintile spread for factor analysis
  - `rank_data()` — Fractional ranking with tie handling
- **Time-series cross-validation**: `time_series_split()` replacing sklearn
  - Expanding window splits with configurable train/test sizes
  - Python bindings for sklearn-compatible usage
- **Extended portfolio metrics**:
  - `cvar` — Conditional Value at Risk (parametric, 95% default)
  - `win_rate` — Percentage of positive returns
  - `profit_factor` — Ratio of gross profits to gross losses
  - `payoff_ratio` — Average win divided by average loss
  - `kelly_criterion` — Optimal Kelly fraction for position sizing
  - `rolling_sharpe()` — Rolling Sharpe ratio (252-day window default)
  - `rolling_volatility()` — Rolling annualized volatility
- **Python bindings**: All new functions exposed via PyO3 with NumPy integration
- **Property tests**: Hypothesis-based tests for indicators, stats, CV (44 new tests)
- **Reference tests**: Validation against ta-lib, scipy, sklearn

### Changed

- **Performance optimizations**:
  - Rolling metrics use O(N) running sums instead of O(N×K) window iteration
  - RSI/MACD eliminate 3 Vec allocations in hot paths
  - CVaR computes tail mean on iterator (no intermediate Vec)
- **Code quality**: Extracted helper functions to reduce duplication
  - Binance client: `check_response()`, `validate_query_params()`
  - Risk checks: `cmp_symbol()`, `ratio_or_inf()`, `exposure()`
  - Indicators: `rsi_from_avgs()` (de-duplicated seed + loop logic)
  - Metrics: `rolling_window()` shared by rolling Sharpe/volatility

### Fixed

- **Security (audit findings)**:
  - Validated Binance query params to prevent URL parameter injection
  - Safe `u64→i64` casts in risk checks with `try_from()` + `saturating_mul()`
  - Used `saturating_abs()` to fix negative price bypass and `i64::MIN` panic
  - Fail all risk checks when equity ≤ 0 (was silently passing, incorrect)
  - Guard `CostModel` `u128→i64` cast with `try_from()`
  - Zeroize Binance API keys on drop (prevents leak in debug/logs)
  - Redact order params from debug logs (prevent sensitive data leak)
- **Correctness**:
  - CV splits now match sklearn: `test_starts = range(n - k*test_size, n, test_size)`
  - MACD: align fast EMA start with slow EMA for correct initialization
  - CVaR: use parametric VaR (`norm.ppf`) matching quantstats convention
  - Spearman p-value: custom incomplete beta via Newton-Raphson `betacf` + symmetry
- **Overflow safety**: Portfolio `execute_fill()` uses `saturating_abs/mul/sub`
- **Clippy**: Fixed `iter_cloned_collect`, `needless_range_loop`, `excessive_precision`, `inconsistent_digit_grouping`

### Removed

- **ta-lib dependency**: All indicators reimplemented in pure Rust (breaking change if using C library directly)

## [0.7.0] - 2026-02-09

### Added

- **`nanobook-broker` crate**: Generic `Broker` trait with IBKR and Binance implementations
  - `MockBroker` with builder pattern, configurable fill modes, order recording
  - IBKR: TWS/Gateway blocking client, order execution with fill monitoring
  - Binance: REST spot client, HMAC-SHA256 auth, book ticker quotes
- **`nanobook-risk` crate**: Pre-trade risk engine
  - `RiskEngine::check_order()` — single-order position/leverage/short checks
  - `RiskEngine::check_batch()` — batch validation with aggregate limits
  - `RiskConfig::validate()` — fail-fast config validation at construction
- **Backtest bridge** (`backtest_weights`): Schedule-driven portfolio simulator
  with input validation (NaN/Inf, mismatched lengths, negative prices)
- **`Symbol::from_str_truncated()`**: Safe truncation with UTF-8 boundary handling
  for external input (broker feeds, ITCH data)
- **CI hardening**:
  - `cargo-deny` + `cargo-audit` security scanning with `deny.toml` policy
  - MIRI for undefined behavior detection (strict provenance, alignment checks)
  - `cargo-llvm-cov` code coverage → Codecov
- **446 tests** (was ~333, +34%):
  - Property tests: backtest bridge, portfolio overflow, risk engine
  - Edge cases: adversarial inputs for all public APIs
  - Risk engine `check_order` tests (was zero)
  - Broker parsing: Binance JSON round-trips, IBKR type tests
  - Rebalancer integration: execution helpers, constraint overrides, diff

### Changed

- `#[track_caller]` on `Symbol::new()` for better panic diagnostics
- Bare `unwrap()` → `expect("invariant: ...")` in matching engine and stop book
- Portfolio `unwrap()` sites → graceful `match` patterns
- Rebalancer execution helpers promoted to `pub` for testability
- `RiskConfig` gains `Default` impl (reuses serde defaults)

### Fixed

- Binance auth clock panic: `.expect()` → `.unwrap_or(Duration::ZERO)`
- Backtest bridge `.zip()` silently truncating mismatched schedule lengths

### Removed

- `examples/demo.rs` — 354-line educational walkthrough (superseded by `basic_usage.rs`)
- `SPECS.md` — outdated technical spec (superseded by `DOC.md`)

## [0.6.0] - 2026-02-06

### Added

- **O(1) order cancellation**: Tombstone-based cancellation in `Level` and `OrderBook`
  - ~350x speedup for deep level cancels (170 ns vs ~60 μs)
  - `Exchange::compact()` — manual compaction to reclaim tombstone memory
- **NASDAQ ITCH 5.0 parser** (feature: `itch`):
  - `ItchParser` — streaming binary parser for ITCH 5.0 protocol
  - Handles Add, Replace, Execute, Delete, Trade, and StockDirectory messages
  - `parse_itch()` exposed to Python
- **Expanded benchmarks**: Modify, event apply, multi-symbol throughput
  - Dedicated `stops.rs` benchmark for trigger cascades and trailing updates
  - CI regression detection against v0.5 baseline

### Changed

- `sweep_equal_weight` renamed to cleaner API name
- Python type stubs updated for new methods

## [0.5.0] - 2026-02-06

### Added

- **Complete Python bindings** (`pip install nanobook` via maturin):
  - `Order`, `Position`, `Event` classes
  - `Exchange`: `events()`, `replay()`, `full_book()`, stop order queries
  - `Portfolio`: position tracking, LOB rebalancing, snapshots
  - `MultiExchange`: method forwarding, `best_prices()`
  - `Strategy`: custom Python callback support in `run_backtest()`
- **Type stubs** (`nanobook.pyi`) for IDE support
- **Automated wheel builds** for Linux, macOS, Windows in CI
- 80 Python tests

### Changed

- Modernized to Rust 2024 edition (MSRV 1.85)
- Requires Python >= 3.11

## [0.4.0] - 2026-02-06

### Added

- **Trailing stops**: Multi-method trailing stop orders
  - `submit_trailing_stop_market()` — trailing stop with market trigger
  - `submit_trailing_stop_limit()` — trailing stop with limit trigger
  - `TrailMethod::Fixed(offset)` — fixed-offset trailing
  - `TrailMethod::Percentage(pct)` — percentage-based trailing
  - `TrailMethod::Atr { multiplier, period }` — ATR-based adaptive trailing
  - Watermark tracking: sell trailing tracks highs, buy trailing tracks lows
  - Stop price re-indexes automatically when watermark updates
  - Internal ATR computation from tick-level price changes
- **Strategy trait** (feature: `portfolio`):
  - `Strategy` trait — `compute_weights(bar_index, prices, portfolio) -> Vec<(Symbol, f64)>`
  - `run_backtest()` — orchestrates rebalance-record loop
  - `EqualWeight` — built-in equal-weight strategy implementation
  - `BacktestResult` — portfolio + optional metrics
  - `sweep_strategy()` — parallel parameter sweep over strategy instances
- **Portfolio persistence** (feature: `persistence`):
  - `Portfolio::save_json()` / `Portfolio::load_json()` — JSON serialization
  - `FxHashMap<Symbol, Position>` serde via ordered vec conversion
  - `Metrics` serde support
- **Python bindings** (`pip install nanobook` via maturin):
  - `nanobook.Exchange` — full exchange API with string-based enums
  - `nanobook.Portfolio` — portfolio management and rebalancing
  - `nanobook.CostModel` — transaction cost modeling
  - `nanobook.py_compute_metrics()` — financial metrics from return series
  - `nanobook.py_sweep_equal_weight()` — parallel sweep with GIL release
  - Stop orders, trailing stops, and all query methods
  - 39 Python tests covering exchange, portfolio, and sweep
- **Portfolio benchmarks**: Criterion benchmarks for backtest and sweep performance

### Changed

- `CostModel` now derives `Copy` (was `Clone` only)
- `Event` enum no longer derives `Eq` (only `PartialEq`) due to `f64` in `TrailMethod`
- Workspace layout: `python/` added as workspace member

## [0.3.0] - 2026-02-06

### Added

- **Symbol type**: Fixed-size `Symbol([u8; 8], u8)` — `Copy`, no heap allocation, max 8 ASCII bytes
  - `Symbol::new()`, `try_new()`, `Display`, `Debug`, `AsRef<str>`
  - Custom serde support (serializes as string)
- **MultiExchange**: Multi-symbol LOB — one `Exchange` per `Symbol`
  - `get_or_create(symbol)`, `get(symbol)`, `best_prices()`, `symbols()`
- **Portfolio engine** (feature: `portfolio`):
  - `Portfolio` — cash + positions + cost model + equity tracking
  - `Position` — per-symbol tracking with VWAP entry, realized/unrealized PnL
  - `CostModel` — commission + slippage in basis points, minimum fee
  - `rebalance_simple()` — instant execution for fast parameter sweeps
  - `rebalance_lob()` — route through real LOB matching engines
  - `record_return()`, `snapshot()`, `current_weights()`, `equity_curve()`
- **Financial metrics** (feature: `portfolio`):
  - `compute_metrics()` — Sharpe, Sortino, CAGR, max drawdown, Calmar, volatility
  - `Metrics` struct with `Display` for formatted output
- **Parallel sweep** (feature: `parallel`):
  - `sweep()` — rayon-based parallel parameter sweep over strategy configurations
- **Book analytics**:
  - `BookSnapshot::imbalance()` — order book imbalance ratio
  - `BookSnapshot::weighted_mid()` — volume-weighted midpoint price
  - `Trade::vwap()` — volume-weighted average price across trades
- **Examples**: `portfolio_backtest`, `multi_symbol_lob`
- **Tests**: `portfolio_invariants` integration test suite

### Changed

- `Symbol` added to core types (not feature-gated)
- `MultiExchange` added to public API (not feature-gated)

## [0.2.0] - 2026-02-05

### Added

- **Stop orders**: Stop-market and stop-limit orders with automatic triggering
  - `submit_stop_market()` — triggers market order on price threshold
  - `submit_stop_limit()` — triggers limit order on price threshold
  - Cascading triggers with depth limit (max 100 iterations)
  - `cancel()` works on both regular and stop orders
  - New types: `StopOrder`, `StopStatus`, `StopBook`, `StopSubmitResult`
- **Input validation**: `try_submit_limit()` and `try_submit_market()` with `ValidationError`
  - `ZeroQuantity` — quantity must be > 0
  - `ZeroPrice` — price must be > 0 for limit orders
- **Serde support**: Optional `serde` feature flag adds `Serialize`/`Deserialize` to all public types
- **Persistence**: Optional `persistence` feature for file-based event sourcing
  - `exchange.save(path)` / `Exchange::load(path)` — JSON Lines format
  - `save_events()` / `load_events()` — lower-level API
- **Examples**: `basic_usage`, `market_making`, `ioc_execution`
- **CLI commands**: `stop`, `stoplimit`, `save`, `load`

### Changed

- `cancel()` now checks stop book before regular order book
- `clear_order_history()` also clears triggered/cancelled stop orders
- Event enum extended with `SubmitStopMarket` and `SubmitStopLimit` variants

## [0.1.0] - 2026-02-05

Initial release of nanobook - a deterministic limit order book and matching engine.

### Added

- **Core types**: `Price`, `Quantity`, `Timestamp`, `OrderId`, `TradeId`, `Side`
- **Order management**: Limit orders, market orders, cancel, and modify operations
- **Time-in-force**: GTC (good-til-cancelled), IOC (immediate-or-cancel), FOK (fill-or-kill)
- **Matching engine**: Price-time priority with partial fills and price improvement
- **Event logging**: Optional replay capability via feature flag (`event-log`)
- **Snapshots**: L2 order book depth snapshots
- **CLI binary**: Interactive `lob` command for exploration
- **Examples**: `demo` (interactive) and `demo_quick` (non-interactive)
- **Benchmarks**: Criterion-based throughput and latency measurements
- **CI/CD**: GitHub Actions for testing (Ubuntu/macOS), linting, and releases
- **Multi-platform releases**: Linux (x86_64, aarch64), macOS (Intel, Silicon), Windows

### Performance

- 8.3M orders/sec submission throughput (no match)
- 5M orders/sec with matching
- Sub-microsecond latencies (120ns submit, 1ns BBO query)
- O(1) best bid/ask queries via caching
- FxHash for fast order lookups

### Technical

- Rust 2021 edition, MSRV 1.70 (upgraded to Rust 2024 / MSRV 1.85 in v0.5.0)
- Minimal dependencies: `thiserror`, `rustc-hash`
- Fixed-point price representation (avoids floating-point errors)
- Deterministic via monotonic timestamps (not system clock)

[Unreleased]: https://github.com/BoringQuantSystems/nanobook/compare/v0.20.2...HEAD
[0.20.2]: https://github.com/BoringQuantSystems/nanobook/compare/v0.20.1...v0.20.2
[0.20.1]: https://github.com/BoringQuantSystems/nanobook/compare/v0.20.0...v0.20.1
[0.20.0]: https://github.com/BoringQuantSystems/nanobook/compare/v0.19.3...v0.20.0
[0.19.3]: https://github.com/BoringQuantSystems/nanobook/compare/v0.19.2...v0.19.3
[0.19.2]: https://github.com/BoringQuantSystems/nanobook/compare/v0.19.1...v0.19.2
[0.19.1]: https://github.com/BoringQuantSystems/nanobook/compare/v0.19.0...v0.19.1
[0.19.0]: https://github.com/BoringQuantSystems/nanobook/compare/v0.18.1...v0.19.0
[0.18.1]: https://github.com/BoringQuantSystems/nanobook/compare/v0.18.0...v0.18.1
[0.18.0]: https://github.com/BoringQuantSystems/nanobook/compare/v0.17.2...v0.18.0
[0.17.2]: https://github.com/BoringQuantSystems/nanobook/compare/v0.17.1...v0.17.2
[0.17.1]: https://github.com/BoringQuantSystems/nanobook/compare/v0.17.0...v0.17.1
[0.17.0]: https://github.com/BoringQuantSystems/nanobook/compare/v0.16.2...v0.17.0
[0.16.2]: https://github.com/BoringQuantSystems/nanobook/compare/v0.16.1...v0.16.2
[0.16.1]: https://github.com/BoringQuantSystems/nanobook/compare/v0.16.0...v0.16.1
[0.16.0]: https://github.com/BoringQuantSystems/nanobook/compare/v0.15.2...v0.16.0
[0.15.2]: https://github.com/BoringQuantSystems/nanobook/compare/v0.15.1...v0.15.2
[0.15.1]: https://github.com/BoringQuantSystems/nanobook/compare/v0.15.0...v0.15.1
[0.15.0]: https://github.com/BoringQuantSystems/nanobook/compare/v0.14.0...v0.15.0
[0.14.0]: https://github.com/BoringQuantSystems/nanobook/compare/v0.13.0...v0.14.0
[0.13.0]: https://github.com/BoringQuantSystems/nanobook/compare/v0.12.0...v0.13.0
[0.12.0]: https://github.com/BoringQuantSystems/nanobook/compare/v0.11.0...v0.12.0
[0.11.0]: https://github.com/BoringQuantSystems/nanobook/compare/v0.10.0...v0.11.0
[0.10.0]: https://github.com/BoringQuantSystems/nanobook/compare/v0.9.3...v0.10.0
[0.9.3]: https://github.com/BoringQuantSystems/nanobook/compare/v0.9.2...v0.9.3
[0.9.2]: https://github.com/BoringQuantSystems/nanobook/compare/v0.9.1...v0.9.2
[0.9.1]: https://github.com/BoringQuantSystems/nanobook/compare/v0.9.0...v0.9.1
[0.9.0]: https://github.com/BoringQuantSystems/nanobook/compare/v0.8.0...v0.9.0
[0.8.0]: https://github.com/BoringQuantSystems/nanobook/compare/v0.7.0...v0.8.0
[0.7.0]: https://github.com/BoringQuantSystems/nanobook/compare/v0.6.0...v0.7.0
[0.6.0]: https://github.com/BoringQuantSystems/nanobook/compare/v0.5.0...v0.6.0
[0.5.0]: https://github.com/BoringQuantSystems/nanobook/compare/v0.4.0...v0.5.0
[0.4.0]: https://github.com/BoringQuantSystems/nanobook/compare/v0.3.0...v0.4.0
[0.3.0]: https://github.com/BoringQuantSystems/nanobook/compare/v0.2.0...v0.3.0
[0.2.0]: https://github.com/BoringQuantSystems/nanobook/compare/v0.1.0...v0.2.0
[0.1.0]: https://github.com/BoringQuantSystems/nanobook/releases/tag/v0.1.0

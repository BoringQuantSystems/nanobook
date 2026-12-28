//! Kill switch: stop the running rebalancer and look for orders that stay open.
//!
//! # What it does
//!
//! 1. It finds the runner through `rebalancer.pid` in the working directory. The
//!    lock on `rebalancer.pid.lock` decides if a runner is alive, not the PID:
//!    a stale file can name a process that has nothing to do with this program.
//! 2. It sends SIGTERM. The runner cancels the order that it waits for, reads
//!    the confirmation of the broker, sends nothing more and exits.
//! 3. It looks for orders without a known end:
//!    - Default build: in the audit log only. **It does not ask the broker.**
//!    - `guaranteed_kill_switch` feature: at the broker, always, also when no
//!      runner was alive. It cancels the open orders of the configured client id
//!      and checks that they are gone. A runner that does not exit in time is
//!      stopped with SIGKILL first, because the gateway accepts a client id once.
//!
//! # Orders without a known end
//!
//! In the audit log, an order has no known end when it was announced
//! (`order_intent`, `order_sending`), submitted or unconfirmed, and no later
//! event settles it. A line that cannot be read is an error, not an empty list.
//!
//! # Errors
//!
//! Every error means: look at the account yourself. The command fails when
//! there is no runner to stop, when the runner does not exit in time (default
//! build), when an order stays open or without a known end, and when the broker
//! cannot be read.
//!
//! # Usage
//!
//! ```bash
//! rebalancer --config config.toml kill
//! ```

use crate::audit::{
    AuditLog, EventAccounts, ORDER_SENDING_EVENT, ORDER_SETTLED_EVENT,
    log_kill_completed_with_summary, log_kill_requested, same_account,
};
use crate::config::Config;
use crate::error::{Error, Result};
use crate::execution::resolve_audit_path;
use crate::pid_file::{self, RunState, Scope, pid_file_exists, read_pid_file, read_scope};
use crate::process::Process;
use crate::settle::{SentOrder, Settlement};
use nanobook_broker::Broker;
#[cfg(feature = "guaranteed_kill_switch")]
use nanobook_broker::ibkr::IbkrBroker;
use nanobook_broker::types::{BrokerOrderStatus, OrderState, f64_cents_checked};
use serde_json::Value;
use std::path::Path;
use std::thread;
use std::time::Duration;
use time::OffsetDateTime;
use tracing::{info, warn};

/// Represents a potentially dangling order.
#[derive(Debug, Clone)]
pub struct DanglingOrder {
    /// Account that the order was sent for. `None` when the log does not name it.
    pub account: Option<String>,
    /// Symbol of the order
    pub symbol: String,
    /// IBKR order ID. 0 when the log does not show that the broker accepted it.
    pub ibkr_id: i32,
    /// Id that the order carried. `None` in the log of an older version.
    pub client_order_id: Option<String>,
    /// Action (buy/sell)
    pub action: String,
    /// Number of shares
    pub shares: i64,
    /// Limit price in cents
    pub limit_price_cents: i64,
    /// Timestamp when the order was submitted
    pub timestamp: OffsetDateTime,
}

impl std::fmt::Display for DanglingOrder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} {} {} @ {}${}.{:02}, IBKR order number {}, id {}, sent at {}",
            self.action,
            self.shares,
            self.symbol,
            if self.limit_price_cents < 0 { "-" } else { "" },
            self.limit_price_cents.unsigned_abs() / 100,
            self.limit_price_cents.unsigned_abs() % 100,
            match self.ibkr_id {
                0 => "unknown".to_string(),
                id => id.to_string(),
            },
            self.client_order_id.as_deref().unwrap_or("unknown"),
            crate::timestamp::to_rfc3339(self.timestamp),
        )
    }
}

/// Verify no dangling orders remain in the audit log.
///
/// Two kinds of order count as dangling, because they may still be active on
/// the exchange:
///
/// - `order_submitted` without a corresponding `order_filled`.
/// - `order_intent` or `order_sending` without `order_submitted` or
///   `order_failed` after it: the end of the order is unknown. `ibkr_id` is 0.
///
/// A later `order_settled` ends the one order that it names. A later run settles
/// nothing, also not when the broker showed it no open order: an order can still be
/// on its way then.
///
/// This reads only the audit log. It does not ask the broker.
///
/// # Arguments
///
/// * `audit_path` - Path to the audit log file
///
/// # Returns
///
/// * `Ok(Vec<DanglingOrder>)` - List of dangling orders (empty if none)
/// * `Err(Error)` - Failed to read or parse the audit log
pub fn verify_no_dangling_orders(audit_path: &Path) -> Result<Vec<DanglingOrder>> {
    info!(
        "Verifying no dangling orders in audit log: {:?}",
        audit_path
    );

    // Read the audit log
    let contents = std::fs::read_to_string(audit_path).map_err(Error::Audit)?;

    /// An order that the log announces, with what identifies it.
    struct Logged {
        order: DanglingOrder,
        run: usize,
        submitted: bool,
        /// `None` when the event has no readable time.
        sent_at: Option<OffsetDateTime>,
    }
    let mut run = 0_usize;
    let mut accounts = EventAccounts::default();
    let mut logged: Vec<Logged> = Vec::new();

    for (index, line) in contents.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        // A line that cannot be read could be an order. Do not report "none".
        let event: Value = serde_json::from_str(line).map_err(|error| {
            Error::AuditValidation(format!(
                "audit log line {} cannot be read: {error}",
                index + 1
            ))
        })?;
        let text = |key: &str| event.get(key).and_then(Value::as_str).map(str::to_string);
        let name = event.get("event").and_then(Value::as_str).unwrap_or("");
        let owner = accounts.owner_of(name, &event);
        let is_own =
            |entry: &Logged| same_account(entry.order.account.as_deref(), owner.as_deref());
        // The order that an answer belongs to. An answer without a client order
        // id belongs to the last order of the same run without one: a run sends
        // one order at a time.
        let answered = |logged: &[Logged]| match text("client_order_id") {
            Some(id) => logged.iter().rposition(|entry| {
                is_own(entry) && entry.order.client_order_id.as_ref() == Some(&id)
            }),
            None => logged
                .iter()
                .rposition(|entry| is_own(entry) && entry.run == run && !entry.submitted),
        };
        let sent_at = text("ts").and_then(|ts| crate::timestamp::parse(&ts).ok());
        match name {
            "run_started" => run += 1,
            "order_intent" | ORDER_SENDING_EVENT => logged.push(Logged {
                order: dangling_order_from(&event, owner.clone())?,
                run,
                submitted: false,
                sent_at,
            }),
            "order_failed" => {
                if let Some(index) = answered(&logged) {
                    logged.remove(index);
                }
            }
            "order_submitted" => {
                let order = dangling_order_from(&event, owner.clone())?;
                match answered(&logged) {
                    Some(index) => {
                        logged[index].order.ibkr_id = order.ibkr_id;
                        logged[index].submitted = true;
                    }
                    None => logged.push(Logged {
                        order,
                        run,
                        submitted: true,
                        sent_at,
                    }),
                }
            }
            "order_filled" => {
                let ibkr_id = event.get("ibkr_id").and_then(Value::as_i64).unwrap_or(0);
                // The number alone can be 0, or belong to an order of an earlier
                // run too: the client order id decides, then the newest order.
                let filled = match text("client_order_id") {
                    Some(_) => answered(&logged),
                    None => logged.iter().rposition(|entry| {
                        is_own(entry)
                            && entry.submitted
                            && i64::from(entry.order.ibkr_id) == ibkr_id
                    }),
                };
                if let Some(index) = filled {
                    logged.remove(index);
                }
            }
            ORDER_SETTLED_EVENT => {
                let own: Vec<usize> = (0..logged.len()).filter(|i| is_own(&logged[*i])).collect();
                let orders = own.iter().map(|index| {
                    let entry = &logged[*index];
                    SentOrder {
                        symbol: &entry.order.symbol,
                        client_order_id: entry.order.client_order_id.as_deref(),
                        ibkr_id: entry.order.ibkr_id,
                        shares: entry.order.shares,
                        sent_at: entry.sent_at,
                    }
                });
                if let Some(settled) = Settlement::read(&event).find(orders) {
                    logged.remove(own[settled]);
                }
            }
            _ => {}
        }
    }

    let dangling: Vec<DanglingOrder> = logged.into_iter().map(|entry| entry.order).collect();

    if dangling.is_empty() {
        info!("No dangling orders found");
    } else {
        info!(
            "Found {} potentially dangling orders of all accounts in the log",
            dangling.len()
        );
        for order in &dangling {
            info!(
                "  - {} {} {} shares @ ${} (IBKR ID: {})",
                order.action,
                order.symbol,
                order.shares,
                order.limit_price_cents as f64 / 100.0,
                order.ibkr_id
            );
        }
    }

    Ok(dangling)
}

/// Read the order fields of an audit event. A missing field gets a neutral value.
/// A limit price that is not an amount of money is an error.
fn dangling_order_from(event: &Value, account: Option<String>) -> Result<DanglingOrder> {
    let text = |key: &str| {
        event
            .get(key)
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_string()
    };
    let limit_dollars = event.get("limit").and_then(Value::as_f64).unwrap_or(0.0);
    let ts = event.get("ts").and_then(Value::as_str).unwrap_or("");
    Ok(DanglingOrder {
        account,
        symbol: text("symbol"),
        ibkr_id: match event.get("ibkr_id") {
            None | Some(Value::Null) => 0,
            Some(id) => id
                .as_i64()
                .and_then(|id| i32::try_from(id).ok())
                .ok_or_else(|| Error::AuditValidation("an ibkr_id is out of range".into()))?,
        },
        client_order_id: event["client_order_id"].as_str().map(str::to_string),
        action: text("action"),
        shares: event.get("shares").and_then(Value::as_i64).unwrap_or(0),
        limit_price_cents: f64_cents_checked(limit_dollars, "limit")
            .map_err(|error| Error::AuditValidation(error.to_string()))?,
        timestamp: crate::timestamp::parse(ts).unwrap_or_else(|_| OffsetDateTime::now_utc()),
    })
}

/// Compile-time kill workflow selected by Cargo features.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KillWorkflow {
    /// Backward-compatible behavior: graceful SIGTERM plus audit-log dangling-order check.
    GracefulOnly,
    /// Guaranteed kill switch behavior: graceful first, then forceful broker cancellation.
    TwoPhase,
}

/// Return the active kill workflow for this build.
pub const fn active_kill_workflow() -> KillWorkflow {
    #[cfg(feature = "guaranteed_kill_switch")]
    {
        KillWorkflow::TwoPhase
    }
    #[cfg(not(feature = "guaranteed_kill_switch"))]
    {
        KillWorkflow::GracefulOnly
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForcefulCancelReport {
    pub attempts: usize,
    pub cancelled_order_ids: Vec<u64>,
    pub remaining_order_ids: Vec<u64>,
    pub errors: Vec<String>,
    /// True when `remaining_order_ids` comes from a complete read of the open
    /// orders after the last cancel request.
    pub verified: bool,
    /// Live orders of the account that this connection cannot cancel: those of
    /// other API clients and of TWS. `None` when they were not read.
    pub orders_of_others: Option<usize>,
    /// Orders in the audit log whose end neither the log nor the broker shows,
    /// each with the reason. One of them can be on its way to the broker.
    pub orders_not_over: Vec<String>,
}

impl ForcefulCancelReport {
    /// True only when the broker's own list shows that nothing is left, and no
    /// order of the log is unaccounted for.
    pub fn succeeded(&self) -> bool {
        self.verified && self.remaining_order_ids.is_empty() && self.orders_not_over.is_empty()
    }

    /// Add what a later look at the same orders found.
    #[cfg(feature = "guaranteed_kill_switch")]
    fn add(&mut self, later: Self) {
        self.attempts += later.attempts;
        for id in later.cancelled_order_ids {
            if !self.cancelled_order_ids.contains(&id) {
                self.cancelled_order_ids.push(id);
            }
        }
        self.remaining_order_ids = later.remaining_order_ids;
        self.errors.extend(later.errors);
        self.verified = later.verified;
        self.orders_of_others = later.orders_of_others;
        self.orders_not_over = later.orders_not_over;
    }
}

fn cancellable_open_orders(orders: Vec<BrokerOrderStatus>) -> Vec<BrokerOrderStatus> {
    orders
        .into_iter()
        .filter(BrokerOrderStatus::is_live)
        // An order that the broker holds need not say what remains of it.
        .filter(|order| order.remaining_quantity > 0 || order.status == OrderState::Held)
        .collect()
}

pub fn forceful_cancel_open_orders_with_retry<F>(
    broker: &dyn Broker,
    max_retries: usize,
    mut sleep_before_retry: F,
) -> ForcefulCancelReport
where
    F: FnMut(usize),
{
    let mut cancelled_order_ids = Vec::new();
    let mut errors = Vec::new();
    let mut remaining_order_ids = Vec::new();

    for attempt in 0..=max_retries {
        let open_orders = match broker.open_orders() {
            Ok(orders) => cancellable_open_orders(orders),
            Err(error) => {
                errors.push(format!(
                    "open_orders attempt {} failed: {error}",
                    attempt + 1
                ));
                if attempt < max_retries {
                    sleep_before_retry(attempt);
                    continue;
                }
                return ForcefulCancelReport {
                    attempts: attempt + 1,
                    cancelled_order_ids,
                    remaining_order_ids,
                    errors,
                    verified: false,
                    orders_of_others: None,
                    orders_not_over: Vec::new(),
                };
            }
        };

        if open_orders.is_empty() {
            return ForcefulCancelReport {
                attempts: attempt + 1,
                cancelled_order_ids,
                remaining_order_ids: Vec::new(),
                errors,
                verified: true,
                orders_of_others: None,
                orders_not_over: Vec::new(),
            };
        }

        remaining_order_ids = open_orders.iter().map(|order| order.id.0).collect();
        for order in open_orders {
            match broker.cancel_order(order.id) {
                Ok(()) => {
                    if !cancelled_order_ids.contains(&order.id.0) {
                        cancelled_order_ids.push(order.id.0);
                    }
                }
                Err(error) => errors.push(format!("cancel order {} failed: {error}", order.id.0)),
            }
        }

        if attempt < max_retries {
            sleep_before_retry(attempt);
        }
    }

    let (remaining_order_ids, verified) = match broker.open_orders() {
        Ok(orders) => (
            cancellable_open_orders(orders)
                .into_iter()
                .map(|order| order.id.0)
                .collect(),
            true,
        ),
        Err(error) => {
            errors.push(format!("final open_orders verification failed: {error}"));
            (remaining_order_ids, false)
        }
    };

    ForcefulCancelReport {
        attempts: max_retries + 1,
        cancelled_order_ids,
        remaining_order_ids,
        errors,
        verified,
        orders_of_others: None,
        orders_not_over: Vec::new(),
    }
}

pub fn forceful_cancel_open_orders(broker: &dyn Broker) -> ForcefulCancelReport {
    forceful_cancel_with(broker, thread::sleep)
}

fn forceful_cancel_with(
    broker: &dyn Broker,
    mut sleep: impl FnMut(Duration),
) -> ForcefulCancelReport {
    forceful_cancel_open_orders_with_retry(broker, 5, |attempt| {
        let backoff_secs = 1_u64 << attempt.min(4);
        sleep(Duration::from_secs(backoff_secs));
    })
}

pub fn kill_timeout_from_sources(config: &Config, cli_timeout_secs: Option<u64>) -> Duration {
    kill_timeout_from_parts(
        config,
        cli_timeout_secs,
        std::env::var("NANOBOOK_KILL_TIMEOUT_SECS").ok().as_deref(),
    )
}

fn kill_timeout_from_parts(
    config: &Config,
    cli_timeout_secs: Option<u64>,
    env_timeout_secs: Option<&str>,
) -> Duration {
    let timeout_secs = cli_timeout_secs
        .filter(|seconds| *seconds > 0)
        .or_else(|| {
            env_timeout_secs
                .and_then(|value| value.parse::<u64>().ok())
                .filter(|seconds| *seconds > 0)
        })
        .unwrap_or(config.kill.timeout_secs);
    Duration::from_secs(timeout_secs)
}

/// The audit log of a kill. An emergency stop goes on when the log cannot be
/// written, for example on a full disk, and says so at the end.
struct KillLog {
    audit: Option<AuditLog>,
    /// The first record that is missing.
    failure: Option<Error>,
}

impl KillLog {
    fn open(config: &Config) -> Self {
        let log = resolve_audit_path(config, Path::new(".")).and_then(|path| AuditLog::open(&path));
        Self::from(log.map(|mut audit| {
            audit.account = Some(config.account.id.clone());
            audit
        }))
    }

    fn note(&mut self, write: impl FnOnce(&mut AuditLog) -> Result<()>) {
        if let Some(audit) = &mut self.audit
            && let Err(error) = write(audit)
        {
            warn!("The kill goes on without a record in the audit log: {error}");
            self.failure.get_or_insert(error);
        }
    }

    #[cfg(feature = "guaranteed_kill_switch")]
    fn note_phase(&mut self, event: &'static str, pid: u32) {
        self.note(|audit| audit.log(event, serde_json::json!({ "pid": pid })));
    }

    /// The result of the kill. A log with a gap is no success.
    fn finish(self, result: Result<()>) -> Result<()> {
        let Some(failure) = self.failure else {
            return result;
        };
        let outcome = result.map_or_else(
            |error| error.to_string(),
            |()| "The kill is done".to_string(),
        );
        Err(Error::Aborted(format!(
            "{outcome}. The audit log does not have all of it: {failure}"
        )))
    }
}

impl From<Result<AuditLog>> for KillLog {
    fn from(audit: Result<AuditLog>) -> Self {
        match audit {
            Ok(audit) => Self {
                audit: Some(audit),
                failure: None,
            },
            Err(error) => {
                warn!("The kill goes on without an audit log: {error}");
                Self {
                    audit: None,
                    failure: Some(error),
                }
            }
        }
    }
}

#[cfg(unix)]
fn wait_for_process_exit(pid: u32, timeout: Duration) -> Result<bool> {
    use nix::sys::signal;
    use nix::unistd::Pid;

    let nix_pid = Pid::from_raw(pid as i32);
    let start = std::time::Instant::now();

    loop {
        match signal::kill(nix_pid, None) {
            Ok(_) => {
                if start.elapsed() > timeout {
                    return Ok(false);
                }
                thread::sleep(Duration::from_millis(500));
            }
            Err(nix::errno::Errno::ESRCH) => return Ok(true),
            Err(e) => {
                return Err(Error::Aborted(format!(
                    "Error checking process {}: {}",
                    pid, e
                )));
            }
        }
    }
}

/// What a wait for the runner found.
#[derive(Debug)]
enum RunnerExit {
    Alive,
    /// The lock is `None` when another rebalancer has it already.
    Gone(Option<pid_file::HeldLock>),
}

/// Wait until the rebalancer is gone, and take its lock. While the caller has
/// the lock, no other rebalancer starts.
///
/// A process that ended stays visible until its parent collects it, and its id
/// can go to another program. So a free lock counts as well as a process that no
/// longer exists, and so does the name of another rebalancer in the PID file.
fn wait_for_runner_exit(pid_path: &Path, pid: u32, timeout: Duration) -> Result<RunnerExit> {
    let started = std::time::Instant::now();
    loop {
        match pid_file::run_state(pid_path)? {
            RunState::Free(lock) => return Ok(RunnerExit::Gone(Some(lock))),
            RunState::Held { pid: Ok(named) } if named != pid => {
                return Ok(RunnerExit::Gone(None));
            }
            RunState::Held { .. } => {}
        }
        // Windows has no such check here. There only the lock tells.
        #[cfg(unix)]
        if wait_for_process_exit(pid, Duration::ZERO)? {
            // The process can have ended after the first look at the lock.
            return Ok(RunnerExit::Gone(match pid_file::run_state(pid_path)? {
                RunState::Free(lock) => Some(lock),
                RunState::Held { .. } => None,
            }));
        }
        if started.elapsed() >= timeout {
            return Ok(RunnerExit::Alive);
        }
        thread::sleep(Duration::from_millis(100));
    }
}

/// Send SIGTERM to a process by PID.
///
/// # Errors
///
/// Returns an error if:
/// - The process does not exist (ESRCH)
/// - Permission is denied to send the signal (EPERM)
/// - Other system errors occur
/// - The program runs on Windows, which has no SIGTERM
pub fn send_sigterm(pid: u32) -> Result<()> {
    Process::open(pid)?.terminate()
}

#[cfg(feature = "guaranteed_kill_switch")]
const FORCE_STOP_WAIT: Duration = Duration::from_secs(5);

/// Send a signal to the runner with `send`, and to no other process.
///
/// The runner can have ended a moment ago, and its id can belong to another
/// program by now. Then nothing is sent: the wait for the exit finds out.
fn signal_runner(
    pid_path: &Path,
    runner: &Process,
    send: impl FnOnce(&Process) -> Result<()>,
) -> Result<()> {
    if !runner.is_pinned() && !is_runner(pid_path, runner.pid())? {
        return Ok(());
    }
    send(runner)
}

/// Run the kill switch: stop the rebalancer, then look for orders that are left.
///
/// It sends SIGTERM to the rebalancer that holds the lock and waits for its
/// exit. What follows depends on the build ([`active_kill_workflow`]):
///
/// - Default: it reads the audit log and reports orders without a known end. It
///   does not ask the broker. A rebalancer that does not exit in time, or that
///   does not run, is an error.
/// - `guaranteed_kill_switch`: it stops a rebalancer that hangs by force. Then
///   it cancels the open orders at the broker and checks that none is left. It
///   does this also after a clean exit and when no rebalancer runs.
///
/// It looks for orders only where `config` points. So it is an error, also after
/// the stop, when the rebalancer had another account, gateway, client id or audit
/// log. It is an error too when another kill works in this directory.
pub fn run_kill(config: &Config) -> Result<()> {
    run_kill_with_timeout(config, None)
}

pub fn run_kill_with_timeout(config: &Config, cli_timeout_secs: Option<u64>) -> Result<()> {
    let _only_kill = pid_file::lock_kill(Path::new(pid_file::DEFAULT_PID_FILE))?;
    let timeout = kill_timeout_from_sources(config, cli_timeout_secs);
    #[cfg(feature = "guaranteed_kill_switch")]
    return run_two_phase_kill(config, timeout);
    #[cfg(not(feature = "guaranteed_kill_switch"))]
    return run_graceful_kill(config, timeout);
}

/// The rebalancer that a kill command found.
enum Runner {
    /// A live rebalancer holds the lock. It says its scope next to the PID file.
    Alive(Process, Option<Scope>),
    /// No rebalancer runs. `reason` says how that was found. While `lock`
    /// exists, none can start.
    Gone {
        reason: String,
        /// A live process that the PID file names, but that has no lock. It is
        /// another program, or a rebalancer that takes no lock (0.10.2 or older).
        unclear: Option<u32>,
        /// A rebalancer crashed and left its files. The scope is `None` when
        /// it cannot be read, for example after a power cut.
        crashed: Option<Option<Scope>>,
        #[cfg_attr(not(feature = "guaranteed_kill_switch"), allow(dead_code))]
        lock: pid_file::HeldLock,
    },
}

/// Find the rebalancer of this directory.
///
/// The lock decides, not the PID: after a crash the system can give the PID in
/// the file to another program, and that program must not be stopped.
fn find_runner(pid_path: &Path) -> Result<Runner> {
    /// A rebalancer that ends removes its PID file just before it releases the lock.
    const NAME_WAIT: Duration = Duration::from_secs(1);
    let started = std::time::Instant::now();
    loop {
        let named = match pid_file::run_state(pid_path)? {
            RunState::Held { pid } => pid,
            RunState::Free(lock) => {
                let unclear = read_pid_file(pid_path).ok().filter(|&pid| is_alive(pid));
                let reason = if !pid_file_exists(pid_path) {
                    format!("PID file not found at {}", pid_path.display())
                } else {
                    match read_pid_file(pid_path) {
                        Ok(pid) if unclear == Some(pid) => format!(
                            "Process {pid}, which {} names, is alive but does not hold the \
                             lock. It is another program, or a rebalancer of version 0.10.2 \
                             or older, which this command cannot stop",
                            pid_path.display()
                        ),
                        Ok(pid) => format!(
                            "Process {pid} does not exist as a rebalancer: {} is stale",
                            pid_path.display()
                        ),
                        Err(error) => error.to_string(),
                    }
                };
                return Ok(Runner::Gone {
                    reason,
                    unclear,
                    crashed: pid_file::has_leftovers(pid_path).then(|| read_scope(pid_path)),
                    lock,
                });
            }
        };
        match open_named_runner(pid_path, named) {
            Ok((runner, scope)) => return Ok(Runner::Alive(runner, scope)),
            Err(error) if started.elapsed() >= NAME_WAIT => return Err(error),
            Err(_) => thread::sleep(Duration::from_millis(20)),
        }
    }
}

/// True when another process has this id now. Windows has no such check here.
fn is_alive(pid: u32) -> bool {
    cfg!(unix) && pid != std::process::id() && Process::unpinned(pid).is_ok()
}

/// Open the process that the PID file names, and make sure that it is the
/// rebalancer that holds the lock. The scope is the one that it named.
fn open_named_runner(pid_path: &Path, named: Result<u32>) -> Result<(Process, Option<Scope>)> {
    let pid = named.map_err(|error| {
        Error::Aborted(format!(
            "A rebalancer holds the lock, but its process id cannot be read from {}: {error}. \
             Try again, or stop the process by hand",
            pid_path.display()
        ))
    })?;
    let runner = Process::open(pid)?;
    let scope = read_scope(pid_path);
    // The process from the file can have ended before it was opened. The check
    // comes last, so it is about the process and the scope that were read.
    if is_runner(pid_path, pid)? {
        Ok((runner, scope))
    } else {
        Err(Error::Aborted(format!(
            "The rebalancer changed while its PID was read from {}. Try again",
            pid_path.display()
        )))
    }
}

/// True while a rebalancer that calls itself `pid` holds the lock.
fn is_runner(pid_path: &Path, pid: u32) -> Result<bool> {
    let state = pid_file::run_state(pid_path)?;
    Ok(matches!(state, RunState::Held { pid: Ok(named) } if named == pid))
}

/// Said of a rebalancer without a scope that can be read.
const NOT_NAMED: &str = "a configuration that it did not name";

/// What a kill found out about the rebalancers of this directory.
#[derive(Debug, Default)]
struct Found {
    /// The rebalancer that was stopped last. `None`: none was running.
    last: Option<u32>,
    /// A live process that can be a rebalancer without a lock.
    unclear: Option<u32>,
    /// The rebalancers that are gone and had another configuration. This kill
    /// does not look for their orders.
    not_checked: Vec<String>,
}

impl Found {
    /// Compare the scope of a rebalancer that is gone with the one of this kill.
    fn compare(&mut self, of_runner: Option<Scope>, of_kill: &Result<Scope>) {
        let had = match (of_runner, of_kill) {
            (Some(runner), Ok(kill)) if runner == *kill => return,
            (Some(runner), Ok(kill)) => runner.told_apart_from(kill),
            (Some(runner), Err(_)) => runner.to_string(),
            (None, _) => NOT_NAMED.into(),
        };
        if !self.not_checked.contains(&had) {
            self.not_checked.push(had);
        }
    }

    /// `result`, but no success while the orders of a rebalancer were not checked.
    fn with_not_checked(&self, result: Result<()>) -> Result<()> {
        if self.not_checked.is_empty() {
            return result;
        }
        let next = if self.not_checked.iter().all(|had| had == NOT_NAMED) {
            // No configuration can match.
            ""
        } else if cfg!(feature = "guaranteed_kill_switch") {
            "Run the kill again with the configuration file of that rebalancer. "
        } else {
            "Run `rebalancer recover` with the configuration file of that rebalancer. "
        };
        let before = match result {
            Ok(()) => String::new(),
            Err(Error::Aborted(message)) => format!("{message}. "),
            Err(error) => format!("{error}. "),
        };
        Err(Error::Aborted(format!(
            "{before}The rebalancer that is gone did not have the configuration of this kill. It \
             had {}. So its orders were not checked and can still be open. {}. {next}If its \
             orders are over and {pid} or {pid}.scope is still there, \
             remove both files",
            self.not_checked.join("; and another one had "),
            pid_file::LOOK_FIRST,
            pid = pid_file::DEFAULT_PID_FILE,
        )))
    }
}

/// No rebalancer runs, and none can start while this exists.
struct AllStopped {
    found: Found,
    /// How the end was found.
    reason: String,
    #[cfg_attr(not(feature = "guaranteed_kill_switch"), allow(dead_code))]
    lock: pid_file::HeldLock,
}

/// Stop the rebalancer of this directory with `stop`, which returns the lock
/// that the runner held, or `None` when another rebalancer took it already.
///
/// A scheduler can start the next rebalancer at the moment the first one ends.
/// It would trade on, so it is stopped too.
fn stop_all_runners(
    config: &Config,
    pid_path: &Path,
    mut stop: impl FnMut(&Process) -> Result<Option<pid_file::HeldLock>>,
) -> Result<AllStopped> {
    /// So many starts in a row are no coincidence.
    const MAX_RUNNERS: usize = 5;
    // An error here is no reason to let the rebalancer run.
    let scope = Scope::new(config, pid_path);
    let mut found = Found::default();
    for _ in 0..MAX_RUNNERS {
        let next = find_runner(pid_path).map_err(|error| match found.last {
            None => error,
            Some(pid) => Error::Aborted(format!(
                "Process {pid} ended, but another rebalancer started during the kill and \
                 could not be stopped: {error}. The broker was not asked for open orders. \
                 Run the kill again"
            )),
        })?;
        let (runner, of_runner) = match next {
            Runner::Alive(runner, of_runner) => (runner, of_runner),
            Runner::Gone {
                reason,
                unclear,
                crashed,
                lock,
            } => {
                found.unclear = unclear;
                if let Some(of_runner) = crashed {
                    found.compare(of_runner, &scope);
                }
                return Ok(AllStopped {
                    found,
                    reason,
                    lock,
                });
            }
        };
        let pid = runner.pid();
        info!("Found PID {pid} in {}", pid_path.display());
        found.last = Some(pid);
        found.compare(of_runner, &scope);
        if let Some(lock) = stop(&runner)? {
            let reason = format!("Process {pid} has exited");
            return Ok(AllStopped {
                found,
                reason,
                lock,
            });
        }
        warn!("Process {pid} ended and another rebalancer started. Stopping that one too");
    }
    Err(Error::Aborted(format!(
        "{MAX_RUNNERS} rebalancers were stopped and another one started each time. \
         Stop the program that starts them, then run the kill again. \
         The broker was not asked for open orders"
    )))
}

#[cfg(feature = "guaranteed_kill_switch")]
fn run_two_phase_kill(config: &Config, timeout: Duration) -> Result<()> {
    let mut log = KillLog::open(config);
    log.note(|audit| log_kill_requested(audit, "two_phase", "command"));
    let result = stop_and_cancel(&mut log, config, timeout);
    log.finish(result)
}

#[cfg(feature = "guaranteed_kill_switch")]
fn stop_and_cancel(log: &mut KillLog, config: &Config, timeout: Duration) -> Result<()> {
    let pid_path = Path::new(pid_file::DEFAULT_PID_FILE);
    let started = std::time::Instant::now();
    let mut forced = false;
    // The lock stays held: no new rebalancer may start, or send orders, before
    // phase 2 ends.
    let AllStopped {
        found,
        reason,
        lock,
    } = stop_all_runners(config, pid_path, |runner| {
        let stopped = stop_runner(
            log,
            runner.pid(),
            timeout,
            |_| signal_runner(pid_path, runner, Process::terminate),
            |pid, timeout| wait_for_runner_exit(pid_path, pid, timeout),
            |_| signal_runner(pid_path, runner, Process::kill),
        )?;
        forced |= stopped.forced;
        Ok(stopped.lock)
    })?;
    // Also without a runner, its orders can still be live at the broker.
    info!("{reason}. Checking the broker for open orders");
    let result = cancel_at_broker(log, &found, forced, started, || cancel_with_ibkr(config));
    // The orders of a rebalancer that crashed are checked now. Its scope stays while
    // its log does not have each end: only a program that uses the same log sees that.
    if result.is_ok()
        && let Err(error) = pid_file::remove_leftovers(pid_path, &lock)
    {
        warn!("{} was not removed: {error}", pid_path.display());
    }
    drop(lock);
    result.map_err(|error| match (found.last, error) {
        (Some(_), error) => error,
        (None, Error::Aborted(message)) => Error::Aborted(format!("{reason}. {message}")),
        (None, error) => Error::Aborted(format!("{reason}. {error}")),
    })
}

/// Cancel the open orders, wait, and look again.
///
/// The last order of a runner that was stopped can still be on its way to the
/// broker, so one empty list right after the connection is no proof.
#[cfg(feature = "guaranteed_kill_switch")]
pub(crate) fn cancel_and_look_again(
    broker: &dyn Broker,
    backoff: &mut dyn FnMut(Duration),
    sleep: impl FnOnce(Duration),
) -> ForcefulCancelReport {
    /// Each look but the last one found an order. The runner is gone, so more
    /// of them are no coincidence. The orders of others are then not counted.
    const MAX_LOOKS: usize = 5;
    let first = forceful_cancel_with(broker, &mut *backoff);
    if !first.succeeded() {
        return first;
    }
    sleep(crate::recovery::LATE_ORDER_WAIT);
    let mut report = first;
    for _ in 0..MAX_LOOKS {
        // To read this list, an adapter can read ours too, and one of ours can
        // arrive just then. So the look that cancels ours comes after it.
        let of_others = broker.open_orders_of_others();
        let look = forceful_cancel_with(broker, &mut *backoff);
        let has_found_none = look.succeeded() && look.attempts == 1;
        report.add(look);
        if !report.succeeded() {
            break;
        }
        if has_found_none {
            match of_others {
                Ok(orders) => {
                    let live = orders.iter().filter(|order| order.is_live()).count();
                    report.orders_of_others = Some(live);
                }
                Err(error) => report.errors.push(format!(
                    "the orders of other clients were not read: {error}"
                )),
            }
            break;
        }
    }
    report
}

/// Cancel the open orders, then account for each order in the log.
///
/// A run logs an order before it sends it. So an order that is still on its way
/// is in the log, also when no list of the broker shows it.
#[cfg(feature = "guaranteed_kill_switch")]
pub(crate) fn cancel_and_account_for(
    broker: &dyn Broker,
    config: &Config,
    sleep: &dyn Fn(Duration),
) -> ForcefulCancelReport {
    let mut report = cancel_and_look_again(broker, &mut |delay| sleep(delay), sleep);
    if report.succeeded() {
        report.orders_not_over = resolve_audit_path(config, Path::new("."))
            .and_then(|log| {
                let account = &config.account.id;
                crate::recovery::orders_not_over(broker, &log, account, &mut |delay| sleep(delay))
            })
            .unwrap_or_else(|error| vec![format!("the audit log cannot be read: {error}")]);
    }
    report
}

/// Cancel the open orders of the configured client id.
///
/// The runner must be gone: the gateway refuses a second connection with the
/// same client id, and only that id may cancel its orders.
#[cfg(feature = "guaranteed_kill_switch")]
fn cancel_with_ibkr(config: &Config) -> Result<ForcefulCancelReport> {
    const CONNECT_ATTEMPTS: usize = 3;
    // A kill that cannot stop a rebalancer there does nothing at the broker either.
    if cfg!(windows) {
        return Err(Error::Aborted(
            "The kill switch does not work on Windows. No order was cancelled: stop the \
             rebalancer and cancel its orders in the broker's own interface"
                .into(),
        ));
    }
    let mut broker = IbkrBroker::new(
        &config.connection.host,
        config.connection.port,
        config.connection.client_id,
    )
    .restricted_to(&config.account.id);
    let mut attempt = 1;
    // The gateway can need a moment to notice that the old connection is gone.
    while let Err(error) = broker.connect() {
        if attempt == CONNECT_ATTEMPTS {
            return Err(Error::Connection(error.to_string()));
        }
        attempt += 1;
        thread::sleep(Duration::from_secs(1));
    }
    Ok(cancel_and_account_for(&broker, config, &thread::sleep))
}

/// A runner that is gone.
#[cfg(feature = "guaranteed_kill_switch")]
#[derive(Debug)]
struct Stopped {
    /// Held until the kill is done, so that no other rebalancer starts. `None`
    /// when another one has it already.
    lock: Option<pid_file::HeldLock>,
    /// True when SIGTERM was not enough.
    forced: bool,
}

/// Phase 1: end the runner. `Ok` means that the process is gone.
#[cfg(feature = "guaranteed_kill_switch")]
fn stop_runner(
    log: &mut KillLog,
    pid: u32,
    timeout: Duration,
    send_sigterm_fn: impl FnOnce(u32) -> Result<()>,
    wait_for_exit_fn: impl Fn(u32, Duration) -> Result<RunnerExit>,
    force_stop_fn: impl FnOnce(u32) -> Result<()>,
) -> Result<Stopped> {
    log.note_phase("kill_phase1_started", pid);
    let exit = match send_sigterm_fn(pid) {
        Ok(()) => wait_for_exit_fn(pid, timeout)?,
        // The process may have ended on its own in the meantime.
        Err(error) => match wait_for_exit_fn(pid, Duration::ZERO)? {
            RunnerExit::Alive => return Err(error),
            gone => gone,
        },
    };
    if let RunnerExit::Gone(lock) = exit {
        log.note_phase("kill_phase1_completed", pid);
        return Ok(Stopped {
            lock,
            forced: false,
        });
    }
    // It hangs. While it lives it can send orders and holds the client id.
    log.note_phase("kill_runner_forced", pid);
    force_stop_fn(pid)?;
    match wait_for_exit_fn(pid, FORCE_STOP_WAIT)? {
        RunnerExit::Gone(lock) => Ok(Stopped { lock, forced: true }),
        RunnerExit::Alive => Err(Error::Aborted(format!(
            "Process {pid} is still alive after a forced stop. Its open orders were not \
             cancelled. Stop it by hand and cancel the orders in the broker's interface"
        ))),
    }
}

/// Phase 2: cancel what is open at the broker and check that nothing is left.
///
/// It also runs after a clean exit. The audit log alone cannot prove that the
/// broker has no open order.
#[cfg(feature = "guaranteed_kill_switch")]
fn cancel_at_broker(
    log: &mut KillLog,
    found: &Found,
    runner_forced: bool,
    started: std::time::Instant,
    cancel_fn: impl FnOnce() -> Result<ForcefulCancelReport>,
) -> Result<()> {
    let pid = found.last;
    log.note(|audit| audit.log("kill_phase2_started", serde_json::json!({ "pid": pid })));
    let report = cancel_fn().unwrap_or_else(|error| ForcefulCancelReport {
        attempts: 0,
        cancelled_order_ids: Vec::new(),
        remaining_order_ids: Vec::new(),
        errors: vec![error.to_string()],
        verified: false,
        orders_of_others: None,
        orders_not_over: Vec::new(),
    });
    let record = serde_json::json!({
        "pid": pid,
        "attempts": report.attempts,
        "orders_cancelled_count": report.cancelled_order_ids.len(),
        "orders_remaining_count": report.remaining_order_ids.len(),
        "cancelled_order_ids": &report.cancelled_order_ids,
        "remaining_order_ids": &report.remaining_order_ids,
        "error_messages": &report.errors,
        "verified": report.verified,
        "orders_of_others_count": report.orders_of_others,
        "orders_not_over": &report.orders_not_over,
    });
    log.note(|audit| audit.log("kill_phase2_completed", record));
    let result = found.with_not_checked(kill_result(&report, found.unclear));
    let method = if !runner_forced && report.succeeded() && report.cancelled_order_ids.is_empty() {
        "graceful"
    } else {
        "forced"
    };
    let mut messages = report.errors.clone();
    messages.extend(result.as_ref().err().map(Error::to_string));
    log.note(|audit| {
        log_kill_completed_with_summary(
            audit,
            method,
            report.cancelled_order_ids.len(),
            report.remaining_order_ids.len(),
            started.elapsed().as_secs_f64(),
            &messages,
        )
    });
    if result.is_ok() {
        match report.orders_of_others {
            Some(0) => info!("The account has no open order"),
            Some(count) => warn!(
                "The orders of the rebalancer are gone, but {count} orders of other API \
                 clients or of TWS are still open in the account"
            ),
            None => warn!(
                "The orders of the rebalancer are gone. It is not known whether other API \
                 clients or TWS have open orders in the account"
            ),
        }
    }
    result
}

/// `Ok` only when no order is left and no process can send a new one.
#[cfg(feature = "guaranteed_kill_switch")]
fn kill_result(report: &ForcefulCancelReport, unclear: Option<u32>) -> Result<()> {
    if !report.verified {
        return Err(Error::Aborted(format!(
            "Open orders could not be read, so orders may still be live. \
             Check the broker's interface now. Last error: {}",
            report.errors.last().map_or("none", String::as_str)
        )));
    }
    if !report.remaining_order_ids.is_empty() {
        return Err(Error::Aborted(format!(
            "Forceful cancellation incomplete: {} orders remain",
            report.remaining_order_ids.len()
        )));
    }
    let mut doubts = Vec::new();
    if !report.orders_not_over.is_empty() {
        doubts.push(format!(
            "nobody can tell how these orders of the log ended: {}. Each of them can still \
             arrive. Look in the broker's own interface and cancel what is open there. Then \
             run `rebalancer recover`, or `rebalancer settle` if it cannot tell",
            report.orders_not_over.join("; ")
        ));
    }
    if let Some(pid) = unclear {
        doubts.push(format!(
            "process {pid} was not stopped and can send new ones. Look at it: stop it if it \
             is a rebalancer, else remove {}",
            pid_file::DEFAULT_PID_FILE
        ));
    }
    if doubts.is_empty() {
        return Ok(());
    }
    Err(Error::Aborted(format!(
        "The open orders at the broker are gone, but {}",
        doubts.join(". Also, ")
    )))
}

#[cfg_attr(feature = "guaranteed_kill_switch", allow(dead_code))]
fn run_graceful_kill(config: &Config, timeout: Duration) -> Result<()> {
    info!("Starting kill switch procedure");
    let mut log = KillLog::open(config);
    log.note(|audit| log_kill_requested(audit, "graceful", "command"));
    let result = stop_and_read_log(&mut log, config, timeout);
    log.finish(result)
}

#[cfg_attr(feature = "guaranteed_kill_switch", allow(dead_code))]
fn stop_and_read_log(log: &mut KillLog, config: &Config, timeout: Duration) -> Result<()> {
    let pid_path = Path::new(pid_file::DEFAULT_PID_FILE);
    let started = std::time::Instant::now();

    // Steps 1 to 4: Find the live rebalancer, send SIGTERM, wait for its exit
    let stopped = stop_all_runners(config, pid_path, |runner| {
        signal_runner(pid_path, runner, Process::terminate)?;
        match wait_for_runner_exit(pid_path, runner.pid(), timeout)? {
            RunnerExit::Gone(lock) => Ok(lock),
            RunnerExit::Alive => Err(Error::Aborted(format!(
                "Process {} did not exit within {} seconds timeout",
                runner.pid(),
                timeout.as_secs()
            ))),
        }
    })?;
    if stopped.found.last.is_none() {
        return Err(Error::Aborted(format!(
            "{}. No rebalancer runs here, so nothing was stopped. \
             The broker was not asked for open orders",
            stopped.reason
        )));
    }
    // No `kill_completed`: nobody has looked at the orders.
    if stopped.found.unclear.is_some() {
        return Err(Error::Aborted(stopped.reason));
    }
    stopped.found.with_not_checked(Ok(()))?;
    info!("{}", stopped.reason);

    // Step 5: Verify no dangling orders
    info!("Verifying no dangling orders in audit log...");
    let dangling = verify_no_dangling_orders(&resolve_audit_path(config, Path::new("."))?)?;

    if !dangling.is_empty() {
        let message = format!(
            "Found {} potentially dangling orders. Manual intervention required.",
            dangling.len()
        );
        log.note(|audit| {
            log_kill_completed_with_summary(
                audit,
                "graceful",
                0,
                dangling.len(),
                started.elapsed().as_secs_f64(),
                std::slice::from_ref(&message),
            )
        });
        return Err(Error::Aborted(message));
    }

    log.note(|audit| {
        let seconds = started.elapsed().as_secs_f64();
        log_kill_completed_with_summary(audit, "graceful", 0, 0, seconds, &[])
    });
    info!("Process terminated. The audit log shows no dangling orders. The broker was not asked");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_port::RefusedPort;
    use nanobook::Symbol;
    use nanobook_broker::error::BrokerError;
    use nanobook_broker::types::{
        Account, BrokerOrder, BrokerOrderStatus, OrderId, OrderState, Position, Quote,
    };
    use std::cell::{Cell, RefCell};
    use std::sync::{LazyLock, Mutex, OnceLock};
    use std::time::SystemTime;
    use tempfile::NamedTempFile;

    struct TestBroker {
        orders: RefCell<Vec<BrokerOrderStatus>>,
        fail_open_attempts: Cell<usize>,
        fail_open_on_call: Cell<Option<usize>>,
        open_calls: Cell<usize>,
        fail_cancel: Cell<bool>,
        /// Open orders that this connection cannot cancel. `None`: unreadable.
        of_others: RefCell<Option<Vec<BrokerOrderStatus>>>,
        /// Orders of this connection that arrive one by one, each right before
        /// the list of the others is read.
        arriving: RefCell<Vec<u64>>,
        /// What `find_order` knows, by client order id.
        known: RefCell<Vec<BrokerOrderStatus>>,
    }

    impl TestBroker {
        fn with_orders(ids: &[u64]) -> Self {
            Self::with_statuses(
                &ids.iter()
                    .map(|id| (*id, OrderState::Submitted, 1))
                    .collect::<Vec<_>>(),
            )
        }

        fn with_statuses(statuses: &[(u64, OrderState, u64)]) -> Self {
            Self {
                orders: RefCell::new(
                    statuses
                        .iter()
                        .map(|(id, status, remaining_quantity)| BrokerOrderStatus {
                            id: OrderId(*id),
                            symbol: None,
                            status: *status,
                            filled_quantity: 0,
                            remaining_quantity: *remaining_quantity,
                            avg_fill_price_cents: 0,
                            client_order_id: None,
                        })
                        .collect(),
                ),
                fail_open_attempts: Cell::new(0),
                fail_open_on_call: Cell::new(None),
                open_calls: Cell::new(0),
                fail_cancel: Cell::new(false),
                of_others: RefCell::new(Some(Vec::new())),
                arriving: RefCell::new(Vec::new()),
                known: RefCell::new(Vec::new()),
            }
        }
    }

    impl Broker for TestBroker {
        fn connect(&mut self) -> std::result::Result<(), BrokerError> {
            Ok(())
        }

        fn disconnect(&mut self) -> std::result::Result<(), BrokerError> {
            Ok(())
        }

        fn positions(&self) -> std::result::Result<Vec<Position>, BrokerError> {
            Ok(Vec::new())
        }

        fn account(&self) -> std::result::Result<Account, BrokerError> {
            Ok(Account {
                equity_cents: 0,
                buying_power_cents: 0,
                cash_cents: 0,
                gross_position_value_cents: 0,
            })
        }

        fn submit_order(&self, _order: &BrokerOrder) -> std::result::Result<OrderId, BrokerError> {
            Ok(OrderId(1))
        }

        fn order_status(&self, id: OrderId) -> std::result::Result<BrokerOrderStatus, BrokerError> {
            Ok(BrokerOrderStatus {
                id,
                symbol: None,
                status: OrderState::Submitted,
                filled_quantity: 0,
                remaining_quantity: 1,
                avg_fill_price_cents: 0,
                client_order_id: None,
            })
        }

        fn open_orders(&self) -> std::result::Result<Vec<BrokerOrderStatus>, BrokerError> {
            let call = self.open_calls.get() + 1;
            self.open_calls.set(call);
            if self.fail_open_on_call.get() == Some(call) {
                return Err(BrokerError::Connection("open orders unavailable".into()));
            }
            let remaining_failures = self.fail_open_attempts.get();
            if remaining_failures > 0 {
                self.fail_open_attempts.set(remaining_failures - 1);
                return Err(BrokerError::Connection("open orders unavailable".into()));
            }
            Ok(self.orders.borrow().clone())
        }

        fn open_orders_of_others(
            &self,
        ) -> std::result::Result<Vec<BrokerOrderStatus>, BrokerError> {
            if let Some(id) = self.arriving.borrow_mut().pop() {
                let order = Self::with_orders(&[id]).orders.into_inner();
                self.orders.borrow_mut().extend(order);
            }
            let others = self.of_others.borrow().clone();
            others.ok_or_else(|| BrokerError::Connection("no list".into()))
        }

        fn cancel_order(&self, id: OrderId) -> std::result::Result<(), BrokerError> {
            if self.fail_cancel.get() {
                return Err(BrokerError::Order("cancel failed".into()));
            }
            self.orders.borrow_mut().retain(|order| order.id != id);
            Ok(())
        }

        fn find_order(
            &self,
            _symbol: &Symbol,
            client_order_id: &str,
        ) -> std::result::Result<Option<BrokerOrderStatus>, BrokerError> {
            let known = self.known.borrow();
            let is_meant = |order: &&BrokerOrderStatus| {
                order.client_order_id.as_deref() == Some(client_order_id)
            };
            Ok(known.iter().find(is_meant).cloned())
        }

        fn quote(&self, symbol: &Symbol) -> std::result::Result<Quote, BrokerError> {
            Ok(Quote {
                symbol: *symbol,
                bid_cents: 0,
                ask_cents: 0,
                last_cents: 0,
                volume: 0,
                timestamp: SystemTime::now(),
            })
        }
    }

    #[test]
    #[cfg(not(feature = "guaranteed_kill_switch"))]
    fn test_default_kill_workflow_is_graceful_only() {
        assert_eq!(active_kill_workflow(), KillWorkflow::GracefulOnly);
    }

    #[test]
    #[cfg(feature = "guaranteed_kill_switch")]
    fn test_guaranteed_kill_switch_selects_two_phase_workflow() {
        assert_eq!(active_kill_workflow(), KillWorkflow::TwoPhase);
    }

    fn process_state_lock() -> &'static Mutex<()> {
        static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        LOCK.get_or_init(|| Mutex::new(()))
    }

    fn test_config_with_kill_timeout(timeout_secs: u64) -> Config {
        static REFUSED: LazyLock<RefusedPort> = LazyLock::new(RefusedPort::new);
        let port = REFUSED.addr().port();
        let toml = format!(
            r#"
[connection]
host = "127.0.0.1"
port = {port}
client_id = 100

[account]
id = "DU123456"
type = "margin"

[execution]
order_interval_ms = 100
limit_offset_bps = 5
order_timeout_secs = 300
max_orders_per_run = 50
quote_staleness_threshold_sec = 30

[risk]
max_position_pct = 0.25
max_leverage = 1.5
min_trade_usd = 100.0
max_trade_usd = 100000.0
allow_short = true
max_short_pct = 0.30

[cost]
commission_per_share = 0.0035
commission_min = 0.35
slippage_bps = 5

[logging]
dir = "./logs"
audit_file = "audit.jsonl"
clock_skew_threshold_sec = 30
max_jump_rate_sec_per_sec = 2.0

[kill]
timeout_secs = {timeout_secs}
"#
        );
        toml::from_str(&toml).expect("test config should parse")
    }

    #[test]
    fn timeout_defaults_to_config() {
        let config = test_config_with_kill_timeout(17);

        assert_eq!(
            kill_timeout_from_parts(&config, None, None),
            Duration::from_secs(17)
        );
    }

    #[test]
    fn timeout_uses_environment_override() {
        let config = test_config_with_kill_timeout(17);
        let timeout = kill_timeout_from_parts(&config, None, Some("19"));

        assert_eq!(timeout, Duration::from_secs(19));
    }

    #[test]
    fn timeout_uses_cli_override_before_environment() {
        let config = test_config_with_kill_timeout(17);
        let timeout = kill_timeout_from_parts(&config, Some(23), Some("19"));

        assert_eq!(timeout, Duration::from_secs(23));
    }

    #[test]
    fn timeout_ignores_invalid_environment_override() {
        let config = test_config_with_kill_timeout(17);
        let timeout = kill_timeout_from_parts(&config, None, Some("not-a-timeout"));

        assert_eq!(timeout, Duration::from_secs(17));
    }

    #[test]
    fn timeout_ignores_zero_environment_override() {
        let config = test_config_with_kill_timeout(17);
        let timeout = kill_timeout_from_parts(&config, None, Some("0"));

        assert_eq!(timeout, Duration::from_secs(17));
    }

    #[test]
    fn timeout_zero_cli_falls_through_to_environment() {
        let config = test_config_with_kill_timeout(17);
        let timeout = kill_timeout_from_parts(&config, Some(0), Some("19"));

        assert_eq!(timeout, Duration::from_secs(19));
    }

    #[test]
    fn timeout_zero_cli_falls_through_to_config_without_environment() {
        let config = test_config_with_kill_timeout(17);
        let timeout = kill_timeout_from_parts(&config, Some(0), None);

        assert_eq!(timeout, Duration::from_secs(17));
    }

    #[test]
    fn verify_no_dangling_orders_errors_for_missing_audit_log() {
        let path = std::path::PathBuf::from("/tmp/nanobook-missing-audit-log-for-test.jsonl");
        let _ = std::fs::remove_file(&path);

        assert!(verify_no_dangling_orders(&path).is_err());
    }

    #[test]
    fn verify_no_dangling_orders_handles_malformed_timestamp_and_logs_dangling() {
        let temp_file = NamedTempFile::new().unwrap();
        std::fs::write(
            temp_file.path(),
            r#"{"event":"order_submitted","ts":"not-a-time","symbol":"AAPL","action":"Buy","shares":1,"limit":12345,"ibkr_id":77}
"#,
        )
        .unwrap();

        let dangling = verify_no_dangling_orders(temp_file.path()).unwrap();

        assert_eq!(dangling.len(), 1);
        assert_eq!(dangling[0].symbol, "AAPL");
        assert_eq!(dangling[0].ibkr_id, 77);
    }

    #[test]
    #[cfg(unix)]
    fn wait_for_missing_process_reports_exited() {
        assert!(wait_for_process_exit(999_999, Duration::from_millis(1)).unwrap());
    }

    #[test]
    #[cfg(feature = "guaranteed_kill_switch")]
    fn run_kill_reports_nonexistent_pid_from_pid_file() {
        let _guard = match process_state_lock().lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        let original_dir = std::env::current_dir().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let mut config = test_config_with_kill_timeout(30);
        config.logging.dir = dir.path().join("logs").display().to_string();
        std::env::set_current_dir(dir.path()).unwrap();
        std::fs::write(pid_file::DEFAULT_PID_FILE, "999999").unwrap();

        let result = run_kill(&config);

        std::env::set_current_dir(original_dir).unwrap();

        // The lock is free, so no signal is tried, on Windows neither.
        assert!(
            matches!(&result, Err(Error::Aborted(message)) if message.contains("does not exist")),
            "{result:?}"
        );
    }

    /// The runner lives, and Windows has no signal to stop it with.
    #[test]
    #[cfg(windows)]
    fn a_live_runner_cannot_be_stopped_on_windows() {
        let _guard = match process_state_lock().lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        let dir = tempfile::tempdir().unwrap();
        let _cwd = CwdGuard(std::env::current_dir().unwrap());
        std::env::set_current_dir(dir.path()).unwrap();
        let mut config = test_config_with_kill_timeout(30);
        config.logging.dir = dir.path().join("logs").display().to_string();
        let _runner = runner_lock(std::process::id(), &config);

        let result = run_kill(&config);

        assert!(
            matches!(&result, Err(Error::Aborted(message)) if message.contains("not supported on Windows")),
            "{result:?}"
        );
    }

    #[test]
    #[cfg(feature = "guaranteed_kill_switch")]
    fn run_kill_reports_missing_pid_file() {
        let _guard = match process_state_lock().lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        let original_dir = std::env::current_dir().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let mut config = test_config_with_kill_timeout(30);
        config.logging.dir = dir.path().join("logs").display().to_string();
        std::env::set_current_dir(dir.path()).unwrap();

        let result = run_kill(&config);

        std::env::set_current_dir(original_dir).unwrap();
        assert!(
            matches!(result, Err(Error::Aborted(message)) if message.contains("PID file not found"))
        );
    }

    #[test]
    fn test_broker_stub_methods_return_defaults() {
        let mut broker = TestBroker::with_orders(&[7]);
        broker.connect().unwrap();
        broker.disconnect().unwrap();
        assert_eq!(broker.positions().unwrap().len(), 0);
        assert_eq!(broker.account().unwrap().cash_cents, 0);
        let order = BrokerOrder {
            symbol: Symbol::new("AAPL"),
            side: nanobook_broker::types::BrokerSide::Buy,
            quantity: 1,
            order_type: nanobook_broker::types::BrokerOrderType::Market,
            client_order_id: None,
        };
        assert_eq!(broker.submit_order(&order).unwrap(), OrderId(1));
        assert_eq!(broker.order_status(OrderId(7)).unwrap().id, OrderId(7));
        assert_eq!(
            broker.quote(&Symbol::new("AAPL")).unwrap().symbol,
            Symbol::new("AAPL")
        );
    }

    #[cfg(feature = "guaranteed_kill_switch")]
    fn event_names(audit_path: &Path) -> Vec<String> {
        crate::audit::parse_audit_events(audit_path)
            .unwrap()
            .into_iter()
            .map(|event| event.event)
            .collect()
    }

    #[cfg(feature = "guaranteed_kill_switch")]
    fn report(cancelled: &[u64], remaining: &[u64], verified: bool) -> ForcefulCancelReport {
        ForcefulCancelReport {
            attempts: 2,
            cancelled_order_ids: cancelled.to_vec(),
            remaining_order_ids: remaining.to_vec(),
            errors: vec![],
            verified,
            orders_of_others: Some(0),
            orders_not_over: Vec::new(),
        }
    }

    #[cfg(feature = "guaranteed_kill_switch")]
    fn exit(gone: bool) -> RunnerExit {
        if gone {
            RunnerExit::Gone(None)
        } else {
            RunnerExit::Alive
        }
    }

    #[test]
    #[cfg(feature = "guaranteed_kill_switch")]
    fn a_runner_that_exits_is_not_forced() {
        let dir = tempfile::tempdir().unwrap();
        let audit_path = dir.path().join("audit.jsonl");
        let mut log = KillLog::from(AuditLog::open_in(&audit_path, dir.path()));
        stop_runner(
            &mut log,
            4242,
            Duration::from_secs(30),
            |_| Ok(()),
            |_, _| Ok(RunnerExit::Gone(None)),
            |_| panic!("the runner ended on its own"),
        )
        .unwrap();
        assert_eq!(
            event_names(&audit_path),
            ["kill_phase1_started", "kill_phase1_completed"]
        );
    }

    /// A hung runner can still send orders, and the gateway refuses a second
    /// connection with its client id. It must be gone before the cancel.
    #[test]
    #[cfg(feature = "guaranteed_kill_switch")]
    fn a_hung_runner_is_forced_to_stop_before_phase_2() {
        let dir = tempfile::tempdir().unwrap();
        let audit_path = dir.path().join("audit.jsonl");
        let mut log = KillLog::from(AuditLog::open_in(&audit_path, dir.path()));
        let forced = Cell::new(0);
        let stopped = stop_runner(
            &mut log,
            4242,
            Duration::from_secs(30),
            |_| Ok(()),
            |_, _| Ok(exit(forced.get() > 0)),
            |pid| {
                assert_eq!(pid, 4242);
                forced.set(forced.get() + 1);
                Ok(())
            },
        )
        .unwrap();
        assert!(stopped.forced);
        assert_eq!(forced.get(), 1);
        assert_eq!(
            event_names(&audit_path),
            ["kill_phase1_started", "kill_runner_forced"]
        );

        let error = stop_runner(
            &mut log,
            4242,
            Duration::from_secs(30),
            |_| Ok(()),
            |_, _| Ok(RunnerExit::Alive),
            |_| Ok(()),
        )
        .unwrap_err();
        assert!(error.to_string().contains("still alive"), "{error}");
    }

    #[test]
    #[cfg(feature = "guaranteed_kill_switch")]
    fn a_refused_signal_is_an_error_only_while_the_runner_lives() {
        let dir = tempfile::tempdir().unwrap();
        let audit_path = dir.path().join("audit.jsonl");
        let mut log = KillLog::from(AuditLog::open_in(&audit_path, dir.path()));
        for gone in [true, false] {
            let result = stop_runner(
                &mut log,
                4242,
                Duration::from_secs(30),
                |_| Err(Error::Aborted("no signal".into())),
                |_, _| Ok(exit(gone)),
                |_| panic!("not reached"),
            );
            assert_eq!(result.is_ok(), gone);
        }
    }

    #[test]
    #[cfg(feature = "guaranteed_kill_switch")]
    fn the_broker_is_checked_after_a_clean_exit() {
        let dir = tempfile::tempdir().unwrap();
        let audit_path = dir.path().join("audit.jsonl");
        let mut log = KillLog::from(AuditLog::open_in(&audit_path, dir.path()));
        let started = std::time::Instant::now();
        cancel_at_broker(&mut log, &found(Some(1), None), false, started, || {
            Ok(report(&[], &[], true))
        })
        .unwrap();

        assert_eq!(
            event_names(&audit_path),
            [
                "kill_phase2_started",
                "kill_phase2_completed",
                "kill_completed"
            ]
        );
        let events = crate::audit::parse_audit_events(&audit_path).unwrap();
        assert_eq!(events[2].data["method"], "graceful");
    }

    #[test]
    #[cfg(feature = "guaranteed_kill_switch")]
    fn cancelled_orders_are_reported_as_forced() {
        let dir = tempfile::tempdir().unwrap();
        let audit_path = dir.path().join("audit.jsonl");
        let mut log = KillLog::from(AuditLog::open_in(&audit_path, dir.path()));
        let started = std::time::Instant::now();
        cancel_at_broker(&mut log, &found(None, None), false, started, || {
            Ok(report(&[10, 11], &[], true))
        })
        .unwrap();
        // Nothing to cancel, but the runner did not stop on its own.
        cancel_at_broker(&mut log, &found(Some(1), None), true, started, || {
            Ok(report(&[], &[], true))
        })
        .unwrap();

        let events = crate::audit::parse_audit_events(&audit_path).unwrap();
        assert_eq!(events[5].data["method"], "forced");
        assert_eq!(events[1].data["orders_cancelled_count"], 2);
        assert_eq!(events[2].data["method"], "forced");
    }

    #[test]
    #[cfg(feature = "guaranteed_kill_switch")]
    fn orders_that_remain_are_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let audit_path = dir.path().join("audit.jsonl");
        let mut log = KillLog::from(AuditLog::open_in(&audit_path, dir.path()));
        let started = std::time::Instant::now();
        let error = cancel_at_broker(&mut log, &found(Some(1), None), false, started, || {
            Ok(report(&[10], &[11], true))
        })
        .unwrap_err();
        assert!(error.to_string().contains("1 orders remain"), "{error}");

        let events = crate::audit::parse_audit_events(&audit_path).unwrap();
        assert_eq!(events[1].data["orders_remaining_count"], 1);
        assert_eq!(events[1].data["remaining_order_ids"][0], 11);
        assert_eq!(events[2].data["orders_remaining_count"], 1);
    }

    #[test]
    #[cfg(feature = "guaranteed_kill_switch")]
    fn a_kill_counts_the_open_orders_of_other_clients() {
        let broker = TestBroker::with_orders(&[]);
        let rows = [
            (1, OrderState::Submitted, 5),
            (2, OrderState::Held, 0),
            (3, OrderState::Filled, 0),
        ];
        *broker.of_others.borrow_mut() = Some(TestBroker::with_statuses(&rows).orders.into_inner());
        let report = cancel_and_look_again(&broker, &mut thread::sleep, |_| {});
        assert!(report.succeeded());
        assert_eq!(report.orders_of_others, Some(2));

        // Without that list the kill still did its own work, and says so.
        *broker.of_others.borrow_mut() = None;
        let report = cancel_and_look_again(&broker, &mut thread::sleep, |_| {});
        assert!(report.succeeded());
        assert_eq!(report.orders_of_others, None);
        assert!(report.errors[0].contains("orders of other clients"));

        let dir = tempfile::tempdir().unwrap();
        let audit_path = dir.path().join("audit.jsonl");
        let mut log = KillLog::from(AuditLog::open_in(&audit_path, dir.path()));
        let started = std::time::Instant::now();
        cancel_at_broker(&mut log, &found(Some(1), None), false, started, || {
            Ok(ForcefulCancelReport {
                orders_of_others: Some(2),
                ..report
            })
        })
        .unwrap();
        let events = crate::audit::parse_audit_events(&audit_path).unwrap();
        assert_eq!(events[1].data["orders_of_others_count"], 2);
    }

    /// A live process that was not stopped can send new orders. The last record
    /// of the kill must say so, and not only the exit code.
    #[test]
    #[cfg(feature = "guaranteed_kill_switch")]
    fn a_process_that_was_not_stopped_is_in_the_last_record() {
        let dir = tempfile::tempdir().unwrap();
        let audit_path = dir.path().join("audit.jsonl");
        let mut log = KillLog::from(AuditLog::open_in(&audit_path, dir.path()));
        let started = std::time::Instant::now();
        let error = cancel_at_broker(&mut log, &found(None, Some(4242)), false, started, || {
            Ok(report(&[], &[], true))
        })
        .unwrap_err()
        .to_string();
        assert!(error.contains("4242 was not stopped"), "{error}");

        let events = crate::audit::parse_audit_events(&audit_path).unwrap();
        assert_eq!(events[2].event, "kill_completed");
        assert_eq!(events[2].data["error_messages"][0], error);
    }

    /// A full disk must not keep the orders at the broker.
    #[test]
    #[cfg(feature = "guaranteed_kill_switch")]
    fn a_kill_without_an_audit_log_does_its_work_and_says_so() {
        // A disk that refuses the sync of a directory stops a run, but no kill.
        if cfg!(unix) {
            let missing = Path::new("no-such-directory/audit.jsonl");
            let refused = crate::audit::sync_directory_of(missing).unwrap_err();
            a_kill_ends_well_without_its_log(refused.into(), "cannot be brought");
        }
        a_kill_ends_well_without_its_log(Error::Aborted("no log".into()), "no log");
    }

    #[cfg(feature = "guaranteed_kill_switch")]
    fn a_kill_ends_well_without_its_log(reason: Error, text: &str) {
        let mut log = KillLog::from(Err(reason));
        let stopped = stop_runner(
            &mut log,
            4242,
            Duration::from_secs(30),
            |_| Ok(()),
            |_, _| Ok(exit(true)),
            |_| Ok(()),
        );
        assert!(stopped.is_ok());
        let is_asked = Cell::new(false);
        let started = std::time::Instant::now();
        let result = cancel_at_broker(&mut log, &found(Some(4242), None), false, started, || {
            is_asked.set(true);
            Ok(report(&[7], &[], true))
        });
        assert!(result.is_ok() && is_asked.get());
        let error = log.finish(result).unwrap_err().to_string();
        assert!(error.contains("The kill is done"), "{error}");
        assert!(error.contains(text), "{error}");
    }

    /// Without a complete read of the open orders the kill is not a success.
    #[test]
    #[cfg(feature = "guaranteed_kill_switch")]
    fn an_unread_order_list_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let audit_path = dir.path().join("audit.jsonl");
        let mut log = KillLog::from(AuditLog::open_in(&audit_path, dir.path()));
        let started = std::time::Instant::now();
        for unread in [
            Ok(report(&[], &[], false)),
            Err(Error::Connection("refused".into())),
        ] {
            let error =
                cancel_at_broker(&mut log, &found(Some(1), None), false, started, || unread)
                    .unwrap_err();
            assert!(error.to_string().contains("could not be read"), "{error}");
        }
        let events = crate::audit::parse_audit_events(&audit_path).unwrap();
        assert_eq!(events[1].data["verified"], false);
        assert_eq!(
            events[4].data["error_messages"][0],
            "IBKR connection error: refused"
        );
    }

    /// The system can give the PID of a crashed rebalancer to another program.
    #[test]
    #[cfg(unix)]
    fn a_stale_pid_file_never_signals_the_process_it_names() {
        let _lock = match process_state_lock().lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        let dir = tempfile::tempdir().unwrap();
        let _cwd = CwdGuard(std::env::current_dir().unwrap());
        std::env::set_current_dir(dir.path()).unwrap();
        let mut config = test_config_with_kill_timeout(1);
        config.connection.port = 1;
        config.logging.dir = dir.path().join("logs").display().to_string();
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        std::fs::write(pid_file::DEFAULT_PID_FILE, child.id().to_string()).unwrap();

        let error = run_kill(&config).unwrap_err();

        let still_running = child.try_wait().unwrap().is_none();
        let _ = child.kill();
        let _ = child.wait();
        assert!(still_running, "an unrelated process was stopped");
        // It can also be an old rebalancer, which took no lock. Then "stale"
        // would be wrong.
        assert!(
            error.to_string().contains("is alive but does not"),
            "{error}"
        );
        let error = run_kill(&config).unwrap_err();
        assert!(error.to_string().contains("stale"), "{error}");
    }

    /// The first kill holds the lock of the rebalancer, and the PID file is from
    /// before a crash: it names a program that has the same PID now.
    #[test]
    #[cfg(unix)]
    fn a_second_kill_never_signals_the_process_that_a_stale_pid_file_names() {
        let _lock = match process_state_lock().lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        let dir = tempfile::tempdir().unwrap();
        let _cwd = CwdGuard(std::env::current_dir().unwrap());
        std::env::set_current_dir(dir.path()).unwrap();
        // This "gateway" of the test never answers, so the first kill works on.
        let gateway = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut config = test_config_with_kill_timeout(1);
        config.connection.host = "127.0.0.1".into();
        config.connection.port = gateway.local_addr().unwrap().port();
        config.logging.dir = dir.path().join("logs").display().to_string();
        let mut child = std::process::Command::new("sleep")
            .arg("60")
            .spawn()
            .unwrap();
        std::fs::write(pid_file::DEFAULT_PID_FILE, child.id().to_string()).unwrap();

        #[cfg(feature = "guaranteed_kill_switch")]
        let (first, connection) = {
            let config = config.clone();
            let first = thread::spawn(move || run_kill(&config));
            (first, gateway.accept().unwrap())
        };
        // The kill without a broker is done at once. So the test takes its locks.
        #[cfg(not(feature = "guaranteed_kill_switch"))]
        let first = {
            let pid_path = Path::new(pid_file::DEFAULT_PID_FILE);
            let only_kill = pid_file::lock_kill(pid_path).unwrap();
            let found = find_runner(pid_path).unwrap();
            assert!(matches!(found, Runner::Gone { .. }));
            (only_kill, found)
        };
        let second = run_kill(&config);

        let still_running = child.try_wait().unwrap().is_none();
        let _ = child.kill();
        let _ = child.wait();
        #[cfg(feature = "guaranteed_kill_switch")]
        {
            drop((connection, gateway));
            first.join().unwrap().unwrap_err();
        }
        #[cfg(not(feature = "guaranteed_kill_switch"))]
        drop((first, gateway));
        assert!(still_running, "an unrelated process was stopped");
        let error = second.unwrap_err().to_string();
        assert!(error.contains("Another kill command works"), "{error}");
        // It works again when the first one is done.
        let error = run_kill(&config).unwrap_err().to_string();
        assert!(error.contains("stale"), "{error}");
    }

    #[test]
    fn an_order_without_a_known_end_is_dangling() {
        let log = |lines: &[&str]| {
            let file = NamedTempFile::new().unwrap();
            let text: String = lines
                .iter()
                .map(|line| {
                    let (event, symbol) = line.split_once(' ').unwrap();
                    format!(
                        r#"{{"event":"{event}","ts":"2024-01-01T00:00:00Z","symbol":"{symbol}","shares":5,"limit":1.0,"ibkr_id":3}}"#
                    ) + "\n"
                })
                .collect();
            std::fs::write(file.path(), text).unwrap();
            let mut symbols: Vec<String> = verify_no_dangling_orders(file.path())
                .unwrap()
                .into_iter()
                .map(|order| order.symbol)
                .collect();
            symbols.sort();
            symbols
        };
        for announced in ["order_intent A", "order_sending A"] {
            assert_eq!(log(&[announced]), ["A"]);
            assert_eq!(log(&[announced, "order_unconfirmed A"]), ["A"]);
            assert_eq!(log(&[announced, "order_submitted A"]), ["A"]);
            assert!(log(&[announced, "order_submitted A", "order_filled A"]).is_empty());
            assert!(log(&[announced, "order_failed A"]).is_empty());
            // A later run does not hide the order of an earlier one.
            assert_eq!(log(&[announced, "order_intent B", "order_failed B"]), ["A"]);
        }
    }

    /// The log of a run for account U1 that left three orders without a known
    /// end, and of what follows.
    fn dangling_after(following: &str) -> Vec<String> {
        let log = format!(
            r#"{{"event":"run_started","ts":"2024-01-01T00:00:00Z","account":"U1"}}
{{"event":"order_sending","ts":"2024-01-01T00:00:00Z","symbol":"A","client_order_id":"a"}}
{{"event":"order_submitted","ts":"2024-01-01T00:00:00Z","symbol":"A","ibkr_id":2}}
{{"event":"order_sending","ts":"2024-01-01T00:00:00Z","symbol":"B","client_order_id":"b"}}
{{"event":"order_submitted","ts":"2024-01-01T00:00:00Z","symbol":"B","ibkr_id":3}}
{{"event":"order_sending","ts":"2024-01-01T00:00:00Z","symbol":"C","client_order_id":"c"}}
{following}"#
        );
        let file = NamedTempFile::new().unwrap();
        std::fs::write(file.path(), log).unwrap();
        verify_no_dangling_orders(file.path())
            .unwrap()
            .into_iter()
            .map(|order| order.symbol)
            .collect()
    }

    #[test]
    fn a_start_check_settles_nothing() {
        let check = |fields: &str| {
            dangling_after(&format!(
                r#"{{"event":"run_started","ts":"2024-01-02T00:00:00Z","account":"U1"}}
{{"event":"open_orders_checked","ts":"2024-01-02T00:00:00Z",{fields}}}"#
            ))
        };
        // An order that the broker does not show can still be on its way.
        for symbols in ["", r#""B""#, "null"] {
            let left = check(&format!(
                r#""account":"U1","count":0,"symbols":[{symbols}]"#
            ));
            assert_eq!(left, ["A", "B", "C"]);
        }
        // Orders of another account say nothing about this one.
        let other = check(r#""account":"U2","count":0,"symbols":[]"#);
        assert_eq!(other, ["A", "B", "C"]);
        assert_eq!(check(r#""count":0"#), ["A", "B", "C"]);
    }

    /// The client order id does not contain the account, and two accounts can
    /// have the same broker order id.
    #[test]
    fn an_answer_for_one_account_never_settles_the_order_of_another() {
        let run = |account: &str, id: i32| {
            format!(
                r#"{{"event":"run_started","ts":"2024-01-01T00:00:00Z","account":"{account}"}}
{{"event":"order_sending","ts":"2024-01-01T00:00:00Z","symbol":"A","client_order_id":"x"}}
{{"event":"order_submitted","ts":"2024-01-01T00:00:00Z","symbol":"A","ibkr_id":{id}}}
"#
            )
        };
        let next_run = r#"{"event":"run_started","ts":"2024-01-02T00:00:00Z","account":"U1"}
{"event":"open_orders_checked","ts":"2024-01-02T00:00:00Z","account":"U1","count":0,"symbols":[]}"#;
        for (settled, ids) in [
            (
                r#""event":"order_filled","client_order_id":"x","ibkr_id":10"#,
                (10, 20),
            ),
            (r#""event":"order_failed","client_order_id":"x""#, (10, 20)),
            (r#""event":"order_filled","ibkr_id":10"#, (10, 10)),
        ] {
            let log = format!(
                r#"{}{}{{{settled},"ts":"2024-01-01T00:00:00Z","account":"U1"}}
{next_run}"#,
                run("U1", ids.0),
                run("U2", ids.1),
            );
            let file = NamedTempFile::new().unwrap();
            std::fs::write(file.path(), log).unwrap();
            let dangling = verify_no_dangling_orders(file.path()).unwrap();
            assert_eq!(dangling.len(), 1, "{settled}: {dangling:?}");
            assert_eq!(dangling[0].ibkr_id, ids.1);
        }
    }

    /// The next run can stop before it reads the broker's open orders.
    #[test]
    fn a_new_run_alone_settles_nothing() {
        let run = r#"{"event":"run_started","ts":"2024-01-02T00:00:00Z","account":"U1"}"#;
        assert_eq!(dangling_after(run), ["A", "B", "C"]);
        // Its failed order is not the open order of the earlier run.
        let failed = format!(
            r#"{run}
{{"event":"order_sending","ts":"2024-01-02T00:00:00Z","symbol":"D","client_order_id":"d"}}
{{"event":"order_failed","ts":"2024-01-02T00:00:00Z"}}
{{"event":"order_failed","ts":"2024-01-02T00:00:00Z","error_type":"not_sent"}}"#
        );
        assert_eq!(dangling_after(&failed), ["A", "B", "C"]);
        // `recover` names the order that it settled.
        let recovered = format!(
            r#"{run}
{{"event":"order_failed","ts":"2024-01-02T00:00:00Z","symbol":"C","client_order_id":"c"}}"#
        );
        assert_eq!(dangling_after(&recovered), ["A", "B"]);
    }

    #[test]
    fn an_unreadable_audit_line_is_an_error_not_an_empty_list() {
        let file = NamedTempFile::new().unwrap();
        std::fs::write(file.path(), "{\"event\":\"order_subm").unwrap();
        assert!(verify_no_dangling_orders(file.path()).is_err());
    }

    #[test]
    fn cancellable_open_orders_filters_terminal_and_zero_remaining_orders() {
        let orders = vec![
            BrokerOrderStatus {
                id: OrderId(1),
                symbol: None,
                status: OrderState::Pending,
                filled_quantity: 0,
                remaining_quantity: 1,
                avg_fill_price_cents: 0,
                client_order_id: None,
            },
            BrokerOrderStatus {
                id: OrderId(2),
                symbol: None,
                status: OrderState::Submitted,
                filled_quantity: 0,
                remaining_quantity: 1,
                avg_fill_price_cents: 0,
                client_order_id: None,
            },
            BrokerOrderStatus {
                id: OrderId(3),
                symbol: None,
                status: OrderState::PartiallyFilled,
                filled_quantity: 1,
                remaining_quantity: 1,
                avg_fill_price_cents: 0,
                client_order_id: None,
            },
            BrokerOrderStatus {
                id: OrderId(4),
                symbol: None,
                status: OrderState::Filled,
                filled_quantity: 1,
                remaining_quantity: 0,
                avg_fill_price_cents: 0,
                client_order_id: None,
            },
            BrokerOrderStatus {
                id: OrderId(5),
                symbol: None,
                status: OrderState::Cancelled,
                filled_quantity: 0,
                remaining_quantity: 0,
                avg_fill_price_cents: 0,
                client_order_id: None,
            },
            BrokerOrderStatus {
                id: OrderId(6),
                symbol: None,
                status: OrderState::Submitted,
                filled_quantity: 1,
                remaining_quantity: 0,
                avg_fill_price_cents: 0,
                client_order_id: None,
            },
            // IBKR reports an order that it holds as inactive. It can come back.
            BrokerOrderStatus {
                id: OrderId(7),
                symbol: None,
                status: OrderState::Held,
                filled_quantity: 0,
                remaining_quantity: 0,
                avg_fill_price_cents: 0,
                client_order_id: None,
            },
        ];

        let ids: Vec<_> = cancellable_open_orders(orders)
            .into_iter()
            .map(|order| order.id.0)
            .collect();

        assert_eq!(ids, vec![1, 2, 3, 7]);
    }

    #[test]
    #[cfg(feature = "guaranteed_kill_switch")]
    fn an_order_that_arrives_after_the_first_look_is_cancelled_too() {
        let late = |id: u64| TestBroker::with_orders(&[id]).orders.into_inner();
        let broker = TestBroker::with_orders(&[]);
        let report = cancel_and_look_again(&broker, &mut thread::sleep, |_| {
            broker.orders.borrow_mut().extend(late(8));
        });
        assert!(report.succeeded());
        assert_eq!(report.cancelled_order_ids, [8]);

        let broker = TestBroker::with_orders(&[7]);
        let report = cancel_and_look_again(&broker, &mut thread::sleep, |_| {
            broker.orders.borrow_mut().extend(late(8));
            broker.fail_open_on_call.set(None);
        });
        assert!(report.succeeded());
        assert_eq!(report.cancelled_order_ids, [7, 8]);
        assert!(broker.orders.borrow().is_empty());
    }

    #[test]
    fn a_limit_is_shown_to_the_cent() {
        let event = serde_json::json!({"symbol": "A", "action": "BUY", "shares": 5});
        let mut order = dangling_order_from(&event, None).unwrap();
        for (cents, text) in [
            (9_007_199_254_740_993, "BUY 5 A @ $90071992547409.93, "),
            (16_005, "@ $160.05, "),
            (-7, "@ -$0.07, "),
        ] {
            order.limit_price_cents = cents;
            assert!(order.to_string().contains(text), "{order}");
        }
    }

    /// It is in the log before it is sent, so an empty list is not the end of it.
    #[test]
    #[cfg(feature = "guaranteed_kill_switch")]
    fn a_kill_fails_while_an_order_in_the_log_has_no_known_end() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = test_config_with_kill_timeout(1);
        config.logging.dir = dir.path().to_str().unwrap().into();
        let path = config.audit_path();
        let broker = TestBroker::with_orders(&[]);
        let kill = || cancel_and_account_for(&broker, &config, &|_| {});
        let show = |status: OrderState| {
            let mut order = TestBroker::with_statuses(&[(9, status, 5)])
                .orders
                .into_inner();
            order[0].client_order_id = Some("nb-1".into());
            *broker.known.borrow_mut() = order;
        };
        assert!(
            kill().succeeded(),
            "without a log, no run has sent anything"
        );

        let line = |account: &str, id: &str| {
            format!(
                r#"{{"ts":"2026-12-28T10:00:00Z","event":"order_sending","account":"{account}","symbol":"AAPL","client_order_id":"{id}","action":"BUY","shares":5,"limit":10.0}}
"#
            )
        };
        std::fs::write(&path, line("DU999999", "nb-9")).unwrap();
        assert!(kill().succeeded(), "the order of another account");

        let log = line("DU123456", "nb-1");
        std::fs::write(&path, &log).unwrap();
        let unlisted = kill();
        assert_eq!(unlisted.orders_not_over.len(), 1);
        assert!(unlisted.orders_not_over[0].contains("AAPL"));
        let error = kill_result(&unlisted, Some(4242)).unwrap_err().to_string();
        for part in ["nb-1", "rebalancer settle", "4242 was not stopped"] {
            assert!(error.contains(part), "{error}");
        }
        show(OrderState::Submitted);
        assert!(kill().orders_not_over[0].contains("is live"));
        for over in [
            OrderState::Filled,
            OrderState::Cancelled,
            OrderState::Rejected,
        ] {
            show(over);
            assert!(kill().succeeded(), "{over:?}");
        }
        assert_eq!(std::fs::read_to_string(&path).unwrap(), log);

        // A person settled it. The broker is not asked again.
        broker.known.borrow_mut().clear();
        assert!(!kill().succeeded());
        let answer = r#""sent_at":"2026-12-28T10:00:00Z","event":"order_settled""#;
        let settled = log.replace(r#""event":"order_sending""#, answer);
        std::fs::write(&path, format!("{log}{settled}")).unwrap();
        assert!(kill().succeeded());
        show(OrderState::Cancelled);

        // The answer can be about the order of the earlier run.
        let start = "{\"ts\":\"2026-12-28T11:00:00Z\",\"event\":\"run_started\",\"account\":\"DU123456\"}\n";
        std::fs::write(&path, format!("{log}{start}{log}")).unwrap();
        assert!(!kill().succeeded());

        std::fs::write(&path, &log[..40]).unwrap();
        assert!(kill().orders_not_over[0].contains("cannot be read"));
    }

    /// It arrives while the kill reads the orders of others.
    #[test]
    #[cfg(feature = "guaranteed_kill_switch")]
    fn an_order_that_only_the_last_list_shows_is_cancelled_too() {
        let broker = TestBroker::with_orders(&[]);
        broker.arriving.borrow_mut().extend([9, 8]);
        let report = cancel_and_look_again(&broker, &mut |_| {}, |_| {});
        assert!(report.succeeded());
        assert!(broker.orders.borrow().is_empty());
        assert_eq!(report.cancelled_order_ids, [8, 9]);
        assert_eq!(report.orders_of_others, Some(0));

        // They do not end. The number of the others is then not known.
        broker.arriving.borrow_mut().extend(10..30);
        let report = cancel_and_look_again(&broker, &mut |_| {}, |_| {});
        assert!(broker.orders.borrow().is_empty());
        assert_eq!(report.orders_of_others, None);

        // It cannot be cancelled.
        let broker = TestBroker::with_orders(&[]);
        broker.arriving.borrow_mut().push(8);
        broker.fail_cancel.set(true);
        let report = cancel_and_look_again(&broker, &mut |_| {}, |_| {});
        assert!(!report.succeeded());
        assert_eq!(report.remaining_order_ids, [8]);
    }

    #[test]
    fn forceful_cancel_ignores_non_cancellable_open_orders() {
        let broker = TestBroker::with_statuses(&[
            (1, OrderState::Filled, 0),
            (2, OrderState::Cancelled, 0),
            (3, OrderState::Submitted, 0),
        ]);
        let report = forceful_cancel_open_orders_with_retry(&broker, 1, |_| {});

        assert!(report.succeeded());
        assert!(report.cancelled_order_ids.is_empty());
        assert_eq!(report.attempts, 1);
    }

    #[test]
    fn forceful_cancel_reports_query_failure_after_max_retries() {
        let broker = TestBroker::with_orders(&[10]);
        broker.fail_open_attempts.set(3);
        let mut slept = Vec::new();
        let report = forceful_cancel_open_orders_with_retry(&broker, 2, |attempt| {
            slept.push(attempt);
        });

        assert_eq!(report.attempts, 3);
        assert_eq!(slept, vec![0, 1]);
        assert_eq!(report.errors.len(), 3);
        assert!(report.cancelled_order_ids.is_empty());
        // The orders were never read, so nothing is known about them.
        assert!(!report.verified);
        assert!(!report.succeeded());
    }

    #[test]
    fn forceful_cancel_keeps_previous_remaining_when_final_verification_fails() {
        let broker = TestBroker::with_orders(&[10]);
        broker.fail_open_on_call.set(Some(2));
        broker.fail_cancel.set(true);
        let report = forceful_cancel_open_orders_with_retry(&broker, 0, |_| {});

        assert!(!report.succeeded());
        assert_eq!(report.remaining_order_ids, vec![10]);
        assert!(
            report
                .errors
                .iter()
                .any(|error| error.contains("final open_orders verification failed"))
        );
    }

    #[test]
    fn forceful_cancel_default_wrapper_uses_retry_policy() {
        let broker = TestBroker::with_orders(&[]);
        broker.fail_open_attempts.set(1);
        let report = forceful_cancel_open_orders(&broker);

        assert!(report.succeeded());
        assert_eq!(report.attempts, 2);
    }

    #[test]
    fn forceful_cancel_cancels_all_open_orders() {
        let broker = TestBroker::with_orders(&[10, 11]);
        let report = forceful_cancel_open_orders_with_retry(&broker, 1, |_| {});

        assert!(report.succeeded());
        assert_eq!(report.cancelled_order_ids, vec![10, 11]);
        assert!(broker.open_orders().unwrap_or_default().is_empty());
    }

    #[test]
    fn forceful_cancel_retries_open_order_query_failure() {
        let broker = TestBroker::with_orders(&[42]);
        broker.fail_open_attempts.set(1);
        let mut sleeps = Vec::new();
        let report = forceful_cancel_open_orders_with_retry(&broker, 2, |attempt| {
            sleeps.push(attempt);
        });

        assert!(report.succeeded());
        assert_eq!(report.attempts, 3);
        assert_eq!(sleeps, vec![0, 1]);
        assert!(
            report
                .errors
                .iter()
                .any(|error| error.contains("open_orders"))
        );
    }

    #[test]
    fn forceful_cancel_reports_remaining_orders_after_cancel_failure() {
        let broker = TestBroker::with_orders(&[99]);
        broker.fail_cancel.set(true);
        let report = forceful_cancel_open_orders_with_retry(&broker, 1, |_| {});

        assert!(!report.succeeded());
        assert_eq!(report.remaining_order_ids, vec![99]);
        assert!(
            report
                .errors
                .iter()
                .any(|error| error.contains("cancel order 99"))
        );
    }

    #[test]
    #[cfg(unix)]
    fn test_send_sigterm_to_child_process() {
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        send_sigterm(child.id()).unwrap();
        let _ = child.wait().unwrap();
    }

    #[test]
    #[cfg(unix)]
    fn test_send_sigterm_to_nonexistent_process() {
        // Try to send SIGTERM to a non-existent process
        let result = send_sigterm(999999);
        assert!(result.is_err());
    }

    #[test]
    fn test_verify_no_dangling_orders_empty_log() {
        let temp_file = NamedTempFile::new().unwrap();
        std::fs::write(temp_file.path(), "").unwrap();

        let result = verify_no_dangling_orders(temp_file.path());
        assert!(result.is_ok());
        assert!(result.unwrap().is_empty());
    }

    #[test]
    fn test_verify_no_dangling_orders_with_filled_orders() {
        let temp_file = NamedTempFile::new().unwrap();
        let audit_log = r#"{"event":"order_submitted","ts":"2024-01-01T00:00:00Z","symbol":"AAPL","action":"Buy","shares":100,"limit":150.00,"ibkr_id":1}
{"event":"order_filled","ts":"2024-01-01T00:00:01Z","symbol":"AAPL","ibkr_id":1,"filled":100,"avg_price":150.00}"#;
        std::fs::write(temp_file.path(), audit_log).unwrap();

        let result = verify_no_dangling_orders(temp_file.path());
        assert!(result.is_ok());
        assert!(result.unwrap().is_empty());
    }

    #[test]
    fn test_verify_no_dangling_orders_with_dangling_orders() {
        let temp_file = NamedTempFile::new().unwrap();
        let audit_log = r#"{"event":"order_submitted","ts":"2024-01-01T00:00:00Z","symbol":"AAPL","action":"Buy","shares":100,"limit":150.00,"ibkr_id":1}
{"event":"order_submitted","ts":"2024-01-01T00:00:01Z","symbol":"MSFT","action":"Sell","shares":50,"limit":400.00,"ibkr_id":2}"#;
        std::fs::write(temp_file.path(), audit_log).unwrap();

        let result = verify_no_dangling_orders(temp_file.path());
        assert!(result.is_ok());
        let dangling = result.unwrap();
        assert_eq!(dangling.len(), 2);
        // Don't depend on HashMap order - just check that both symbols are present
        let symbols: Vec<&str> = dangling.iter().map(|o| o.symbol.as_str()).collect();
        assert!(symbols.contains(&"AAPL"));
        assert!(symbols.contains(&"MSFT"));
    }

    #[test]
    fn an_unreadable_ibkr_id_is_an_error() {
        for id in ["9223372036854775808", "2147483648", "\"7\"", "1.5"] {
            let temp_file = NamedTempFile::new().unwrap();
            let event = format!(
                r#"{{"event":"order_submitted","ts":"2024-01-01T00:00:00Z","symbol":"AAPL","action":"Buy","shares":100,"limit":150.00,"ibkr_id":{id}}}"#
            );
            std::fs::write(temp_file.path(), event).unwrap();
            assert!(verify_no_dangling_orders(temp_file.path()).is_err(), "{id}");
        }
    }

    #[test]
    fn kill_timeout_cli_overrides_config() {
        let config = test_config_with_kill_timeout(17);
        assert_eq!(
            kill_timeout_from_sources(&config, Some(23)),
            Duration::from_secs(23)
        );
    }

    #[test]
    #[cfg(unix)]
    fn wait_for_live_process_times_out() {
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let result = wait_for_process_exit(child.id(), Duration::from_millis(100));
        let _ = child.kill();
        let _ = child.wait();
        assert!(!result.unwrap());
    }

    #[test]
    #[cfg(unix)]
    fn wait_for_reaped_process_reports_exited() {
        let mut child = std::process::Command::new("sleep")
            .arg("1")
            .spawn()
            .unwrap();
        let pid = child.id();
        let handle = std::thread::spawn(move || {
            let _ = child.wait();
        });
        let result = wait_for_process_exit(pid, Duration::from_secs(10));
        handle.join().unwrap();
        assert!(result.unwrap());
    }

    #[test]
    fn forceful_cancel_sleeps_between_failed_attempts_only() {
        let broker = TestBroker::with_orders(&[1]);
        broker.fail_cancel.set(true);
        let mut sleeps = Vec::new();
        let report = forceful_cancel_open_orders_with_retry(&broker, 2, |a| sleeps.push(a));
        assert_eq!(report.attempts, 3);
        assert_eq!(sleeps, vec![0, 1]);
        assert_eq!(report.remaining_order_ids, vec![1]);
        assert_eq!(report.errors.len(), 3);
        assert!(!report.succeeded());
    }

    /// A live rebalancer holds the lock. Here the test holds it for a child.
    fn runner_lock(pid: u32, config: &Config) -> pid_file::PidFileGuard {
        let guard = pid_file::PidFileGuard::create(pid_file::DEFAULT_PID_FILE.into()).unwrap();
        name_runner(pid, config);
        guard
    }

    /// Write what the rebalancer `pid` with `config` writes when it starts.
    fn name_runner(pid: u32, config: &Config) {
        let path = Path::new(pid_file::DEFAULT_PID_FILE);
        let scope = Scope::new(config, path).unwrap();
        std::fs::write(path, pid.to_string()).unwrap();
        pid_file::write_scope(path, &scope).unwrap();
    }

    #[cfg(feature = "guaranteed_kill_switch")]
    fn found(last: Option<u32>, unclear: Option<u32>) -> Found {
        Found {
            last,
            unclear,
            not_checked: Vec::new(),
        }
    }

    /// The configuration of another account in the same directory.
    fn of_another_account(config: &Config) -> Config {
        let mut other = config.clone();
        other.account.id = "DU7654321".into();
        other
    }

    /// The kill stops the rebalancer that it finds, but it looks for orders only
    /// where its own configuration points.
    #[test]
    #[cfg(unix)]
    fn a_kill_with_another_configuration_stops_the_runner_and_fails() {
        let _lock = match process_state_lock().lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        let dir = tempfile::tempdir().unwrap();
        let _cwd = CwdGuard(std::env::current_dir().unwrap());
        std::env::set_current_dir(dir.path()).unwrap();
        let mut config = test_config_with_kill_timeout(30);
        config.logging.dir = dir.path().join("logs").display().to_string();
        for names_its_scope in [true, false] {
            let mut child = spawn_runner(&of_another_account(&config));
            if !names_its_scope {
                std::fs::remove_file(pid_file::scope_path(Path::new(pid_file::DEFAULT_PID_FILE)))
                    .unwrap();
            }
            let waiter = std::thread::spawn(move || child.wait().unwrap());
            let error = run_graceful_kill(&config, Duration::from_secs(10))
                .unwrap_err()
                .to_string();
            assert!(!waiter.join().unwrap().success(), "the runner was stopped");
            let had = if names_its_scope {
                "It had account *4321"
            } else {
                "a configuration that it did not name"
            };
            assert!(error.contains(had), "{error}");
            assert!(error.contains("not checked"), "{error}");
            assert!(!error.contains("DU7654321"), "{error}");
        }
        let events = crate::audit::parse_audit_events(&config.audit_path()).unwrap();
        assert!(events.iter().all(|e| e.event != "kill_completed"));
    }

    /// A crash leaves the PID file. The orders of that rebalancer can be live.
    #[test]
    #[cfg(feature = "guaranteed_kill_switch")]
    fn a_kill_tells_when_the_crashed_runner_had_another_configuration() {
        let _lock = match process_state_lock().lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        let dir = tempfile::tempdir().unwrap();
        let _cwd = CwdGuard(std::env::current_dir().unwrap());
        std::env::set_current_dir(dir.path()).unwrap();
        let config = test_config_with_kill_timeout(30);
        let pid_path = Path::new(pid_file::DEFAULT_PID_FILE);
        let stop = |_: &Process| panic!("nothing runs");

        name_runner(i32::MAX as u32, &of_another_account(&config));
        let stopped = stop_all_runners(&config, pid_path, stop).unwrap();
        let mut log = KillLog::from(AuditLog::open_in(
            &dir.path().join("audit.jsonl"),
            dir.path(),
        ));
        let now = std::time::Instant::now();
        let error = cancel_at_broker(&mut log, &stopped.found, false, now, || {
            Ok(report(&[], &[], true))
        })
        .unwrap_err()
        .to_string();
        assert!(error.contains("It had account *4321"), "{error}");
        assert!(error.contains("with the configuration file of"), "{error}");
        let events = crate::audit::parse_audit_events(&dir.path().join("audit.jsonl")).unwrap();
        let completed = events.iter().find(|e| e.event == "kill_completed").unwrap();
        assert!(completed.data.to_string().contains("not checked"));
        // An error of the kill itself stays in front.
        let failed = stopped
            .found
            .with_not_checked(Err(Error::Aborted("no answer".into())));
        let failed = failed.unwrap_err().to_string();
        assert!(
            failed.contains(": no answer. The rebalancer that is gone"),
            "{failed}"
        );
        drop(stopped);

        // A power cut can leave a file without its text.
        let said = std::fs::read(pid_file::scope_path(pid_path)).unwrap();
        let half = said[..said.len() / 2].to_vec();
        for text in [Some(Vec::new()), Some(half), None] {
            match text {
                Some(text) => std::fs::write(pid_file::scope_path(pid_path), text).unwrap(),
                None => std::fs::remove_file(pid_file::scope_path(pid_path)).unwrap(),
            }
            let stopped = stop_all_runners(&config, pid_path, stop).unwrap();
            let error = stopped.found.with_not_checked(Ok(())).unwrap_err();
            let error = error.to_string();
            assert!(error.contains("did not name"), "{error}");
            // No configuration can match, so the error does not send for one.
            assert!(!error.contains("configuration file of"), "{error}");
            assert!(error.contains("remove both files"), "{error}");
        }
        std::fs::write(pid_file::scope_path(pid_path), said).unwrap();

        // The kill with its configuration checks its orders. The scope stays until
        // the log has each end too: a run with another log would know nothing of it.
        let own = of_another_account(&config);
        let log = resolve_audit_path(&own, dir.path()).unwrap();
        std::fs::create_dir_all(log.parent().unwrap()).unwrap();
        let sent = r#"{"ts":"2026-12-28T10:00:00Z","event":"order_sending","account":"DU7654321","symbol":"AAPL","client_order_id":"nb-1","action":"BUY","shares":5,"limit":10.0}"#;
        std::fs::write(&log, format!("{sent}\n")).unwrap();
        let stopped = stop_all_runners(&own, pid_path, stop).unwrap();
        pid_file::remove_leftovers(pid_path, &stopped.lock).unwrap();
        assert!(!pid_file_exists(pid_path));
        assert!(pid_file::has_leftovers(pid_path));
        drop(stopped);
        assert!(pid_file::PidFileGuard::create_for(pid_path.into(), &config).is_err());

        std::fs::write(&log, "").unwrap();
        let stopped = stop_all_runners(&own, pid_path, stop).unwrap();
        assert!(stopped.found.not_checked.is_empty());
        pid_file::remove_leftovers(pid_path, &stopped.lock).unwrap();
        assert!(!pid_file::has_leftovers(pid_path));
        drop(stopped);
        let stopped = stop_all_runners(&config, pid_path, stop).unwrap();
        assert!(stopped.found.not_checked.is_empty());
    }

    #[test]
    fn each_part_of_the_scope_counts() {
        let config = test_config_with_kill_timeout(30);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rebalancer.pid");
        let scope = |config: &Config| Scope::new(config, &path);
        let changes: [fn(&mut Config); 5] = [
            |c| c.account.id.push('1'),
            |c| c.connection.host.push('1'),
            |c| c.connection.port ^= 1,
            |c| c.connection.client_id += 1,
            |c| c.logging.dir.push('1'),
        ];
        for change in changes {
            let mut other = config.clone();
            change(&mut other);
            let mut found = Found::default();
            found.compare(scope(&config).ok(), &scope(&other));
            found.compare(scope(&config).ok(), &scope(&other));
            assert_eq!(found.not_checked.len(), 1, "{other:?}");
        }
        // These do not change where the kill looks.
        let mut same = config.clone();
        same.kill.timeout_secs += 1;
        same.connection.timeout_secs += 1;
        let logs = dir.path().join(&config.logging.dir);
        same.logging.dir = logs.display().to_string();
        assert_eq!(scope(&config).unwrap(), scope(&same).unwrap());
    }

    /// Start a process that holds the lock itself, as a rebalancer does. The
    /// lock is free when the process ends.
    #[cfg(unix)]
    fn spawn_runner(config: &Config) -> std::process::Child {
        let guard =
            pid_file::PidFileGuard::create_for(pid_file::DEFAULT_PID_FILE.into(), config).unwrap();
        drop(guard);
        let lock = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(format!("{}.lock", pid_file::DEFAULT_PID_FILE))
            .unwrap();
        fs2::FileExt::try_lock_exclusive(&lock).unwrap();
        let child = std::process::Command::new("sleep")
            .arg("30")
            .stdin(lock)
            .spawn()
            .unwrap();
        name_runner(child.id(), config);
        child
    }

    struct CwdGuard(std::path::PathBuf);
    impl Drop for CwdGuard {
        fn drop(&mut self) {
            let _ = std::env::set_current_dir(&self.0);
        }
    }

    #[test]
    fn run_kill_without_pid_file_is_aborted() {
        let _lock = match process_state_lock().lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        let dir = tempfile::tempdir().unwrap();
        let _cwd = CwdGuard(std::env::current_dir().unwrap());
        std::env::set_current_dir(dir.path()).unwrap();
        let mut config = test_config_with_kill_timeout(30);
        config.logging.dir = dir.path().join("logs").display().to_string();
        let err = run_kill(&config).unwrap_err();
        match err {
            Error::Aborted(m) => assert!(m.contains("PID file not found")),
            other => panic!("expected Aborted, got {other:?}"),
        }
        let events = crate::audit::parse_audit_events(&config.audit_path()).unwrap();
        assert!(!events.is_empty());
        assert!(
            events
                .iter()
                .all(|event| event.data["account"] == config.account.id.as_str()),
            "{events:?}"
        );
    }

    #[test]
    #[cfg(unix)]
    fn graceful_kill_clean_exit() {
        let _lock = match process_state_lock().lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        let dir = tempfile::tempdir().unwrap();
        let _cwd = CwdGuard(std::env::current_dir().unwrap());
        std::env::set_current_dir(dir.path()).unwrap();
        let mut config = test_config_with_kill_timeout(30);
        config.logging.dir = dir.path().join("logs").display().to_string();
        let mut child = spawn_runner(&config);
        let handle = std::thread::spawn(move || {
            let _ = child.wait();
        });
        run_graceful_kill(&config, Duration::from_secs(10)).unwrap();
        handle.join().unwrap();
        let events = crate::audit::parse_audit_events(&config.audit_path()).unwrap();
        let completed = events.iter().find(|e| e.event == "kill_completed").unwrap();
        assert_eq!(
            completed.data.get("method").and_then(|v| v.as_str()),
            Some("graceful")
        );
        assert_eq!(
            completed
                .data
                .get("orders_remaining_count")
                .and_then(|v| v.as_u64()),
            Some(0)
        );
    }

    #[test]
    #[cfg(unix)]
    fn graceful_kill_dangling_orders() {
        let _lock = match process_state_lock().lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        let dir = tempfile::tempdir().unwrap();
        let _cwd = CwdGuard(std::env::current_dir().unwrap());
        std::env::set_current_dir(dir.path()).unwrap();
        let mut config = test_config_with_kill_timeout(30);
        let logs = dir.path().join("logs");
        std::fs::create_dir_all(&logs).unwrap();
        config.logging.dir = logs.display().to_string();
        std::fs::write(
            logs.join("audit.jsonl"),
            r#"{"event":"order_submitted","ts":"2024-01-01T00:00:00Z","symbol":"AAPL","action":"Buy","shares":100,"limit":150.00,"ibkr_id":1}
"#,
        )
        .unwrap();
        let mut child = spawn_runner(&config);
        let handle = std::thread::spawn(move || {
            let _ = child.wait();
        });
        let err = run_graceful_kill(&config, Duration::from_secs(10)).unwrap_err();
        handle.join().unwrap();
        match err {
            Error::Aborted(m) => assert!(m.contains("dangling orders")),
            other => panic!("expected Aborted, got {other:?}"),
        }
    }

    /// Another rebalancer took the lock while the kill waited. It may send
    /// orders, so the kill is not a success.
    #[test]
    #[cfg(unix)]
    fn graceful_kill_fails_when_another_rebalancer_starts() {
        let _lock = match process_state_lock().lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        let dir = tempfile::tempdir().unwrap();
        let _cwd = CwdGuard(std::env::current_dir().unwrap());
        std::env::set_current_dir(dir.path()).unwrap();
        let mut config = test_config_with_kill_timeout(30);
        config.logging.dir = dir.path().join("logs").display().to_string();
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        // The test keeps the lock after the end of the process.
        let _successor = runner_lock(child.id(), &config);
        let handle = std::thread::spawn(move || {
            let _ = child.wait();
        });
        let err = run_graceful_kill(&config, Duration::from_secs(10)).unwrap_err();
        handle.join().unwrap();
        assert!(err.to_string().contains("another rebalancer"), "{err}");
        let events = crate::audit::parse_audit_events(&config.audit_path()).unwrap();
        assert!(events.iter().all(|e| e.event != "kill_completed"));
    }

    #[test]
    #[cfg(unix)]
    fn graceful_kill_timeout() {
        let _lock = match process_state_lock().lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        let dir = tempfile::tempdir().unwrap();
        let _cwd = CwdGuard(std::env::current_dir().unwrap());
        std::env::set_current_dir(dir.path()).unwrap();
        let mut config = test_config_with_kill_timeout(30);
        config.logging.dir = dir.path().join("logs").display().to_string();
        let mut child = std::process::Command::new("sh")
            .args(["-c", "trap \"\" TERM; sleep 30"])
            .spawn()
            .unwrap();
        let _runner = runner_lock(child.id(), &config);
        let err = run_graceful_kill(&config, Duration::from_secs(1)).unwrap_err();
        let _ = child.kill();
        let _ = child.wait();
        match err {
            Error::Aborted(m) => assert!(m.contains("did not exit within 1 seconds")),
            other => panic!("expected Aborted, got {other:?}"),
        }
    }

    #[test]
    fn dangling_limit_converts_dollars_to_cents() {
        let temp_file = NamedTempFile::new().unwrap();
        std::fs::write(
            temp_file.path(),
            r#"{"event":"order_submitted","ts":"2024-01-01T00:00:00Z","symbol":"AAPL","action":"Buy","shares":100,"limit":160.25,"ibkr_id":1}"#,
        )
        .unwrap();
        let dangling = verify_no_dangling_orders(temp_file.path()).unwrap();
        assert_eq!(dangling.len(), 1);
        assert_eq!(dangling[0].limit_price_cents, 16_025);
    }

    #[test]
    fn forceful_cancel_default_backoff_doubles_between_attempts() {
        // open_orders fails on attempts 0 and 1, then succeeds with nothing open.
        // The default backoff sleeps 1 s after attempt 0 and 2 s after attempt 1.
        let broker = TestBroker::with_orders(&[]);
        broker.fail_open_attempts.set(2);
        let started = std::time::Instant::now();
        let report = forceful_cancel_open_orders(&broker);
        let elapsed = started.elapsed();

        assert_eq!(report.attempts, 3);
        assert_eq!(report.errors.len(), 2);
        assert!(report.succeeded());
        assert!(
            elapsed >= Duration::from_millis(2_900),
            "expected about 3 s of backoff, slept {elapsed:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn send_sigterm_reports_permission_denied() {
        // Process 1 belongs to root, so a non-root caller gets EPERM. Root
        // can signal it (and would terminate it), so skip that case.
        if nix::unistd::geteuid().is_root() {
            println!("skipped: running as root, kill(1, SIGTERM) gives no EPERM");
            return;
        }
        // Signal 0 checks permission and does not deliver a signal. Skip when
        // this user may signal pid 1, so the test does not stop the init process.
        match nix::sys::signal::kill(nix::unistd::Pid::from_raw(1), None) {
            Ok(()) => {
                println!("skipped: this user may signal pid 1");
                return;
            }
            Err(nix::errno::Errno::EPERM) => {}
            Err(error) => panic!("kill(1, 0) returned {error}, not EPERM"),
        }
        let err = send_sigterm(1).unwrap_err();
        assert!(
            err.to_string().contains("Permission denied"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn a_limit_that_is_not_an_amount_of_money_is_an_error() {
        // 1e17 dollars is 1e19 cents, above i64::MAX.
        for limit in ["1e17", "-1e17"] {
            let temp_file = NamedTempFile::new().unwrap();
            std::fs::write(
                temp_file.path(),
                format!(
                    r#"{{"event":"order_submitted","ts":"2024-01-01T00:00:00Z","symbol":"AAPL","action":"Buy","shares":1,"limit":{limit},"ibkr_id":1}}"#
                ),
            )
            .unwrap();
            let error = verify_no_dangling_orders(temp_file.path()).unwrap_err();
            assert!(error.to_string().contains("limit"), "{error}");
        }
    }

    /// The lock goes from the runner to the kill without a gap.
    #[test]
    #[cfg(unix)]
    fn the_kill_keeps_the_lock_of_the_runner() {
        let dir = tempfile::tempdir().unwrap();
        let pid_path = dir.path().join("rebalancer.pid");
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let pid = child.id();
        let runner = pid_file::PidFileGuard::create(pid_path.clone()).unwrap();
        // The child is the runner.
        std::fs::write(&pid_path, pid.to_string()).unwrap();
        let look = || wait_for_runner_exit(&pid_path, pid, Duration::ZERO).unwrap();
        assert!(matches!(look(), RunnerExit::Alive));

        drop(runner);
        let RunnerExit::Gone(Some(lock)) = look() else {
            panic!("the lock is free");
        };
        assert!(pid_file::PidFileGuard::create(pid_path.clone()).is_err());
        drop(lock);

        // Another rebalancer was faster. The old process id is still in use.
        let _successor = pid_file::PidFileGuard::create(pid_path.clone()).unwrap();
        assert!(matches!(look(), RunnerExit::Gone(None)));
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(matches!(look(), RunnerExit::Gone(None)));
    }

    /// The process id of a runner that ended can belong to another program.
    #[test]
    #[cfg(all(unix, feature = "guaranteed_kill_switch"))]
    fn a_forced_stop_does_not_reach_a_process_that_is_no_runner() {
        let dir = tempfile::tempdir().unwrap();
        let pid_path = dir.path().join("rebalancer.pid");
        let mut other = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let process = Process::unpinned(other.id()).unwrap();
        let mut is_alive = || {
            // A signal needs a moment to end the process.
            thread::sleep(Duration::from_millis(300));
            other.try_wait().unwrap().is_none()
        };

        // The runner ended and left its file.
        std::fs::write(&pid_path, process.pid().to_string()).unwrap();
        signal_runner(&pid_path, &process, Process::terminate).unwrap();
        signal_runner(&pid_path, &process, Process::kill).unwrap();
        assert!(is_alive());
        // The next runner holds the lock and names itself.
        let runner = pid_file::PidFileGuard::create(pid_path.clone()).unwrap();
        signal_runner(&pid_path, &process, Process::terminate).unwrap();
        signal_runner(&pid_path, &process, Process::kill).unwrap();
        assert!(is_alive());

        // This process is the runner.
        std::fs::write(&pid_path, process.pid().to_string()).unwrap();
        signal_runner(&pid_path, &process, Process::kill).unwrap();
        assert!(!other.wait().unwrap().success());
        drop(runner);
    }

    /// A runner that a scheduler starts during the kill would trade on.
    #[test]
    #[cfg(unix)]
    fn a_runner_that_starts_during_the_kill_is_stopped_too() {
        let _lock = match process_state_lock().lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        let dir = tempfile::tempdir().unwrap();
        let _cwd = CwdGuard(std::env::current_dir().unwrap());
        std::env::set_current_dir(dir.path()).unwrap();
        let pid_path = Path::new(pid_file::DEFAULT_PID_FILE);
        let config = test_config_with_kill_timeout(30);

        // `starts` more runners follow the first one.
        let kill = |starts: usize| {
            let mut child = spawn_runner(&config);
            let mut started = 0;
            let mut stopped = Vec::new();
            let result = stop_all_runners(&config, pid_path, |runner| {
                assert_eq!(runner.pid(), child.id());
                runner.terminate()?;
                child.wait().unwrap();
                stopped.push(runner.pid());
                if started < starts {
                    started += 1;
                    child = spawn_runner(&config);
                }
                match wait_for_runner_exit(pid_path, runner.pid(), Duration::from_secs(5))? {
                    RunnerExit::Alive => panic!("the runner has ended"),
                    RunnerExit::Gone(lock) => Ok(lock),
                }
            });
            let _ = child.kill();
            let _ = child.wait();
            (result, stopped)
        };

        let (result, stopped) = kill(2);
        let result = result.unwrap();
        assert_eq!(stopped.len(), 3);
        assert_eq!(result.found.last, stopped.last().copied());
        assert!(result.found.not_checked.is_empty());
        assert!(pid_file::PidFileGuard::create(pid_path.into()).is_err());
        drop(result);

        // Something starts them again and again: that is for the operator.
        let (result, stopped) = kill(usize::MAX);
        let error = result.err().expect("a runner is still alive");
        assert!(error.to_string().contains("another one started"), "{error}");
        assert_eq!(stopped.len(), 5);
    }
}

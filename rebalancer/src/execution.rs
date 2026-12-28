//! Execution orchestrator: diff → confirm → execute → reconcile.
//!
//! This is the main workflow that ties together all components.

use std::path::{Path, PathBuf};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant};

use nanobook::Symbol;
use nanobook_broker::error::BrokerError;
use nanobook_broker::ibkr::orders::{self, OrderOutcome};
use nanobook_broker::types::{Account, BrokerOrderStatus, Position, Quote, f64_cents_checked};
use nanobook_broker::{BrokerSide, ClientOrderId};
use rustc_hash::{FxHashMap, FxHashSet};
use tracing::{error, info, warn};

use crate::audit::{self, AuditLog};
use crate::broker::{BrokerGateway, as_connection_error, connect_ibkr};
use crate::config::{Config, redacted_id};
use crate::diff::{self, Action, CurrentPosition, RebalanceOrder};
use crate::error::{Error, Result};
use crate::observability::generate_correlation_id;
use crate::reconcile;
use crate::risk;
use crate::target::TargetSpec;

#[cfg(feature = "write_ahead_logging")]
use time::OffsetDateTime;

/// Options for a rebalance run.
pub struct RunOptions {
    pub dry_run: bool,
    pub force: bool,
    pub target_file: String,
    pub cron_mode: bool,
}

/// Cron mode state for idempotency tracking.
///
/// When cron mode is enabled, each rebalance run is assigned a sequence number
/// (Unix timestamp in seconds) that is written to the audit log. The audit log
/// is checked before execution to prevent double-firing the same rebalance window.
#[derive(Debug, Clone)]
pub struct CronMode {
    /// Sequence number for this rebalance run (Unix timestamp in seconds).
    pub sequence_number: u64,
}

impl CronMode {
    /// Create a new CronMode instance with a sequence number.
    ///
    /// The sequence number is typically a Unix timestamp in seconds, ensuring
    /// monotonic increasing values across runs.
    pub fn new(sequence_number: u64) -> Self {
        Self { sequence_number }
    }

    /// Check if cron mode is enabled.
    ///
    /// This method always returns true when CronMode is present, as the presence
    /// of this struct indicates cron mode is active.
    pub fn is_enabled(&self) -> bool {
        true
    }
}

/// Convert broker positions to rebalancer CurrentPosition type.
fn to_current_positions(broker_positions: &[Position]) -> Vec<CurrentPosition> {
    broker_positions
        .iter()
        .map(|p| CurrentPosition {
            symbol: p.symbol,
            quantity: p.quantity,
            avg_cost_cents: p.avg_cost_cents,
        })
        .collect()
}

/// Map a RebalanceOrder action to a BrokerSide.
pub fn action_to_side(action: Action) -> BrokerSide {
    match action {
        Action::Buy | Action::BuyCover => BrokerSide::Buy,
        Action::Sell | Action::SellShort => BrokerSide::Sell,
    }
}

fn quote_mid_cents(quote: &Quote) -> i64 {
    match (quote.bid_cents, quote.ask_cents) {
        (bid, ask) if bid > 0 && ask > 0 => bid + (ask - bid) / 2,
        (bid, _) if bid > 0 => bid,
        (_, ask) if ask > 0 => ask,
        _ => quote.last_cents,
    }
}

fn quote_mid_prices(quotes: &[Quote]) -> Vec<(Symbol, i64)> {
    quotes
        .iter()
        .map(|quote| (quote.symbol, quote_mid_cents(quote)))
        .collect()
}

pub fn enforce_max_orders_per_run(
    generated_orders: usize,
    max_orders_per_run: usize,
) -> Result<()> {
    if generated_orders > max_orders_per_run {
        return Err(Error::RiskFailed(format!(
            "{generated_orders} orders generated, but max_orders_per_run is {max_orders_per_run}",
        )));
    }

    Ok(())
}

fn next_checkpoint_sequence(sequence_number: &mut u64) -> u64 {
    *sequence_number = (*sequence_number).saturating_add(1);
    *sequence_number
}

/// Whether to pause before the order after `index` (zero-based) of `count`.
/// The last order is not followed by a pause.
fn pause_after(index: usize, count: usize) -> bool {
    index + 1 < count
}

/// Seconds to wait before retry after failed `attempt` (one-based): 1, 2, 4, 8, 16.
fn retry_backoff_secs(attempt: u32) -> u64 {
    2u64.pow(attempt - 1)
}

/// Process-wide graceful shutdown flag set by SIGTERM.
#[derive(Debug, Clone)]
pub struct ShutdownFlag {
    requested: Arc<AtomicBool>,
}

impl ShutdownFlag {
    pub fn new() -> Self {
        Self {
            requested: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn install_sigterm_handler(&self) -> Result<()> {
        #[cfg(unix)]
        {
            signal_hook::flag::register(signal_hook::consts::SIGTERM, Arc::clone(&self.requested))
                .map_err(|e| Error::Config(format!("failed to install SIGTERM handler: {e}")))?;
        }
        Ok(())
    }

    pub fn request_shutdown(&self) {
        self.requested.store(true, Ordering::SeqCst);
    }

    pub fn is_requested(&self) -> bool {
        self.requested.load(Ordering::SeqCst)
    }
}

impl Default for ShutdownFlag {
    fn default() -> Self {
        Self::new()
    }
}

pub fn remaining_orders_after(current_index: usize, total_orders: usize) -> usize {
    total_orders.saturating_sub(current_index.saturating_add(1))
}

/// Derive the stable broker-side idempotency key for a computed rebalance order.
///
/// `sender` tells apart the rebalancers that can trade in one account. A run gives
/// its account, gateway, client id and audit log. Without them, two rebalancers
/// with one target would send orders with equal ids, and the end of the one
/// would count as the end of the other.
///
/// Trades on the short side have a scope of their own. When a position changes
/// from long to short, the order that closes it and the order that opens the new
/// one have the same symbol and side, and can have the same size.
pub fn derive_client_order_id(
    target: &TargetSpec,
    order: &RebalanceOrder,
    sender: &str,
) -> Result<ClientOrderId> {
    let side = action_to_side(order.action);
    let qty = u64::try_from(order.shares)
        .map_err(|_| Error::Order(format!("invalid share quantity for order {order:?}")))?;
    let mut scope = target.idempotency_scope();
    if matches!(order.action, Action::SellShort | Action::BuyCover) {
        scope.push_str("\0short");
    }
    scope.push_str("\0sender\0");
    scope.push_str(sender);

    Ok(ClientOrderId::derive(
        &scope,
        order.symbol.as_str(),
        side,
        qty,
    ))
}

/// Execute a full rebalance run.
pub fn run(config: &Config, target: &TargetSpec, opts: &RunOptions) -> Result<()> {
    let correlation_id = generate_correlation_id();
    let run_span = tracing::info_span!(
        "rebalance_run",
        correlation_id = %correlation_id,
        target_file = %opts.target_file,
        account = %redacted_id(&config.account),
        cron_mode = opts.cron_mode,
        dry_run = opts.dry_run,
    );
    let _run_guard = run_span.enter();

    let shutdown = ShutdownFlag::new();
    shutdown.install_sigterm_handler()?;

    // In cron mode, check idempotency before connecting
    if opts.cron_mode {
        refuse_completed_window(
            &mut AuditLog::open(&resolve_audit_path(config, Path::new("."))?)?,
            target,
            &config.account.id,
        )?;
    }

    // 1. Connect to IBKR
    let client = {
        let _span = tracing::info_span!(
            "connect_to_broker",
            host = %config.connection.host,
            port = config.connection.port,
            client_id = config.connection.client_id,
        )
        .entered();
        connect_ibkr(config)?
    };

    let workdir = std::env::current_dir()?;
    run_with_client(
        config,
        target,
        opts,
        client.as_ref(),
        &shutdown,
        &workdir,
        &mut prompt_yes_no,
    )
}

/// The names of one rebalance window in the audit log: the one that versions
/// before 0.11 read, and the current one.
fn window_ids(target: &TargetSpec) -> [String; 2] {
    [target.legacy_window_id(), target.window_id()]
}

/// Stop when the audit log shows that this account completed the window, also when an
/// older version with another window id completed it.
fn refuse_completed_window(audit: &mut AuditLog, target: &TargetSpec, account: &str) -> Result<()> {
    audit.account = Some(account.to_string());
    let window_id = target.window_id();
    let mut completed = None;
    for id in window_ids(target) {
        completed = completed.or(audit.window_completed_for(&id, Some(account))?);
    }
    let Some(sequence_number) = completed else {
        return Ok(());
    };
    warn!(
        "Rebalance window {window_id} already completed with sequence number {sequence_number} \
         — refusing to run"
    );
    audit::log_idempotency_rejection(audit, &window_id, sequence_number)?;
    Err(Error::IdempotencyRejection {
        window_id,
        sequence_number,
    })
}

fn prompt_yes_no() -> Result<bool> {
    dialoguer::Confirm::new()
        .with_prompt("Execute?")
        .default(false)
        .interact()
        .map_err(|e| Error::Aborted(format!("confirmation prompt failed: {e}")))
}

/// The one name of the audit log. A relative one is in `workdir`.
///
/// Everything that reads or writes the log uses this name. The name in the
/// configuration can have a `..` after a directory that does not exist yet. It
/// names no file until that directory is made, and then it can name an old log.
pub(crate) fn resolve_audit_path(config: &Config, workdir: &Path) -> Result<PathBuf> {
    // `join` keeps an absolute path as it is.
    let path = workdir.join(config.audit_path());
    Ok(audit::canonicalize_as_far_as_possible(&path)?)
}

/// Run steps 2 to 13 with an injected broker and confirmation callback.
pub fn run_with_client(
    config: &Config,
    target: &TargetSpec,
    opts: &RunOptions,
    client: &dyn BrokerGateway,
    shutdown: &ShutdownFlag,
    workdir: &Path,
    confirm: &mut dyn FnMut() -> Result<bool>,
) -> Result<()> {
    // Hold the PID guard before the completed-window check. Checked first, two
    // cron callers could both pass it and the second would submit the same window again.
    let pid_path = workdir.join(crate::pid_file::DEFAULT_PID_FILE);
    let sender = crate::pid_file::Scope::new(config, &pid_path)?.to_json()?;
    let _pid_guard = crate::pid_file::PidFileGuard::create_for(pid_path, config)?;
    let audit_path = resolve_audit_path(config, workdir)?;

    if opts.cron_mode && audit_path.exists() {
        refuse_completed_window(
            &mut AuditLog::open_in(&audit_path, workdir)?,
            target,
            &config.account.id,
        )?;
    }

    // 2. Open audit log
    audit::validate_audit_path(&audit_path, workdir)?;
    // Not even an empty list of open orders settles such an order. So the run
    // stops before it writes to the log or asks the broker.
    match crate::settle::refuse_orders_without_an_end(&audit_path, &config.account) {
        Err(error @ Error::Order(_)) if opts.dry_run => {
            println!("WARNING: a real run would stop here: {error}");
        }
        result => result?,
    }
    let existing_checkpoint_sequence = audit::max_checkpoint_sequence(&audit_path)?;
    let mut audit = AuditLog::open_in(&audit_path, workdir)?;
    let run_sequence_number = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|e| Error::Config(format!("clock error: {e}")))?
        .as_secs()
        .max(existing_checkpoint_sequence);
    let mut checkpoint_sequence = run_sequence_number;
    let target_spec_ref = target.idempotency_scope();

    #[cfg(feature = "write_ahead_logging")]
    audit::log_run_started_checkpoint(
        &mut audit,
        next_checkpoint_sequence(&mut checkpoint_sequence),
        &opts.target_file,
        &config.account.id,
    )?;
    #[cfg(not(feature = "write_ahead_logging"))]
    audit::log_run_started(&mut audit, &opts.target_file, &config.account.id)?;

    // In cron mode, log the start with sequence number
    let cron_mode = if opts.cron_mode {
        let window_id = target.window_id();
        audit::log_cron_start(&mut audit, run_sequence_number, &window_id)?;
        Some(CronMode::new(run_sequence_number))
    } else {
        None
    };

    // 3. Read the open orders first, then the balances and the positions. In
    // this order a fill in between is in both. The other order could miss it.
    let open_orders = as_connection_error(client.open_orders())?;
    audit::log_open_orders_checked(&mut audit, &config.account.id, &open_orders)?;

    // 4. Fetch account summary
    let summary = {
        let _span =
            tracing::info_span!("fetch_account_summary", account = %redacted_id(&config.account))
                .entered();
        fetch_balances_with_write_ahead(
            client,
            &mut audit,
            &mut checkpoint_sequence,
            &target_spec_ref,
        )?
    };
    println!(
        "Account {} ({}): ${:.2} equity, ${:.2} cash",
        redacted_id(&config.account),
        format!("{:?}", config.account.account_type).to_lowercase(),
        summary.equity_cents as f64 / 100.0,
        summary.cash_cents as f64 / 100.0,
    );

    // Fetch current positions (convert from broker types to rebalancer types)
    let broker_positions = {
        let _span =
            tracing::info_span!("fetch_positions", equity_cents = summary.equity_cents).entered();
        fetch_positions_with_write_ahead(
            client,
            &mut audit,
            &mut checkpoint_sequence,
            &target_spec_ref,
            summary.equity_cents,
        )?
    };
    let positions = to_current_positions(&broker_positions);

    #[cfg(not(feature = "write_ahead_logging"))]
    audit::log_positions(&mut audit, &positions, summary.equity_cents)?;

    display_current_positions(&positions, summary.equity_cents);

    // 5. Fetch live quotes for all symbols (current + target) and check staleness
    //
    // Staleness detection is critical for trading safety:
    // - Market data can become stale due to network issues, exchange outages, or data feed problems
    // - Trading on stale prices can lead to significant slippage or execution at unfavorable prices
    // - A 30-second old quote may no longer reflect current market conditions, especially during volatility
    // - This check prevents the rebalancer from making decisions based on outdated information
    let all_symbols = collect_all_symbols(&positions, target);

    match refuse_open_orders(&open_orders, &all_symbols) {
        Err(error) if opts.dry_run => println!("WARNING: a real run would stop here: {error}"),
        result => result?,
    }

    // Fetch quotes and check staleness
    let quotes = {
        let _span = tracing::info_span!("fetch_quotes", symbol_count = all_symbols.len()).entered();
        fetch_quotes_with_write_ahead(
            client,
            &mut audit,
            &mut checkpoint_sequence,
            &target_spec_ref,
            &all_symbols,
            config.execution.quote_staleness_threshold_sec,
        )?
    };
    require_fresh_quotes(&quotes, config.execution.quote_staleness_threshold_sec)?;

    // Extract mid prices from quotes for diff computation
    let prices = quote_mid_prices(&quotes);
    require_prices(&all_symbols, &prices)?;

    // 6. Compute diff
    let targets = target.as_target_pairs();
    let risk_config = apply_constraint_overrides(&config.risk, target);
    let min_trade_cents = f64_cents_checked(risk_config.min_trade_usd, "min_trade_usd")
        .map_err(|error| Error::Config(error.to_string()))?;

    let orders = {
        let _span = tracing::info_span!(
            "compute_diff",
            position_count = positions.len(),
            target_count = targets.len(),
            quote_count = prices.len(),
            equity_cents = summary.equity_cents,
        )
        .entered();
        diff::compute_diff(
            summary.equity_cents,
            &positions,
            &targets,
            &prices,
            config.execution.limit_offset_bps,
            min_trade_cents,
        )
    };

    enforce_max_orders_per_run(orders.len(), config.execution.max_orders_per_run)?;

    #[cfg(feature = "write_ahead_logging")]
    audit::log_diff_checkpoint(
        &mut audit,
        next_checkpoint_sequence(&mut checkpoint_sequence),
        &orders,
    )?;
    #[cfg(not(feature = "write_ahead_logging"))]
    audit::log_diff(&mut audit, &orders)?;

    if orders.is_empty() {
        println!("\nNo rebalancing needed — portfolio matches target.");
        audit.log_simple("no_rebalance_needed")?;
        log_run_end(&mut audit, &mut checkpoint_sequence, 0, 0, 0)?;
        return Ok(());
    }

    // 7. Display the plan
    display_plan(&orders, &config.cost);
    println!();

    // 8. Run risk checks
    let current_qty: FxHashMap<Symbol, i64> =
        positions.iter().map(|p| (p.symbol, p.quantity)).collect();

    let risk_report = {
        let _span = tracing::info_span!("risk_check", order_count = orders.len()).entered();
        risk::check_risk(
            &orders,
            &summary,
            config.account.account_type,
            &targets,
            &prices,
            &current_qty,
            &risk_config,
        )
    };

    print!("{risk_report}");
    audit::log_risk_check(&mut audit, &risk_report)?;

    if risk_report.has_failures() {
        return Err(Error::RiskFailed(
            "one or more risk checks failed — aborting".into(),
        ));
    }

    #[cfg(feature = "write_ahead_logging")]
    audit::log_risk_check_passed_checkpoint(
        &mut audit,
        next_checkpoint_sequence(&mut checkpoint_sequence),
        &risk_report,
    )?;

    // 9. Dry run stops here
    if opts.dry_run {
        println!("\n[DRY RUN] No orders submitted.");
        log_run_end(&mut audit, &mut checkpoint_sequence, 0, 0, 0)?;
        return Ok(());
    }

    // 10. Confirm execution
    if !opts.force {
        let confirmed = confirm()?;

        if !confirmed {
            println!("Aborted.");
            audit.log("user_confirmed", serde_json::json!({"approved": false}))?;
            log_run_end(&mut audit, &mut checkpoint_sequence, 0, 0, 0)?;
            return Ok(());
        }

        audit.log("user_confirmed", serde_json::json!({"approved": true}))?;

        // The prompt can wait for minutes. The prices and the broker's state
        // must still hold.
        require_fresh_quotes(&quotes, config.execution.quote_staleness_threshold_sec)?;
        refuse_open_orders(&as_connection_error(client.open_orders())?, &all_symbols)?;
        refuse_changed_positions(&broker_positions, &as_connection_error(client.positions())?)?;
    }

    // 11. Execute orders
    let timeout = Duration::from_secs(config.execution.order_timeout_secs);
    let execute_span = tracing::info_span!("execute_orders", total_orders = orders.len());
    let _execute_guard = execute_span.enter();
    let mut submitted = 0;
    let mut filled = 0;
    let mut partial = 0;
    let mut failed = 0;
    let mut skipped = 0;
    let mut closing_trade_incomplete = false;
    let shutdown_started_at = Instant::now();

    for (i, order) in orders.iter().enumerate() {
        if shutdown.is_requested() {
            return Err(stop_for_shutdown(
                &mut audit,
                submitted,
                orders.len(),
                shutdown_started_at,
            )?);
        }

        let _order_span = tracing::info_span!(
            "submit_order",
            order_index = i + 1,
            total_orders = orders.len(),
            symbol = %order.symbol,
            action = %order.action,
            shares = order.shares,
            limit_price_cents = order.limit_price_cents,
        )
        .entered();

        print!(
            "[{}/{}] {} {} {} @ ${:.2} ... ",
            i + 1,
            orders.len(),
            order.action,
            order.shares,
            order.symbol,
            order.limit_price_cents as f64 / 100.0,
        );

        // The risk check counted on the closing trades. Without them, a new
        // position could exceed the limits or have no money behind it.
        if closing_trade_incomplete && !order.action.reduces_exposure() {
            println!("SKIPPED (a closing trade did not fill)");
            warn!("Skip {}: a closing trade did not fill", order.symbol);
            audit.log(
                "order_skipped",
                serde_json::json!({
                    "symbol": order.symbol.as_str(),
                    "reason": "closing_trade_incomplete",
                }),
            )?;
            skipped += 1;
            continue;
        }

        submitted += 1;

        let client_order_id = derive_client_order_id(target, order, &sender)?;
        let order_sequence = next_checkpoint_sequence(&mut checkpoint_sequence);

        let execution_result = execute_order_with_write_ahead(
            client,
            &mut audit,
            order,
            &client_order_id,
            timeout,
            order_sequence,
            &target_spec_ref,
            &|| shutdown.is_requested(),
        );
        checkpoint_sequence = checkpoint_sequence.max(order_sequence.saturating_add(1));

        let complete = match execution_result {
            Ok(result) => {
                #[cfg(feature = "write_ahead_logging")]
                let logged = audit::log_order_filled_checkpoint(
                    &mut audit,
                    next_checkpoint_sequence(&mut checkpoint_sequence),
                    &result,
                );
                #[cfg(not(feature = "write_ahead_logging"))]
                let logged = audit::log_order_filled(&mut audit, &result);
                logged.map_err(|e| unlogged_end(&result, &e))?;

                match result.status {
                    OrderOutcome::Filled => {
                        println!(
                            "FILLED {} @ ${:.2} avg",
                            result.filled_shares, result.avg_fill_price
                        );
                        filled += 1;
                    }
                    OrderOutcome::PartialFill => {
                        println!(
                            "PARTIAL {}/{} @ ${:.2} avg",
                            result.filled_shares, order.shares, result.avg_fill_price
                        );
                        warn!(
                            "Partial fill for {}: {}/{}",
                            order.symbol, result.filled_shares, order.shares
                        );
                        filled += 1; // count as filled (partially)
                        partial += 1;
                    }
                    OrderOutcome::Cancelled => {
                        println!("CANCELLED");
                        failed += 1;
                    }
                    OrderOutcome::Failed => {
                        println!("FAILED");
                        failed += 1;
                    }
                }
                result.status == OrderOutcome::Filled
            }
            // The broker refused this order. The other orders can still go out.
            Err(Error::Order(e)) => {
                println!("ERROR: {e}");
                error!("Order execution failed for {}: {e}", order.symbol);
                failed += 1;
                false
            }
            // The shutdown request came before this order went out.
            Err(Error::Aborted(_)) if shutdown.is_requested() => {
                println!("NOT SENT");
                return Err(stop_for_shutdown(
                    &mut audit,
                    submitted - 1,
                    orders.len(),
                    shutdown_started_at,
                )?);
            }
            // An order in an unknown state, a lost connection or an audit log
            // that cannot be written: nothing more may be sent.
            Err(e) => {
                println!("STOPPED: {e}");
                error!(
                    "Run stopped at order {}/{} ({}): {e}",
                    i + 1,
                    orders.len(),
                    order.symbol
                );
                return Err(e);
            }
        };
        closing_trade_incomplete |= !complete && order.action.reduces_exposure();

        if shutdown.is_requested() {
            return Err(stop_for_shutdown(
                &mut audit,
                submitted,
                orders.len(),
                shutdown_started_at,
            )?);
        }

        // Rate limiting between orders
        if pause_after(i, orders.len()) {
            orders::rate_limit_delay(config.execution.order_interval_ms);
        }
    }

    drop(_execute_guard);

    // A window is complete only when every order filled in full. Otherwise the
    // next cron call may run it again: it starts from the real positions.
    // Log it before the queries below: one of them can fail, and the orders are
    // done all the same.
    let complete = partial == 0 && failed == 0 && skipped == 0;
    if complete && let Some(cron) = cron_mode {
        for window_id in window_ids(target) {
            audit::log_cron_completed(
                &mut audit,
                cron.sequence_number,
                &window_id,
                submitted,
                filled,
                failed,
            )?;
        }
    }

    // 12. Reconcile
    let _reconcile_span = tracing::info_span!("reconcile", submitted, filled, failed).entered();
    info!("Running post-execution reconciliation...");
    let final_broker_positions = fetch_positions_with_write_ahead(
        client,
        &mut audit,
        &mut checkpoint_sequence,
        &target_spec_ref,
        summary.equity_cents,
    )?;
    let final_positions = to_current_positions(&final_broker_positions);

    // Fetch final quotes and extract mid prices
    let final_quotes = fetch_quotes_with_write_ahead(
        client,
        &mut audit,
        &mut checkpoint_sequence,
        &target_spec_ref,
        &all_symbols,
        config.execution.quote_staleness_threshold_sec,
    )?;
    let final_prices = quote_mid_prices(&final_quotes);

    let final_summary = fetch_balances_with_write_ahead(
        client,
        &mut audit,
        &mut checkpoint_sequence,
        &target_spec_ref,
    )?;

    let report = reconcile::reconcile(
        &final_positions,
        &targets,
        &final_prices,
        final_summary.equity_cents,
    );
    print!("\n{report}");

    // 13. Log completion after post-execution reconciliation so the final
    // checkpoint means all broker-observed state was captured.
    log_run_end(
        &mut audit,
        &mut checkpoint_sequence,
        submitted,
        filled,
        failed,
    )?;

    println!(
        "\n{submitted} submitted, {filled} filled, {failed} failed. Audit logged to {}",
        audit_path.display()
    );

    if complete {
        Ok(())
    } else {
        Err(Error::Order(format!(
            "rebalance incomplete: of {} orders, {} filled, {partial} filled in part, \
             {failed} failed, {skipped} not sent",
            orders.len(),
            filled - partial,
        )))
    }
}

/// Log the end of a run whose state is known.
fn log_run_end(
    audit: &mut AuditLog,
    checkpoint_sequence: &mut u64,
    submitted: usize,
    filled: usize,
    failed: usize,
) -> Result<()> {
    #[cfg(feature = "write_ahead_logging")]
    audit::log_run_completed_checkpoint(
        audit,
        next_checkpoint_sequence(checkpoint_sequence),
        submitted,
        filled,
        failed,
    )?;
    #[cfg(not(feature = "write_ahead_logging"))]
    {
        let _ = checkpoint_sequence;
        audit::log_run_completed(audit, submitted, filled, failed)?;
    }
    Ok(())
}

/// Log a stop by SIGTERM and return the error that ends the run.
///
/// Every order that was sent is over: `execute_limit_order` ends them.
fn stop_for_shutdown(
    audit: &mut AuditLog,
    sent: usize,
    total: usize,
    started_at: Instant,
) -> Result<Error> {
    let not_sent = total.saturating_sub(sent);
    warn!("Shutdown requested after {sent} of {total} orders; {not_sent} orders are not sent");
    audit::log_kill_completed(
        audit,
        "graceful",
        not_sent,
        started_at.elapsed().as_secs_f64(),
    )?;
    Ok(Error::Aborted(format!(
        "stopped by a shutdown request: {not_sent} of {total} orders were not sent"
    )))
}

fn require_fresh_quotes(quotes: &[Quote], threshold_sec: u64) -> Result<()> {
    match quotes.iter().find(|quote| quote.is_stale(threshold_sec)) {
        None => Ok(()),
        Some(quote) => Err(Error::StaleQuote {
            symbol: quote.symbol.as_str().to_string(),
            age_sec: quote.timestamp.elapsed().unwrap_or_default().as_secs(),
            threshold_sec,
        }),
    }
}

/// Without a price, the diff would leave a symbol out and the run would look
/// complete.
fn require_prices(symbols: &[Symbol], prices: &[(Symbol, i64)]) -> Result<()> {
    let missing: Vec<&str> = symbols
        .iter()
        .filter(|symbol| !prices.iter().any(|(s, price)| s == *symbol && *price > 0))
        .map(Symbol::as_str)
        .collect();
    if missing.is_empty() {
        Ok(())
    } else {
        Err(Error::Order(format!(
            "no usable price for {}",
            missing.join(", ")
        )))
    }
}

/// A live order in a symbol that this run may trade makes the plan wrong: when
/// it fills, the position is off by its size. An order without a readable
/// symbol counts too.
fn refuse_open_orders(open_orders: &[BrokerOrderStatus], symbols: &[Symbol]) -> Result<()> {
    let conflicts: Vec<String> = open_orders
        .iter()
        .filter(|order| order.is_live())
        .filter(|order| order.symbol.is_none_or(|symbol| symbols.contains(&symbol)))
        .map(|order| {
            let symbol = order
                .symbol
                .map_or_else(|| "unknown symbol".to_string(), |s| s.as_str().to_string());
            format!("{} ({symbol})", order.id.0)
        })
        .collect();
    if conflicts.is_empty() {
        Ok(())
    } else {
        Err(Error::Order(format!(
            "the account has open orders in symbols of this run: {}. \
             Cancel them or let them finish, then run again",
            conflicts.join(", ")
        )))
    }
}

/// The plan holds only for the positions that it was made for.
fn refuse_changed_positions(planned: &[Position], now: &[Position]) -> Result<()> {
    let held = |positions: &[Position], symbol: Symbol| {
        let position = positions.iter().find(|p| p.symbol == symbol);
        position.map_or(0, |p| p.quantity)
    };
    let changed = planned
        .iter()
        .chain(now)
        .find(|p| held(planned, p.symbol) != held(now, p.symbol));
    match changed {
        None => Ok(()),
        Some(position) => Err(Error::Order(format!(
            "the position in {} went from {} to {} while the plan waited for the \
             confirmation. Run again",
            position.symbol,
            held(planned, position.symbol),
            held(now, position.symbol)
        ))),
    }
}

/// Show current IBKR positions.
pub fn show_positions(config: &Config) -> Result<()> {
    let client = connect_ibkr(config)?;
    let summary = as_connection_error(client.account_summary())?;
    let broker_positions = as_connection_error(client.positions())?;
    let positions = to_current_positions(&broker_positions);

    println!(
        "Account {} ({}): ${:.2} equity, ${:.2} cash\n",
        redacted_id(&config.account),
        format!("{:?}", config.account.account_type).to_lowercase(),
        summary.equity_cents as f64 / 100.0,
        summary.cash_cents as f64 / 100.0,
    );

    display_current_positions(&positions, summary.equity_cents);
    Ok(())
}

/// Check IBKR connection status.
pub fn check_status(config: &Config) -> Result<()> {
    print!(
        "Connecting to IB Gateway at {}:{}... ",
        config.connection.host, config.connection.port
    );

    let client = connect_ibkr(config)?;
    println!("OK");

    let summary = as_connection_error(client.account_summary())?;
    println!(
        "Account {}: ${:.2} equity",
        redacted_id(&config.account),
        summary.equity_cents as f64 / 100.0,
    );

    Ok(())
}

/// Run reconciliation against the last target.
pub fn run_reconcile(config: &Config, target: &TargetSpec) -> Result<()> {
    let client = connect_ibkr(config)?;
    let summary = as_connection_error(client.account_summary())?;
    let broker_positions = as_connection_error(client.positions())?;
    let positions = to_current_positions(&broker_positions);

    let all_symbols = collect_all_symbols(&positions, target);

    // Fetch quotes and extract mid prices
    let quotes = as_connection_error(client.quotes(&all_symbols))?;
    let prices = quote_mid_prices(&quotes);

    let targets = target.as_target_pairs();

    let report = reconcile::reconcile(&positions, &targets, &prices, summary.equity_cents);
    print!("{report}");

    Ok(())
}

// === Helpers ===

pub fn collect_all_symbols(positions: &[CurrentPosition], target: &TargetSpec) -> Vec<Symbol> {
    let target_symbols = target.symbols();
    let mut symbols = Vec::with_capacity(positions.len() + target_symbols.len());
    let mut seen = FxHashSet::default();

    for position in positions {
        symbols.push(position.symbol);
        seen.insert(position.symbol);
    }

    for symbol in target_symbols {
        if seen.insert(symbol) {
            symbols.push(symbol);
        }
    }

    symbols
}

fn display_current_positions(positions: &[CurrentPosition], equity_cents: i64) {
    if positions.is_empty() {
        println!("No positions.");
        return;
    }

    println!("CURRENT PORTFOLIO:");
    for pos in positions {
        let weight = if equity_cents > 0 {
            // Approximate — uses avg cost as price proxy (actual price may differ)
            pos.quantity as f64 * pos.avg_cost_cents as f64 / equity_cents as f64
        } else {
            0.0
        };
        println!(
            "  {:8} {:>6} @ ${:>8.2} avg = ${:>10.2}  ({:.1}%)",
            pos.symbol,
            pos.quantity,
            pos.avg_cost_cents as f64 / 100.0,
            (pos.quantity * pos.avg_cost_cents) as f64 / 100.0,
            weight * 100.0,
        );
    }
}

fn display_plan(orders: &[RebalanceOrder], cost_config: &crate::config::CostConfig) {
    println!("\nREBALANCE ORDERS:");
    println!(
        "  {:>3}  {:10} {:8} {:>8} {:>10} {:>12}",
        "#", "Action", "Symbol", "Shares", "Limit", "Notional"
    );

    for (i, order) in orders.iter().enumerate() {
        println!(
            "  {:>3}  {:10} {:8} {:>8} ${:>9.2} ${:>11.2}   ({})",
            i + 1,
            format!("{}", order.action),
            order.symbol,
            order.shares,
            order.limit_price_cents as f64 / 100.0,
            order.notional_cents as f64 / 100.0,
            order.description,
        );
    }

    let cost = diff::estimate_cost(
        orders,
        cost_config.commission_per_share,
        cost_config.commission_min,
        cost_config.slippage_bps,
    );
    println!("\nEst. cost: {cost}");
}

pub fn apply_constraint_overrides(
    base: &crate::config::RiskConfig,
    target: &TargetSpec,
) -> crate::config::RiskConfig {
    let mut config = base.clone();
    if let Some(ref constraints) = target.constraints {
        if let Some(max_pos) = constraints.max_position_pct {
            config.max_position_pct = max_pos;
        }
        if let Some(max_lev) = constraints.max_leverage {
            config.max_leverage = max_lev;
        }
        if let Some(min_trade) = constraints.min_trade_usd {
            config.min_trade_usd = min_trade;
        }
    }
    config
}

/// Fetch account summary with write-ahead intent/result logging.
#[cfg(feature = "write_ahead_logging")]
pub fn fetch_balances_with_write_ahead(
    broker: &dyn BrokerGateway,
    audit: &mut AuditLog,
    sequence_number: &mut u64,
    target_spec_reference: &str,
) -> Result<Account> {
    audit::log_account_summary_intent_checkpoint(
        audit,
        next_checkpoint_sequence(sequence_number),
        OffsetDateTime::now_utc(),
        target_spec_reference,
    )?;

    let summary = as_connection_error(broker.account_summary())?;

    audit::log_account_summary_result_checkpoint(
        audit,
        next_checkpoint_sequence(sequence_number),
        summary.equity_cents,
        summary.cash_cents,
    )?;

    Ok(summary)
}

/// Fetch account summary without write-ahead logging when the feature is disabled.
#[cfg(not(feature = "write_ahead_logging"))]
pub fn fetch_balances_with_write_ahead(
    broker: &dyn BrokerGateway,
    _audit: &mut AuditLog,
    _sequence_number: &mut u64,
    _target_spec_reference: &str,
) -> Result<Account> {
    as_connection_error(broker.account_summary())
}

/// Fetch positions with write-ahead intent/result logging.
#[cfg(feature = "write_ahead_logging")]
pub fn fetch_positions_with_write_ahead(
    broker: &dyn BrokerGateway,
    audit: &mut AuditLog,
    sequence_number: &mut u64,
    target_spec_reference: &str,
    equity_cents: i64,
) -> Result<Vec<Position>> {
    audit::log_positions_intent_checkpoint(
        audit,
        next_checkpoint_sequence(sequence_number),
        OffsetDateTime::now_utc(),
        target_spec_reference,
    )?;

    let positions = as_connection_error(broker.positions())?;
    let current_positions = to_current_positions(&positions);

    audit::log_positions_result_checkpoint(
        audit,
        next_checkpoint_sequence(sequence_number),
        &current_positions,
        equity_cents,
    )?;

    Ok(positions)
}

/// Fetch positions without write-ahead logging when the feature is disabled.
#[cfg(not(feature = "write_ahead_logging"))]
pub fn fetch_positions_with_write_ahead(
    broker: &dyn BrokerGateway,
    _audit: &mut AuditLog,
    _sequence_number: &mut u64,
    _target_spec_reference: &str,
    _equity_cents: i64,
) -> Result<Vec<Position>> {
    as_connection_error(broker.positions())
}

/// Fetch quotes with write-ahead intent/result logging.
#[cfg(feature = "write_ahead_logging")]
pub fn fetch_quotes_with_write_ahead(
    broker: &dyn BrokerGateway,
    audit: &mut AuditLog,
    sequence_number: &mut u64,
    target_spec_reference: &str,
    symbols: &[Symbol],
    staleness_threshold_sec: u64,
) -> Result<Vec<Quote>> {
    audit::log_quotes_intent_checkpoint(
        audit,
        next_checkpoint_sequence(sequence_number),
        symbols,
        staleness_threshold_sec,
        OffsetDateTime::now_utc(),
        target_spec_reference,
    )?;

    let quotes = as_connection_error(broker.quotes(symbols))?;

    audit::log_quotes_result_checkpoint(audit, next_checkpoint_sequence(sequence_number), &quotes)?;

    Ok(quotes)
}

/// Fetch quotes without write-ahead logging when the feature is disabled.
#[cfg(not(feature = "write_ahead_logging"))]
pub fn fetch_quotes_with_write_ahead(
    broker: &dyn BrokerGateway,
    _audit: &mut AuditLog,
    _sequence_number: &mut u64,
    _target_spec_reference: &str,
    symbols: &[Symbol],
    _staleness_threshold_sec: u64,
) -> Result<Vec<Quote>> {
    as_connection_error(broker.quotes(symbols))
}

/// Cancel an order with write-ahead intent/result logging.
///
/// The cancel goes out also when the log cannot be written. The result is an
/// error then, after the cancel.
#[cfg(feature = "write_ahead_logging")]
pub fn cancel_order_with_write_ahead(
    broker: &dyn BrokerGateway,
    audit: &mut AuditLog,
    sequence_number: &mut u64,
    order_id: u64,
    cancellation_reason: &str,
) -> Result<()> {
    let intent = audit::log_cancel_intent_checkpoint(
        audit,
        next_checkpoint_sequence(sequence_number),
        order_id,
        cancellation_reason,
        OffsetDateTime::now_utc(),
    );
    // A live order must not wait for a log that cannot be written.
    let cancelled = broker.cancel_order(order_id);
    let refusal = cancelled.as_ref().err().map(ToString::to_string);
    let outcome = audit::log_cancel_result_checkpoint(
        audit,
        next_checkpoint_sequence(sequence_number),
        order_id,
        cancelled.is_ok(),
        refusal.as_deref(),
    );
    let logged = intent.and(outcome);
    let Some(refusal) = refusal else {
        return logged;
    };
    let gap = logged.map_or_else(
        |e| format!(". The audit log does not have all of it: {e}"),
        |()| String::new(),
    );
    Err(Error::Order(format!(
        "cancel failed for order {order_id}: {refusal}{gap}"
    )))
}

/// Cancel an order without write-ahead logging when the feature is disabled.
#[cfg(not(feature = "write_ahead_logging"))]
pub fn cancel_order_with_write_ahead(
    broker: &dyn BrokerGateway,
    _audit: &mut AuditLog,
    _sequence_number: &mut u64,
    order_id: u64,
    _cancellation_reason: &str,
) -> Result<()> {
    broker
        .cancel_order(order_id)
        .map_err(|e| Error::Order(format!("cancel failed for order {order_id}: {e}")))
}

/// True when the order was certainly not sent, so that sending it is safe.
fn was_not_sent(error: &BrokerError) -> bool {
    matches!(error, BrokerError::RateLimit | BrokerError::NotConnected)
}

/// True when the order may be live or filled. It must not be sent again.
///
/// A plain connection error counts too: it does not say whether the request
/// went out before the connection broke.
fn may_be_live(error: &BrokerError) -> bool {
    error.order_may_be_live()
        || matches!(
            error,
            BrokerError::Connection(_)
                | BrokerError::ReconnectFailed { .. }
                // An open order has this client order id already.
                | BrokerError::DuplicateOrder { .. }
        )
}

/// Wait before the next attempt. Return false when `stop` ends the wait.
fn wait_before_retry(delay: Duration, stop: &dyn Fn() -> bool) -> bool {
    let started_at = Instant::now();
    while started_at.elapsed() < delay {
        if stop() {
            return false;
        }
        std::thread::sleep(Duration::from_millis(50).min(delay));
    }
    !stop()
}

/// The error for an order that is over and whose end is not in the audit log.
fn unlogged_end(result: &orders::OrderResult, error: &Error) -> Error {
    Error::Audit(std::io::Error::other(format!(
        "the order for {} ended as {:?} with {} shares filled, but the audit log does not have \
         it: {error}. Use `rebalancer recover` when the log can be written again",
        result.symbol, result.status, result.filled_shares
    )))
}

/// Send one order, with an audit record before and after.
///
/// The record before the send is on disk before the broker is called:
/// `order_intent` with the `write_ahead_logging` feature, `order_sending`
/// without it. A crash in between therefore leaves a trace.
///
/// The order is sent again only when the broker layer says that it was not
/// sent (`RateLimit`, `NotConnected`), at most five times. It is never sent
/// again after an unclear answer.
///
/// `stop` ends the order early: what is left of it is cancelled. When `stop` is
/// true before a send, the order is not sent.
///
/// # Errors
///
/// - [`Error::Order`]: refused or not sent. The next order can go out.
/// - [`Error::Aborted`]: `stop` was true before the order went out. Stop the run.
/// - [`Error::OrderUnconfirmed`]: the order may be live or filled. Stop the run.
/// - [`Error::Connection`]: not sent, and no connection. Stop the run.
/// - [`Error::Audit`]: the audit log cannot be written. Stop the run.
#[allow(clippy::too_many_arguments)]
pub fn execute_order_with_write_ahead(
    broker: &dyn BrokerGateway,
    audit: &mut AuditLog,
    order: &RebalanceOrder,
    client_order_id: &ClientOrderId,
    timeout: Duration,
    sequence_number: u64,
    target_spec: &str,
    stop: &dyn Fn() -> bool,
) -> Result<orders::OrderResult> {
    const MAX_ATTEMPTS: u32 = 5;

    let side = action_to_side(order.action);
    let shares = u64::try_from(order.shares)
        .map_err(|_| Error::Order(format!("invalid share quantity for order {order:?}")))?;
    let id = client_order_id.as_str();

    #[cfg(feature = "write_ahead_logging")]
    audit::log_order_intent_checkpoint(
        audit,
        sequence_number,
        order,
        id,
        OffsetDateTime::now_utc(),
        target_spec,
        &format!("rebalance_run:{sequence_number}"),
    )?;
    #[cfg(not(feature = "write_ahead_logging"))]
    {
        let _ = sequence_number;
        audit::log_order_sending(audit, order, id, target_spec)?;
    }

    let mut attempt = 1;
    // `None`: stopped before the order went out.
    let broker_error = loop {
        if stop() {
            break None;
        }
        let error = match broker.execute_limit_order(
            order.symbol,
            side,
            shares,
            order.limit_price_cents,
            Some(client_order_id),
            timeout,
            stop,
        ) {
            Ok(result) => {
                #[cfg(feature = "write_ahead_logging")]
                let logged = audit::log_order_submitted_checkpoint(
                    audit,
                    sequence_number.saturating_add(1),
                    order,
                    result.order_id,
                );
                #[cfg(not(feature = "write_ahead_logging"))]
                let logged = audit::log_order_submitted(audit, order, result.order_id);
                logged.map_err(|e| unlogged_end(&result, &e))?;
                return Ok(result);
            }
            Err(BrokerError::Stopped) => break None,
            Err(error) => error,
        };
        if !was_not_sent(&error) || attempt == MAX_ATTEMPTS {
            break Some(error);
        }
        let delay = Duration::from_secs(retry_backoff_secs(attempt));
        warn!(
            "{} was not sent on attempt {attempt}/{MAX_ATTEMPTS} (next in {delay:?}): {error}",
            order.symbol
        );
        if !wait_before_retry(delay, stop) {
            break None;
        }
        attempt += 1;
    };

    if let Some(broker_error) = broker_error.as_ref().filter(|error| may_be_live(error)) {
        error!("{} has no confirmed end: {broker_error}", order.symbol);
        // Without this record, the one before the send still asks for a recovery.
        if let Err(e) = audit::log_order_unconfirmed(audit, order, id, &broker_error.to_string()) {
            error!("The audit log does not have it: {e}");
        }
        return Err(Error::OrderUnconfirmed(format!(
            "{} {} {} (client order id {id}) may be live or filled: {broker_error}. \
             No more orders are sent. Check the account, then use `rebalancer recover`",
            order.action, order.shares, order.symbol
        )));
    }

    let (error_type, message) = match &broker_error {
        None => ("not_sent", "stopped before the order was sent".to_string()),
        Some(error) => {
            error!("Order for {} failed: {error}", order.symbol);
            let error_type = if was_not_sent(error) {
                "not_sent"
            } else {
                "permanent_error"
            };
            (error_type, format!("{error} (attempts: {attempt})"))
        }
    };
    let context = format!("symbol:{}, client_order_id:{id}", order.symbol);
    #[cfg(feature = "write_ahead_logging")]
    audit::log_order_failed_checkpoint(
        audit,
        sequence_number.saturating_add(1),
        error_type,
        &message,
        &context,
    )?;
    #[cfg(not(feature = "write_ahead_logging"))]
    audit::log_order_failed(audit, error_type, &message, &context)?;

    Err(match broker_error {
        None => Error::Aborted(format!(
            "stopped before the order for {} was sent",
            order.symbol
        )),
        Some(error @ (BrokerError::NotConnected | BrokerError::Auth(_))) => {
            Error::Connection(format!("order not sent: {error}"))
        }
        Some(error) => Error::Order(format!("order failed: {error}")),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::broker::BrokerResult;
    use nanobook_broker::error::BrokerError;

    /// Fills the order. Then the disk is full.
    struct FillsWhileTheDiskGetsFull;

    impl BrokerGateway for FillsWhileTheDiskGetsFull {
        fn account_summary(&self) -> BrokerResult<Account> {
            unreachable!("the test sends one order only")
        }

        fn positions(&self) -> BrokerResult<Vec<Position>> {
            unreachable!("the test sends one order only")
        }

        fn prices(&self, _: &[Symbol]) -> BrokerResult<Vec<(Symbol, i64)>> {
            unreachable!("the test sends one order only")
        }

        fn quotes(&self, _: &[Symbol]) -> BrokerResult<Vec<Quote>> {
            unreachable!("the test sends one order only")
        }

        fn open_orders(&self) -> BrokerResult<Vec<BrokerOrderStatus>> {
            unreachable!("the test sends one order only")
        }

        fn execute_limit_order(
            &self,
            symbol: Symbol,
            _: BrokerSide,
            shares: u64,
            _: i64,
            _: Option<&ClientOrderId>,
            _: Duration,
            _: &dyn Fn() -> bool,
        ) -> BrokerResult<orders::OrderResult> {
            audit::FREE_SPACE.set(Some(0));
            Ok(orders::OrderResult {
                symbol,
                order_id: 7,
                filled_shares: shares as i64,
                avg_fill_price: 1.0,
                commission: 0.0,
                status: OrderOutcome::Filled,
            })
        }

        fn cancel_order(&self, _: u64) -> BrokerResult<()> {
            unreachable!("the test sends one order only")
        }
    }

    #[test]
    fn an_order_whose_end_is_not_in_the_log_is_in_the_error() {
        let dir = tempfile::tempdir().unwrap();
        let mut log = AuditLog::open_in(&dir.path().join("audit.jsonl"), dir.path()).unwrap();
        let order = RebalanceOrder {
            symbol: Symbol::new("AAPL"),
            action: Action::Buy,
            shares: 10,
            limit_price_cents: 18_500,
            notional_cents: 185_000,
            description: "open",
        };
        let id = ClientOrderId::derive("scope", "AAPL", BrokerSide::Buy, 10);
        let result = execute_order_with_write_ahead(
            &FillsWhileTheDiskGetsFull,
            &mut log,
            &order,
            &id,
            Duration::from_secs(1),
            1,
            "ref",
            &|| false,
        );
        audit::FREE_SPACE.set(None);
        let error = result.unwrap_err();
        assert!(matches!(error, Error::Audit(_)), "{error}");
        let text = error.to_string();
        assert!(text.contains("Filled with 10 shares filled"), "{text}");
        assert!(text.contains("rebalancer recover"), "{text}");
    }

    #[test]
    fn pause_after_is_false_only_for_the_last_order() {
        assert!(!pause_after(0, 0));
        assert!(!pause_after(0, 1));
        assert!(pause_after(0, 2));
        assert!(pause_after(0, 3));
        assert!(pause_after(1, 3));
        assert!(!pause_after(2, 3));
        assert!(!pause_after(3, 3));
        assert!(!pause_after(4, 3));
    }

    #[test]
    fn retry_backoff_doubles_from_one_second() {
        let secs: Vec<u64> = (1..=5).map(retry_backoff_secs).collect();
        assert_eq!(secs, vec![1, 2, 4, 8, 16]);
    }

    /// Every error that is safe to send again, may be live, or is neither.
    /// Sending again after an unclear answer can double an order.
    #[test]
    fn broker_errors_are_sorted_by_what_happened_to_the_order() {
        let not_sent = [BrokerError::NotConnected, BrokerError::RateLimit];
        for error in &not_sent {
            assert!(was_not_sent(error), "{error}");
            assert!(!may_be_live(error), "{error}");
        }

        let unclear = [
            BrokerError::Connection("timeout".into()),
            BrokerError::ConnectionLost {
                order_id: 123,
                filled_quantity: 100,
            },
            BrokerError::ReconnectFailed {
                attempts: 3,
                reason: "timeout".into(),
            },
            BrokerError::OrderUnconfirmed {
                order_id: None,
                filled_quantity: 0,
                reason: "no answer".into(),
            },
            BrokerError::DuplicateOrder {
                client_order_id: "test-123".into(),
            },
        ];
        for error in &unclear {
            assert!(!was_not_sent(error), "{error}");
            assert!(may_be_live(error), "{error}");
        }

        let refused = [
            BrokerError::InvalidSymbol("BAD".into()),
            BrokerError::Auth("unauthorized".into()),
            BrokerError::Order("insufficient margin".into()),
            BrokerError::OrderRejected {
                order_id: Some(1),
                reason: "margin".into(),
            },
            BrokerError::Other("unknown error".into()),
        ];
        for error in &refused {
            assert!(!was_not_sent(error), "{error}");
            assert!(!may_be_live(error), "{error}");
        }
    }

    #[test]
    fn a_stop_request_ends_the_wait_before_a_retry() {
        assert!(wait_before_retry(Duration::from_millis(1), &|| false));
        let started_at = Instant::now();
        assert!(!wait_before_retry(Duration::from_secs(16), &|| true));
        assert!(started_at.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn test_shutdown_flag_sets_and_reads() {
        let shutdown = ShutdownFlag::new();
        assert!(!shutdown.is_requested());
        shutdown.request_shutdown();
        assert!(shutdown.is_requested());
    }

    #[test]
    fn test_multiple_shutdown_requests_are_idempotent() {
        let shutdown = ShutdownFlag::new();
        shutdown.request_shutdown();
        shutdown.request_shutdown();
        assert!(shutdown.is_requested());
    }

    #[test]
    fn test_remaining_orders_after_current_order() {
        assert_eq!(remaining_orders_after(0, 3), 2);
        assert_eq!(remaining_orders_after(1, 3), 1);
        assert_eq!(remaining_orders_after(2, 3), 0);
        assert_eq!(remaining_orders_after(3, 3), 0);
    }

    #[test]
    fn test_action_to_side_buy() {
        assert_eq!(action_to_side(Action::Buy), BrokerSide::Buy);
        assert_eq!(action_to_side(Action::BuyCover), BrokerSide::Buy);
    }

    #[test]
    fn test_action_to_side_sell() {
        assert_eq!(action_to_side(Action::Sell), BrokerSide::Sell);
        assert_eq!(action_to_side(Action::SellShort), BrokerSide::Sell);
    }

    // Feature flag gating tests

    #[test]
    fn test_cfg_macro_compiles_correctly() {
        // This test verifies that the cfg macro compiles correctly with both feature states
        // The test itself will compile and run in both configurations
        #[cfg(feature = "write_ahead_logging")]
        let feature_enabled = true;
        #[cfg(not(feature = "write_ahead_logging"))]
        let feature_enabled = false;

        // Just verify the test compiles and runs
        let _ = feature_enabled;
    }

    #[test]
    fn test_feature_flag_does_not_affect_other_modules() {
        // Verify that other functions in the module work regardless of feature flag
        // Test action_to_side which is not feature-gated
        assert_eq!(action_to_side(Action::Buy), BrokerSide::Buy);
        assert_eq!(action_to_side(Action::Sell), BrokerSide::Sell);

        // Test enforce_max_orders_per_run which is not feature-gated
        assert!(enforce_max_orders_per_run(3, 5).is_ok());
        assert!(enforce_max_orders_per_run(10, 5).is_err());
    }

    fn quote(symbol: &str, bid: i64, ask: i64, last: i64) -> Quote {
        Quote {
            symbol: Symbol::new(symbol),
            bid_cents: bid,
            ask_cents: ask,
            last_cents: last,
            volume: 0,
            timestamp: std::time::SystemTime::now(),
        }
    }

    #[test]
    fn quote_mid_cents_uses_bid_ask_then_sides_then_last() {
        assert_eq!(
            quote_mid_cents(&quote("AAPL", 10_000, 10_004, 9_000)),
            10_002
        );
        assert_eq!(quote_mid_cents(&quote("AAPL", 10_000, 0, 9_000)), 10_000);
        assert_eq!(quote_mid_cents(&quote("AAPL", 0, 10_004, 9_000)), 10_004);
        assert_eq!(quote_mid_cents(&quote("AAPL", 0, 0, 9_000)), 9_000);
    }

    #[test]
    fn quote_mid_prices_preserves_input_order() {
        let q1 = quote("AAPL", 10_000, 10_004, 9_000);
        let q2 = quote("MSFT", 39_990, 40_010, 40_000);
        let prices = quote_mid_prices(&[q1, q2]);
        assert_eq!(
            prices,
            vec![(Symbol::new("AAPL"), 10_002), (Symbol::new("MSFT"), 40_000)]
        );
    }

    #[test]
    #[cfg(unix)]
    fn sigterm_sets_shutdown_flag() {
        let flag = ShutdownFlag::new();
        flag.install_sigterm_handler().unwrap();
        assert!(!flag.is_requested());
        signal_hook::low_level::raise(signal_hook::consts::SIGTERM).unwrap();
        let start = std::time::Instant::now();
        while !flag.is_requested() && start.elapsed() < Duration::from_secs(2) {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(flag.is_requested());
    }

    #[test]
    fn enforce_max_orders_equal_limit_is_ok() {
        assert!(enforce_max_orders_per_run(5, 5).is_ok());
        let err = enforce_max_orders_per_run(6, 5).unwrap_err();
        match err {
            Error::RiskFailed(m) => {
                assert_eq!(m, "6 orders generated, but max_orders_per_run is 5");
            }
            other => panic!("expected RiskFailed, got {other:?}"),
        }
    }

    #[test]
    fn to_current_positions_copies_symbol_qty_and_avg_cost() {
        let input = vec![
            Position {
                symbol: Symbol::new("AAPL"),
                quantity: 100,
                avg_cost_cents: 15_025,
                market_value_cents: 0,
                unrealized_pnl_cents: 0,
            },
            Position {
                symbol: Symbol::new("MSFT"),
                quantity: -30,
                avg_cost_cents: 40_000,
                market_value_cents: 0,
                unrealized_pnl_cents: 0,
            },
        ];
        let out = to_current_positions(&input);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].symbol, Symbol::new("AAPL"));
        assert_eq!(out[0].quantity, 100);
        assert_eq!(out[0].avg_cost_cents, 15_025);
        assert_eq!(out[1].symbol, Symbol::new("MSFT"));
        assert_eq!(out[1].quantity, -30);
        assert_eq!(out[1].avg_cost_cents, 40_000);
        assert!(to_current_positions(&[]).is_empty());
    }
}

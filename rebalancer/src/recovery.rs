//! Crash recovery and state reconstruction from audit logs.

use crate::audit::Checkpoint;
use crate::config::Config;
use crate::diff::CurrentPosition;
use crate::error::{Error, Result};
use crate::settle::{SentOrder, Settlement};
use crate::target::TargetSpec;
use nanobook::Symbol;
use nanobook_broker::Broker;
use nanobook_broker::error::BrokerError;
use nanobook_broker::types::{BrokerOrderStatus, f64_cents_checked};
use serde::{Deserialize, Serialize};
use std::time::Duration;
use time::OffsetDateTime;

/// An order that was sent just before its program ended can still be on its way
/// to the broker. Give it this long before the list of open orders is read.
pub(crate) const LATE_ORDER_WAIT: Duration = Duration::from_secs(3);

/// Recovery action to take after a crash.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RecoveryAction {
    /// Safe to restart the entire rebalance from the beginning
    Restart,
    /// Resume from the last known good checkpoint
    Resume,
    /// Requires operator intervention to review state and decide on action
    ManualReview,
    /// Rollback submitted orders (if possible) and restart
    Rollback,
}

/// Reconstructed state from audit log.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecoveredState {
    /// The last checkpoint reached before the crash
    pub checkpoint: Checkpoint,
    /// Sequence number of the last checkpoint
    pub sequence_number: u64,
    /// Timestamp of the last checkpoint
    #[serde(with = "crate::timestamp")]
    pub timestamp: OffsetDateTime,
    /// The account that the state belongs to. `None` when the log names none.
    #[serde(default)]
    pub account: Option<String>,
    /// Current positions (as of last checkpoint)
    pub positions: Vec<CurrentPosition>,
    /// Whether the last run logged the positions. Without that, a symbol that
    /// is missing from `positions` says nothing.
    #[serde(default)]
    pub positions_known: bool,
    /// Whether the log names an order that `orders` cannot show: its event
    /// cannot be read, or a second plan replaced it before its end was known.
    #[serde(default)]
    pub unclear_orders: bool,
    /// Orders submitted (as of last checkpoint)
    pub orders: Vec<RecoveredOrder>,
    /// Total equity (as of last checkpoint)
    pub equity_cents: i64,
    /// Whether the run completed successfully
    pub run_completed: bool,
    /// Whether positions fetch intent was logged (write-ahead logging)
    #[cfg(feature = "write_ahead_logging")]
    pub positions_intent_logged: bool,
    /// Whether positions fetch result was logged (write-ahead logging)
    #[cfg(feature = "write_ahead_logging")]
    pub positions_result_logged: bool,
    /// Whether quotes fetch intent was logged (write-ahead logging)
    #[cfg(feature = "write_ahead_logging")]
    pub quotes_intent_logged: bool,
    /// Whether quotes fetch result was logged (write-ahead logging)
    #[cfg(feature = "write_ahead_logging")]
    pub quotes_result_logged: bool,
    /// Whether account summary fetch intent was logged (write-ahead logging)
    #[cfg(feature = "write_ahead_logging")]
    pub account_summary_intent_logged: bool,
    /// Whether account summary fetch result was logged (write-ahead logging)
    #[cfg(feature = "write_ahead_logging")]
    pub account_summary_result_logged: bool,
    /// Whether cancel intent was logged (write-ahead logging)
    #[cfg(feature = "write_ahead_logging")]
    pub cancel_intent_logged: bool,
    /// Whether cancel result was logged (write-ahead logging)
    #[cfg(feature = "write_ahead_logging")]
    pub cancel_result_logged: bool,
    /// Last positions intent checkpoint sequence.
    #[cfg(feature = "write_ahead_logging")]
    pub last_positions_intent_sequence: Option<u64>,
    /// Last positions result checkpoint sequence.
    #[cfg(feature = "write_ahead_logging")]
    pub last_positions_result_sequence: Option<u64>,
    /// Last quotes intent checkpoint sequence.
    #[cfg(feature = "write_ahead_logging")]
    pub last_quotes_intent_sequence: Option<u64>,
    /// Last quotes result checkpoint sequence.
    #[cfg(feature = "write_ahead_logging")]
    pub last_quotes_result_sequence: Option<u64>,
    /// Last account summary intent checkpoint sequence.
    #[cfg(feature = "write_ahead_logging")]
    pub last_account_summary_intent_sequence: Option<u64>,
    /// Last account summary result checkpoint sequence.
    #[cfg(feature = "write_ahead_logging")]
    pub last_account_summary_result_sequence: Option<u64>,
    /// Last cancel intent checkpoint sequence.
    #[cfg(feature = "write_ahead_logging")]
    pub last_cancel_intent_sequence: Option<u64>,
    /// Last cancel result checkpoint sequence.
    #[cfg(feature = "write_ahead_logging")]
    pub last_cancel_result_sequence: Option<u64>,
    /// Whether a cancellation failed, or has no answer in the log.
    #[cfg(feature = "write_ahead_logging")]
    pub cancel_failed: bool,
}

/// Order reconstructed from audit log.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecoveredOrder {
    pub symbol: Symbol,
    pub action: String,
    pub shares: i64,
    pub limit_price_cents: i64,
    pub ibkr_id: i32,
    pub client_order_id: Option<String>,
    pub submitted: bool,
    pub filled: bool,
    pub failed: bool,
    pub failure_reason: Option<String>,
    /// When the log announced the order. `None` for an order that is only planned.
    #[serde(default, with = "crate::timestamp::option")]
    pub sent_at: Option<OffsetDateTime>,
}

/// Discrepancy between broker state and reconstructed state.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Discrepancy {
    /// Order exists in broker but not in reconstructed state (orphan order)
    OrphanOrder {
        broker_order_id: u64,
        symbol: String,
        status: String,
    },
    /// Order exists in reconstructed state but not in broker open orders
    MissingOrder {
        symbol: String,
        expected_status: String,
    },
    /// Order status mismatch between broker and reconstructed state
    OrderStatusMismatch {
        symbol: String,
        broker_status: String,
        expected_status: String,
    },
    /// Position mismatch between broker and reconstructed state
    PositionMismatch {
        symbol: String,
        broker_qty: i64,
        expected_qty: i64,
    },
    /// Incomplete order intent (OrderIntent without OrderSubmitted or OrderFailed)
    IncompleteIntent {
        symbol: String,
        client_order_id: Option<String>,
    },
    /// Incomplete positions intent (PositionsIntent without PositionsResult)
    #[cfg(feature = "write_ahead_logging")]
    IncompletePositionsIntent {
        target_spec_reference: Option<String>,
    },
    /// Incomplete quotes intent (QuotesIntent without QuotesResult)
    #[cfg(feature = "write_ahead_logging")]
    IncompleteQuotesIntent {
        target_spec_reference: Option<String>,
    },
    /// Incomplete account summary intent (AccountSummaryIntent without AccountSummaryResult)
    #[cfg(feature = "write_ahead_logging")]
    IncompleteAccountSummaryIntent {
        target_spec_reference: Option<String>,
    },
    /// Incomplete cancel intent (CancelIntent without CancelResult)
    #[cfg(feature = "write_ahead_logging")]
    IncompleteCancelIntent {
        order_id: Option<u64>,
        cancellation_reason: Option<String>,
    },
}

/// Report of discrepancies between broker state and reconstructed state.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiscrepancyReport {
    pub discrepancies: Vec<Discrepancy>,
    pub has_critical_issues: bool,
}

/// An empty list would read as "no open orders" or "no positions".
fn broker_unreadable(what: &str, error: &BrokerError) -> Error {
    Error::Recovery(format!("the broker's {what} could not be read: {error}"))
}

/// Compare broker state with reconstructed state and generate discrepancy report.
///
/// It reads every open order of the account, also those of other API clients
/// and of TWS: each of them can still change the positions. An order that is
/// live at the broker while the log says that it is over is an
/// [`OrphanOrder`](Discrepancy::OrphanOrder).
///
/// # Errors
///
/// [`Error::Recovery`] when the broker's open orders or positions cannot be read.
pub fn compare_broker_state(
    broker: &dyn Broker,
    recovered_state: &RecoveredState,
) -> Result<DiscrepancyReport> {
    let mut discrepancies = Vec::new();

    // Get broker open orders
    let broker_orders = broker
        .all_open_orders()
        .map_err(|error| broker_unreadable("open orders", &error))?;

    // Check for orphan orders (in broker but not in reconstructed state)
    for broker_order in broker_orders.iter().filter(|order| order.is_live()) {
        let is_orphan = !recovered_state
            .orders
            .iter()
            .any(|recovered| recovered.has_unknown_end() && recovered.is_same_as(broker_order));

        if is_orphan {
            discrepancies.push(Discrepancy::OrphanOrder {
                broker_order_id: broker_order.id.0,
                symbol: broker_order
                    .symbol
                    .map_or_else(|| "UNKNOWN".to_string(), |s| s.as_str().to_string()),
                status: format!("{:?}", broker_order.status),
            });
        }
    }

    // Check for missing orders (in reconstructed state but not in broker)
    for recovered_order in &recovered_state.orders {
        if recovered_order.submitted && recovered_order.has_unknown_end() {
            let is_missing = !broker_orders
                .iter()
                .any(|broker_order| recovered_order.is_same_as(broker_order));

            if is_missing {
                discrepancies.push(Discrepancy::MissingOrder {
                    symbol: recovered_order.symbol.as_str().to_string(),
                    expected_status: "Submitted but not filled".to_string(),
                });
            }
        }
    }

    // Get broker positions
    let broker_positions = broker
        .positions()
        .map_err(|error| broker_unreadable("positions", &error))?;

    // Check for position mismatches
    for broker_position in &broker_positions {
        let recovered_position = recovered_state
            .positions
            .iter()
            .find(|rp| rp.symbol == broker_position.symbol);

        let expected_qty = match recovered_position {
            Some(position) => position.quantity,
            None if recovered_state.positions_known => 0,
            // The run stopped before it read the positions.
            None => continue,
        };
        if expected_qty != broker_position.quantity {
            discrepancies.push(Discrepancy::PositionMismatch {
                symbol: broker_position.symbol.as_str().to_string(),
                broker_qty: broker_position.quantity,
                expected_qty,
            });
        }
    }

    // Check for positions in recovered state but not in broker
    for recovered_position in &recovered_state.positions {
        let is_missing = !broker_positions
            .iter()
            .any(|bp| bp.symbol == recovered_position.symbol);
        if is_missing {
            discrepancies.push(Discrepancy::PositionMismatch {
                symbol: recovered_position.symbol.as_str().to_string(),
                broker_qty: 0,
                expected_qty: recovered_position.quantity,
            });
        }
    }

    // Check for incomplete order intents (OrderIntent without OrderSubmitted or OrderFailed)
    for order in &recovered_state.orders {
        // An order is incomplete if it has a client_order_id but is neither submitted nor failed
        if order.is_incomplete() {
            discrepancies.push(Discrepancy::IncompleteIntent {
                symbol: order.symbol.as_str().to_string(),
                client_order_id: order.client_order_id.clone(),
            });
        }
    }

    // Check for incomplete positions intent (PositionsIntent without PositionsResult)
    #[cfg(feature = "write_ahead_logging")]
    if recovered_state.positions_intent_logged && !recovered_state.positions_result_logged {
        discrepancies.push(Discrepancy::IncompletePositionsIntent {
            target_spec_reference: None,
        });
    }

    // Check for incomplete quotes intent (QuotesIntent without QuotesResult)
    #[cfg(feature = "write_ahead_logging")]
    if recovered_state.quotes_intent_logged && !recovered_state.quotes_result_logged {
        discrepancies.push(Discrepancy::IncompleteQuotesIntent {
            target_spec_reference: None,
        });
    }

    // Check for incomplete account summary intent (AccountSummaryIntent without AccountSummaryResult)
    #[cfg(feature = "write_ahead_logging")]
    if recovered_state.account_summary_intent_logged
        && !recovered_state.account_summary_result_logged
    {
        discrepancies.push(Discrepancy::IncompleteAccountSummaryIntent {
            target_spec_reference: None,
        });
    }

    // Check for incomplete cancel intent (CancelIntent without CancelResult)
    #[cfg(feature = "write_ahead_logging")]
    if recovered_state.cancel_intent_logged && !recovered_state.cancel_result_logged {
        discrepancies.push(Discrepancy::IncompleteCancelIntent {
            order_id: None,
            cancellation_reason: None,
        });
    }

    let has_critical_issues = !discrepancies.is_empty();

    Ok(DiscrepancyReport {
        discrepancies,
        has_critical_issues,
    })
}

/// Convert an audit `limit` dollar amount to cents.
///
/// A number that is not an amount of money means that the log is damaged.
fn audit_dollars_to_cents(limit_dollars: f64) -> Result<i64> {
    f64_cents_checked(limit_dollars, "limit")
        .map_err(|error| Error::AuditValidation(error.to_string()))
}

/// Find one open order of `symbol` whose filled and remaining shares sum to
/// `quantity`.
///
/// An order with another symbol, or with no symbol, does not match. A filled
/// order does not match. Two matches return an error.
///
/// A match by quantity is a guess: the order can come from another program.
/// [`reconcile_incomplete_intents`] looks orders up by client order id instead.
#[cfg(feature = "write_ahead_logging")]
pub fn reconcile_order_intent(
    broker: &dyn Broker,
    symbol: &Symbol,
    quantity: i64,
) -> Result<Option<u64>> {
    reconcile_order_intent_with(broker, symbol, quantity, &mut std::thread::sleep)
}

/// Find one open order of `symbol` whose filled and remaining shares sum to
/// `quantity`.
///
/// The open-order query retries five times. `sleep` receives each delay.
#[cfg(feature = "write_ahead_logging")]
pub fn reconcile_order_intent_with(
    broker: &dyn Broker,
    symbol: &Symbol,
    quantity: i64,
    sleep: &mut dyn FnMut(Duration),
) -> Result<Option<u64>> {
    let expected = u64::try_from(quantity).unwrap_or(0);
    let orders = retry_query(sleep, || broker.open_orders())?;
    let mut matched = None;
    for order in &orders {
        if !order_matches_intent(order, symbol, expected) {
            continue;
        }
        if matched.is_some() {
            return Err(Error::Recovery(format!(
                "More than one open order matches quantity {quantity}"
            )));
        }
        matched = Some(order.id.0);
        tracing::debug!(
            symbol = %symbol,
            quantity,
            broker_order_id = order.id.0,
            filled = order.filled_quantity,
            remaining = order.remaining_quantity,
            "matched open order by symbol and original quantity"
        );
    }
    Ok(matched)
}

/// An open order matches an intent when it has the intent's symbol and its
/// filled and remaining shares sum to `expected`.
#[cfg(feature = "write_ahead_logging")]
fn order_matches_intent(order: &BrokerOrderStatus, symbol: &Symbol, expected: u64) -> bool {
    order.symbol == Some(*symbol)
        && order.remaining_quantity > 0
        && order.filled_quantity.checked_add(order.remaining_quantity) == Some(expected)
}

/// Ask the broker a question that changes nothing, at most five times.
#[cfg(any(feature = "write_ahead_logging", feature = "guaranteed_kill_switch"))]
fn retry_query<T>(
    sleep: &mut dyn FnMut(Duration),
    query: impl Fn() -> std::result::Result<T, nanobook_broker::BrokerError>,
) -> Result<T> {
    const MAX_RETRIES: usize = 5;
    const BASE_DELAY_MS: u64 = 1000;

    let mut attempt = 0;
    loop {
        match query() {
            Ok(answer) => return Ok(answer),
            Err(error) if attempt + 1 < MAX_RETRIES => {
                let delay_ms = BASE_DELAY_MS * 2_u64.pow(attempt as u32);
                tracing::warn!(
                    "Broker query failed (attempt {}/{}), retrying in {}ms: {}",
                    attempt + 1,
                    MAX_RETRIES,
                    delay_ms,
                    error
                );
                sleep(Duration::from_millis(delay_ms));
                attempt += 1;
            }
            Err(error) => {
                return Err(Error::Recovery(format!(
                    "Broker query failed after {MAX_RETRIES} attempts: {error}"
                )));
            }
        }
    }
}

/// Ask the broker what became of one order without a known end. The error is the
/// reason why nobody can tell.
///
/// `is_ambiguous` says that two orders have the id, `was_accepted` that the log
/// has the answer of the broker to the order.
#[cfg(any(feature = "write_ahead_logging", feature = "guaranteed_kill_switch"))]
fn look_up(
    broker: &dyn Broker,
    symbol: &Symbol,
    id: &str,
    is_ambiguous: bool,
    was_accepted: bool,
    sleep: &mut dyn FnMut(Duration),
) -> std::result::Result<BrokerOrderStatus, String> {
    if is_ambiguous {
        return Err(format!(
            "{symbol}: two orders have the id {id}, so an answer of the broker can mean either"
        ));
    }
    match retry_query(sleep, || broker.find_order(symbol, id)) {
        Ok(Some(status)) => Ok(status),
        // It can still be on its way, or its record is gone since midnight.
        Ok(None) if was_accepted => Err(format!(
            "{symbol}: the broker accepted order {id} and lists it no more"
        )),
        Ok(None) => Err(format!("{symbol}: the broker does not list order {id}")),
        Err(error) => Err(format!(
            "{symbol}: order {id} could not be looked up: {error}"
        )),
    }
}

/// The orders of `account` in the log that neither the log nor the broker shows
/// as over, each with the reason. Nothing is appended to the log.
#[cfg(feature = "guaranteed_kill_switch")]
pub(crate) fn orders_not_over(
    broker: &dyn Broker,
    audit_log_path: &std::path::Path,
    account: &str,
    sleep: &mut dyn FnMut(Duration),
) -> Result<Vec<String>> {
    let orders = crate::settle::orders_without_an_end(audit_log_path, account)?;
    if orders.is_empty() {
        return Ok(Vec::new());
    }
    let reused_ids = ids_of_several_runs(audit_log_path, Some(account))?;
    let mut not_over = Vec::new();
    for order in &orders {
        let symbol = Symbol::try_new(&order.symbol);
        let (Some(symbol), Some(id)) = (symbol, order.client_order_id.as_deref()) else {
            not_over.push(format!("{order}: the log has no id to look it up with"));
            continue;
        };
        let same_id =
            |other: &&crate::kill::DanglingOrder| other.client_order_id.as_deref() == Some(id);
        let is_ambiguous = reused_ids.contains(id) || orders.iter().filter(same_id).count() > 1;
        match look_up(broker, &symbol, id, is_ambiguous, order.ibkr_id != 0, sleep) {
            Ok(status) if status.is_live() => {
                not_over.push(format!(
                    "{symbol}: order {id} is live, number {}",
                    status.id.0
                ));
            }
            Ok(_) => {}
            Err(reason) => not_over.push(reason),
        }
    }
    Ok(not_over)
}

/// Ask the broker what became of each order without a known end.
///
/// The broker is asked with the client order id, which the order carried. Only
/// the records of the account in `recovered_state` count, and the appended
/// events name it: a log can hold the runs of several accounts.
///
/// - The order is live, or the broker holds it: `OrderSubmitted` is appended.
/// - The order ended: `OrderSubmitted` and `OrderFilled` are appended, with
///   the filled quantity.
/// - The log has `OrderSubmitted` already: only the end is appended. A recovery
///   that stopped halfway, or that found a live order, can thus run again.
/// - The broker does not list the order: nothing is appended, and the order stays
///   unclear. It can still be on its way, and a broker lists only the orders and
///   fills of the current day.
///
/// # Errors
///
/// [`Error::Recovery`] when an order stays unclear. Then a person must look at
/// the broker, and settle the order with [`crate::settle::settle_orders`].
#[cfg(feature = "write_ahead_logging")]
pub fn reconcile_incomplete_intents(
    broker: &dyn Broker,
    recovered_state: &RecoveredState,
    audit_log_path: &std::path::Path,
) -> Result<()> {
    reconcile_with(
        broker,
        recovered_state,
        audit_log_path,
        &mut std::thread::sleep,
    )
}

#[cfg(feature = "write_ahead_logging")]
fn reconcile_with(
    broker: &dyn Broker,
    recovered_state: &RecoveredState,
    audit_log_path: &std::path::Path,
    sleep: &mut dyn FnMut(Duration),
) -> Result<()> {
    use crate::audit::AuditLog;

    let incomplete: Vec<&RecoveredOrder> = recovered_state
        .orders
        .iter()
        .filter(|order| order.client_order_id.is_some() && order.has_unknown_end())
        .collect();
    if incomplete.is_empty() {
        return Ok(());
    }

    let workdir = audit_log_path
        .parent()
        .ok_or_else(|| Error::Recovery("Invalid audit log path".to_string()))?;
    let mut audit = AuditLog::open_in(audit_log_path, workdir)?;
    let mut next_sequence = crate::audit::max_checkpoint_sequence(audit_log_path)? + 1;
    audit.account.clone_from(&recovered_state.account);
    let mut append = |checkpoint: Checkpoint, data: serde_json::Value| -> Result<()> {
        audit.log_checkpoint(checkpoint, next_sequence, data)?;
        next_sequence += 1;
        Ok(())
    };

    let total = incomplete.len();
    let reused_ids = ids_of_several_runs(audit_log_path, recovered_state.account.as_deref())?;
    let mut unclear = Vec::new();
    for order in incomplete {
        let symbol = order.symbol.as_str();
        let id = order.client_order_id.as_deref().unwrap_or_default();
        let same_id = |other: &&RecoveredOrder| other.client_order_id.as_deref() == Some(id);
        let is_ambiguous =
            reused_ids.contains(id) || recovered_state.orders.iter().filter(same_id).count() > 1;
        let status = match look_up(
            broker,
            &order.symbol,
            id,
            is_ambiguous,
            order.submitted,
            &mut *sleep,
        ) {
            Ok(status) => status,
            Err(reason) => {
                unclear.push(reason);
                continue;
            }
        };

        tracing::info!(
            "{symbol}: found as order {} ({:?})",
            status.id.0,
            status.status
        );
        if !order.submitted {
            append(
                Checkpoint::OrderSubmitted,
                serde_json::json!({
                    "symbol": symbol,
                    "client_order_id": id,
                    "ibkr_id": status.id.0,
                    "reconciled": true,
                }),
            )?;
        }
        if !status.is_live() {
            // 0 means that the broker provided no average price for all the shares.
            let cents = Some(status.avg_fill_price_cents).filter(|cents| *cents != 0);
            append(
                Checkpoint::OrderFilled,
                serde_json::json!({
                    "symbol": symbol,
                    "client_order_id": id,
                    "ibkr_id": status.id.0,
                    "filled": status.filled_quantity,
                    "avg_price": cents.map(|cents| cents as f64 / 100.0),
                    // The dollars above are rounded when they are very large.
                    "avg_price_cents": cents,
                    "status": format!("{:?}", status.status),
                    "reconciled": true,
                }),
            )?;
        }
    }

    tracing::info!(
        "Broker reconciliation complete: {} reconciled, {} failed",
        total - unclear.len(),
        unclear.len()
    );
    if unclear.is_empty() {
        Ok(())
    } else {
        Err(Error::Recovery(format!(
            "Failed to reconcile {} incomplete intents: {}. Look in the broker's own interface. \
             When such an order is over, run `rebalancer settle`",
            unclear.len(),
            unclear.join("; ")
        )))
    }
}

/// The client order ids that more than one run of the account announced.
///
/// Two runs for one target use the same ids. The recovered state shows only the
/// orders that still matter, but the broker also knows those that are over.
#[cfg(any(feature = "write_ahead_logging", feature = "guaranteed_kill_switch"))]
fn ids_of_several_runs(
    audit_log_path: &std::path::Path,
    account: Option<&str>,
) -> Result<std::collections::HashSet<String>> {
    let mut accounts = crate::audit::EventAccounts::default();
    let mut run = 0_usize;
    let mut first_runs = std::collections::HashMap::<String, usize>::new();
    let mut reused = std::collections::HashSet::new();
    for event in crate::audit::parse_audit_events(audit_log_path)? {
        let owner = accounts.owner_of(&event.event, &event.data);
        if !crate::audit::same_account(owner.as_deref(), account) {
            continue;
        }
        let is_announcement = event.event == crate::audit::ORDER_SENDING_EVENT
            || Checkpoint::from_event_name(&event.event) == Some(Checkpoint::OrderIntent);
        if Checkpoint::from_event_name(&event.event) == Some(Checkpoint::RunStarted) {
            run += 1;
        } else if is_announcement && let Some(id) = event.data["client_order_id"].as_str() {
            // One run can announce an order twice: before each attempt.
            if *first_runs.entry(id.to_string()).or_insert(run) != run {
                reused.insert(id.to_string());
            }
        }
    }
    Ok(reused)
}

impl RecoveredOrder {
    /// True when the order was about to be sent and its end is not known.
    pub fn is_incomplete(&self) -> bool {
        self.client_order_id.is_some() && !self.submitted && !self.failed
    }

    /// True when the order was sent, or about to be sent, and the log does not
    /// show how it ended.
    pub fn has_unknown_end(&self) -> bool {
        (self.submitted || self.is_incomplete()) && !self.filled && !self.failed
    }

    /// True when the broker's row shows this order.
    ///
    /// The client order id decides. IBKR numbers the orders of each API client
    /// separately, so the number is used only when one side has no id. A row with
    /// a symbol that cannot be read is no proof: it stays an order of its own.
    fn is_same_as(&self, row: &BrokerOrderStatus) -> bool {
        let is_named = match (&self.client_order_id, &row.client_order_id) {
            (Some(own), Some(other)) => own == other,
            _ => self.submitted && self.ibkr_id as u64 == row.id.0,
        };
        is_named && row.symbol == Some(self.symbol)
    }
}

impl RecoveredState {
    /// Create an empty recovered state.
    pub fn new() -> Self {
        Self {
            checkpoint: Checkpoint::RunStarted,
            sequence_number: 0,
            timestamp: OffsetDateTime::now_utc(),
            account: None,
            positions: Vec::new(),
            positions_known: false,
            unclear_orders: false,
            orders: Vec::new(),
            equity_cents: 0,
            run_completed: false,
            #[cfg(feature = "write_ahead_logging")]
            positions_intent_logged: false,
            #[cfg(feature = "write_ahead_logging")]
            positions_result_logged: false,
            #[cfg(feature = "write_ahead_logging")]
            quotes_intent_logged: false,
            #[cfg(feature = "write_ahead_logging")]
            quotes_result_logged: false,
            #[cfg(feature = "write_ahead_logging")]
            account_summary_intent_logged: false,
            #[cfg(feature = "write_ahead_logging")]
            account_summary_result_logged: false,
            #[cfg(feature = "write_ahead_logging")]
            cancel_intent_logged: false,
            #[cfg(feature = "write_ahead_logging")]
            cancel_result_logged: false,
            #[cfg(feature = "write_ahead_logging")]
            last_positions_intent_sequence: None,
            #[cfg(feature = "write_ahead_logging")]
            last_positions_result_sequence: None,
            #[cfg(feature = "write_ahead_logging")]
            last_quotes_intent_sequence: None,
            #[cfg(feature = "write_ahead_logging")]
            last_quotes_result_sequence: None,
            #[cfg(feature = "write_ahead_logging")]
            last_account_summary_intent_sequence: None,
            #[cfg(feature = "write_ahead_logging")]
            last_account_summary_result_sequence: None,
            #[cfg(feature = "write_ahead_logging")]
            last_cancel_intent_sequence: None,
            #[cfg(feature = "write_ahead_logging")]
            last_cancel_result_sequence: None,
            #[cfg(feature = "write_ahead_logging")]
            cancel_failed: false,
        }
    }

    /// True when a cancel failed or has no result.
    #[cfg(feature = "write_ahead_logging")]
    fn has_open_cancel(&self) -> bool {
        self.cancel_failed
            || self.last_cancel_intent_sequence.is_some_and(|intent| {
                self.last_cancel_result_sequence
                    .is_none_or(|result| result < intent)
            })
    }

    /// Determine the recovery action based on the reconstructed state.
    pub fn determine_recovery_action(&self) -> RecoveryAction {
        // Check for incomplete cancel intent (CancelIntent without CancelResult) before
        // the orders-empty shortcut. A cancellation may be initiated by an operator
        // or future kill-switch path even when the reconstructed order list is empty;
        // the broker-side cancellation state is still safety-critical.
        #[cfg(feature = "write_ahead_logging")]
        if self.has_open_cancel() {
            return RecoveryAction::ManualReview;
        }

        if self.unclear_orders {
            return RecoveryAction::ManualReview;
        }

        // Safe to restart when the run completed and left no order without a known
        // end, or when it stopped before it had any orders.
        let completed = self.run_completed && !self.orders.iter().any(|o| o.has_unknown_end());
        if completed || self.orders.is_empty() {
            return RecoveryAction::Restart;
        }

        // Check for incomplete intents (OrderIntent without OrderSubmitted or OrderFailed)
        let has_incomplete_intents = self.orders.iter().any(RecoveredOrder::is_incomplete);

        if has_incomplete_intents {
            // Incomplete intents require broker reconciliation
            // If write_ahead_logging feature is enabled, reconciliation will be attempted
            // Otherwise, manual review is required
            #[cfg(feature = "write_ahead_logging")]
            return RecoveryAction::Resume; // Will trigger broker reconciliation

            #[cfg(not(feature = "write_ahead_logging"))]
            return RecoveryAction::ManualReview;
        }

        // If crashed after order submission but before fills, need manual review.
        // This holds also when the run stopped in a read-only request (positions,
        // quotes, account summary): the request is harmless, the order is not.
        let has_unfilled_orders = self.orders.iter().any(RecoveredOrder::has_unknown_end);
        if has_unfilled_orders {
            return RecoveryAction::ManualReview;
        }

        // If crashed after all orders filled, safe to restart
        RecoveryAction::Restart
    }
}

impl Default for RecoveredState {
    fn default() -> Self {
        Self::new()
    }
}

/// Orders of earlier runs without a known end.
#[derive(Default)]
struct EarlierOrders {
    orders: Vec<RecoveredOrder>,
    /// The log names an order that `orders` cannot show.
    unclear_orders: bool,
    /// A cancel failed or was not answered. Its order can be any open order.
    #[cfg(feature = "write_ahead_logging")]
    open_cancel: bool,
}

impl EarlierOrders {
    /// Take over what the run in `state` left without a known end.
    fn carry_over(&mut self, state: RecoveredState) {
        #[cfg(feature = "write_ahead_logging")]
        {
            self.open_cancel |= state.has_open_cancel();
        }
        self.unclear_orders |= state.unclear_orders;
        let orders = state.orders.into_iter();
        self.orders
            .extend(orders.filter(RecoveredOrder::has_unknown_end));
    }

    fn merge_into(self, state: &mut RecoveredState) {
        // The last run can be complete, but the log as a whole is not.
        state.run_completed &= !self.orders.iter().any(RecoveredOrder::has_unknown_end);
        if self.unclear_orders {
            state.unclear_orders = true;
            state.run_completed = false;
        }
        #[cfg(feature = "write_ahead_logging")]
        if self.open_cancel {
            state.cancel_failed = true;
            state.run_completed = false;
        }
        state.orders.splice(0..0, self.orders);
    }
}

/// Reconstruct state from audit log.
///
/// This function reads the audit log and reconstructs the state at the
/// time of the last checkpoint. It returns the reconstructed state and
/// the recommended recovery action.
///
/// The state is that of the last run and of its account. Orders of earlier runs
/// without a known end are part of it, until recovery finds their end at the
/// broker or a person settles them.
pub fn reconstruct_state(
    audit_log_path: &std::path::Path,
) -> Result<(RecoveredState, RecoveryAction)> {
    reconstruct_state_for(audit_log_path, None)
}

/// Reconstruct the state of one account. Without `account`: of the account of
/// the last run. Events of runs for other accounts are left out.
fn reconstruct_state_for(
    audit_log_path: &std::path::Path,
    account: Option<&str>,
) -> Result<(RecoveredState, RecoveryAction)> {
    let events = crate::audit::parse_audit_events(audit_log_path)?;
    let is_start = |event: &crate::audit::AuditEvent| {
        Checkpoint::from_event_name(&event.event) == Some(Checkpoint::RunStarted)
    };
    let account = account.map(str::to_string).or_else(|| {
        let start = events.iter().rev().find(|event| is_start(event));
        start.and_then(|event| event.data["account"].as_str().map(str::to_string))
    });

    let mut accounts = crate::audit::EventAccounts::default();
    let mut earlier = EarlierOrders::default();
    let mut state = RecoveredState::new();
    #[cfg_attr(not(feature = "write_ahead_logging"), allow(unused_mut))]
    let mut open_cancels = std::collections::HashSet::<u64>::new();

    for event in events {
        let owner = accounts.owner_of(&event.event, &event.data);
        if !crate::audit::same_account(owner.as_deref(), account.as_deref()) {
            continue;
        }
        // No open order: then a cancel without an answer has nothing left to end.
        #[cfg(feature = "write_ahead_logging")]
        if event.event == crate::audit::OPEN_ORDERS_CHECKED_EVENT {
            let none_open = event.data["symbols"].as_array().is_some_and(Vec::is_empty);
            if owner == account && event.data["count"] == 0 && none_open {
                earlier.open_cancel = false;
            }
            continue;
        }
        let text = |key: &str| event.data.get(key).and_then(|value| value.as_str());

        if event.event == crate::audit::ORDER_SETTLED_EVENT {
            let orders = earlier.orders.iter_mut().chain(&mut state.orders);
            let mut open: Vec<_> = orders.filter(|order| order.has_unknown_end()).collect();
            let sent = open.iter().map(|order| SentOrder {
                symbol: order.symbol.as_str(),
                client_order_id: order.client_order_id.as_deref(),
                ibkr_id: order.ibkr_id,
                shares: order.shares,
                sent_at: order.sent_at,
            });
            if let Some(settled) = Settlement::read(&event.data).find(sent) {
                open[settled].failed = true;
                open[settled].failure_reason = Some("settled by a person".into());
            }
            continue;
        }

        // A build without write-ahead logging writes its own event before it
        // sends an order. It has the fields of `order_intent`.
        let checkpoint = if event.event == crate::audit::ORDER_SENDING_EVENT {
            Some(Checkpoint::OrderIntent)
        } else {
            Checkpoint::from_event_name(&event.event)
        };
        match checkpoint {
            Some(Checkpoint::RunStarted) => {
                // A run reads the real positions when it starts. Of an earlier
                // run, only orders without a known end still matter.
                let started = RecoveredState {
                    sequence_number: event.sequence_number.unwrap_or(0),
                    timestamp: event.ts,
                    ..RecoveredState::new()
                };
                earlier.carry_over(std::mem::replace(&mut state, started));
                open_cancels.clear();
            }
            #[cfg(feature = "write_ahead_logging")]
            Some(Checkpoint::PositionsIntent) => {
                state.checkpoint = Checkpoint::PositionsIntent;
                state.sequence_number = event.sequence_number.unwrap_or(0);
                state.timestamp = event.ts;
                state.positions_intent_logged = true;
                state.last_positions_intent_sequence = event.sequence_number;
            }
            Some(Checkpoint::PositionsFetched) => {
                state.checkpoint = Checkpoint::PositionsFetched;
                state.sequence_number = event.sequence_number.unwrap_or(0);
                state.timestamp = event.ts;

                if let Some(positions) = event.data["positions"].as_array() {
                    state.positions = positions
                        .iter()
                        .map(logged_position)
                        .collect::<Result<_>>()?;
                    state.positions_known = true;
                }

                if let Some(equity) = event.data.get("equity")
                    && let Some(equity_val) = equity.as_f64()
                {
                    // Skip equity update if value is out of i64 range; positions remain valid.
                    if let Ok(cents) = f64_cents_checked(equity_val, "equity") {
                        state.equity_cents = cents;
                    }
                }
            }
            #[cfg(feature = "write_ahead_logging")]
            Some(Checkpoint::PositionsResult) => {
                state.checkpoint = Checkpoint::PositionsResult;
                state.sequence_number = event.sequence_number.unwrap_or(0);
                state.timestamp = event.ts;
                state.positions_result_logged = true;
                state.last_positions_result_sequence = event.sequence_number;

                // Extract positions from PositionsResult (same format as PositionsFetched)
                if let Some(positions) = event.data["positions"].as_array() {
                    state.positions = positions
                        .iter()
                        .map(logged_position)
                        .collect::<Result<_>>()?;
                    state.positions_known = true;
                }

                if let Some(equity) = event.data.get("equity")
                    && let Some(equity_val) = equity.as_f64()
                {
                    // Skip equity update if value is out of i64 range; positions remain valid.
                    if let Ok(cents) = f64_cents_checked(equity_val, "equity") {
                        state.equity_cents = cents;
                    }
                }
            }
            Some(Checkpoint::DiffComputed) => {
                state.checkpoint = Checkpoint::DiffComputed;
                state.sequence_number = event.sequence_number.unwrap_or(0);
                state.timestamp = event.ts;

                if let Some(orders_array) = event.data.get("orders")
                    && let Some(orders) = orders_array.as_array()
                {
                    // A second plan does not settle the orders of the first one.
                    state.unclear_orders |= state.orders.iter().any(|o| o.has_unknown_end());
                    state.orders = orders
                        .iter()
                        .map(|o| {
                            let symbol = o.get("symbol").and_then(|s| s.as_str()).unwrap_or("");
                            let action = o.get("action").and_then(|a| a.as_str()).unwrap_or("");
                            let shares = o.get("shares").and_then(|s| s.as_i64()).unwrap_or(0);
                            let limit = o.get("limit").and_then(|l| l.as_f64()).unwrap_or(0.0);
                            Ok(RecoveredOrder {
                                symbol: Symbol::try_new(symbol)
                                    .unwrap_or(Symbol::try_new("UNKNOWN").unwrap()),
                                action: action.to_string(),
                                shares,
                                limit_price_cents: audit_dollars_to_cents(limit)?,
                                ibkr_id: 0,
                                client_order_id: None,
                                submitted: false,
                                filled: false,
                                failed: false,
                                failure_reason: None,
                                sent_at: None,
                            })
                        })
                        .collect::<Result<_>>()?;
                }
            }
            Some(Checkpoint::RiskCheckPassed) => {
                state.checkpoint = Checkpoint::RiskCheckPassed;
                state.sequence_number = event.sequence_number.unwrap_or(0);
                state.timestamp = event.ts;
            }
            Some(Checkpoint::OrderIntent) => {
                state.checkpoint = Checkpoint::OrderIntent;
                state.sequence_number = event.sequence_number.unwrap_or(0);
                state.timestamp = event.ts;

                // Without a client order id, nothing can tell later if it was sent.
                let announced = announced_order(&event.data, event.ts)
                    .filter(|announced| announced.client_order_id.is_some());
                let Some(announced) = announced else {
                    state.unclear_orders = true;
                    continue;
                };
                // The order from DiffComputed. A change from long to short
                // has two orders in one symbol, with different actions.
                let planned = |o: &RecoveredOrder| {
                    o.symbol == announced.symbol
                        && (o.client_order_id.is_none()
                            || o.client_order_id == announced.client_order_id)
                };
                let orders = &state.orders;
                let index = orders
                    .iter()
                    .position(|o| planned(o) && o.action == announced.action)
                    .or_else(|| orders.iter().position(planned));
                match index {
                    Some(index) => {
                        let order = &mut state.orders[index];
                        order.client_order_id = announced.client_order_id;
                        order.sent_at = announced.sent_at;
                    }
                    None => state.orders.push(announced),
                }
            }
            Some(Checkpoint::OrderFailed) => {
                state.checkpoint = Checkpoint::OrderFailed;
                state.sequence_number = event.sequence_number.unwrap_or(0);
                state.timestamp = event.ts;

                let failure_reason = text("reason")
                    .or_else(|| text("error_message"))
                    .map(str::to_string);
                if let Some(order) = answered_order(
                    &mut earlier.orders,
                    &mut state.orders,
                    text("client_order_id"),
                    text("symbol"),
                ) {
                    order.failed = true;
                    order.failure_reason = failure_reason;
                }
            }
            Some(Checkpoint::OrderSubmitted) => {
                state.checkpoint = Checkpoint::OrderSubmitted;
                state.sequence_number = event.sequence_number.unwrap_or(0);
                state.timestamp = event.ts;

                let ibkr_id = event.data["ibkr_id"]
                    .as_i64()
                    .and_then(|id| i32::try_from(id).ok());
                let order = answered_order(
                    &mut earlier.orders,
                    &mut state.orders,
                    text("client_order_id"),
                    text("symbol"),
                )
                // Without an id, the second number in a symbol is a second order.
                .filter(|order| {
                    text("client_order_id").is_some()
                        || !order.submitted
                        || Some(order.ibkr_id) == ibkr_id
                });
                match (ibkr_id, order) {
                    (Some(ibkr_id), Some(order)) => {
                        order.ibkr_id = ibkr_id;
                        order.submitted = true;
                    }
                    // The log did not announce it, or the event cannot be read.
                    (ibkr_id, _) => match announced_order(&event.data, event.ts).zip(ibkr_id) {
                        Some((order, ibkr_id)) => state.orders.push(RecoveredOrder {
                            ibkr_id,
                            submitted: true,
                            ..order
                        }),
                        None => state.unclear_orders = true,
                    },
                }
            }
            Some(Checkpoint::OrderFilled) => {
                state.checkpoint = Checkpoint::OrderFilled;
                state.sequence_number = event.sequence_number.unwrap_or(0);
                state.timestamp = event.ts;

                if let Some(ibkr_id) = event.data.get("ibkr_id").and_then(|id| id.as_i64()) {
                    // IBKR gives id 0 to an order that it finds only in the
                    // executions, and ids can start again. The client order id
                    // names the order; without it, the newest one is meant.
                    let id = text("client_order_id");
                    let filled = |order: &RecoveredOrder| match id {
                        Some(_) => order.client_order_id.as_deref() == id,
                        None => order.submitted && i64::from(order.ibkr_id) == ibkr_id,
                    };
                    if let Some(order) = earlier
                        .orders
                        .iter_mut()
                        .chain(&mut state.orders)
                        .rev()
                        .find(|order| filled(order))
                    {
                        order.filled = true;
                    }
                }
            }
            #[cfg(feature = "write_ahead_logging")]
            Some(Checkpoint::QuotesIntent) => {
                state.checkpoint = Checkpoint::QuotesIntent;
                state.sequence_number = event.sequence_number.unwrap_or(0);
                state.timestamp = event.ts;
                state.quotes_intent_logged = true;
                state.last_quotes_intent_sequence = event.sequence_number;
            }
            #[cfg(feature = "write_ahead_logging")]
            Some(Checkpoint::QuotesResult) => {
                state.checkpoint = Checkpoint::QuotesResult;
                state.sequence_number = event.sequence_number.unwrap_or(0);
                state.timestamp = event.ts;
                state.quotes_result_logged = true;
                state.last_quotes_result_sequence = event.sequence_number;
                // Quotes data is not stored in RecoveredState as it's transient
                // but we mark that the fetch completed successfully
            }
            #[cfg(feature = "write_ahead_logging")]
            Some(Checkpoint::AccountSummaryIntent) => {
                state.checkpoint = Checkpoint::AccountSummaryIntent;
                state.sequence_number = event.sequence_number.unwrap_or(0);
                state.timestamp = event.ts;
                state.account_summary_intent_logged = true;
                state.last_account_summary_intent_sequence = event.sequence_number;
            }
            #[cfg(feature = "write_ahead_logging")]
            Some(Checkpoint::AccountSummaryResult) => {
                state.checkpoint = Checkpoint::AccountSummaryResult;
                state.sequence_number = event.sequence_number.unwrap_or(0);
                state.timestamp = event.ts;
                state.account_summary_result_logged = true;
                state.last_account_summary_result_sequence = event.sequence_number;

                // Extract equity from AccountSummaryResult
                if let Some(equity) = event.data.get("equity")
                    && let Some(equity_val) = equity.as_f64()
                    && let Ok(cents) = f64_cents_checked(equity_val, "equity")
                {
                    state.equity_cents = cents;
                }
                // Cash is not stored in RecoveredState but could be added if needed
            }
            #[cfg(feature = "write_ahead_logging")]
            Some(Checkpoint::CancelIntent) => {
                state.checkpoint = Checkpoint::CancelIntent;
                state.sequence_number = event.sequence_number.unwrap_or(0);
                state.timestamp = event.ts;
                state.cancel_intent_logged = true;
                state.last_cancel_intent_sequence = event.sequence_number;
                open_cancels.insert(event.data["order_id"].as_u64().unwrap_or(0));
                state.cancel_failed = true;
            }
            #[cfg(feature = "write_ahead_logging")]
            Some(Checkpoint::CancelResult) => {
                state.checkpoint = Checkpoint::CancelResult;
                state.sequence_number = event.sequence_number.unwrap_or(0);
                state.timestamp = event.ts;
                state.cancel_result_logged = true;
                state.last_cancel_result_sequence = event.sequence_number;
                // Only a success for the same order settles its cancellation.
                let order_id = event.data["order_id"].as_u64().unwrap_or(0);
                if event.data["success"] == true {
                    open_cancels.remove(&order_id);
                } else {
                    open_cancels.insert(order_id);
                }
                state.cancel_failed = !open_cancels.is_empty();
                // Cancel result could update order status in RecoveredState
                // but is not currently implemented as cancel is not used in the main flow
            }
            Some(Checkpoint::RunCompleted) => {
                state.checkpoint = Checkpoint::RunCompleted;
                state.sequence_number = event.sequence_number.unwrap_or(0);
                state.timestamp = event.ts;
                state.run_completed = true;
            }
            None => {}
        }
    }

    earlier.merge_into(&mut state);
    if state.unclear_orders {
        // The list of orders without an end also has those that `orders` cannot
        // show. When a person has settled them all, nothing is unclear any more.
        let listed = crate::kill::verify_no_dangling_orders(audit_log_path);
        state.unclear_orders = listed.map_or(true, |orders| {
            orders.iter().any(|order| {
                crate::audit::same_account(order.account.as_deref(), account.as_deref())
            })
        });
    }
    state.account = account;
    let recovery_action = state.determine_recovery_action();
    Ok((state, recovery_action))
}

/// A position that cannot be read must not look like "no position".
fn logged_position(value: &serde_json::Value) -> Result<CurrentPosition> {
    let position = || {
        Some(CurrentPosition {
            symbol: Symbol::try_new(value["symbol"].as_str()?)?,
            quantity: value["qty"].as_i64()?,
            avg_cost_cents: f64_cents_checked(value["avg_cost"].as_f64()?, "avg_cost").ok()?,
        })
    };
    position().ok_or_else(|| {
        Error::AuditValidation(format!(
            "a position in the audit log cannot be read: {value}"
        ))
    })
}

/// An order from its announcement (`order_intent`, `order_sending`) or from an
/// `order_submitted` event without one. `None` when a field cannot be read. Only
/// the client order id can be missing: an older `order_submitted` has none.
fn announced_order(value: &serde_json::Value, at: OffsetDateTime) -> Option<RecoveredOrder> {
    Some(RecoveredOrder {
        symbol: Symbol::try_new(value["symbol"].as_str()?)?,
        action: value["action"].as_str()?.to_string(),
        shares: value["shares"].as_i64()?,
        limit_price_cents: f64_cents_checked(value["limit"].as_f64()?, "limit").ok()?,
        ibkr_id: 0,
        client_order_id: value["client_order_id"].as_str().map(str::to_string),
        submitted: false,
        filled: false,
        failed: false,
        failure_reason: None,
        sent_at: Some(at),
    })
}

/// The order that an `order_submitted` or `order_failed` event belongs to.
///
/// Recovery names the order by its client order id. A run does not: it sends one
/// order at a time, so the event belongs to the order that it announced last.
fn answered_order<'a>(
    earlier: &'a mut [RecoveredOrder],
    current: &'a mut [RecoveredOrder],
    client_order_id: Option<&str>,
    symbol: Option<&str>,
) -> Option<&'a mut RecoveredOrder> {
    if let Some(id) = client_order_id
        && earlier
            .iter()
            .chain(&*current)
            .any(|order| order.client_order_id.as_deref() == Some(id))
    {
        // Two runs for one target use the same id. The last order is meant.
        return earlier
            .iter_mut()
            .chain(current)
            .rev()
            .find(|order| order.client_order_id.as_deref() == Some(id));
    }
    let in_symbol =
        |order: &RecoveredOrder| symbol.is_none_or(|symbol| order.symbol.as_str() == symbol);
    let index = current
        .iter()
        .position(|order| in_symbol(order) && order.is_incomplete())
        // A log without announcements.
        .or_else(|| {
            let mut orders = current.iter();
            symbol.and_then(|_| orders.position(|o| in_symbol(o) && !o.submitted && !o.failed))
        })
        .or_else(|| symbol.and_then(|_| current.iter().position(in_symbol)))?;
    current.get_mut(index)
}

/// Compare the broker with `state` and print what differs. `None`: nothing.
fn report_broker_state(
    broker: &dyn Broker,
    state: &RecoveredState,
) -> Result<Option<DiscrepancyReport>> {
    match compare_broker_state(broker, state) {
        Ok(report) => {
            if report.has_critical_issues {
                println!("Discrepancies found between broker and reconstructed state:");
                for discrepancy in &report.discrepancies {
                    match discrepancy {
                        Discrepancy::OrphanOrder {
                            broker_order_id,
                            symbol,
                            status,
                        } => {
                            println!(
                                "  - Orphan order: ID {} (symbol: {}, status: {})",
                                broker_order_id, symbol, status
                            );
                        }
                        Discrepancy::MissingOrder {
                            symbol,
                            expected_status,
                        } => {
                            println!(
                                "  - Missing order: {} (expected: {})",
                                symbol, expected_status
                            );
                        }
                        Discrepancy::OrderStatusMismatch {
                            symbol,
                            broker_status,
                            expected_status,
                        } => {
                            println!(
                                "  - Order status mismatch for {}: broker={}, expected={}",
                                symbol, broker_status, expected_status
                            );
                        }
                        Discrepancy::PositionMismatch {
                            symbol,
                            broker_qty,
                            expected_qty,
                        } => {
                            println!(
                                "  - Position mismatch for {}: broker={}, expected={}",
                                symbol, broker_qty, expected_qty
                            );
                        }
                        Discrepancy::IncompleteIntent {
                            symbol,
                            client_order_id,
                        } => {
                            println!(
                                "  - Incomplete order intent: {} (client_order_id: {:?})",
                                symbol, client_order_id
                            );
                        }
                        #[cfg(feature = "write_ahead_logging")]
                        Discrepancy::IncompletePositionsIntent {
                            target_spec_reference,
                        } => {
                            println!(
                                "  - Incomplete positions intent (target_spec_reference: {:?})",
                                target_spec_reference
                            );
                        }
                        #[cfg(feature = "write_ahead_logging")]
                        Discrepancy::IncompleteQuotesIntent {
                            target_spec_reference,
                        } => {
                            println!(
                                "  - Incomplete quotes intent (target_spec_reference: {:?})",
                                target_spec_reference
                            );
                        }
                        #[cfg(feature = "write_ahead_logging")]
                        Discrepancy::IncompleteAccountSummaryIntent {
                            target_spec_reference,
                        } => {
                            println!(
                                "  - Incomplete account summary intent (target_spec_reference: {:?})",
                                target_spec_reference
                            );
                        }
                        #[cfg(feature = "write_ahead_logging")]
                        Discrepancy::IncompleteCancelIntent {
                            order_id,
                            cancellation_reason,
                        } => {
                            println!(
                                "  - Incomplete cancel intent (order_id: {:?}, cancellation_reason: {:?})",
                                order_id, cancellation_reason
                            );
                        }
                    }
                }
                println!("\nWARNING: Broker state does not match reconstructed state.");
                Ok(Some(report))
            } else {
                println!("Broker state matches reconstructed state.");
                Ok(None)
            }
        }
        Err(e) => {
            println!("Failed to compare broker state: {}", e);
            println!("The audit log alone cannot tell which orders are live.");
            Err(e)
        }
    }
}

/// Run recovery from crash using audit log.
///
/// This function:
/// 1. Reads the audit log to reconstruct state
/// 2. Determines the appropriate recovery action
/// 3. Compares broker state if broker is provided
/// 4. Prints a recovery report
pub fn run_recover(
    config: &Config,
    _target_spec: &TargetSpec,
    dry_run: bool,
    broker: Option<&dyn Broker>,
) -> Result<()> {
    recover_with(config, dry_run, broker, &mut std::thread::sleep).map(|_| ())
}

/// `Ok` is the advice to restart or to resume. `sleep` receives each delay.
pub(crate) fn recover_with(
    config: &Config,
    dry_run: bool,
    broker: Option<&dyn Broker>,
    sleep: &mut dyn FnMut(Duration),
) -> Result<RecoveryAction> {
    let audit_log_path = crate::execution::resolve_audit_path(config, std::path::Path::new("."))?;

    println!(
        "Recovering from crash using audit log: {}",
        audit_log_path.display()
    );

    let account = Some(config.account.id.as_str());
    let (recovered_state, mut recovery_action) = reconstruct_state_for(&audit_log_path, account)?;

    println!("\n=== Recovered State ===");
    println!("Checkpoint: {:?}", recovered_state.checkpoint);
    println!("Sequence Number: {}", recovered_state.sequence_number);
    println!("Timestamp: {}", recovered_state.timestamp);
    println!("Positions: {}", recovered_state.positions.len());
    for pos in &recovered_state.positions {
        println!(
            "  - {}: {} shares @ ${:.2}",
            pos.symbol.as_str(),
            pos.quantity,
            pos.avg_cost_cents as f64 / 100.0
        );
    }
    println!("Orders: {}", recovered_state.orders.len());
    for order in &recovered_state.orders {
        println!(
            "  - {}: {} {} @ ${:.2} (submitted: {}, filled: {}, failed: {})",
            order.symbol.as_str(),
            order.action,
            order.shares,
            order.limit_price_cents as f64 / 100.0,
            order.submitted,
            order.filled,
            order.failed
        );
        if let Some(ref client_order_id) = order.client_order_id {
            println!("    client_order_id: {}", client_order_id);
        }
        if let Some(ref reason) = order.failure_reason {
            println!("    failure_reason: {}", reason);
        }
    }
    println!("Equity: ${}", recovered_state.equity_cents as f64 / 100.0);
    println!("Run Completed: {}", recovered_state.run_completed);

    // Compare broker state if broker is available
    #[cfg_attr(not(feature = "write_ahead_logging"), allow(unused_mut))]
    let mut discrepancy_report = if let Some(broker) = broker {
        println!("\n=== Broker State Comparison ===");
        let is_unclear = recovered_state.unclear_orders
            || recovered_state.orders.iter().any(|o| o.has_unknown_end());
        if is_unclear {
            println!("Waiting for an order that can still be on its way.");
            sleep(LATE_ORDER_WAIT);
        }
        report_broker_state(broker, &recovered_state)?
    } else {
        println!("\n=== Broker State Verification ===");
        println!("No broker connection available - skipping state comparison.");
        println!("To verify broker state, manually check IBKR TWS for open orders and positions.");
        None
    };

    // Attempt broker reconciliation for incomplete intents if feature is enabled.
    // A dry run prints the plan and does not append audit events.
    #[cfg(feature = "write_ahead_logging")]
    if !dry_run && let Some(broker) = broker {
        // Check if there are incomplete intents to reconcile
        if recovered_state
            .orders
            .iter()
            .any(|order| order.client_order_id.is_some() && order.has_unknown_end())
        {
            println!("\n=== Broker Reconciliation ===");
            println!("Incomplete order intents detected - attempting broker reconciliation...");
            if let Err(error) =
                reconcile_with(broker, &recovered_state, &audit_log_path, &mut *sleep)
            {
                println!("Broker reconciliation failed: {error}");
                println!("Manual review required to resolve incomplete intents.");
                return Err(error);
            }
            println!("Broker reconciliation completed successfully.");
            println!("Audit log has been updated with reconciliation results.");
            // The appended events change the state, and with it the action.
            let (updated_state, updated_action) = reconstruct_state_for(&audit_log_path, account)?;
            recovery_action = updated_action;
            println!("\n=== Updated Recovered State ===");
            println!("Checkpoint: {:?}", updated_state.checkpoint);
            println!("Orders: {}", updated_state.orders.len());
            for order in &updated_state.orders {
                println!(
                    "  - {}: {} {} @ ${:.2} (submitted: {}, filled: {}, failed: {})",
                    order.symbol.as_str(),
                    order.action,
                    order.shares,
                    order.limit_price_cents as f64 / 100.0,
                    order.submitted,
                    order.filled,
                    order.failed
                );
            }
            // An order that is settled now was unknown to the first comparison.
            println!("\n=== Updated Broker State Comparison ===");
            discrepancy_report = report_broker_state(broker, &updated_state)?;
        }
    }

    // An order without a known end cannot be settled without the broker. An
    // order that is live at the broker blocks the next run in any case.
    let live_order_at_broker = discrepancy_report.as_ref().is_some_and(|report| {
        report
            .discrepancies
            .iter()
            .any(|discrepancy| matches!(discrepancy, Discrepancy::OrphanOrder { .. }))
    });
    if (recovery_action == RecoveryAction::Resume && broker.is_none()) || live_order_at_broker {
        recovery_action = RecoveryAction::ManualReview;
    }

    println!("\n=== Recovery Action ===");
    println!("{:?}", recovery_action);

    println!("\n=== Recovery Guidance ===");
    match recovery_action {
        RecoveryAction::Restart => {
            if broker.is_some() {
                println!("Safe to restart the entire rebalance from the beginning.");
                println!("The broker shows no open order in the account.");
            } else {
                println!("The audit log shows no order without a known end.");
                println!("The broker was not asked. Look for open orders before you restart.");
            }
            if !dry_run && broker.is_some() {
                println!("Run: rebalancer run <target.json>");
            }
        }
        RecoveryAction::Resume => {
            println!("Resume from the last checkpoint.");
            println!("Some orders may have been submitted but not filled.");
            println!("Manual review of broker state recommended before proceeding.");
        }
        RecoveryAction::ManualReview => {
            println!("Manual review required.");
            println!("The crash occurred at an ambiguous point.");
            println!("Please review broker state and decide on the appropriate action.");
            println!("IMPORTANT: Verify IBKR TWS for open orders and positions before proceeding.");
            println!("When every order without a known end is over, run: rebalancer settle");
            if discrepancy_report.is_some() {
                println!(
                    "\nNOTE: Discrepancies detected between broker and reconstructed state. Review the comparison above carefully."
                );
            }
            return Err(Error::Recovery("Manual review required".to_string()));
        }
        RecoveryAction::Rollback => {
            println!("Rollback recommended.");
            println!("Orders were submitted but may be in an unknown state.");
            println!("Please review broker open orders and cancel if necessary.");
            println!("IMPORTANT: Verify IBKR TWS for open orders and positions before proceeding.");
            if discrepancy_report.is_some() {
                println!(
                    "\nNOTE: Orphan orders detected. These should be manually canceled in IBKR TWS before proceeding."
                );
            }
            return Err(Error::Recovery(
                "Rollback required - manual intervention needed".to_string(),
            ));
        }
    }

    if dry_run {
        println!("\n=== Dry Run - No Action Taken ===");
    }

    Ok(recovery_action)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audit::AuditLog;
    use tempfile::tempdir;

    #[test]
    fn reconstruct_state_empty_log() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("empty_audit.jsonl");
        std::fs::write(&path, "").unwrap();

        let (state, action) = reconstruct_state(&path).unwrap();
        assert_eq!(state.checkpoint, Checkpoint::RunStarted);
        assert_eq!(state.sequence_number, 0);
        assert_eq!(action, RecoveryAction::Restart);
    }

    #[test]
    fn reconstruct_diff_limit_converts_dollars_to_cents() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("limit_audit.jsonl");
        let workdir = dir.path();
        {
            let mut log = AuditLog::open_in(&path, workdir).unwrap();
            log.log_checkpoint(
                Checkpoint::DiffComputed,
                1,
                serde_json::json!({
                    "orders": [{
                        "symbol": "AAPL",
                        "action": "Buy",
                        "shares": 50,
                        "limit": 160.25,
                        "description": "open"
                    }]
                }),
            )
            .unwrap();
        }
        let (state, _) = reconstruct_state(&path).unwrap();
        assert_eq!(state.orders.len(), 1);
        assert_eq!(state.orders[0].limit_price_cents, 16_025);
    }

    #[cfg(feature = "write_ahead_logging")]
    #[test]
    fn reconcile_order_intent_matches_quantity() {
        use nanobook_broker::Broker;
        use nanobook_broker::mock::MockBroker;
        use nanobook_broker::types::{BrokerOrderStatus, OrderId, OrderState};

        let mut broker = MockBroker::builder().build();
        broker.connect().unwrap();
        broker.set_open_order_statuses(vec![BrokerOrderStatus {
            id: OrderId(1),
            symbol: Some(Symbol::new("AAPL")),
            status: OrderState::Submitted,
            filled_quantity: 0,
            remaining_quantity: 50,
            avg_fill_price_cents: 16_000,
            client_order_id: None,
        }]);

        let matched = reconcile_order_intent(&broker, &Symbol::new("AAPL"), 50).unwrap();
        let other = reconcile_order_intent(&broker, &Symbol::new("MSFT"), 25).unwrap();
        assert_eq!(matched, Some(1));
        assert_eq!(other, None);
    }

    #[cfg(feature = "write_ahead_logging")]
    #[test]
    fn reconcile_order_intent_matches_partial_original_quantity() {
        use nanobook_broker::Broker;
        use nanobook_broker::mock::MockBroker;
        use nanobook_broker::types::{BrokerOrderStatus, OrderId, OrderState};

        let mut broker = MockBroker::builder().build();
        broker.connect().unwrap();
        // 50-share order, 25 filled, 25 still open.
        broker.set_open_order_statuses(vec![BrokerOrderStatus {
            id: OrderId(4),
            symbol: Some(Symbol::new("AAPL")),
            status: OrderState::PartiallyFilled,
            filled_quantity: 25,
            remaining_quantity: 25,
            avg_fill_price_cents: 16_000,
            client_order_id: None,
        }]);

        let matched = reconcile_order_intent(&broker, &Symbol::new("AAPL"), 50).unwrap();
        assert_eq!(matched, Some(4));
        let remainder_only = reconcile_order_intent(&broker, &Symbol::new("AAPL"), 25).unwrap();
        assert_eq!(remainder_only, None);

        // 20 shares filled and 30 left is a 50-share order, not a 30-share order.
        broker.set_open_order_statuses(vec![BrokerOrderStatus {
            id: OrderId(8),
            symbol: Some(Symbol::new("AAPL")),
            status: OrderState::PartiallyFilled,
            filled_quantity: 20,
            remaining_quantity: 30,
            avg_fill_price_cents: 16_000,
            client_order_id: None,
        }]);
        assert_eq!(
            reconcile_order_intent(&broker, &Symbol::new("AAPL"), 30).unwrap(),
            None
        );
        assert_eq!(
            reconcile_order_intent(&broker, &Symbol::new("AAPL"), 50).unwrap(),
            Some(8)
        );
    }

    #[cfg(feature = "write_ahead_logging")]
    #[test]
    fn reconcile_order_intent_ignores_an_order_of_another_symbol() {
        use nanobook_broker::Broker;
        use nanobook_broker::mock::MockBroker;
        use nanobook_broker::types::{BrokerOrderStatus, OrderId, OrderState};

        let row = |id: u64, symbol: Option<&str>| BrokerOrderStatus {
            id: OrderId(id),
            symbol: symbol.map(Symbol::new),
            status: OrderState::Submitted,
            filled_quantity: 0,
            remaining_quantity: 50,
            avg_fill_price_cents: 0,
            client_order_id: None,
        };
        let mut broker = MockBroker::builder().build();
        broker.connect().unwrap();

        // An open MSFT order of 50 shares is not the AAPL intent of 50 shares.
        // The old match by quantity alone returned Some(1).
        broker.set_open_order_statuses(vec![row(1, Some("MSFT"))]);
        assert_eq!(
            reconcile_order_intent(&broker, &Symbol::new("AAPL"), 50).unwrap(),
            None
        );

        // An order whose symbol the broker could not give never matches.
        broker.set_open_order_statuses(vec![row(2, None)]);
        assert_eq!(
            reconcile_order_intent(&broker, &Symbol::new("AAPL"), 50).unwrap(),
            None
        );

        // The AAPL order is picked out from among orders of the same size.
        broker.set_open_order_statuses(vec![row(1, Some("MSFT")), row(3, Some("AAPL"))]);
        assert_eq!(
            reconcile_order_intent(&broker, &Symbol::new("AAPL"), 50).unwrap(),
            Some(3)
        );
    }

    #[cfg(feature = "write_ahead_logging")]
    #[test]
    fn reconcile_order_intent_rejects_two_orders_of_the_same_quantity() {
        use nanobook_broker::Broker;
        use nanobook_broker::mock::MockBroker;
        use nanobook_broker::types::{BrokerOrderStatus, OrderId, OrderState};

        let mut broker = MockBroker::builder().build();
        broker.connect().unwrap();
        broker.set_open_order_statuses(vec![
            BrokerOrderStatus {
                id: OrderId(4),
                symbol: Some(Symbol::new("AAPL")),
                status: OrderState::Submitted,
                filled_quantity: 0,
                remaining_quantity: 50,
                avg_fill_price_cents: 0,
                client_order_id: None,
            },
            BrokerOrderStatus {
                id: OrderId(5),
                symbol: Some(Symbol::new("AAPL")),
                status: OrderState::Submitted,
                filled_quantity: 0,
                remaining_quantity: 50,
                avg_fill_price_cents: 0,
                client_order_id: None,
            },
        ]);

        let err = reconcile_order_intent(&broker, &Symbol::new("AAPL"), 50).unwrap_err();
        match err {
            Error::Recovery(message) => {
                assert!(
                    message.contains("More than one open order matches quantity 50"),
                    "{message}"
                );
            }
            other => panic!("expected Recovery, got {other:?}"),
        }
    }

    #[test]
    fn reconstruct_state_with_checkpoints() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("test_reconstruction.jsonl");

        {
            let mut log = AuditLog::open_in(&path, dir.path()).unwrap();
            log.log_checkpoint(
                Checkpoint::RunStarted,
                1,
                serde_json::json!({"target": "test"}),
            )
            .unwrap();
            log.log_checkpoint(
                Checkpoint::PositionsFetched,
                2,
                serde_json::json!({
                    "positions": [{"symbol": "AAPL", "qty": 100, "avg_cost": 150.0}],
                    "equity": 100000.0,
                }),
            )
            .unwrap();
            log.log_checkpoint(
                Checkpoint::DiffComputed,
                3,
                serde_json::json!({
                    "orders": [{
                        "symbol": "AAPL",
                        "action": "Buy",
                        "shares": 50,
                        "limit": 160.0,
                        "description": "test"
                    }]
                }),
            )
            .unwrap();
            log.log_checkpoint(
                Checkpoint::RiskCheckPassed,
                4,
                serde_json::json!({"checks": []}),
            )
            .unwrap();
        }

        let (state, action) = reconstruct_state(&path).unwrap();
        assert_eq!(state.checkpoint, Checkpoint::RiskCheckPassed);
        assert_eq!(state.sequence_number, 4);
        assert_eq!(state.positions.len(), 1);
        assert_eq!(state.positions[0].avg_cost_cents, 15_000);
        assert_eq!(state.orders.len(), 1);
        assert_eq!(state.equity_cents, 10000000);
        assert_eq!(
            state.positions[0].avg_cost_cents, 15_000,
            "avg_cost_cents must survive roundtrip"
        );
        assert_eq!(action, RecoveryAction::Restart);
    }

    #[test]
    fn reconstruct_state_after_order_submission() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("test_order_submission.jsonl");

        {
            let mut log = AuditLog::open_in(&path, dir.path()).unwrap();
            log.log_checkpoint(
                Checkpoint::RunStarted,
                1,
                serde_json::json!({"target": "test"}),
            )
            .unwrap();
            log.log_checkpoint(
                Checkpoint::DiffComputed,
                2,
                serde_json::json!({
                    "orders": [{
                        "symbol": "AAPL",
                        "action": "Buy",
                        "shares": 50,
                        "limit": 160.0,
                        "description": "test"
                    }]
                }),
            )
            .unwrap();
            log.log_checkpoint(
                Checkpoint::OrderSubmitted,
                3,
                serde_json::json!({
                    "symbol": "AAPL",
                    "action": "Buy",
                    "shares": 50,
                    "limit": 160.0,
                    "ibkr_id": 12345,
                }),
            )
            .unwrap();
        }

        let (state, action) = reconstruct_state(&path).unwrap();
        assert_eq!(state.checkpoint, Checkpoint::OrderSubmitted);
        assert_eq!(state.sequence_number, 3);
        assert_eq!(state.orders.len(), 1);
        assert!(state.orders[0].submitted);
        assert!(!state.orders[0].filled);
        assert_eq!(state.orders[0].ibkr_id, 12345);
        assert_eq!(action, RecoveryAction::ManualReview);
    }

    #[test]
    fn reconstruct_state_after_order_fill() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("test_order_fill.jsonl");

        {
            let mut log = AuditLog::open_in(&path, dir.path()).unwrap();
            log.log_checkpoint(
                Checkpoint::RunStarted,
                1,
                serde_json::json!({"target": "test"}),
            )
            .unwrap();
            log.log_checkpoint(
                Checkpoint::DiffComputed,
                2,
                serde_json::json!({
                    "orders": [{
                        "symbol": "AAPL",
                        "action": "Buy",
                        "shares": 50,
                        "limit": 160.0,
                        "description": "test"
                    }]
                }),
            )
            .unwrap();
            log.log_checkpoint(
                Checkpoint::OrderSubmitted,
                3,
                serde_json::json!({
                    "symbol": "AAPL",
                    "action": "Buy",
                    "shares": 50,
                    "limit": 160.0,
                    "ibkr_id": 12345,
                }),
            )
            .unwrap();
            log.log_checkpoint(
                Checkpoint::OrderFilled,
                4,
                serde_json::json!({
                    "symbol": "AAPL",
                    "ibkr_id": 12345,
                    "filled": 50,
                    "avg_price": 155.0,
                    "commission": 1.0,
                    "status": "Filled"
                }),
            )
            .unwrap();
        }

        let (state, action) = reconstruct_state(&path).unwrap();
        assert_eq!(state.checkpoint, Checkpoint::OrderFilled);
        assert_eq!(state.sequence_number, 4);
        assert_eq!(state.orders.len(), 1);
        assert!(state.orders[0].submitted);
        assert!(state.orders[0].filled);
        assert_eq!(action, RecoveryAction::Restart);
    }

    #[test]
    fn reconstruct_state_after_run_completed() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("test_run_completed.jsonl");

        {
            let mut log = AuditLog::open_in(&path, dir.path()).unwrap();
            log.log_checkpoint(
                Checkpoint::RunStarted,
                1,
                serde_json::json!({"target": "test"}),
            )
            .unwrap();
            log.log_checkpoint(
                Checkpoint::RunCompleted,
                2,
                serde_json::json!({
                    "submitted": 1,
                    "filled": 1,
                    "failed": 0,
                }),
            )
            .unwrap();
        }

        let (state, action) = reconstruct_state(&path).unwrap();
        assert_eq!(state.checkpoint, Checkpoint::RunCompleted);
        assert_eq!(state.sequence_number, 2);
        assert!(state.run_completed);
        assert_eq!(action, RecoveryAction::Restart);
    }

    #[test]
    fn compare_broker_state_no_discrepancies() {
        use nanobook_broker::mock::{FillMode, MockBroker};

        let mut broker = MockBroker::builder()
            .fill_mode(FillMode::ImmediateFull)
            .with_position(Symbol::new("AAPL"), 100, 150_00)
            .build();
        broker.connect().unwrap();

        let state = RecoveredState {
            account: None,
            positions_known: true,
            unclear_orders: false,
            checkpoint: Checkpoint::RunCompleted,
            sequence_number: 1,
            timestamp: OffsetDateTime::now_utc(),
            positions: vec![CurrentPosition {
                symbol: Symbol::new("AAPL"),
                quantity: 100,
                avg_cost_cents: 150_00,
            }],
            orders: vec![],
            equity_cents: 100_000_00,
            run_completed: true,
            #[cfg(feature = "write_ahead_logging")]
            positions_intent_logged: false,
            #[cfg(feature = "write_ahead_logging")]
            positions_result_logged: false,
            #[cfg(feature = "write_ahead_logging")]
            quotes_intent_logged: false,
            #[cfg(feature = "write_ahead_logging")]
            quotes_result_logged: false,
            #[cfg(feature = "write_ahead_logging")]
            account_summary_intent_logged: false,
            #[cfg(feature = "write_ahead_logging")]
            account_summary_result_logged: false,
            #[cfg(feature = "write_ahead_logging")]
            cancel_intent_logged: false,
            #[cfg(feature = "write_ahead_logging")]
            cancel_result_logged: false,
            #[cfg(feature = "write_ahead_logging")]
            last_positions_intent_sequence: None,
            #[cfg(feature = "write_ahead_logging")]
            last_positions_result_sequence: None,
            #[cfg(feature = "write_ahead_logging")]
            last_quotes_intent_sequence: None,
            #[cfg(feature = "write_ahead_logging")]
            last_quotes_result_sequence: None,
            #[cfg(feature = "write_ahead_logging")]
            last_account_summary_intent_sequence: None,
            #[cfg(feature = "write_ahead_logging")]
            last_account_summary_result_sequence: None,
            #[cfg(feature = "write_ahead_logging")]
            last_cancel_intent_sequence: None,
            #[cfg(feature = "write_ahead_logging")]
            last_cancel_result_sequence: None,
            #[cfg(feature = "write_ahead_logging")]
            cancel_failed: false,
        };

        let report = compare_broker_state(&broker, &state).unwrap();
        assert!(!report.has_critical_issues);
        assert!(report.discrepancies.is_empty());
    }

    #[test]
    fn compare_broker_state_orphan_order() {
        use nanobook_broker::mock::{FillMode, MockBroker};
        use nanobook_broker::{BrokerOrder, BrokerOrderType, BrokerSide};

        let mut broker = MockBroker::builder()
            .fill_mode(FillMode::ImmediatePartial(0.5))
            .with_position(Symbol::new("AAPL"), 100, 150_00)
            .build();
        broker.connect().unwrap();

        // Submit an order to create an open order in the broker
        let order = BrokerOrder {
            symbol: Symbol::new("AAPL"),
            side: BrokerSide::Buy,
            quantity: 50,
            order_type: BrokerOrderType::Market,
            client_order_id: None,
        };
        broker.submit_order(&order).unwrap();

        let state = RecoveredState {
            account: None,
            positions_known: true,
            unclear_orders: false,
            checkpoint: Checkpoint::OrderSubmitted,
            sequence_number: 1,
            timestamp: OffsetDateTime::now_utc(),
            positions: vec![CurrentPosition {
                symbol: Symbol::new("AAPL"),
                quantity: 100,
                avg_cost_cents: 150_00,
            }],
            orders: vec![], // No orders in recovered state
            equity_cents: 100_000_00,
            run_completed: false,
            #[cfg(feature = "write_ahead_logging")]
            positions_intent_logged: false,
            #[cfg(feature = "write_ahead_logging")]
            positions_result_logged: false,
            #[cfg(feature = "write_ahead_logging")]
            quotes_intent_logged: false,
            #[cfg(feature = "write_ahead_logging")]
            quotes_result_logged: false,
            #[cfg(feature = "write_ahead_logging")]
            account_summary_intent_logged: false,
            #[cfg(feature = "write_ahead_logging")]
            account_summary_result_logged: false,
            #[cfg(feature = "write_ahead_logging")]
            cancel_intent_logged: false,
            #[cfg(feature = "write_ahead_logging")]
            cancel_result_logged: false,
            #[cfg(feature = "write_ahead_logging")]
            last_positions_intent_sequence: None,
            #[cfg(feature = "write_ahead_logging")]
            last_positions_result_sequence: None,
            #[cfg(feature = "write_ahead_logging")]
            last_quotes_intent_sequence: None,
            #[cfg(feature = "write_ahead_logging")]
            last_quotes_result_sequence: None,
            #[cfg(feature = "write_ahead_logging")]
            last_account_summary_intent_sequence: None,
            #[cfg(feature = "write_ahead_logging")]
            last_account_summary_result_sequence: None,
            #[cfg(feature = "write_ahead_logging")]
            last_cancel_intent_sequence: None,
            #[cfg(feature = "write_ahead_logging")]
            last_cancel_result_sequence: None,
            #[cfg(feature = "write_ahead_logging")]
            cancel_failed: false,
        };

        let report = compare_broker_state(&broker, &state).unwrap();
        assert!(report.has_critical_issues);
        assert!(!report.discrepancies.is_empty());
        // The orphan is reported with the symbol the broker gave it.
        assert!(
            report
                .discrepancies
                .iter()
                .any(|d| matches!(d, Discrepancy::OrphanOrder { symbol, .. } if symbol == "AAPL"))
        );
    }

    #[test]
    fn compare_broker_state_position_mismatch() {
        use nanobook_broker::mock::{FillMode, MockBroker};

        let mut broker = MockBroker::builder()
            .fill_mode(FillMode::ImmediateFull)
            .with_position(Symbol::new("AAPL"), 150, 150_00) // Different quantity
            .build();
        broker.connect().unwrap();

        let state = RecoveredState {
            account: None,
            positions_known: true,
            unclear_orders: false,
            checkpoint: Checkpoint::RunCompleted,
            sequence_number: 1,
            timestamp: OffsetDateTime::now_utc(),
            positions: vec![CurrentPosition {
                symbol: Symbol::new("AAPL"),
                quantity: 100, // Different from broker
                avg_cost_cents: 150_00,
            }],
            orders: vec![],
            equity_cents: 100_000_00,
            run_completed: true,
            #[cfg(feature = "write_ahead_logging")]
            positions_intent_logged: false,
            #[cfg(feature = "write_ahead_logging")]
            positions_result_logged: false,
            #[cfg(feature = "write_ahead_logging")]
            quotes_intent_logged: false,
            #[cfg(feature = "write_ahead_logging")]
            quotes_result_logged: false,
            #[cfg(feature = "write_ahead_logging")]
            account_summary_intent_logged: false,
            #[cfg(feature = "write_ahead_logging")]
            account_summary_result_logged: false,
            #[cfg(feature = "write_ahead_logging")]
            cancel_intent_logged: false,
            #[cfg(feature = "write_ahead_logging")]
            cancel_result_logged: false,
            #[cfg(feature = "write_ahead_logging")]
            last_positions_intent_sequence: None,
            #[cfg(feature = "write_ahead_logging")]
            last_positions_result_sequence: None,
            #[cfg(feature = "write_ahead_logging")]
            last_quotes_intent_sequence: None,
            #[cfg(feature = "write_ahead_logging")]
            last_quotes_result_sequence: None,
            #[cfg(feature = "write_ahead_logging")]
            last_account_summary_intent_sequence: None,
            #[cfg(feature = "write_ahead_logging")]
            last_account_summary_result_sequence: None,
            #[cfg(feature = "write_ahead_logging")]
            last_cancel_intent_sequence: None,
            #[cfg(feature = "write_ahead_logging")]
            last_cancel_result_sequence: None,
            #[cfg(feature = "write_ahead_logging")]
            cancel_failed: false,
        };

        let report = compare_broker_state(&broker, &state).unwrap();
        assert!(report.has_critical_issues);
        assert!(!report.discrepancies.is_empty());
    }

    #[cfg(feature = "write_ahead_logging")]
    #[test]
    fn reconstruct_state_order_intent_only() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("test_order_intent_only.jsonl");

        {
            let mut log = AuditLog::open_in(&path, dir.path()).unwrap();
            log.log_checkpoint(
                Checkpoint::RunStarted,
                1,
                serde_json::json!({"target": "test"}),
            )
            .unwrap();
            log.log_checkpoint(
                Checkpoint::OrderIntent,
                2,
                serde_json::json!({
                    "symbol": "AAPL",
                    "action": "Buy",
                    "shares": 50,
                    "limit": 160.0,
                    "client_order_id": "test_client_order_123",
                }),
            )
            .unwrap();
        }

        let (state, action) = reconstruct_state(&path).unwrap();
        assert_eq!(state.checkpoint, Checkpoint::OrderIntent);
        assert_eq!(state.sequence_number, 2);
        assert_eq!(state.orders.len(), 1);
        assert_eq!(state.orders[0].symbol.as_str(), "AAPL");
        assert_eq!(
            state.orders[0].client_order_id,
            Some("test_client_order_123".to_string())
        );
        assert!(!state.orders[0].submitted);
        assert!(!state.orders[0].filled);
        assert!(!state.orders[0].failed);
        #[cfg(feature = "write_ahead_logging")]
        assert_eq!(action, RecoveryAction::Resume);
        #[cfg(not(feature = "write_ahead_logging"))]
        assert_eq!(action, RecoveryAction::ManualReview);
    }

    #[cfg(feature = "write_ahead_logging")]
    #[test]
    fn reconstruct_state_order_intent_with_submission() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("test_intent_with_submission.jsonl");

        {
            let mut log = AuditLog::open_in(&path, dir.path()).unwrap();
            log.log_checkpoint(
                Checkpoint::RunStarted,
                1,
                serde_json::json!({"target": "test"}),
            )
            .unwrap();
            log.log_checkpoint(
                Checkpoint::OrderIntent,
                2,
                serde_json::json!({
                    "symbol": "AAPL",
                    "action": "Buy",
                    "shares": 50,
                    "limit": 160.0,
                    "client_order_id": "test_client_order_123",
                }),
            )
            .unwrap();
            log.log_checkpoint(
                Checkpoint::OrderSubmitted,
                3,
                serde_json::json!({
                    "symbol": "AAPL",
                    "ibkr_id": 54321,
                }),
            )
            .unwrap();
        }

        let (state, action) = reconstruct_state(&path).unwrap();
        assert_eq!(state.checkpoint, Checkpoint::OrderSubmitted);
        assert_eq!(state.sequence_number, 3);
        assert_eq!(state.orders.len(), 1);
        assert!(state.orders[0].submitted);
        assert_eq!(state.orders[0].ibkr_id, 54321);
        assert!(!state.orders[0].failed);
        assert_eq!(action, RecoveryAction::ManualReview);
    }

    #[cfg(feature = "write_ahead_logging")]
    #[test]
    fn reconstruct_state_order_intent_with_failure() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("test_intent_with_failure.jsonl");

        {
            let mut log = AuditLog::open_in(&path, dir.path()).unwrap();
            log.log_checkpoint(
                Checkpoint::RunStarted,
                1,
                serde_json::json!({"target": "test"}),
            )
            .unwrap();
            log.log_checkpoint(
                Checkpoint::OrderIntent,
                2,
                serde_json::json!({
                    "symbol": "AAPL",
                    "action": "Buy",
                    "shares": 50,
                    "limit": 160.0,
                    "client_order_id": "test_client_order_123",
                }),
            )
            .unwrap();
            log.log_checkpoint(
                Checkpoint::OrderFailed,
                3,
                serde_json::json!({
                    "symbol": "AAPL",
                    "reason": "network_timeout",
                }),
            )
            .unwrap();
        }

        let (state, action) = reconstruct_state(&path).unwrap();
        assert_eq!(state.checkpoint, Checkpoint::OrderFailed);
        assert_eq!(state.sequence_number, 3);
        assert_eq!(state.orders.len(), 1);
        assert!(!state.orders[0].submitted);
        assert!(state.orders[0].failed);
        assert_eq!(
            state.orders[0].failure_reason,
            Some("network_timeout".to_string())
        );
        assert_eq!(action, RecoveryAction::Restart);
    }

    #[cfg(feature = "write_ahead_logging")]
    #[test]
    fn compare_broker_state_incomplete_intent() {
        use nanobook_broker::mock::{FillMode, MockBroker};

        let mut broker = MockBroker::builder()
            .fill_mode(FillMode::ImmediateFull)
            .with_position(Symbol::new("AAPL"), 100, 150_00)
            .build();
        broker.connect().unwrap();

        let state = RecoveredState {
            account: None,
            positions_known: true,
            unclear_orders: false,
            checkpoint: Checkpoint::OrderIntent,
            sequence_number: 2,
            timestamp: OffsetDateTime::now_utc(),
            positions: vec![CurrentPosition {
                symbol: Symbol::new("AAPL"),
                quantity: 100,
                avg_cost_cents: 150_00,
            }],
            orders: vec![RecoveredOrder {
                symbol: Symbol::new("AAPL"),
                action: "Buy".to_string(),
                shares: 50,
                limit_price_cents: 160_00,
                ibkr_id: 0,
                client_order_id: Some("test_client_order_123".to_string()),
                submitted: false,
                filled: false,
                failed: false,
                failure_reason: None,
                sent_at: None,
            }],
            equity_cents: 100_000_00,
            run_completed: false,
            #[cfg(feature = "write_ahead_logging")]
            positions_intent_logged: false,
            #[cfg(feature = "write_ahead_logging")]
            positions_result_logged: false,
            #[cfg(feature = "write_ahead_logging")]
            quotes_intent_logged: false,
            #[cfg(feature = "write_ahead_logging")]
            quotes_result_logged: false,
            #[cfg(feature = "write_ahead_logging")]
            account_summary_intent_logged: false,
            #[cfg(feature = "write_ahead_logging")]
            account_summary_result_logged: false,
            #[cfg(feature = "write_ahead_logging")]
            cancel_intent_logged: false,
            #[cfg(feature = "write_ahead_logging")]
            cancel_result_logged: false,
            #[cfg(feature = "write_ahead_logging")]
            last_positions_intent_sequence: None,
            #[cfg(feature = "write_ahead_logging")]
            last_positions_result_sequence: None,
            #[cfg(feature = "write_ahead_logging")]
            last_quotes_intent_sequence: None,
            #[cfg(feature = "write_ahead_logging")]
            last_quotes_result_sequence: None,
            #[cfg(feature = "write_ahead_logging")]
            last_account_summary_intent_sequence: None,
            #[cfg(feature = "write_ahead_logging")]
            last_account_summary_result_sequence: None,
            #[cfg(feature = "write_ahead_logging")]
            last_cancel_intent_sequence: None,
            #[cfg(feature = "write_ahead_logging")]
            last_cancel_result_sequence: None,
            #[cfg(feature = "write_ahead_logging")]
            cancel_failed: false,
        };

        let report = compare_broker_state(&broker, &state).unwrap();
        assert!(report.has_critical_issues);
        assert!(!report.discrepancies.is_empty());

        // Should have IncompleteIntent discrepancy
        let has_incomplete = report
            .discrepancies
            .iter()
            .any(|d| matches!(d, Discrepancy::IncompleteIntent { .. }));
        assert!(has_incomplete);
    }

    #[cfg(feature = "write_ahead_logging")]
    #[test]
    fn reconcile_order_intent_found() {
        use nanobook_broker::Broker;
        use nanobook_broker::mock::MockBroker;
        use nanobook_broker::types::{BrokerOrderStatus, OrderId, OrderState};

        let mut broker = MockBroker::builder()
            .with_position(Symbol::new("AAPL"), 100, 150_00)
            .build();
        broker.connect().unwrap();
        broker.set_open_order_statuses(vec![BrokerOrderStatus {
            id: OrderId(1),
            symbol: Some(Symbol::new("AAPL")),
            status: OrderState::Submitted,
            filled_quantity: 0,
            remaining_quantity: 50,
            avg_fill_price_cents: 0,
            client_order_id: None,
        }]);

        let result = reconcile_order_intent(&broker, &Symbol::new("AAPL"), 50).unwrap();
        assert!(result.is_some());
    }

    #[cfg(feature = "write_ahead_logging")]
    #[test]
    fn reconcile_order_intent_not_found() {
        use nanobook_broker::mock::{FillMode, MockBroker};

        let mut broker = MockBroker::builder()
            .fill_mode(FillMode::ImmediateFull)
            .with_position(Symbol::new("AAPL"), 100, 150_00)
            .build();
        broker.connect().unwrap();

        // Query when no orders exist
        let result = reconcile_order_intent(&broker, &Symbol::new("AAPL"), 50).unwrap();
        assert!(result.is_none());
    }

    #[cfg(feature = "write_ahead_logging")]
    #[test]
    fn determine_recovery_action_all_resolved() {
        let state = RecoveredState {
            account: None,
            positions_known: true,
            unclear_orders: false,
            checkpoint: Checkpoint::OrderSubmitted,
            sequence_number: 3,
            timestamp: OffsetDateTime::now_utc(),
            positions: vec![],
            orders: vec![RecoveredOrder {
                symbol: Symbol::new("AAPL"),
                action: "Buy".to_string(),
                shares: 50,
                limit_price_cents: 160_00,
                ibkr_id: 54321,
                client_order_id: Some("test_client_order_123".to_string()),
                submitted: true,
                filled: false,
                failed: false,
                failure_reason: None,
                sent_at: None,
            }],
            equity_cents: 100_000_00,
            run_completed: false,
            #[cfg(feature = "write_ahead_logging")]
            positions_intent_logged: false,
            #[cfg(feature = "write_ahead_logging")]
            positions_result_logged: false,
            #[cfg(feature = "write_ahead_logging")]
            quotes_intent_logged: false,
            #[cfg(feature = "write_ahead_logging")]
            quotes_result_logged: false,
            #[cfg(feature = "write_ahead_logging")]
            account_summary_intent_logged: false,
            #[cfg(feature = "write_ahead_logging")]
            account_summary_result_logged: false,
            #[cfg(feature = "write_ahead_logging")]
            cancel_intent_logged: false,
            #[cfg(feature = "write_ahead_logging")]
            cancel_result_logged: false,
            #[cfg(feature = "write_ahead_logging")]
            last_positions_intent_sequence: None,
            #[cfg(feature = "write_ahead_logging")]
            last_positions_result_sequence: None,
            #[cfg(feature = "write_ahead_logging")]
            last_quotes_intent_sequence: None,
            #[cfg(feature = "write_ahead_logging")]
            last_quotes_result_sequence: None,
            #[cfg(feature = "write_ahead_logging")]
            last_account_summary_intent_sequence: None,
            #[cfg(feature = "write_ahead_logging")]
            last_account_summary_result_sequence: None,
            #[cfg(feature = "write_ahead_logging")]
            last_cancel_intent_sequence: None,
            #[cfg(feature = "write_ahead_logging")]
            last_cancel_result_sequence: None,
            #[cfg(feature = "write_ahead_logging")]
            cancel_failed: false,
        };

        let action = state.determine_recovery_action();
        assert_eq!(action, RecoveryAction::ManualReview); // Has unfilled submitted order
    }

    #[cfg(feature = "write_ahead_logging")]
    #[test]
    fn determine_recovery_action_incomplete_intent() {
        let state = RecoveredState {
            account: None,
            positions_known: true,
            unclear_orders: false,
            checkpoint: Checkpoint::OrderIntent,
            sequence_number: 2,
            timestamp: OffsetDateTime::now_utc(),
            positions: vec![],
            orders: vec![RecoveredOrder {
                symbol: Symbol::new("AAPL"),
                action: "Buy".to_string(),
                shares: 50,
                limit_price_cents: 160_00,
                ibkr_id: 0,
                client_order_id: Some("test_client_order_123".to_string()),
                submitted: false,
                filled: false,
                failed: false,
                failure_reason: None,
                sent_at: None,
            }],
            equity_cents: 100_000_00,
            run_completed: false,
            #[cfg(feature = "write_ahead_logging")]
            positions_intent_logged: false,
            #[cfg(feature = "write_ahead_logging")]
            positions_result_logged: false,
            #[cfg(feature = "write_ahead_logging")]
            quotes_intent_logged: false,
            #[cfg(feature = "write_ahead_logging")]
            quotes_result_logged: false,
            #[cfg(feature = "write_ahead_logging")]
            account_summary_intent_logged: false,
            #[cfg(feature = "write_ahead_logging")]
            account_summary_result_logged: false,
            #[cfg(feature = "write_ahead_logging")]
            cancel_intent_logged: false,
            #[cfg(feature = "write_ahead_logging")]
            cancel_result_logged: false,
            #[cfg(feature = "write_ahead_logging")]
            last_positions_intent_sequence: None,
            #[cfg(feature = "write_ahead_logging")]
            last_positions_result_sequence: None,
            #[cfg(feature = "write_ahead_logging")]
            last_quotes_intent_sequence: None,
            #[cfg(feature = "write_ahead_logging")]
            last_quotes_result_sequence: None,
            #[cfg(feature = "write_ahead_logging")]
            last_account_summary_intent_sequence: None,
            #[cfg(feature = "write_ahead_logging")]
            last_account_summary_result_sequence: None,
            #[cfg(feature = "write_ahead_logging")]
            last_cancel_intent_sequence: None,
            #[cfg(feature = "write_ahead_logging")]
            last_cancel_result_sequence: None,
            #[cfg(feature = "write_ahead_logging")]
            cancel_failed: false,
        };

        let action = state.determine_recovery_action();
        assert_eq!(action, RecoveryAction::Resume); // Should trigger broker reconciliation
    }

    // Feature flag gating tests

    #[test]
    fn test_recovery_without_feature_flag_skips_reconciliation() {
        // This test runs when feature is NOT enabled
        // Verify that incomplete intents return ManualReview
        #[cfg(not(feature = "write_ahead_logging"))]
        {
            let state = RecoveredState {
                account: None,
                positions_known: true,
                unclear_orders: false,
                checkpoint: Checkpoint::OrderIntent,
                sequence_number: 2,
                timestamp: OffsetDateTime::now_utc(),
                positions: vec![],
                orders: vec![RecoveredOrder {
                    symbol: Symbol::new("AAPL"),
                    action: "Buy".to_string(),
                    shares: 50,
                    limit_price_cents: 160_00,
                    ibkr_id: 0,
                    client_order_id: Some("test_client_order_123".to_string()),
                    submitted: false,
                    filled: false,
                    failed: false,
                    failure_reason: None,
                    sent_at: None,
                }],
                equity_cents: 100_000_00,
                run_completed: false,
            };

            let action = state.determine_recovery_action();
            assert_eq!(action, RecoveryAction::ManualReview); // Should require manual review
        }

        // When feature IS enabled, this test should still compile but skip the assertion
        #[cfg(feature = "write_ahead_logging")]
        {
            // This test is for the case when feature is disabled
            // When feature is enabled, we just verify the test compiles
        }
    }

    #[test]
    fn test_recovery_with_feature_flag_performs_reconciliation() {
        // This test runs when feature IS enabled
        // Verify that incomplete intents return Resume
        #[cfg(feature = "write_ahead_logging")]
        {
            let state = RecoveredState {
                account: None,
                positions_known: true,
                unclear_orders: false,
                checkpoint: Checkpoint::OrderIntent,
                sequence_number: 2,
                timestamp: OffsetDateTime::now_utc(),
                positions: vec![],
                orders: vec![RecoveredOrder {
                    symbol: Symbol::new("AAPL"),
                    action: "Buy".to_string(),
                    shares: 50,
                    limit_price_cents: 160_00,
                    ibkr_id: 0,
                    client_order_id: Some("test_client_order_123".to_string()),
                    submitted: false,
                    filled: false,
                    failed: false,
                    failure_reason: None,
                    sent_at: None,
                }],
                equity_cents: 100_000_00,
                run_completed: false,
                positions_intent_logged: false,
                positions_result_logged: false,
                quotes_intent_logged: false,
                quotes_result_logged: false,
                #[cfg(feature = "write_ahead_logging")]
                account_summary_intent_logged: false,
                #[cfg(feature = "write_ahead_logging")]
                account_summary_result_logged: false,
                #[cfg(feature = "write_ahead_logging")]
                cancel_intent_logged: false,
                #[cfg(feature = "write_ahead_logging")]
                cancel_result_logged: false,
                #[cfg(feature = "write_ahead_logging")]
                last_positions_intent_sequence: None,
                #[cfg(feature = "write_ahead_logging")]
                last_positions_result_sequence: None,
                #[cfg(feature = "write_ahead_logging")]
                last_quotes_intent_sequence: None,
                #[cfg(feature = "write_ahead_logging")]
                last_quotes_result_sequence: None,
                #[cfg(feature = "write_ahead_logging")]
                last_account_summary_intent_sequence: None,
                #[cfg(feature = "write_ahead_logging")]
                last_account_summary_result_sequence: None,
                #[cfg(feature = "write_ahead_logging")]
                last_cancel_intent_sequence: None,
                #[cfg(feature = "write_ahead_logging")]
                last_cancel_result_sequence: None,
                #[cfg(feature = "write_ahead_logging")]
                cancel_failed: false,
            };

            let action = state.determine_recovery_action();
            assert_eq!(action, RecoveryAction::Resume); // Should trigger broker reconciliation
        }

        // When feature is NOT enabled, this test should still compile but skip the assertion
        #[cfg(not(feature = "write_ahead_logging"))]
        {
            // This test is for the case when feature is enabled
            // When feature is disabled, we just verify the test compiles
        }
    }

    #[test]
    fn test_audit_log_parsing_without_feature_flag() {
        // Verify that audit log parsing works regardless of feature flag
        // OrderIntent events should parse correctly even without the feature
        let dir = tempdir().unwrap();
        let path = dir.path().join("test_parsing.jsonl");

        {
            let mut log = AuditLog::open_in(&path, dir.path()).unwrap();
            log.log_checkpoint(
                Checkpoint::RunStarted,
                1,
                serde_json::json!({"target": "test"}),
            )
            .unwrap();
            log.log_checkpoint(
                Checkpoint::OrderIntent,
                2,
                serde_json::json!({
                    "symbol": "AAPL",
                    "action": "Buy",
                    "shares": 50,
                    "limit": 160.0,
                    "client_order_id": "test_client_order_123",
                }),
            )
            .unwrap();
        }

        let (state, _) = reconstruct_state(&path).unwrap();
        assert_eq!(state.checkpoint, Checkpoint::OrderIntent);
        assert_eq!(state.orders.len(), 1);
        assert_eq!(
            state.orders[0].client_order_id,
            Some("test_client_order_123".to_string())
        );
    }

    #[test]
    fn test_audit_log_parsing_with_feature_flag() {
        // Verify that audit log parsing works with the feature enabled
        // This is the same test as above but verifies it works with feature enabled
        let dir = tempdir().unwrap();
        let path = dir.path().join("test_parsing_with_feature.jsonl");

        {
            let mut log = AuditLog::open_in(&path, dir.path()).unwrap();
            log.log_checkpoint(
                Checkpoint::RunStarted,
                1,
                serde_json::json!({"target": "test"}),
            )
            .unwrap();
            log.log_checkpoint(
                Checkpoint::OrderIntent,
                2,
                serde_json::json!({
                    "symbol": "AAPL",
                    "action": "Buy",
                    "shares": 50,
                    "limit": 160.0,
                    "client_order_id": "test_client_order_123",
                }),
            )
            .unwrap();
        }

        let (state, _) = reconstruct_state(&path).unwrap();
        assert_eq!(state.checkpoint, Checkpoint::OrderIntent);
        assert_eq!(state.orders.len(), 1);
        assert_eq!(
            state.orders[0].client_order_id,
            Some("test_client_order_123".to_string())
        );
    }

    #[test]
    fn test_checkpoint_validation_without_feature_flag() {
        // Verify that checkpoint validation works regardless of feature flag
        // The validation should accept both old and new formats
        let dir = tempdir().unwrap();
        let path = dir.path().join("test_validation.jsonl");

        {
            let mut log = AuditLog::open_in(&path, dir.path()).unwrap();
            log.log_checkpoint(
                Checkpoint::RunStarted,
                1,
                serde_json::json!({"target": "test"}),
            )
            .unwrap();
            log.log_checkpoint(
                Checkpoint::PositionsFetched,
                2,
                serde_json::json!({
                    "positions": [{"symbol": "AAPL", "qty": 100, "avg_cost": 150.0}],
                    "equity": 100000.0,
                }),
            )
            .unwrap();
            log.log_checkpoint(
                Checkpoint::DiffComputed,
                3,
                serde_json::json!({
                    "orders": [{
                        "symbol": "AAPL",
                        "action": "Buy",
                        "shares": 50,
                        "limit": 160.0,
                        "description": "test"
                    }]
                }),
            )
            .unwrap();
        }

        let (state, _) = reconstruct_state(&path).unwrap();
        assert_eq!(state.checkpoint, Checkpoint::DiffComputed);
        assert_eq!(state.sequence_number, 3);
    }

    #[test]
    fn test_checkpoint_validation_with_feature_flag() {
        // Verify that checkpoint validation works with the new OrderIntent checkpoint
        let dir = tempdir().unwrap();
        let path = dir.path().join("test_validation_with_feature.jsonl");

        {
            let mut log = AuditLog::open_in(&path, dir.path()).unwrap();
            log.log_checkpoint(
                Checkpoint::RunStarted,
                1,
                serde_json::json!({"target": "test"}),
            )
            .unwrap();
            log.log_checkpoint(
                Checkpoint::PositionsFetched,
                2,
                serde_json::json!({
                    "positions": [{"symbol": "AAPL", "qty": 100, "avg_cost": 150.0}],
                    "equity": 100000.0,
                }),
            )
            .unwrap();
            log.log_checkpoint(
                Checkpoint::DiffComputed,
                3,
                serde_json::json!({
                    "orders": [{
                        "symbol": "AAPL",
                        "action": "Buy",
                        "shares": 50,
                        "limit": 160.0,
                        "description": "test"
                    }]
                }),
            )
            .unwrap();
            log.log_checkpoint(
                Checkpoint::OrderIntent,
                4,
                serde_json::json!({
                    "symbol": "AAPL",
                    "action": "Buy",
                    "shares": 50,
                    "limit": 160.0,
                    "client_order_id": "test_client_order_123",
                }),
            )
            .unwrap();
        }

        let (state, _) = reconstruct_state(&path).unwrap();
        assert_eq!(state.checkpoint, Checkpoint::OrderIntent);
        assert_eq!(state.sequence_number, 4);
        assert_eq!(
            state.orders[0].client_order_id,
            Some("test_client_order_123".to_string())
        );
    }

    #[cfg(feature = "write_ahead_logging")]
    fn recovered_order(
        symbol: &str,
        ibkr_id: i32,
        client_order_id: Option<&str>,
        submitted: bool,
        filled: bool,
        failed: bool,
    ) -> RecoveredOrder {
        RecoveredOrder {
            symbol: Symbol::new(symbol),
            action: "Buy".into(),
            shares: 50,
            limit_price_cents: 16_000,
            ibkr_id,
            client_order_id: client_order_id.map(str::to_string),
            submitted,
            filled,
            failed,
            failure_reason: None,
            sent_at: None,
        }
    }

    #[cfg(feature = "write_ahead_logging")]
    #[test]
    fn determine_recovery_action_sequence_comparisons() {
        let mut state = RecoveredState::new();
        state.last_cancel_intent_sequence = Some(5);
        state.last_cancel_result_sequence = Some(6);
        assert_eq!(state.determine_recovery_action(), RecoveryAction::Restart);
        state.last_cancel_intent_sequence = Some(7);
        state.last_cancel_result_sequence = Some(6);
        assert_eq!(
            state.determine_recovery_action(),
            RecoveryAction::ManualReview
        );

        let live = recovered_order("AAPL", 1, Some("a"), true, false, false);
        let mut positions = RecoveredState::new();
        positions.orders = vec![live.clone()];
        positions.last_positions_intent_sequence = Some(5);
        positions.last_positions_result_sequence = Some(6);
        assert_eq!(
            positions.determine_recovery_action(),
            RecoveryAction::ManualReview
        );
        positions.last_positions_intent_sequence = Some(7);
        positions.last_positions_result_sequence = Some(6);
        assert_eq!(
            positions.determine_recovery_action(),
            RecoveryAction::ManualReview
        );
        // Without an order of unknown end, the open request is harmless.
        positions.orders[0].filled = true;
        assert_eq!(
            positions.determine_recovery_action(),
            RecoveryAction::Restart
        );

        let mut quotes = RecoveredState::new();
        quotes.orders = vec![live.clone()];
        quotes.last_quotes_intent_sequence = Some(5);
        quotes.last_quotes_result_sequence = Some(6);
        assert_eq!(
            quotes.determine_recovery_action(),
            RecoveryAction::ManualReview
        );
        quotes.last_quotes_intent_sequence = Some(7);
        quotes.last_quotes_result_sequence = Some(6);
        assert_eq!(
            quotes.determine_recovery_action(),
            RecoveryAction::ManualReview
        );
        // Without an order of unknown end, the open request is harmless.
        quotes.orders[0].filled = true;
        assert_eq!(quotes.determine_recovery_action(), RecoveryAction::Restart);

        let mut account = RecoveredState::new();
        account.orders = vec![live];
        account.last_account_summary_intent_sequence = Some(5);
        account.last_account_summary_result_sequence = Some(6);
        assert_eq!(
            account.determine_recovery_action(),
            RecoveryAction::ManualReview
        );
        account.last_account_summary_intent_sequence = Some(7);
        account.last_account_summary_result_sequence = Some(6);
        assert_eq!(
            account.determine_recovery_action(),
            RecoveryAction::ManualReview
        );
        // Without an order of unknown end, the open request is harmless.
        account.orders[0].filled = true;
        assert_eq!(account.determine_recovery_action(), RecoveryAction::Restart);
    }

    #[cfg(feature = "write_ahead_logging")]
    #[test]
    fn compare_broker_state_orphans_missing_and_incomplete() {
        use nanobook::Price;
        use nanobook_broker::mock::{FillMode, MockBroker};
        use nanobook_broker::types::{BrokerOrder, BrokerOrderType};
        use nanobook_broker::{Broker, BrokerSide};

        let mut broker = MockBroker::builder()
            .fill_mode(FillMode::ImmediatePartial(0.5))
            .build();
        broker.connect().unwrap();
        for symbol in ["AAPL", "MSFT"] {
            broker
                .submit_order(&BrokerOrder {
                    symbol: Symbol::new(symbol),
                    side: BrokerSide::Buy,
                    quantity: 50,
                    order_type: BrokerOrderType::Limit(Price(16_000)),
                    client_order_id: None,
                })
                .unwrap();
        }

        let mut recovered = RecoveredState::new();
        recovered.orders = vec![
            recovered_order("AAPL", 1, Some("a"), true, false, false),
            recovered_order("MSFT", 7, Some("m"), true, false, false),
            recovered_order("SPY", 9, Some("s"), true, true, false),
            recovered_order("QQQ", 0, Some("q"), false, false, false),
            recovered_order("IWM", 0, Some("i"), false, false, true),
            recovered_order("DIA", 0, None, false, false, false),
        ];
        let report = compare_broker_state(&broker, &recovered).unwrap();
        assert_eq!(report.discrepancies.len(), 3);
        assert!(matches!(
            &report.discrepancies[0],
            Discrepancy::OrphanOrder {
                broker_order_id: 2,
                ..
            }
        ));
        assert!(matches!(
            &report.discrepancies[1],
            Discrepancy::MissingOrder { symbol, .. } if symbol == "MSFT"
        ));
        assert!(matches!(
            &report.discrepancies[2],
            Discrepancy::IncompleteIntent { symbol, .. } if symbol == "QQQ"
        ));
        assert!(report.has_critical_issues);

        let mut empty_broker = MockBroker::builder()
            .fill_mode(FillMode::ImmediatePartial(0.5))
            .build();
        empty_broker.connect().unwrap();
        let mut flags = RecoveredState::new();
        flags.positions_intent_logged = true;
        flags.quotes_intent_logged = true;
        flags.account_summary_intent_logged = true;
        flags.cancel_intent_logged = true;
        let report = compare_broker_state(&empty_broker, &flags).unwrap();
        assert_eq!(report.discrepancies.len(), 4);
        assert!(matches!(
            report.discrepancies[0],
            Discrepancy::IncompletePositionsIntent { .. }
        ));
        assert!(matches!(
            report.discrepancies[1],
            Discrepancy::IncompleteQuotesIntent { .. }
        ));
        assert!(matches!(
            report.discrepancies[2],
            Discrepancy::IncompleteAccountSummaryIntent { .. }
        ));
        assert!(matches!(
            report.discrepancies[3],
            Discrepancy::IncompleteCancelIntent { .. }
        ));

        flags.positions_result_logged = true;
        flags.quotes_result_logged = true;
        flags.account_summary_result_logged = true;
        flags.cancel_result_logged = true;
        let report = compare_broker_state(&empty_broker, &flags).unwrap();
        assert!(report.discrepancies.is_empty());
        assert!(!report.has_critical_issues);
    }

    #[cfg(feature = "write_ahead_logging")]
    struct FailOpenBroker {
        calls: std::cell::Cell<usize>,
    }

    #[cfg(feature = "write_ahead_logging")]
    impl nanobook_broker::Broker for FailOpenBroker {
        fn connect(&mut self) -> std::result::Result<(), nanobook_broker::error::BrokerError> {
            Ok(())
        }
        fn disconnect(&mut self) -> std::result::Result<(), nanobook_broker::error::BrokerError> {
            Ok(())
        }
        fn positions(
            &self,
        ) -> std::result::Result<
            Vec<nanobook_broker::types::Position>,
            nanobook_broker::error::BrokerError,
        > {
            Ok(Vec::new())
        }
        fn account(
            &self,
        ) -> std::result::Result<nanobook_broker::types::Account, nanobook_broker::error::BrokerError>
        {
            Ok(nanobook_broker::types::Account {
                equity_cents: 0,
                buying_power_cents: 0,
                cash_cents: 0,
                gross_position_value_cents: 0,
            })
        }
        fn submit_order(
            &self,
            _order: &nanobook_broker::types::BrokerOrder,
        ) -> std::result::Result<nanobook_broker::types::OrderId, nanobook_broker::error::BrokerError>
        {
            Ok(nanobook_broker::types::OrderId(1))
        }
        fn order_status(
            &self,
            id: nanobook_broker::types::OrderId,
        ) -> std::result::Result<
            nanobook_broker::types::BrokerOrderStatus,
            nanobook_broker::error::BrokerError,
        > {
            Ok(nanobook_broker::types::BrokerOrderStatus {
                id,
                symbol: None,
                status: nanobook_broker::types::OrderState::Submitted,
                filled_quantity: 0,
                remaining_quantity: 1,
                avg_fill_price_cents: 0,
                client_order_id: None,
            })
        }
        fn open_orders(
            &self,
        ) -> std::result::Result<
            Vec<nanobook_broker::types::BrokerOrderStatus>,
            nanobook_broker::error::BrokerError,
        > {
            self.calls.set(self.calls.get() + 1);
            Err(nanobook_broker::error::BrokerError::Connection(
                "open orders unavailable".into(),
            ))
        }
        fn cancel_order(
            &self,
            _id: nanobook_broker::types::OrderId,
        ) -> std::result::Result<(), nanobook_broker::error::BrokerError> {
            Ok(())
        }
        fn quote(
            &self,
            symbol: &Symbol,
        ) -> std::result::Result<nanobook_broker::types::Quote, nanobook_broker::error::BrokerError>
        {
            Ok(nanobook_broker::types::Quote {
                symbol: *symbol,
                bid_cents: 0,
                ask_cents: 0,
                last_cents: 0,
                volume: 0,
                timestamp: std::time::SystemTime::now(),
            })
        }
    }

    #[cfg(feature = "write_ahead_logging")]
    #[test]
    fn reconcile_order_intent_ignores_filled_remaining_zero() {
        use nanobook::Price;
        use nanobook_broker::mock::{FillMode, MockBroker};
        use nanobook_broker::types::{BrokerOrder, BrokerOrderType};
        use nanobook_broker::{Broker, BrokerSide};

        let mut broker = MockBroker::builder()
            .fill_mode(FillMode::ImmediateFull)
            .build();
        broker.connect().unwrap();
        broker
            .submit_order(&BrokerOrder {
                symbol: Symbol::new("AAPL"),
                side: BrokerSide::Buy,
                quantity: 50,
                order_type: BrokerOrderType::Limit(Price(16_000)),
                client_order_id: None,
            })
            .unwrap();
        assert_eq!(
            reconcile_order_intent(&broker, &Symbol::new("AAPL"), 50).unwrap(),
            None
        );
    }

    #[cfg(feature = "write_ahead_logging")]
    #[test]
    fn reconcile_order_intent_zero_quantity_ignores_zero_remaining() {
        use nanobook::Price;
        use nanobook_broker::mock::{FillMode, MockBroker};
        use nanobook_broker::types::{BrokerOrder, BrokerOrderType};
        use nanobook_broker::{Broker, BrokerSide};

        let mut broker = MockBroker::builder()
            .fill_mode(FillMode::ImmediateFull)
            .build();
        broker.connect().unwrap();
        broker
            .submit_order(&BrokerOrder {
                symbol: Symbol::new("AAPL"),
                side: BrokerSide::Buy,
                quantity: 50,
                order_type: BrokerOrderType::Limit(Price(16_000)),
                client_order_id: None,
            })
            .unwrap();
        let open = broker.open_orders().unwrap();
        assert_eq!(open.len(), 1);
        assert_eq!(open[0].remaining_quantity, 0);

        let mut sleeps = Vec::new();
        let matched =
            reconcile_order_intent_with(&broker, &Symbol::new("AAPL"), 0, &mut |d| sleeps.push(d))
                .unwrap();
        assert_eq!(matched, None);
        assert!(sleeps.is_empty());
    }

    #[cfg(feature = "write_ahead_logging")]
    #[test]
    fn reconcile_order_intent_retries_five_times() {
        let broker = FailOpenBroker {
            calls: std::cell::Cell::new(0),
        };
        let mut sleeps = Vec::new();
        let err =
            reconcile_order_intent_with(&broker, &Symbol::new("AAPL"), 50, &mut |d| sleeps.push(d))
                .unwrap_err();
        match err {
            Error::Recovery(m) => {
                assert!(m.starts_with("Broker query failed after 5 attempts"));
            }
            other => panic!("expected Recovery, got {other:?}"),
        }
        assert_eq!(broker.calls.get(), 5);
        assert_eq!(
            sleeps,
            vec![
                Duration::from_millis(1000),
                Duration::from_millis(2000),
                Duration::from_millis(4000),
                Duration::from_millis(8000),
            ]
        );
    }

    #[test]
    fn audit_dollars_to_cents_refuses_what_is_not_money() {
        assert_eq!(audit_dollars_to_cents(160.25).unwrap(), 16_025);
        assert_eq!(audit_dollars_to_cents(0.0).unwrap(), 0);
        assert!(audit_dollars_to_cents(1e17).is_err());
        assert!(audit_dollars_to_cents(-1e17).is_err());
    }
}

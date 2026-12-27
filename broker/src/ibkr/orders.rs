//! Order types, encoding and order reconciliation helpers.
//!
//! [`super::client::IbkrClient`] sends and tracks orders. The rules that decide
//! when an order is final are in the private `tracker` module:
//!
//! - Only a broker report ends an order. If no final report comes, the result
//!   is [`BrokerError::OrderUnconfirmed`] or [`BrokerError::ConnectionLost`]
//!   and the order may still be live.
//! - No code path sends an order a second time. After a lost connection the
//!   caller must check the broker first ([`crate::Broker::find_order`]).
//!
//! Log lines that start with `AUDIT:` mark cancel requests, lost connections
//! and reconciliation results.

use std::collections::HashMap;
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};

#[cfg(not(feature = "strict-market-reject"))]
use ibapi::orders::order_builder::market_order;
use ibapi::orders::order_builder::{limit_order, stop, stop_limit};
use ibapi::orders::{Action as IbAction, Order, OrderData};
use log::{info, warn};

use crate::error::BrokerError;
use crate::types::*;

/// Map an IBKR status text to an [`OrderState`].
///
/// `PendingCancel` is still live: IBKR has not confirmed the cancel, and the
/// order can still fill. `Inactive` is live too: IBKR uses it for an order that
/// it refused, but also for one that it holds and can activate again. Only the
/// refusal notice or the list of finished orders tells that it is over. An
/// unknown text also reads as live.
pub fn map_ibkr_order_status(status: &str) -> OrderState {
    match status {
        "Submitted" | "PreSubmitted" | "PendingSubmit" | "ApiPending" | "PendingCancel" => {
            OrderState::Submitted
        }
        "PartiallyFilled" => OrderState::PartiallyFilled,
        "Filled" => OrderState::Filled,
        "Cancelled" | "ApiCancelled" => OrderState::Cancelled,
        "Inactive" => OrderState::Held,
        _ => OrderState::Submitted,
    }
}

fn rounded_non_negative_u64(value: f64, field: &'static str) -> Result<u64, BrokerError> {
    if !value.is_finite() {
        return Err(BrokerError::Order(format!(
            "{field} is not finite: {value}"
        )));
    }
    Ok(value.max(0.0).round() as u64)
}

pub fn broker_order_status_from_ibkr_parts(
    order_id: i32,
    status: &str,
    filled: f64,
    remaining: f64,
    average_fill_price: f64,
) -> Result<BrokerOrderStatus, BrokerError> {
    let filled_quantity = rounded_non_negative_u64(filled, "ibkr order.filled")?;
    let remaining_quantity = rounded_non_negative_u64(remaining, "ibkr order.remaining")?;
    // A final status wins: a cancelled order with some fills is not live.
    let mapped = match map_ibkr_order_status(status) {
        OrderState::Submitted if filled_quantity > 0 && remaining_quantity > 0 => {
            OrderState::PartiallyFilled
        }
        other => other,
    };

    Ok(BrokerOrderStatus {
        id: OrderId(order_id as u64),
        symbol: None,
        status: mapped,
        filled_quantity,
        remaining_quantity,
        avg_fill_price_cents: f64_cents_checked(
            average_fill_price,
            "ibkr order.average_fill_price",
        )?,
        client_order_id: None,
    })
}

pub fn broker_order_status_from_order_data(
    order_data: &OrderData,
) -> Result<BrokerOrderStatus, BrokerError> {
    let mut status = broker_order_status_from_ibkr_parts(
        order_data.order_id,
        &order_data.order_state.status,
        0.0,
        order_data.order.total_quantity,
        0.0,
    )?;
    status.symbol = nanobook::Symbol::try_new(&order_data.contract.symbol.0);
    status.client_order_id =
        Some(order_data.order.order_ref.clone()).filter(|reference| !reference.is_empty());
    Ok(status)
}

/// Deduplication key for order-status callbacks.
///
/// Order execution does not need it: it folds reports into one state, where a
/// repeated report changes nothing. The type stays for callers that keep a
/// callback log of their own.
///
/// TWS (Trader Workstation) may send duplicate OrderStatus callbacks for the
/// same fill event due to network retries, internal TWS state synchronization,
/// or other implementation details. Without deduplication, these duplicates
/// would cause position updates to be applied multiple times, leading to
/// incorrect position tracking.
///
/// We deduplicate based on the combination of:
/// - `order_id`: The broker-assigned order identifier
/// - `status`: The order status string (e.g., "Filled", "Submitted")
/// - `filled_quantity`: The quantity filled (rounded to integer for hashing)
///
/// This ensures that each unique fill event is processed exactly once,
/// regardless of how many duplicate callbacks TWS sends.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct OrderCallbackKey {
    pub order_id: i32,
    pub status: String,
    pub filled_quantity: i64, // Converted from f64 for hashing
}

/// Deduplication cache type for order-status callbacks.
///
/// The cache maps each unique callback to the timestamp when it was first
/// seen. Entries are automatically cleaned up after a TTL (time-to-live) of
/// 5 minutes to prevent unbounded memory growth.
///
/// The TTL of 5 minutes is chosen to be:
/// - Long enough to cover the typical window for duplicate callbacks
/// - Short enough to prevent the cache from growing indefinitely
/// - Sufficient for normal order execution flows (orders typically fill within seconds)
pub type CallbackDedupCache = Mutex<HashMap<OrderCallbackKey, Instant>>;

/// Result of a single order execution.
#[derive(Debug, Clone)]
pub struct OrderResult {
    pub symbol: nanobook::Symbol,
    pub order_id: i32,
    pub filled_shares: i64,
    pub avg_fill_price: f64,
    pub commission: f64,
    pub status: OrderOutcome,
}

/// How an order ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OrderOutcome {
    Filled,
    PartialFill,
    Cancelled,
    Failed,
}

/// Encode a `BrokerOrder` into the `(limit_price_f64, qty_f64)` pair used by
/// the quote-bounded fallback path.
///
/// Investigation note: `ibapi` 2.7 and 2.11 both expose true market orders via
/// `order_builder::market_order` (`order_type = "MKT"`), and
/// `OrderType::Market` does not require a limit price. Live IBKR market
/// submissions therefore use true market orders. This encoder remains the
/// bounded aggressive-limit helper for callers that explicitly choose a
/// quote-bounded fallback.
///
/// # Errors
/// - `BrokerError::NoQuoteForMarketOrder` if a market order is encoded without
///   a cached NBBO quote.
/// - `BrokerError::MarketOrderRejected` if `strict-market-reject` is enabled.
pub fn encode_order(
    order: &BrokerOrder,
    best_quote: Option<&BestQuote>,
) -> Result<(f64, f64), BrokerError> {
    #[cfg(feature = "strict-market-reject")]
    let _ = best_quote;

    let quantity = order.quantity as f64;
    match order.order_type {
        #[cfg(feature = "strict-market-reject")]
        BrokerOrderType::Market => Err(BrokerError::MarketOrderRejected),

        #[cfg(not(feature = "strict-market-reject"))]
        BrokerOrderType::Market => {
            let quote = best_quote.ok_or_else(|| BrokerError::NoQuoteForMarketOrder {
                symbol: order.symbol.to_string(),
            })?;
            const SLIP_BPS: f64 = 50.0;
            let bps = SLIP_BPS / 10_000.0;
            let price = match order.side {
                BrokerSide::Buy => (quote.ask_cents as f64 / 100.0) * (1.0 + bps),
                BrokerSide::Sell => (quote.bid_cents as f64 / 100.0) * (1.0 - bps),
            };
            Ok((price, quantity))
        }

        BrokerOrderType::Limit(price) => Ok((price.0 as f64 / 100.0, quantity)),
        BrokerOrderType::Stop(price) => Ok((price.0 as f64 / 100.0, quantity)),
        BrokerOrderType::StopLimit { limit, .. } => Ok((limit.0 as f64 / 100.0, quantity)),
    }
}

pub(super) fn encode_ibkr_order(
    order: &BrokerOrder,
    best_quote: Option<&BestQuote>,
) -> Result<Order, BrokerError> {
    order.require_positive()?;
    let ib_action = match order.side {
        BrokerSide::Buy => IbAction::Buy,
        BrokerSide::Sell => IbAction::Sell,
    };

    match order.order_type {
        #[cfg(feature = "strict-market-reject")]
        BrokerOrderType::Market => Err(BrokerError::MarketOrderRejected),

        #[cfg(not(feature = "strict-market-reject"))]
        BrokerOrderType::Market => Ok(market_order(ib_action, order.quantity as f64)),

        BrokerOrderType::Limit(_) => {
            let (limit_price, quantity) = encode_order(order, best_quote)?;
            Ok(limit_order(ib_action, quantity, limit_price))
        }

        BrokerOrderType::Stop(stop_price) => Ok(stop(
            ib_action,
            order.quantity as f64,
            stop_price.0 as f64 / 100.0,
        )),

        BrokerOrderType::StopLimit {
            stop: stop_price,
            limit,
        } => Ok(stop_limit(
            ib_action,
            order.quantity as f64,
            limit.0 as f64 / 100.0,
            stop_price.0 as f64 / 100.0,
        )),
    }
}

/// Build the limit order sent by `IbkrClient::execute_limit_order`.
pub(super) fn build_limit_order(
    side: BrokerSide,
    shares: i64,
    limit_price_cents: i64,
    client_order_id: Option<&ClientOrderId>,
) -> Order {
    let ib_action = match side {
        BrokerSide::Buy => IbAction::Buy,
        BrokerSide::Sell => IbAction::Sell,
    };

    let limit_price = limit_price_cents as f64 / 100.0;
    let quantity = shares as f64;

    let mut ib_order = limit_order(ib_action, quantity, limit_price);
    if let Some(cid) = client_order_id {
        ib_order.order_ref = cid.as_str().to_string();
    }
    ib_order
}

/// Guess from the text of a cancel reject if the order filled.
///
/// This is a hint for a log or an operator. It is not proof, and order
/// execution does not use it: only an order-status or execution report proves
/// a fill. A text that denies the fill ("not filled", "partially filled")
/// returns `Ok(false)`.
///
/// # Errors
///
/// Never fails today. The `Result` leaves room for a broker query.
pub fn reconcile_filled_order(order_id: i32, rejection_reason: &str) -> Result<bool, BrokerError> {
    let reason = rejection_reason.to_lowercase();
    let denied = reason
        .split(|c: char| !c.is_alphanumeric() && c != '\'')
        .any(|word| {
            matches!(word, "not" | "never" | "partially" | "unfilled") || word.ends_with("n't")
        });
    let is_filled = !denied
        && ["filled", "completed", "executed"]
            .iter()
            .any(|word| reason.contains(word));

    info!("AUDIT: Order {order_id} cancel reject reads as filled={is_filled}: {rejection_reason}");
    Ok(is_filled)
}

fn fill_outcome(filled: i64, size: i64) -> OrderOutcome {
    if filled <= 0 {
        OrderOutcome::Failed
    } else if filled < size {
        OrderOutcome::PartialFill
    } else {
        OrderOutcome::Filled
    }
}

/// Reconcile partial fill after disconnect using ground truth from positions.
///
/// This function is called after a reconnect to detect partial fills that occurred
/// during the disconnect window. It compares the pre-disconnect filled quantity
/// against the change in position since the order began to determine if
/// additional shares were filled.
///
/// # Reconciliation Strategy
///
/// The reconciliation uses ground truth from IBKR's position API:
/// 1. Query current positions after reconnect
/// 2. Find the position for the order's symbol
/// 3. Subtract the position held before the order (`baseline_position`), and
///    take the change on the order's side: shares filled since the order began
/// 4. If that exceeds the pre-disconnect filled quantity, a partial fill occurred
///    during disconnect
/// 5. Report the reconciled quantity: `Filled` when it reaches the order size,
///    `PartialFill` for less, `Failed` for nothing
///
/// # Important: No Double-Submit
///
/// This function **does NOT** resubmit the remainder of the order. The remainder
/// is deliberately left unsubmitted because:
/// - We cannot guarantee the original order is still active at the broker
/// - Resubmitting could lead to duplicate positions
/// - The original order may have been cancelled by the broker during disconnect
/// - Manual review is required to determine the correct action
///
/// # Arguments
/// * `order_id` - The order ID that was being executed when disconnect occurred
/// * `symbol` - The symbol of the order
/// * `pre_disconnect_filled` - The filled quantity before disconnect
/// * `expected_total` - The total expected quantity (original order size)
/// * `baseline_position` - Signed position in the symbol (long positive, short
///   negative) held before the order was submitted; 0 if there was none. Shares
///   held before the order are not fills of this order.
/// * `current_positions` - Current positions from reconnect (ground truth)
/// * `side` - The order side (Buy/Sell)
///
/// # Returns
/// * `Ok(OrderResult)` - Reconciled order result with updated filled quantity
/// * `Err(BrokerError)` - If reconciliation fails
///
/// # Audit Logging
///
/// Logs reconciliation events at info level:
/// - "AUDIT: Reconciling order {id} after disconnect - symbol={symbol}, pre_disconnect_filled={pre}, expected_total={total}"
/// - "AUDIT: Order {id} reconciled with new fills (filled={filled}, remainder={remainder}) - remainder NOT resubmitted"
/// - "AUDIT: Order {id} no additional fills detected during disconnect (filled={filled})"
/// - "AUDIT: Order {id} position not found after disconnect - manual review required"
///
/// These logs enable tracking of disconnect reconciliation and verification
/// that the remainder was not resubmitted.
///
/// # Limits
///
/// Positions show fills, not orders. `OrderOutcome::Failed` here means that no
/// fill is visible; the order may still be open at the broker. Look it up with
/// [`crate::Broker::find_order`] before any new order in the symbol.
pub fn reconcile_partial_fill(
    order_id: i32,
    symbol: nanobook::Symbol,
    pre_disconnect_filled: i64,
    expected_total: i64,
    baseline_position: i64,
    current_positions: &[Position],
    side: BrokerSide,
) -> Result<OrderResult, BrokerError> {
    info!(
        "AUDIT: Reconciling order {} after disconnect - symbol={}, pre_disconnect_filled={}, expected_total={}, baseline_position={}",
        order_id, symbol, pre_disconnect_filled, expected_total, baseline_position
    );

    // Find the position for this symbol. A symbol missing from the positions is
    // flat. If a position was held before the order, flat is a change (closed
    // out), so compare it as quantity 0 instead of reporting "not found".
    let flat = Position {
        symbol,
        quantity: 0,
        avg_cost_cents: 0,
        market_value_cents: 0,
        unrealized_pnl_cents: 0,
    };
    let current_position = current_positions
        .iter()
        .find(|p| p.symbol == symbol)
        .or((baseline_position != 0).then_some(&flat));

    match current_position {
        Some(pos) => {
            // Change in position since the order began. A position held before
            // the order is in the baseline and is not a fill.
            let current_qty = pos.quantity - baseline_position;

            // For buy orders, a rise in the position is a fill
            // For sell orders, a fall in the position is a fill
            let signed_current_qty = match side {
                BrokerSide::Buy => current_qty,
                BrokerSide::Sell => -current_qty,
            };

            // Compare the change on the order's side against pre-disconnect
            // filled. Signed, not absolute: a buy against a short position (or a
            // sell against a long one) is not a fill of this order.
            if signed_current_qty > pre_disconnect_filled {
                // Additional shares were filled during disconnect
                let reconciled_filled = signed_current_qty;
                let remainder = expected_total - reconciled_filled;

                info!(
                    "AUDIT: Order {} reconciled with new fills (filled={}, remainder={}) - remainder NOT resubmitted",
                    order_id, reconciled_filled, remainder
                );

                Ok(OrderResult {
                    symbol,
                    order_id,
                    filled_shares: reconciled_filled,
                    avg_fill_price: 0.0, // Would need to query execution history for accurate price
                    commission: 0.0,     // Would need to query execution history
                    status: fill_outcome(reconciled_filled, expected_total),
                })
            } else if signed_current_qty == pre_disconnect_filled {
                // No additional fills during disconnect
                info!(
                    "AUDIT: Order {} no additional fills detected during disconnect (filled={})",
                    order_id, pre_disconnect_filled
                );

                Ok(OrderResult {
                    symbol,
                    order_id,
                    filled_shares: pre_disconnect_filled,
                    avg_fill_price: 0.0,
                    commission: 0.0,
                    status: fill_outcome(pre_disconnect_filled, expected_total),
                })
            } else {
                // Position decreased - unexpected, manual review required
                warn!(
                    "AUDIT: Order {} position decreased after disconnect (pre={}, current={}) - manual review required",
                    order_id, pre_disconnect_filled, signed_current_qty
                );

                Ok(OrderResult {
                    symbol,
                    order_id,
                    filled_shares: pre_disconnect_filled,
                    avg_fill_price: 0.0,
                    commission: 0.0,
                    status: fill_outcome(pre_disconnect_filled, expected_total),
                })
            }
        }
        None => {
            // Position not found - order may have been cancelled or no position exists
            warn!(
                "AUDIT: Order {} position not found after disconnect - manual review required",
                order_id
            );

            Ok(OrderResult {
                symbol,
                order_id,
                filled_shares: pre_disconnect_filled,
                avg_fill_price: 0.0,
                commission: 0.0,
                status: fill_outcome(pre_disconnect_filled, expected_total),
            })
        }
    }
}

/// Sleep for the rate-limit interval between orders.
pub fn rate_limit_delay(interval_ms: u64) {
    if interval_ms > 0 {
        thread::sleep(Duration::from_millis(interval_ms));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ibapi::contracts::Contract;

    fn test_order(order_type: BrokerOrderType) -> BrokerOrder {
        BrokerOrder {
            symbol: nanobook::Symbol::try_new("AAPL").unwrap(),
            side: BrokerSide::Sell,
            quantity: 10,
            order_type,
            client_order_id: None,
        }
    }

    #[test]
    fn test_stop_order_encodes_stop_price() {
        let order = test_order(BrokerOrderType::Stop(nanobook::Price(18_250)));

        let ib_order = encode_ibkr_order(&order, None).unwrap();

        assert_eq!(ib_order.order_type, "STP");
        assert!(matches!(ib_order.action, IbAction::Sell));
        assert_eq!(ib_order.total_quantity, 10.0);
        assert_eq!(ib_order.aux_price, Some(182.50));
        assert_eq!(ib_order.limit_price, None);
    }

    #[test]
    fn test_stop_limit_order_encodes_stop_and_limit_prices() {
        let order = test_order(BrokerOrderType::StopLimit {
            stop: nanobook::Price(18_250),
            limit: nanobook::Price(18_100),
        });

        let ib_order = encode_ibkr_order(&order, None).unwrap();

        assert_eq!(ib_order.order_type, "STP LMT");
        assert!(matches!(ib_order.action, IbAction::Sell));
        assert_eq!(ib_order.total_quantity, 10.0);
        assert_eq!(ib_order.aux_price, Some(182.50));
        assert_eq!(ib_order.limit_price, Some(181.00));
    }

    #[test]
    fn a_pending_cancel_is_still_live() {
        assert_eq!(
            map_ibkr_order_status("PendingCancel"),
            OrderState::Submitted
        );
        assert_eq!(map_ibkr_order_status("SomethingNew"), OrderState::Submitted);
    }

    #[test]
    fn a_cancelled_order_with_fills_is_not_live() {
        for text in ["Cancelled", "ApiCancelled"] {
            let status = broker_order_status_from_ibkr_parts(7, text, 25.0, 75.0, 10.0).unwrap();
            assert_eq!(status.status, OrderState::Cancelled);
            assert_eq!(status.filled_quantity, 25);
        }
    }

    #[test]
    fn a_denied_fill_does_not_read_as_filled() {
        for text in [
            "Order not filled",
            "Order was not completed",
            "order is unfilled",
            "partially filled",
            "has not executed, wasn't filled",
        ] {
            assert!(!reconcile_filled_order(7, text).unwrap(), "{text}");
        }
    }

    #[test]
    fn test_dedup_cache_detects_duplicates() {
        let cache = CallbackDedupCache::default();

        let order_id = 12345;
        let status = "Filled";
        let filled_qty: f64 = 100.0;

        // First callback should not be a duplicate
        {
            let key = OrderCallbackKey {
                order_id,
                status: status.to_string(),
                filled_quantity: filled_qty.round() as i64,
            };
            let mut cache_guard = cache.lock().unwrap();
            assert!(!cache_guard.contains_key(&key));
            cache_guard.insert(key, Instant::now());
        }

        // Second identical callback should be detected as duplicate
        {
            let key = OrderCallbackKey {
                order_id,
                status: status.to_string(),
                filled_quantity: filled_qty.round() as i64,
            };
            let cache_guard = cache.lock().unwrap();
            assert!(cache_guard.contains_key(&key));
        }

        // Different filled quantity should not be a duplicate
        {
            let key = OrderCallbackKey {
                order_id,
                status: status.to_string(),
                filled_quantity: (filled_qty + 50.0).round() as i64,
            };
            let cache_guard = cache.lock().unwrap();
            assert!(!cache_guard.contains_key(&key));
        }

        // Different status should not be a duplicate
        {
            let key = OrderCallbackKey {
                order_id,
                status: "Submitted".to_string(),
                filled_quantity: filled_qty.round() as i64,
            };
            let cache_guard = cache.lock().unwrap();
            assert!(!cache_guard.contains_key(&key));
        }
    }

    #[test]
    fn test_reconcile_filled_order_with_fill_reason() {
        // Test reconciliation when rejection reason indicates fill
        let order_id = 12345;
        let reason = "Order already filled - cannot cancel";

        let result = reconcile_filled_order(order_id, reason);
        assert!(result.is_ok());
        assert!(result.unwrap(), "Order should be reconciled as filled");
    }

    #[test]
    fn test_reconcile_filled_order_with_completed_reason() {
        // Test reconciliation when rejection reason indicates completion
        let order_id = 12345;
        let reason = "Order completed - cancel rejected";

        let result = reconcile_filled_order(order_id, reason);
        assert!(result.is_ok());
        assert!(result.unwrap(), "Order should be reconciled as filled");
    }

    #[test]
    fn test_reconcile_filled_order_with_uncertain_reason() {
        // Test reconciliation when rejection reason is ambiguous
        let order_id = 12345;
        let reason = "Cannot cancel order at this time";

        let result = reconcile_filled_order(order_id, reason);
        assert!(result.is_ok());
        assert!(!result.unwrap(), "Order state should be uncertain");
    }

    #[test]
    fn test_reconcile_filled_order_case_insensitive() {
        // Test that reconciliation is case-insensitive
        let order_id = 12345;
        let reason = "ORDER ALREADY FILLED - CANCEL REJECTED";

        let result = reconcile_filled_order(order_id, reason);
        assert!(result.is_ok());
        assert!(
            result.unwrap(),
            "Order should be reconciled as filled (case-insensitive)"
        );
    }

    #[test]
    fn test_reconcile_partial_fill_with_additional_fill() {
        // Test reconciliation when additional shares were filled during disconnect
        let order_id = 12345;
        let symbol = nanobook::Symbol::try_new("AAPL").unwrap();
        let pre_disconnect_filled = 50;
        let expected_total = 100;
        let side = BrokerSide::Buy;

        // Simulate position with 75 shares (25 additional filled during disconnect)
        let positions = vec![Position {
            symbol,
            quantity: 75,
            avg_cost_cents: 15000,
            market_value_cents: 1125000,
            unrealized_pnl_cents: 0,
        }];

        let result = reconcile_partial_fill(
            order_id,
            symbol,
            pre_disconnect_filled,
            expected_total,
            0,
            &positions,
            side,
        );

        assert!(result.is_ok());
        let order_result = result.unwrap();
        assert_eq!(order_result.order_id, order_id);
        assert_eq!(
            order_result.filled_shares, 75,
            "Should detect additional 25 shares filled"
        );
        assert_eq!(order_result.status, OrderOutcome::PartialFill);
    }

    #[test]
    fn test_reconcile_partial_fill_no_additional_fill() {
        // Test reconciliation when no additional shares were filled during disconnect
        let order_id = 12345;
        let symbol = nanobook::Symbol::try_new("AAPL").unwrap();
        let pre_disconnect_filled = 50;
        let expected_total = 100;
        let side = BrokerSide::Buy;

        // Position unchanged (no additional fills)
        let positions = vec![Position {
            symbol,
            quantity: 50,
            avg_cost_cents: 15000,
            market_value_cents: 750000,
            unrealized_pnl_cents: 0,
        }];

        let result = reconcile_partial_fill(
            order_id,
            symbol,
            pre_disconnect_filled,
            expected_total,
            0,
            &positions,
            side,
        );

        assert!(result.is_ok());
        let order_result = result.unwrap();
        assert_eq!(
            order_result.filled_shares, 50,
            "Should report pre-disconnect fill quantity"
        );
        assert_eq!(order_result.status, OrderOutcome::PartialFill);
    }

    #[test]
    fn test_reconcile_partial_fill_position_not_found() {
        // Test reconciliation when position is not found after disconnect
        let order_id = 12345;
        let symbol = nanobook::Symbol::try_new("AAPL").unwrap();
        let pre_disconnect_filled = 50;
        let expected_total = 100;
        let side = BrokerSide::Buy;

        // No positions found
        let positions: Vec<Position> = vec![];

        let result = reconcile_partial_fill(
            order_id,
            symbol,
            pre_disconnect_filled,
            expected_total,
            0,
            &positions,
            side,
        );

        assert!(result.is_ok());
        let order_result = result.unwrap();
        assert_eq!(
            order_result.filled_shares, 50,
            "Should report pre-disconnect fill quantity"
        );
        assert_eq!(order_result.status, OrderOutcome::PartialFill);
    }

    #[test]
    fn test_reconcile_partial_fill_nothing_filled_and_flat_position_is_failed() {
        // Nothing filled before the disconnect and the account is still flat
        // after it: the order did not fill, so it is Failed, not a 0-share
        // PartialFill.
        let symbol = nanobook::Symbol::try_new("AAPL").unwrap();
        let positions = vec![Position {
            symbol,
            quantity: 0,
            avg_cost_cents: 0,
            market_value_cents: 0,
            unrealized_pnl_cents: 0,
        }];

        let result =
            reconcile_partial_fill(1, symbol, 0, 100, 0, &positions, BrokerSide::Buy).unwrap();

        assert_eq!(result.order_id, 1);
        assert_eq!(result.filled_shares, 0);
        assert_eq!(result.status, OrderOutcome::Failed);
    }

    #[test]
    fn test_reconcile_partial_fill_nothing_filled_and_no_position_is_failed() {
        let symbol = nanobook::Symbol::try_new("AAPL").unwrap();

        let result = reconcile_partial_fill(1, symbol, 0, 100, 0, &[], BrokerSide::Buy).unwrap();

        assert_eq!(result.order_id, 1);
        assert_eq!(result.filled_shares, 0);
        assert_eq!(result.status, OrderOutcome::Failed);
    }

    #[test]
    fn test_reconcile_partial_fill_sell_order() {
        // Test reconciliation for sell orders (negative positions)
        let order_id = 12345;
        let symbol = nanobook::Symbol::try_new("AAPL").unwrap();
        let pre_disconnect_filled = 50;
        let expected_total = 100;
        let side = BrokerSide::Sell;

        // Sell order: negative position indicates short
        let positions = vec![Position {
            symbol,
            quantity: -75, // 75 shares sold (25 additional during disconnect)
            avg_cost_cents: 15000,
            market_value_cents: -1125000,
            unrealized_pnl_cents: 0,
        }];

        let result = reconcile_partial_fill(
            order_id,
            symbol,
            pre_disconnect_filled,
            expected_total,
            0,
            &positions,
            side,
        );

        assert!(result.is_ok());
        let order_result = result.unwrap();
        assert_eq!(
            order_result.filled_shares, 75,
            "Should detect additional 25 shares sold"
        );
        assert_eq!(order_result.status, OrderOutcome::PartialFill);
    }

    fn position(quantity: i64) -> Vec<Position> {
        vec![Position {
            symbol: nanobook::Symbol::try_new("AAPL").unwrap(),
            quantity,
            avg_cost_cents: 15000,
            market_value_cents: quantity * 15000,
            unrealized_pnl_cents: 0,
        }]
    }

    #[test]
    fn test_reconcile_buy_against_a_short_position_is_not_a_fill() {
        // A short of 75 is on the other side of a buy order: no shares of this
        // order were filled. The old absolute comparison reported 75 filled.
        let symbol = nanobook::Symbol::try_new("AAPL").unwrap();
        let result =
            reconcile_partial_fill(1, symbol, 0, 100, 0, &position(-75), BrokerSide::Buy).unwrap();
        assert_eq!(result.filled_shares, 0);
        assert_eq!(result.status, OrderOutcome::Failed);
    }

    #[test]
    fn test_reconcile_buy_counts_only_the_change_since_the_baseline() {
        // 75 shares were held before the order. The position is still 75 after
        // the reconnect, so none of the order's shares filled. The old code
        // compared the position itself (75) against the filled quantity and
        // reported 75 shares filled.
        let symbol = nanobook::Symbol::try_new("AAPL").unwrap();
        let result =
            reconcile_partial_fill(1, symbol, 0, 100, 75, &position(75), BrokerSide::Buy).unwrap();
        assert_eq!(result.filled_shares, 0);
        assert_eq!(result.status, OrderOutcome::Failed);

        // 25 further shares filled during the disconnect: 100 - 75.
        let result =
            reconcile_partial_fill(1, symbol, 0, 100, 75, &position(100), BrokerSide::Buy).unwrap();
        assert_eq!(result.filled_shares, 25);
        assert_eq!(result.status, OrderOutcome::PartialFill);
    }

    #[test]
    fn test_reconcile_counts_a_position_missing_from_the_list_as_flat() {
        // 75 shares were held before a sell of 100. After the reconnect the
        // symbol is not in the list at all: the position was sold down to flat,
        // 75 shares of this order filled. Reporting "not found" would give 0.
        let symbol = nanobook::Symbol::try_new("AAPL").unwrap();
        let result = reconcile_partial_fill(1, symbol, 0, 100, 75, &[], BrokerSide::Sell).unwrap();
        assert_eq!(result.filled_shares, 75);
        assert_eq!(result.status, OrderOutcome::PartialFill);

        // A short of 30 covered by a buy of 30 (flat): 30 filled.
        let result = reconcile_partial_fill(1, symbol, 0, 30, -30, &[], BrokerSide::Buy).unwrap();
        assert_eq!(result.filled_shares, 30);
        assert_eq!(result.status, OrderOutcome::Filled);
    }

    #[test]
    fn test_reconcile_sell_counts_only_the_change_since_the_baseline() {
        // A short of 30 was held before the sell order; 20 more were sold.
        let symbol = nanobook::Symbol::try_new("AAPL").unwrap();
        let result =
            reconcile_partial_fill(1, symbol, 5, 100, -30, &position(-50), BrokerSide::Sell)
                .unwrap();
        assert_eq!(result.filled_shares, 20);
        assert_eq!(result.status, OrderOutcome::PartialFill);
    }

    #[test]
    fn test_reconcile_sell_against_a_long_position_is_not_a_fill() {
        let symbol = nanobook::Symbol::try_new("AAPL").unwrap();
        let result =
            reconcile_partial_fill(1, symbol, 50, 100, 0, &position(75), BrokerSide::Sell).unwrap();
        assert_eq!(result.filled_shares, 50);
        assert_eq!(result.status, OrderOutcome::PartialFill);
    }

    #[test]
    fn test_order_data_status_carries_the_contract_symbol() {
        let data = OrderData {
            order_id: 5,
            contract: Contract {
                symbol: ibapi::contracts::Symbol::new("AAPL"),
                ..Contract::default()
            },
            order: Order {
                total_quantity: 100.0,
                ..Order::default()
            },
            ..OrderData::default()
        };

        let status = broker_order_status_from_order_data(&data).unwrap();

        assert_eq!(status.id, OrderId(5));
        assert_eq!(status.symbol, Some(nanobook::Symbol::new("AAPL")));
        assert_eq!(status.remaining_quantity, 100);

        // A symbol that `Symbol` cannot hold (over 8 bytes) is left out.
        let long = OrderData {
            contract: Contract {
                symbol: ibapi::contracts::Symbol::new("ABCDEFGHIJ"),
                ..Contract::default()
            },
            ..OrderData::default()
        };
        assert_eq!(
            broker_order_status_from_order_data(&long).unwrap().symbol,
            None
        );
    }

    #[test]
    fn test_connection_lost_error_variant() {
        // Test that ConnectionLost error variant works correctly
        let error = BrokerError::ConnectionLost {
            order_id: 12345,
            filled_quantity: 50,
        };

        let error_string = error.to_string();
        assert!(error_string.contains("connection lost"));
        assert!(error_string.contains("12345"));
        assert!(error_string.contains("50"));
    }

    // ---- build_limit_order ---------------------------------------------

    #[test]
    fn limit_order_carries_price_quantity_and_client_order_id() {
        let cid = ClientOrderId::new("cid-1").unwrap();

        let order = build_limit_order(BrokerSide::Buy, 100, 18_550, Some(&cid));

        assert_eq!(order.order_type, "LMT");
        assert!(matches!(order.action, IbAction::Buy));
        assert_eq!(order.total_quantity, 100.0);
        assert_eq!(order.limit_price, Some(185.5));
        assert_eq!(order.order_ref, "cid-1");
    }

    #[test]
    fn limit_order_sell_without_client_order_id() {
        let order = build_limit_order(BrokerSide::Sell, 7, 100_00, None);

        assert!(matches!(order.action, IbAction::Sell));
        assert_eq!(order.total_quantity, 7.0);
        assert_eq!(order.limit_price, Some(100.0));
        assert!(order.order_ref.is_empty());
    }
}

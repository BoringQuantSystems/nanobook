//! Orders without a known end, and the person who settles them.
//!
//! An order that was sent, or about to be sent, stays unknown until the log says
//! how it ended. That the broker does not list it proves nothing: it can still be
//! on its way, and a broker lists only the orders of the current day. A new run
//! would plan the same trade again, so it stops. Recovery asks the broker for the
//! end of the order. When the broker has no answer, only a person can tell.

use std::path::Path;

use crate::audit::{self, AuditLog};
use crate::config::Config;
use crate::error::{Error, Result};
use crate::kill::{DanglingOrder, verify_no_dangling_orders};

/// The orders of `account` without a known end in the log. No log has none.
///
/// # Errors
///
/// An error when the log cannot be read: each of its lines could be an order.
pub fn orders_without_an_end(audit_path: &Path, account: &str) -> Result<Vec<DanglingOrder>> {
    if !audit_path.try_exists()? {
        return Ok(Vec::new());
    }
    let mut orders = verify_no_dangling_orders(audit_path)?;
    orders.retain(|order| audit::same_account(order.account.as_deref(), Some(account)));
    Ok(orders)
}

/// Stop when an order of `account` has no known end.
pub(crate) fn refuse_orders_without_an_end(audit_path: &Path, account: &str) -> Result<()> {
    let orders = orders_without_an_end(audit_path, account)?;
    if orders.is_empty() {
        return Ok(());
    }
    let orders: Vec<String> = orders.iter().map(DanglingOrder::to_string).collect();
    Err(Error::Order(format!(
        "the log does not say how these orders of an earlier run ended: {}. Each of them can \
         still be live or arrive late, so a new run could send the same trade twice. Run \
         `rebalancer recover`, which asks the broker. If it cannot tell, look in the broker's \
         own interface, then run `rebalancer settle`",
        orders.join("; ")
    )))
}

/// Ask a person about each order without a known end.
///
/// `is_over` gets one order at a time. For each `true`, the log gets an
/// `order_settled` event, which counts for that order only. The broker is not
/// asked: the next run reads its open orders before it plans.
///
/// The caller holds the PID file, so that no run adds orders meanwhile.
///
/// # Errors
///
/// [`Error::Aborted`] when an order is left without an end.
pub fn settle_orders(
    config: &Config,
    is_over: &mut dyn FnMut(&DanglingOrder) -> Result<bool>,
) -> Result<()> {
    let path = config.audit_path();
    let orders = orders_without_an_end(&path, &config.account.id)?;
    if orders.is_empty() {
        println!("The log has no order without a known end.");
        return Ok(());
    }
    let mut audit = AuditLog::open_in(&path, path.parent().unwrap_or(Path::new(".")))?;
    let mut left = 0;
    for order in &orders {
        if is_over(order)? {
            audit::log_order_settled(&mut audit, &config.account.id, order)?;
            println!("Settled: {order}");
        } else {
            left += 1;
        }
    }
    if left == 0 {
        Ok(())
    } else {
        Err(Error::Aborted(format!(
            "{left} of {} orders still have no known end. No run starts before that",
            orders.len()
        )))
    }
}

//! Orders without a known end, and the person who settles them.
//!
//! An order that was sent, or about to be sent, stays unknown until the log says
//! how it ended. That the broker does not list it proves nothing: it can still be
//! on its way, and a broker lists only the orders of the current day. A new run
//! would plan the same trade again, so it stops. Recovery asks the broker for the
//! end of the order. When the broker has no answer, only a person can tell.

use std::path::Path;

use serde_json::Value;
use time::OffsetDateTime;

use crate::audit::{self, AuditLog};
use crate::config::{AccountConfig, Config, redacted_id};
use crate::error::{Error, Result};
use crate::kill::{DanglingOrder, verify_no_dangling_orders};

/// An order as the log announced it, for the comparison with a [`Settlement`].
pub(crate) struct SentOrder<'a> {
    pub symbol: &'a str,
    pub client_order_id: Option<&'a str>,
    pub ibkr_id: i32,
    pub shares: i64,
    /// `None` when the log has no readable time.
    pub sent_at: Option<OffsetDateTime>,
}

/// The one order that an `order_settled` event names.
pub(crate) struct Settlement<'a> {
    event: &'a Value,
    sent_at: Option<OffsetDateTime>,
}

impl<'a> Settlement<'a> {
    pub fn read(event: &'a Value) -> Self {
        let sent_at = event["sent_at"].as_str();
        Self {
            event,
            sent_at: sent_at.and_then(|text| crate::timestamp::parse(text).ok()),
        }
    }

    /// Which of `orders` is meant: its index. `None` when none of them is, or when
    /// nobody can tell.
    ///
    /// Two runs for one target use the same id, so the time tells their orders
    /// apart. When one of the two times cannot be read, the rest decides, but only
    /// if a single order fits.
    pub fn find<'o>(&self, orders: impl Iterator<Item = SentOrder<'o>>) -> Option<usize> {
        let mut without_time = Vec::new();
        for (index, order) in orders.enumerate() {
            if !self.names(&order) {
                continue;
            }
            match self.sent_at.zip(order.sent_at) {
                Some((settled, sent)) if settled == sent => return Some(index),
                Some(_) => {}
                None => without_time.push(index),
            }
        }
        match without_time[..] {
            [only] => Some(only),
            _ => None,
        }
    }

    fn names(&self, order: &SentOrder<'_>) -> bool {
        let id = self.event["client_order_id"].as_str();
        self.event["symbol"].as_str() == Some(order.symbol)
            && id == order.client_order_id
            // Only these are left to tell orders without an id apart.
            && (id.is_some()
                || (self.event["ibkr_id"] == order.ibkr_id
                    && self.event["shares"] == order.shares))
    }
}

/// The orders of `account` without a known end in the log. No log has none.
///
/// # Errors
///
/// An error when the log cannot be read: each of its lines could be an order.
pub fn orders_without_an_end(audit_path: &Path, account: &str) -> Result<Vec<DanglingOrder>> {
    // Without this, a log can look missing here and be there for `AuditLog::open`.
    let audit_path = audit::canonicalize_as_far_as_possible(audit_path)?;
    if !audit_path.try_exists()? {
        return Ok(Vec::new());
    }
    let mut orders = verify_no_dangling_orders(&audit_path)?;
    orders.retain(|order| audit::same_account(order.account.as_deref(), Some(account)));
    Ok(orders)
}

/// Stop when an order of `account` has no known end.
pub(crate) fn refuse_orders_without_an_end(
    audit_path: &Path,
    account: &AccountConfig,
) -> Result<()> {
    let orders = orders_without_an_end(audit_path, &account.id)?;
    if orders.is_empty() {
        return Ok(());
    }
    let orders: Vec<String> = orders.iter().map(DanglingOrder::to_string).collect();
    Err(Error::Order(format!(
        "the log does not say how these orders of account {} ended: {}. Each of them can \
         still be live or arrive late, so a new run could send the same trade twice. Run \
         `rebalancer recover`, which asks the broker in a build with the feature \
         `write_ahead_logging`. If it cannot tell, look in the broker's own interface, then \
         run `rebalancer settle`",
        redacted_id(account),
        orders.join("; ")
    )))
}

/// Ask a person about each order without a known end.
///
/// `is_over` gets one order at a time. For each `true`, the log gets an
/// `order_settled` event, which counts for that order only. The broker is not
/// asked: the next run reads its open orders before it plans.
///
/// The caller holds the PID file, so that no run adds orders meanwhile. The log must
/// be under `workdir`, as for a run.
///
/// # Errors
///
/// [`Error::Aborted`] when an order is left without an end, and
/// [`Error::AuditPathOutsideWorkdir`] before the log is read.
pub fn settle_orders(
    config: &Config,
    workdir: &Path,
    is_over: &mut dyn FnMut(&DanglingOrder) -> Result<bool>,
) -> Result<()> {
    let path = crate::execution::resolve_audit_path(config, workdir)?;
    audit::validate_audit_path(&path, workdir)?;
    let orders = orders_without_an_end(&path, &config.account.id)?;
    if orders.is_empty() {
        println!("The log has no order without a known end.");
        return Ok(());
    }
    let mut audit = AuditLog::open_in(&path, workdir)?;
    for order in &orders {
        if is_over(order)? {
            audit::log_order_settled(&mut audit, &config.account.id, order)?;
            println!("Logged as over: {order}");
        }
    }
    // Only the log counts, not the number of answers.
    let left = orders_without_an_end(&path, &config.account.id)?.len();
    if left == 0 {
        Ok(())
    } else {
        Err(Error::Aborted(format!(
            "{left} of {} orders still have no known end. No run starts before that",
            orders.len()
        )))
    }
}

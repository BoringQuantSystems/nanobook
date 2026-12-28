//! State of one IBKR order, and the loop that waits for its end.
//!
//! [`OrderTracker`] folds broker reports into one state. It is idempotent: a
//! repeated report changes nothing, so TWS duplicates need no cache.
//!
//! [`wait_for_end`] drives one order. Its rules:
//!
//! - An order is final only when the broker says so. A text match, an elapsed
//!   timer or a sent cancel request is never proof.
//! - The timeout does not need an incoming event.
//! - A timeout, a stop request or `Inactive` sends a cancel. The loop then
//!   waits up to [`CANCEL_CONFIRM`] for the final report.
//! - If the final state stays unknown, the result is
//!   [`BrokerError::OrderUnconfirmed`] or [`BrokerError::ConnectionLost`]. In
//!   both cases the order may still be live.

use std::collections::HashMap;
use std::time::Duration;

use log::{debug, warn};

use super::orders::OrderOutcome;
use crate::error::BrokerError;
use crate::types::OrderState;

/// Longest wait for one event. Limits how late a timeout or a stop request is seen.
const TICK: Duration = Duration::from_millis(100);

/// Time the broker has to confirm the final state after the first cancel request.
pub(super) const CANCEL_CONFIRM: Duration = Duration::from_secs(10);

/// Time between two cancel requests for the same order.
const CANCEL_REPEAT: Duration = Duration::from_secs(3);

/// Time to collect late fills and commissions after the final report.
const SETTLE: Duration = Duration::from_secs(2);

/// Share quantities closer than this are equal.
const QTY_EPS: f64 = 1e-6;
/// The error of an average that was computed in another order.
const PRICE_EPS: f64 = 1e-6;

/// One broker report about one order.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum OrderEvent {
    Status {
        status: String,
        filled: f64,
        avg_price: f64,
    },
    Execution {
        id: String,
        shares: f64,
        price: f64,
    },
    /// Commission of an execution. It may belong to another order.
    Commission {
        execution_id: String,
        amount: f64,
    },
    /// An error or notice that the broker sent for this order id.
    Notice {
        code: i32,
        message: String,
    },
}

/// Result of one look at the broker connection.
pub(super) enum Poll {
    Event(OrderEvent),
    Idle,
    /// The connection is gone, so later reports are not reliable.
    Lost(String),
}

/// What [`wait_for_end`] needs from the outside. Tests use a script.
pub(super) trait OrderWire {
    /// Wait at most `wait` for the next event.
    fn poll(&mut self, wait: Duration) -> Poll;
    /// Send a cancel request. `Ok` means sent, not cancelled.
    fn cancel(&mut self) -> Result<(), BrokerError>;
    /// Time since the order was sent.
    fn elapsed(&self) -> Duration;
    fn stop_requested(&self) -> bool;
}

/// How the broker says an order ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum OrderEnd {
    Filled,
    Cancelled,
    Rejected(String),
}

#[derive(Debug, Clone)]
struct Fill {
    /// Full execution id, with the correction number after the last period.
    id: String,
    shares: f64,
    price: f64,
}

/// State of one order, built from broker reports.
#[derive(Debug, Clone)]
pub(super) struct OrderTracker {
    total: f64,
    status: Option<String>,
    status_filled: f64,
    status_avg_price: f64,
    /// Fills by execution id without the correction number.
    fills: HashMap<String, Fill>,
    /// The highest filled quantity of all status reports.
    status_peak: f64,
    /// The shares that corrections took away. A status can be this much below
    /// `status_peak`. A lower one is an old message.
    corrected_down: f64,
    /// The broker corrected an execution.
    is_corrected: bool,
    /// A correction came while the status counted shares without an execution.
    is_status_doubtful: bool,
    /// The shares and the average price in the last final status.
    final_figures: Option<(f64, f64)>,
    /// The shares that a status was too low by. It is an old message, or the
    /// report of a correction that takes them away is on its way. The final
    /// status tells.
    unexplained_drop: f64,
    /// The shares and the average price of the highest status that was too low.
    /// It counts once a correction explains it.
    doubted: Option<(f64, f64)>,
    /// The shares in the last status, final or not.
    last_status: f64,
    /// A status named fewer shares than the executions. It is old, or a
    /// correction is on its way. Only the final status tells.
    is_denied: bool,
    /// `status_filled` is a status plus a later correction. No status named it.
    is_status_estimated: bool,
    /// The broker held the order as `Inactive` before a definitive refusal.
    was_held: bool,
    commissions: HashMap<String, f64>,
    rejected: Option<Rejection>,
    cancel_confirmed: bool,
    /// The broker does not know this order id.
    not_found: bool,
}

#[derive(Debug, Clone)]
struct Rejection {
    reason: String,
    /// Code 201 ends an order. The other codes only refuse an order that the
    /// broker has not accepted.
    definitive: bool,
}

/// Codes that refuse a new order before it is sent to the market: 103
/// duplicate order id, 109 and 110 price limits and price variation, 200 no
/// such contract, 203 not allowed for the account, 320 and 321 bad request.
fn refuses_new_order(code: i32) -> bool {
    matches!(code, 103 | 109 | 110 | 200 | 203 | 320 | 321)
}

fn is_terminal_status(status: &str) -> bool {
    matches!(status, "Filled" | "Cancelled" | "ApiCancelled")
}

/// Split "0000e0d5.1.01" into the execution and its correction number.
fn split_execution_id(id: &str) -> (&str, u32) {
    match id.rsplit_once('.') {
        Some((base, revision)) => match revision.parse() {
            Ok(n) => (base, n),
            Err(_) => (id, 0),
        },
        None => (id, 0),
    }
}

impl OrderTracker {
    pub(super) fn new(total: f64) -> Self {
        Self {
            total,
            status: None,
            status_filled: 0.0,
            status_avg_price: 0.0,
            fills: HashMap::new(),
            status_peak: 0.0,
            corrected_down: 0.0,
            is_corrected: false,
            is_status_doubtful: false,
            unexplained_drop: 0.0,
            doubted: None,
            last_status: 0.0,
            is_denied: false,
            is_status_estimated: false,
            was_held: false,
            final_figures: None,
            commissions: HashMap::new(),
            rejected: None,
            cancel_confirmed: false,
            not_found: false,
        }
    }

    pub(super) fn apply(&mut self, event: &OrderEvent) {
        match event {
            OrderEvent::Status {
                status,
                filled,
                avg_price,
            } => {
                self.was_held |= status == "Inactive" && !self.is_refused();
                let is_final = self.is_final(status);
                // A final status stays. A late "Submitted" cannot revive the order.
                if !self.has_final_status() {
                    if status != "Inactive" && !is_final {
                        self.overrule_refusal();
                    }
                    self.status = Some(status.clone());
                }
                // The filled quantity is cumulative. It goes down only when the
                // broker corrects an execution.
                let lowest = self.status_peak - self.corrected_down;
                let allowed = *filled >= self.status_filled || *filled + QTY_EPS >= lowest;
                if filled.is_finite() {
                    self.last_status = *filled;
                    self.is_denied |= self.executed() > filled + QTY_EPS;
                }
                if is_final && filled.is_finite() {
                    let is_repeat = !self.is_corrected
                        && self.final_figures.is_some_and(|(known, _)| known > *filled);
                    if !is_repeat {
                        self.final_figures = Some((*filled, *avg_price));
                    }
                }
                if self.final_figures.is_some() {
                    self.unexplained_drop = 0.0;
                } else if !allowed && filled.is_finite() {
                    self.unexplained_drop = self.unexplained_drop.max(lowest - filled);
                    if self.doubted.is_none_or(|(known, _)| known <= *filled) {
                        self.doubted = Some((*filled, *avg_price));
                    }
                }
                if filled.is_finite() && allowed {
                    self.is_status_doubtful = false;
                    self.is_status_estimated = false;
                    self.doubted = None;
                    self.status_filled = *filled;
                    self.status_peak = self.status_peak.max(*filled);
                    if avg_price.is_finite() && *avg_price > 0.0 {
                        self.status_avg_price = *avg_price;
                    }
                }
            }
            OrderEvent::Execution { id, shares, price } => {
                let (base, revision) = split_execution_id(id);
                let newer = self
                    .fills
                    .get(base)
                    .is_none_or(|known| revision >= split_execution_id(&known.id).1);
                if newer && shares.is_finite() && price.is_finite() {
                    self.overrule_refusal();
                    let executed = self.executed();
                    let gap = self.status_filled - executed;
                    let earlier = self.fills.insert(
                        base.to_string(),
                        Fill {
                            id: id.clone(),
                            shares: *shares,
                            price: *price,
                        },
                    );
                    if let Some(earlier) = earlier
                        && (earlier.shares != *shares || earlier.price != *price)
                    {
                        self.is_corrected = true;
                        let drop = (earlier.shares - shares).max(0.0);
                        self.corrected_down += drop;
                        self.unexplained_drop -= drop;
                        // The last status still counts the first version, unless
                        // it already agrees with the new one.
                        let agrees = (self.status_filled - self.executed()).abs() < QTY_EPS;
                        // Is a gap another fill, or this correction? Only the
                        // next status can tell. Until then, the lower number
                        // counts.
                        let is_doubtful = gap > QTY_EPS;
                        self.is_status_doubtful |= is_doubtful && !agrees;
                        let is_lower = *shares <= earlier.shares;
                        if gap > -QTY_EPS && !agrees && (is_lower || !is_doubtful) {
                            self.status_filled =
                                (self.status_filled + shares - earlier.shares).max(0.0);
                            self.status_peak = self.status_peak.max(self.status_filled);
                            self.status_avg_price = 0.0;
                            self.is_status_estimated = true;
                        }
                        self.trust_an_explained_status();
                    }
                    // A status that waits for a fill names the sum with it.
                    let is_passed = executed + QTY_EPS < self.last_status;
                    self.is_denied |= is_passed && self.executed() > self.last_status + QTY_EPS;
                }
            }
            OrderEvent::Commission {
                execution_id,
                amount,
            } => {
                // TWS sends f64::MAX for "not known yet".
                if amount.is_finite() && amount.abs() < 1e300 {
                    self.commissions.insert(execution_id.clone(), *amount);
                }
            }
            OrderEvent::Notice { code, message } => match code {
                201 => {
                    self.rejected = Some(Rejection {
                        reason: message.clone(),
                        definitive: true,
                    });
                }
                202 => self.cancel_confirmed = true,
                // "Can't find order" and "order to cancel not found".
                135 | 10147 => self.not_found = true,
                code if refuses_new_order(*code) && !self.was_accepted() && !self.is_refused() => {
                    self.rejected = Some(Rejection {
                        reason: format!("[{code}] {message}"),
                        definitive: false,
                    });
                }
                _ => {}
            },
        }
    }

    /// A status that looked too low counts when the corrections explain it and
    /// the number in use does not fit the executions.
    fn trust_an_explained_status(&mut self) {
        let lowest = self.status_peak - self.corrected_down;
        let fits = (self.status_filled - self.executed()).abs() < QTY_EPS;
        if let Some((filled, avg_price)) = self.doubted
            && !fits
            && filled + QTY_EPS >= lowest
            && filled < self.status_filled
        {
            self.status_filled = filled;
            self.status_avg_price = avg_price;
            self.is_status_estimated = false;
            self.doubted = None;
        }
    }

    /// The broker works on the order after all. Code 201 stays.
    fn overrule_refusal(&mut self) {
        self.rejected = self.rejected.take().filter(|r| r.definitive);
    }

    /// True once the broker reported any state or fill of the order.
    fn was_accepted(&self) -> bool {
        self.status.is_some() || !self.fills.is_empty()
    }

    fn executed(&self) -> f64 {
        self.fills.values().map(|f| f.shares).sum()
    }

    /// The shares and the average price that the broker named. The final status
    /// is newer than every other one. Those can count a fill that was corrected
    /// before its execution report arrived.
    fn named(&self) -> (f64, f64) {
        self.final_figures
            .unwrap_or((self.status_filled, self.status_avg_price))
    }

    /// Filled shares: the larger of the status report and the execution reports.
    pub(super) fn filled(&self) -> f64 {
        self.named().0.max(self.executed())
    }

    pub(super) fn avg_price(&self) -> f64 {
        let executed = self.executed();
        let (named, price) = self.named();
        let has_price = price.is_finite() && price > 0.0;
        // The execution reports are exact, and a correction reaches them first.
        // The average of a status counts only when it covers more shares.
        if executed > 0.0 && !(has_price && named > executed + QTY_EPS) {
            return self.fills.values().map(|f| f.shares * f.price).sum::<f64>() / executed;
        }
        if has_price {
            price
        } else {
            self.status_avg_price
        }
    }

    /// True when the execution of this commission belongs to this order.
    pub(super) fn has_execution(&self, execution_id: &str) -> bool {
        self.fills.contains_key(split_execution_id(execution_id).0)
    }

    /// Sum of the commissions of the current fills.
    pub(super) fn commission(&self) -> f64 {
        self.fills
            .values()
            .filter_map(|f| self.commissions.get(&f.id))
            // `sum` of nothing is -0.0.
            .fold(0.0, |total, amount| total + amount)
    }

    /// True after code 201. A late repeat of another code does not change it.
    fn is_refused(&self) -> bool {
        self.rejected.as_ref().is_some_and(|r| r.definitive)
    }

    fn is_rejected(&self) -> bool {
        matches!(self.end(), Some(OrderEnd::Rejected(_)))
    }

    /// True for a status that names the shares at the end of the order. After a
    /// refusal, `Inactive` is the end too: IBKR sends its messages in order, and
    /// each status names the shares that filled so far. No document of IBKR
    /// promises that no fill is reported later. For an order that was held before
    /// the refusal, `Inactive` can be the old message of the hold.
    fn is_final(&self, status: &str) -> bool {
        is_terminal_status(status) || status == "Inactive" && !self.was_held
    }

    fn has_final_status(&self) -> bool {
        self.status.as_deref().is_some_and(|s| self.is_final(s))
    }

    fn is_inactive(&self) -> bool {
        self.status.as_deref() == Some("Inactive")
    }

    /// The final state, once the broker has reported one.
    pub(super) fn end(&self) -> Option<OrderEnd> {
        if self.total > 0.0 && self.filled() + QTY_EPS >= self.total {
            return Some(OrderEnd::Filled);
        }
        // IBKR can hold an inactive order after a first refusal, and still fill
        // it. Then only the answer to a cancel tells.
        if let Some(rejection) = &self.rejected
            && (rejection.definitive || self.not_found || !self.is_inactive())
        {
            return Some(OrderEnd::Rejected(rejection.reason.clone()));
        }
        match self.status.as_deref() {
            Some("Filled") => return Some(OrderEnd::Filled),
            Some("Cancelled" | "ApiCancelled") => return Some(OrderEnd::Cancelled),
            _ => {}
        }
        if self.cancel_confirmed {
            return Some(OrderEnd::Cancelled);
        }
        if self.not_found && !self.was_accepted() {
            return Some(OrderEnd::Rejected(
                "the broker never accepted the order".to_string(),
            ));
        }
        if self.not_found && self.is_inactive() {
            return Some(OrderEnd::Rejected("the order is inactive".to_string()));
        }
        None
    }

    /// True when every filled share has an execution and a commission report.
    pub(super) fn is_settled(&self) -> bool {
        !self.is_contradictory()
            && self.executed() + QTY_EPS >= self.named().0
            && !self.price_differs_from_the_end()
            && self
                .fills
                .values()
                .all(|f| self.commissions.contains_key(&f.id))
    }

    /// True when the final status names another average price than the
    /// executions: the correction of a price is on its way, or the status is
    /// older than one. IBKR can round the average to a cent.
    fn price_differs_from_the_end(&self) -> bool {
        self.final_figures.is_some_and(|(_, price)| {
            price > 0.0
                && !self.fills.is_empty()
                && (price - self.avg_price()).abs() > 0.005 + PRICE_EPS
        })
    }

    /// True when a commission can be for a fill that is not reported yet. It can
    /// also belong to another order.
    fn has_unknown_commission(&self) -> bool {
        self.commissions.keys().any(|id| !self.has_execution(id))
    }

    /// True when no report about the shares can be missing: a status named the
    /// full size or the end, or the broker refused the order at the start.
    pub(super) fn shares_are_final(&self) -> bool {
        match self.end() {
            Some(_) if self.is_contradictory() => false,
            None => false,
            Some(OrderEnd::Filled) => self.is_full_by_a_status(),
            Some(OrderEnd::Cancelled | OrderEnd::Rejected(_)) => self.has_final_status(),
        }
    }

    /// True when a status names the full size. The executions alone can hold a
    /// fill whose correction is on its way.
    fn is_full_by_a_status(&self) -> bool {
        let is_named = !self.is_status_estimated || self.final_figures.is_some();
        is_named && self.named().0 + QTY_EPS >= self.total
    }

    /// True when only a notice says that the order is over: code 202, or 201 for
    /// an accepted order. A notice names no shares, and an older status does not
    /// count the last fills, so a fill can still be on its way.
    fn is_over_without_status(&self) -> bool {
        match self.end() {
            Some(OrderEnd::Cancelled) => !self.has_final_status(),
            Some(OrderEnd::Rejected(_)) => {
                self.is_refused() && self.was_accepted() && !self.has_final_status()
            }
            Some(OrderEnd::Filled) | None => false,
        }
    }

    /// True when the reports cannot all be right, so another one must follow.
    fn is_contradictory(&self) -> bool {
        // The status is an old message, or it counts a new fill whose report is
        // missing.
        let status_is_above_a_correction = (self.corrected_down > 0.0 || self.is_status_doubtful)
            && self.named().0 > self.executed() + QTY_EPS;
        // The final status counts every fill. The executions can hold more only
        // while a correction is missing, and the shares of a status go down only
        // for a correction.
        let executed = self.executed();
        let differs_from_the_end = self.final_figures.is_some_and(|(end, _)| {
            let is_corrected = self.is_corrected || end + QTY_EPS < self.status_peak;
            executed > end + QTY_EPS || is_corrected && end > executed + QTY_EPS
        });
        // More than the whole order: a fill is corrected, and the report of the
        // correction is on its way.
        let is_too_much = self.total > 0.0 && self.filled() > self.total + QTY_EPS;
        status_is_above_a_correction
            || differs_from_the_end
            || is_too_much
            // The final status decides about the older ones.
            || self.final_figures.is_none() && self.is_denied
            || self.unexplained_drop > QTY_EPS
            || self.misses_a_correction()
    }

    /// True when a commission names a newer version of a known execution.
    fn misses_a_correction(&self) -> bool {
        self.commissions.keys().any(|id| {
            let (base, revision) = split_execution_id(id);
            self.fills
                .get(base)
                .is_some_and(|known| revision > split_execution_id(&known.id).1)
        })
    }

    /// State in the broker-neutral form. An order counts as open until its
    /// shares are final.
    pub(super) fn state(&self) -> OrderState {
        let open = match self.end() {
            Some(OrderEnd::Filled) => self.filled() + QTY_EPS < self.total,
            _ => self.is_over_without_status(),
        } || self.is_contradictory();
        match self.end().filter(|_| !open) {
            Some(OrderEnd::Filled) => OrderState::Filled,
            Some(OrderEnd::Cancelled) => OrderState::Cancelled,
            Some(OrderEnd::Rejected(_)) => OrderState::Rejected,
            None if self.is_inactive() => OrderState::Held,
            None if self.filled() > 0.0 => OrderState::PartiallyFilled,
            None if self.status.is_some() => OrderState::Submitted,
            None => OrderState::Pending,
        }
    }

    pub(super) fn total(&self) -> f64 {
        self.total
    }
}

/// Final figures of one order.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct OrderReport {
    pub(super) outcome: OrderOutcome,
    pub(super) filled: f64,
    pub(super) avg_price: f64,
    pub(super) commission: f64,
}

/// Wait until the broker reports the final state of an order.
///
/// # Errors
///
/// - [`BrokerError::OrderRejected`]: refused with nothing filled. Not live.
/// - [`BrokerError::ConnectionLost`]: the connection dropped. The order may be live.
/// - [`BrokerError::OrderUnconfirmed`]: no final report after a cancel. The
///   order may be live.
pub(super) fn wait_for_end(
    wire: &mut impl OrderWire,
    tracker: &mut OrderTracker,
    order_id: i32,
    timeout: Duration,
) -> Result<OrderReport, BrokerError> {
    follow(wire, tracker, order_id, timeout, None)
}

/// Send a cancel and wait until the broker reports the final state.
///
/// # Errors
///
/// Like [`wait_for_end`].
pub(super) fn cancel_and_wait(
    wire: &mut impl OrderWire,
    tracker: &mut OrderTracker,
    order_id: i32,
) -> Result<OrderReport, BrokerError> {
    request_cancel(wire, order_id);
    let now = wire.elapsed();
    let cancel = Some((now, now + CANCEL_REPEAT));
    follow(wire, tracker, order_id, Duration::ZERO, cancel)
}

/// `cancel` is the time of the first and of the next cancel request.
fn follow(
    wire: &mut impl OrderWire,
    tracker: &mut OrderTracker,
    order_id: i32,
    timeout: Duration,
    mut cancel: Option<(Duration, Duration)>,
) -> Result<OrderReport, BrokerError> {
    loop {
        if tracker.end().is_some() {
            let cancelled_at = cancel.map(|(first, _)| first);
            settle(wire, tracker, order_id, cancelled_at)?;
            if let Some(end) = tracker.end() {
                return finish(tracker, end, order_id);
            }
            // A live status overruled an early refusal: keep waiting.
        }

        let now = wire.elapsed();
        match cancel {
            Some((first, _)) if now >= first + CANCEL_CONFIRM => {
                return Err(BrokerError::OrderUnconfirmed {
                    order_id: u64::try_from(order_id).ok(),
                    filled_quantity: tracker.filled().round() as u64,
                    reason: format!(
                        "no final report within {} s of the cancel request (last status: {})",
                        CANCEL_CONFIRM.as_secs(),
                        tracker.status.as_deref().unwrap_or("none")
                    ),
                });
            }
            Some((first, next)) if now >= next => {
                request_cancel(wire, order_id);
                cancel = Some((first, now + CANCEL_REPEAT));
            }
            None => {
                let reason = if wire.stop_requested() {
                    Some("stop requested")
                } else if now >= timeout {
                    Some("timed out")
                } else if tracker.is_inactive() {
                    Some("inactive")
                } else {
                    None
                };
                if let Some(reason) = reason {
                    warn!("AUDIT: Cancel attempt for order {order_id}: {reason}");
                    request_cancel(wire, order_id);
                    cancel = Some((now, now + CANCEL_REPEAT));
                }
            }
            Some(_) => {}
        }

        step(wire, tracker, order_id)?;
    }
}

/// Read one event.
fn step(
    wire: &mut impl OrderWire,
    tracker: &mut OrderTracker,
    order_id: i32,
) -> Result<(), BrokerError> {
    match wire.poll(TICK) {
        Poll::Event(event) => {
            debug!("Order {order_id}: {event:?}");
            if let OrderEvent::Notice { code, message } = &event {
                warn!("Order {order_id} notice {code}: {message}");
            }
            tracker.apply(&event);
            Ok(())
        }
        Poll::Idle => Ok(()),
        Poll::Lost(reason) => {
            warn!(
                "AUDIT: Connection lost during order {order_id} execution (filled={}): {reason}",
                tracker.filled()
            );
            Err(BrokerError::ConnectionLost {
                order_id,
                filled_quantity: tracker.filled().round() as i64,
            })
        }
    }
}

fn request_cancel(wire: &mut impl OrderWire, order_id: i32) {
    if let Err(e) = wire.cancel() {
        warn!("AUDIT: Cancel request for order {order_id} was not sent: {e}");
    }
}

/// Collect the fills and commissions that follow the final report. The time to
/// wait for a status after a cancel counts from the first cancel request. Each
/// change of the end gives the late reports of that end their own time.
fn settle(
    wire: &mut impl OrderWire,
    tracker: &mut OrderTracker,
    order_id: i32,
    cancelled_at: Option<Duration>,
) -> Result<(), BrokerError> {
    let mut start = wire.elapsed();
    let limit = start + CANCEL_CONFIRM;
    let end_of = |tracker: &OrderTracker| {
        let has_final_status = tracker.final_figures.is_some();
        let is_contradictory = tracker.is_contradictory();
        // A fill or a correction that comes now has late reports of its own.
        (
            tracker.end(),
            tracker.executed(),
            tracker.avg_price(),
            is_contradictory,
            has_final_status,
        )
    };
    let mut last_end = end_of(tracker);
    loop {
        // The wait starts again when an order fills or ends after an early
        // refusal, when a fill or a correction changes the shares or the price, or
        // when the final status comes. The late reports of the real end are still to
        // come.
        let end = end_of(tracker);
        if end != last_end {
            last_end = end;
            start = wire.elapsed().min(limit);
        }
        let deadline = if tracker.is_over_without_status() && !tracker.is_rejected() {
            cancelled_at.map_or(limit, |first| first + CANCEL_CONFIRM)
        } else {
            start + SETTLE
        };
        if wire.elapsed() >= deadline {
            break;
        }
        let done = match tracker.end() {
            None => return Ok(()),
            // A refusal is followed by a final status that carries any fills.
            Some(OrderEnd::Rejected(_)) => {
                tracker.has_final_status()
                    && !tracker.has_unknown_commission()
                    && tracker.is_settled()
            }
            Some(OrderEnd::Cancelled) => tracker.has_final_status() && tracker.is_settled(),
            Some(OrderEnd::Filled) => tracker.is_full_by_a_status() && tracker.is_settled(),
        };
        if done {
            return Ok(());
        }
        match step(wire, tracker, order_id) {
            Ok(()) => {}
            // The end and the shares are known; only late commissions are missing.
            Err(BrokerError::ConnectionLost { .. }) if tracker.shares_are_final() => {
                return Ok(());
            }
            Err(e) => return Err(e),
        }
    }
    if tracker.is_over_without_status() {
        return Err(BrokerError::OrderUnconfirmed {
            order_id: u64::try_from(order_id).ok(),
            filled_quantity: tracker.filled().round() as u64,
            reason: "a notice ended the order, but no later status names the filled shares".into(),
        });
    }
    Ok(())
}

fn finish(
    tracker: &OrderTracker,
    end: OrderEnd,
    order_id: i32,
) -> Result<OrderReport, BrokerError> {
    let filled = tracker.filled();
    if tracker.is_contradictory() {
        return Err(BrokerError::OrderUnconfirmed {
            order_id: u64::try_from(order_id).ok(),
            filled_quantity: filled.round() as u64,
            reason: format!(
                "the reports disagree: the last status names {} shares, the executions {}",
                tracker.last_status,
                tracker.executed()
            ),
        });
    }
    if tracker.price_differs_from_the_end() {
        return Err(BrokerError::OrderUnconfirmed {
            order_id: u64::try_from(order_id).ok(),
            filled_quantity: filled.round() as u64,
            reason: format!(
                "the reports disagree: the last status names the average price {}, the executions {}",
                tracker.named().1,
                tracker.avg_price()
            ),
        });
    }
    let outcome = match end {
        OrderEnd::Filled if filled + QTY_EPS >= tracker.total => OrderOutcome::Filled,
        OrderEnd::Filled => {
            return Err(BrokerError::OrderUnconfirmed {
                order_id: u64::try_from(order_id).ok(),
                filled_quantity: filled.round() as u64,
                reason: format!(
                    "status Filled, but only {filled} of {} shares are reported",
                    tracker.total
                ),
            });
        }
        _ if filled > 0.0 => OrderOutcome::PartialFill,
        OrderEnd::Cancelled => OrderOutcome::Cancelled,
        OrderEnd::Rejected(reason) => {
            return Err(BrokerError::OrderRejected {
                order_id: u64::try_from(order_id).ok(),
                reason,
            });
        }
    };
    Ok(OrderReport {
        outcome,
        filled,
        avg_price: tracker.avg_price(),
        commission: tracker.commission(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    /// A scripted connection with its own clock. An empty step is a quiet tick.
    struct Script {
        events: VecDeque<(Duration, Poll)>,
        /// Events that follow the first cancel request, relative to it.
        after_cancel: Vec<(Duration, Poll)>,
        cancels: Vec<Duration>,
        cancel_fails: bool,
        stop_at: Option<Duration>,
        now: Duration,
    }

    fn at(ms: u64) -> Duration {
        Duration::from_millis(ms)
    }

    fn script(events: Vec<(u64, Poll)>) -> Script {
        Script {
            events: events.into_iter().map(|(ms, p)| (at(ms), p)).collect(),
            after_cancel: Vec::new(),
            cancels: Vec::new(),
            cancel_fails: false,
            stop_at: None,
            now: Duration::ZERO,
        }
    }

    impl Script {
        fn on_cancel(mut self, events: Vec<(u64, Poll)>) -> Self {
            self.after_cancel = events.into_iter().map(|(ms, p)| (at(ms), p)).collect();
            self
        }

        fn run(&mut self, total: f64, timeout_ms: u64) -> Result<OrderReport, BrokerError> {
            wait_for_end(self, &mut OrderTracker::new(total), 7, at(timeout_ms))
        }
    }

    impl OrderWire for Script {
        fn poll(&mut self, wait: Duration) -> Poll {
            assert!(self.now < at(120_000), "the loop did not stop");
            match self.events.front() {
                Some((due, _)) if *due <= self.now + wait => {
                    let (due, event) = self.events.pop_front().unwrap();
                    self.now = self.now.max(due);
                    event
                }
                _ => {
                    self.now += wait;
                    Poll::Idle
                }
            }
        }

        fn cancel(&mut self) -> Result<(), BrokerError> {
            self.cancels.push(self.now);
            for (delay, event) in self.after_cancel.drain(..) {
                self.events.push_back((self.now + delay, event));
            }
            if self.cancel_fails {
                return Err(BrokerError::Connection("socket closed".into()));
            }
            Ok(())
        }

        fn elapsed(&self) -> Duration {
            self.now
        }

        fn stop_requested(&self) -> bool {
            self.stop_at.is_some_and(|t| self.now >= t)
        }
    }

    fn status(status: &str, filled: f64, avg_price: f64) -> Poll {
        Poll::Event(OrderEvent::Status {
            status: status.into(),
            filled,
            avg_price,
        })
    }

    fn exec(id: &str, shares: f64, price: f64) -> Poll {
        Poll::Event(OrderEvent::Execution {
            id: id.into(),
            shares,
            price,
        })
    }

    fn fee(id: &str, amount: f64) -> Poll {
        Poll::Event(OrderEvent::Commission {
            execution_id: id.into(),
            amount,
        })
    }

    fn notice(code: i32, message: &str) -> Poll {
        Poll::Event(OrderEvent::Notice {
            code,
            message: message.into(),
        })
    }

    fn unconfirmed(result: Result<OrderReport, BrokerError>) -> u64 {
        match result {
            Err(BrokerError::OrderUnconfirmed {
                order_id: Some(7),
                filled_quantity,
                ..
            }) => filled_quantity,
            other => panic!("expected OrderUnconfirmed, got {other:?}"),
        }
    }

    fn rejected(result: Result<OrderReport, BrokerError>) -> String {
        match result {
            Err(BrokerError::OrderRejected { reason, .. }) => reason,
            other => panic!("expected OrderRejected, got {other:?}"),
        }
    }

    #[test]
    fn a_full_fill_reports_price_and_the_sum_of_commissions() {
        let mut s = script(vec![
            (100, status("Submitted", 0.0, 0.0)),
            (200, exec("a.1.01", 40.0, 10.0)),
            (210, fee("a.1.01", 0.35)),
            (300, status("Submitted", 40.0, 10.0)),
            (400, exec("b.1.01", 60.0, 11.0)),
            (410, status("Filled", 100.0, 10.6)),
            (900, fee("b.1.01", 0.40)),
        ]);
        let report = s.run(100.0, 30_000).unwrap();

        assert_eq!(report.outcome, OrderOutcome::Filled);
        assert_eq!(report.filled, 100.0);
        assert_eq!(report.avg_price, 10.6);
        assert!((report.commission - 0.75).abs() < 1e-9);
        assert!(s.cancels.is_empty());
    }

    /// The executions name the full size while the correction of `a` is on its
    /// way. The wait for the last commission starts at the real end.
    #[test]
    fn a_full_fill_by_an_uncorrected_execution_does_not_shorten_the_wait() {
        let mut s = script(vec![
            (100, exec("a.1.01", 50.0, 10.0)),
            (100, fee("a.1.01", 0.5)),
            (200, status("Submitted", 50.0, 10.0)),
            (300, fee("a.1.02", 0.1)),
            (300, status("Submitted", 10.0, 10.0)),
            (400, exec("b.1.01", 50.0, 10.0)),
            (400, fee("b.1.01", 0.5)),
            (1_900, exec("c.1.01", 40.0, 10.0)),
            (1_900, status("Filled", 100.0, 10.0)),
            (1_950, exec("a.1.02", 10.0, 10.0)),
            (3_300, fee("c.1.01", 0.4)),
        ]);
        let report = s.run(100.0, 30_000).unwrap();
        assert_eq!(report.outcome, OrderOutcome::Filled);
        assert!((report.commission - 1.0).abs() < 1e-9, "{report:?}");
    }

    /// Before the correction of `a`, two executions make a full fill. The wait
    /// for the last execution starts at the final status.
    #[test]
    fn the_wait_starts_again_at_the_final_status() {
        let mut s = script(vec![
            (100, exec("a.1.01", 23.0, 10.0)),
            (100, status("Submitted", 23.0, 10.0)),
            (200, status("Submitted", 18.0, 10.0)),
            (400, exec("b.1.01", 77.0, 10.0)),
            (1_300, status("Filled", 100.0, 10.0)),
            (1_400, exec("a.1.02", 18.0, 10.0)),
            (2_800, exec("c.1.01", 5.0, 10.0)),
        ]);
        let report = s.run(100.0, 30_000).unwrap();
        assert_eq!(
            (report.outcome, report.filled),
            (OrderOutcome::Filled, 100.0)
        );
    }

    /// The notice of a cancel comes long before the status. The correction that
    /// the status counts already is a little later still.
    #[test]
    fn a_late_final_status_gives_its_corrections_their_time() {
        let shares = 40.0;
        for end in [4_000, 6_000, 9_800] {
            let mut s = script(vec![
                (100, exec("a.1.01", shares, 10.0)),
                (100, fee("a.1.01", 0.4)),
                (200, notice(202, "cancelled")),
                (end, status("Cancelled", shares, 11.0)),
                (end + 1_500, exec("a.1.02", shares, 11.0)),
                (end + 1_500, fee("a.1.02", 0.5)),
            ]);
            let report = s.run(100.0, 30_000).unwrap();
            assert_eq!((report.filled, report.avg_price), (shares, 11.0));
            assert_eq!(report.commission, 0.5);
        }
    }

    /// The order fills after the notice of the cancel. A status can still show
    /// that a correction is missing.
    #[test]
    fn a_full_fill_after_the_notice_of_a_cancel_waits_for_a_status() {
        let mut s = script(vec![
            (100, exec("a.1.01", 40.0, 10.0)),
            (200, notice(202, "cancelled")),
            (6_000, exec("b.1.01", 60.0, 10.0)),
            (7_000, status("Cancelled", 90.0, 10.0)),
            (7_500, exec("a.1.02", 30.0, 10.0)),
        ]);
        let report = s.run(100.0, 30_000).unwrap();
        assert_eq!(
            (report.outcome, report.filled),
            (OrderOutcome::PartialFill, 90.0)
        );
    }

    /// IBKR does not send a status for every fill. But a status with fewer
    /// shares, after the executions, can mean that a correction is missing.
    #[test]
    fn a_full_fill_by_executions_needs_no_status_but_no_status_may_deny_it() {
        let play = |events: Vec<(u64, Poll)>| {
            let mut all = vec![
                (50, status("Submitted", 0.0, 0.0)),
                (100, exec("a.1.01", 99.0, 10.0)),
                (100, fee("a.1.01", 0.9)),
                (250, exec("b.1.01", 1.0, 10.0)),
                (250, fee("b.1.01", 0.1)),
            ];
            all.extend(events);
            script(all).run(100.0, 30_000)
        };
        assert_eq!(play(vec![]).unwrap().outcome, OrderOutcome::Filled);
        let error = play(vec![(300, status("Submitted", 80.0, 10.0))]).unwrap_err();
        assert!(
            matches!(&error, BrokerError::OrderUnconfirmed { reason, .. }
                if reason.contains("names 80 shares, the executions 100")),
            "{error:?}"
        );
        // The status waits for a fill of 64, and one of 95 comes.
        let mut s = script(vec![
            (100, exec("a.1.01", 5.0, 10.0)),
            (200, status("Submitted", 69.0, 10.0)),
            (300, exec("b.1.01", 95.0, 10.0)),
        ]);
        assert!(s.run(100.0, 30_000).is_err());
        // An old status, and then the final one.
        let late = play(vec![
            (300, status("Submitted", 99.0, 10.0)),
            (400, status("Filled", 100.0, 10.0)),
        ]);
        assert_eq!(late.unwrap().outcome, OrderOutcome::Filled);
    }

    /// The correction of the price never comes. Which price is the old one?
    #[test]
    fn a_final_status_with_another_price_is_unconfirmed() {
        for (shares, last) in [(40.0, "Cancelled"), (100.0, "Filled")] {
            let play = |price: f64, more: Option<(u64, Poll)>| {
                let mut events = vec![
                    (100, exec("a.1.01", shares, 10.0)),
                    (100, fee("a.1.01", 0.4)),
                    (200, status(last, shares, price)),
                ];
                events.extend(more);
                script(events).run(100.0, 30_000)
            };
            let error = play(11.0, None).unwrap_err();
            assert!(
                matches!(&error, BrokerError::OrderUnconfirmed { filled_quantity, reason, .. }
                    if *filled_quantity == shares as u64 && reason.contains("price 11")),
                "{error:?}"
            );
            // The connection breaks before the correction.
            let lost = play(11.0, Some((300, Poll::Lost("closed".into()))));
            assert!(matches!(lost, Err(BrokerError::OrderUnconfirmed { .. })));
            // The correction comes, or the status is only rounded.
            let corrected = play(11.0, Some((900, exec("a.1.02", shares, 11.0))));
            assert_eq!(corrected.unwrap().avg_price, 11.0);
            assert_eq!(play(10.005, None).unwrap().avg_price, 10.0);
        }
    }

    #[test]
    fn a_missing_commission_does_not_hold_the_result_for_long() {
        let mut s = script(vec![
            (100, exec("a.1.01", 100.0, 10.0)),
            (100, status("Filled", 100.0, 10.0)),
        ]);
        assert_eq!(s.run(100.0, 30_000).unwrap().outcome, OrderOutcome::Filled);
        assert!(s.now <= at(100) + SETTLE + TICK);
    }

    #[test]
    fn a_quiet_order_times_out_without_any_event() {
        let mut s = script(vec![]).on_cancel(vec![(50, status("Cancelled", 0.0, 0.0))]);
        assert_eq!(
            s.run(100.0, 5_000).unwrap().outcome,
            OrderOutcome::Cancelled
        );
        assert_eq!(s.cancels, vec![at(5_000)]);
    }

    #[test]
    fn a_quiet_order_with_no_answer_to_the_cancel_is_unconfirmed() {
        let mut s = script(vec![(100, status("Submitted", 30.0, 10.0))]);
        assert_eq!(unconfirmed(s.run(100.0, 5_000)), 30);
        assert_eq!(s.now, at(5_000) + CANCEL_CONFIRM);
        assert_eq!(s.cancels.len(), 4, "the cancel is repeated");
    }

    #[test]
    fn a_cancel_that_cannot_be_sent_is_unconfirmed() {
        let mut s = script(vec![(100, status("Submitted", 0.0, 0.0))]);
        s.cancel_fails = true;
        assert_eq!(unconfirmed(s.run(100.0, 1_000)), 0);
    }

    #[test]
    fn fills_that_race_the_cancel_are_counted() {
        let mut s = script(vec![(100, status("Submitted", 30.0, 10.0))]).on_cancel(vec![
            (20, status("PendingCancel", 30.0, 10.0)),
            (40, status("Submitted", 55.0, 10.0)),
            (60, status("Cancelled", 55.0, 10.0)),
        ]);
        let report = s.run(100.0, 1_000).unwrap();
        assert_eq!(report.outcome, OrderOutcome::PartialFill);
        assert_eq!(report.filled, 55.0);
    }

    #[test]
    fn a_full_fill_that_beats_the_cancel_is_filled() {
        let mut s = script(vec![(100, status("Submitted", 0.0, 0.0))]).on_cancel(vec![
            (
                20,
                notice(10148, "order cannot be cancelled, state: Filled"),
            ),
            (40, status("Filled", 100.0, 10.0)),
        ]);
        let report = s.run(100.0, 1_000).unwrap();
        assert_eq!(report.outcome, OrderOutcome::Filled);
        assert_eq!(report.filled, 100.0);
    }

    #[test]
    fn cancel_reject_text_is_never_proof_of_a_fill() {
        for text in ["order not filled", "already filled", "completed"] {
            let mut s = script(vec![(100, status("Submitted", 10.0, 10.0))])
                .on_cancel(vec![(20, notice(161, text))]);
            assert_eq!(unconfirmed(s.run(100.0, 1_000)), 10, "{text}");
        }
    }

    #[test]
    fn a_pending_cancel_is_still_live() {
        let mut s = script(vec![(100, status("PendingCancel", 0.0, 0.0))]);
        assert_eq!(unconfirmed(s.run(100.0, 1_000)), 0);
    }

    #[test]
    fn cancelled_by_the_broker_ends_the_order() {
        for text in ["Cancelled", "ApiCancelled"] {
            let mut s = script(vec![(100, status(text, 0.0, 0.0))]);
            assert_eq!(
                s.run(100.0, 30_000).unwrap().outcome,
                OrderOutcome::Cancelled
            );
            assert!(s.cancels.is_empty());
        }
    }

    #[test]
    fn notice_202_without_a_status_is_unconfirmed() {
        let mut s = script(vec![(100, notice(202, "Order Canceled - reason:"))]);
        assert_eq!(unconfirmed(s.run(100.0, 30_000)), 0);
        assert!(s.now >= at(100) + CANCEL_CONFIRM);
    }

    #[test]
    fn a_late_cancel_notice_does_not_restart_the_wait() {
        let mut s = script(vec![(100, status("Submitted", 0.0, 0.0))])
            .on_cancel(vec![(9_900, notice(202, "Order Canceled"))]);
        assert_eq!(unconfirmed(s.run(100.0, 1_000)), 0);
        assert!(s.now <= s.cancels[0] + CANCEL_CONFIRM + TICK);
    }

    #[test]
    fn a_fill_long_after_a_bare_cancel_notice_counts() {
        let mut s = script(vec![
            (100, status("Submitted", 0.0, 0.0)),
            (200, notice(202, "Order Canceled")),
            (6_000, status("Cancelled", 30.0, 10.0)),
        ]);
        let report = s.run(100.0, 30_000).unwrap();
        assert_eq!(report.outcome, OrderOutcome::PartialFill);
        assert_eq!(report.filled, 30.0);
    }

    #[test]
    fn an_order_is_open_until_a_status_follows_the_cancel_notice() {
        let mut t = OrderTracker::new(100.0);
        let mut tell = |report: Poll| {
            if let Poll::Event(event) = report {
                t.apply(&event);
            }
            t.state()
        };
        tell(status("Submitted", 0.0, 0.0));
        let after_the_notice = tell(notice(202, "Order Canceled"));
        assert_eq!(after_the_notice, OrderState::Submitted);
        let after_the_status = tell(status("Cancelled", 0.0, 0.0));
        assert_eq!(after_the_status, OrderState::Cancelled);

        // "Filled" with a part of the shares: the other reports are missing.
        let mut t = OrderTracker::new(100.0);
        t.apply(&OrderEvent::Status {
            status: "Filled".into(),
            filled: 40.0,
            avg_price: 10.0,
        });
        assert_eq!(t.state(), OrderState::PartiallyFilled);
    }

    #[test]
    fn a_rejected_order_ends_at_once_with_the_reason() {
        let mut s = script(vec![
            (50, status("PendingSubmit", 0.0, 0.0)),
            (100, notice(201, "Order rejected - reason: margin")),
            (120, status("Inactive", 0.0, 0.0)),
        ]);
        assert!(rejected(s.run(100.0, 300_000)).contains("margin"));
        assert!(s.cancels.is_empty());
        assert!(s.now < at(1_000));
    }

    /// The status is older than the refusal, so a fill can be missing from it.
    #[test]
    fn a_refusal_of_a_held_order_needs_a_later_status() {
        let held = || {
            vec![
                (50, status("PendingSubmit", 0.0, 0.0)),
                (100, status("Inactive", 0.0, 0.0)),
                (500, notice(201, "Order rejected - reason: margin")),
            ]
        };
        let mut t = OrderTracker::new(100.0);
        for (_, event) in held() {
            let Poll::Event(event) = event else {
                unreachable!("an event")
            };
            t.apply(&event);
        }
        assert_eq!(t.state(), OrderState::Held);
        t.apply(&OrderEvent::Status {
            status: "Cancelled".into(),
            filled: 0.0,
            avg_price: 0.0,
        });
        assert_eq!(t.state(), OrderState::Rejected);

        // The fill comes after the end of the wait.
        let mut events = held();
        events.push((3_000, exec("a.1.01", 40.0, 10.0)));
        assert_eq!(unconfirmed(script(events).run(100.0, 300_000)), 0);

        let mut events = held();
        events.push((600, status("Cancelled", 0.0, 0.0)));
        let reason = rejected(script(events).run(100.0, 300_000));
        assert!(reason.contains("margin"));
    }

    /// `Inactive` after the refusal is the end. An older message cannot undo it.
    #[test]
    fn a_late_status_does_not_revive_a_refused_order() {
        // An old first refusal does not take the place of the last one either.
        let mut s = script(vec![
            (100, notice(110, "price")),
            (200, notice(201, "margin")),
            (300, notice(110, "price")),
            (300, exec("a.1.01", 1.0, 10.0)),
            (300, fee("a.1.01", 1.0)),
            (300, status("Inactive", 1.0, 10.0)),
        ]);
        assert_eq!(s.run(100.0, 300_000).unwrap().filled, 1.0);
        assert!(s.cancels.is_empty());

        for last in ["Inactive", "Cancelled"] {
            let mut s = script(vec![
                (100, fee("other.1.01", 5.0)),
                (200, notice(201, "margin")),
                (200, status(last, 0.0, 0.0)),
                (600, status("Submitted", 0.0, 0.0)),
            ]);
            assert!(rejected(s.run(100.0, 300_000)).contains("margin"), "{last}");
        }
    }

    #[test]
    fn a_reject_after_a_partial_fill_keeps_the_fill() {
        let mut s = script(vec![
            (50, status("Submitted", 25.0, 10.0)),
            (100, notice(201, "Order rejected")),
            (110, status("Cancelled", 25.0, 10.0)),
        ]);
        let report = s.run(100.0, 300_000).unwrap();
        assert_eq!(report.outcome, OrderOutcome::PartialFill);
        assert_eq!(report.filled, 25.0);
    }

    #[test]
    fn codes_that_refuse_a_new_order_end_it() {
        for code in [103, 109, 110, 200, 203, 320, 321] {
            let mut s = script(vec![(100, notice(code, "refused"))]);
            assert!(rejected(s.run(100.0, 300_000)).contains("refused"));
            assert!(s.now < at(5_000), "code {code}");
        }
    }

    #[test]
    fn a_live_status_overrules_an_early_refusal() {
        let mut s = script(vec![
            (100, notice(110, "price variation")),
            (200, status("Submitted", 0.0, 0.0)),
            (300, status("Filled", 100.0, 10.0)),
        ]);
        assert_eq!(s.run(100.0, 30_000).unwrap().outcome, OrderOutcome::Filled);
    }

    /// A fill proves that the order works, also before the first status.
    #[test]
    fn a_fill_overrules_an_early_refusal() {
        let refused_then_filled = || {
            vec![
                (100, notice(110, "price variation")),
                (200, exec("e1.01.01", 40.0, 10.0)),
            ]
        };
        let mut s =
            script(refused_then_filled()).on_cancel(vec![(20, status("Cancelled", 40.0, 10.0))]);
        let report = s.run(100.0, 30_000).unwrap();
        assert_eq!(report.outcome, OrderOutcome::PartialFill);
        assert_eq!((report.filled, s.cancels.len()), (40.0, 1));

        let mut s = script(refused_then_filled());
        assert_eq!(unconfirmed(s.run(100.0, 30_000)), 40);

        // Code 201 ends an order. What it filled before stays, once a status
        // confirms that it is all.
        let mut s = script(vec![
            (100, notice(201, "Order rejected")),
            (200, exec("e1.01.01", 40.0, 10.0)),
            (300, status("Cancelled", 40.0, 10.0)),
        ]);
        assert_eq!(s.run(100.0, 30_000).unwrap().filled, 40.0);
        assert!(s.cancels.is_empty());

        let mut s = script(vec![
            (100, notice(201, "Order rejected")),
            (200, exec("e1.01.01", 40.0, 10.0)),
        ]);
        assert_eq!(unconfirmed(s.run(100.0, 30_000)), 40);
    }

    #[test]
    fn a_refusal_code_for_a_live_order_does_not_end_it() {
        let mut s = script(vec![
            (100, status("Submitted", 0.0, 0.0)),
            (200, notice(110, "price variation")),
            (4_000, status("Filled", 100.0, 10.0)),
        ]);
        assert_eq!(s.run(100.0, 30_000).unwrap().outcome, OrderOutcome::Filled);
    }

    #[test]
    fn warnings_do_not_end_the_order() {
        let mut s = script(vec![
            (100, notice(399, "will not be placed until the open")),
            (200, notice(404, "locating shares")),
            (300, status("Filled", 100.0, 10.0)),
        ]);
        assert_eq!(s.run(100.0, 30_000).unwrap().outcome, OrderOutcome::Filled);
    }

    #[test]
    fn an_inactive_order_is_cancelled_and_then_rejected() {
        let mut s = script(vec![(100, status("Inactive", 0.0, 0.0))])
            .on_cancel(vec![(20, notice(10147, "not found"))]);
        assert!(rejected(s.run(100.0, 300_000)).contains("inactive"));
        assert_eq!(s.cancels, vec![at(100)]);
    }

    #[test]
    fn an_inactive_order_with_no_answer_is_unconfirmed() {
        let mut s = script(vec![(100, status("Inactive", 0.0, 0.0))]);
        assert_eq!(unconfirmed(s.run(100.0, 300_000)), 0);
    }

    #[test]
    fn an_order_the_broker_never_saw_is_rejected() {
        let mut s = script(vec![]).on_cancel(vec![(20, notice(10147, "not found"))]);
        assert!(rejected(s.run(100.0, 1_000)).contains("never accepted"));
    }

    #[test]
    fn a_vanished_live_order_is_unconfirmed() {
        let mut s = script(vec![(100, status("Submitted", 0.0, 0.0))])
            .on_cancel(vec![(20, notice(10147, "not found"))]);
        assert_eq!(unconfirmed(s.run(100.0, 1_000)), 0);
    }

    #[test]
    fn a_lost_connection_reports_the_fills_so_far() {
        for filled in [0.0, 40.0] {
            let mut s = script(vec![
                (100, status("Submitted", filled, 10.0)),
                (200, Poll::Lost("1100".into())),
            ]);
            match s.run(100.0, 30_000) {
                Err(BrokerError::ConnectionLost {
                    order_id: 7,
                    filled_quantity,
                }) => assert_eq!(filled_quantity, filled as i64),
                other => panic!("expected ConnectionLost, got {other:?}"),
            }
        }
    }

    #[test]
    fn a_connection_lost_after_the_end_does_not_hide_the_result() {
        let mut s = script(vec![
            (100, status("Filled", 100.0, 10.0)),
            (200, Poll::Lost("1100".into())),
        ]);
        assert_eq!(s.run(100.0, 30_000).unwrap().outcome, OrderOutcome::Filled);
    }

    #[test]
    fn a_stop_request_cancels_the_order_before_the_timeout() {
        let mut s = script(vec![(100, status("Submitted", 0.0, 0.0))])
            .on_cancel(vec![(20, status("Cancelled", 0.0, 0.0))]);
        s.stop_at = Some(at(700));
        assert_eq!(
            s.run(100.0, 300_000).unwrap().outcome,
            OrderOutcome::Cancelled
        );
        assert_eq!(s.cancels, vec![at(700)]);
    }

    #[test]
    fn repeated_and_late_reports_change_nothing() {
        let mut t = OrderTracker::new(100.0);
        let events = [
            exec("a.1.01", 40.0, 10.0),
            exec("a.1.01", 40.0, 10.0),
            status("Submitted", 40.0, 10.0),
            status("Submitted", 40.0, 10.0),
            status("Submitted", 20.0, 9.0),
            fee("a.1.01", 0.35),
            fee("a.1.01", 0.35),
            fee("other.1.01", 9.0),
            fee("a.1.01", f64::MAX),
        ];
        for event in events {
            let Poll::Event(event) = event else {
                unreachable!()
            };
            t.apply(&event);
        }
        assert_eq!(t.filled(), 40.0);
        assert_eq!(t.avg_price(), 10.0);
        assert_eq!(t.commission(), 0.35);
        assert_eq!(t.state(), OrderState::PartiallyFilled);
    }

    #[test]
    fn a_corrected_execution_replaces_the_first_one() {
        let mut t = OrderTracker::new(100.0);
        for (id, shares) in [("a.1.01", 40.0), ("a.1.02", 35.0), ("a.1.01", 40.0)] {
            t.apply(&OrderEvent::Execution {
                id: id.into(),
                shares,
                price: 10.0,
            });
        }
        assert_eq!(t.filled(), 35.0);
    }

    #[test]
    fn a_correction_also_lowers_what_the_status_reported() {
        let status = |status: &str, filled: f64| OrderEvent::Status {
            status: status.into(),
            filled,
            avg_price: 10.0,
        };
        let execution = |id: &str, shares: f64, price: f64| OrderEvent::Execution {
            id: id.into(),
            shares,
            price,
        };
        let mut t = OrderTracker::new(100.0);
        t.apply(&execution("a.1.01", 40.0, 10.0));
        t.apply(&status("Submitted", 40.0));
        t.apply(&execution("a.1.02", 35.0, 11.0));
        assert_eq!((t.filled(), t.avg_price()), (35.0, 11.0));

        t.apply(&status("Cancelled", 35.0));
        // The price of the execution counts, not the old one of the status.
        assert_eq!((t.filled(), t.avg_price()), (35.0, 11.0));
        assert_eq!(t.end(), Some(OrderEnd::Cancelled));
        // A repeat of the first version changes nothing.
        t.apply(&execution("a.1.01", 40.0, 10.0));
        assert_eq!(t.filled(), 35.0);
    }

    #[test]
    fn an_old_status_does_not_bring_back_the_price_before_a_correction() {
        let tell = |t: &mut OrderTracker, poll: Poll| match poll {
            Poll::Event(event) => t.apply(&event),
            _ => unreachable!(),
        };
        let mut t = OrderTracker::new(100.0);
        tell(&mut t, exec("a.1.01", 40.0, 10.0));
        tell(&mut t, status("Submitted", 40.0, 10.0));
        tell(&mut t, exec("a.1.02", 40.0, 11.0));
        tell(&mut t, status("Submitted", 40.0, 10.0));
        assert_eq!((t.filled(), t.avg_price()), (40.0, 11.0));
    }

    /// Code 202 names no shares. The final status, which does, is lost here.
    #[test]
    fn a_lost_connection_after_a_bare_cancel_notice_is_an_error() {
        let mut s = script(vec![
            (100, status("Submitted", 0.0, 0.0)),
            (200, notice(202, "Order Canceled")),
            (300, Poll::Lost("socket closed".into())),
        ]);
        assert!(matches!(
            s.run(100.0, 30_000),
            Err(BrokerError::ConnectionLost { .. })
        ));
    }

    /// A status with more shares than the corrected executions is old, or it
    /// counts a new fill whose report is missing. The two look the same, so the
    /// order must not end as a certain result.
    #[test]
    fn a_status_above_the_corrected_executions_is_unconfirmed() {
        let mut s = script(vec![
            (100, exec("a.1.01", 40.0, 10.0)),
            (100, fee("a.1.01", 1.0)),
            (200, exec("a.1.02", 35.0, 11.0)),
            (200, fee("a.1.02", 1.0)),
            (300, status("Cancelled", 40.0, 10.0)),
        ]);
        assert_eq!(unconfirmed(s.run(100.0, 30_000)), 40);
    }

    #[test]
    fn after_a_correction_an_old_status_does_not_remove_fills() {
        let status = |filled: f64| OrderEvent::Status {
            status: "Submitted".into(),
            filled,
            avg_price: 10.0,
        };
        let execution = |id: &str, shares: f64| OrderEvent::Execution {
            id: id.into(),
            shares,
            price: 10.0,
        };
        let mut t = OrderTracker::new(200.0);
        // The execution reports of the first 60 shares are missing.
        t.apply(&execution("a.1.01", 40.0));
        t.apply(&status(100.0));
        t.apply(&execution("a.1.02", 35.0));
        assert_eq!(t.filled(), 95.0);

        // Older than the correction.
        t.apply(&status(60.0));
        assert_eq!(t.filled(), 95.0);
        // Sent before the broker counted the correction, then after it.
        t.apply(&status(100.0));
        t.apply(&status(95.0));
        assert_eq!(t.filled(), 95.0);
        t.apply(&status(94.0));
        assert_eq!(t.filled(), 95.0);
    }

    #[test]
    fn executions_alone_prove_a_full_fill() {
        let mut s = script(vec![
            (100, exec("a.1.01", 40.0, 10.0)),
            (200, exec("b.1.01", 60.0, 20.0)),
        ]);
        let report = s.run(100.0, 30_000).unwrap();
        assert_eq!(report.outcome, OrderOutcome::Filled);
        assert_eq!(report.avg_price, 16.0);
    }

    #[test]
    fn filled_status_with_missing_shares_is_unconfirmed() {
        let mut s = script(vec![(100, status("Filled", 60.0, 10.0))]);
        assert_eq!(unconfirmed(s.run(100.0, 30_000)), 60);
    }

    #[test]
    fn the_state_follows_the_reports() {
        let mut t = OrderTracker::new(10.0);
        assert_eq!(t.state(), OrderState::Pending);
        t.apply(&OrderEvent::Status {
            status: "PendingCancel".into(),
            filled: 0.0,
            avg_price: 0.0,
        });
        assert_eq!(t.state(), OrderState::Submitted);
        t.apply(&OrderEvent::Status {
            status: "Cancelled".into(),
            filled: 4.0,
            avg_price: 5.0,
        });
        assert_eq!(t.state(), OrderState::Cancelled);
        assert_eq!(t.filled(), 4.0);
    }

    // The random test in `random_messages` found the faults below.

    #[test]
    fn a_correction_counts_once() {
        // The status counts the correction before its execution arrives.
        let mut s = script(vec![
            (100, exec("a.1.01", 40.0, 10.0)),
            (200, status("Submitted", 60.0, 10.0)),
            (300, exec("a.1.02", 60.0, 10.0)),
            (400, status("Cancelled", 60.0, 10.0)),
        ]);
        let report = s.run(100.0, 30_000).unwrap();
        assert_eq!(report.outcome, OrderOutcome::PartialFill);
        assert_eq!(report.filled, 60.0);

        // A gap between the status and the executions can be a fill or the
        // correction. It never proves that the order is over.
        let mut s = script(vec![
            (100, exec("a.1.01", 1.0, 10.0)),
            (200, status("Submitted", 58.0, 10.0)),
            (300, exec("a.1.03", 43.0, 10.0)),
            (400, status("Submitted", 43.0, 10.0)),
            (9_000, status("Cancelled", 43.0, 10.0)),
        ]);
        assert_eq!(s.run(100.0, 30_000).unwrap().filled, 43.0);
        assert!(s.now >= at(9_000));
    }

    #[test]
    fn the_final_status_waits_for_the_executions_that_it_corrects() {
        // Fewer shares than before, or another price: the correction is late.
        for (shares, price) in [(35.0, 10.0), (40.0, 11.0)] {
            let mut s = script(vec![
                (100, exec("a.1.01", 40.0, 10.0)),
                (100, fee("a.1.01", 1.0)),
                (200, status("Submitted", 40.0, 10.0)),
                (300, status("Cancelled", shares, price)),
                (900, exec("a.1.02", shares, price)),
                (900, fee("a.1.02", 0.9)),
            ]);
            let report = s.run(100.0, 30_000).unwrap();
            assert_eq!((report.filled, report.avg_price), (shares, price));
            assert_eq!(report.commission, 0.9);
        }
        // The correction never comes, or the corrected fill comes late.
        for events in [
            vec![
                (100, exec("a.1.01", 40.0, 10.0)),
                (200, status("Cancelled", 35.0, 10.0)),
            ],
            vec![
                (100, status("Cancelled", 35.0, 10.0)),
                (200, exec("a.1.01", 40.0, 10.0)),
            ],
        ] {
            assert_eq!(unconfirmed(script(events).run(100.0, 30_000)), 40);
        }
    }

    #[test]
    fn a_full_fill_waits_for_a_correction_on_its_way() {
        // The commission names a newer version of the execution.
        let newer_fee = (200, fee("a.1.02", 0.6));
        // The status counts less than the executions.
        let lower_status = (200, status("Submitted", 90.0, 10.0));
        for sign in [newer_fee, lower_status] {
            let mut s = script(vec![
                (100, exec("a.1.01", 60.0, 10.0)),
                sign,
                (300, exec("b.1.01", 40.0, 10.0)),
                (1_000, exec("a.1.02", 50.0, 10.0)),
                (9_000, status("Cancelled", 90.0, 10.0)),
            ]);
            let report = s.run(100.0, 30_000).unwrap();
            assert_eq!(report.outcome, OrderOutcome::PartialFill);
            assert_eq!(report.filled, 90.0);
        }
        // More than the whole order cannot be right.
        let mut s = script(vec![
            (100, exec("a.1.01", 70.0, 10.0)),
            (200, exec("b.1.01", 40.0, 10.0)),
        ]);
        assert_eq!(unconfirmed(s.run(100.0, 30_000)), 110);
    }

    #[test]
    fn a_rejected_order_keeps_its_fills_and_their_commission() {
        let mut s = script(vec![
            (100, status("Submitted", 0.0, 0.0)),
            (200, exec("a.1.01", 40.0, 10.0)),
            (300, notice(201, "rejected")),
            (300, status("Cancelled", 40.0, 10.0)),
            (900, fee("a.1.01", 0.4)),
        ]);
        let report = s.run(100.0, 30_000).unwrap();
        assert_eq!((report.filled, report.commission), (40.0, 0.4));

        // An accepted order can have fills that no message has named yet.
        let mut s = script(vec![
            (100, status("Submitted", 0.0, 0.0)),
            (200, notice(201, "rejected")),
        ]);
        assert_eq!(unconfirmed(s.run(100.0, 30_000)), 0);
        // A commission can belong to a fill whose execution is late. The fill then
        // proves that the last status is out of date.
        let mut s = script(vec![
            (100, fee("a.1.01", 0.4)),
            (200, notice(201, "rejected")),
            (300, status("Inactive", 0.0, 0.0)),
            (900, exec("a.1.01", 40.0, 10.0)),
        ]);
        assert_eq!(unconfirmed(s.run(100.0, 30_000)), 40);
        // After a lost connection, code 201 alone does not say "nothing filled".
        let mut s = script(vec![
            (100, notice(201, "rejected")),
            (200, Poll::Lost("gone".into())),
        ]);
        assert!(matches!(
            s.run(100.0, 30_000),
            Err(BrokerError::ConnectionLost { .. })
        ));
    }

    #[test]
    fn an_order_that_ibkr_holds_after_a_first_refusal_is_cancelled() {
        let mut s = script(vec![
            (100, notice(110, "price variation")),
            (200, status("Inactive", 0.0, 0.0)),
        ])
        .on_cancel(vec![(20, status("Cancelled", 0.0, 0.0))]);
        assert!(s.run(100.0, 30_000).is_err());
        assert_eq!(s.cancels.len(), 1);
        // Without an answer to the cancel, it can still fill.
        let mut s = script(vec![
            (100, notice(110, "price variation")),
            (200, status("Inactive", 0.0, 0.0)),
        ]);
        assert_eq!(unconfirmed(s.run(100.0, 30_000)), 0);
    }

    #[test]
    fn a_correction_that_adds_shares_does_not_explain_a_lower_status() {
        let mut s = script(vec![
            (100, exec("a.1.01", 41.0, 10.0)),
            (200, exec("b.1.01", 27.0, 10.0)),
            (300, status("Submitted", 68.0, 10.0)),
            (400, status("Submitted", 63.0, 10.0)),
            (500, exec("a.1.02", 73.0, 10.0)),
            (1_500, exec("b.1.02", 22.0, 10.0)),
            (9_000, status("Cancelled", 95.0, 10.0)),
        ]);
        assert_eq!(s.run(100.0, 30_000).unwrap().filled, 95.0);
    }

    /// The statuses count a correction before its execution arrives.
    #[test]
    fn a_low_status_counts_once_its_correction_arrives() {
        let mut s = script(vec![
            (100, exec("a.1.01", 75.0, 10.0)),
            (200, exec("b.1.01", 9.0, 10.0)),
            (200, status("Submitted", 84.0, 10.0)),
            (300, status("Submitted", 76.0, 10.0)),
            (400, exec("a.1.02", 91.0, 10.0)),
            (400, status("Submitted", 92.0, 10.0)),
            (500, exec("b.1.02", 1.0, 10.0)),
            (9_000, status("Cancelled", 92.0, 10.0)),
        ]);
        assert_eq!(s.run(100.0, 30_000).unwrap().filled, 92.0);
        assert!(s.now >= at(9_000));
    }

    /// The corrected status is an estimate, so it does not prove the full fill.
    #[test]
    fn a_correction_to_the_full_size_waits_for_another_correction() {
        let mut s = script(vec![
            (100, exec("a.1.01", 40.0, 10.0)),
            (200, exec("b.1.01", 52.0, 10.0)),
            (300, status("Submitted", 92.0, 10.0)),
            (300, fee("a.1.01", 0.4)),
            (300, fee("b.1.01", 0.5)),
            (400, fee("a.1.02", 0.5)),
            (400, exec("a.1.02", 48.0, 10.0)),
            (1_400, exec("b.1.02", 50.0, 10.0)),
            (9_000, status("Cancelled", 98.0, 10.0)),
        ]);
        assert_eq!(s.run(100.0, 30_000).unwrap().filled, 98.0);
    }

    #[test]
    fn an_old_inactive_status_after_a_rejection_leaves_time_for_a_fill() {
        let mut s = script(vec![
            (100, exec("a.1.01", 1.0, 10.0)),
            (200, status("Inactive", 1.0, 10.0)),
            (250, status("Submitted", 1.0, 10.0)),
            (300, notice(201, "rejected")),
            (400, status("Inactive", 1.0, 10.0)),
            (1_400, exec("b.1.01", 1.0, 10.0)),
            (1_500, status("Cancelled", 2.0, 10.0)),
        ]);
        assert_eq!(s.run(100.0, 30_000).unwrap().filled, 2.0);
    }

    #[test]
    fn a_connection_lost_after_the_refusal_of_a_held_order_is_an_error() {
        let mut s = script(vec![
            (50, status("Inactive", 0.0, 0.0)),
            (60, fee("a.1.01", 1.0)),
            (100, notice(201, "rejected")),
            (500, Poll::Lost("gone".into())),
        ]);
        assert!(matches!(
            s.run(100.0, 30_000),
            Err(BrokerError::ConnectionLost { .. })
        ));
    }

    /// IBKR can hold an order after a first refusal. What it says of the shares
    /// then is not the end.
    #[test]
    fn a_connection_lost_after_a_first_refusal_and_a_hold_is_an_error() {
        for last in [notice(201, "rejected"), notice(202, "cancelled")] {
            let mut s = script(vec![
                (50, notice(110, "price variation")),
                (100, status("Inactive", 1.0, 10.0)),
                (110, exec("a.1.01", 1.0, 10.0)),
                (110, fee("a.1.01", 1.0)),
                (200, last),
                (300, Poll::Lost("gone".into())),
            ]);
            assert!(matches!(
                s.run(100.0, 30_000),
                Err(BrokerError::ConnectionLost { .. })
            ));
        }
    }

    /// An old message can hide that the order was held.
    #[test]
    fn an_old_status_after_the_refusal_of_a_held_order_leaves_time_for_a_fill() {
        let held_then_refused = |rest: Vec<(u64, Poll)>| {
            let mut events = vec![
                (100, exec("a.1.01", 1.0, 10.0)),
                (100, fee("a.1.01", 1.0)),
                (100, status("Submitted", 1.0, 10.0)),
                (500, status("Inactive", 1.0, 10.0)),
                (850, notice(201, "rejected")),
                (1_550, status("Submitted", 1.0, 10.0)),
            ];
            events.extend(rest);
            script(events).run(100.0, 30_000)
        };
        let report = held_then_refused(vec![
            (1_600, exec("b.1.01", 1.0, 10.0)),
            (1_700, status("Cancelled", 2.0, 10.0)),
        ]);
        assert_eq!(report.unwrap().filled, 2.0);
        let report = held_then_refused(vec![(1_560, Poll::Lost("gone".into()))]);
        assert!(matches!(report, Err(BrokerError::ConnectionLost { .. })));
    }

    /// `Inactive` after the refusal is the end, like `Cancelled`. A fill above its
    /// number of shares proves that another report is missing.
    #[test]
    fn a_fill_above_the_last_status_of_a_refused_order_is_not_the_end() {
        for last in ["Inactive", "Cancelled"] {
            let start = || {
                vec![
                    (100, exec("a.1.01", 1.0, 10.0)),
                    (100, status("Submitted", 1.0, 10.0)),
                    (200, notice(201, "rejected")),
                    (200, status(last, 1.0, 10.0)),
                    (300, exec("b.1.01", 1.0, 10.0)),
                    (300, fee("b.1.01", 1.0)),
                ]
            };
            let mut events = start();
            events.push((400, Poll::Lost("gone".into())));
            let result = script(events).run(100.0, 30_000);
            assert!(
                matches!(result, Err(BrokerError::ConnectionLost { .. })),
                "{last}: {result:?}"
            );

            let mut events = start();
            events.push((400, fee("a.1.01", 1.0)));
            assert_eq!(unconfirmed(script(events).run(100.0, 30_000)), 2, "{last}");

            let mut events = start();
            events.push((400, fee("a.1.01", 1.0)));
            events.push((1_500, status("Cancelled", 2.0, 10.0)));
            let report = script(events).run(100.0, 30_000).unwrap();
            assert_eq!(report.filled, 2.0, "{last}");
        }
    }

    #[test]
    fn a_connection_lost_before_a_status_names_the_full_fill_is_an_error() {
        // The report that corrects b to 2 shares is on its way.
        let mut s = script(vec![
            (100, exec("a.1.01", 93.0, 10.0)),
            (100, status("Submitted", 93.0, 10.0)),
            (400, exec("b.1.01", 4.0, 10.0)),
            (500, exec("c.1.01", 3.0, 10.0)),
            (1_600, Poll::Lost("gone".into())),
        ]);
        assert!(matches!(
            s.run(100.0, 30_000),
            Err(BrokerError::ConnectionLost { .. })
        ));
    }

    /// A fill can come while the reports still disagree. Its status needs the
    /// same time as the one of the first full fill.
    #[test]
    fn a_fill_in_the_settle_time_has_time_for_its_status() {
        let mut s = script(vec![
            (100, exec("a.1.01", 96.0, 10.0)),
            (100, fee("a.1.01", 1.0)),
            (100, fee("a.1.02", 1.0)),
            (100, status("Submitted", 5.0, 10.0)),
            (300, exec("b.1.01", 4.0, 10.0)),
            (300, fee("b.1.01", 1.0)),
            (300, status("Submitted", 9.0, 10.0)),
            (900, exec("c.1.01", 91.0, 10.0)),
            (900, fee("c.1.01", 1.0)),
            (1_000, exec("a.1.02", 5.0, 10.0)),
            (2_400, status("Filled", 100.0, 10.0)),
        ]);
        let report = s.run(100.0, 30_000).unwrap();
        assert_eq!(report.outcome, OrderOutcome::Filled);
        assert_eq!(report.commission, 3.0);
    }

    /// The corrected status needs the same time as any other late report.
    #[test]
    fn a_price_correction_in_the_settle_time_has_time_for_its_status() {
        let mut s = script(vec![
            (100, exec("a.1.01", 60.0, 10.0)),
            (100, exec("b.1.01", 40.0, 10.0)),
            (100, status("Filled", 100.0, 10.0)),
            (100, fee("a.1.01", 1.0)),
            (1_000, exec("b.1.02", 40.0, 11.0)),
            (1_000, fee("b.1.02", 1.0)),
            (2_500, status("Filled", 100.0, 10.4)),
        ]);
        let report = s.run(100.0, 30_000).unwrap();
        assert!((report.avg_price - 10.4).abs() < 1e-9);
    }

    /// The time for late reports starts again when the end changes.
    #[test]
    fn a_fill_after_a_first_refusal_has_time_for_its_commission() {
        let mut s = script(vec![
            (100, notice(110, "price variation")),
            (1_900, exec("a.1.01", 100.0, 10.0)),
            (1_900, status("Filled", 100.0, 10.0)),
            (3_000, fee("a.1.01", 1.0)),
        ]);
        assert_eq!(s.run(100.0, 30_000).unwrap().commission, 1.0);
    }
}

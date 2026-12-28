//! Random orders of the messages about one IBKR order.
//!
//! [`Market`] knows the truth about the order: what filled, at which price, and
//! whether it can still trade. It tells the tracker by messages that come late,
//! twice, in another order or not at all. Whatever the tracker returns must agree
//! with the truth.

use std::fmt::Write as _;
use std::time::Duration;

use super::orders::OrderOutcome;
use super::tracker::{OrderEvent, OrderTracker, OrderWire, Poll, wait_for_end};
use crate::error::BrokerError;
use crate::random_tape::{Tape, play_all};

const TOTAL: i64 = 100;
const TIMEOUT_MS: u64 = 4_000;
/// The tracker waits 2 s for late reports. A slower message counts as lost.
const SLOWEST_MS: usize = 1_500;
/// It waits 10 s after the first cancel request for the final status.
const SLOWEST_FINAL_STATUS_MS: u64 = 8_000;

#[derive(Debug, Clone, Copy, PartialEq)]
enum Life {
    Working,
    /// IBKR holds it as `Inactive`. It can work again.
    Held,
    Filled,
    Cancelled,
    /// Refused, or it never reached IBKR.
    Refused,
}

struct Execution {
    revision: u32,
    shares: i64,
    price: i64,
}

struct Market<'a> {
    tape: &'a mut Tape,
    now: u64,
    next_act: u64,
    life: Life,
    executions: Vec<Execution>,
    /// Messages on their way, with the time of their arrival.
    outbox: Vec<(u64, OrderEvent)>,
    delivered: Vec<OrderEvent>,
    /// IBKR has said something about the order.
    is_accepted: bool,
    was_held: bool,
    /// A message or a request got lost. Then "I do not know" is a good answer.
    has_fault: bool,
    has_lost_message: bool,
    /// The connection is gone.
    is_cut_off: bool,
    last_word_due: u64,
    /// No message arrives before this time.
    held_until: u64,
    /// The next messages arrive in any case.
    is_sure: bool,
    lost_at: Option<u64>,
    stop_at: Option<u64>,
    first_cancel_at: Option<u64>,
    story: String,
}

impl<'a> Market<'a> {
    fn new(tape: &'a mut Tape) -> Self {
        let lost_at = tape.one_in(12).then(|| tape.below(80) as u64 * 100);
        let stop_at = tape.one_in(8).then(|| tape.below(40) as u64 * 100);
        Self {
            tape,
            now: 0,
            next_act: 50,
            life: Life::Working,
            executions: Vec::new(),
            outbox: Vec::new(),
            delivered: Vec::new(),
            is_accepted: false,
            was_held: false,
            has_fault: false,
            has_lost_message: false,
            is_cut_off: false,
            last_word_due: 0,
            held_until: 0,
            is_sure: false,
            lost_at,
            stop_at,
            first_cancel_at: None,
            story: String::new(),
        }
    }

    fn filled(&self) -> i64 {
        self.executions.iter().map(|e| e.shares).sum()
    }

    fn average(&self) -> f64 {
        let value: i64 = self.executions.iter().map(|e| e.shares * e.price).sum();
        if self.filled() == 0 {
            0.0
        } else {
            value as f64 / self.filled() as f64
        }
    }

    fn is_over(&self) -> bool {
        !matches!(self.life, Life::Working | Life::Held)
    }

    fn tell(&mut self, text: &str) {
        let _ = writeln!(self.story, "{:>6} ms  {text}", self.now);
    }

    /// Put a message on its way. It can come late, twice or never.
    fn send(&mut self, event: OrderEvent) {
        // One message at most: with more of them lost, nothing can show the gap.
        let can_get_lost = !self.is_sure && !self.has_lost_message && !self.hides_the_loss(&event);
        if can_get_lost && self.tape.one_in(40) {
            self.has_lost_message = true;
            self.has_fault = true;
            self.tell(&format!("lost: {event:?}"));
            return;
        }
        let repeat = self
            .tape
            .one_in(10)
            .then(|| self.tape.below(80) as u64 * 100);
        let mut due = self.now.max(self.held_until) + self.delay();
        // One connection keeps the order of its messages, so a status or a notice
        // never overtakes an older one. A repeat can come at any later time.
        if matches!(event, OrderEvent::Status { .. } | OrderEvent::Notice { .. }) {
            due = due.max(self.last_word_due);
            self.last_word_due = due;
        }
        // The tracker cannot wait for what comes later than this.
        let latest = SLOWEST_FINAL_STATUS_MS + SLOWEST_MS as u64;
        self.has_fault |= self.first_cancel_at.is_some_and(|at| due > at + latest);
        if let Some(later) = repeat {
            self.outbox.push((due + later, event.clone()));
        }
        self.outbox.push((due, event));
        self.outbox.sort_by_key(|(due, _)| *due);
    }

    /// Only a status shows that a correction got lost. While an execution that
    /// the tracker has not seen is on its way, the wrong sum can agree with every
    /// status.
    fn hides_the_loss(&self, event: &OrderEvent) -> bool {
        let is_execution = |event: &OrderEvent| matches!(event, OrderEvent::Execution { .. });
        let is_correction =
            matches!(event, OrderEvent::Execution { id, .. } if !id.ends_with(".01"));
        let is_unseen = |event: &OrderEvent| is_execution(event) && !self.delivered.contains(event);
        is_correction && self.outbox.iter().any(|(_, sent)| is_unseen(sent))
    }

    fn delay(&mut self) -> u64 {
        if self.tape.one_in(3) {
            self.tape.below(SLOWEST_MS / 10) as u64 * 10
        } else {
            0
        }
    }

    fn send_status(&mut self, status: &str) {
        self.is_accepted = true;
        self.send(OrderEvent::Status {
            status: status.into(),
            filled: self.filled() as f64,
            avg_price: self.average(),
        });
    }

    fn send_notice(&mut self, code: i32) {
        self.send(OrderEvent::Notice {
            code,
            message: format!("notice {code}"),
        });
    }

    fn report(&self, index: usize) -> OrderEvent {
        let execution = &self.executions[index];
        OrderEvent::Execution {
            id: format!("e{index}.1.{:02}", execution.revision),
            shares: execution.shares as f64,
            price: execution.price as f64,
        }
    }

    fn send_execution(&mut self, index: usize) {
        self.is_accepted = true;
        let execution = &self.executions[index];
        let id = format!("e{index}.1.{:02}", execution.revision);
        let report = self.report(index);
        let fee = OrderEvent::Commission {
            execution_id: id,
            amount: execution.shares as f64,
        };
        self.send(report);
        self.send(fee);
    }

    fn fill(&mut self) {
        let open = TOTAL - self.filled();
        let shares = match self.tape.below(3) {
            0 => open,
            _ => 1 + self.tape.below(open as usize) as i64,
        };
        let price = 10 + self.tape.below(3) as i64;
        self.tell(&format!("fill of {shares} at {price}"));
        self.executions.push(Execution {
            revision: 1,
            shares,
            price,
        });
        if self.filled() == TOTAL {
            self.life = Life::Filled;
        }
        // The status and the execution come in either order.
        let status_first = self.tape.one_in(2);
        let status = if self.life == Life::Filled {
            "Filled"
        } else {
            "Submitted"
        };
        if status_first {
            self.send_status(status);
        }
        self.send_execution(self.executions.len() - 1);
        if !status_first && (self.life == Life::Filled || !self.tape.one_in(3)) {
            self.send_status(status);
        }
    }

    /// One thing that happens at IBKR on its own.
    fn act(&mut self) {
        let choice = self.tape.below(12);
        if !self.tape.is_running() {
            return;
        }
        if self.is_over() {
            if choice == 1 && !self.delivered.is_empty() {
                let old = self.tape.below(self.delivered.len());
                self.outbox.push((self.now, self.delivered[old].clone()));
            }
            return;
        }
        match choice {
            1 | 2 => self.fill(),
            3 => self.send_status("Submitted"),
            4 if !self.is_accepted => {
                if self.tape.one_in(2) {
                    // The order works all the same. IBKR says so soon: when
                    // nothing more comes, the refusal is the answer.
                    self.is_sure = true;
                    self.tell("first refusal, but the order works");
                    self.send_notice(110);
                    if self.tape.one_in(2) {
                        self.fill();
                    } else {
                        self.send_status("Submitted");
                    }
                    self.is_sure = false;
                } else {
                    self.tell("refused");
                    self.life = Life::Refused;
                    self.send_notice(110);
                }
            }
            5 => {
                self.tell("held");
                self.life = Life::Held;
                self.was_held = true;
                self.send_status("Inactive");
            }
            6 => {
                self.tell("cancelled by IBKR");
                self.end_with_cancel();
            }
            7 => {
                self.tell("rejected");
                self.life = Life::Refused;
                self.send_notice(201);
                if self.is_accepted || self.tape.one_in(2) {
                    // For an order that was held before, `Inactive` says nothing new.
                    let is_inactive = !self.was_held && self.tape.one_in(2);
                    self.send_status(if is_inactive { "Inactive" } else { "Cancelled" });
                }
            }
            8 if !self.executions.is_empty() => {
                let index = self.correct();
                let can_get_lost =
                    !self.has_lost_message && !self.hides_the_loss(&self.report(index));
                if can_get_lost && self.tape.one_in(8) {
                    self.has_lost_message = true;
                    self.has_fault = true;
                    self.tell("lost: the correction and its commission");
                } else {
                    self.send_execution(index);
                }
                self.send_status("Submitted");
            }
            9 => self.send_notice(399),
            10 => self.send(OrderEvent::Commission {
                execution_id: "other.1.01".into(),
                amount: 5.0,
            }),
            11 if !self.is_accepted && self.tape.one_in(4) => {
                self.tell("the order never reached IBKR");
                self.life = Life::Refused;
                self.has_fault = true;
            }
            _ => {}
        }
        if self.life == Life::Held && self.tape.one_in(4) {
            self.tell("works again");
            self.life = Life::Working;
            self.send_status("Submitted");
        }
    }

    /// IBKR corrects an execution. The order stays below its full size.
    fn correct(&mut self) -> usize {
        let index = self.tape.below(self.executions.len());
        let open = TOTAL - self.filled();
        let execution = &mut self.executions[index];
        execution.revision += 1;
        let most = execution.shares + open - 1;
        execution.shares = 1 + self.tape.below(most.max(1) as usize) as i64;
        execution.price = 10 + self.tape.below(3) as i64;
        let text = format!(
            "correction of e{index}: {} at {}",
            execution.shares, execution.price
        );
        self.tell(&text);
        index
    }

    fn end_with_cancel(&mut self) {
        self.life = Life::Cancelled;
        let notice_first = self.tape.one_in(2);
        if notice_first {
            self.send_notice(202);
            let latest = self.first_cancel_at.map(|at| at + SLOWEST_FINAL_STATUS_MS);
            if let Some(latest) = latest.filter(|latest| *latest > self.now)
                && self.tape.one_in(4)
            {
                // The rest comes much later, together with a last correction.
                let steps = (latest - self.now) as usize / 100;
                self.held_until = self.now + self.tape.below(steps + 1) as u64 * 100;
                self.tell(&format!("nothing more before {} ms", self.held_until));
                if !self.executions.is_empty() && self.tape.one_in(2) {
                    let index = self.correct();
                    self.send_execution(index);
                }
            }
        }
        self.send_status("Cancelled");
        if !notice_first && self.tape.one_in(2) {
            self.send_notice(202);
        }
    }

    fn play(mut self) -> Result<(), String> {
        let mut tracker = OrderTracker::new(TOTAL as f64);
        let result = wait_for_end(
            &mut self,
            &mut tracker,
            7,
            Duration::from_millis(TIMEOUT_MS),
        );
        let _ = writeln!(
            self.story,
            "{:>6} ms  {result:?}; truth: {:?}, {} filled at {}",
            self.now,
            self.life,
            self.filled(),
            self.average()
        );
        self.check(&result)
            .map_err(|rule| format!("{rule}\n{}", self.story))
    }

    fn check(
        &self,
        result: &Result<super::tracker::OrderReport, BrokerError>,
    ) -> Result<(), String> {
        let require = |holds: bool, rule: &str| holds.then_some(()).ok_or(rule.to_string());
        require(
            self.now <= TIMEOUT_MS + 13_000,
            "the wait ends within a fixed time",
        )?;
        match result {
            Ok(report) => {
                require(self.is_over(), "an order that is reported over is over")?;
                require(
                    report.filled == self.filled() as f64,
                    "the report has the filled shares",
                )?;
                // The status with a corrected price can be lost with the connection.
                require(
                    self.is_cut_off
                        || self.filled() == 0
                        || (report.avg_price - self.average()).abs() < 1e-6,
                    "the report has the average price",
                )?;
                require(
                    self.has_fault || report.commission == self.filled() as f64,
                    "the report has the commissions of the current executions only",
                )?;
                let outcome = match self.filled() {
                    0 => OrderOutcome::Cancelled,
                    TOTAL => OrderOutcome::Filled,
                    _ => OrderOutcome::PartialFill,
                };
                require(report.outcome == outcome, "the outcome fits the shares")
            }
            Err(BrokerError::OrderRejected { .. }) => {
                require(self.is_over(), "a refused order is over")?;
                require(self.filled() == 0, "a refused order has no fill")
            }
            Err(BrokerError::OrderUnconfirmed { .. } | BrokerError::ConnectionLost { .. }) => {
                require(self.has_fault, "without a fault, the end is known")
            }
            Err(_) => Err("no other error exists here".into()),
        }
    }
}

impl OrderWire for Market<'_> {
    fn poll(&mut self, wait: Duration) -> Poll {
        let until = self.now + wait.as_millis() as u64;
        loop {
            let message = self.outbox.first().map(|(due, _)| *due);
            let due = message.map_or(self.next_act, |due| due.min(self.next_act));
            let due = self.lost_at.map_or(due, |lost| due.min(lost));
            if due > until {
                self.now = until;
                return Poll::Idle;
            }
            self.now = self.now.max(due);
            if self.lost_at.is_some_and(|lost| lost <= self.now) {
                self.has_fault = true;
                self.is_cut_off = true;
                return Poll::Lost("lost".into());
            }
            if message == Some(due) {
                let event = self.outbox.remove(0).1;
                self.tell(&format!("arrives: {event:?}"));
                self.delivered.push(event.clone());
                return Poll::Event(event);
            }
            self.next_act = self.now + 50 + 50 * self.tape.below(20) as u64;
            self.act();
        }
    }

    fn cancel(&mut self) -> Result<(), BrokerError> {
        self.first_cancel_at.get_or_insert(self.now);
        self.tell("cancel request");
        if self.tape.one_in(30) {
            self.has_fault = true;
            return Err(BrokerError::Connection("not sent".into()));
        }
        if self.life == Life::Refused && !self.is_accepted {
            self.send_notice(10147);
            return Ok(());
        }
        if self.is_over() {
            self.send_notice(161);
            return Ok(());
        }
        match self.tape.below(8) {
            1 => self.fill(),
            2 => {
                self.tell("the cancel is ignored");
                self.has_fault = true;
            }
            3 => {
                self.send_status("PendingCancel");
                self.end_with_cancel();
            }
            _ => self.end_with_cancel(),
        }
        Ok(())
    }

    fn elapsed(&self) -> Duration {
        Duration::from_millis(self.now)
    }

    fn stop_requested(&self) -> bool {
        self.stop_at.is_some_and(|stop| stop <= self.now)
    }
}

#[test]
fn the_report_of_an_order_agrees_with_the_truth_in_every_order_of_messages() {
    play_all(0, 20_000, 150, |tape| Market::new(tape).play());
}

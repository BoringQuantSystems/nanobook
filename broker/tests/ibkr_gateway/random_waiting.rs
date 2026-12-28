//! Reports that wait together before the client reads them.
//!
//! `ibapi` splits the messages of one connection: the reports go to one stream,
//! the notices of an order to another. The random messages inside the crate start
//! behind that split. This test sends the true story of an order over the socket,
//! often all of it before the first look, and the client must find its true end.

use std::fmt::Write as _;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use nanobook_broker::BrokerError;
use nanobook_broker::ibkr::client::IbkrClient;
use nanobook_broker::ibkr::orders::OrderOutcome;
use nanobook_broker::types::OrderState;

use super::random_tape::{Tape, play_all};
use super::{CLIENT_ID, Gateway, LONG, PLACE, buy_100_until, connect, limit_order};

const TOTAL: u32 = 100;

#[derive(Debug, Clone, Copy, PartialEq)]
enum End {
    Filled,
    Cancelled,
    Refused,
    /// Held, then refused, and no status follows.
    Unconfirmed,
}

#[derive(Debug, Clone)]
enum Message {
    Status(&'static str, u32),
    Fill(u32, u32),
    Notice(i32),
}

struct Story {
    messages: Vec<Message>,
    filled: u32,
    end: End,
}

impl Story {
    fn new(tape: &mut Tape) -> Self {
        let mut messages = Vec::new();
        let mut filled = 0;
        let mut was_held = false;
        for number in 0..tape.below(5) as u32 {
            match tape.below(4) {
                0 => messages.push(Message::Status("Submitted", filled)),
                1 => messages.push(Message::Notice(399)),
                2 => {
                    was_held = true;
                    messages.push(Message::Status("Inactive", filled));
                }
                _ => {
                    let shares = 1 + tape.below((TOTAL - filled) as usize) as u32;
                    filled += shares;
                    messages.push(Message::Fill(number, shares));
                    if filled == TOTAL {
                        messages.push(Message::Status("Filled", filled));
                        let end = End::Filled;
                        return Self {
                            messages,
                            filled,
                            end,
                        };
                    }
                    if !tape.one_in(3) {
                        messages.push(Message::Status("Submitted", filled));
                    }
                }
            }
        }
        let end = match tape.below(3) {
            0 => {
                messages.push(Message::Notice(201));
                End::Refused
            }
            1 => {
                messages.push(Message::Notice(202));
                End::Cancelled
            }
            _ => End::Cancelled,
        };
        if end == End::Refused && was_held && tape.one_in(4) {
            let end = End::Unconfirmed;
            return Self {
                messages,
                filled,
                end,
            };
        }
        let is_inactive = end == End::Refused && !was_held && tape.one_in(2);
        let last = if is_inactive { "Inactive" } else { "Cancelled" };
        messages.push(Message::Status(last, filled));
        Self {
            messages,
            filled,
            end,
        }
    }

    fn tell(&self, gateway: &mut Gateway, id: i32) {
        for message in &self.messages {
            match message {
                Message::Status(status, filled) => {
                    gateway.status(id, status, *filled, TOTAL - filled);
                }
                Message::Fill(number, shares) => {
                    let execution = format!("{id}e{number}.01.01");
                    gateway.execution(CLIENT_ID, id, &execution, *shares, "run-1");
                    gateway.commission(&execution, "1.0");
                }
                Message::Notice(code) => gateway.error(id, *code, "a notice"),
            }
        }
    }
}

/// Returns when everything that the gateway sent so far waits in the client.
fn let_all_arrive(client: &IbkrClient) {
    client.inner().unwrap().managed_accounts().unwrap();
}

fn play(client: &IbkrClient, told: &Mutex<Story>, tape: &mut Tape) -> Result<(), String> {
    let waits_together = !tape.one_in(4);
    let asks_later = tape.one_in(3);
    let story = Story::new(tape);
    let (filled, end) = (story.filled, story.end);
    let mut text = String::new();
    for message in &story.messages {
        let _ = writeln!(text, "{message:?}");
    }
    *told.lock().unwrap() = story;
    let require = |holds: bool, answer: &str| {
        let story = format!("{answer}\n{text}truth: {end:?}, {filled} filled");
        holds.then_some(()).ok_or(story)
    };

    // Without a later status, `execute_limit_order` takes two seconds.
    if asks_later || end == End::Unconfirmed {
        let id = client.submit_order(&limit_order("run-1")).unwrap();
        let_all_arrive(client);
        let status = client.order_status(id.0 as i32).unwrap();
        let state = match end {
            End::Filled => OrderState::Filled,
            End::Cancelled => OrderState::Cancelled,
            End::Refused => OrderState::Rejected,
            End::Unconfirmed => status.status,
        };
        let is_right = status.status == state && status.filled_quantity == u64::from(filled);
        let is_open = end != End::Unconfirmed || state.is_live();
        require(is_right && is_open, &format!("{status:?}"))?;
        if end != End::Unconfirmed {
            client.cancel_order(id.0 as i32).unwrap();
        }
        return Ok(());
    }

    // The first question comes before the order, the second one after it.
    let questions = AtomicU32::new(0);
    let result = buy_100_until(client, LONG, &|| {
        if questions.fetch_add(1, Ordering::Relaxed) == 1 && waits_together {
            let_all_arrive(client);
        }
        false
    });
    let is_right = match &result {
        Err(BrokerError::OrderRejected { .. }) => end == End::Refused && filled == 0,
        Err(_) => false,
        Ok(report) => {
            let outcome = match filled {
                0 => OrderOutcome::Cancelled,
                TOTAL => OrderOutcome::Filled,
                _ => OrderOutcome::PartialFill,
            };
            report.filled_shares == i64::from(filled)
                && report.status == outcome
                && (filled > 0 || end == End::Cancelled)
        }
    };
    require(is_right, &format!("{result:?}"))
}

#[test]
fn reports_that_wait_together_tell_the_true_end() {
    let told = Arc::new(Mutex::new(Story::new(&mut Tape::default())));
    let server = Arc::clone(&told);
    let (client, _) = connect(move |gateway, request| {
        if request[0] == PLACE {
            let id = request[1].parse().unwrap();
            server.lock().unwrap().tell(gateway, id);
        }
    });
    play_all(0, 400, 40, |tape| play(&client, &told, tape));
}

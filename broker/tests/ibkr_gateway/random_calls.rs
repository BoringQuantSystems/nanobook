//! Random calls about an order while the gateway works on it.
//!
//! The simulated gateway takes random steps with one order: it holds, fills,
//! refuses or cancels it. Between the steps, the program asks for the status,
//! reads the open orders or cancels. No answer may say that the order ended while
//! the gateway still has it, and no answer may name wrong shares.

use std::fmt::Write as _;
use std::sync::{Arc, Mutex};

use nanobook_broker::BrokerError;
use nanobook_broker::ibkr::client::IbkrClient;
use nanobook_broker::types::BrokerOrderStatus;

use super::random_tape::{Tape, play_all};
use super::{
    ALL_OPEN_ORDERS, CANCEL, CLIENT_ID, Gateway, MANAGED_ACCOUNTS, PLACE, connect, limit_order,
};

const TOTAL: u32 = 100;

/// The order as the gateway knows it.
#[derive(Default)]
struct Book {
    id: i32,
    /// The random choices of the gateway. 0 after the last one.
    choices: std::vec::IntoIter<usize>,
    status: &'static str,
    filled: u32,
    executions: u32,
    is_open: bool,
    was_held: bool,
    /// A notice said that the order is over, but the gateway still has it.
    is_ending: bool,
    was_refused: bool,
    /// The last status was sent.
    is_told: bool,
    story: String,
}

impl Book {
    fn choose(&mut self, limit: usize) -> usize {
        self.choices.next().unwrap_or(0) % limit
    }

    fn say(&mut self, gateway: &mut Gateway, status: &'static str) {
        self.status = status;
        gateway.status(self.id, status, self.filled, TOTAL - self.filled);
        let _ = writeln!(self.story, "  status {status} {}", self.filled);
    }

    fn notice(&mut self, gateway: &mut Gateway, code: i32) {
        gateway.error(self.id, code, "a notice");
        let _ = writeln!(self.story, "  notice {code}");
    }

    fn fill(&mut self, gateway: &mut Gateway, shares: u32) {
        self.filled += shares;
        self.executions += 1;
        let execution = format!("{}e{}.01.01", self.id, self.executions);
        gateway.execution(CLIENT_ID, self.id, &execution, shares, "run-1");
        gateway.commission(&execution, "1.0");
        let _ = writeln!(self.story, "  fill {shares}");
    }

    /// Fill a part. At least one share stays open.
    fn fill_a_part(&mut self, gateway: &mut Gateway) {
        let most = TOTAL - self.filled - 1;
        if most > 0 {
            let shares = 1 + self.choose(most as usize) as u32;
            self.fill(gateway, shares);
        }
    }

    /// The last status of the order.
    fn end(&mut self, gateway: &mut Gateway, status: &'static str) {
        self.is_open = false;
        self.is_told = true;
        self.say(gateway, status);
    }

    fn step(&mut self, gateway: &mut Gateway) {
        if self.is_told {
            return;
        }
        if !self.is_open {
            let is_inactive = self.was_refused && self.choose(2) == 1;
            return self.end(gateway, if is_inactive { "Inactive" } else { "Cancelled" });
        }
        if self.is_ending {
            return match self.choose(4) {
                0 => self.say(gateway, self.status),
                1 => self.fill_a_part(gateway),
                2 => self.notice(gateway, 399),
                _ => self.end(gateway, "Cancelled"),
            };
        }
        match self.choose(8) {
            0 => self.say(gateway, "Submitted"),
            1 => {
                self.was_held = true;
                self.say(gateway, "Inactive");
            }
            2 => self.fill_a_part(gateway),
            3 => {
                self.fill_a_part(gateway);
                self.say(gateway, "Submitted");
            }
            4 => {
                // After a hold, only the last status proves that the order is over.
                self.notice(gateway, 201);
                self.was_refused = true;
                self.is_ending = self.was_held;
                self.is_open = self.was_held;
            }
            5 => {
                self.notice(gateway, 202);
                self.is_ending = true;
            }
            6 => {
                self.fill(gateway, TOTAL - self.filled);
                self.end(gateway, "Filled");
            }
            _ => self.end(gateway, "Cancelled"),
        }
    }

    fn steps(&mut self, gateway: &mut Gateway) {
        for _ in 0..self.choose(4) {
            self.step(gateway);
        }
    }

    fn cancel(&mut self, gateway: &mut Gateway) {
        let _ = writeln!(self.story, "  (cancel request)");
        self.steps(gateway);
        if !self.is_open {
            // The last status, when it is not sent yet.
            self.step(gateway);
            let code = [10147, 10148][self.choose(2)];
            return self.notice(gateway, code);
        }
        if self.was_refused && self.choose(4) == 3 {
            return; // no answer
        }
        if self.choose(2) == 1 {
            self.notice(gateway, 202);
        }
        if self.choose(3) == 2 {
            self.fill_a_part(gateway);
        }
        self.end(gateway, "Cancelled");
    }

    fn list(&mut self, gateway: &mut Gateway) {
        self.steps(gateway);
        if self.is_open {
            gateway.open_order(CLIENT_ID, self.id, "DU1", "run-1", self.status);
            self.say(gateway, self.status);
        }
        gateway.send("53|1|");
    }

    fn answer(&mut self, gateway: &mut Gateway, request: &[String]) {
        match request[0].as_str() {
            PLACE => {
                self.id = request[1].parse().unwrap();
                self.steps(gateway);
            }
            MANAGED_ACCOUNTS => self.steps(gateway),
            ALL_OPEN_ORDERS => self.list(gateway),
            CANCEL => self.cancel(gateway),
            _ => {}
        }
    }

    /// The rule for an answer that says how the order stands.
    fn check(&self, status: &BrokerOrderStatus) -> Result<(), String> {
        let is_live = status.is_live();
        if !is_live && self.is_open {
            return Err("ended, but the gateway still has the order".into());
        }
        if is_live && self.is_told {
            return Err("open, but the last status says that it ended".into());
        }
        let filled = u64::from(self.filled);
        let shares = (status.filled_quantity, status.remaining_quantity);
        if shares != (filled, u64::from(TOTAL) - filled) {
            return Err(format!("wrong shares, the gateway has {}", self.filled));
        }
        Ok(())
    }
}

/// Ask for the status, and compare the answer with the book.
fn check_status(client: &IbkrClient, id: i32, book: &Mutex<Book>) -> Result<bool, String> {
    let status = client.order_status(id).map_err(|e| e.to_string())?;
    let mut book = book.lock().unwrap();
    let (state, filled) = (status.status, status.filled_quantity);
    let _ = writeln!(book.story, "order_status: {state:?} {filled}");
    book.check(&status)?;
    Ok(status.is_live())
}

fn check_open_orders(client: &IbkrClient, id: i32, book: &Mutex<Book>) -> Result<(), String> {
    let was_open = book.lock().unwrap().is_open;
    let open = client.open_orders().map_err(|e| e.to_string())?;
    let mut book = book.lock().unwrap();
    let _ = writeln!(book.story, "open_orders: {}", open.len());
    match open.iter().find(|order| order.id.0 == id as u64) {
        Some(_) if !was_open => Err("a finished order is in the list".into()),
        Some(order) if book.is_open => book.check(order),
        None if book.is_open => Err("an open order is not in the list".into()),
        // It ended between the two requests of this call.
        Some(_) | None => Ok(()),
    }
}

fn check_cancel(client: &IbkrClient, id: i32, book: &Mutex<Book>) -> Result<(), String> {
    let result = client.cancel_order(id);
    {
        let mut book = book.lock().unwrap();
        let _ = writeln!(book.story, "cancel_order: {result:?}");
        match result {
            Ok(()) if book.is_open => return Err("cancelled, but the gateway has it".into()),
            Ok(()) => {}
            Err(BrokerError::OrderUnconfirmed {
                filled_quantity, ..
            }) if !book.is_told => {
                let is_right = filled_quantity == u64::from(book.filled);
                return is_right
                    .then_some(())
                    .ok_or_else(|| "wrong shares in the error".into());
            }
            Err(_) => return Err("an error after the last status".into()),
        }
    }
    let is_live = check_status(client, id, book)?;
    let text = "cancelled, but the status says open";
    (!is_live).then_some(()).ok_or_else(|| text.into())
}

fn play(client: &IbkrClient, book: &Mutex<Book>, tape: &mut Tape) -> Result<(), String> {
    let choices: Vec<_> = (0..tape.below(40)).map(|_| tape.below(256)).collect();
    *book.lock().unwrap() = Book {
        choices: choices.into_iter(),
        status: "Submitted",
        is_open: true,
        ..Book::default()
    };
    let id = client.submit_order(&limit_order("run-1")).unwrap().0 as i32;
    for _ in 0..=tape.below(5) {
        // The gateway goes on, and all its reports wait in the client.
        client.inner().unwrap().managed_accounts().unwrap();
        let result = match tape.below(4) {
            0 | 1 => check_status(client, id, book).map(|_| ()),
            2 => check_open_orders(client, id, book),
            _ => check_cancel(client, id, book),
        };
        result.map_err(|rule| format!("{rule}\n{}", book.lock().unwrap().story))?;
    }
    Ok(())
}

#[test]
fn no_answer_ends_an_order_that_the_gateway_still_has() {
    let book = Arc::new(Mutex::new(Book::default()));
    let server = Arc::clone(&book);
    let (client, _) = connect(move |gateway, request| {
        server.lock().unwrap().answer(gateway, request);
    });
    play_all(0, 300, 60, |tape| play(&client, &book, tape));
}

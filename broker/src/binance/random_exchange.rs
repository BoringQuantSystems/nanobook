//! Random sequences of orders, answers and restarts against a small exchange.
//!
//! Two brokers share one audit log and one account. The exchange listens on this
//! computer only. It accepts or refuses an order, and then can lose the answer,
//! send an error, or accept the order after the broker looked for it.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::io::Write;
use std::net::TcpListener;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::thread;

use nanobook::Symbol;

use super::tests::{EXCHANGE_TIME, connected_to, read_request};
use super::{BinanceBroker, check_audit_log_for_sequence};
use crate::Broker;
use crate::error::BrokerError;
use crate::random_tape::{Tape, play_all};
use crate::sync::locked;
use crate::types::*;

const CASES: u32 = 150;
const LENGTH: usize = 160;
const SEQUENCES: usize = 4;
/// Marks the orders that have no sequence number.
const WITHOUT_NUMBER: u64 = 9;

/// What happens to one request.
#[derive(Debug, Clone, Copy)]
enum Fate {
    Answered,
    /// The exchange did it. The answer is lost.
    AnswerLost,
    /// The exchange did it and says that it does not know.
    DoneButUnclear,
    /// The exchange did nothing and says that it does not know.
    Unclear,
    NeverArrived,
    /// An order is accepted, or a cancel is done, when the broker is back from
    /// its call.
    Late,
    Refused,
    TooManyRequests,
}

const FATES: [Fate; 8] = [
    Fate::Answered,
    Fate::AnswerLost,
    Fate::DoneButUnclear,
    Fate::Unclear,
    Fate::NeverArrived,
    Fate::Late,
    Fate::Refused,
    Fate::TooManyRequests,
];

#[derive(Debug, Clone)]
struct ModelOrder {
    symbol: &'static str,
    id: u64,
    client_order_id: String,
    status: &'static str,
    executed: u64,
    created: u64,
}

impl ModelOrder {
    const QUANTITY: u64 = 3;

    fn is_live(&self) -> bool {
        matches!(self.status, "NEW" | "PARTIALLY_FILLED")
    }

    /// Every client order id in this test ends with the sequence number.
    fn sequence(&self) -> u64 {
        let (_, number) = self.client_order_id.rsplit_once('-').unwrap();
        number.parse().unwrap()
    }

    fn json(&self) -> String {
        format!(
            r#"{{"symbol":"{}USDT","orderId":{},"clientOrderId":"{}","side":"BUY","status":"{}","origQty":"{}","executedQty":"{}","cummulativeQuoteQty":"0","time":{}}}"#,
            self.symbol,
            self.id,
            self.client_order_id,
            self.status,
            Self::QUANTITY,
            self.executed,
            self.created
        )
    }
}

#[derive(Default)]
struct Exchange {
    clock: u64,
    orders: Vec<ModelOrder>,
    /// Requests that the exchange carries out later.
    late: Vec<(String, BTreeMap<String, String>)>,
    /// The next requests get these fates, and the ones after them an answer.
    fates: VecDeque<Fate>,
    story: Vec<String>,
}

fn symbol_of(parameters: &BTreeMap<String, String>) -> &'static str {
    match parameters.get("symbol").map(String::as_str) {
        Some("BTCUSDT") => "BTC",
        Some("ETHUSDT") => "ETH",
        other => panic!("unknown pair {other:?}"),
    }
}

impl Exchange {
    fn position(&self, parameters: &BTreeMap<String, String>) -> Option<usize> {
        let symbol = symbol_of(parameters);
        self.orders.iter().rposition(|order| {
            order.symbol == symbol
                && match parameters.get("orderId") {
                    Some(id) => order.id.to_string() == *id,
                    None => Some(&order.client_order_id) == parameters.get("origClientOrderId"),
                }
        })
    }

    fn carry_out(&mut self, method: &str, parameters: &BTreeMap<String, String>) -> (u16, String) {
        let refusal = |code: i64, text: &str| (400, format!(r#"{{"code":{code},"msg":"{text}"}}"#));
        match method {
            "POST" => {
                let client_order_id = parameters["newClientOrderId"].clone();
                let symbol = symbol_of(parameters);
                let of_pair = || self.orders.iter().filter(|order| order.symbol == symbol);
                if of_pair().any(|o| o.is_live() && o.client_order_id == client_order_id) {
                    return refusal(-2010, "Duplicate order sent.");
                }
                self.orders.push(ModelOrder {
                    symbol,
                    // Each pair counts its own orders.
                    id: 1 + of_pair().count() as u64,
                    client_order_id,
                    status: "NEW",
                    executed: 0,
                    created: self.clock,
                });
                (200, self.orders.last().unwrap().json())
            }
            "GET" => match self.position(parameters) {
                Some(at) => (200, self.orders[at].json()),
                None => refusal(-2013, "Order does not exist."),
            },
            "DELETE" => match self.position(parameters) {
                Some(at) if self.orders[at].is_live() => {
                    self.orders[at].status = "CANCELED";
                    (200, self.orders[at].json())
                }
                _ => refusal(-2011, "Unknown order sent."),
            },
            other => panic!("unknown method {other}"),
        }
    }

    /// The answer to a request. `None` closes the connection without one.
    fn answer(&mut self, request: &str) -> Option<(u16, String)> {
        self.clock += 1;
        let (head, body) = request.split_once("\r\n\r\n").unwrap_or((request, ""));
        let mut words = head.split(' ');
        let (method, target) = (words.next()?, words.next()?);
        let (path, query) = target.split_once('?').unwrap_or((target, body));
        let parameters: BTreeMap<String, String> = query
            .split('&')
            .filter_map(|pair| pair.split_once('='))
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect();
        let fate = self.fates.pop_front().unwrap_or(Fate::Answered);
        self.story.push(format!("    {method} {path}: {fate:?}"));
        let unclear = (504, r#"{"code":-1007,"msg":"Timeout"}"#.to_string());
        if path != "/api/v3/order" {
            return match fate {
                Fate::Answered if path == "/api/v3/time" => {
                    Some((200, format!(r#"{{"serverTime":{}}}"#, self.clock)))
                }
                Fate::Answered => {
                    let open = self.orders.iter().filter(|order| order.is_live());
                    let list: Vec<String> = open.map(ModelOrder::json).collect();
                    Some((200, format!("[{}]", list.join(","))))
                }
                Fate::TooManyRequests => Some((429, String::new())),
                Fate::AnswerLost | Fate::NeverArrived => None,
                _ => Some(unclear),
            };
        }
        match fate {
            Fate::Answered => Some(self.carry_out(method, &parameters)),
            Fate::AnswerLost => {
                self.carry_out(method, &parameters);
                None
            }
            Fate::DoneButUnclear => {
                self.carry_out(method, &parameters);
                Some(unclear)
            }
            Fate::Unclear => Some(unclear),
            Fate::NeverArrived => None,
            Fate::Late => {
                self.late.push((method.to_string(), parameters));
                None
            }
            Fate::Refused => Some((400, r#"{"code":-2010,"msg":"No balance"}"#.into())),
            Fate::TooManyRequests => Some((429, String::new())),
        }
    }

    fn carry_out_late_requests(&mut self) {
        for (method, parameters) in std::mem::take(&mut self.late) {
            self.clock += 1;
            self.carry_out(&method, &parameters);
        }
    }

    fn order(&self, symbol: Symbol, id: OrderId) -> Option<&ModelOrder> {
        self.orders
            .iter()
            .find(|order| order.id == id.0 && order.symbol == symbol.as_str())
    }
}

/// Listen on this computer and answer from `exchange` until the test ends.
fn listen(exchange: &Arc<Mutex<Exchange>>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let exchange = Arc::clone(exchange);
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            let request = read_request(&mut stream);
            let Some((status, body)) = locked(&exchange).answer(&request) else {
                continue;
            };
            let length = body.len();
            let _ = write!(
                stream,
                "HTTP/1.1 {status} X\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n{body}"
            );
        }
    });
    url
}

/// A broker and what it was told.
struct Desk {
    broker: BinanceBroker,
    /// Orders that this broker, or the one whose cache it read, knows by id.
    known: BTreeSet<(Symbol, u64)>,
}

struct Play<'a> {
    exchange: &'a Mutex<Exchange>,
    url: &'a str,
    directory: &'a Path,
    desks: [Desk; 2],
    /// What the saved caches hold.
    saved: [Option<BTreeSet<(Symbol, u64)>>; 2],
    /// Sequence numbers of attempts whose outcome a broker could not tell.
    unclear: BTreeSet<u64>,
}

fn desk(url: &str, directory: &Path) -> Desk {
    Desk {
        broker: connected_to(url).with_audit_log_path(directory.join("audit.jsonl")),
        known: BTreeSet::new(),
    }
}

fn order_of(sequence: u64, has_own_id: bool) -> BrokerOrder {
    let symbol = ["BTC", "ETH"][sequence as usize % 2];
    let own = || ClientOrderId::new(format!("own-{sequence}")).unwrap();
    BrokerOrder {
        symbol: Symbol::new(symbol),
        side: BrokerSide::Buy,
        quantity: ModelOrder::QUANTITY,
        order_type: BrokerOrderType::Limit(nanobook::Price(10_000)),
        client_order_id: has_own_id.then(own),
    }
}

impl Play<'_> {
    fn tell(&self, line: String) {
        locked(self.exchange).story.push(line);
    }

    fn cache_file(&self, which: usize) -> std::path::PathBuf {
        self.directory.join(format!("cache-{which}.json"))
    }

    fn step(&mut self, tape: &mut Tape) -> Result<(), String> {
        let which = tape.below(2);
        let action = tape.below(12);
        let fates: VecDeque<Fate> = (0..tape.below(5))
            .map(|_| FATES[tape.below(FATES.len())])
            .collect();
        locked(self.exchange).fates = fates;
        let result = match action {
            0..=2 => self.submit(tape, which),
            3 => self.submit_at_the_same_time(tape),
            4 | 5 => self.cancel(tape, which),
            6 => self.ask(tape, which),
            7 => self.poll(which),
            8 => self.reconcile(which),
            9 => self.save_or_load(tape, which),
            10 => self.submit_without_number(which),
            _ => self.restart(tape, which),
        };
        {
            let mut exchange = locked(self.exchange);
            exchange.fates.clear();
            exchange.carry_out_late_requests();
            let count = exchange.orders.len();
            if count > 0 && tape.one_in(3) {
                let order = &mut exchange.orders[tape.below(count)];
                if order.is_live() {
                    order.executed += 1;
                    order.status = match tape.below(3) {
                        _ if order.executed == ModelOrder::QUANTITY => "FILLED",
                        2 => "EXPIRED",
                        _ => "PARTIALLY_FILLED",
                    };
                }
            }
        }
        result?;
        self.check()
    }

    /// Take in one result of a submit.
    fn note_result(
        &mut self,
        which: usize,
        order: &BrokerOrder,
        sequence: u64,
        result: Result<OrderId, BrokerError>,
    ) -> Result<(), String> {
        self.tell(format!("  broker {which}, number {sequence}: {result:?}"));
        match result {
            Ok(id) => {
                let exchange = locked(self.exchange);
                let Some(real) = exchange.order(order.symbol, id) else {
                    return Err(format!("order {} does not exist", id.0));
                };
                if real.sequence() != sequence {
                    return Err(format!("{real:?} is not the order of number {sequence}"));
                }
                self.desks[which].known.insert((order.symbol, id.0));
            }
            Err(error) if error.order_may_be_live() => {
                self.unclear.insert(sequence);
            }
            Err(_) => {}
        }
        Ok(())
    }

    /// Accepted orders for a number, and requests that will be accepted later.
    fn accepted(&self, sequence: u64) -> usize {
        let exchange = locked(self.exchange);
        let ending = format!("-{sequence}");
        let late = exchange.late.iter().filter(|(method, parameters)| {
            method == "POST" && parameters["newClientOrderId"].ends_with(&ending)
        });
        let orders = exchange.orders.iter();
        late.count() + orders.filter(|o| o.sequence() == sequence).count()
    }

    fn submit(&mut self, tape: &mut Tape, which: usize) -> Result<(), String> {
        let sequence = tape.below(SEQUENCES) as u64;
        let order = order_of(sequence, tape.one_in(2));
        self.tell(format!("broker {which} submits number {sequence}"));
        let before = self.accepted(sequence);
        let was_taken = self.is_taken(sequence);
        let result = self.desks[which]
            .broker
            .submit_order_with_sequence(&order, Some(sequence));
        if matches!(result, Err(BrokerError::DuplicateOrder { .. })) && !was_taken {
            return Err(format!("number {sequence} was free: {result:?}"));
        }
        let is_new = self.accepted(sequence) > before;
        if let Err(error) = &result
            && !error.order_may_be_live()
            && is_new
        {
            return Err(format!("an order went out in spite of {error:?}"));
        }
        self.note_result(which, &order, sequence, result)
    }

    /// Only the client order id protects such an order, and the exchange accepts
    /// the id again after its order ended.
    fn submit_without_number(&mut self, which: usize) -> Result<(), String> {
        self.tell(format!("broker {which} submits without a number"));
        let before = locked(self.exchange).clock;
        let order = order_of(WITHOUT_NUMBER, true);
        let result = self.desks[which].broker.submit_order(&order);
        if let Ok(id) = result {
            let exchange = locked(self.exchange);
            let real = exchange.order(order.symbol, id);
            if real.is_none_or(|real| real.created <= before) {
                return Err(format!("{result:?}, but that order is {real:?}"));
            }
        }
        self.note_result(which, &order, WITHOUT_NUMBER, result)
    }

    fn submit_at_the_same_time(&mut self, tape: &mut Tape) -> Result<(), String> {
        let sequence = tape.below(SEQUENCES) as u64;
        let orders = [0, 1].map(|_| order_of(sequence, tape.one_in(2)));
        self.tell(format!("both brokers submit number {sequence}"));
        let [first, second] = &self.desks;
        let results = thread::scope(|scope| {
            [(first, &orders[0]), (second, &orders[1])]
                .map(|(desk, order)| {
                    scope.spawn(|| {
                        desk.broker
                            .submit_order_with_sequence(order, Some(sequence))
                    })
                })
                .map(|call| call.join().unwrap())
        });
        for (which, result) in results.into_iter().enumerate() {
            self.note_result(which, &orders[which], sequence, result)?;
        }
        Ok(())
    }

    fn pick(&self, tape: &mut Tape, which: usize) -> Option<(Symbol, OrderId)> {
        let known = &self.desks[which].known;
        let at = tape.below(known.len().max(1));
        known
            .iter()
            .nth(at)
            .map(|&(symbol, id)| (symbol, OrderId(id)))
    }

    fn cancel(&mut self, tape: &mut Tape, which: usize) -> Result<(), String> {
        let Some((symbol, id)) = self.pick(tape, which) else {
            return Ok(());
        };
        let names_symbol = tape.one_in(2);
        self.tell(format!("broker {which} cancels {symbol} {}", id.0));
        let live = |exchange: &Exchange| -> Vec<(String, u64)> {
            let orders = exchange.orders.iter().filter(|order| order.is_live());
            orders.map(|o| (o.symbol.to_string(), o.id)).collect()
        };
        let before = live(&locked(self.exchange));
        let broker = &self.desks[which].broker;
        let result = if names_symbol {
            broker.cancel_order_in(&symbol, id)
        } else {
            broker.cancel_order(id)
        };
        self.tell(format!("  {result:?}"));
        let exchange = locked(self.exchange);
        let after = live(&exchange);
        for (other, number) in before.into_iter().filter(|order| !after.contains(order)) {
            if (other.as_str(), number) != (symbol.as_str(), id.0) {
                return Err(format!("the cancel hit {other} {number}"));
            }
        }
        if result.is_ok() && after.contains(&(symbol.to_string(), id.0)) {
            return Err("Ok, but the order is live".into());
        }
        Ok(())
    }

    fn ask(&mut self, tape: &mut Tape, which: usize) -> Result<(), String> {
        let Some((symbol, id)) = self.pick(tape, which) else {
            return Ok(());
        };
        let result = self.desks[which].broker.order_status(id);
        self.tell(format!(
            "broker {which} asks for {symbol} {}: {result:?}",
            id.0
        ));
        let exchange = locked(self.exchange);
        let real = exchange.order(symbol, id).unwrap();
        match result {
            Ok(told)
                if (told.symbol, told.status.is_live(), told.filled_quantity)
                    != (Some(symbol), real.is_live(), real.executed) =>
            {
                Err(format!("the truth is {real:?}"))
            }
            _ => Ok(()),
        }
    }

    fn poll(&mut self, which: usize) -> Result<(), String> {
        let broker = &self.desks[which].broker;
        broker.set_last_orders_poll(None);
        let result = broker.poll_open_orders();
        self.tell(format!("broker {which} polls: {result:?}"));
        match result {
            Ok(()) => self.every_live_order_is_on_record(which),
            Err(_) => Ok(()),
        }
    }

    fn reconcile(&mut self, which: usize) -> Result<(), String> {
        let broker = &mut self.desks[which].broker;
        let result = broker.reconcile_state();
        broker.unblock_reconciliation();
        self.tell(format!("broker {which} reconciles: {result:?}"));
        if !result.is_ok_and(|report| report.discrepancies.is_empty()) {
            return Ok(());
        }
        self.every_live_order_is_on_record(which)?;
        let exchange = locked(self.exchange);
        for (id, order) in locked(&self.desks[which].broker.order_cache).all() {
            let real = exchange.order(order.symbol, id).unwrap();
            if order.status.is_live() && !real.is_live() {
                return Err(format!("no discrepancy, but {real:?} counts as live"));
            }
        }
        Ok(())
    }

    fn save_or_load(&mut self, tape: &mut Tape, which: usize) -> Result<(), String> {
        let file = tape.below(2);
        let path = self.cache_file(file);
        let is_save = tape.one_in(2);
        let verb = if is_save { "writes" } else { "reads" };
        self.tell(format!("broker {which} {verb} cache {file}"));
        let desk = &mut self.desks[which];
        if is_save {
            desk.broker.save_cache_to_disk(&path).unwrap();
            self.saved[file] = Some(desk.known.clone());
        } else {
            desk.broker.load_cache_from_disk(&path).unwrap();
            desk.known.extend(self.saved[file].iter().flatten());
        }
        Ok(())
    }

    /// The program ended, perhaps in the middle of a line, and starts again.
    fn restart(&mut self, tape: &mut Tape, which: usize) -> Result<(), String> {
        self.tell(format!("broker {which} starts again"));
        if tape.one_in(3) {
            let path = self.directory.join("audit.jsonl");
            let mut file = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
                .unwrap();
            file.write_all(br#"{"event_type":"order_intent","sequence":1"#)
                .unwrap();
        }
        self.desks[which] = desk(self.url, self.directory);
        Ok(())
    }

    fn every_live_order_is_on_record(&self, which: usize) -> Result<(), String> {
        let exchange = locked(self.exchange);
        // The list was right when it was read. Something can have come later.
        for real in exchange.orders.iter().filter(|order| order.is_live()) {
            if !self.is_on_record(which, real) {
                return Err(format!("broker {which} does not know {real:?}"));
            }
        }
        Ok(())
    }

    fn is_on_record(&self, which: usize, real: &ModelOrder) -> bool {
        locked(&self.desks[which].broker.order_cache)
            .all()
            .any(|(id, order)| {
                (id.0, order.symbol.as_str()) == (real.id, real.symbol) && order.status.is_live()
            })
    }

    fn is_taken(&self, sequence: u64) -> bool {
        check_audit_log_for_sequence(&self.directory.join("audit.jsonl"), sequence).unwrap()
    }

    /// What holds after every step.
    fn check(&self) -> Result<(), String> {
        for sequence in 0..SEQUENCES as u64 {
            let accepted = self.accepted(sequence);
            if accepted > 1 {
                return Err(format!("{accepted} orders have number {sequence}"));
            }
            let is_taken = self.is_taken(sequence);
            let should_be = accepted == 1 || self.unclear.contains(&sequence);
            if is_taken != should_be {
                return Err(format!("number {sequence}: the log says {is_taken}"));
            }
        }
        let exchange = locked(self.exchange);
        for (which, desk) in self.desks.iter().enumerate() {
            for &(symbol, id) in &desk.known {
                let real = exchange.order(symbol, OrderId(id)).unwrap();
                if real.is_live() && !self.is_on_record(which, real) {
                    return Err(format!("broker {which} forgot {real:?}"));
                }
            }
        }
        Ok(())
    }
}

fn play(exchange: &Mutex<Exchange>, url: &str, tape: &mut Tape) -> Result<(), String> {
    *locked(exchange) = Exchange {
        clock: EXCHANGE_TIME,
        ..Exchange::default()
    };
    let directory = tempfile::tempdir().unwrap();
    let mut play = Play {
        exchange,
        url,
        directory: directory.path(),
        desks: [0, 1].map(|_| desk(url, directory.path())),
        saved: [None, None],
        unclear: BTreeSet::new(),
    };
    while tape.is_running() {
        play.step(tape).map_err(|rule| {
            let story = locked(exchange).story.join("\n");
            format!("{story}\nBROKEN: {rule}")
        })?;
    }
    Ok(())
}

#[test]
fn random_answers_and_restarts_never_send_an_order_twice_or_lose_one() {
    let exchange = Arc::new(Mutex::new(Exchange::default()));
    let url = listen(&exchange);
    play_all(0, CASES, LENGTH, |tape| play(&exchange, &url, tape));
}

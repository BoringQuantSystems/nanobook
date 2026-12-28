//! Random orders of runs, crashes, kills and recoveries.
//!
//! [`World`] is a simulated broker that knows the truth: every order, its end and
//! the positions of two accounts. Two API clients use order numbers that repeat,
//! and all accounts share one audit log. The rebalancer talks to it through a
//! [`Link`], and a random tape decides what happens: how an order ends, whether a
//! report gets lost, when the program dies and where the log is cut then. A sent
//! order can arrive much later, when other programs have run already. After every
//! step the log and the answers of the rebalancer must agree with the truth.
//!
//! No order leaves the test: the world exists only in memory.

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, SystemTime};

use nanobook::Symbol;
use nanobook_broker::error::BrokerError;
use nanobook_broker::ibkr::orders::{OrderOutcome, OrderResult};
use nanobook_broker::types::{
    Account, BrokerOrder, BrokerOrderStatus, OrderId, OrderState, Position, Quote,
};
use nanobook_broker::{Broker, BrokerSide, ClientOrderId};

use crate::audit::{EventAccounts, FREE_SPACE, parse_audit_events};
use crate::broker::{BrokerGateway, BrokerResult};
use crate::config::Config;
use crate::execution::{RunOptions, ShutdownFlag, run_with_client};
use crate::kill::{DanglingOrder, verify_no_dangling_orders};
use crate::random_tape::{Tape, play_all};
use crate::recovery::{RecoveryAction, recover_with};
use crate::settle::settle_orders;
use crate::target::TargetSpec;

const ACCOUNTS: [&str; 2] = ["DU1", "DU2"];
const SYMBOLS: [&str; 2] = ["A", "B"];
/// A share costs 100 dollars and the equity stays at 1,000,000 dollars.
const PRICE_CENTS: i64 = 10_000;
const EQUITY_CENTS: i64 = 100_000_000;

#[derive(Debug, Clone, Copy, PartialEq)]
enum Life {
    /// Sent, but the broker does not have it yet.
    OnItsWay,
    Working,
    Held,
    Filled,
    Cancelled,
    Refused,
}

#[derive(Debug, Clone)]
struct TrueOrder {
    account: &'static str,
    client: i32,
    id: i32,
    /// The client order id. An order of another program has none.
    reference: Option<String>,
    symbol: &'static str,
    /// Shares, below 0 for a sale.
    shares: i64,
    filled: i64,
    life: Life,
    /// When it arrives at the broker, if it was sent over a dying connection.
    arrives: u64,
    /// The broker lists only the orders of the current day.
    is_of_today: bool,
    /// The broker has listed it as open.
    is_listed: bool,
}

impl TrueOrder {
    fn is_over(&self) -> bool {
        matches!(self.life, Life::Filled | Life::Cancelled | Life::Refused)
    }

    fn is_open(&self) -> bool {
        matches!(self.life, Life::Working | Life::Held)
    }

    fn status(&self) -> BrokerOrderStatus {
        BrokerOrderStatus {
            id: OrderId(self.id as u64),
            symbol: Some(Symbol::new(self.symbol)),
            status: match self.life {
                Life::Held => OrderState::Held,
                Life::Filled => OrderState::Filled,
                Life::Cancelled => OrderState::Cancelled,
                Life::Refused => OrderState::Rejected,
                _ if self.filled > 0 => OrderState::PartiallyFilled,
                _ => OrderState::Submitted,
            },
            filled_quantity: self.filled as u64,
            remaining_quantity: (self.shares.abs() - self.filled) as u64,
            avg_fill_price_cents: if self.filled > 0 { PRICE_CENTS } else { 0 },
            client_order_id: self.reference.clone(),
        }
    }
}

/// Unwinds out of the rebalancer. It writes nothing more after that.
struct Crash;

#[derive(Default)]
struct World {
    tape: Tape,
    now: u64,
    orders: Vec<TrueOrder>,
    /// Shares by account and symbol.
    positions: BTreeMap<(&'static str, &'static str), i64>,
    next_ids: BTreeMap<i32, i32>,
    log: PathBuf,
    /// The program may die in this step.
    is_mortal: bool,
    /// It is dead already, and wrote nothing after this many bytes for sure.
    died_at: Option<u64>,
    /// Events of the log that were compared with the truth. A later order can
    /// have the same client order id, so each event is compared once.
    checked: usize,
    /// A crash or a full disk left half a line in the log.
    is_torn: bool,
    /// The first broken rule.
    broken: Option<String>,
    /// Orders of other clients in the last list that could show them.
    others_shown: usize,
    sent: usize,
    crashes: usize,
    story: String,
}

impl World {
    fn tell(&mut self, text: &str) {
        let _ = writeln!(self.story, "{:>7} ms  {text}", self.now);
    }

    fn require(&mut self, holds: bool, rule: impl Into<String>) {
        if !holds && self.broken.is_none() {
            let rule = rule.into();
            self.tell(&format!("BROKEN: {rule}"));
            self.broken = Some(rule);
        }
    }

    fn held(&self, account: &'static str, symbol: &'static str) -> i64 {
        let held = self.positions.get(&(account, symbol));
        held.copied().unwrap_or_default()
    }

    /// The connection is gone. No wait is long enough for each order that is on
    /// its way then: one in four needs up to 50 s, which is several commands.
    fn leave_on_its_way(&mut self, index: usize) {
        let unit = if self.tape.one_in(4) { 200 } else { 10 };
        let arrives = self.now + self.tape.below(250) as u64 * unit;
        self.orders[index].arrives = arrives;
        self.orders[index].life = Life::OnItsWay;
        self.tell(&format!("the order arrives at {arrives}"));
    }

    fn log_length(&self) -> u64 {
        std::fs::metadata(&self.log).map_or(0, |log| log.len())
    }

    /// Fill up to `shares` more of an order.
    fn fill(&mut self, index: usize, shares: i64) {
        let order = &mut self.orders[index];
        let shares = shares.min(order.shares.abs() - order.filled);
        order.filled += shares;
        if order.filled == order.shares.abs() {
            order.life = Life::Filled;
        }
        let key = (order.account, order.symbol);
        *self.positions.entry(key).or_default() += shares * order.shares.signum();
        let text = format!("filled {shares}: {:?}", self.orders[index]);
        self.tell(&text);
    }

    /// Time passes. Orders arrive, and the market can act on the open ones.
    fn pass(&mut self, ms: u64) {
        self.now += ms;
        for index in 0..self.orders.len() {
            let order = &self.orders[index];
            if order.life == Life::OnItsWay && order.arrives <= self.now {
                self.orders[index].life = Life::Working;
                let text = format!("arrived: {:?}", self.orders[index]);
                self.tell(&text);
            }
            if !self.orders[index].is_open() {
                continue;
            }
            match self.tape.below(24) {
                20 => self.orders[index].life = Life::Held,
                21 => self.fill(index, i64::MAX),
                22 => self.fill(index, 37),
                23 => {
                    self.orders[index].life = Life::Cancelled;
                    self.tell("the broker cancels an order");
                }
                _ => {}
            }
        }
    }

    /// Every call of the rebalancer takes time, can fail and can be its last.
    fn call(&mut self, name: &str) -> BrokerResult<()> {
        let length = self.log_length();
        if self.died_at.is_some() {
            resume_unwind(Box::new(Crash));
        }
        self.tell(name);
        let ms = 10 + self.tape.below(4) as u64 * 100;
        self.pass(ms);
        if self.is_mortal && self.tape.one_in(24) {
            self.crashes += 1;
            self.tell("the program dies");
            self.died_at = Some(length);
            if self.tape.one_in(2) {
                resume_unwind(Box::new(Crash));
            }
            // It dies while it works with the answer.
        }
        if self.tape.one_in(30) {
            self.tell("the answer is lost");
            return Err(BrokerError::Connection("the answer is lost".into()));
        }
        Ok(())
    }

    fn check_send(&mut self, order: &TrueOrder, target: Option<i64>) {
        let events = parse_audit_events(&self.log).unwrap_or_default();
        let announced = events.last().is_some_and(|event| {
            matches!(event.event.as_str(), "order_intent" | "order_sending")
                && event.data["client_order_id"].as_str() == order.reference.as_deref()
                && event.data["account"].as_str() == Some(order.account)
        });
        self.require(announced, "an order is in the log before it is sent");
        let twin = self
            .orders
            .iter()
            .find(|other| {
                !other.is_over() && other.account == order.account && other.symbol == order.symbol
            })
            .cloned();
        self.require(
            twin.is_none(),
            format!("no order goes out next to a live one: {twin:?}"),
        );
        let held = self.held(order.account, order.symbol);
        let after = held + order.shares;
        let target = target.unwrap_or_default();
        let is_closer = (target - after).abs() < (target - held).abs();
        let is_past_the_target = (after - target).signum() * (held - target).signum() < 0;
        self.require(
            is_closer && !is_past_the_target,
            format!("an order moves the position to the target: {held} to {after}, not {target}"),
        );
    }
}

/// The connection of one program: an account, and an API client number.
struct Link<'a> {
    world: &'a RefCell<World>,
    account: &'static str,
    client: i32,
    /// Target shares, for the check of each order.
    target: BTreeMap<&'static str, i64>,
    has_read_open_orders: Cell<bool>,
    shutdown: ShutdownFlag,
}

impl Link<'_> {
    fn call(&self, name: &str) -> BrokerResult<()> {
        self.world.borrow_mut().call(name)
    }

    fn list(&self, keep: impl Fn(&TrueOrder) -> bool) -> Vec<BrokerOrderStatus> {
        let mut world = self.world.borrow_mut();
        let orders = world.orders.iter_mut();
        let list: Vec<_> = orders
            .filter(|order| order.account == self.account && order.is_open() && keep(order))
            .map(|order| {
                order.is_listed = true;
                order.status()
            })
            .collect();
        let ids: Vec<_> = list.iter().map(|order| order.id.0).collect();
        world.tell(&format!("  open: {ids:?}"));
        list
    }

    fn note_others(&self) {
        let mut world = self.world.borrow_mut();
        let is_of_others = |order: &&TrueOrder| {
            order.account == self.account && order.client != self.client && order.is_open()
        };
        world.others_shown = world.orders.iter().filter(is_of_others).count();
    }

    fn held(&self) -> Vec<Position> {
        let world = self.world.borrow();
        let held = world.positions.iter();
        held.filter(|((account, _), quantity)| *account == self.account && **quantity != 0)
            .map(|((_, symbol), quantity)| Position {
                symbol: Symbol::new(symbol),
                quantity: *quantity,
                avg_cost_cents: PRICE_CENTS,
                market_value_cents: quantity * PRICE_CENTS,
                unrealized_pnl_cents: 0,
            })
            .collect()
    }

    fn balance() -> Account {
        Account {
            equity_cents: EQUITY_CENTS,
            buying_power_cents: EQUITY_CENTS,
            cash_cents: EQUITY_CENTS,
            gross_position_value_cents: 0,
        }
    }
}

impl BrokerGateway for Link<'_> {
    fn account_summary(&self) -> BrokerResult<Account> {
        self.call("read the balance")?;
        self.world.borrow_mut().require(
            self.has_read_open_orders.get(),
            "a balance from before the open orders can miss a fill",
        );
        Ok(Self::balance())
    }

    fn positions(&self) -> BrokerResult<Vec<Position>> {
        self.call("read the positions")?;
        Ok(self.held())
    }

    fn prices(&self, _symbols: &[Symbol]) -> BrokerResult<Vec<(Symbol, i64)>> {
        unreachable!("a run works with quotes")
    }

    fn quotes(&self, symbols: &[Symbol]) -> BrokerResult<Vec<Quote>> {
        self.call("read the quotes")?;
        Ok(symbols.iter().map(quote_of).collect())
    }

    fn open_orders(&self) -> BrokerResult<Vec<BrokerOrderStatus>> {
        self.call("read the open orders")?;
        self.has_read_open_orders.set(true);
        Ok(self.list(|_| true))
    }

    fn execute_limit_order(
        &self,
        symbol: Symbol,
        side: BrokerSide,
        shares: u64,
        _limit_price_cents: i64,
        client_order_id: Option<&ClientOrderId>,
        _timeout: Duration,
        stop: &dyn Fn() -> bool,
    ) -> BrokerResult<OrderResult> {
        let symbol_name = SYMBOLS.into_iter().find(|s| *s == symbol.as_str()).unwrap();
        let mut world = self.world.borrow_mut();
        if world.died_at.is_some() {
            resume_unwind(Box::new(Crash));
        }
        if stop() {
            return Err(BrokerError::Stopped);
        }
        let id = world.next_ids.entry(self.client).or_insert(100);
        *id += 1;
        let id = *id;
        let signed = match side {
            BrokerSide::Buy => shares as i64,
            BrokerSide::Sell => -(shares as i64),
        };
        let order = TrueOrder {
            account: self.account,
            client: self.client,
            id,
            reference: client_order_id.map(|id| id.as_str().to_string()),
            symbol: symbol_name,
            shares: signed,
            filled: 0,
            life: Life::Working,
            arrives: 0,
            is_of_today: true,
            is_listed: false,
        };
        world.check_send(&order, self.target.get(symbol_name).copied());
        world.tell(&format!("sent: {order:?}"));
        world.sent += 1;
        world.orders.push(order);
        let index = world.orders.len() - 1;
        let id = world.orders[index].id;

        let choice = world.tape.below(16);
        let part = 1 + world.tape.below(200) as i64;
        world.now += 100;
        if world.tape.one_in(6) {
            self.shutdown.request_shutdown();
            world.tell("stop requested");
        }
        let end = |world: &mut World, life: Life| {
            if !world.orders[index].is_over() {
                world.orders[index].life = life;
            }
        };
        match choice {
            9 => {
                world.fill(index, part);
                end(&mut world, Life::Cancelled);
            }
            10 => end(&mut world, Life::Cancelled),
            11 => {
                end(&mut world, Life::Refused);
                return Err(BrokerError::OrderRejected {
                    order_id: u64::try_from(id).ok(),
                    reason: "refused".into(),
                });
            }
            12 => {
                // It works on, and nobody knows.
                world.tell("no confirmation");
                return Err(BrokerError::OrderUnconfirmed {
                    order_id: u64::try_from(id).ok(),
                    filled_quantity: 0,
                    reason: "no final report".into(),
                });
            }
            13 => {
                world.tell("connection lost");
                world.leave_on_its_way(index);
                return Err(BrokerError::ConnectionLost {
                    order_id: id,
                    filled_quantity: 0,
                });
            }
            14 | 15 if world.is_mortal => {
                world.crashes += 1;
                world.died_at = Some(world.log_length());
                world.tell("the program dies");
                world.leave_on_its_way(index);
                resume_unwind(Box::new(Crash));
            }
            _ => world.fill(index, i64::MAX),
        }
        if world.is_mortal && world.tape.one_in(12) {
            world.crashes += 1;
            world.died_at = Some(world.log_length());
            world.tell("the program dies after the answer");
        }
        let order = &world.orders[index];
        Ok(OrderResult {
            symbol,
            order_id: id,
            filled_shares: order.filled,
            avg_fill_price: PRICE_CENTS as f64 / 100.0,
            commission: 0.0,
            status: match order.filled {
                0 => OrderOutcome::Cancelled,
                n if n == shares as i64 => OrderOutcome::Filled,
                _ => OrderOutcome::PartialFill,
            },
        })
    }
}

fn quote_of(symbol: &Symbol) -> Quote {
    Quote {
        symbol: *symbol,
        bid_cents: PRICE_CENTS,
        ask_cents: PRICE_CENTS,
        last_cents: PRICE_CENTS,
        volume: 0,
        timestamp: SystemTime::now(),
    }
}

impl Broker for Link<'_> {
    fn connect(&mut self) -> BrokerResult<()> {
        Ok(())
    }

    fn disconnect(&mut self) -> BrokerResult<()> {
        Ok(())
    }

    fn positions(&self) -> BrokerResult<Vec<Position>> {
        BrokerGateway::positions(self)
    }

    fn account(&self) -> BrokerResult<Account> {
        self.account_summary()
    }

    fn submit_order(&self, _order: &BrokerOrder) -> BrokerResult<OrderId> {
        unreachable!("neither a kill nor a recovery sends an order")
    }

    fn order_status(&self, _id: OrderId) -> BrokerResult<BrokerOrderStatus> {
        unreachable!("a number does not name an order for sure")
    }

    fn open_orders(&self) -> BrokerResult<Vec<BrokerOrderStatus>> {
        self.call("read the open orders of this client")?;
        Ok(self.list(|order| order.client == self.client))
    }

    fn all_open_orders(&self) -> BrokerResult<Vec<BrokerOrderStatus>> {
        self.call("read all open orders")?;
        self.note_others();
        Ok(self.list(|_| true))
    }

    fn open_orders_of_others(&self) -> BrokerResult<Vec<BrokerOrderStatus>> {
        self.call("read the open orders of others")?;
        self.note_others();
        Ok(self.list(|order| order.client != self.client))
    }

    fn cancel_order(&self, id: OrderId) -> BrokerResult<()> {
        self.call(&format!("cancel {}", id.0))?;
        let mut world = self.world.borrow_mut();
        let is_meant = |order: &TrueOrder| order.client == self.client && order.id as u64 == id.0;
        let Some(index) = world.orders.iter().position(is_meant) else {
            return Err(BrokerError::CancelReject {
                order_id: id.0 as i32,
                reason: "not found".into(),
            });
        };
        let is_own = world.orders[index].account == self.account;
        world.require(is_own, "a cancel stays in its account");
        if world.tape.one_in(8) {
            return Err(BrokerError::OrderUnconfirmed {
                order_id: Some(id.0),
                filled_quantity: 0,
                reason: "no answer to the cancel".into(),
            });
        }
        if world.orders[index].is_open() {
            world.orders[index].life = Life::Cancelled;
        }
        Ok(())
    }

    fn find_order(
        &self,
        symbol: &Symbol,
        client_order_id: &str,
    ) -> BrokerResult<Option<BrokerOrderStatus>> {
        self.call(&format!("look up {client_order_id}"))?;
        let mut world = self.world.borrow_mut();
        let is_meant = |order: &&TrueOrder| {
            order.account == self.account
                && order.symbol == symbol.as_str()
                && order.reference.as_deref() == Some(client_order_id)
                && order.is_of_today
                && order.life != Life::OnItsWay
                // An order that ended without a fill can lack a record.
                && (order.is_open() || order.filled > 0 || order.life == Life::Refused)
        };
        let found: Vec<TrueOrder> = world.orders.iter().filter(is_meant).cloned().collect();
        world.tell(&format!("  found: {found:?}"));
        match found.as_slice() {
            [] => Ok(None),
            [order] => Ok(Some(BrokerOrderStatus {
                // The records of a finished order do not show its number.
                id: OrderId(if order.is_open() { order.id as u64 } else { 0 }),
                ..order.status()
            })),
            _ => Err(BrokerError::Order("several orders have this id".into())),
        }
    }

    fn quote(&self, symbol: &Symbol) -> BrokerResult<Quote> {
        Ok(quote_of(symbol))
    }
}

struct Game<'a> {
    world: &'a RefCell<World>,
    dir: &'a std::path::Path,
}

impl Game<'_> {
    fn config(&self, account: &str, client: i32) -> Config {
        toml::from_str(&format!(
            r#"
[connection]
host = "127.0.0.1"
port = 1
client_id = {client}
[account]
id = "{account}"
type = "margin"
[execution]
order_interval_ms = 0
limit_offset_bps = 0
order_timeout_secs = 1
max_orders_per_run = 50
quote_staleness_threshold_sec = 30
[risk]
max_position_pct = 1.0
max_leverage = 2.0
min_trade_usd = 1.0
max_trade_usd = 1000000.0
allow_short = true
max_short_pct = 1.0
[cost]
[logging]
dir = {}
audit_file = "audit.jsonl"
"#,
            toml::Value::String(self.dir.display().to_string())
        ))
        .unwrap()
    }

    fn below(&self, limit: usize) -> usize {
        self.world.borrow_mut().tape.below(limit)
    }

    fn tell(&self, text: &str) {
        self.world.borrow_mut().tell(text);
    }

    /// One command. `None`: the program died.
    fn command<T>(&self, link: &Link, action: impl FnOnce(&Link) -> T) -> Option<T> {
        let started = self.world.borrow().now;
        {
            let mut world = self.world.borrow_mut();
            world.is_mortal = true;
            world.died_at = None;
            if world.tape.one_in(8) {
                let free = world.tape.below(256) * 16;
                world.tell(&format!("the disk has room for {free} bytes"));
                FREE_SPACE.set(Some(free));
            }
        }
        let result = catch_unwind(AssertUnwindSafe(|| action(link)));
        let was_full = FREE_SPACE.take() == Some(0);
        let mut world = self.world.borrow_mut();
        world.is_mortal = false;
        let died_at = world.died_at.take();
        let took = world.now - started;
        world.require(took < 600_000, "a command ends within ten minutes");
        let answer = match result {
            Err(payload) if !payload.is::<Crash>() => resume_unwind(payload),
            Ok(result) if died_at.is_none() => Some(result),
            _ => {
                // Everything up to the last question to the broker is on disk. Of
                // the rest, only the first bytes are.
                let kept = died_at.unwrap_or_default();
                let written = world.log_length() - kept;
                let extra = world.tape.below(256) as u64 * written / 255;
                if written > 0 {
                    let log = std::fs::OpenOptions::new().write(true).open(&world.log);
                    log.unwrap().set_len(kept + extra).unwrap();
                }
                world.tell(&format!(
                    "the log keeps {extra} of the last {written} bytes"
                ));
                None
            }
        };
        if (was_full || answer.is_none()) && world.log.exists() {
            let left = std::fs::read(&world.log).unwrap();
            world.is_torn |= !left.is_empty() && !left.ends_with(b"\n");
        }
        answer
    }

    fn link(&self, target: BTreeMap<&'static str, i64>) -> Link<'_> {
        Link {
            world: self.world,
            account: ACCOUNTS[self.below(4) % 3 % 2],
            client: 1 + i32::from(self.below(4) == 3),
            target,
            has_read_open_orders: Cell::new(false),
            shutdown: ShutdownFlag::new(),
        }
    }

    fn sleep(&self, delay: Duration) {
        self.tell(&format!("wait {delay:?}"));
        self.world.borrow_mut().pass(delay.as_millis() as u64);
    }

    fn run(&self) {
        let day = 1 + self.below(2);
        let mut weights: Vec<i64> = SYMBOLS
            .iter()
            .map(|_| [1, 2, 0, -1][self.below(4)] * day as i64)
            .collect();
        if weights == [0, 0] {
            // A target names one symbol at least.
            weights[1] = 1;
        }
        let shares = |weight: &i64| weight * EQUITY_CENTS / 100 / PRICE_CENTS;
        let link = self.link(
            SYMBOLS
                .into_iter()
                .zip(weights.iter().map(shares))
                .collect(),
        );
        let targets: Vec<_> = SYMBOLS
            .iter()
            .zip(&weights)
            .filter(|(_, weight)| **weight != 0)
            .map(|(symbol, weight)| {
                serde_json::json!({"symbol": symbol, "weight": *weight as f64 / 100.0})
            })
            .collect();
        let spec = serde_json::json!({
            "timestamp": format!("2026-02-0{day}T15:30:00Z"),
            "targets": targets,
        });
        let opts = RunOptions {
            dry_run: self.below(6) == 5,
            force: self.below(4) != 3,
            target_file: "t.json".into(),
            cron_mode: self.below(4) == 3,
        };
        self.tell(&format!(
            "== run for {} as client {}: {:?}, dry run {}, cron {}",
            link.account, link.client, link.target, opts.dry_run, opts.cron_mode
        ));
        let spec = TargetSpec::from_json(&spec.to_string()).unwrap();
        let open_before = self.open_in_log(link.account);
        let first_new = self.world.borrow().orders.len();
        let result = self.command(&link, |link| {
            run_with_client(
                &self.config(link.account, link.client),
                &spec,
                &opts,
                link,
                &link.shutdown,
                self.dir,
                &mut || Ok(true),
            )
            .map_err(|error| error.to_string())
        });
        self.tell(&format!("-> {result:?}"));
        if !opts.dry_run && open_before.as_ref().is_none_or(|open| !open.is_empty()) {
            let sent = self.world.borrow().orders.len() - first_new;
            self.world.borrow_mut().require(
                sent == 0 && !matches!(result, Some(Ok(()))),
                format!("a run stops while the log has an order without an end: {open_before:?}"),
            );
        }
        if let Some(Err(error)) = &result
            && !error.contains("may be live")
        {
            let world = self.world.borrow();
            let is_live = |order: &TrueOrder| !order.is_over() && order.reference.is_some();
            let live = world.orders[first_new..].iter().any(is_live);
            drop(world);
            self.world.borrow_mut().require(
                !live,
                "a run that leaves an order without an end says that it may be live",
            );
        }
        if result == Some(Ok(())) && !opts.dry_run {
            let open_after = self.open_in_log(link.account);
            let ends_its_orders = match (&open_before, &open_after) {
                (Some(before), Some(after)) => {
                    // Each old order explains one entry only.
                    let mut old: Vec<_> = before.iter().map(|o| format!("{o:?}")).collect();
                    after.iter().all(|order| {
                        let same = old.iter().position(|text| *text == format!("{order:?}"));
                        same.map(|index| old.swap_remove(index)).is_some()
                    })
                }
                _ => false,
            };
            self.world.borrow_mut().require(
                ends_its_orders,
                format!("a complete run logs the end of each of its orders: {open_after:?}"),
            );
        }
    }

    /// The orders of the account without an end in the log. `None`: a crash left
    /// a log that cannot be read.
    fn open_in_log(&self, account: &str) -> Option<Vec<DanglingOrder>> {
        let log = self.dir.join("audit.jsonl");
        if !log.exists() {
            return Some(Vec::new());
        }
        let mut open = verify_no_dangling_orders(&log).ok()?;
        open.retain(|order| order.account.as_deref() == Some(account));
        Some(open)
    }

    fn recover(&self) {
        let link = self.link(BTreeMap::new());
        let dry_run = self.below(4) == 3;
        self.tell(&format!(
            "== recover for {} as client {}, dry run {dry_run}",
            link.account, link.client
        ));
        if !self.dir.join("audit.jsonl").exists() {
            return;
        }
        let result = self.command(&link, |link| {
            recover_with(
                &self.config(link.account, link.client),
                dry_run,
                Some(link),
                &mut |delay| self.sleep(delay),
            )
            .map_err(|error| error.to_string())
        });
        self.tell(&format!("-> {result:?}"));
        if result == Some(Ok(RecoveryAction::Restart)) {
            self.require_none_live("recover says that a restart is safe", |order| {
                order.account == link.account
            });
        }
    }

    /// Somebody looks at the broker and says of each order if it is over.
    fn settle(&self) {
        let account = ACCOUNTS[self.below(2)];
        self.tell(&format!("== settle for {account}"));
        let Some(open_before) = self.open_in_log(account) else {
            return;
        };
        let mut left = 0;
        let link = Link {
            account,
            ..self.link(BTreeMap::new())
        };
        let result = self.command(&link, |link| {
            settle_orders(&self.config(account, link.client), &mut |known| {
                let world = self.world.borrow();
                let is_live = world.orders.iter().any(|order| {
                    !order.is_over()
                        && order.account == account
                        && order.reference == known.client_order_id
                });
                drop(world);
                left += usize::from(is_live);
                self.tell(&format!("  {known}, over: {}", !is_live));
                Ok(!is_live)
            })
            .map_err(|error| error.to_string())
        });
        self.tell(&format!("-> {result:?}"));
        let open_after = self.open_in_log(account).map(|open| open.len());
        if result == Some(Ok(())) && self.dir.join("audit.jsonl").exists() {
            // Recovery reads the log on its own, and must come to the same answer.
            let config = self.config(account, link.client);
            let answer = recover_with(&config, true, None, &mut |_| {});
            self.world.borrow_mut().require(
                matches!(answer, Ok(RecoveryAction::Restart)),
                format!("nothing stops a run after a complete settlement: {answer:?}"),
            );
        }
        let mut world = self.world.borrow_mut();
        match result {
            Some(Ok(())) => world.require(
                left == 0 && open_after == Some(0),
                "a complete settlement leaves no order without an end",
            ),
            Some(Err(_)) => world.require(
                open_after.is_none_or(|after| (left..=open_before.len()).contains(&after)),
                "a settlement ends no order that is not over",
            ),
            None => {}
        }
    }

    #[cfg(feature = "guaranteed_kill_switch")]
    fn kill(&self) {
        let link = self.link(BTreeMap::new());
        self.tell(&format!(
            "== kill for {} as client {}",
            link.account, link.client
        ));
        // An order that comes later than the wait is missed, but only while no
        // list shows it.
        let started = self.world.borrow().now;
        let report = self.command(&link, |link| {
            crate::kill::cancel_and_look_again(link, &mut |delay| self.sleep(delay), |delay| {
                self.sleep(delay);
            })
        });
        self.tell(&format!("-> {report:?}"));
        self.cancel_late_orders(started);
        let Some(report) = report.filter(|report| report.succeeded()) else {
            return;
        };
        self.require_none_live("kill says that its orders are gone", |order| {
            order.account == link.account && order.client == link.client
        });
        let shown = self.world.borrow().others_shown;
        self.world.borrow_mut().require(
            report.orders_of_others.is_none_or(|count| count == shown),
            format!("kill counts the {shown} orders of others that the broker showed"),
        );
        if report.orders_of_others == Some(0) {
            self.require_none_live("kill says that no order is open", |order| {
                order.account == link.account
            });
        }
    }

    /// Somebody cancels each order that came, or comes, after the wait of a kill
    /// that began at `started`, if no list has shown it.
    #[cfg(feature = "guaranteed_kill_switch")]
    fn cancel_late_orders(&self, started: u64) {
        let in_time = started + crate::recovery::LATE_ORDER_WAIT.as_millis() as u64;
        let mut world = self.world.borrow_mut();
        for index in 0..world.orders.len() {
            let order = &mut world.orders[index];
            if !order.is_over() && !order.is_listed && order.arrives > in_time {
                order.life = Life::Cancelled;
                let text = format!("a late order is cancelled by hand: {order:?}");
                world.tell(&text);
            }
        }
    }

    fn require_none_live(&self, claim: &str, concerns: impl Fn(&TrueOrder) -> bool) {
        let mut world = self.world.borrow_mut();
        let mut orders = world.orders.iter();
        let live = orders
            .find(|order| !order.is_over() && concerns(order))
            .cloned();
        world.require(
            live.is_none(),
            format!("{claim}, but one is live: {live:?}"),
        );
    }

    /// What the log says must agree with the truth.
    fn check_log(&self) {
        let mut world = self.world.borrow_mut();
        let log = world.log.clone();
        if !log.exists() {
            return;
        }
        if world.is_torn && world.tape.one_in(2) {
            // Nothing goes on with a damaged log. Somebody looks at it, and
            // removes the half line.
            let text = std::fs::read_to_string(&log).unwrap();
            let is_event = |line: &&str| serde_json::from_str::<serde_json::Value>(line).is_ok();
            let whole = text.lines().filter(is_event);
            let repaired: String = whole.flat_map(|line| [line, "\n"]).collect();
            std::fs::write(&log, repaired).unwrap();
            world.is_torn = false;
            world.tell("the half line is removed from the log");
        }
        let is_whole = !world.is_torn;
        match verify_no_dangling_orders(&log) {
            Ok(dangling) => {
                let is_known = |order: &TrueOrder| {
                    order.reference.is_none()
                        || order.is_over()
                        || dangling.iter().any(|known| {
                            known.symbol == order.symbol
                                && known.client_order_id == order.reference
                                && known.account.as_deref() == Some(order.account)
                        })
                };
                let lost = world.orders.iter().find(|order| !is_known(order)).cloned();
                world.require(
                    lost.is_none(),
                    format!("the log shows every order without an end: {lost:?}"),
                );
            }
            Err(error) => world.require(!is_whole, format!("a whole log can be read: {error}")),
        }
        if !is_whole {
            return;
        }
        let Ok(events) = parse_audit_events(&log) else {
            return world.require(false, "a whole log can be read");
        };
        let mut accounts = EventAccounts::default();
        let checked = std::mem::replace(&mut world.checked, events.len());
        for (index, event) in events.into_iter().enumerate() {
            let owner = accounts.owner_of(&event.event, &event.data);
            if index < checked {
                continue;
            }
            let id = event.data["client_order_id"].as_str();
            let number = event.data["ibkr_id"].as_i64().unwrap_or(0);
            let of_event = |order: &&TrueOrder| {
                Some(order.account) == owner.as_deref()
                    && match id {
                        Some(_) => order.reference.as_deref() == id,
                        None => i64::from(order.id) == number,
                    }
            };
            let mut meant = world.orders.iter().filter(of_event);
            if event.event == "order_filled" {
                let shares = event.data["filled"].as_i64();
                let is_true = meant.any(|o| o.is_over() && Some(o.filled) == shares);
                world.require(
                    is_true,
                    format!("the log tells the true end of an order: {:?}", event.data),
                );
            } else if event.event == "order_failed" {
                let is_of_recovery = event.data["reconciled"] == true;
                world.require(
                    !is_of_recovery,
                    "recovery never says that an order was not sent",
                );
            }
        }
    }
}

static ORDERS: AtomicUsize = AtomicUsize::new(0);
static CRASHES: AtomicUsize = AtomicUsize::new(0);

fn play(tape: &mut Tape) -> Result<(), String> {
    let dir = tempfile::tempdir().unwrap();
    let world = RefCell::new(World {
        tape: std::mem::take(tape),
        log: dir.path().join("audit.jsonl"),
        ..World::default()
    });
    let game = Game {
        world: &world,
        dir: dir.path(),
    };
    while world.borrow().tape.is_running() && world.borrow().broken.is_none() {
        match game.below(10) {
            0..3 => game.run(),
            3..5 => game.recover(),
            5 => {
                #[cfg(feature = "guaranteed_kill_switch")]
                game.kill();
            }
            6 => {
                let mut world = world.borrow_mut();
                let (account, client) = (ACCOUNTS[world.tape.below(2)], 9);
                let id = world.next_ids.entry(client).or_insert(100);
                *id += 1;
                let id = *id;
                let symbol = SYMBOLS[world.tape.below(2)];
                let order = TrueOrder {
                    account,
                    client,
                    id,
                    reference: None,
                    symbol,
                    shares: 5,
                    filled: 0,
                    life: Life::Working,
                    arrives: 0,
                    is_of_today: true,
                    is_listed: false,
                };
                world.tell(&format!("another program sends {order:?}"));
                world.orders.push(order);
            }
            7 => {
                let mut world = world.borrow_mut();
                world.tell("the next day");
                // The orders are for one day.
                for order in &mut world.orders {
                    order.is_of_today = false;
                    if !order.is_over() {
                        order.life = Life::Cancelled;
                    }
                }
            }
            8..10 => game.settle(),
            _ => {}
        }
        game.check_log();
    }
    let world = world.into_inner();
    ORDERS.fetch_add(world.sent, Ordering::Relaxed);
    CRASHES.fetch_add(world.crashes, Ordering::Relaxed);
    match world.broken {
        None => Ok(()),
        Some(rule) => Err(format!(
            "{rule}\n{}\nlog: {}",
            world.story,
            world.log.display()
        )),
    }
}

#[test]
fn the_log_and_the_answers_agree_with_the_truth_in_every_order_of_events() {
    play_all(0, 100, 400, play);
    let [orders, crashes] = [&ORDERS, &CRASHES].map(|n| n.load(Ordering::Relaxed));
    println!("{orders} orders sent, {crashes} crashes");
    assert!(orders > 0 && crashes > 0, "the sequences test something");
}

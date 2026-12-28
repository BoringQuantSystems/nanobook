//! A run against a simulated account: what must stop it before the first
//! order, and what must stop it between two orders.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::time::{Duration, SystemTime};

use nanobook::Symbol;
use nanobook_broker::error::BrokerError;
use nanobook_broker::ibkr::orders::{OrderOutcome, OrderResult};
use nanobook_broker::types::{Account, BrokerOrderStatus, OrderId, OrderState, Position, Quote};
use nanobook_broker::{BrokerSide, ClientOrderId};
use nanobook_rebalancer::audit::{
    AuditLog, log_cron_completed, log_order_filled, log_run_started, parse_audit_events,
};
use nanobook_rebalancer::broker::{BrokerGateway, BrokerResult};
use nanobook_rebalancer::config::Config;
use nanobook_rebalancer::diff::{Action, RebalanceOrder};
use nanobook_rebalancer::error::{Error, Result};
use nanobook_rebalancer::execution::{
    RunOptions, ShutdownFlag, execute_order_with_write_ahead, run_with_client,
};
use nanobook_rebalancer::kill::verify_no_dangling_orders;
use nanobook_rebalancer::settle::settle_orders;
use nanobook_rebalancer::target::TargetSpec;

type Answer = std::result::Result<OrderOutcome, BrokerError>;

/// Equity and cash are 1,000,000 dollars. Every price is 100 dollars.
struct Sim {
    cash_cents: i64,
    buying_power_cents: i64,
    positions: Vec<(&'static str, i64)>,
    without_price: &'static str,
    quote_age: Cell<Duration>,
    /// Answers of `open_orders`, in order. Then: no open orders.
    open_orders: RefCell<VecDeque<BrokerResult<Vec<BrokerOrderStatus>>>>,
    /// Answers of `execute_limit_order`, in order. Then: filled.
    answers: RefCell<VecDeque<Answer>>,
    /// The client order ids of `sent`.
    ids: RefCell<Vec<String>>,
    sent: RefCell<Vec<(BrokerSide, String, u64)>>,
}

impl Sim {
    fn new() -> Self {
        Self {
            cash_cents: 100_000_000,
            buying_power_cents: 100_000_000,
            positions: Vec::new(),
            without_price: "",
            quote_age: Cell::new(Duration::ZERO),
            open_orders: RefCell::default(),
            answers: RefCell::default(),
            ids: RefCell::default(),
            sent: RefCell::default(),
        }
    }

    fn sent(&self) -> Vec<(BrokerSide, String, u64)> {
        self.sent.borrow().clone()
    }
}

impl BrokerGateway for Sim {
    fn account_summary(&self) -> BrokerResult<Account> {
        Ok(Account {
            equity_cents: 100_000_000,
            buying_power_cents: self.buying_power_cents,
            cash_cents: self.cash_cents,
            gross_position_value_cents: 0,
        })
    }

    fn positions(&self) -> BrokerResult<Vec<Position>> {
        Ok(self
            .positions
            .iter()
            .map(|&(symbol, quantity)| Position {
                symbol: Symbol::new(symbol),
                quantity,
                avg_cost_cents: 10_000,
                market_value_cents: quantity * 10_000,
                unrealized_pnl_cents: 0,
            })
            .collect())
    }

    fn prices(&self, _symbols: &[Symbol]) -> BrokerResult<Vec<(Symbol, i64)>> {
        unreachable!("a run works with quotes")
    }

    fn quotes(&self, symbols: &[Symbol]) -> BrokerResult<Vec<Quote>> {
        Ok(symbols
            .iter()
            .map(|symbol| {
                let cents = if symbol.as_str() == self.without_price {
                    0
                } else {
                    10_000
                };
                Quote {
                    symbol: *symbol,
                    bid_cents: cents,
                    ask_cents: cents,
                    last_cents: cents,
                    volume: 0,
                    timestamp: SystemTime::now() - self.quote_age.get(),
                }
            })
            .collect())
    }

    fn open_orders(&self) -> BrokerResult<Vec<BrokerOrderStatus>> {
        self.open_orders
            .borrow_mut()
            .pop_front()
            .unwrap_or_else(|| Ok(Vec::new()))
    }

    fn execute_limit_order(
        &self,
        symbol: Symbol,
        side: BrokerSide,
        shares: u64,
        limit_price_cents: i64,
        client_order_id: Option<&ClientOrderId>,
        _timeout: Duration,
        _stop: &dyn Fn() -> bool,
    ) -> BrokerResult<OrderResult> {
        self.sent
            .borrow_mut()
            .push((side, symbol.as_str().to_string(), shares));
        self.ids
            .borrow_mut()
            .extend(client_order_id.map(|id| id.as_str().to_string()));
        let status = self
            .answers
            .borrow_mut()
            .pop_front()
            .unwrap_or(Ok(OrderOutcome::Filled))?;
        let filled_shares = match status {
            OrderOutcome::Filled => shares as i64,
            OrderOutcome::PartialFill => shares as i64 / 2,
            OrderOutcome::Cancelled | OrderOutcome::Failed => 0,
        };
        Ok(OrderResult {
            symbol,
            order_id: self.sent.borrow().len() as i32,
            filled_shares,
            avg_fill_price: limit_price_cents as f64 / 100.0,
            commission: 0.0,
            status,
        })
    }
}

struct Run {
    dir: tempfile::TempDir,
    account_type: &'static str,
    opts: RunOptions,
}

impl Run {
    fn new() -> Self {
        Self {
            dir: tempfile::tempdir().unwrap(),
            account_type: "margin",
            opts: RunOptions {
                dry_run: false,
                force: true,
                target_file: "t.json".into(),
                cron_mode: false,
            },
        }
    }

    fn config(&self) -> Config {
        toml::from_str(&format!(
            r#"
[connection]
host = "127.0.0.1"
port = 1
client_id = 1
[account]
id = "DU1"
type = "{}"
[execution]
order_interval_ms = 0
limit_offset_bps = 0
order_timeout_secs = 1
max_orders_per_run = 50
quote_staleness_threshold_sec = 30
[risk]
max_position_pct = 1.0
max_leverage = 2.0
min_trade_usd = 100.0
max_trade_usd = 1000000.0
allow_short = true
max_short_pct = 1.0
[cost]
[logging]
dir = {}
audit_file = "audit.jsonl"
"#,
            self.account_type,
            toml::Value::String(self.dir.path().display().to_string())
        ))
        .unwrap()
    }

    fn go(&self, sim: &Sim, target: &str) -> Result<()> {
        self.go_with(sim, target, &mut || panic!("no prompt with force"))
    }

    fn go_with(
        &self,
        sim: &Sim,
        target: &str,
        confirm: &mut dyn FnMut() -> Result<bool>,
    ) -> Result<()> {
        run_with_client(
            &self.config(),
            &TargetSpec::from_json(target).unwrap(),
            &self.opts,
            sim,
            &ShutdownFlag::new(),
            self.dir.path(),
            confirm,
        )
    }

    fn events(&self) -> Vec<String> {
        parse_audit_events(&self.config().audit_path())
            .unwrap()
            .into_iter()
            .map(|event| event.event)
            .collect()
    }

    fn logged(&self, event: &str) -> bool {
        self.events().iter().any(|e| e == event)
    }
}

fn target(weights: &[(&str, f64)]) -> String {
    target_with(weights, serde_json::Value::Null)
}

fn target_with(weights: &[(&str, f64)], constraints: serde_json::Value) -> String {
    let targets: Vec<_> = weights
        .iter()
        .map(|(symbol, weight)| serde_json::json!({"symbol": symbol, "weight": weight}))
        .collect();
    let mut spec = serde_json::json!({
        "timestamp": "2026-02-08T15:30:00Z",
        "targets": targets,
    });
    if !constraints.is_null() {
        spec["constraints"] = constraints;
    }
    spec.to_string()
}

fn open_order(id: u64, symbol: Option<&str>) -> BrokerOrderStatus {
    BrokerOrderStatus {
        id: OrderId(id),
        symbol: symbol.map(Symbol::new),
        status: OrderState::Submitted,
        filled_quantity: 0,
        remaining_quantity: 10,
        avg_fill_price_cents: 0,
        client_order_id: None,
    }
}

const BUY_A: &[(&str, f64)] = &[("A", 0.1)];

// === Before the first order ===

#[test]
fn an_open_order_in_a_symbol_of_the_run_stops_it() {
    for (row, conflict) in [
        (open_order(7, Some("A")), true),
        (open_order(8, None), true),
        (open_order(9, Some("OTHER")), false),
        // An order that the broker holds can still fill.
        (
            BrokerOrderStatus {
                status: OrderState::Held,
                ..open_order(10, Some("A"))
            },
            true,
        ),
        (
            BrokerOrderStatus {
                status: OrderState::Cancelled,
                ..open_order(11, Some("A"))
            },
            false,
        ),
    ] {
        let run = Run::new();
        let sim = Sim::new();
        let symbol = row.symbol.map(|s| s.as_str().to_string());
        sim.open_orders.borrow_mut().push_back(Ok(vec![row]));
        let result = run.go(&sim, &target(BUY_A));
        if conflict {
            assert!(matches!(&result, Err(Error::Order(m)) if m.contains("open orders")));
        } else {
            result.unwrap();
        }
        assert_eq!(sim.sent().is_empty(), conflict);
        let events = parse_audit_events(&run.config().audit_path()).unwrap();
        let check = events
            .iter()
            .find(|event| event.event == "open_orders_checked")
            .unwrap();
        assert_eq!(check.data["account"], "DU1");
        assert_eq!(check.data["symbols"][0], serde_json::json!(symbol));
    }
}

#[test]
fn a_dry_run_only_warns_about_open_orders() {
    let mut run = Run::new();
    run.opts.dry_run = true;
    let sim = Sim::new();
    sim.open_orders
        .borrow_mut()
        .push_back(Ok(vec![open_order(7, Some("A"))]));
    run.go(&sim, &target(BUY_A)).unwrap();
    assert!(sim.sent().is_empty());
}

#[test]
fn an_unreadable_list_of_open_orders_stops_the_run() {
    let run = Run::new();
    let sim = Sim::new();
    sim.open_orders
        .borrow_mut()
        .push_back(Err(BrokerError::Connection("no answer".into())));
    let result = run.go(&sim, &target(BUY_A));
    assert!(matches!(result, Err(Error::Connection(_))), "{result:?}");
    assert!(sim.sent().is_empty());
}

#[test]
fn a_symbol_without_a_price_stops_the_run() {
    let run = Run::new();
    let mut sim = Sim::new();
    sim.without_price = "B";
    let result = run.go(&sim, &target(&[("A", 0.1), ("B", 0.1)]));
    assert!(
        matches!(&result, Err(Error::Order(m)) if m == "no usable price for B"),
        "{result:?}"
    );
    assert!(sim.sent().is_empty());
}

#[test]
fn stale_quotes_stop_the_run() {
    let run = Run::new();
    let sim = Sim::new();
    sim.quote_age.set(Duration::from_secs(31));
    let result = run.go(&sim, &target(BUY_A));
    assert!(
        matches!(result, Err(Error::StaleQuote { .. })),
        "{result:?}"
    );
    assert!(sim.sent().is_empty());
}

#[test]
fn quotes_that_became_stale_during_the_prompt_stop_the_run() {
    let mut run = Run::new();
    run.opts.force = false;
    let sim = Sim::new();
    sim.quote_age.set(Duration::from_millis(29_500));
    let result = run.go_with(&sim, &target(BUY_A), &mut || {
        std::thread::sleep(Duration::from_millis(1_600));
        Ok(true)
    });
    assert!(
        matches!(result, Err(Error::StaleQuote { .. })),
        "{result:?}"
    );
    assert!(sim.sent().is_empty());
}

#[test]
fn an_order_that_appeared_during_the_prompt_stops_the_run() {
    let mut run = Run::new();
    run.opts.force = false;
    let sim = Sim::new();
    sim.open_orders
        .borrow_mut()
        .extend([Ok(Vec::new()), Ok(vec![open_order(7, Some("A"))])]);
    let result = run.go_with(&sim, &target(BUY_A), &mut || Ok(true));
    assert!(matches!(&result, Err(Error::Order(m)) if m.contains("7 (A)")));
    assert!(sim.sent().is_empty());
}

#[test]
fn a_cash_account_cannot_spend_more_than_its_cash_and_its_sales() {
    let mut run = Run::new();
    run.account_type = "cash";
    let buy = target(&[("A", 0.5)]);

    let mut sim = Sim::new();
    sim.cash_cents = 49_999_99;
    sim.buying_power_cents = 200_000_000;
    let result = run.go(&sim, &buy);
    assert!(matches!(result, Err(Error::RiskFailed(_))), "{result:?}");
    assert!(sim.sent().is_empty());

    // The same buy, paid by the sale of B.
    sim.positions = vec![("B", 5_000)];
    run.go(&sim, &buy).unwrap();
    assert_eq!(sim.sent().len(), 2);
}

#[test]
fn a_cash_account_cannot_open_a_short_position() {
    let mut run = Run::new();
    run.account_type = "cash";
    let sim = Sim::new();
    let result = run.go(&sim, &target(&[("A", -0.1)]));
    assert!(matches!(result, Err(Error::RiskFailed(_))), "{result:?}");
    assert!(sim.sent().is_empty());
    run.account_type = "margin";
    run.go(&sim, &target(&[("A", -0.1)])).unwrap();
    assert_eq!(sim.sent(), [(BrokerSide::Sell, "A".to_string(), 1_000)]);
}

#[test]
fn a_margin_account_cannot_exceed_its_buying_power() {
    let run = Run::new();
    let mut sim = Sim::new();
    sim.buying_power_cents = 49_999_99;
    let result = run.go(&sim, &target(&[("A", 0.5)]));
    assert!(matches!(result, Err(Error::RiskFailed(_))), "{result:?}");
    assert!(sim.sent().is_empty());
}

#[test]
fn the_smallest_trade_of_the_target_file_is_used() {
    let sim = Sim::new();
    let weights = &[("A", 0.1), ("B", 0.01)];
    let run = Run::new();
    let constraints = serde_json::json!({"min_trade_usd": 50_000.0});
    run.go(&sim, &target_with(weights, constraints)).unwrap();
    assert_eq!(sim.sent(), [(BrokerSide::Buy, "A".to_string(), 1_000)]);
}

// === Between two orders ===

/// Buy B and sell most of A. B is first in the target file.
const SWAP: &[(&str, f64)] = &[("B", 0.5), ("A", 0.1)];

fn holding_a() -> Sim {
    let mut sim = Sim::new();
    sim.positions = vec![("A", 5_000)];
    sim
}

#[test]
fn closing_trades_go_out_before_opening_trades() {
    let sim = holding_a();
    Run::new().go(&sim, &target(SWAP)).unwrap();
    assert_eq!(
        sim.sent(),
        [
            (BrokerSide::Sell, "A".to_string(), 4_000),
            (BrokerSide::Buy, "B".to_string(), 5_000),
        ]
    );
}

#[test]
fn nothing_is_opened_after_a_closing_trade_that_did_not_fill() {
    for answer in [
        Ok(OrderOutcome::PartialFill),
        Ok(OrderOutcome::Cancelled),
        Ok(OrderOutcome::Failed),
        Err(BrokerError::Order("refused".into())),
    ] {
        let mut run = Run::new();
        run.opts.cron_mode = true;
        let sim = holding_a();
        sim.answers.borrow_mut().push_back(answer);
        let result = run.go(&sim, &target(SWAP));
        assert!(
            matches!(&result, Err(Error::Order(m)) if m.contains("incomplete") && m.contains("1 not sent")),
            "{result:?}"
        );
        assert_eq!(sim.sent().len(), 1);
        assert!(run.logged("order_skipped"));
        assert!(!run.logged("cron_completed"));
    }
}

/// Not even the order of a log outside the working directory gets into an error.
#[cfg(unix)]
#[test]
fn a_log_outside_the_working_directory_is_not_read() {
    let run = Run::new();
    let elsewhere = tempfile::tempdir().unwrap();
    let log = elsewhere.path().join("other.jsonl");
    std::fs::write(&log, "not a log").unwrap();
    std::os::unix::fs::symlink(&log, run.config().audit_path()).unwrap();
    let result = run.go(&Sim::new(), &target(BUY_A));
    assert!(
        matches!(result, Err(Error::AuditPathOutsideWorkdir { .. })),
        "{result:?}"
    );
}

/// The order can arrive after the check of the open orders. A new run plans the
/// same trade, so it must not start before the end of the order is known.
#[test]
fn an_order_without_a_known_end_stops_every_later_run() {
    let mut run = Run::new();
    let sim = Sim::new();
    let buy = target(BUY_A);
    sim.answers
        .borrow_mut()
        .push_back(Err(BrokerError::ConnectionLost {
            order_id: 7,
            filled_quantity: 0,
        }));
    run.go(&sim, &buy).unwrap_err();
    assert_eq!(sim.sent().len(), 1);

    // The broker lists no open order, and the position is unchanged.
    for force in [true, false, true] {
        run.opts.force = force;
        let events = run.events().len();
        let result = run.go_with(&sim, &buy, &mut || Ok(true));
        let Err(Error::Order(message)) = result else {
            panic!("{result:?}");
        };
        for part in ["1000 A @ $", "id ", "recover", "settle"] {
            assert!(message.contains(part), "{part}: {message}");
        }
        assert!(message.to_lowercase().contains("buy"), "{message}");
        assert_eq!(sim.sent().len(), 1, "the trade is not sent twice");
        assert_eq!(run.events().len(), events, "nothing is added to the log");
    }

    // A dry run only warns, and it settles nothing.
    run.opts.dry_run = true;
    run.go(&sim, &buy).unwrap();
    run.opts.dry_run = false;
    run.go(&sim, &buy).unwrap_err();
    assert_eq!(sim.sent().len(), 1);

    // An answer about it counts for this order only.
    settle_orders(&run.config(), run.dir.path(), &mut |_| Ok(true)).unwrap();
    sim.answers
        .borrow_mut()
        .push_back(Err(BrokerError::ConnectionLost {
            order_id: 8,
            filled_quantity: 0,
        }));
    run.go(&sim, &buy).unwrap_err();
    assert_eq!(sim.sent().len(), 2);
    run.go(&sim, &buy).unwrap_err();
    assert_eq!(sim.sent().len(), 2, "the later order stops a run too");
}

#[test]
fn an_order_with_an_unknown_end_stops_the_run() {
    for error in [
        BrokerError::Connection("timeout".into()),
        BrokerError::ConnectionLost {
            order_id: 1,
            filled_quantity: 0,
        },
        BrokerError::OrderUnconfirmed {
            order_id: Some(1),
            filled_quantity: 0,
            reason: "no answer".into(),
        },
    ] {
        let mut run = Run::new();
        run.opts.cron_mode = true;
        let sim = Sim::new();
        sim.answers.borrow_mut().push_back(Err(error));
        let result = run.go(&sim, &target(&[("A", 0.1), ("B", 0.1)]));
        assert!(
            matches!(result, Err(Error::OrderUnconfirmed(_))),
            "{result:?}"
        );
        assert_eq!(sim.sent().len(), 1, "not sent again, and B not sent");
        assert!(run.logged("order_unconfirmed"));
        assert!(!run.logged("run_completed"));
        assert!(!run.logged("cron_completed"));
    }
}

#[test]
fn a_refused_order_does_not_stop_the_other_buys() {
    let run = Run::new();
    let sim = Sim::new();
    sim.answers
        .borrow_mut()
        .push_back(Err(BrokerError::Order("refused".into())));
    let result = run.go(&sim, &target(&[("A", 0.1), ("B", 0.1)]));
    assert!(matches!(&result, Err(Error::Order(m)) if m.contains("1 failed")));
    assert_eq!(sim.sent().len(), 2);
}

// === Position flips ===

/// The order that opens the new side waits until every closing order is done.
#[test]
fn a_flip_opens_the_new_side_only_after_the_old_one_is_closed() {
    let flip = target(&[("A", -0.1)]);
    let mut sim = Sim::new();
    // 1,000 shares long to 1,000 short: both halves have the same size and side.
    sim.positions = vec![("A", 1_000)];
    let sell = (BrokerSide::Sell, "A".to_string(), 1_000);
    Run::new().go(&sim, &flip).unwrap();
    assert_eq!(sim.sent(), [sell.clone(), sell.clone()]);
    let ids = sim.ids.take();
    assert_ne!(ids[0], ids[1], "the broker must be able to tell them apart");

    sim.sent.take();
    sim.answers
        .borrow_mut()
        .push_back(Ok(OrderOutcome::PartialFill));
    let run = Run::new();
    assert!(run.go(&sim, &flip).is_err());
    assert_eq!(sim.sent(), [sell]);
    assert!(run.logged("order_skipped"));
}

#[test]
fn a_cash_account_cannot_flip_to_a_short_position() {
    let mut run = Run::new();
    run.account_type = "cash";
    let mut sim = Sim::new();
    sim.positions = vec![("A", 1_000)];
    let result = run.go(&sim, &target(&[("A", -0.1)]));
    assert!(matches!(result, Err(Error::RiskFailed(_))), "{result:?}");
    assert!(sim.sent().is_empty());
}

// === Amounts, windows and shutdown ===

#[test]
fn the_smallest_trade_keeps_its_cents() {
    // A trade of 16,400.00 dollars, and a minimum of one cent more. In binary,
    // 16400.01 * 100 is a little less than 1,640,001.
    let small = &[("A", 0.0164)];
    for (minimum, trades) in [(16_400.0, 1), (16_400.01, 0)] {
        let sim = Sim::new();
        let constraints = serde_json::json!({"min_trade_usd": minimum});
        Run::new()
            .go(&sim, &target_with(small, constraints))
            .unwrap();
        assert_eq!(sim.sent().len(), trades, "minimum {minimum}");
    }
    // A value that is no amount of money stops the run.
    let huge = serde_json::json!({"min_trade_usd": 1e18});
    let sim = Sim::new();
    let result = Run::new().go(&sim, &target_with(BUY_A, huge));
    assert!(matches!(result, Err(Error::Config(_))), "{result:?}");
    assert!(sim.sent().is_empty());
}

/// An upgrade must not repeat a window that an older version completed.
#[test]
fn a_window_that_an_older_version_completed_does_not_run_again() {
    let mut run = Run::new();
    run.opts.cron_mode = true;
    let old_id = TargetSpec::from_json(&target(BUY_A))
        .unwrap()
        .legacy_window_id();
    let mut log = AuditLog::open_in(&run.config().audit_path(), run.dir.path()).unwrap();
    log_cron_completed(&mut log, 5, &old_id, 1, 1, 0).unwrap();
    drop(log);

    let sim = Sim::new();
    let result = run.go(&sim, &target(BUY_A));
    assert!(
        matches!(
            result,
            Err(Error::IdempotencyRejection {
                sequence_number: 5,
                ..
            })
        ),
        "{result:?}"
    );
    assert!(sim.sent().is_empty());
}

/// After a return to an older version, the window must not run again either.
/// That version looks for `cron_completed` with its own window id.
#[test]
fn an_older_version_finds_the_window_that_this_version_completed() {
    let mut run = Run::new();
    run.opts.cron_mode = true;
    run.go(&Sim::new(), &target(BUY_A)).unwrap();

    let spec = TargetSpec::from_json(&target(BUY_A)).unwrap();
    let mut log = AuditLog::open_in(&run.config().audit_path(), run.dir.path()).unwrap();
    for id in [spec.legacy_window_id(), spec.window_id()] {
        let done = log.check_window_already_complete(&id).unwrap();
        assert!(done.is_some(), "{id}");
    }
}

/// Two accounts can follow one target and share one audit log.
#[test]
fn a_window_that_another_account_completed_still_runs() {
    let mut run = Run::new();
    run.opts.cron_mode = true;
    let window = TargetSpec::from_json(&target(BUY_A)).unwrap().window_id();
    let mut log = AuditLog::open_in(&run.config().audit_path(), run.dir.path()).unwrap();
    log_run_started(&mut log, "target.json", "another account").unwrap();
    log_cron_completed(&mut log, 5, &window, 1, 1, 0).unwrap();
    drop(log);

    let sim = Sim::new();
    run.go(&sim, &target(BUY_A)).unwrap();
    assert_eq!(sim.sent().len(), 1);

    let again = run.go(&Sim::new(), &target(BUY_A));
    assert!(
        matches!(again, Err(Error::IdempotencyRejection { .. })),
        "{again:?}"
    );
    let events = parse_audit_events(&run.config().audit_path()).unwrap();
    let refusal = events.last().unwrap();
    assert_eq!(refusal.event, "idempotency_rejection");
    assert_eq!(refusal.data["account"], run.config().account.id.as_str());
}

/// The request can come after the loop looked and before the order goes out.
#[test]
fn an_order_is_not_sent_after_a_shutdown_request() {
    let run = Run::new();
    let sim = Sim::new();
    let mut log = AuditLog::open_in(&run.config().audit_path(), run.dir.path()).unwrap();
    let order = RebalanceOrder {
        symbol: Symbol::new("A"),
        action: Action::Buy,
        shares: 10,
        limit_price_cents: 10_000,
        notional_cents: 100_000,
        description: "open",
    };
    let send = |log: &mut AuditLog, sim: &Sim, stop: &dyn Fn() -> bool| {
        execute_order_with_write_ahead(
            sim,
            log,
            &order,
            &ClientOrderId::derive("t", "A", BrokerSide::Buy, 10),
            Duration::from_secs(1),
            1,
            "t",
            stop,
        )
    };
    let result = send(&mut log, &sim, &|| true);
    assert!(matches!(result, Err(Error::Aborted(_))), "{result:?}");
    assert!(sim.sent().is_empty());
    assert_eq!(run.events().last().unwrap(), "order_failed");

    // Also not on a second attempt.
    sim.answers
        .borrow_mut()
        .push_back(Err(BrokerError::RateLimit));
    let result = send(&mut log, &sim, &|| !sim.sent().is_empty());
    assert!(matches!(result, Err(Error::Aborted(_))), "{result:?}");
    assert_eq!(sim.sent().len(), 1);

    // Also not when the broker layer sees the request first.
    let sim = Sim::new();
    sim.answers
        .borrow_mut()
        .push_back(Err(BrokerError::Stopped));
    let result = send(&mut log, &sim, &|| false);
    assert!(matches!(result, Err(Error::Aborted(_))), "{result:?}");
    assert_eq!(run.events().last().unwrap(), "order_failed");
}

/// The records of two runs can alternate in one log.
#[test]
fn every_record_names_the_account_of_its_run() {
    let run = Run::new();
    let path = run.config().audit_path();
    let open = |account: &str| {
        let mut log = AuditLog::open_in(&path, run.dir.path()).unwrap();
        log_run_started(&mut log, "target.json", account).unwrap();
        log
    };
    let (mut first, mut second) = (open("U1"), open("U2"));
    let order = |id: i32, symbol: &str| OrderResult {
        symbol: Symbol::new(symbol),
        order_id: id,
        filled_shares: 10,
        avg_fill_price: 100.0,
        commission: 0.0,
        status: OrderOutcome::Filled,
    };
    let sent = |id: i32| serde_json::json!({"symbol": "A", "ibkr_id": id});
    first.log("order_submitted", sent(7)).unwrap();
    second.log("order_submitted", sent(7)).unwrap();
    log_order_filled(&mut first, &order(7, "A")).unwrap();

    let events = parse_audit_events(&path).unwrap();
    let accounts: Vec<&str> = events
        .iter()
        .map(|event| event.data["account"].as_str().unwrap())
        .collect();
    assert_eq!(accounts, ["U1", "U2", "U1", "U2", "U1"]);
    // The fill of U1 leaves the order of U2 open.
    let open_orders = verify_no_dangling_orders(&path).unwrap();
    assert_eq!(open_orders.len(), 1, "{open_orders:?}");
    log_order_filled(&mut second, &order(7, "A")).unwrap();
    assert!(verify_no_dangling_orders(&path).unwrap().is_empty());
}

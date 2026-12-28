//! Recovery must not call an account safe while an order may be live.

use nanobook::Symbol;
use nanobook_broker::Broker;
use nanobook_broker::mock::MockBroker;
use nanobook_broker::types::{BrokerOrderStatus, OrderId, OrderState};
#[cfg(feature = "write_ahead_logging")]
use nanobook_broker::{
    error::BrokerError,
    types::{Account, BrokerOrder, Position, Quote},
};
use nanobook_rebalancer::audit::AuditLog;
use nanobook_rebalancer::config::Config;
use nanobook_rebalancer::error::Error;
use nanobook_rebalancer::recovery::{
    RecoveredOrder, RecoveryAction, reconstruct_state, run_recover,
};
use nanobook_rebalancer::settle::{orders_without_an_end, settle_orders};
use nanobook_rebalancer::target::TargetSpec;

fn config(dir: &std::path::Path) -> Config {
    toml::from_str(&format!(
        r#"
[connection]
host = "127.0.0.1"
port = 1
client_id = 1
[account]
id = "DU1"
type = "cash"
[execution]
[risk]
[cost]
[logging]
dir = {}
audit_file = "audit.jsonl"
"#,
        toml::Value::String(dir.display().to_string())
    ))
    .unwrap()
}

fn spec() -> TargetSpec {
    TargetSpec::from_json(
        r#"{"timestamp": "2026-02-08T15:30:00Z", "targets": [{"symbol": "AAPL", "weight": 0.5}]}"#,
    )
    .unwrap()
}

/// Write the audit log of one or more runs.
fn write_log(config: &Config, dir: &std::path::Path, events: &[(&'static str, serde_json::Value)]) {
    let mut log = AuditLog::open_in(&config.audit_path(), dir).unwrap();
    for (sequence, (event, data)) in events.iter().enumerate() {
        let mut data = data.clone();
        data["sequence_number"] = serde_json::json!(sequence + 1);
        log.log(event, data).unwrap();
    }
}

fn announced() -> serde_json::Value {
    serde_json::json!({
        "symbol": "AAPL", "action": "Buy", "shares": 50, "limit": 160.0,
        "client_order_id": "nb-1"
    })
}

fn connected() -> MockBroker {
    let mut broker = MockBroker::builder().build();
    broker.connect().unwrap();
    broker
}

fn is_manual_review(result: nanobook_rebalancer::error::Result<()>) -> bool {
    matches!(result, Err(Error::Recovery(_)))
}

/// The build without write-ahead logging leaves `order_sending` before each
/// order. After a crash the order may be live.
#[test]
fn an_announced_order_needs_a_look_at_the_broker() {
    let dir = tempfile::tempdir().unwrap();
    let config = config(dir.path());
    write_log(
        &config,
        dir.path(),
        &[
            ("run_started", serde_json::json!({})),
            ("order_sending", announced()),
        ],
    );
    let (state, action) = reconstruct_state(&config.audit_path()).unwrap();
    assert!(state.orders[0].is_incomplete());
    assert_ne!(action, RecoveryAction::Restart);
    // Without a broker nobody can say what became of it.
    assert!(is_manual_review(run_recover(&config, &spec(), false, None)));
}

/// The event for a person's answer about `order`.
fn settled(account: &str, order: serde_json::Value) -> (&'static str, serde_json::Value) {
    let mut order = order;
    order["account"] = account.into();
    ("order_settled", order)
}

/// That the broker showed no open order proves nothing: it can still arrive.
#[test]
fn an_order_of_an_earlier_run_counts_until_a_person_settles_it() {
    let started = |account: &str| ("run_started", serde_json::json!({"account": account}));
    let checked = |account: &str, open: &[&str]| {
        (
            "open_orders_checked",
            serde_json::json!({"account": account, "count": open.len(), "symbols": open}),
        )
    };
    let with = |key: &str, value: &str| {
        let mut order = announced();
        order[key] = value.into();
        order
    };
    for (later, is_settled) in [
        // The new run stopped before it asked the broker.
        (vec![started("DU1")], false),
        (vec![started("DU1"), checked("DU1", &["AAPL"])], false),
        (vec![started("DU2"), checked("DU2", &[])], false),
        (vec![started("DU1"), checked("DU1", &["MSFT"])], false),
        (vec![started("DU1"), checked("DU1", &[])], false),
        (vec![settled("DU2", announced())], false),
        (vec![settled("DU1", with("symbol", "MSFT"))], false),
        (vec![settled("DU1", with("client_order_id", "nb-2"))], false),
        (vec![settled("DU1", announced())], true),
        (vec![started("DU1"), settled("DU1", announced())], true),
        // It counts for one order, not for a later one with the same id.
        (
            vec![
                settled("DU1", announced()),
                started("DU1"),
                ("order_sending", announced()),
            ],
            false,
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let config = config(dir.path());
        let mut events = vec![started("DU1"), ("order_sending", announced())];
        events.extend(later.clone());
        write_log(&config, dir.path(), &events);

        // The configured account is DU1.
        let result = run_recover(&config, &spec(), true, None);
        assert_eq!(result.is_ok(), is_settled, "{later:?}");
        let open = orders_without_an_end(&config.audit_path(), "DU1").unwrap();
        assert_eq!(open.is_empty(), is_settled, "{later:?}");
        if later[0] != started("DU2") {
            let (state, action) = reconstruct_state(&config.audit_path()).unwrap();
            let is_open = state.orders.iter().any(RecoveredOrder::has_unknown_end);
            assert_eq!(!is_open, is_settled, "{later:?}");
            assert_eq!(action == RecoveryAction::Restart, is_settled, "{later:?}");
        }
    }
}

/// `settle` asks about each order, and an answer counts for that order only.
#[test]
fn a_person_settles_one_order_at_a_time() {
    let dir = tempfile::tempdir().unwrap();
    let config = config(dir.path());
    let start = |account: &str| ("run_started", serde_json::json!({"account": account}));
    let sent = |id: i64| {
        let order = serde_json::json!({
            "symbol": "AAPL", "action": "Buy", "shares": 50, "limit": 160.0, "ibkr_id": id
        });
        ("order_submitted", order)
    };
    let accepted = (
        "order_submitted",
        serde_json::json!({"symbol": "AAPL", "ibkr_id": 9}),
    );
    let announced = ("order_sending", announced());
    // Two runs used one id. An older version left two orders without an id.
    write_log(
        &config,
        dir.path(),
        &[
            start("DU2"),
            announced.clone(),
            start("DU1"),
            announced.clone(),
            accepted,
            start("DU1"),
            announced,
            start("DU1"),
            sent(11),
            sent(12),
        ],
    );
    let path = config.audit_path();
    let open = |account: &str| -> Vec<i32> {
        let orders = orders_without_an_end(&path, account).unwrap();
        orders.iter().map(|order| order.ibkr_id).collect()
    };
    assert_eq!(open("DU1"), [9, 0, 11, 12]);
    // Recovery sees the same orders, also the two in one symbol without an id.
    let (state, _) = reconstruct_state(&path).unwrap();
    let mut unknown: Vec<i32> = (state.orders.iter())
        .filter(|order| order.has_unknown_end())
        .map(|order| order.ibkr_id)
        .collect();
    unknown.sort_unstable();
    assert_eq!(unknown, [0, 9, 11, 12]);

    // The log is not read when it lies outside the working directory, as for a run.
    let elsewhere = tempfile::tempdir().unwrap();
    let result = settle_orders(&config, elsewhere.path(), &mut |_| panic!("it was read"));
    assert!(matches!(result, Err(Error::AuditPathOutsideWorkdir { .. })));

    let mut asked = Vec::new();
    let result = settle_orders(&config, dir.path(), &mut |order| {
        asked.push(order.to_string());
        Ok([0, 11].contains(&order.ibkr_id))
    });
    assert!(
        matches!(&result, Err(Error::Aborted(m)) if m.contains("2 of 4")),
        "{result:?}"
    );
    assert!(
        asked[0].starts_with("Buy 50 AAPL @ $160.00, IBKR order number 9, id nb-1, sent at 20"),
        "{asked:?}"
    );
    assert!(asked[1].contains("number unknown, id nb-1"), "{asked:?}");
    assert!(asked[2].contains("number 11, id unknown"), "{asked:?}");
    assert_eq!(open("DU1"), [9, 12]);
    assert_eq!(open("DU2"), [0], "the order of the other account stays");

    // A prompt that cannot be shown settles nothing.
    let result = settle_orders(&config, dir.path(), &mut |_| {
        Err(Error::Aborted("no terminal".into()))
    });
    assert!(matches!(result, Err(Error::Aborted(_))));
    assert_eq!(open("DU1"), [9, 12]);

    settle_orders(&config, dir.path(), &mut |_| Ok(true)).unwrap();
    assert!(open("DU1").is_empty());
    let (_, action) = reconstruct_state(&path).unwrap();
    assert_eq!(action, RecoveryAction::Restart);
    settle_orders(&config, dir.path(), &mut |_| {
        panic!("nothing is left to ask")
    })
    .unwrap();
}

/// An order that recovery cannot show must not look like "no order".
#[test]
fn an_order_that_cannot_be_shown_needs_a_manual_review() {
    let start = ("run_started", serde_json::json!({"account": "DU1"}));
    let plan = |symbol: &str| {
        let order =
            serde_json::json!({"symbol": symbol, "action": "Buy", "shares": 50, "limit": 160.0});
        ("diff_computed", serde_json::json!({"orders": [order]}))
    };
    let unreadable = ("order_sending", serde_json::json!({"symbol": "AAPL"}));
    let unnamed = ("order_submitted", serde_json::json!({"symbol": "AAPL"}));
    let replaced = [plan("AAPL"), ("order_sending", announced()), plan("MSFT")];
    let mut without_id = announced();
    without_id
        .as_object_mut()
        .unwrap()
        .remove("client_order_id");
    let without_id = ("order_sending", without_id);
    for order in [&[unreadable][..], &[unnamed], &[without_id], &replaced] {
        let dir = tempfile::tempdir().unwrap();
        let config = config(dir.path());
        let completed = ("run_completed", serde_json::json!({}));
        let mut log = vec![start.clone()];
        log.extend_from_slice(order);
        write_log(&config, dir.path(), &log);
        let action = reconstruct_state(&config.audit_path()).unwrap().1;
        assert_eq!(action, RecoveryAction::ManualReview, "{order:?}");
        // A later run does not hide it, also when the broker shows no open order.
        for symbols in [&["AAPL"][..], &[]] {
            let checked = serde_json::json!({
                "account": "DU1", "count": symbols.len(), "symbols": symbols
            });
            log.extend([
                start.clone(),
                ("open_orders_checked", checked),
                completed.clone(),
            ]);
            std::fs::remove_file(config.audit_path()).unwrap();
            write_log(&config, dir.path(), &log);
            let action = reconstruct_state(&config.audit_path()).unwrap().1;
            assert_eq!(action, RecoveryAction::ManualReview, "{order:?}");
        }
        // A person who looked can end it.
        settle_orders(&config, dir.path(), &mut |_| Ok(true)).unwrap();
        let action = reconstruct_state(&config.audit_path()).unwrap().1;
        assert_eq!(action, RecoveryAction::Restart, "{order:?}");
    }
}

#[test]
fn a_submitted_order_that_was_not_announced_is_shown() {
    let dir = tempfile::tempdir().unwrap();
    let config = config(dir.path());
    let start = ("run_started", serde_json::json!({"account": "DU1"}));
    let sent = |id: i64| {
        let order = serde_json::json!({
            "symbol": "AAPL", "action": "Buy", "shares": 50, "limit": 160.0, "ibkr_id": id
        });
        ("order_submitted", order)
    };
    write_log(&config, dir.path(), &[start.clone(), sent(9)]);
    let (state, action) = reconstruct_state(&config.audit_path()).unwrap();
    assert_eq!((state.orders.len(), state.orders[0].ibkr_id), (1, 9));
    assert_eq!(action, RecoveryAction::ManualReview);
    // 2^32 + 9 is not order 9.
    std::fs::remove_file(config.audit_path()).unwrap();
    write_log(&config, dir.path(), &[start, sent((1 << 32) + 9)]);
    let (state, action) = reconstruct_state(&config.audit_path()).unwrap();
    assert!(state.orders.is_empty());
    assert_eq!(action, RecoveryAction::ManualReview);
    assert!(nanobook_rebalancer::kill::verify_no_dangling_orders(&config.audit_path()).is_err());
}

/// One answer does not settle two cancel requests.
#[cfg(feature = "write_ahead_logging")]
#[test]
fn a_cancel_without_an_answer_stays_open_behind_a_later_one() {
    let cancel = |event: &'static str, id: u64| {
        (event, serde_json::json!({"order_id": id, "success": true}))
    };
    let action = |answers: &[u64]| {
        let dir = tempfile::tempdir().unwrap();
        let config = config(dir.path());
        let mut log = vec![
            ("run_started", serde_json::json!({"account": "DU1"})),
            cancel("cancel_intent", 1),
            cancel("cancel_intent", 2),
        ];
        log.extend(answers.iter().map(|id| cancel("cancel_result", *id)));
        // A run that is complete does not settle it either.
        log.push(("run_completed", serde_json::json!({})));
        write_log(&config, dir.path(), &log);
        reconstruct_state(&config.audit_path()).unwrap().1
    };
    assert_eq!(action(&[2]), RecoveryAction::ManualReview);
    assert_eq!(action(&[1, 2]), RecoveryAction::Restart);
}

#[test]
fn a_position_that_only_the_broker_has_is_reported() {
    let positions = |list: serde_json::Value| {
        (
            nanobook_rebalancer::audit::Checkpoint::PositionsFetched.as_event_name(),
            serde_json::json!({"positions": list}),
        )
    };
    let reported = |positions: Option<(&'static str, serde_json::Value)>| {
        let dir = tempfile::tempdir().unwrap();
        let config = config(dir.path());
        let mut log = vec![("run_started", serde_json::json!({"account": "DU1"}))];
        log.extend(positions);
        write_log(&config, dir.path(), &log);
        let (state, _) = reconstruct_state(&config.audit_path())?;
        let mut broker = MockBroker::builder()
            .with_position(Symbol::new("AAPL"), 30, 10_000)
            .build();
        broker.connect().unwrap();
        let report = nanobook_rebalancer::recovery::compare_broker_state(&broker, &state)?;
        Ok::<_, nanobook_rebalancer::error::Error>(report.discrepancies.len())
    };
    assert_eq!(reported(Some(positions(serde_json::json!([])))).unwrap(), 1);
    // The run stopped before it read them.
    assert_eq!(reported(None).unwrap(), 0);
    // A position that cannot be read is not "no position".
    let damaged = serde_json::json!([{"symbol": "AAPL", "qty": "30"}]);
    assert!(reported(Some(positions(damaged))).is_err());
}

/// A later run that stops while it reads the account settles nothing.
#[cfg(feature = "write_ahead_logging")]
#[test]
fn an_unanswered_read_does_not_hide_an_open_order_of_an_earlier_run() {
    let accepted = serde_json::json!({
        "symbol": "AAPL", "action": "Buy", "shares": 50, "limit": 160.0, "ibkr_id": 9
    });
    for read in [
        "account_summary_intent",
        "positions_intent",
        "quotes_intent",
    ] {
        let dir = tempfile::tempdir().unwrap();
        let config = config(dir.path());
        let start = ("run_started", serde_json::json!({"account": "DU1"}));
        write_log(
            &config,
            dir.path(),
            &[
                start.clone(),
                ("order_intent", announced()),
                ("order_submitted", accepted.clone()),
                start,
                (read, serde_json::json!({})),
            ],
        );
        let (_, action) = reconstruct_state(&config.audit_path()).unwrap();
        assert_eq!(action, RecoveryAction::ManualReview, "{read}");
        assert!(is_manual_review(run_recover(&config, &spec(), false, None)));
    }
}

/// Recovery writes id 0 for an order that IBKR lists only in its executions.
#[test]
fn a_fill_settles_only_the_order_that_it_names() {
    let dir = tempfile::tempdir().unwrap();
    let config = config(dir.path());
    let start = ("run_started", serde_json::json!({"account": "DU1"}));
    let msft = |extra: serde_json::Value| {
        let mut data = serde_json::json!({
            "symbol": "MSFT", "action": "Buy", "shares": 5, "limit": 400.0,
            "client_order_id": "nb-2"
        });
        data.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        data
    };
    let id_0 = serde_json::json!({"ibkr_id": 0});
    write_log(
        &config,
        dir.path(),
        &[
            start.clone(),
            ("order_sending", announced()),
            start,
            ("order_sending", msft(serde_json::json!({}))),
            ("order_submitted", msft(id_0.clone())),
            ("order_filled", msft(id_0)),
        ],
    );
    let (state, action) = reconstruct_state(&config.audit_path()).unwrap();
    let ended: Vec<_> = state
        .orders
        .iter()
        .map(|order| (order.symbol.as_str(), order.filled))
        .collect();
    assert_eq!(ended, [("AAPL", false), ("MSFT", true)]);
    assert_ne!(action, RecoveryAction::Restart);

    let dangling = nanobook_rebalancer::kill::verify_no_dangling_orders(&config.audit_path());
    let dangling: Vec<String> = dangling.unwrap().into_iter().map(|o| o.symbol).collect();
    assert_eq!(dangling, ["AAPL"]);
}

/// Two runs for one target use the same client order id. A fill settles one of
/// the two orders, and nobody can say which one.
#[test]
fn a_fill_does_not_settle_two_orders_with_the_same_client_order_id() {
    let dir = tempfile::tempdir().unwrap();
    let config = config(dir.path());
    let start = ("run_started", serde_json::json!({"account": "DU1"}));
    let mut submitted = announced();
    submitted["ibkr_id"] = 7.into();
    let filled = serde_json::json!({
        "symbol": "AAPL", "ibkr_id": 7, "filled": 50, "avg_price": 160.0,
        "commission": 1.0, "status": "Filled"
    });
    write_log(
        &config,
        dir.path(),
        &[
            start.clone(),
            ("order_sending", announced()),
            start,
            ("order_sending", announced()),
            ("order_submitted", submitted),
            ("order_filled", filled.clone()),
            ("order_filled", filled),
        ],
    );
    let (state, action) = reconstruct_state(&config.audit_path()).unwrap();
    let count = |is: fn(&RecoveredOrder) -> bool| state.orders.iter().filter(|o| is(o)).count();
    assert_eq!(count(|order| order.filled), 1);
    assert_eq!(count(RecoveredOrder::has_unknown_end), 1);
    assert_ne!(action, RecoveryAction::Restart);
}

/// Order ids can start again. A fill then belongs to the newest order.
#[test]
fn a_fill_with_a_reused_id_does_not_settle_the_earlier_order() {
    let dir = tempfile::tempdir().unwrap();
    let config = config(dir.path());
    let start = ("run_started", serde_json::json!({"account": "DU1"}));
    let sent = |symbol: &str| {
        let order = serde_json::json!({
            "symbol": symbol, "action": "Buy", "shares": 5, "limit": 10.0, "ibkr_id": 7
        });
        ("order_submitted", order)
    };
    let sending = |symbol: &str| {
        let order = serde_json::json!({
            "symbol": symbol, "action": "Buy", "shares": 5, "limit": 10.0,
            "client_order_id": symbol
        });
        ("order_sending", order)
    };
    write_log(
        &config,
        dir.path(),
        &[
            start.clone(),
            sending("AAPL"),
            sent("AAPL"),
            start,
            sending("MSFT"),
            sent("MSFT"),
            ("order_filled", serde_json::json!({"ibkr_id": 7})),
        ],
    );
    let (state, _) = reconstruct_state(&config.audit_path()).unwrap();
    let open: Vec<_> = state
        .orders
        .iter()
        .filter(|order| order.has_unknown_end())
        .map(|order| order.symbol.as_str())
        .collect();
    assert_eq!(open, ["AAPL"]);
    let dangling = nanobook_rebalancer::kill::verify_no_dangling_orders(&config.audit_path());
    let dangling: Vec<String> = dangling.unwrap().into_iter().map(|o| o.symbol).collect();
    assert_eq!(dangling, ["AAPL"]);
}

/// The last run can end well while an order of an earlier run is still open.
#[test]
fn a_complete_run_does_not_hide_an_open_order_of_an_earlier_run() {
    let dir = tempfile::tempdir().unwrap();
    let config = config(dir.path());
    let start = ("run_started", serde_json::json!({"account": "DU1"}));
    write_log(
        &config,
        dir.path(),
        &[
            start.clone(),
            ("order_sending", announced()),
            start,
            (
                "open_orders_checked",
                serde_json::json!({"account": "DU1", "count": 1, "symbols": ["AAPL"]}),
            ),
            ("run_completed", serde_json::json!({})),
        ],
    );
    let (state, action) = reconstruct_state(&config.audit_path()).unwrap();
    assert_eq!(state.orders.len(), 1);
    assert!(!state.run_completed);
    assert_ne!(action, RecoveryAction::Restart);
}

#[test]
fn both_orders_of_a_flip_are_followed() {
    let order = |action: &str, id: &str| {
        serde_json::json!({
            "symbol": "AAPL", "action": action, "shares": 50, "limit": 160.0,
            "client_order_id": id
        })
    };
    let dir = tempfile::tempdir().unwrap();
    let config = config(dir.path());
    write_log(
        &config,
        dir.path(),
        &[
            ("run_started", serde_json::json!({})),
            (
                "diff_computed",
                serde_json::json!({"orders": [order("SELL", ""), order("SELL SHORT", "")]}),
            ),
            ("order_sending", order("SELL", "nb-1")),
            (
                "order_submitted",
                serde_json::json!({"symbol": "AAPL", "ibkr_id": 1}),
            ),
            (
                "order_filled",
                serde_json::json!({"symbol": "AAPL", "ibkr_id": 1}),
            ),
            ("order_sending", order("SELL SHORT", "nb-2")),
        ],
    );
    let (state, _) = reconstruct_state(&config.audit_path()).unwrap();
    let [closing, opening] = &state.orders[..] else {
        panic!("{:?}", state.orders);
    };
    assert_eq!(closing.client_order_id.as_deref(), Some("nb-1"));
    assert!(closing.filled);
    assert_eq!(opening.client_order_id.as_deref(), Some("nb-2"));
    assert!(opening.is_incomplete());
}

#[cfg(feature = "write_ahead_logging")]
fn row(status: OrderState) -> BrokerOrderStatus {
    BrokerOrderStatus {
        id: OrderId(9),
        symbol: Some(Symbol::new("AAPL")),
        status,
        filled_quantity: 0,
        remaining_quantity: 50,
        avg_fill_price_cents: 0,
        client_order_id: Some("nb-1".into()),
    }
}

/// A recovery that found the order live, or that stopped after its first
/// record, asks again the next time.
#[cfg(feature = "write_ahead_logging")]
#[test]
fn recovery_can_run_again_until_the_order_is_over() {
    for live in [OrderState::Submitted, OrderState::Held] {
        let dir = tempfile::tempdir().unwrap();
        let config = config(dir.path());
        write_log(
            &config,
            dir.path(),
            &[
                ("run_started", serde_json::json!({"account": "DU1"})),
                ("order_sending", announced()),
                // A later run for another account.
                ("run_started", serde_json::json!({"account": "DU2"})),
            ],
        );
        let names = || -> Vec<String> {
            nanobook_rebalancer::audit::parse_audit_events(&config.audit_path())
                .unwrap()
                .into_iter()
                .skip(3)
                .map(|event| event.event)
                .collect()
        };
        let broker = connected();
        broker.set_open_order_statuses(vec![row(live)]);
        for _ in 0..2 {
            let result = run_recover(&config, &spec(), false, Some(&broker));
            assert!(is_manual_review(result));
            assert_eq!(names(), ["order_submitted"]);
        }

        broker.cancel_order(OrderId(9)).unwrap();
        run_recover(&config, &spec(), false, Some(&broker)).unwrap();
        assert_eq!(names(), ["order_submitted", "order_filled"]);
        run_recover(&config, &spec(), false, Some(&broker)).unwrap();
        assert_eq!(names().len(), 2);
    }
}

/// A broker connection with another client id than the one that sent the orders:
/// it sees them in the list of the account and cannot cancel them.
#[cfg(feature = "write_ahead_logging")]
struct OtherClient(MockBroker);

#[cfg(feature = "write_ahead_logging")]
impl Broker for OtherClient {
    fn connect(&mut self) -> Result<(), BrokerError> {
        self.0.connect()
    }
    fn disconnect(&mut self) -> Result<(), BrokerError> {
        self.0.disconnect()
    }
    fn positions(&self) -> Result<Vec<Position>, BrokerError> {
        self.0.positions()
    }
    fn account(&self) -> Result<Account, BrokerError> {
        self.0.account()
    }
    fn submit_order(&self, order: &BrokerOrder) -> Result<OrderId, BrokerError> {
        self.0.submit_order(order)
    }
    fn order_status(&self, id: OrderId) -> Result<BrokerOrderStatus, BrokerError> {
        self.0.order_status(id)
    }
    fn open_orders(&self) -> Result<Vec<BrokerOrderStatus>, BrokerError> {
        Ok(Vec::new())
    }
    fn all_open_orders(&self) -> Result<Vec<BrokerOrderStatus>, BrokerError> {
        self.0.all_open_orders()
    }
    fn cancel_order(&self, _: OrderId) -> Result<(), BrokerError> {
        Err(BrokerError::Order("the order of another client id".into()))
    }
    fn find_order(
        &self,
        symbol: &Symbol,
        client_order_id: &str,
    ) -> Result<Option<BrokerOrderStatus>, BrokerError> {
        self.0.find_order(symbol, client_order_id)
    }
    fn quote(&self, symbol: &Symbol) -> Result<Quote, BrokerError> {
        self.0.quote(symbol)
    }
}

/// IBKR can hold an order of another client id as inactive. It is not over.
#[cfg(feature = "write_ahead_logging")]
#[test]
fn a_held_order_of_another_client_id_gets_no_end() {
    let dir = tempfile::tempdir().unwrap();
    let config = config(dir.path());
    write_log(
        &config,
        dir.path(),
        &[
            ("run_started", serde_json::json!({"account": "DU1"})),
            ("order_sending", announced()),
        ],
    );
    let has_end = || {
        nanobook_rebalancer::audit::parse_audit_events(&config.audit_path())
            .unwrap()
            .iter()
            .any(|event| event.event == "order_filled")
    };
    let broker = OtherClient(connected());
    broker
        .0
        .set_open_order_statuses(vec![row(OrderState::Held)]);
    assert!(is_manual_review(run_recover(
        &config,
        &spec(),
        false,
        Some(&broker)
    )));
    assert!(!has_end());

    // The broker removes it. An order of another program that has the same
    // number, but another client order id, says nothing about it.
    assert!(broker.cancel_order(OrderId(9)).is_err());
    broker.0.cancel_order(OrderId(9)).unwrap();
    let mut other = row(OrderState::Submitted);
    other.client_order_id = Some("someone-else".into());
    broker.0.set_open_order_statuses(vec![other]);
    // That order is live, so the account is not ready for a restart.
    assert!(is_manual_review(run_recover(
        &config,
        &spec(),
        false,
        Some(&broker)
    )));
    assert!(has_end());
    broker.0.set_open_order_statuses(Vec::new());
    run_recover(&config, &spec(), false, Some(&broker)).unwrap();
}

/// An order of another API client, or one that the log calls over, can still
/// change the positions.
#[cfg(feature = "write_ahead_logging")]
#[test]
fn a_restart_is_not_safe_while_any_order_of_the_account_is_live() {
    let dir = tempfile::tempdir().unwrap();
    let config = config(dir.path());
    let mut submitted = announced();
    submitted["ibkr_id"] = 9.into();
    write_log(
        &config,
        dir.path(),
        &[
            ("run_started", serde_json::json!({"account": "DU1"})),
            ("order_sending", announced()),
            ("order_submitted", submitted),
            (
                "order_filled",
                serde_json::json!({"ibkr_id": 9, "client_order_id": "nb-1", "filled": 50}),
            ),
            ("run_completed", serde_json::json!({})),
        ],
    );
    let broker = OtherClient(connected());
    let recover = |orders: Vec<BrokerOrderStatus>| {
        broker.0.set_open_order_statuses(orders);
        run_recover(&config, &spec(), false, Some(&broker))
    };
    recover(Vec::new()).unwrap();
    recover(vec![row(OrderState::Filled)]).unwrap();
    // TWS and other programs number their orders on their own.
    let mut unnamed = row(OrderState::Submitted);
    unnamed.client_order_id = None;
    let mut other = row(OrderState::Submitted);
    other.client_order_id = Some("someone-else".into());
    for live in [
        unnamed,
        other,
        row(OrderState::Submitted),
        row(OrderState::Held),
    ] {
        assert!(is_manual_review(recover(vec![live])));
    }
}

/// The number of an order can belong to an order of another client. Then our
/// order is missing at the broker, and the other one is unknown to the log.
#[cfg(feature = "write_ahead_logging")]
#[test]
fn an_order_of_another_client_with_the_same_number_is_not_ours() {
    use nanobook_rebalancer::recovery::{Discrepancy, compare_broker_state};
    let dir = tempfile::tempdir().unwrap();
    let config = config(dir.path());
    let mut submitted = announced();
    submitted["ibkr_id"] = 9.into();
    write_log(
        &config,
        dir.path(),
        &[
            ("run_started", serde_json::json!({"account": "DU1"})),
            ("order_sending", announced()),
            ("order_submitted", submitted),
        ],
    );
    let (state, _) = reconstruct_state(&config.audit_path()).unwrap();
    let broker = OtherClient(connected());
    broker
        .0
        .set_open_order_statuses(vec![row(OrderState::Submitted)]);
    let report = compare_broker_state(&broker, &state).unwrap();
    assert!(report.discrepancies.is_empty(), "{report:?}");

    let mut other = row(OrderState::Submitted);
    other.client_order_id = Some("someone-else".into());
    broker.0.set_open_order_statuses(vec![other]);
    let report = compare_broker_state(&broker, &state).unwrap();
    assert!(
        matches!(
            report.discrepancies[..],
            [
                Discrepancy::OrphanOrder { .. },
                Discrepancy::MissingOrder { .. }
            ]
        ),
        "{report:?}"
    );

    // A symbol that cannot be read is no proof that the order is ours.
    let mut unreadable = row(OrderState::Submitted);
    unreadable.symbol = None;
    broker.0.set_open_order_statuses(vec![unreadable]);
    let report = compare_broker_state(&broker, &state).unwrap();
    assert!(
        matches!(report.discrepancies[0], Discrepancy::OrphanOrder { .. }),
        "{report:?}"
    );
}

/// A dry run does not settle the order that was about to be sent. Another live
/// order needs a review all the same.
#[cfg(feature = "write_ahead_logging")]
#[test]
fn a_live_order_that_the_log_does_not_know_stops_every_recovery() {
    let dir = tempfile::tempdir().unwrap();
    let config = config(dir.path());
    write_log(
        &config,
        dir.path(),
        &[
            ("run_started", serde_json::json!({"account": "DU1"})),
            ("order_sending", announced()),
        ],
    );
    let broker = OtherClient(connected());
    broker.0.set_open_order_statuses(Vec::new());
    run_recover(&config, &spec(), true, Some(&broker)).unwrap();
    let mut other = row(OrderState::Submitted);
    other.client_order_id = Some("someone-else".into());
    broker.0.set_open_order_statuses(vec![other]);
    assert!(is_manual_review(run_recover(
        &config,
        &spec(),
        true,
        Some(&broker)
    )));
}

/// One log with runs of two accounts, which used the same client order id.
#[cfg(feature = "write_ahead_logging")]
#[test]
fn reconciling_an_account_leaves_the_records_of_the_others_alone() {
    let dir = tempfile::tempdir().unwrap();
    let config = config(dir.path());
    let started = |account: &str| ("run_started", serde_json::json!({"account": account}));
    write_log(
        &config,
        dir.path(),
        &[
            started("DU2"),
            ("order_sending", announced()),
            started("DU1"),
            ("order_sending", announced()),
        ],
    );
    let (state, _) = reconstruct_state(&config.audit_path()).unwrap();
    assert_eq!(state.account.as_deref(), Some("DU1"));
    // Another run starts before the answers are written.
    let mut log = AuditLog::open_in(&config.audit_path(), dir.path()).unwrap();
    let (event, data) = started("DU2");
    log.log(event, data).unwrap();
    drop(log);

    let broker = connected();
    let mut ended = row(OrderState::Cancelled);
    (ended.filled_quantity, ended.remaining_quantity) = (20, 30);
    ended.avg_fill_price_cents = 9_007_199_254_740_993;
    broker.set_open_order_statuses(vec![ended.clone()]);
    nanobook_rebalancer::recovery::reconcile_incomplete_intents(
        &broker,
        &state,
        &config.audit_path(),
    )
    .unwrap();
    let events = nanobook_rebalancer::audit::parse_audit_events(&config.audit_path()).unwrap();
    let added: Vec<_> = events[5..]
        .iter()
        .map(|event| (event.event.as_str(), event.data["account"].as_str()))
        .collect();
    assert_eq!(
        added,
        [
            ("order_submitted", Some("DU1")),
            ("order_filled", Some("DU1"))
        ]
    );
    // This price does not fit in an `f64`.
    assert_eq!(events[6].data["avg_price_cents"], 9_007_199_254_740_993_i64);

    // The broker tells the shares, but not the price of all of them.
    ended.avg_fill_price_cents = 0;
    broker.set_open_order_statuses(vec![ended]);
    nanobook_rebalancer::recovery::reconcile_incomplete_intents(
        &broker,
        &state,
        &config.audit_path(),
    )
    .unwrap();
    let events = nanobook_rebalancer::audit::parse_audit_events(&config.audit_path()).unwrap();
    let last = &events.last().unwrap().data;
    assert_eq!(last["filled"], 20);
    assert!(last["avg_price"].is_null() && last["avg_price_cents"].is_null());
}

/// Two runs for one target send the same client order id. The broker's answer
/// does not say which of the two orders it means.
#[cfg(feature = "write_ahead_logging")]
#[test]
fn one_answer_never_settles_two_orders() {
    let dir = tempfile::tempdir().unwrap();
    let config = config(dir.path());
    let started = || ("run_started", serde_json::json!({"account": "DU1"}));
    // An older version did not log the check of the open orders.
    write_log(
        &config,
        dir.path(),
        &[
            started(),
            ("order_intent", announced()),
            started(),
            ("order_intent", announced()),
            (
                "order_submitted",
                serde_json::json!({"symbol": "AAPL", "ibkr_id": 9}),
            ),
            (
                "order_filled",
                serde_json::json!({"ibkr_id": 9, "filled": 50}),
            ),
        ],
    );
    let broker = connected();
    broker.set_open_order_statuses(vec![row(OrderState::Filled)]);
    let result = run_recover(&config, &spec(), false, Some(&broker));
    assert!(
        matches!(&result, Err(Error::Recovery(m)) if m.contains("nb-1") && m.contains("two")),
        "{result:?}"
    );
    let events = nanobook_rebalancer::audit::parse_audit_events(&config.audit_path()).unwrap();
    assert_eq!(events.len(), 6, "nothing is added to the log");
}

/// The answer can mean the finished order of any run that used the id, also of
/// one that is not the last and also when it came first.
#[cfg(feature = "write_ahead_logging")]
#[test]
fn an_id_that_several_runs_used_is_never_guessed() {
    let started = || ("run_started", serde_json::json!({"account": "DU1"}));
    let intent = || ("order_intent", announced());
    let filled = || {
        [
            (
                "order_submitted",
                serde_json::json!({"symbol": "AAPL", "ibkr_id": 9}),
            ),
            (
                "order_filled",
                serde_json::json!({"ibkr_id": 9, "filled": 50}),
            ),
        ]
    };
    let mut open_first = vec![started(), intent(), started(), intent()];
    open_first.extend(filled());
    open_first.push(started());
    let mut open_last = vec![started(), intent()];
    open_last.extend(filled());
    open_last.extend([started(), intent()]);
    for log in [open_first, open_last] {
        let dir = tempfile::tempdir().unwrap();
        let config = config(dir.path());
        write_log(&config, dir.path(), &log);
        let broker = connected();
        broker.set_open_order_statuses(vec![row(OrderState::Filled)]);
        let result = run_recover(&config, &spec(), false, Some(&broker));
        assert!(
            matches!(&result, Err(Error::Recovery(m)) if m.contains("nb-1") && m.contains("two")),
            "{result:?}"
        );
        let events = nanobook_rebalancer::audit::parse_audit_events(&config.audit_path()).unwrap();
        assert_eq!(events.len(), log.len(), "nothing is added to the log");
    }
}

/// The broker lists only the orders of the current day.
#[cfg(feature = "write_ahead_logging")]
#[test]
fn an_accepted_order_that_the_broker_lists_no_more_is_named_in_the_error() {
    let dir = tempfile::tempdir().unwrap();
    let config = config(dir.path());
    let accepted = serde_json::json!({
        "symbol": "AAPL", "action": "Buy", "shares": 50, "limit": 160.0, "ibkr_id": 9
    });
    write_log(
        &config,
        dir.path(),
        &[
            ("run_started", serde_json::json!({"account": "DU1"})),
            ("order_intent", announced()),
            ("order_submitted", accepted),
        ],
    );
    let result = run_recover(&config, &spec(), false, Some(&connected()));
    assert!(
        matches!(&result, Err(Error::Recovery(m)) if m.contains("nb-1") && m.contains("no more")),
        "{result:?}"
    );
    let events = nanobook_rebalancer::audit::parse_audit_events(&config.audit_path()).unwrap();
    assert_eq!(events.len(), 3, "nothing is added to the log");
}

#[test]
fn a_live_order_that_the_log_does_not_know_blocks_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let config = config(dir.path());
    write_log(
        &config,
        dir.path(),
        &[("run_started", serde_json::json!({}))],
    );
    let broker = connected();
    run_recover(&config, &spec(), false, Some(&broker)).unwrap();

    broker.set_open_order_statuses(vec![BrokerOrderStatus {
        id: OrderId(9),
        symbol: Some(Symbol::new("AAPL")),
        status: OrderState::Submitted,
        filled_quantity: 0,
        remaining_quantity: 50,
        avg_fill_price_cents: 0,
        client_order_id: None,
    }]);
    let result = run_recover(&config, &spec(), false, Some(&broker));
    assert!(is_manual_review(result));
}

#[test]
fn a_broker_that_does_not_answer_is_an_error_not_a_match() {
    let dir = tempfile::tempdir().unwrap();
    let config = config(dir.path());
    write_log(
        &config,
        dir.path(),
        &[("run_started", serde_json::json!({}))],
    );
    // Not connected: every question fails.
    let broker = MockBroker::builder().build();
    assert!(run_recover(&config, &spec(), false, Some(&broker)).is_err());
}

#[cfg(feature = "write_ahead_logging")]
#[test]
fn a_failed_cancel_is_settled_only_by_a_success_for_the_same_order() {
    for (second, action) in [
        (5, RecoveryAction::Restart),
        (6, RecoveryAction::ManualReview),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let config = config(dir.path());
        let cancel = |id: u64, success: bool| {
            (
                "cancel_result",
                serde_json::json!({"order_id": id, "success": success}),
            )
        };
        write_log(
            &config,
            dir.path(),
            &[
                ("run_started", serde_json::json!({})),
                cancel(5, false),
                cancel(second, true),
            ],
        );
        let (_, got) = reconstruct_state(&config.audit_path()).unwrap();
        assert_eq!(got, action, "success for order {second}");
    }
}

#[cfg(feature = "write_ahead_logging")]
#[test]
fn a_failed_cancel_of_an_earlier_run_counts_until_no_order_is_open() {
    for (open, action) in [
        (None, RecoveryAction::ManualReview),
        (Some(1), RecoveryAction::ManualReview),
        (Some(0), RecoveryAction::Restart),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let config = config(dir.path());
        let start = ("run_started", serde_json::json!({"account": "DU1"}));
        let mut events = vec![
            start.clone(),
            (
                "cancel_result",
                serde_json::json!({"order_id": 5, "success": false}),
            ),
            start,
        ];
        events.extend(open.map(|count| {
            (
                "open_orders_checked",
                serde_json::json!({"account": "DU1", "count": count, "symbols": vec!["X"; count]}),
            )
        }));
        events.push(("run_completed", serde_json::json!({})));
        write_log(&config, dir.path(), &events);
        let (_, got) = reconstruct_state(&config.audit_path()).unwrap();
        assert_eq!(got, action, "{open:?} open orders");
    }
}

/// Two orders of one id, and the log has no readable time for them. An answer can
/// mean either, so it ends none of them, and `settle` says so.
#[test]
fn an_answer_that_can_mean_two_orders_ends_none() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = config(dir.path());
    // A relative directory is one of the working directory, as for a run.
    let audit_path = config.audit_path();
    config.logging.dir = ".".into();
    let mut order = announced();
    order["event"] = "order_sending".into();
    order["ts"] = "unknown".into();
    let line = format!("{order}\n");
    for (log, is_settled) in [(line.repeat(2), false), (line, true)] {
        std::fs::write(&audit_path, log).unwrap();
        let result = settle_orders(&config, dir.path(), &mut |_| Ok(true));
        assert_eq!(result.is_ok(), is_settled, "{result:?}");
    }
}

/// Two runs for one target use the same client order id, so only the time tells
/// their orders apart. Recovery and the check before a run read the same answer.
#[test]
fn a_settlement_ends_the_order_of_its_time_only() {
    let first = "2026-12-28T10:00:00Z";
    let second = "2026-12-28T11:00:00.000000500Z";
    for (id, settled, left) in [
        ("nb-1", second, vec![first]),
        ("nb-1", first, vec![second]),
        ("nb-1", "2026-12-28T12:00:00Z", vec![first, second]),
        ("nb-2", second, vec![first, second]),
        // Without a readable time, nobody can tell which one is meant.
        ("nb-1", "unknown", vec![first, second]),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let config = config(dir.path());
        let event = |name: &str, ts: &str, mut data: serde_json::Value| {
            data["event"] = name.into();
            data["ts"] = ts.into();
            data["account"] = "DU1".into();
            format!("{data}\n")
        };
        let mut log = String::new();
        for sent_at in [first, second] {
            log += &event("run_started", sent_at, serde_json::json!({}));
            log += &event("order_sending", sent_at, announced());
        }
        let mut answer = announced();
        answer["client_order_id"] = id.into();
        answer["sent_at"] = settled.into();
        log += &event("order_settled", "2026-12-28T13:00:00Z", answer);
        std::fs::write(config.audit_path(), log).unwrap();

        let times = |orders: Vec<time::OffsetDateTime>| -> Vec<String> {
            let format = &time::format_description::well_known::Rfc3339;
            let texts = orders.iter().map(|at| at.format(format).unwrap());
            texts.collect()
        };
        let open = orders_without_an_end(&config.audit_path(), "DU1").unwrap();
        let open = times(open.iter().map(|order| order.timestamp).collect());
        let (state, action) = reconstruct_state(&config.audit_path()).unwrap();
        let unknown = state.orders.iter().filter(|order| order.has_unknown_end());
        let unknown = times(unknown.filter_map(|order| order.sent_at).collect());
        let left: Vec<_> = left
            .iter()
            .map(|at| at.replace(".000000500", ".0000005"))
            .collect();
        assert_eq!(open, left, "{id} {settled}");
        assert_eq!(unknown, left, "{id} {settled}");
        assert_ne!(action, RecoveryAction::Restart);
    }
}

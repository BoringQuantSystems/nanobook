//! Recovery must not call an account safe while an order may be live.

use nanobook::Symbol;
use nanobook_broker::Broker;
use nanobook_broker::mock::MockBroker;
use nanobook_broker::types::{BrokerOrderStatus, OrderId, OrderState};
use nanobook_rebalancer::audit::AuditLog;
use nanobook_rebalancer::config::Config;
use nanobook_rebalancer::error::Error;
use nanobook_rebalancer::recovery::{RecoveryAction, reconstruct_state, run_recover};
use nanobook_rebalancer::target::TargetSpec;

fn config(dir: &std::path::Path) -> Config {
    toml::from_str(&format!(
        r#"
[connection]
host = "127.0.0.1"
port = 4002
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

#[test]
fn an_order_of_an_earlier_run_counts_until_the_broker_shows_that_it_is_over() {
    let started = |account: &str| ("run_started", serde_json::json!({"account": account}));
    let checked = |account: &str, open: &[&str]| {
        (
            "open_orders_checked",
            serde_json::json!({"account": account, "count": open.len(), "symbols": open}),
        )
    };
    for (later, settled) in [
        // The new run stopped before it asked the broker.
        (vec![started("DU1")], false),
        (vec![started("DU1"), checked("DU1", &["AAPL"])], false),
        (vec![started("DU2"), checked("DU2", &[])], false),
        (vec![started("DU1"), checked("DU1", &["MSFT"])], true),
        (vec![started("DU1"), checked("DU1", &[])], true),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let config = config(dir.path());
        let mut events = vec![started("DU1"), ("order_sending", announced())];
        events.extend(later.clone());
        write_log(&config, dir.path(), &events);

        // The configured account is DU1.
        let result = run_recover(&config, &spec(), true, None);
        assert_eq!(result.is_ok(), settled, "{later:?}");
        if later[0] == started("DU1") {
            let (state, action) = reconstruct_state(&config.audit_path()).unwrap();
            assert_eq!(state.orders.is_empty(), settled, "{later:?}");
            assert_eq!(action == RecoveryAction::Restart, settled, "{later:?}");
        }
    }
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
    // IBKR also reports an order that it holds as inactive as refused.
    for live in [OrderState::Submitted, OrderState::Rejected] {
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

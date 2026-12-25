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
fn the_orders_of_an_earlier_run_do_not_mix_with_the_last_run() {
    let dir = tempfile::tempdir().unwrap();
    let config = config(dir.path());
    write_log(
        &config,
        dir.path(),
        &[
            ("run_started", serde_json::json!({})),
            ("order_sending", announced()),
            ("run_started", serde_json::json!({})),
        ],
    );
    let (state, action) = reconstruct_state(&config.audit_path()).unwrap();
    assert!(state.orders.is_empty());
    // The next run reads the open orders and the positions itself.
    assert_eq!(action, RecoveryAction::Restart);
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

#![cfg(feature = "persistence")]

use nanobook::{Event, Exchange, Price, Side, TimeInForce, persistence};

#[test]
fn base_log_round_trips_and_replays_unchanged() {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/legacy_events.jsonl"
    );
    let original = std::fs::read(path).unwrap();
    let events = persistence::load_events(std::path::Path::new(path)).unwrap();
    assert_eq!(events.len(), 9);
    assert!(matches!(events[0], Event::SubmitLimit { .. }));
    assert!(matches!(events[1], Event::SubmitMarket { .. }));
    assert!(matches!(events[3], Event::Modify { .. }));
    assert!(matches!(events[4], Event::Cancel { .. }));
    assert!(matches!(events[5], Event::SubmitStopMarket { .. }));
    assert!(matches!(events[6], Event::SubmitStopLimit { .. }));
    assert!(matches!(events[7], Event::SubmitTrailingStopMarket { .. }));
    assert!(matches!(events[8], Event::SubmitTrailingStopLimit { .. }));

    let output = std::env::temp_dir().join(format!("nanobook-legacy-{}.jsonl", std::process::id()));
    persistence::save_events(&events, &output).unwrap();
    assert_eq!(std::fs::read(&output).unwrap(), original);
    std::fs::remove_file(output).unwrap();

    let replay = Exchange::replay(&events);
    let mut expected = Exchange::new();
    expected.submit_limit(Side::Sell, Price(100), 2, TimeInForce::GTC);
    expected.submit_market(Side::Buy, 1);
    assert_eq!(replay.trades(), expected.trades());
    assert_eq!(replay.trades().len(), 1);
    assert_eq!(replay.last_trade_price(), Some(Price(100)));
}

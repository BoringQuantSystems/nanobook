#![cfg(feature = "persistence")]

use nanobook::{
    Event, Exchange, OrderId, OrderStatus, Price, Side, StopStatus, TimeInForce, persistence,
};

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

    let book = replay.full_book();
    assert!(book.bids.is_empty());
    assert_eq!(book.asks.len(), 1);
    assert_eq!((book.asks[0].price, book.asks[0].quantity), (Price(100), 1));
    for (id, status, remaining) in [
        (1, OrderStatus::PartiallyFilled, 1),
        (2, OrderStatus::Filled, 0),
        (3, OrderStatus::Cancelled, 0),
        (4, OrderStatus::Cancelled, 0),
    ] {
        let order = replay.get_order(OrderId(id)).unwrap();
        assert_eq!(
            (order.status, order.remaining_quantity),
            (status, remaining)
        );
    }
    assert_eq!(replay.pending_stop_count(), 4);
    for (id, stop_price) in [(5, 110), (6, 80), (7, 120), (8, 70)] {
        let stop = replay.get_stop_order(OrderId(id)).unwrap();
        assert_eq!(stop.status, StopStatus::Pending);
        assert_eq!(stop.stop_price, Price(stop_price));
    }
}

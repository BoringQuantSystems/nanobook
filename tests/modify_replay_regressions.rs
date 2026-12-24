#![cfg(feature = "event-log")]

use nanobook::{Exchange, OrderOwner, Price, Side, StopStatus, StpPolicy, TimeInForce};

#[test]
fn modified_order_retains_owner() {
    let owner = OrderOwner(7);
    let mut exchange = Exchange::new().with_stp_policy(StpPolicy::CancelNewest);
    let bid = exchange.submit_limit_with_owner(Side::Buy, Price(90), 1, TimeInForce::GTC, owner);
    exchange.submit_limit_with_owner(Side::Sell, Price(100), 1, TimeInForce::GTC, owner);
    let changed = exchange.modify(bid.order_id, Price(100), 1);
    assert!(
        changed.trades.is_empty(),
        "a changed order traded with its owner"
    );
    let replacement = exchange.get_order(changed.new_order_id.unwrap()).unwrap();
    assert_eq!(replacement.owner, Some(owner));
}

#[test]
fn modify_trade_starts_stop_and_updates_last_price() {
    let mut exchange = Exchange::new();
    let bid = exchange.submit_limit(Side::Buy, Price(90), 1, TimeInForce::GTC);
    exchange.submit_limit(Side::Sell, Price(100), 1, TimeInForce::GTC);
    let stop = exchange.submit_stop_market(Side::Buy, Price(100), 1);
    let changed = exchange.modify(bid.order_id, Price(100), 1);
    assert_eq!(changed.trades.len(), 1);
    assert_eq!(exchange.last_trade_price(), Some(Price(100)));
    assert_eq!(
        exchange.get_stop_order(stop.order_id).unwrap().status,
        StopStatus::Triggered
    );
}

#[test]
fn owner_and_policy_survive_replay() {
    let owner = OrderOwner(7);
    let mut exchange = Exchange::new().with_stp_policy(StpPolicy::CancelNewest);
    exchange.submit_limit_with_owner(Side::Sell, Price(100), 1, TimeInForce::GTC, owner);
    exchange.submit_limit_with_owner(Side::Buy, Price(100), 1, TimeInForce::GTC, owner);
    let replayed = Exchange::replay(exchange.events());
    assert_eq!(replayed.stp_policy(), exchange.stp_policy());
    assert_eq!(replayed.trades(), exchange.trades());
}

#[cfg(feature = "serde")]
#[test]
fn symbol_deserializes_from_reader() {
    use nanobook::Symbol;
    let symbol: Symbol = serde_json::from_reader(std::io::Cursor::new(b"\"AAPL\"")).unwrap();
    assert_eq!(symbol.as_str(), "AAPL");
    let err =
        serde_json::from_reader::<_, Symbol>(std::io::Cursor::new(b"\"TOOLONGNAME\"")).unwrap_err();
    assert!(err.to_string().contains("Symbol must be at most 8 bytes"));
}

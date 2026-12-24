//! Run against the pre-change commit to generate tests/fixtures/legacy_events.jsonl.
use nanobook::{Exchange, Price, Side, TimeInForce, TrailMethod};

fn main() {
    let mut ex = Exchange::new();
    ex.submit_limit(Side::Sell, Price(100), 2, TimeInForce::GTC);
    ex.submit_market(Side::Buy, 1);
    let bid = ex.submit_limit(Side::Buy, Price(90), 1, TimeInForce::GTC);
    let changed = ex.modify(bid.order_id, Price(91), 1);
    ex.cancel(changed.new_order_id.unwrap());
    ex.submit_stop_market(Side::Buy, Price(110), 1);
    ex.submit_stop_limit(Side::Sell, Price(80), Price(79), 1, TimeInForce::GTC);
    ex.submit_trailing_stop_market(Side::Buy, Price(120), 1, TrailMethod::Fixed(5));
    ex.submit_trailing_stop_limit(
        Side::Sell,
        Price(70),
        Price(69),
        1,
        TimeInForce::GTC,
        TrailMethod::Fixed(5),
    );
    for event in ex.events() {
        println!("{}", serde_json::to_string(event).unwrap());
    }
}

#![cfg(feature = "event-log")]

use nanobook::{
    Exchange, Order, OrderId, OrderOwner, Price, Side, StpPolicy, TimeInForce, TrailMethod,
};
use proptest::prelude::*;

fn resting(exchange: &Exchange, side: Side) -> Vec<Order> {
    exchange
        .book()
        .side(side)
        .iter_best_to_worst()
        .flat_map(|(_, level)| level.iter())
        .map(|id| exchange.get_order(id).unwrap().clone())
        .collect()
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(1000))]

    #[test]
    fn replay_preserves_live_state(ops in prop::collection::vec((any::<u8>(), any::<u8>(), any::<u8>(), any::<u8>()), 1..40)) {
        let mut live = Exchange::new();
        let mut ids = Vec::new();
        for (action, side_bit, price_bit, qty_bit) in ops {
            let side = if side_bit & 1 == 0 { Side::Buy } else { Side::Sell };
            let price = Price(95 + i64::from(price_bit % 11));
            let qty = 1 + u64::from(qty_bit % 5);
            match action % 14 {
                0 => ids.push(live.submit_limit(side, price, qty, TimeInForce::GTC).order_id),
                1 => ids.push(live.submit_limit_with_owner(side, price, qty, TimeInForce::GTC, OrderOwner(u32::from(qty_bit % 3))).order_id),
                2 => ids.push(live.submit_limit(side, price, qty, TimeInForce::IOC).order_id),
                3 => ids.push(live.submit_limit_with_owner(side, price, qty, TimeInForce::IOC, OrderOwner(u32::from(qty_bit % 3))).order_id),
                4 => ids.push(live.submit_limit(side, price, qty, TimeInForce::FOK).order_id),
                5 => ids.push(live.submit_limit_with_owner(side, price, qty, TimeInForce::FOK, OrderOwner(u32::from(qty_bit % 3))).order_id),
                6 => ids.push(live.submit_market(side, qty).order_id),
                7 if !ids.is_empty() => { live.cancel(ids[usize::from(qty_bit) % ids.len()]); },
                8 if !ids.is_empty() => { live.modify(ids[usize::from(qty_bit) % ids.len()], price, qty); },
                9 => { live.submit_stop_market(side, price, qty); },
                10 => { live.submit_stop_limit(side, price, price, qty, TimeInForce::GTC); },
                11 => { live.submit_trailing_stop_market(side, price, qty, TrailMethod::Fixed(2)); },
                12 => { live.submit_trailing_stop_limit(side, price, price, qty, TimeInForce::GTC, TrailMethod::Fixed(2)); },
                _ => live.set_stp_policy(match price_bit % 4 {
                    0 => StpPolicy::Off,
                    1 => StpPolicy::CancelNewest,
                    2 => StpPolicy::CancelOldest,
                    _ => StpPolicy::DecrementAndCancel,
                }),
            }
        }
        let replay = Exchange::replay(live.events());
        prop_assert_eq!(replay.trades(), live.trades());
        prop_assert_eq!(resting(&replay, Side::Buy), resting(&live, Side::Buy));
        prop_assert_eq!(resting(&replay, Side::Sell), resting(&live, Side::Sell));
        prop_assert_eq!(replay.last_trade_price(), live.last_trade_price());
        prop_assert_eq!(replay.stp_policy(), live.stp_policy());
        prop_assert_eq!(replay.events(), live.events());
        let max_id = replay.book().peek_next_order_id().0.max(live.book().peek_next_order_id().0);
        for raw_id in 1..max_id {
            let id = OrderId(raw_id);
            prop_assert_eq!(format!("{:?}", replay.get_stop_order(id)), format!("{:?}", live.get_stop_order(id)));
        }
    }
}

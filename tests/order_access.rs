//! Checks every public way to reach or change a stored order.
//!
//! A cleanup must only drop finished orders. It must not change a later result.

use std::collections::HashSet;

use nanobook::{
    Exchange, Order, OrderBook, OrderId, OrderOwner, Price, Side, StpPolicy, TimeInForce,
};
use proptest::prelude::*;

/// IDs at the start, on both sides of a group of 1,024, and far away.
const IDS: [u64; 7] = [1, 2, 1023, 1024, 3000, 1 << 40, u64::MAX];

/// The full state of a value, for types without `==`.
fn text(value: &impl std::fmt::Debug) -> String {
    format!("{value:?}")
}

fn bid(id: u64) -> Order {
    Order::new(OrderId(id), Side::Buy, Price(100), 10, id, TimeInForce::GTC)
}

fn book_with_ids() -> OrderBook {
    let mut book = OrderBook::new();
    for id in IDS {
        book.add_order(bid(id));
    }
    book
}

#[test]
fn an_order_keeps_its_key_when_its_id_is_edited_in_place() {
    for id in IDS {
        let mut book = book_with_ids();
        book.get_order_mut(OrderId(id)).unwrap().id = OrderId(77);
        for other in IDS.into_iter().filter(|other| *other != id) {
            book.cancel_order(OrderId(other)).unwrap();
        }

        assert_eq!(book.clear_history(), IDS.len() - 1);
        assert_eq!(book.get_order(OrderId(id)).unwrap().id, OrderId(77));
        assert!(!book.contains_order(OrderId(77)));
        assert_eq!(book.cancel_order(OrderId(id)), Some(10));
        assert_eq!(book.best_bid(), None);
    }
}

#[test]
fn a_cleanup_drops_the_finished_ids_and_no_other() {
    for id in IDS {
        let mut book = book_with_ids();
        book.cancel_order(OrderId(id)).unwrap();
        assert!(book.contains_order(OrderId(id)));

        assert_eq!(book.clear_history(), 1);
        assert_eq!(book.clear_history(), 0);
        assert_eq!(book.order_count(), IDS.len() - 1);
        for other in IDS {
            assert_eq!(book.contains_order(OrderId(other)), other != id);
        }

        // The freed ID can be stored again.
        book.add_order(bid(id));
        assert_eq!(book.get_order(OrderId(id)).unwrap().remaining_quantity, 10);
        assert_eq!(book.active_order_count(), IDS.len());
    }
}

#[derive(Clone, Debug)]
enum Action {
    Submit(Side, i64, u64, TimeInForce, u32),
    Cancel(usize),
    Modify(usize, i64, u64),
    Edit(usize, u32),
    Compact,
    Clear,
    /// Uses up IDs, so that the live orders are far apart.
    SkipIds(u16),
}

fn action() -> impl Strategy<Value = Action> {
    let side = prop_oneof![Just(Side::Buy), Just(Side::Sell)];
    let tif = prop_oneof![
        4 => Just(TimeInForce::GTC),
        1 => Just(TimeInForce::IOC),
        1 => Just(TimeInForce::FOK),
    ];
    prop_oneof![
        8 => (side, 95..105i64, 1..30u64, tif, 1..4u32)
            .prop_map(|(side, price, qty, tif, owner)| Action::Submit(side, price, qty, tif, owner)),
        3 => any::<usize>().prop_map(Action::Cancel),
        2 => (any::<usize>(), 95..105i64, 1..30u64).prop_map(|(i, p, q)| Action::Modify(i, p, q)),
        1 => (any::<usize>(), 1..4u32).prop_map(|(i, owner)| Action::Edit(i, owner)),
        1 => Just(Action::Compact),
        2 => Just(Action::Clear),
        1 => (1..1500u16).prop_map(Action::SkipIds),
    ]
}

fn policy() -> impl Strategy<Value = StpPolicy> {
    prop_oneof![
        Just(StpPolicy::Off),
        Just(StpPolicy::CancelNewest),
        Just(StpPolicy::CancelOldest),
        Just(StpPolicy::DecrementAndCancel),
    ]
}

proptest! {
    /// Two exchanges get the same calls. Only `cleaned` forgets finished orders.
    /// `known` holds the IDs that `cleaned` must still find.
    #[test]
    fn a_cleanup_changes_no_later_result(
        actions in prop::collection::vec(action(), 1..120),
        policy in policy(),
    ) {
        let mut cleaned = Exchange::new().with_stp_policy(policy);
        let mut full = Exchange::new().with_stp_policy(policy);
        let mut ids = vec![OrderId(1)];
        let mut known: HashSet<OrderId> = HashSet::new();
        let active = |exchange: &Exchange, id| exchange.get_order(id).is_some_and(Order::is_active);

        for action in actions {
            match action {
                Action::Submit(side, price, qty, tif, owner) => {
                    let (price, owner) = (Price(price), OrderOwner(owner));
                    let result = full.submit_limit_with_owner(side, price, qty, tif, owner);
                    ids.push(result.order_id);
                    // A killed FOK order is never stored.
if full.get_order(result.order_id).is_some() { known.insert(result.order_id); }
                    let other = cleaned.submit_limit_with_owner(side, price, qty, tif, owner);
                    prop_assert_eq!(text(&result), text(&other));
                }
                Action::Cancel(i) => {
                    let id = ids[i % ids.len()];
                    if active(&full, id) {
                        let (a, b) = (full.cancel(id), cleaned.cancel(id));
                        prop_assert_eq!(text(&a), text(&b));
                    } else {
                        prop_assert!(!cleaned.cancel(id).success);
                    }
                }
                Action::Modify(i, price, qty) => {
                    let id = ids[i % ids.len()];
                    if active(&full, id) {
                        let a = full.modify(id, Price(price), qty);
                        let b = cleaned.modify(id, Price(price), qty);
                        prop_assert_eq!(text(&a), text(&b));
                        if let Some(new) = a.new_order_id {
                            ids.push(new);
                            if full.get_order(new).is_some() { known.insert(new); }
                        }
                    }
                }
                Action::Edit(i, owner) => {
                    let id = ids[i % ids.len()];
                    for exchange in [&mut full, &mut cleaned] {
                        if let Some(order) = exchange.book_mut().get_order_mut(id) {
                            order.owner = Some(OrderOwner(owner));
                        }
                    }
                }
                // Compaction renumbers the queue positions, so both get it.
Action::Compact => { full.compact(); cleaned.compact(); }
                Action::Clear => {
                    let before = known.len();
                    known.retain(|id| active(&full, *id));
                    prop_assert_eq!(cleaned.clear_order_history(), before - known.len());
                }
                Action::SkipIds(n) => {
                    for _ in 0..n {
                        let id = full.book_mut().next_order_id();
                        prop_assert_eq!(id, cleaned.book_mut().next_order_id());
                    }
                }
            }

            prop_assert_eq!(text(&full.full_book()), text(&cleaned.full_book()));
            prop_assert_eq!(cleaned.book().order_count(), known.len());
            for id in &ids {
                let expected = full.get_order(*id).filter(|_| known.contains(id));
                prop_assert_eq!(text(&expected), text(&cleaned.get_order(*id)));
            }
        }
        prop_assert_eq!(text(&full.trades()), text(&cleaned.trades()));
    }
}

#[cfg(feature = "event-log")]
#[test]
fn a_replay_gives_the_same_book_after_a_cleanup() {
    let mut exchange = Exchange::new();
    let mut live = Vec::new();
    for i in 0..3000u64 {
        let id = exchange
            .submit_limit(Side::Buy, Price(90 + (i % 7) as i64), 5, TimeInForce::GTC)
            .order_id;
        if i % 500 == 0 {
            live.push(id);
        } else {
            exchange.cancel(id);
        }
        if i % 1100 == 0 {
            exchange.clear_order_history();
        }
    }
    exchange.submit_limit(Side::Sell, Price(93), 12, TimeInForce::GTC);
    exchange.clear_order_history();

    let replayed = Exchange::replay(exchange.events());
    assert_eq!(text(&replayed.full_book()), text(&exchange.full_book()));
    assert_eq!(text(&replayed.trades()), text(&exchange.trades()));
    for id in live {
        let kept = exchange.get_order(id);
        let expected = replayed.get_order(id).filter(|order| order.is_active());
        assert_eq!(text(&kept), text(&expected));
    }
}

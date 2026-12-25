//! A generated order ID never equals an ID that the caller stored.
//! Matching ends even when a caller edits a resting order.

#![allow(clippy::inconsistent_digit_grouping)]

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use nanobook::{
    Exchange, Order, OrderBook, OrderId, OrderOwner, OrderStatus, Price, Side, StpPolicy,
    TimeInForce,
};

const PRICE: Price = Price(100_00);

/// Run `body` on its own thread. Fail if it does not end in 20 seconds.
fn within_limit(body: impl FnOnce() + Send + 'static) {
    let (done, wait) = mpsc::channel();
    let worker = thread::spawn(move || {
        body();
        let _ = done.send(());
    });
    if let Err(mpsc::RecvTimeoutError::Timeout) = wait.recv_timeout(Duration::from_secs(20)) {
        panic!("matching did not end");
    }
    if let Err(cause) = worker.join() {
        std::panic::resume_unwind(cause);
    }
}

fn stored(id: u64, side: Side, quantity: u64) -> Order {
    Order::new(OrderId(id), side, PRICE, quantity, id, TimeInForce::GTC)
}

fn assert_no_level(book: &OrderBook, side: Side) {
    let levels = match side {
        Side::Buy => book.bids(),
        Side::Sell => book.asks(),
    };
    assert_eq!(levels.best_price(), None);
    assert_eq!(levels.total_quantity(), 0);
}

#[test]
fn finished_order_does_not_replace_a_stored_order() {
    within_limit(|| {
        for tif in [TimeInForce::IOC, TimeInForce::FOK] {
            let mut exchange = Exchange::new();
            exchange.book_mut().add_order(stored(1, Side::Sell, 100));

            // This order trades 40 and ends at once.
            let first = exchange.submit_limit(Side::Buy, PRICE, 40, tif);
            assert_eq!(first.order_id, OrderId(2));
            assert_eq!(first.filled_quantity, 40);
            let resting = exchange.get_order(OrderId(1)).unwrap();
            assert_eq!(resting.side, Side::Sell);
            assert_eq!(resting.remaining_quantity, 60);

            let second = exchange.submit_limit(Side::Buy, PRICE, 100, TimeInForce::GTC);
            assert_eq!(second.order_id, OrderId(3));
            assert_eq!(second.filled_quantity, 60);
            assert_eq!(second.resting_quantity, 40);
            assert_eq!(second.trades[0].passive_order_id, OrderId(1));
            assert_no_level(exchange.book(), Side::Sell);
        }
    });
}

#[test]
fn order_without_a_trade_does_not_replace_a_stored_order() {
    within_limit(|| {
        let mut exchange = Exchange::new();
        exchange.book_mut().add_order(stored(1, Side::Sell, 100));

        let missed = exchange.submit_limit(Side::Buy, Price(99_00), 10, TimeInForce::IOC);
        assert_eq!(missed.order_id, OrderId(2));
        assert_eq!(missed.status, OrderStatus::Cancelled);

        let crossing = exchange.submit_limit(Side::Buy, PRICE, 100, TimeInForce::GTC);
        assert_eq!(crossing.filled_quantity, 100);
        assert_no_level(exchange.book(), Side::Sell);
    });
}

#[test]
fn resting_order_gets_an_id_after_the_stored_ids() {
    let mut exchange = Exchange::new();
    exchange.book_mut().add_order(stored(7, Side::Sell, 100));
    exchange.book_mut().add_order(stored(3, Side::Sell, 100));

    let resting = exchange.submit_limit(Side::Buy, Price(99_00), 10, TimeInForce::GTC);
    assert_eq!(resting.order_id, OrderId(8));
    assert_eq!(resting.resting_quantity, 10);
    assert_eq!(exchange.book().active_order_count(), 3);
}

#[test]
fn stop_order_gets_an_id_after_the_stored_ids() {
    let mut exchange = Exchange::new();
    exchange.book_mut().add_order(stored(1, Side::Sell, 100));

    let stop = exchange.submit_stop_market(Side::Buy, Price(101_00), 10);
    assert_eq!(stop.order_id, OrderId(2));
}

#[test]
fn self_trade_prevention_keeps_a_stored_order_of_another_owner() {
    within_limit(|| {
        for policy in [
            StpPolicy::CancelNewest,
            StpPolicy::CancelOldest,
            StpPolicy::DecrementAndCancel,
        ] {
            let owner = OrderOwner(1);
            let other = OrderOwner(2);
            let mut exchange = Exchange::new();
            exchange.set_stp_policy(policy);
            let own = stored(1, Side::Sell, 10).with_owner(owner);
            let foreign = stored(2, Side::Sell, 100).with_owner(other);
            exchange.book_mut().add_order(own);
            exchange.book_mut().add_order(foreign);

            exchange.submit_limit_with_owner(Side::Buy, PRICE, 50, TimeInForce::IOC, owner);
            exchange.submit_limit(Side::Buy, PRICE, 200, TimeInForce::IOC);
            assert_no_level(exchange.book(), Side::Sell);
        }
    });
}

#[test]
fn ids_follow_the_largest_stored_id() {
    let mut book = OrderBook::new();
    book.add_order(stored(u64::MAX - 2, Side::Sell, 1));
    assert_eq!(book.next_order_id(), OrderId(u64::MAX - 1));
}

#[test]
#[should_panic(expected = "no order ID is left")]
fn no_id_is_left_after_the_largest_id() {
    let mut book = OrderBook::new();
    book.add_order(stored(u64::MAX, Side::Sell, 1));
    book.next_order_id();
}

/// The counter stops at its end. It never continues with small IDs.
#[test]
fn ids_never_start_again_from_small_values() {
    // The stored ID, and the number of IDs that are left after it.
    for (largest, left) in [(u64::MAX - 2, 1), (u64::MAX - 1, 0), (u64::MAX, 0)] {
        let mut exchange = Exchange::new();
        exchange
            .book_mut()
            .add_order(stored(largest, Side::Sell, 5));

        for _ in 0..left {
            let result = exchange.submit_limit(Side::Buy, Price(99_00), 1, TimeInForce::GTC);
            assert!(result.order_id.0 > largest);
        }
        for _ in 0..3 {
            let refused = catch_unwind(AssertUnwindSafe(|| {
                exchange.submit_limit(Side::Buy, PRICE, 5, TimeInForce::GTC)
            }));
            assert!(refused.is_err(), "an ID was given after {largest}");
        }

        let order = exchange.get_order(OrderId(largest)).unwrap();
        assert_eq!(order.remaining_quantity, 5);
        assert_eq!(order.status, OrderStatus::New);
        assert!(exchange.trades().is_empty());
    }
}

/// Two sells of 100 rest. `edit` changes the first one.
fn edited_book(edit: impl FnOnce(&mut Order)) -> Exchange {
    let mut exchange = Exchange::new();
    let first = exchange.submit_limit(Side::Sell, PRICE, 100, TimeInForce::GTC);
    exchange.submit_limit(Side::Sell, PRICE, 100, TimeInForce::GTC);
    edit(exchange.book_mut().get_order_mut(first.order_id).unwrap());
    exchange
}

#[test]
fn order_with_no_quantity_left_is_skipped() {
    within_limit(|| {
        let mut exchange = edited_book(|order| order.remaining_quantity = 0);
        let buy = exchange.submit_limit(Side::Buy, PRICE, 30, TimeInForce::IOC);
        assert_eq!(buy.trades.len(), 1);
        assert_eq!(buy.trades[0].passive_order_id, OrderId(2));
        assert_eq!(exchange.book().asks().total_quantity(), 70);

        let rest = exchange.submit_limit(Side::Buy, PRICE, 100, TimeInForce::IOC);
        assert_eq!(rest.filled_quantity, 70);
        assert_no_level(exchange.book(), Side::Sell);
    });
}

#[test]
fn order_with_a_finished_status_is_skipped() {
    within_limit(|| {
        for status in [OrderStatus::Filled, OrderStatus::Cancelled] {
            let mut exchange = edited_book(|order| order.status = status);
            let buy = exchange.submit_limit(Side::Buy, PRICE, 200, TimeInForce::IOC);
            assert_eq!(buy.filled_quantity, 100);
            assert_eq!(buy.trades[0].passive_order_id, OrderId(2));
            assert_no_level(exchange.book(), Side::Sell);
        }
    });
}

#[test]
fn level_goes_away_when_its_total_is_too_large() {
    within_limit(|| {
        let mut exchange = edited_book(|order| order.remaining_quantity = 60);
        let buy = exchange.submit_limit(Side::Buy, PRICE, 200, TimeInForce::GTC);
        assert_eq!(buy.filled_quantity, 160);
        assert_eq!(buy.resting_quantity, 40);
        assert_no_level(exchange.book(), Side::Sell);
    });
}

#[test]
fn only_order_with_no_quantity_left_ends_the_level() {
    within_limit(|| {
        let mut book = OrderBook::new();
        book.add_order(stored(1, Side::Buy, 100));
        book.get_order_mut(OrderId(1)).unwrap().remaining_quantity = 0;
        let mut incoming = stored(2, Side::Sell, 10);
        assert!(book.match_order(&mut incoming).trades.is_empty());
        assert_eq!(incoming.remaining_quantity, 10);
        assert_no_level(&book, Side::Buy);
    });
}

/// Store orders without quantity in front of an order for 100 shares.
fn book_with_empty_orders(empty: u64) -> Exchange {
    let mut exchange = Exchange::new();
    for id in 1..=empty {
        exchange.book_mut().add_order(stored(id, Side::Sell, 0));
    }
    exchange
        .book_mut()
        .add_order(stored(empty + 1, Side::Sell, 100));
    exchange
}

#[test]
fn dropped_order_cannot_cancel_a_later_order() {
    within_limit(|| {
        let mut exchange = book_with_empty_orders(3);
        let sweep = exchange.submit_limit(Side::Buy, PRICE, 100, TimeInForce::GTC);
        assert_eq!(sweep.filled_quantity, 100);
        assert_no_level(exchange.book(), Side::Sell);
        assert_eq!(exchange.book().active_order_count(), 0);

        // The new level uses the same queue positions again.
        let later = exchange.submit_limit(Side::Sell, PRICE, 50, TimeInForce::GTC);
        for id in 1..=3 {
            assert_eq!(exchange.book_mut().cancel_order(OrderId(id)), None);
        }
        let buy = exchange.submit_limit(Side::Buy, PRICE, 50, TimeInForce::GTC);
        assert_eq!(buy.filled_quantity, 50);
        assert_eq!(buy.trades[0].passive_order_id, later.order_id);
    });
}

#[test]
fn dropped_order_is_finished_while_its_level_stays() {
    within_limit(|| {
        let mut exchange = book_with_empty_orders(3);
        let buy = exchange.submit_limit(Side::Buy, PRICE, 40, TimeInForce::GTC);
        assert_eq!(buy.filled_quantity, 40);
        assert_eq!(exchange.book().active_order_count(), 1);
        for id in 1..=3 {
            let dropped = exchange.get_order(OrderId(id)).unwrap();
            assert_eq!(dropped.status, OrderStatus::Cancelled);
            assert_eq!(exchange.book_mut().cancel_order(OrderId(id)), None);
        }
        assert_eq!(exchange.book().asks().total_quantity(), 60);
        let rest = exchange.submit_limit(Side::Buy, PRICE, 60, TimeInForce::GTC);
        assert_eq!(rest.filled_quantity, 60);
        assert_no_level(exchange.book(), Side::Sell);
    });
}

#[test]
fn order_that_cannot_trade_does_not_enter_a_level() {
    let mut exchange = book_with_empty_orders(0);
    exchange.book_mut().add_order(stored(2, Side::Sell, 0));
    let mut finished = stored(3, Side::Sell, 70);
    finished.status = OrderStatus::Filled;
    exchange.book_mut().add_order(finished);

    assert_eq!(exchange.book().asks().total_quantity(), 100);
    assert_eq!(exchange.book().active_order_count(), 1);
    let empty = exchange.get_order(OrderId(2)).unwrap();
    assert_eq!(empty.status, OrderStatus::Cancelled);
    let finished = exchange.get_order(OrderId(3)).unwrap();
    assert_eq!(finished.status, OrderStatus::Filled);
}

#[test]
fn empty_order_behind_the_last_order_cannot_cancel_a_later_order() {
    within_limit(|| {
        let mut exchange = book_with_empty_orders(0);
        exchange.book_mut().add_order(stored(2, Side::Sell, 0));
        let sweep = exchange.submit_limit(Side::Buy, PRICE, 100, TimeInForce::GTC);
        assert_eq!(sweep.filled_quantity, 100);
        assert_no_level(exchange.book(), Side::Sell);

        // The second order of the new level has the queue position of the
        // empty order.
        exchange.submit_limit(Side::Sell, PRICE, 50, TimeInForce::GTC);
        exchange.submit_limit(Side::Sell, PRICE, 50, TimeInForce::GTC);
        assert_eq!(exchange.book_mut().cancel_order(OrderId(2)), None);
        let buy = exchange.submit_limit(Side::Buy, PRICE, 100, TimeInForce::GTC);
        assert_eq!(buy.filled_quantity, 100);
    });
}

#[test]
fn many_empty_orders_between_orders_do_not_stop_a_sweep() {
    within_limit(|| {
        let mut exchange = Exchange::new();
        for pair in 0..10_000 {
            let book = exchange.book_mut();
            book.add_order(stored(2 * pair + 1, Side::Sell, 0));
            book.add_order(stored(2 * pair + 2, Side::Sell, 1));
        }
        let buy = exchange.submit_limit(Side::Buy, PRICE, 10_000, TimeInForce::GTC);
        assert_eq!(buy.filled_quantity, 10_000);
        assert_no_level(exchange.book(), Side::Sell);
    });
}

#[test]
fn empty_order_of_the_same_owner_does_not_stop_fill_or_kill() {
    let mut exchange = Exchange::new();
    exchange.set_stp_policy(StpPolicy::CancelNewest);
    let own = stored(1, Side::Sell, 0).with_owner(OrderOwner(7));
    exchange.book_mut().add_order(own);
    exchange.book_mut().add_order(stored(2, Side::Sell, 100));

    let buy =
        exchange.submit_limit_with_owner(Side::Buy, PRICE, 100, TimeInForce::FOK, OrderOwner(7));
    assert_eq!(buy.filled_quantity, 100);
}

#[test]
fn many_orders_emptied_by_an_edit_do_not_stop_a_sweep() {
    const PAIRS: u64 = 50_000;
    within_limit(|| {
        let mut exchange = Exchange::new();
        let book = exchange.book_mut();
        for pair in 0..PAIRS {
            book.add_order(stored(2 * pair + 1, Side::Sell, 3));
            book.add_order(stored(2 * pair + 2, Side::Sell, 1));
        }
        for pair in 0..PAIRS {
            book.get_order_mut(OrderId(2 * pair + 1))
                .unwrap()
                .remaining_quantity = 0;
        }
        // The sweep stops one unit early, so the level total can be read.
        let buy = exchange.submit_limit(Side::Buy, PRICE, PAIRS - 1, TimeInForce::GTC);
        assert_eq!(buy.filled_quantity, PAIRS - 1);
        assert_eq!(exchange.book().best_ask(), Some(PRICE));
        assert_eq!(exchange.book().available_to_fill(Side::Buy, PRICE), 1);
        let last = exchange.submit_limit(Side::Buy, PRICE, 1, TimeInForce::GTC);
        assert_eq!(last.filled_quantity, 1);
        assert_no_level(exchange.book(), Side::Sell);
    });
}

/// Three one-unit sells of owner 7. An edit empties the first and the third.
fn first_and_third_order_emptied(policy: StpPolicy) -> Exchange {
    let mut exchange = Exchange::new();
    exchange.set_stp_policy(policy);
    let book = exchange.book_mut();
    for id in 1..=3 {
        book.add_order(stored(id, Side::Sell, 1).with_owner(OrderOwner(7)));
    }
    for id in [1, 3] {
        book.get_order_mut(OrderId(id)).unwrap().remaining_quantity = 0;
    }
    exchange
}

/// The emptied third order must not cancel an order of a new level.
fn assert_new_level_is_safe(exchange: &mut Exchange) {
    assert_no_level(exchange.book(), Side::Sell);
    assert_eq!(exchange.book().active_order_count(), 0);
    let emptied = exchange.get_order(OrderId(3)).unwrap();
    assert_eq!(emptied.status, OrderStatus::Cancelled);

    for _ in 0..3 {
        exchange.submit_limit(Side::Sell, PRICE, 1, TimeInForce::GTC);
    }
    assert_eq!(exchange.book_mut().cancel_order(OrderId(3)), None);
    let buy = exchange.submit_limit(Side::Buy, PRICE, 3, TimeInForce::GTC);
    assert_eq!(buy.filled_quantity, 3);
    assert_no_level(exchange.book(), Side::Sell);
}

#[test]
fn emptied_order_behind_a_filled_order_cannot_cancel_a_later_order() {
    within_limit(|| {
        let mut exchange = first_and_third_order_emptied(StpPolicy::Off);
        let buy = exchange.submit_limit(Side::Buy, PRICE, 1, TimeInForce::GTC);
        assert_eq!(buy.filled_quantity, 1);
        assert_new_level_is_safe(&mut exchange);
    });
}

#[test]
fn emptied_order_behind_a_self_trade_cancel_cannot_cancel_a_later_order() {
    within_limit(|| {
        for policy in [StpPolicy::CancelOldest, StpPolicy::DecrementAndCancel] {
            let mut exchange = first_and_third_order_emptied(policy);
            let buy = exchange.submit_limit_with_owner(
                Side::Buy,
                PRICE,
                1,
                TimeInForce::IOC,
                OrderOwner(7),
            );
            assert_eq!(buy.filled_quantity, 0);
            assert_eq!(
                exchange.get_order(OrderId(2)).unwrap().status,
                OrderStatus::Cancelled
            );
            assert_new_level_is_safe(&mut exchange);
        }
    });
}

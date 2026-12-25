// Allow our dollar.cents digit grouping convention (e.g., 100_00 = $100.00)
#![allow(clippy::inconsistent_digit_grouping)]

//! Throughput benchmarks for limit order book operations.
//!
//! Measures performance of core operations:
//! - Order submission (with and without matching)
//! - Order cancellation
//! - Market order execution
//! - Book queries (BBO, depth)

use criterion::{BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use nanobook::{Exchange, OrderId, Price, Side, TimeInForce};
use std::hint::black_box;

/// Build an exchange with N price levels on each side.
fn build_book(levels: usize, orders_per_level: usize) -> Exchange {
    let mut exchange = Exchange::new();

    // Add bid levels: 99.00, 98.00, 97.00, ...
    for i in 0..levels {
        let price = Price(99_00 - (i as i64) * 100);
        for _ in 0..orders_per_level {
            exchange.submit_limit(Side::Buy, price, 100, TimeInForce::GTC);
        }
    }

    // Add ask levels: 101.00, 102.00, 103.00, ...
    for i in 0..levels {
        let price = Price(101_00 + (i as i64) * 100);
        for _ in 0..orders_per_level {
            exchange.submit_limit(Side::Sell, price, 100, TimeInForce::GTC);
        }
    }

    exchange
}

/// Benchmark: Submit limit order (no match, rests on book)
fn bench_submit_no_match(c: &mut Criterion) {
    let mut group = c.benchmark_group("submit_no_match");

    for levels in [10, 100, 1000] {
        group.throughput(Throughput::Elements(1));
        group.bench_with_input(
            BenchmarkId::from_parameter(levels),
            &levels,
            |b, &levels| {
                let mut exchange = build_book(levels, 1);
                let mut price_offset = 0i64;

                b.iter(|| {
                    // Submit at a price that won't match (bid below best bid)
                    let price = Price(50_00 - price_offset);
                    price_offset = (price_offset + 1) % 1000;
                    black_box(exchange.submit_limit(Side::Buy, price, 100, TimeInForce::GTC))
                });
            },
        );
    }

    group.finish();
}

/// Benchmark: Submit limit order that fully matches
fn bench_submit_with_match(c: &mut Criterion) {
    let mut group = c.benchmark_group("submit_with_match");
    group.throughput(Throughput::Elements(1));

    group.bench_function("single_fill", |b| {
        b.iter_batched(
            || {
                let mut exchange = Exchange::new();
                exchange.submit_limit(Side::Sell, Price(100_00), 100, TimeInForce::GTC);
                exchange
            },
            |mut exchange| {
                black_box(exchange.submit_limit(Side::Buy, Price(100_00), 100, TimeInForce::GTC))
            },
            criterion::BatchSize::SmallInput,
        );
    });

    group.finish();
}

/// Benchmark: Cancel order
fn bench_cancel(c: &mut Criterion) {
    let mut group = c.benchmark_group("cancel");

    for levels in [10, 100, 1000] {
        group.throughput(Throughput::Elements(1));
        group.bench_with_input(
            BenchmarkId::new("shallow", levels),
            &levels,
            |b, &levels| {
                b.iter_batched(
                    || {
                        let mut exchange = build_book(levels, 10);
                        let order_id = exchange
                            .book_mut()
                            .bids_mut()
                            .best_level_mut()
                            .and_then(|l| l.front())
                            .unwrap();
                        (exchange, order_id)
                    },
                    |(mut exchange, order_id): (Exchange, OrderId)| {
                        black_box(exchange.cancel(order_id))
                    },
                    criterion::BatchSize::SmallInput,
                );
            },
        );
    }

    // Benchmark deep level cancel (many orders at same price)
    for num_orders in [100, 1000] {
        group.throughput(Throughput::Elements(1));
        group.bench_with_input(
            BenchmarkId::new("deep", num_orders),
            &num_orders,
            |b, &num_orders| {
                b.iter_batched(
                    || {
                        let mut exchange = Exchange::new();
                        let price = Price(100_00);
                        for _ in 0..num_orders {
                            exchange.submit_limit(Side::Buy, price, 100, TimeInForce::GTC);
                        }
                        // Cancel an order from the middle
                        let order_id = OrderId(num_orders as u64 / 2);
                        (exchange, order_id)
                    },
                    |(mut exchange, order_id): (Exchange, OrderId)| {
                        black_box(exchange.cancel(order_id))
                    },
                    criterion::BatchSize::SmallInput,
                );
            },
        );
    }

    group.finish();
}

/// Benchmark: Market order sweeping multiple levels
fn bench_market_sweep(c: &mut Criterion) {
    let mut group = c.benchmark_group("market_sweep");

    for levels_to_sweep in [1, 5, 10] {
        group.throughput(Throughput::Elements(levels_to_sweep as u64));
        group.bench_with_input(
            BenchmarkId::from_parameter(levels_to_sweep),
            &levels_to_sweep,
            |b, &levels| {
                b.iter_batched(
                    || build_book(20, 1),
                    |mut exchange| {
                        // Sweep `levels` price levels (each has 100 qty)
                        let qty = levels as u64 * 100;
                        black_box(exchange.submit_market(Side::Buy, qty))
                    },
                    criterion::BatchSize::SmallInput,
                );
            },
        );
    }

    group.finish();
}

/// Benchmark: Best bid/ask query (O(1) operation)
fn bench_bbo_query(c: &mut Criterion) {
    let mut group = c.benchmark_group("bbo_query");

    for levels in [10, 100, 1000] {
        group.throughput(Throughput::Elements(1));
        group.bench_with_input(
            BenchmarkId::from_parameter(levels),
            &levels,
            |b, &levels| {
                let exchange = build_book(levels, 10);

                b.iter(|| black_box(exchange.best_bid_ask()));
            },
        );
    }

    group.finish();
}

/// Benchmark: Depth snapshot generation
fn bench_depth_snapshot(c: &mut Criterion) {
    let mut group = c.benchmark_group("depth_snapshot");

    let exchange = build_book(100, 10);

    for depth in [5, 10, 20] {
        group.throughput(Throughput::Elements(depth as u64 * 2)); // Both sides
        group.bench_with_input(BenchmarkId::from_parameter(depth), &depth, |b, &depth| {
            b.iter(|| black_box(exchange.depth(depth)));
        });
    }

    group.finish();
}

/// Benchmark: Replay events (only with event-log feature)
#[cfg(feature = "event-log")]
fn bench_replay(c: &mut Criterion) {
    let mut group = c.benchmark_group("replay");

    for num_events in [100, 1000, 10000] {
        group.throughput(Throughput::Elements(num_events as u64));
        group.bench_with_input(
            BenchmarkId::from_parameter(num_events),
            &num_events,
            |b, &num_events| {
                // Build exchange and collect events
                let mut exchange = Exchange::new();
                for i in 0..num_events {
                    let price = Price(100_00 + (i as i64 % 100) * 10);
                    let side = if i % 2 == 0 { Side::Buy } else { Side::Sell };
                    exchange.submit_limit(side, price, 100, TimeInForce::GTC);
                }
                let events = exchange.events().to_vec();

                b.iter(|| black_box(Exchange::replay(&events)));
            },
        );
    }

    group.finish();
}

/// Benchmark: Modify order (cancel-replace)
fn bench_modify(c: &mut Criterion) {
    let mut group = c.benchmark_group("modify");
    group.throughput(Throughput::Elements(1));

    for levels in [10, 100] {
        group.bench_with_input(
            BenchmarkId::from_parameter(levels),
            &levels,
            |b, &levels| {
                b.iter_batched(
                    || {
                        let mut exchange = build_book(levels, 1);
                        let order_id = exchange
                            .submit_limit(Side::Buy, Price(99_00), 100, TimeInForce::GTC)
                            .order_id;
                        (exchange, order_id)
                    },
                    |(mut exchange, order_id)| {
                        black_box(exchange.modify(order_id, Price(98_50), 150))
                    },
                    criterion::BatchSize::SmallInput,
                );
            },
        );
    }
    group.finish();
}

/// Benchmark: Single event apply
#[cfg(feature = "event-log")]
fn bench_event_apply(c: &mut Criterion) {
    let mut group = c.benchmark_group("event_apply");
    group.throughput(Throughput::Elements(1));

    let event = nanobook::Event::submit_limit(Side::Buy, Price(100_00), 100, TimeInForce::GTC);

    group.bench_function("apply_limit", |b| {
        b.iter_batched(
            Exchange::new,
            |mut exchange| black_box(exchange.apply(&event)),
            criterion::BatchSize::SmallInput,
        );
    });
    group.finish();
}

/// Benchmark: MultiExchange throughput
fn bench_multi_symbol(c: &mut Criterion) {
    let mut group = c.benchmark_group("multi_symbol");

    for num_symbols in [10, 100, 1000] {
        group.throughput(Throughput::Elements(1));
        group.bench_with_input(
            BenchmarkId::from_parameter(num_symbols),
            &num_symbols,
            |b, &num_symbols| {
                let mut multi = nanobook::MultiExchange::new();
                let symbols: Vec<nanobook::Symbol> = (0..num_symbols)
                    .map(|i| nanobook::Symbol::try_new(&format!("S{:05}", i)).unwrap())
                    .collect();

                let mut i = 0;
                b.iter(|| {
                    let sym = &symbols[i % num_symbols];
                    i += 1;
                    black_box(multi.get_or_create(sym).submit_limit(
                        Side::Buy,
                        Price(100_00),
                        100,
                        TimeInForce::GTC,
                    ))
                });
            },
        );
    }
    group.finish();
}

/// Benchmark: one long session on a single exchange
///
/// The other benchmarks use a new or an almost empty exchange. This one keeps
/// the order and trade history of a whole session, so it shows costs that grow
/// with history. 45 % of the steps rest an order, 40 % cancel a recent order
/// and 15 % send an IOC order. One IOC order in 50 has its limit inside the
/// spread and does not trade.
fn bench_long_session(c: &mut Criterion) {
    const STEPS: u64 = 200_000;

    let mut group = c.benchmark_group("long_session");
    group.sample_size(10);
    group.throughput(Throughput::Elements(STEPS));

    group.bench_function(BenchmarkId::from_parameter(STEPS), |b| {
        b.iter(|| {
            let mut exchange = Exchange::new();
            let mut rng: u64 = 0x9E37_79B9_7F4A_7C15; // xorshift64
            let mut newest = 0u64;
            for _ in 0..STEPS {
                rng ^= rng << 13;
                rng ^= rng >> 7;
                rng ^= rng << 17;
                let side = if rng & 1 == 0 { Side::Buy } else { Side::Sell };
                let sign = if side == Side::Buy { 1 } else { -1 };
                let distance = ((rng >> 8) % 50) as i64;
                let quantity = 1 + (rng >> 16) % 300;
                match (rng >> 32) % 100 {
                    0..45 => {
                        let price = Price(100_00 - sign * (1 + distance));
                        newest = exchange
                            .submit_limit(side, price, quantity, TimeInForce::GTC)
                            .order_id
                            .0;
                    }
                    45..85 => {
                        let recent = newest.saturating_sub((rng >> 40) % 500);
                        black_box(exchange.cancel(OrderId(recent)));
                    }
                    _ => {
                        let price = Price(100_00 + sign * distance);
                        newest = exchange
                            .submit_limit(side, price, quantity, TimeInForce::IOC)
                            .order_id
                            .0;
                    }
                }
            }
            exchange
        });
    });

    group.finish();
}

#[cfg(feature = "event-log")]
criterion_group!(
    benches,
    bench_submit_no_match,
    bench_submit_with_match,
    bench_cancel,
    bench_modify,
    bench_market_sweep,
    bench_bbo_query,
    bench_depth_snapshot,
    bench_replay,
    bench_event_apply,
    bench_multi_symbol,
    bench_long_session,
);

#[cfg(not(feature = "event-log"))]
criterion_group!(
    benches,
    bench_submit_no_match,
    bench_submit_with_match,
    bench_cancel,
    bench_modify,
    bench_market_sweep,
    bench_bbo_query,
    bench_depth_snapshot,
    bench_multi_symbol,
    bench_long_session,
);

criterion_main!(benches);

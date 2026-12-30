//! Next-bar fills change holdings from the execution bar onward.
#![cfg(feature = "portfolio")]
use nanobook::backtest_bridge::{
    BacktestBridgeOptions, BacktestStopConfig, backtest_weights_with_options,
};
use nanobook::portfolio::CostModel;
use nanobook::{BarPrices, FillPolicy, Symbol};

fn bar(p: i64) -> Vec<(Symbol, BarPrices)> {
    vec![(
        Symbol::new("X"),
        BarPrices {
            open: p,
            high: p,
            low: p,
            close: p,
        },
    )]
}

#[test]
fn future_prices_cannot_revalue_cash_at_the_signal_close() {
    for policy in [FillPolicy::NextBarOpen, FillPolicy::NextBarTypical] {
        for p in [8_000, 10_000, 12_000] {
            let initial = 1_200_000;
            let targets = vec![vec![(Symbol::new("X"), 1.)], vec![]];
            let out = backtest_weights_with_options(
                &targets,
                &[bar(10_000), bar(p)],
                initial,
                CostModel::zero(),
                policy,
                252.,
                0.,
                BacktestBridgeOptions {
                    record_executions: true,
                    stop_cfg: Some(BacktestStopConfig {
                        fixed_stop_pct: Some(0.10),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            );
            assert_eq!(out.equity_curve, [initial, initial, initial]);
            assert_eq!(out.cash_snapshots.unwrap(), [initial, 0]);
            assert_eq!(out.returns.len(), 2);
            assert!(out.returns.iter().all(|r| r.abs() < 1e-12));
            assert!(out.holdings[0].is_empty());
            assert!(out.stop_events.is_empty());
            assert_eq!(out.skipped_rebalances, [1]);
            let fills = out.executions.unwrap();
            assert_eq!(fills.len(), 1);
            assert_eq!(fills[0].period_index, 1);
            assert_eq!(fills[0].price, p);
            assert_eq!(fills[0].quantity.raw(), (initial / p) * 1_000_000);
        }
    }
}

#[test]
fn later_targets_do_not_change_earlier_executions() {
    let x = Symbol::new("X");
    let cash = 10_000;
    let mut bars = vec![bar(100), bar(125), bar(150)];
    bars[1][0].1.close = 130;
    bars[1][0].1.high = 130;
    let out = backtest_weights_with_options(
        &[vec![(x, 1.)], vec![], vec![(x, 1.)]],
        &bars,
        cash,
        CostModel::zero(),
        FillPolicy::NextBarOpen,
        252.,
        0.,
        BacktestBridgeOptions {
            record_executions: true,
            max_trades_per_day: Some(1),
            period_day_ordinal: Some(vec![3, 3, 4]),
            ..Default::default()
        },
    );
    // Buy 80 at 125, mark at 130, sell at 150 on the next day.
    assert_eq!(out.equity_curve, [cash, cash, 10_400, 12_000]);
    assert_eq!(out.cash_snapshots.unwrap(), [cash, 0, 12_000]);
    assert_eq!(out.skipped_rebalances, [2]);
    let fills = out.executions.unwrap();
    assert_eq!(fills.len(), 2);
    assert_eq!((fills[0].period_index, fills[1].period_index), (1, 2));
}

#[test]
fn one_bar_has_no_next_open() {
    let out = backtest_weights_with_options(
        &[vec![(Symbol::new("X"), 1.)]],
        &[bar(10_000)],
        50_000,
        CostModel::zero(),
        FillPolicy::NextBarOpen,
        252.,
        0.,
        BacktestBridgeOptions {
            record_executions: true,
            ..Default::default()
        },
    );
    assert_eq!(out.equity_curve, [50_000, 50_000]);
    assert!(out.executions.unwrap().is_empty());
    assert_eq!(out.skipped_rebalances, [0]);
}

#[test]
fn entry_bar_stops_compare_the_close_with_the_fill() {
    let x = Symbol::new("X");
    for (weight, close, trigger) in [(1.0, 8_000, 9_000), (-1.0, 12_000, 11_000)] {
        let mut bars = [bar(10_000), bar(10_000)];
        let last = &mut bars[1][0].1;
        last.close = close;
        last.low = close.min(last.open);
        last.high = close.max(last.open);
        for explicit in [false, true] {
            for trailing in [false, true] {
                let out = backtest_weights_with_options(
                    &[vec![(x, weight)], vec![(x, weight)]],
                    &bars,
                    100_000,
                    CostModel::zero(),
                    FillPolicy::NextBarOpen,
                    252.,
                    0.,
                    BacktestBridgeOptions {
                        fill_schedule: explicit.then(|| vec![vec![], bar(10_000)]),
                        stop_cfg: Some(BacktestStopConfig {
                            fixed_stop_pct: (!trailing).then_some(0.10),
                            trailing_stop_pct: trailing.then_some(0.10),
                            ..Default::default()
                        }),
                        record_executions: true,
                        ..Default::default()
                    },
                );
                assert!(out.holdings[0].is_empty());
                assert_eq!(out.stop_events.len(), 1);
                let stop = &out.stop_events[0];
                assert_eq!(stop.period_index, 1);
                assert_eq!(stop.trigger_price, trigger);
                assert_eq!(stop.exit_price, close);
                assert!(out.holdings[1].is_empty());
                let records = out.executions.unwrap();
                assert_eq!(records.len(), 2);
                assert_eq!((records[0].price, records[1].price), (10_000, close));
                assert!(records.iter().all(|r| r.period_index == 1));
            }
        }
    }
}

//! CURRENT→TARGET diff engine.
//!
//! Computes the orders needed to move from current positions to target weights.
//! Uses nanobook's Portfolio public API for equity and weight calculations,
//! but computes share diffs directly from prices and weights without mutating
//! a Portfolio instance.

use nanobook::Symbol;
use rustc_hash::FxHashMap;
use serde::{Deserialize, Serialize};

/// A single rebalance order (computed diff).
#[derive(Debug, Clone, Serialize)]
pub struct RebalanceOrder {
    pub symbol: Symbol,
    pub action: Action,
    pub shares: i64,
    pub limit_price_cents: i64,
    pub notional_cents: i64,
    pub description: &'static str,
}

/// Trade direction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum Action {
    Buy,
    Sell,
    SellShort,
    BuyCover,
}

impl std::fmt::Display for Action {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Action::Buy => write!(f, "BUY"),
            Action::Sell => write!(f, "SELL"),
            Action::SellShort => write!(f, "SELL SHORT"),
            Action::BuyCover => write!(f, "BUY COVER"),
        }
    }
}

impl Action {
    /// True for a trade that closes exposure. These trades go first.
    pub fn reduces_exposure(self) -> bool {
        matches!(self, Action::Sell | Action::BuyCover)
    }
}

/// Current position snapshot from IBKR (or test data).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CurrentPosition {
    pub symbol: Symbol,
    pub quantity: i64,
    pub avg_cost_cents: i64,
}

/// Compute rebalance orders from current state to target weights.
///
/// # Arguments
/// - `equity_cents`: Total account equity in cents
/// - `current_positions`: Current positions (symbol, qty, avg cost)
/// - `targets`: Target (symbol, weight) pairs from target.json
/// - `prices`: Current market prices (symbol, price_cents) — bid/ask midpoint
/// - `limit_offset_bps`: Offset from mid for limit price (buy at mid+offset, sell at mid-offset)
/// - `min_trade_cents`: Skip trades smaller than this notional
///
/// Positions in current but NOT in targets get closed.
///
/// A change from long to short, or from short to long, becomes two orders: one
/// closes the position and one opens the new one. The minimum applies to both
/// together.
///
/// Trades that close exposure come first, so that their proceeds and their
/// buying power are there before the trades that open exposure.
pub fn compute_diff(
    equity_cents: i64,
    current_positions: &[CurrentPosition],
    targets: &[(Symbol, f64)],
    prices: &[(Symbol, i64)],
    limit_offset_bps: u32,
    min_trade_cents: i64,
) -> Vec<RebalanceOrder> {
    let price_map: FxHashMap<Symbol, i64> = prices.iter().copied().collect();
    let target_map: FxHashMap<Symbol, f64> = targets.iter().copied().collect();
    let current_map: FxHashMap<Symbol, i64> = current_positions
        .iter()
        .map(|p| (p.symbol, p.quantity))
        .collect();

    let mut orders = Vec::new();

    // 1. Close positions not in targets
    for pos in current_positions {
        if pos.quantity == 0 {
            continue;
        }
        if target_map.contains_key(&pos.symbol) {
            continue;
        }
        if let Some(&price) = price_map.get(&pos.symbol) {
            if price <= 0 {
                tracing::warn!(
                    symbol = %pos.symbol,
                    quantity = pos.quantity,
                    price,
                    "skip close order: quote price is not positive"
                );
                continue;
            }
            let shares = pos.quantity.abs();
            let limit = compute_limit_price(price, pos.quantity > 0, limit_offset_bps);
            let notional = shares * price;

            let (action, desc) = if pos.quantity > 0 {
                (Action::Sell, "close long")
            } else {
                (Action::BuyCover, "close short")
            };

            orders.push(RebalanceOrder {
                symbol: pos.symbol,
                action,
                shares,
                limit_price_cents: limit,
                notional_cents: notional,
                description: desc,
            });
        }
    }

    // 2. Rebalance each target
    for &(sym, target_weight) in targets {
        let price = match price_map.get(&sym) {
            Some(&p) if p > 0 => p,
            _ => continue,
        };

        let current_qty = current_map.get(&sym).copied().unwrap_or(0);
        let current_value = current_qty * price;
        let target_value = (equity_cents as f64 * target_weight) as i64;
        let diff_value = target_value - current_value;
        let diff_qty = diff_value / price;

        if diff_qty == 0 {
            continue;
        }

        let notional = diff_qty.abs() * price;
        if notional < min_trade_cents {
            continue;
        }

        let is_buy = diff_qty > 0;
        let limit = compute_limit_price(price, !is_buy, limit_offset_bps);

        let (action, desc) = classify_trade(current_qty, diff_qty);

        // The part that closes the position does not depend on other trades. The
        // part that opens one must wait until all closing trades are done.
        let closing = if (current_qty > 0) == is_buy {
            0
        } else {
            current_qty.abs().min(diff_qty.abs())
        };
        let opening = diff_qty.abs() - closing;
        let opening_action = if is_buy {
            Action::Buy
        } else {
            Action::SellShort
        };
        for (action, shares) in [(action, closing), (opening_action, opening)] {
            if shares > 0 {
                orders.push(RebalanceOrder {
                    symbol: sym,
                    action,
                    shares,
                    limit_price_cents: limit,
                    notional_cents: shares * price,
                    description: desc,
                });
            }
        }
    }

    // Stable: the order inside each group does not change.
    orders.sort_by_key(|order| !order.action.reduces_exposure());
    orders
}

/// Classify a trade based on current position and desired change.
fn classify_trade(current_qty: i64, diff_qty: i64) -> (Action, &'static str) {
    match (current_qty, diff_qty) {
        // No position → buying long
        (0, d) if d > 0 => (Action::Buy, "open"),
        // No position → selling short
        (0, d) if d < 0 => (Action::SellShort, "open short"),
        // Long position → buying more
        (c, d) if c > 0 && d > 0 => (Action::Buy, "increase"),
        // Long position → selling some
        (c, d) if c > 0 && d < 0 && d.abs() <= c => (Action::Sell, "decrease"),
        // Long position → selling all + going short
        (c, d) if c > 0 && d < 0 && d.abs() > c => (Action::Sell, "flip to short"),
        // Short position → covering some
        (c, d) if c < 0 && d > 0 && d <= c.abs() => (Action::BuyCover, "decrease short"),
        // Short position → covering all + going long
        (c, d) if c < 0 && d > 0 && d > c.abs() => (Action::BuyCover, "flip to long"),
        // Short position → shorting more
        (c, d) if c < 0 && d < 0 => (Action::SellShort, "increase short"),
        _ => (Action::Buy, "rebalance"),
    }
}

/// Compute limit price with offset from mid.
/// Buys get mid + offset, sells get mid - offset.
fn compute_limit_price(mid_cents: i64, is_sell: bool, offset_bps: u32) -> i64 {
    let offset = mid_cents * offset_bps as i64 / 10_000;
    if is_sell {
        mid_cents - offset
    } else {
        mid_cents + offset
    }
}

/// Estimate total execution cost for a set of orders.
pub fn estimate_cost(
    orders: &[RebalanceOrder],
    commission_per_share: f64,
    commission_min: f64,
    slippage_bps: u32,
) -> CostEstimate {
    let mut total_commission = 0.0_f64;
    let mut total_slippage = 0.0_f64;

    for order in orders {
        let commission = (order.shares as f64 * commission_per_share).max(commission_min);
        let slippage = order.notional_cents as f64 * slippage_bps as f64 / 10_000.0;
        total_commission += commission;
        total_slippage += slippage;
    }

    CostEstimate {
        commission_cents: (total_commission * 100.0) as i64,
        slippage_cents: (total_slippage) as i64,
    }
}

/// Estimated execution costs.
#[derive(Debug, Clone, Serialize)]
pub struct CostEstimate {
    pub commission_cents: i64,
    pub slippage_cents: i64,
}

impl CostEstimate {
    pub fn total_cents(&self) -> i64 {
        self.commission_cents + self.slippage_cents
    }
}

impl std::fmt::Display for CostEstimate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "${:.2} commission + ${:.2} slippage = ${:.2}",
            self.commission_cents as f64 / 100.0,
            self.slippage_cents as f64 / 100.0,
            self.total_cents() as f64 / 100.0,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_flip_closes_first_and_opens_after_every_closing_trade() {
        let held = |symbol, quantity| CurrentPosition {
            symbol,
            quantity,
            avg_cost_cents: 10_000,
        };
        let plan = |quantity, weight| {
            compute_diff(
                1_000_000,
                &[held(aapl(), quantity), held(msft(), 10)],
                &[(aapl(), weight)],
                &[(aapl(), 10_000), (msft(), 10_000)],
                0,
                0,
            )
            .into_iter()
            .map(|order| {
                (
                    order.symbol,
                    order.action,
                    order.shares,
                    order.notional_cents,
                )
            })
            .collect::<Vec<_>>()
        };

        assert_eq!(
            plan(30, -0.2),
            [
                (msft(), Action::Sell, 10, 100_000),
                (aapl(), Action::Sell, 30, 300_000),
                (aapl(), Action::SellShort, 20, 200_000),
            ]
        );
        assert_eq!(
            plan(-30, 0.2),
            [
                (msft(), Action::Sell, 10, 100_000),
                (aapl(), Action::BuyCover, 30, 300_000),
                (aapl(), Action::Buy, 20, 200_000),
            ]
        );
    }

    #[test]
    fn the_minimum_counts_both_parts_of_a_flip() {
        let position = CurrentPosition {
            symbol: aapl(),
            quantity: 3,
            avg_cost_cents: 10_000,
        };
        let plan = |min_trade_cents| {
            compute_diff(
                1_000_000,
                std::slice::from_ref(&position),
                &[(aapl(), -0.03)],
                &[(aapl(), 10_000)],
                0,
                min_trade_cents,
            )
            .len()
        };
        assert_eq!(plan(60_000), 2);
        assert_eq!(plan(60_001), 0);
    }

    fn aapl() -> Symbol {
        Symbol::new("AAPL")
    }
    fn msft() -> Symbol {
        Symbol::new("MSFT")
    }
    fn spy() -> Symbol {
        Symbol::new("SPY")
    }

    #[test]
    fn classify_trade_table() {
        assert_eq!(classify_trade(0, 5), (Action::Buy, "open"));
        assert_eq!(classify_trade(0, -5), (Action::SellShort, "open short"));
        assert_eq!(classify_trade(4, 5), (Action::Buy, "increase"));
        assert_eq!(classify_trade(4, -3), (Action::Sell, "decrease"));
        assert_eq!(classify_trade(4, -4), (Action::Sell, "decrease"));
        assert_eq!(classify_trade(4, -6), (Action::Sell, "flip to short"));
        assert_eq!(classify_trade(-4, 3), (Action::BuyCover, "decrease short"));
        assert_eq!(classify_trade(-4, 4), (Action::BuyCover, "decrease short"));
        assert_eq!(classify_trade(-4, 6), (Action::BuyCover, "flip to long"));
        assert_eq!(
            classify_trade(-4, -3),
            (Action::SellShort, "increase short")
        );
    }

    #[test]
    fn compute_diff_classify_end_to_end() {
        let decrease = compute_diff(
            100_000_000,
            &[CurrentPosition {
                symbol: aapl(),
                quantity: 4000,
                avg_cost_cents: 10_000,
            }],
            &[(aapl(), 0.25)],
            &[(aapl(), 10_000)],
            0,
            0,
        );
        assert_eq!(decrease.len(), 1);
        assert_eq!(decrease[0].action, Action::Sell);
        assert_eq!(decrease[0].shares, 1500);
        assert_eq!(decrease[0].description, "decrease");

        let flip_short = compute_diff(
            100_000_000,
            &[CurrentPosition {
                symbol: aapl(),
                quantity: 1000,
                avg_cost_cents: 10_000,
            }],
            &[(aapl(), -0.25)],
            &[(aapl(), 10_000)],
            0,
            0,
        );
        assert_eq!(flip_short.len(), 2);
        assert_eq!(flip_short[0].action, Action::Sell);
        assert_eq!(flip_short[0].shares, 1000);
        assert_eq!(flip_short[0].description, "flip to short");
        assert_eq!(flip_short[1].action, Action::SellShort);
        assert_eq!(flip_short[1].shares, 2500);
        assert_eq!(flip_short[1].description, "flip to short");

        let flip_long = compute_diff(
            100_000_000,
            &[CurrentPosition {
                symbol: aapl(),
                quantity: -1000,
                avg_cost_cents: 10_000,
            }],
            &[(aapl(), 0.25)],
            &[(aapl(), 10_000)],
            0,
            0,
        );
        assert_eq!(flip_long.len(), 2);
        assert_eq!(flip_long[0].action, Action::BuyCover);
        assert_eq!(flip_long[0].shares, 1000);
        assert_eq!(flip_long[0].description, "flip to long");
        assert_eq!(flip_long[1].action, Action::Buy);
        assert_eq!(flip_long[1].shares, 2500);
        assert_eq!(flip_long[1].description, "flip to long");
    }

    #[test]
    fn basic_buy() {
        let orders = compute_diff(
            100_000_000, // $1M
            &[],         // no current positions
            &[(aapl(), 0.5)],
            &[(aapl(), 18_500)],
            5,      // 5 bps offset
            10_000, // $100 min trade
        );

        assert_eq!(orders.len(), 1);
        assert_eq!(orders[0].symbol, aapl());
        assert_eq!(orders[0].action, Action::Buy);
        assert_eq!(orders[0].description, "open");
        // $500,000 / $185 = 2702 shares
        assert_eq!(orders[0].shares, 2702);
    }

    #[test]
    fn rebalance_increase() {
        let current = vec![CurrentPosition {
            symbol: aapl(),
            quantity: 100,
            avg_cost_cents: 18_000,
        }];

        let orders = compute_diff(
            100_000_000,
            &current,
            &[(aapl(), 0.5)],
            &[(aapl(), 18_500)],
            0,
            0,
        );

        assert_eq!(orders.len(), 1);
        assert_eq!(orders[0].action, Action::Buy);
        assert_eq!(orders[0].description, "increase");
        // Target: 2702 shares. Current: 100. Diff: 2602
        assert_eq!(orders[0].shares, 2602);
    }

    #[test]
    fn close_unwanted_position() {
        let current = vec![CurrentPosition {
            symbol: msft(),
            quantity: 200,
            avg_cost_cents: 40_000,
        }];

        let orders = compute_diff(
            100_000_000,
            &current,
            &[(aapl(), 0.5)], // MSFT not in targets → close
            &[(aapl(), 18_500), (msft(), 41_000)],
            0,
            0,
        );

        // Should have 2 orders: close MSFT + open AAPL
        assert_eq!(orders.len(), 2);
        let close = orders.iter().find(|o| o.symbol == msft()).unwrap();
        assert_eq!(close.action, Action::Sell);
        assert_eq!(close.shares, 200);
        assert_eq!(close.description, "close long");
    }

    #[test]
    fn short_position() {
        let orders = compute_diff(
            100_000_000,
            &[],
            &[(spy(), -0.10)], // 10% short
            &[(spy(), 43_000)],
            0,
            0,
        );

        assert_eq!(orders.len(), 1);
        assert_eq!(orders[0].action, Action::SellShort);
        assert_eq!(orders[0].description, "open short");
        // -$100,000 / $430 = 232 shares
        assert_eq!(orders[0].shares, 232);
    }

    #[test]
    fn skip_tiny_trade() {
        let current = vec![CurrentPosition {
            symbol: aapl(),
            quantity: 2702, // already at target
            avg_cost_cents: 18_500,
        }];

        let orders = compute_diff(
            100_000_000,
            &current,
            &[(aapl(), 0.5)],
            &[(aapl(), 18_500)],
            0,
            10_000, // $100 min trade
        );

        // Diff is 0 shares (or very small) → no orders
        assert!(orders.is_empty());
    }

    #[test]
    fn limit_price_offset() {
        let orders = compute_diff(
            100_000_000,
            &[],
            &[(aapl(), 0.5)],
            &[(aapl(), 20_000)], // $200
            10,                  // 10 bps
            0,
        );

        assert_eq!(orders.len(), 1);
        // Buy: mid + 10bps = $200.00 + $0.20 = $200.20
        assert_eq!(orders[0].limit_price_cents, 20_020);
    }

    #[test]
    fn cost_estimation() {
        let orders = compute_diff(
            100_000_000,
            &[],
            &[(aapl(), 0.5)],
            &[(aapl(), 18_500)],
            0,
            0,
        );

        let cost = estimate_cost(&orders, 0.0035, 0.35, 5);
        assert!(cost.commission_cents > 0);
        assert!(cost.slippage_cents > 0);
        assert!(cost.total_cents() > 0);
    }

    #[test]
    fn close_short_position() {
        let current = vec![CurrentPosition {
            symbol: spy(),
            quantity: -100, // short 100 shares
            avg_cost_cents: 43_000,
        }];

        let orders = compute_diff(
            100_000_000,
            &current,
            &[], // no targets → close everything
            &[(spy(), 43_000)],
            0,
            0,
        );

        assert_eq!(orders.len(), 1);
        assert_eq!(orders[0].action, Action::BuyCover);
        assert_eq!(orders[0].shares, 100);
        assert_eq!(orders[0].description, "close short");
    }

    #[test]
    fn close_long_limit_is_mid_minus_offset() {
        let orders = compute_diff(
            100_000_000,
            &[CurrentPosition {
                symbol: msft(),
                quantity: 200,
                avg_cost_cents: 40_000,
            }],
            &[(aapl(), 0.5)],
            &[(aapl(), 18_500), (msft(), 41_000)],
            10,
            0,
        );
        let close = orders.iter().find(|o| o.symbol == msft()).unwrap();
        assert_eq!(close.action, Action::Sell);
        assert_eq!(close.shares, 200);
        assert_eq!(close.description, "close long");
        assert_eq!(close.limit_price_cents, 40_959);
        assert_eq!(close.notional_cents, 8_200_000);
    }

    #[test]
    fn close_short_limit_is_mid_plus_offset() {
        let orders = compute_diff(
            100_000_000,
            &[CurrentPosition {
                symbol: spy(),
                quantity: -100,
                avg_cost_cents: 43_000,
            }],
            &[],
            &[(spy(), 43_000)],
            10,
            0,
        );
        assert_eq!(orders.len(), 1);
        assert_eq!(orders[0].action, Action::BuyCover);
        assert_eq!(orders[0].shares, 100);
        assert_eq!(orders[0].description, "close short");
        assert_eq!(orders[0].limit_price_cents, 43_043);
        assert_eq!(orders[0].notional_cents, 4_300_000);
    }

    #[test]
    fn close_skips_non_positive_quote() {
        let orders = compute_diff(
            100_000_000,
            &[CurrentPosition {
                symbol: msft(),
                quantity: 200,
                avg_cost_cents: 40_000,
            }],
            &[(aapl(), 0.5)],
            &[(aapl(), 18_500), (msft(), 0)],
            0,
            0,
        );
        assert!(orders.iter().all(|o| o.symbol != msft()));
    }

    #[test]
    fn close_notional_with_zero_offset() {
        let orders = compute_diff(
            100_000_000,
            &[CurrentPosition {
                symbol: msft(),
                quantity: 200,
                avg_cost_cents: 40_000,
            }],
            &[(aapl(), 0.5)],
            &[(aapl(), 18_500), (msft(), 41_000)],
            0,
            0,
        );
        let close = orders.iter().find(|o| o.symbol == msft()).unwrap();
        assert_eq!(close.notional_cents, 8_200_000);
        assert_eq!(close.shares, 200);
    }

    #[test]
    fn compute_diff_skips_non_positive_rebalance_price() {
        let orders = compute_diff(
            100_000_000,
            &[],
            &[(aapl(), 0.5), (msft(), 0.25)],
            &[(aapl(), 0), (msft(), -100)],
            0,
            0,
        );
        assert!(orders.is_empty());
    }

    #[test]
    fn min_trade_filter_at_exact_notional() {
        let at_min = compute_diff(
            1_048_576,
            &[],
            &[(aapl(), 0.015625)],
            &[(aapl(), 8192)],
            0,
            16_384,
        );
        assert_eq!(at_min.len(), 1);
        assert_eq!(at_min[0].action, Action::Buy);
        assert_eq!(at_min[0].shares, 2);
        assert_eq!(at_min[0].description, "open");
        assert_eq!(at_min[0].notional_cents, 16_384);

        let below = compute_diff(
            1_048_576,
            &[],
            &[(aapl(), 0.015625)],
            &[(aapl(), 8192)],
            0,
            16_385,
        );
        assert!(below.is_empty());
    }

    #[test]
    fn sell_limit_is_mid_minus_offset() {
        let orders = compute_diff(
            100_000_000,
            &[CurrentPosition {
                symbol: aapl(),
                quantity: 4000,
                avg_cost_cents: 10_000,
            }],
            &[(aapl(), 0.25), (msft(), 0.25)],
            &[(aapl(), 10_000), (msft(), 20_000)],
            10,
            0,
        );
        let aapl_order = orders.iter().find(|o| o.symbol == aapl()).unwrap();
        assert_eq!(aapl_order.action, Action::Sell);
        assert_eq!(aapl_order.shares, 1500);
        assert_eq!(aapl_order.description, "decrease");
        assert_eq!(aapl_order.limit_price_cents, 9_990);
        assert_eq!(aapl_order.notional_cents, 15_000_000);
        let msft_order = orders.iter().find(|o| o.symbol == msft()).unwrap();
        assert_eq!(msft_order.action, Action::Buy);
        assert_eq!(msft_order.shares, 1250);
        assert_eq!(msft_order.description, "open");
        assert_eq!(msft_order.limit_price_cents, 20_020);
    }

    #[test]
    fn estimate_cost_commission_and_slippage() {
        let orders = [
            RebalanceOrder {
                symbol: aapl(),
                action: Action::Buy,
                shares: 1000,
                limit_price_cents: 20_000,
                notional_cents: 20_000_000,
                description: "open",
            },
            RebalanceOrder {
                symbol: msft(),
                action: Action::Buy,
                shares: 2,
                limit_price_cents: 20_000,
                notional_cents: 40_000,
                description: "open",
            },
        ];
        let cost = estimate_cost(&orders, 0.5, 2.0, 10);
        assert_eq!(cost.commission_cents, 50_200);
        assert_eq!(cost.slippage_cents, 20_040);
        assert_eq!(cost.total_cents(), 70_240);
        assert_eq!(
            format!("{cost}"),
            "$502.00 commission + $200.40 slippage = $702.40"
        );
    }

    #[test]
    fn classify_trade_zero_change_falls_through_to_rebalance() {
        // No arm matches a zero change, whatever the current position is.
        for current in [0, 4, -4, i64::MIN] {
            assert_eq!(
                classify_trade(current, 0),
                (Action::Buy, "rebalance"),
                "classify_trade({current}, 0)"
            );
        }
    }

    #[test]
    fn classify_trade_short_arms_do_not_take_abs_of_min() {
        // The "flip to long" arm must stop at its sign tests before calling
        // `c.abs()`, which overflows for i64::MIN.
        assert_eq!(
            classify_trade(i64::MIN, -1),
            (Action::SellShort, "increase short")
        );
    }
}

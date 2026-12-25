//! Matching engine: the core algorithm for executing trades.
//!
//! The matching engine implements price-time priority:
//! 1. Better prices match first (higher bids, lower asks)
//! 2. At the same price, earlier orders match first (FIFO)
//! 3. Trades execute at the resting order's price (price improvement for aggressor)

use crate::{Order, OrderBook, OrderOwner, Price, Quantity, Side, Trade};

/// Self-trade prevention (STP) policy applied when the incoming and
/// resting orders share the same [`OrderOwner`](crate::order::OrderOwner).
///
/// STP is only consulted when BOTH sides set a non-`None` owner AND the
/// owners compare equal. If either side is `None`, matching proceeds
/// normally regardless of policy.
///
/// References: CME Rule 536 (self-match prevention); NASDAQ OUCH 4.x STP spec.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum StpPolicy {
    /// No self-trade prevention: same-owner orders cross like any other.
    /// This is the default to preserve pre-STP behaviour.
    #[default]
    Off,
    /// Cancel the incoming order's remainder; leave resting intact.
    CancelNewest,
    /// Cancel the resting order; incoming order re-attempts the match
    /// against the next available counter-order.
    CancelOldest,
    /// Cancel whichever order has the smaller remaining quantity and
    /// leave the larger order untouched. No trade is generated. If both
    /// have equal remaining, the resting order is cancelled and the
    /// incoming order continues matching against the next resting order.
    DecrementAndCancel,
}

/// Result of matching an incoming order against the book.
#[derive(Clone, Debug, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct MatchResult {
    /// Trades that occurred during matching
    pub trades: Vec<Trade>,
    /// Quantity that could not be filled
    pub remaining_quantity: Quantity,
    /// True if self-trade prevention cancelled (part of) the incoming
    /// order. When true, callers must treat any remainder as cancelled
    /// regardless of TIF: a GTC remainder must NOT rest on the book.
    pub stp_cancelled: bool,
}

impl MatchResult {
    /// Returns the total quantity filled.
    pub fn filled_quantity(&self) -> Quantity {
        self.trades.iter().map(|t| t.quantity).sum()
    }

    /// Returns true if the order was fully filled.
    pub fn is_fully_filled(&self) -> bool {
        self.remaining_quantity == 0
    }

    /// Returns true if no trades occurred.
    pub fn is_empty(&self) -> bool {
        self.trades.is_empty()
    }
}

impl OrderBook {
    /// Check if an incoming order's price crosses with a resting price.
    ///
    /// - Buy crosses if buy_price >= ask_price
    /// - Sell crosses if sell_price <= bid_price
    #[inline]
    fn prices_cross(incoming_side: Side, incoming_price: Price, resting_price: Price) -> bool {
        match incoming_side {
            Side::Buy => incoming_price >= resting_price,
            Side::Sell => incoming_price <= resting_price,
        }
    }

    /// Match an incoming order against the book.
    ///
    /// Equivalent to [`Self::match_order_with_policy`] with
    /// [`StpPolicy::Off`]; same-owner orders will cross.
    ///
    /// This is the core matching algorithm:
    /// 1. Find the best price on the opposite side
    /// 2. If prices cross, fill against resting orders (FIFO)
    /// 3. Continue until no more crosses or order is filled
    /// 4. Return trades and remaining quantity
    ///
    /// **Important**: This method modifies both the incoming order and
    /// resting orders in the book. The incoming order is NOT added to
    /// the book — the caller decides whether to add it based on TIF.
    pub fn match_order(&mut self, incoming: &mut Order) -> MatchResult {
        self.match_order_with_policy(incoming, StpPolicy::Off)
    }

    /// Match an incoming order against the book under a self-trade
    /// prevention policy. See [`StpPolicy`] for the per-policy semantics
    /// and [`Self::match_order`] for the core algorithm.
    pub fn match_order_with_policy(
        &mut self,
        incoming: &mut Order,
        policy: StpPolicy,
    ) -> MatchResult {
        let mut result = MatchResult {
            trades: Vec::new(),
            remaining_quantity: incoming.remaining_quantity,
            stp_cancelled: false,
        };

        // Match until no more crosses or order is filled
        while incoming.remaining_quantity > 0 {
            // Get the best price on the opposite side
            let opposite = self.opposite_side(incoming.side);
            let best_price = match opposite.best_price() {
                Some(p) => p,
                None => break, // No liquidity
            };

            // Check if prices cross
            if !Self::prices_cross(incoming.side, incoming.price, best_price) {
                break; // No match at this price
            }

            // Match against orders at the best price level
            self.match_at_price(incoming, best_price, policy, &mut result);

            // If STP cancelled the incoming order, stop matching entirely.
            if result.stp_cancelled {
                break;
            }
        }

        result.remaining_quantity = incoming.remaining_quantity;
        result
    }

    /// Match an incoming order against all orders at a specific price level.
    fn match_at_price(
        &mut self,
        incoming: &mut Order,
        price: Price,
        policy: StpPolicy,
        result: &mut MatchResult,
    ) {
        // True after the level total was computed again from its orders.
        let mut total_is_exact = false;

        // Process orders at this price level until exhausted or incoming filled
        while incoming.remaining_quantity > 0 {
            // Get the front order at this price (skips tombstones)
            let opposite = self.opposite_side_mut(incoming.side);
            let Some(level) = opposite.get_level_mut(price) else {
                break; // Level exhausted
            };
            let Some(resting_id) = level.front() else {
                // No order is left, but the cached total is not zero. Remove
                // the level, or the caller finds the same best price for ever.
                opposite.remove_level(price);
                break;
            };

            // Get the resting order's remaining quantity and owner
            let (resting_remaining, resting_owner) = match self.get_order(resting_id) {
                Some(o) if o.is_active() && o.remaining_quantity > 0 => {
                    (o.remaining_quantity, o.owner)
                }
                _ => {
                    // The entry has no order that can trade. This happens only
                    // when a caller edits a resting order.
                    self.drop_stale_front(incoming.side.opposite(), price, total_is_exact);
                    total_is_exact = true;
                    continue;
                }
            };

            // Self-trade prevention: only kicks in when both sides set a
            // non-None owner AND they compare equal AND policy != Off.
            let stp_conflict = matches!(
                (incoming.owner, resting_owner),
                (Some(i), Some(r)) if i == r && policy != StpPolicy::Off
            );

            if stp_conflict {
                match policy {
                    StpPolicy::Off => unreachable!(),
                    StpPolicy::CancelNewest => {
                        // Cancel incoming remainder; leave resting intact.
                        incoming.stp_decrement(incoming.remaining_quantity);
                        result.stp_cancelled = true;
                        return;
                    }
                    StpPolicy::CancelOldest => {
                        // Cancel resting; incoming continues matching.
                        self.cancel_order(resting_id);
                        continue;
                    }
                    StpPolicy::DecrementAndCancel => {
                        if incoming.remaining_quantity < resting_remaining {
                            // Smaller = incoming: cancel incoming, leave resting.
                            incoming.stp_decrement(incoming.remaining_quantity);
                            result.stp_cancelled = true;
                            return;
                        } else {
                            // Smaller (or equal) = resting: cancel resting, continue.
                            self.cancel_order(resting_id);
                            continue;
                        }
                    }
                }
            }

            // Calculate fill quantity
            let fill_qty = incoming.remaining_quantity.min(resting_remaining);

            // Create the trade
            let trade = Trade::new(
                self.next_trade_id(),
                price, // Trade at resting order's price
                fill_qty,
                incoming.id,
                resting_id,
                incoming.side,
                self.next_timestamp(),
            );
            result.trades.push(trade);

            // Update the incoming order
            incoming.fill(fill_qty);

            // Update the resting order
            let resting_fully_filled = {
                let resting = self
                    .get_order_mut(resting_id)
                    .expect("invariant: resting order exists in book");
                resting.fill(fill_qty);
                resting.remaining_quantity == 0
            };

            // Update the price level
            let opposite = self.opposite_side_mut(incoming.side);
            if resting_fully_filled {
                // Remove the fully filled order from the level
                if let Some(level) = opposite.get_level_mut(price) {
                    level.pop_front(fill_qty);
                    if level.is_empty() {
                        opposite.remove_level(price);
                    }
                }
            } else {
                // Just decrease the level's quantity
                if let Some(level) = opposite.get_level_mut(price) {
                    level.decrease_quantity(fill_qty);
                }
            }
        }
    }

    /// Remove the entries at the front of a level that cannot trade.
    ///
    /// An order that is still active there has no quantity left. It ends as
    /// cancelled, so that its ID cannot cancel a later order at the same place
    /// in the queue. The level total is then computed again from the orders
    /// that remain, because the quantity that the entries added is not known.
    /// That total counts no entry that cannot trade, so one count is enough for
    /// one sweep of the level: pass `total_is_exact` after the first call.
    #[cold]
    fn drop_stale_front(&mut self, side: Side, price: Price, total_is_exact: bool) {
        let levels = match side {
            Side::Buy => &mut self.bids,
            Side::Sell => &mut self.asks,
        };
        let Some(level) = levels.get_level_mut(price) else {
            return;
        };
        while let Some(id) = level.front() {
            if let Some(order) = self.orders.get_mut(&id)
                && order.is_active()
            {
                if order.remaining_quantity > 0 {
                    break;
                }
                order.cancel();
            }
            level.pop_front(0);
        }
        if !total_is_exact {
            let total = level
                .iter()
                .filter_map(|id| self.orders.get(&id))
                .filter(|order| order.is_active())
                .map(|order| u128::from(order.remaining_quantity))
                .sum();
            level.set_total_quantity(total);
        }
        if level.is_empty() {
            levels.remove_level(price);
        }
    }

    /// Return the crossing size at `price` on the opposite side.
    /// The count ignores owner and self-trade policy.
    pub fn available_to_fill(&self, side: Side, price: Price) -> Quantity {
        self.opposite_side(side).quantity_at_or_better(price)
    }

    /// Return true when crossing size is at least `quantity`.
    /// The check ignores owner and self-trade policy.
    pub fn can_fully_fill(&self, side: Side, price: Price, quantity: Quantity) -> bool {
        self.available_to_fill(side, price) >= quantity
    }

    /// Return true when `quantity` can trade under `policy`.
    /// The walk reads the opposite queue from the best price.
    /// `CancelNewest` stops the walk.
    /// `CancelOldest` skips that resting order.
    /// `DecrementAndCancel` stops when the remainder is smaller than the resting order.
    pub fn can_fully_fill_under(
        &self,
        side: Side,
        price: Price,
        quantity: Quantity,
        owner: Option<OrderOwner>,
        policy: StpPolicy,
    ) -> bool {
        if quantity == 0 {
            return true;
        }
        // Without an owner or a policy, self-trade prevention never acts:
        // the aggregate crossing size decides.
        if owner.is_none() || policy == StpPolicy::Off {
            return self.can_fully_fill(side, price, quantity);
        }
        let mut remaining = quantity;
        for (level_price, level) in self.opposite_side(side).iter_best_to_worst() {
            if !Self::prices_cross(side, price, *level_price) {
                break;
            }
            let mut halted = false;
            for id in level.iter() {
                if remaining == 0 {
                    return true;
                }
                let Some(resting) = self.get_order(id) else {
                    continue;
                };
                let same_owner = matches!(
                    (owner, resting.owner),
                    (Some(incoming), Some(resting_owner)) if incoming == resting_owner
                );
                if !same_owner {
                    let fill_qty = remaining.min(resting.remaining_quantity);
                    remaining -= fill_qty;
                    continue;
                }
                match policy {
                    // Handled by the early return above.
                    StpPolicy::Off => unreachable!("Off returns before the walk"),
                    StpPolicy::CancelNewest => {
                        halted = true;
                        break;
                    }
                    StpPolicy::CancelOldest => {}
                    StpPolicy::DecrementAndCancel => {
                        if remaining < resting.remaining_quantity {
                            halted = true;
                            break;
                        }
                    }
                }
            }
            if halted || remaining == 0 {
                break;
            }
        }
        remaining == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{OrderId, OrderStatus, TimeInForce};

    /// Helper to create a book with some resting orders
    fn book_with_asks(asks: &[(i64, u64)]) -> OrderBook {
        let mut book = OrderBook::new();
        for &(price, qty) in asks {
            let order = book.create_order(Side::Sell, Price(price), qty, TimeInForce::GTC);
            book.add_order(order);
        }
        book
    }

    fn book_with_bids(bids: &[(i64, u64)]) -> OrderBook {
        let mut book = OrderBook::new();
        for &(price, qty) in bids {
            let order = book.create_order(Side::Buy, Price(price), qty, TimeInForce::GTC);
            book.add_order(order);
        }
        book
    }

    // === No match scenarios ===

    #[test]
    fn no_match_empty_book() {
        let mut book = OrderBook::new();
        let mut order = book.create_order(Side::Buy, Price(100_00), 100, TimeInForce::GTC);

        let result = book.match_order(&mut order);

        assert!(result.is_empty());
        assert_eq!(result.remaining_quantity, 100);
        assert!(!result.is_fully_filled());
    }

    #[test]
    fn no_match_prices_dont_cross() {
        let mut book = book_with_asks(&[(101_00, 100)]);
        let mut order = book.create_order(Side::Buy, Price(100_00), 100, TimeInForce::GTC);

        let result = book.match_order(&mut order);

        assert!(result.is_empty());
        assert_eq!(result.remaining_quantity, 100);
        // Ask still on book
        assert_eq!(book.best_ask(), Some(Price(101_00)));
    }

    // === Full fill scenarios ===

    #[test]
    fn full_fill_exact_quantity() {
        let mut book = book_with_asks(&[(100_00, 100)]);
        let mut order = book.create_order(Side::Buy, Price(100_00), 100, TimeInForce::GTC);

        let result = book.match_order(&mut order);

        assert_eq!(result.trades.len(), 1);
        assert_eq!(result.filled_quantity(), 100);
        assert!(result.is_fully_filled());
        // Regression for I3: without this negative assertion, the
        // mutation `MatchResult::is_empty -> true` survived. Every
        // pre-I3 test that inspected `is_empty` only asserted the
        // positive case (empty book → empty result).
        assert!(!result.is_empty());

        // Verify trade details
        let trade = &result.trades[0];
        assert_eq!(trade.price, Price(100_00));
        assert_eq!(trade.quantity, 100);
        assert_eq!(trade.aggressor_side, Side::Buy);

        // Book should be empty on ask side
        assert_eq!(book.best_ask(), None);

        // Resting order should be filled
        let resting = book.get_order(OrderId(1)).unwrap();
        assert_eq!(resting.status, OrderStatus::Filled);
    }

    #[test]
    fn full_fill_incoming_smaller() {
        let mut book = book_with_asks(&[(100_00, 200)]);
        let mut order = book.create_order(Side::Buy, Price(100_00), 100, TimeInForce::GTC);

        let result = book.match_order(&mut order);

        assert_eq!(result.trades.len(), 1);
        assert!(result.is_fully_filled());

        // Resting order partially filled, still on book
        assert_eq!(book.best_ask(), Some(Price(100_00)));
        let resting = book.get_order(OrderId(1)).unwrap();
        assert_eq!(resting.remaining_quantity, 100);
        assert_eq!(resting.status, OrderStatus::PartiallyFilled);
    }

    // === Partial fill scenarios ===

    #[test]
    fn partial_fill_incoming_larger() {
        let mut book = book_with_asks(&[(100_00, 50)]);
        let mut order = book.create_order(Side::Buy, Price(100_00), 100, TimeInForce::GTC);

        let result = book.match_order(&mut order);

        assert_eq!(result.trades.len(), 1);
        assert_eq!(result.filled_quantity(), 50);
        assert_eq!(result.remaining_quantity, 50);
        assert!(!result.is_fully_filled());

        // Resting order fully consumed
        assert_eq!(book.best_ask(), None);
    }

    // === Multi-order matching (FIFO) ===

    #[test]
    fn fifo_same_price() {
        // Three asks at same price
        let mut book = book_with_asks(&[(100_00, 30), (100_00, 40), (100_00, 50)]);

        let mut order = book.create_order(Side::Buy, Price(100_00), 100, TimeInForce::GTC);
        let result = book.match_order(&mut order);

        // Should fill against first two orders completely, third partially
        assert_eq!(result.trades.len(), 3);
        assert_eq!(result.trades[0].quantity, 30); // First order
        assert_eq!(result.trades[1].quantity, 40); // Second order
        assert_eq!(result.trades[2].quantity, 30); // Third order (partial)
        assert!(result.is_fully_filled());

        // First two orders filled, third partially filled
        assert_eq!(
            book.get_order(OrderId(1)).unwrap().status,
            OrderStatus::Filled
        );
        assert_eq!(
            book.get_order(OrderId(2)).unwrap().status,
            OrderStatus::Filled
        );
        assert_eq!(
            book.get_order(OrderId(3)).unwrap().status,
            OrderStatus::PartiallyFilled
        );
        assert_eq!(book.get_order(OrderId(3)).unwrap().remaining_quantity, 20);
    }

    // === Multi-level matching (price priority) ===

    #[test]
    fn price_priority_buy_sweeps_asks() {
        // Asks at different prices
        let mut book = book_with_asks(&[(100_00, 50), (101_00, 50), (102_00, 50)]);

        // Buy at 102 should sweep through all prices
        let mut order = book.create_order(Side::Buy, Price(102_00), 120, TimeInForce::GTC);
        let result = book.match_order(&mut order);

        assert_eq!(result.trades.len(), 3);
        // Fills at best prices first (lowest asks)
        assert_eq!(result.trades[0].price, Price(100_00));
        assert_eq!(result.trades[0].quantity, 50);
        assert_eq!(result.trades[1].price, Price(101_00));
        assert_eq!(result.trades[1].quantity, 50);
        assert_eq!(result.trades[2].price, Price(102_00));
        assert_eq!(result.trades[2].quantity, 20);

        assert!(result.is_fully_filled());

        // Only 30 left at 102
        assert_eq!(book.best_ask(), Some(Price(102_00)));
        assert_eq!(book.asks().total_quantity(), 30);
    }

    #[test]
    fn price_priority_sell_sweeps_bids() {
        // Bids at different prices
        let mut book = book_with_bids(&[(100_00, 50), (99_00, 50), (98_00, 50)]);

        // Sell at 98 should sweep through all prices
        let mut order = book.create_order(Side::Sell, Price(98_00), 120, TimeInForce::GTC);
        let result = book.match_order(&mut order);

        assert_eq!(result.trades.len(), 3);
        // Fills at best prices first (highest bids)
        assert_eq!(result.trades[0].price, Price(100_00));
        assert_eq!(result.trades[1].price, Price(99_00));
        assert_eq!(result.trades[2].price, Price(98_00));

        assert!(result.is_fully_filled());
    }

    // === Price improvement ===

    #[test]
    fn price_improvement_for_buyer() {
        // Ask at 100, buyer willing to pay 105
        let mut book = book_with_asks(&[(100_00, 100)]);
        let mut order = book.create_order(Side::Buy, Price(105_00), 100, TimeInForce::GTC);

        let result = book.match_order(&mut order);

        // Trade executes at 100 (resting price), not 105 (incoming limit)
        assert_eq!(result.trades[0].price, Price(100_00));
    }

    #[test]
    fn price_improvement_for_seller() {
        // Bid at 105, seller willing to accept 100
        let mut book = book_with_bids(&[(105_00, 100)]);
        let mut order = book.create_order(Side::Sell, Price(100_00), 100, TimeInForce::GTC);

        let result = book.match_order(&mut order);

        // Trade executes at 105 (resting price), not 100 (incoming limit)
        assert_eq!(result.trades[0].price, Price(105_00));
    }

    // === Order state after matching ===

    #[test]
    fn incoming_order_state_after_full_fill() {
        let mut book = book_with_asks(&[(100_00, 100)]);
        let mut order = book.create_order(Side::Buy, Price(100_00), 100, TimeInForce::GTC);

        book.match_order(&mut order);

        assert_eq!(order.remaining_quantity, 0);
        assert_eq!(order.filled_quantity, 100);
        assert_eq!(order.status, OrderStatus::Filled);
    }

    #[test]
    fn incoming_order_state_after_partial_fill() {
        let mut book = book_with_asks(&[(100_00, 30)]);
        let mut order = book.create_order(Side::Buy, Price(100_00), 100, TimeInForce::GTC);

        book.match_order(&mut order);

        assert_eq!(order.remaining_quantity, 70);
        assert_eq!(order.filled_quantity, 30);
        assert_eq!(order.status, OrderStatus::PartiallyFilled);
    }

    // === FOK feasibility checks ===

    #[test]
    fn available_to_fill() {
        let book = book_with_asks(&[(100_00, 50), (101_00, 75), (102_00, 100)]);

        // Buy at 100: only 50 available
        assert_eq!(book.available_to_fill(Side::Buy, Price(100_00)), 50);

        // Buy at 101: 50 + 75 = 125 available
        assert_eq!(book.available_to_fill(Side::Buy, Price(101_00)), 125);

        // Buy at 102: all 225 available
        assert_eq!(book.available_to_fill(Side::Buy, Price(102_00)), 225);
    }

    #[test]
    fn can_fully_fill() {
        let book = book_with_asks(&[(100_00, 100)]);

        assert!(book.can_fully_fill(Side::Buy, Price(100_00), 50));
        assert!(book.can_fully_fill(Side::Buy, Price(100_00), 100));
        assert!(!book.can_fully_fill(Side::Buy, Price(100_00), 101));
        assert!(!book.can_fully_fill(Side::Buy, Price(99_00), 50)); // Price doesn't cross
    }

    // === Edge cases ===

    #[test]
    fn match_clears_multiple_levels() {
        let mut book = book_with_asks(&[(100_00, 10), (101_00, 10)]);

        let mut order = book.create_order(Side::Buy, Price(101_00), 20, TimeInForce::GTC);
        book.match_order(&mut order);

        // Both levels should be cleared
        assert_eq!(book.asks().level_count(), 0);
        assert_eq!(book.best_ask(), None);
    }

    #[test]
    fn trade_ids_are_sequential() {
        let mut book = book_with_asks(&[(100_00, 30), (100_00, 30), (100_00, 30)]);

        let mut order = book.create_order(Side::Buy, Price(100_00), 90, TimeInForce::GTC);
        let result = book.match_order(&mut order);

        // Trade IDs should be sequential
        assert_eq!(result.trades[0].id.0, 1);
        assert_eq!(result.trades[1].id.0, 2);
        assert_eq!(result.trades[2].id.0, 3);
    }

    #[test]
    fn timestamps_are_sequential() {
        let mut book = book_with_asks(&[(100_00, 30), (100_00, 30)]);

        let mut order = book.create_order(Side::Buy, Price(100_00), 60, TimeInForce::GTC);
        let result = book.match_order(&mut order);

        // Timestamps should be sequential (after order creation timestamps)
        assert!(result.trades[0].timestamp < result.trades[1].timestamp);
    }
}

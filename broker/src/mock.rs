//! Mock broker for testing — implements the `Broker` trait with configurable behavior.
//!
//! Use this in integration tests to simulate broker responses without network calls.
//!
//! ```
//! use nanobook_broker::mock::{MockBroker, FillMode};
//! use nanobook::Symbol;
//!
//! let broker = MockBroker::builder()
//!     .fill_mode(FillMode::ImmediateFull)
//!     .with_position(Symbol::new("AAPL"), 100, 150_00)
//!     .with_account(1_000_000_00, 500_000_00)
//!     .build();
//! ```

use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use nanobook::Symbol;

use crate::Broker;
use crate::error::BrokerError;
use crate::sync::locked;
use crate::types::*;

/// How the mock broker handles submitted orders.
#[derive(Clone, Debug)]
pub enum FillMode {
    /// Orders are immediately fully filled at the limit price (or mid for market).
    ImmediateFull,
    /// Orders are partially filled (the given fraction, e.g., 0.5 = 50%).
    ImmediatePartial(f64),
    /// All orders are rejected.
    Reject,
}

/// A recorded order submission for assertion in tests.
#[derive(Clone, Debug)]
pub struct RecordedOrder {
    pub symbol: Symbol,
    pub side: BrokerSide,
    pub quantity: u64,
    pub order_type: String,
    pub client_order_id: Option<ClientOrderId>,
}

/// Builder for `MockBroker`.
pub struct MockBrokerBuilder {
    fill_mode: FillMode,
    positions: Vec<Position>,
    quotes: Vec<(Symbol, Quote)>,
    equity_cents: i64,
    cash_cents: i64,
}

impl MockBrokerBuilder {
    pub fn fill_mode(mut self, mode: FillMode) -> Self {
        self.fill_mode = mode;
        self
    }

    pub fn with_position(mut self, symbol: Symbol, quantity: i64, avg_cost_cents: i64) -> Self {
        let market_value = quantity * avg_cost_cents;
        self.positions.push(Position {
            symbol,
            quantity,
            avg_cost_cents,
            market_value_cents: market_value,
            unrealized_pnl_cents: 0,
        });
        self
    }

    pub fn with_quote(mut self, symbol: Symbol, bid: i64, ask: i64) -> Self {
        self.quotes.push((
            symbol,
            Quote {
                symbol,
                bid_cents: bid,
                ask_cents: ask,
                last_cents: (bid + ask) / 2,
                volume: 0,
                timestamp: std::time::SystemTime::now(),
            },
        ));
        self
    }

    pub fn with_account(mut self, equity_cents: i64, cash_cents: i64) -> Self {
        self.equity_cents = equity_cents;
        self.cash_cents = cash_cents;
        self
    }

    pub fn build(self) -> MockBroker {
        MockBroker {
            connected: false,
            fill_mode: self.fill_mode,
            positions: self.positions,
            quotes: self.quotes,
            equity_cents: self.equity_cents,
            cash_cents: self.cash_cents,
            next_order_id: AtomicU64::new(1),
            submitted_orders: Mutex::new(Vec::new()),
            open_orders: Mutex::new(Vec::new()),
            cancelled_orders: Mutex::new(Vec::new()),
            open_order_statuses: Mutex::new(None),
        }
    }
}

/// A mock broker that records submitted orders and returns configurable responses.
pub struct MockBroker {
    connected: bool,
    fill_mode: FillMode,
    positions: Vec<Position>,
    quotes: Vec<(Symbol, Quote)>,
    equity_cents: i64,
    cash_cents: i64,
    next_order_id: AtomicU64,
    submitted_orders: Mutex<Vec<RecordedOrder>>,
    open_orders: Mutex<Vec<(OrderId, RecordedOrder)>>,
    /// Orders taken off the open rows by `cancel_order`, for `find_order`.
    cancelled_orders: Mutex<Vec<BrokerOrderStatus>>,
    /// When set, `open_orders` returns these rows instead of `fill_mode`.
    open_order_statuses: Mutex<Option<Vec<BrokerOrderStatus>>>,
}

impl MockBroker {
    pub fn builder() -> MockBrokerBuilder {
        MockBrokerBuilder {
            fill_mode: FillMode::ImmediateFull,
            positions: Vec::new(),
            quotes: Vec::new(),
            equity_cents: 100_000_000,
            cash_cents: 100_000_000,
        }
    }

    /// Get all orders that were submitted (for assertion in tests).
    pub fn submitted_orders(&self) -> Vec<RecordedOrder> {
        locked(&self.submitted_orders).clone()
    }

    /// Make `open_orders` return `orders`.
    ///
    /// Without this, each row has the quantity of its order and the state of
    /// `FillMode`. Call this for other quantities.
    pub fn set_open_order_statuses(&self, orders: Vec<BrokerOrderStatus>) {
        *locked(&self.open_order_statuses) = Some(orders);
    }

    fn fill_status(&self, quantity: u64) -> (OrderState, u64, u64) {
        match &self.fill_mode {
            FillMode::ImmediateFull => (OrderState::Filled, quantity, 0),
            FillMode::ImmediatePartial(frac) => {
                let filled = part_of(quantity, *frac);
                let state = if filled == quantity {
                    OrderState::Filled
                } else {
                    OrderState::PartiallyFilled
                };
                (state, filled, quantity - filled)
            }
            FillMode::Reject => (OrderState::Rejected, 0, 0),
        }
    }
}

/// The whole units in the part `frac` of `quantity`. 1 or more means all of it.
fn part_of(quantity: u64, frac: f64) -> u64 {
    /// Every whole number up to here has an exact `f64`.
    const EXACT: u64 = 1 << f64::MANTISSA_DIGITS;
    if frac >= 1.0 {
        return quantity;
    }
    if quantity <= EXACT {
        return ((quantity as f64 * frac) as u64).min(quantity);
    }
    if frac <= 0.0 || frac.is_nan() {
        return 0;
    }
    // `f64` would round a larger quantity. The fraction itself is exact as
    // `mantissa / 2^shift`, so multiply and divide with integers.
    const STORED: u32 = f64::MANTISSA_DIGITS - 1;
    let bits = frac.to_bits();
    let exponent = (bits >> STORED) as u32;
    let mantissa = (bits & ((1 << STORED) - 1)) | (u64::from(exponent > 0) << STORED);
    let shift = 1075 - exponent.max(1);
    (u128::from(quantity) * u128::from(mantissa))
        .checked_shr(shift)
        .unwrap_or(0) as u64
}

impl Broker for MockBroker {
    fn connect(&mut self) -> Result<(), BrokerError> {
        self.connected = true;
        Ok(())
    }

    fn disconnect(&mut self) -> Result<(), BrokerError> {
        self.connected = false;
        Ok(())
    }

    fn positions(&self) -> Result<Vec<Position>, BrokerError> {
        if !self.connected {
            return Err(BrokerError::NotConnected);
        }
        Ok(self.positions.clone())
    }

    fn account(&self) -> Result<Account, BrokerError> {
        if !self.connected {
            return Err(BrokerError::NotConnected);
        }
        let gross = self
            .positions
            .iter()
            .map(|p| p.market_value_cents.abs())
            .sum();
        Ok(Account {
            equity_cents: self.equity_cents,
            buying_power_cents: self.cash_cents,
            cash_cents: self.cash_cents,
            gross_position_value_cents: gross,
        })
    }

    fn submit_order(&self, order: &BrokerOrder) -> Result<OrderId, BrokerError> {
        if !self.connected {
            return Err(BrokerError::NotConnected);
        }

        // Record the order
        let record = RecordedOrder {
            symbol: order.symbol,
            side: order.side,
            quantity: order.quantity,
            order_type: format!("{:?}", order.order_type),
            client_order_id: order.client_order_id.clone(),
        };
        locked(&self.submitted_orders).push(record.clone());

        match &self.fill_mode {
            FillMode::Reject => Err(BrokerError::Order("mock: order rejected".into())),
            _ => {
                let id = OrderId(self.next_order_id.fetch_add(1, Ordering::Relaxed));
                // Add to open orders list
                locked(&self.open_orders).push((id, record));
                Ok(id)
            }
        }
    }

    fn order_status(&self, id: OrderId) -> Result<BrokerOrderStatus, BrokerError> {
        if !self.connected {
            return Err(BrokerError::NotConnected);
        }

        let cancelled = locked(&self.cancelled_orders)
            .iter()
            .find(|row| row.id == id)
            .cloned();
        if let Some(row) = cancelled {
            return Ok(row);
        }

        // An order that this mock never took counts as one of 100 shares.
        let quantity = locked(&self.open_orders)
            .iter()
            .find(|(open, _)| *open == id)
            .map_or(100, |(_, order)| order.quantity);
        let (status, filled, remaining) = self.fill_status(quantity);

        Ok(BrokerOrderStatus {
            id,
            symbol: None,
            status,
            filled_quantity: filled,
            remaining_quantity: remaining,
            avg_fill_price_cents: 0,
            client_order_id: None,
        })
    }

    fn open_orders(&self) -> Result<Vec<BrokerOrderStatus>, BrokerError> {
        if !self.connected {
            return Err(BrokerError::NotConnected);
        }

        if let Some(orders) = locked(&self.open_order_statuses).clone() {
            return Ok(orders);
        }

        let open_ids = locked(&self.open_orders);

        Ok(open_ids
            .iter()
            .map(|(id, order)| {
                let (status, filled, remaining) = self.fill_status(order.quantity);
                BrokerOrderStatus {
                    id: *id,
                    symbol: Some(order.symbol),
                    status,
                    filled_quantity: filled,
                    remaining_quantity: remaining,
                    avg_fill_price_cents: 0,
                    client_order_id: order
                        .client_order_id
                        .as_ref()
                        .map(|id| id.as_str().to_string()),
                }
            })
            .collect())
    }

    fn all_open_orders(&self) -> Result<Vec<BrokerOrderStatus>, BrokerError> {
        self.open_orders()
    }

    /// Always empty: the mock has one user.
    fn open_orders_of_others(&self) -> Result<Vec<BrokerOrderStatus>, BrokerError> {
        Ok(Vec::new())
    }

    fn cancel_order(&self, id: OrderId) -> Result<(), BrokerError> {
        if !self.connected {
            return Err(BrokerError::NotConnected);
        }
        if let Some(mut order) = self.open_orders()?.into_iter().find(|order| order.id == id) {
            // A cancel does not change an order that has ended already.
            if order.is_live() {
                order.status = OrderState::Cancelled;
            }
            locked(&self.cancelled_orders).push(order);
        }
        // Remove from open orders list
        locked(&self.open_orders).retain(|(oid, _)| *oid != id);
        // Rows set by `set_open_order_statuses` are open orders too.
        if let Some(rows) = locked(&self.open_order_statuses).as_mut() {
            rows.retain(|row| row.id != id);
        }
        Ok(())
    }

    /// Finds the order in the open rows and in the cancelled orders.
    fn find_order(
        &self,
        symbol: &Symbol,
        client_order_id: &str,
    ) -> Result<Option<BrokerOrderStatus>, BrokerError> {
        let mut orders = self.open_orders()?;
        orders.extend(locked(&self.cancelled_orders).iter().cloned());
        Ok(orders.into_iter().find(|order| {
            order.symbol == Some(*symbol)
                && order.client_order_id.as_deref() == Some(client_order_id)
        }))
    }

    fn quote(&self, symbol: &Symbol) -> Result<Quote, BrokerError> {
        if !self.connected {
            return Err(BrokerError::NotConnected);
        }
        self.quotes
            .iter()
            .find(|(s, _)| s == symbol)
            .map(|(_, q)| q.clone())
            .ok_or_else(|| BrokerError::InvalidSymbol(symbol.as_str().to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nanobook::Price;

    fn aapl() -> Symbol {
        Symbol::new("AAPL")
    }

    #[test]
    fn a_part_of_a_large_quantity_is_exact() {
        for (quantity, frac, part) in [
            (10, 0.3, 3),
            (11, 0.5, 5),
            (1 << 53, 0.5, 1 << 52),
            ((1 << 54) + 3, 0.5, (1 << 53) + 1),
            (u64::MAX, 0.5, u64::MAX / 2),
            (u64::MAX, 0.25, u64::MAX / 4),
            (u64::MAX, 0.1, 1_844_674_407_370_955_263),
            (u64::MAX, f64::MIN_POSITIVE / 2.0, 0),
            (u64::MAX, 0.0, 0),
            (u64::MAX, f64::NAN, 0),
            (u64::MAX, -1.0, 0),
            (u64::MAX, 1.0, u64::MAX),
            (7, 2.0, 7),
        ] {
            assert_eq!(part_of(quantity, frac), part, "{quantity} * {frac}");
        }
    }

    #[test]
    fn builder_basic() {
        let mut broker = MockBroker::builder()
            .with_position(aapl(), 100, 15_000)
            .with_account(100_000_000, 50_000_000)
            .with_quote(aapl(), 14_950, 15_050)
            .build();

        broker.connect().unwrap();

        let positions = broker.positions().unwrap();
        assert_eq!(positions.len(), 1);
        assert_eq!(positions[0].symbol, aapl());
        assert_eq!(positions[0].quantity, 100);

        let account = broker.account().unwrap();
        assert_eq!(account.equity_cents, 100_000_000);

        let quote = broker.quote(&aapl()).unwrap();
        assert_eq!(quote.bid_cents, 14_950);
        assert_eq!(quote.ask_cents, 15_050);
    }

    #[test]
    fn not_connected_errors() {
        let broker = MockBroker::builder().build();
        assert!(broker.positions().is_err());
        assert!(broker.account().is_err());
    }

    #[test]
    fn submit_records_orders() {
        let mut broker = MockBroker::builder().build();
        broker.connect().unwrap();

        let order = BrokerOrder {
            symbol: aapl(),
            side: BrokerSide::Buy,
            quantity: 50,
            order_type: BrokerOrderType::Limit(Price(15_000)),
            client_order_id: None,
        };

        let id = broker.submit_order(&order).unwrap();
        assert_eq!(id, OrderId(1));

        let recorded = broker.submitted_orders();
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].symbol, aapl());
        assert_eq!(recorded[0].quantity, 50);
    }

    #[test]
    fn a_full_fill_is_exact_for_every_quantity() {
        let broker = MockBroker::builder()
            .fill_mode(FillMode::ImmediatePartial(1.0))
            .build();
        // An `f64` cannot hold this number.
        let quantity = (1 << 53) + 1;
        let filled = (OrderState::Filled, quantity, 0);
        assert_eq!(broker.fill_status(quantity), filled);
    }

    #[test]
    fn reject_mode() {
        let mut broker = MockBroker::builder().fill_mode(FillMode::Reject).build();
        broker.connect().unwrap();

        let order = BrokerOrder {
            symbol: aapl(),
            side: BrokerSide::Buy,
            quantity: 50,
            order_type: BrokerOrderType::Market,
            client_order_id: None,
        };

        assert!(broker.submit_order(&order).is_err());
    }

    #[test]
    fn partial_fill_status() {
        let mut broker = MockBroker::builder()
            .fill_mode(FillMode::ImmediatePartial(0.5))
            .build();
        broker.connect().unwrap();

        let status = broker.order_status(OrderId(1)).unwrap();
        assert_eq!(status.status, OrderState::PartiallyFilled);
        assert_eq!(status.filled_quantity, 50);
    }

    #[test]
    fn order_ids_are_monotonic() {
        let mut broker = MockBroker::builder().build();
        broker.connect().unwrap();

        let order = BrokerOrder {
            symbol: aapl(),
            side: BrokerSide::Buy,
            quantity: 1,
            order_type: BrokerOrderType::Market,
            client_order_id: None,
        };

        let first = broker.submit_order(&order).unwrap();
        let second = broker.submit_order(&order).unwrap();
        let third = broker.submit_order(&order).unwrap();

        assert_eq!(first, OrderId(1));
        assert_eq!(second, OrderId(2));
        assert_eq!(third, OrderId(3));
    }

    /// A 100-share order: the mock builds every fill status from 100 shares.
    fn market_order() -> BrokerOrder {
        BrokerOrder {
            symbol: aapl(),
            side: BrokerSide::Buy,
            quantity: 100,
            order_type: BrokerOrderType::Market,
            client_order_id: None,
        }
    }

    #[test]
    fn with_quote_last_is_the_mid_of_bid_and_ask() {
        let mut broker = MockBroker::builder()
            .with_quote(aapl(), 14_950, 15_050)
            .build();
        broker.connect().unwrap();

        let quote = broker.quote(&aapl()).unwrap();

        assert_eq!(quote.bid_cents, 14_950);
        assert_eq!(quote.ask_cents, 15_050);
        assert_eq!(quote.last_cents, 15_000);
    }

    #[test]
    fn partial_fill_remainder_is_the_unfilled_part_of_100() {
        let mut broker = MockBroker::builder()
            .fill_mode(FillMode::ImmediatePartial(0.5))
            .build();
        broker.connect().unwrap();
        let id = broker.submit_order(&market_order()).unwrap();

        let status = broker.order_status(id).unwrap();
        assert_eq!(status.filled_quantity, 50);
        assert_eq!(status.remaining_quantity, 50);

        let open = broker.open_orders().unwrap();
        assert_eq!(open.len(), 1);
        assert_eq!(open[0].id, id);
        assert_eq!(open[0].status, OrderState::PartiallyFilled);
        assert_eq!(open[0].filled_quantity, 50);
        assert_eq!(open[0].remaining_quantity, 50);
    }

    #[test]
    fn open_orders_lists_every_submitted_order() {
        let mut broker = MockBroker::builder().build();
        assert!(matches!(
            broker.open_orders(),
            Err(BrokerError::NotConnected)
        ));

        broker.connect().unwrap();
        assert!(broker.open_orders().unwrap().is_empty());
        broker.submit_order(&market_order()).unwrap();
        broker.submit_order(&market_order()).unwrap();

        let open = broker.open_orders().unwrap();
        let ids: Vec<OrderId> = open.iter().map(|o| o.id).collect();
        assert_eq!(ids, vec![OrderId(1), OrderId(2)]);
        for order in &open {
            assert_eq!(order.symbol, Some(aapl()));
            assert_eq!(order.status, OrderState::Filled);
            assert_eq!(order.filled_quantity, 100);
            assert_eq!(order.remaining_quantity, 0);
        }
    }

    #[test]
    fn find_order_goes_by_symbol_and_client_order_id() {
        let mut broker = MockBroker::builder()
            .fill_mode(FillMode::ImmediatePartial(0.5))
            .build();
        assert!(matches!(
            broker.find_order(&aapl(), "nb-1"),
            Err(BrokerError::NotConnected)
        ));
        broker.connect().unwrap();
        let mut order = market_order();
        order.client_order_id = Some(ClientOrderId::new("nb-1").unwrap());
        let id = broker.submit_order(&order).unwrap();

        let found = broker.find_order(&aapl(), "nb-1").unwrap().unwrap();
        assert_eq!((found.id, found.is_live()), (id, true));
        assert!(broker.find_order(&aapl(), "nb-2").unwrap().is_none());
        let other = Symbol::new("MSFT");
        assert!(broker.find_order(&other, "nb-1").unwrap().is_none());

        broker.cancel_order(id).unwrap();
        let found = broker.find_order(&aapl(), "nb-1").unwrap().unwrap();
        assert_eq!(found.status, OrderState::Cancelled);
    }

    #[test]
    fn cancel_order_removes_only_that_order() {
        let mut broker = MockBroker::builder().build();
        assert!(matches!(
            broker.cancel_order(OrderId(1)),
            Err(BrokerError::NotConnected)
        ));

        broker.connect().unwrap();
        broker.submit_order(&market_order()).unwrap();
        broker.submit_order(&market_order()).unwrap();

        broker.cancel_order(OrderId(1)).unwrap();

        let ids: Vec<OrderId> = broker.open_orders().unwrap().iter().map(|o| o.id).collect();
        assert_eq!(ids, vec![OrderId(2)]);
    }

    #[test]
    fn order_status_knows_a_cancelled_order() {
        let mut broker = MockBroker::builder()
            .fill_mode(FillMode::ImmediatePartial(0.5))
            .build();
        broker.connect().unwrap();
        let id = broker.submit_order(&market_order()).unwrap();
        broker.cancel_order(id).unwrap();
        assert_eq!(
            broker.order_status(id).unwrap().status,
            OrderState::Cancelled
        );
    }

    #[test]
    fn a_partial_fill_of_everything_is_a_full_fill() {
        let mut broker = MockBroker::builder()
            .fill_mode(FillMode::ImmediatePartial(1.0))
            .build();
        broker.connect().unwrap();
        let id = broker.submit_order(&market_order()).unwrap();
        let status = broker.order_status(id).unwrap();
        assert_eq!(status.status, OrderState::Filled);
        assert_eq!(status.remaining_quantity, 0);
    }

    #[test]
    fn cancel_order_removes_a_configured_row() {
        let mut broker = MockBroker::builder().build();
        broker.connect().unwrap();
        let row = |id: u64| BrokerOrderStatus {
            id: OrderId(id),
            symbol: None,
            status: OrderState::Submitted,
            filled_quantity: 0,
            remaining_quantity: 50,
            avg_fill_price_cents: 0,
            client_order_id: None,
        };
        broker.set_open_order_statuses(vec![row(7), row(8)]);

        broker.cancel_order(OrderId(7)).unwrap();

        let ids: Vec<OrderId> = broker.open_orders().unwrap().iter().map(|o| o.id).collect();
        assert_eq!(ids, vec![OrderId(8)]);
    }

    #[test]
    fn set_open_order_statuses_replaces_the_rows_open_orders_returns() {
        let mut broker = MockBroker::builder().build();
        broker.connect().unwrap();
        broker.submit_order(&market_order()).unwrap();

        // 25 of 80 shares filled; FillMode alone would report 100/0 rows.
        broker.set_open_order_statuses(vec![BrokerOrderStatus {
            id: OrderId(7),
            symbol: None,
            status: OrderState::PartiallyFilled,
            filled_quantity: 25,
            remaining_quantity: 55,
            avg_fill_price_cents: 12_345,
            client_order_id: None,
        }]);

        let open = broker.open_orders().unwrap();
        assert_eq!(open.len(), 1);
        assert_eq!(open[0].id, OrderId(7));
        assert_eq!(open[0].status, OrderState::PartiallyFilled);
        assert_eq!(open[0].filled_quantity, 25);
        assert_eq!(open[0].remaining_quantity, 55);
        assert_eq!(open[0].avg_fill_price_cents, 12_345);
    }

    #[test]
    fn a_lookup_keeps_the_size_and_the_end_of_an_order() {
        for (fill_mode, end, filled) in [
            (FillMode::ImmediateFull, OrderState::Filled, 30),
            (FillMode::ImmediatePartial(0.5), OrderState::Cancelled, 15),
        ] {
            let mut broker = MockBroker::builder().fill_mode(fill_mode).build();
            broker.connect().unwrap();
            let id = ClientOrderId::derive("t", "AAPL", BrokerSide::Buy, 30);
            let order = BrokerOrder {
                quantity: 30,
                client_order_id: Some(id.clone()),
                ..market_order()
            };
            let order_id = broker.submit_order(&order).unwrap();
            let find = || broker.find_order(&aapl(), id.as_str()).unwrap().unwrap();
            assert_eq!(find().filled_quantity, filled);
            // An order that filled already does not become a cancelled one.
            broker.cancel_order(order_id).unwrap();
            assert_eq!((find().status, find().filled_quantity), (end, filled));
        }
    }
}

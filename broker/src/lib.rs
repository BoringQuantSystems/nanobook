//! Broker trait and implementations for nanobook.
//!
//! Provides a generic `Broker` trait that abstracts over different brokerages.
//! Implementations:
//!
//! - **IBKR** (feature `ibkr`): Interactive Brokers via TWS API
//! - **Binance** (feature `binance`): Binance spot REST API

#![forbid(unsafe_code)]

pub mod error;
pub mod mock;
#[cfg(all(test, any(feature = "binance", feature = "ibkr")))]
mod random_tape;
mod sync;
#[cfg(all(test, feature = "binance"))]
mod test_port;
pub mod types;

/// Shared parsing helpers for broker REST responses. Compiled only
/// when at least one HTTP-based adapter is active (IBKR's ibapi is
/// binary, but its account-summary strings share the same concerns).
#[cfg(any(feature = "binance", feature = "ibkr"))]
#[cfg(feature = "binance")]
pub(crate) mod parse;

#[cfg(feature = "ibkr")]
pub mod ibkr;

#[cfg(feature = "binance")]
pub mod binance;

pub use error::BrokerError;
pub use types::*;

use nanobook::Symbol;

/// A broker connection that can fetch positions, submit orders, and get quotes.
///
/// ```
/// use std::time::SystemTime;
///
/// use nanobook::{Price, Symbol};
/// use nanobook_broker::{
///     Account, Broker, BrokerError, BrokerOrder, BrokerOrderStatus, BrokerOrderType,
///     BrokerSide, OrderId, OrderState, Position, Quote,
/// };
///
/// struct PaperBroker;
///
/// impl Broker for PaperBroker {
///     fn connect(&mut self) -> Result<(), BrokerError> { Ok(()) }
///     fn disconnect(&mut self) -> Result<(), BrokerError> { Ok(()) }
///     fn positions(&self) -> Result<Vec<Position>, BrokerError> { Ok(Vec::new()) }
///
///     fn account(&self) -> Result<Account, BrokerError> {
///         Ok(Account {
///             equity_cents: 100_000_00,
///             buying_power_cents: 100_000_00,
///             cash_cents: 100_000_00,
///             gross_position_value_cents: 0,
///         })
///     }
///
///     fn submit_order(&self, order: &BrokerOrder) -> Result<OrderId, BrokerError> {
///         assert_eq!(order.symbol, Symbol::new("AAPL"));
///         Ok(OrderId(1))
///     }
///
///     fn order_status(&self, id: OrderId) -> Result<BrokerOrderStatus, BrokerError> {
///         Ok(BrokerOrderStatus {
///             id,
///             symbol: None,
///             status: OrderState::Submitted,
///             filled_quantity: 0,
///             remaining_quantity: 10,
///             avg_fill_price_cents: 0,
///             client_order_id: None,
///         })
///     }
///
///     fn open_orders(&self) -> Result<Vec<BrokerOrderStatus>, BrokerError> { Ok(Vec::new()) }
///     fn cancel_order(&self, _id: OrderId) -> Result<(), BrokerError> { Ok(()) }
///
///     fn quote(&self, symbol: &Symbol) -> Result<Quote, BrokerError> {
///         Ok(Quote {
///             symbol: *symbol,
///             bid_cents: 150_00,
///             ask_cents: 150_05,
///             last_cents: 150_02,
///             volume: 1_000,
///             timestamp: SystemTime::now(),
///         })
///     }
/// }
///
/// let mut broker = PaperBroker;
/// broker.connect().unwrap();
/// let quote = broker.quote(&Symbol::new("AAPL")).unwrap();
/// let order_id = broker.submit_order(&BrokerOrder {
///     symbol: quote.symbol,
///     side: BrokerSide::Buy,
///     quantity: 10,
///     order_type: BrokerOrderType::Limit(Price(quote.ask_cents)),
///     client_order_id: None,
/// }).unwrap();
///
/// assert_eq!(broker.order_status(order_id).unwrap().status, OrderState::Submitted);
/// ```
pub trait Broker {
    /// Connect to the broker.
    fn connect(&mut self) -> Result<(), BrokerError>;

    /// Disconnect gracefully.
    fn disconnect(&mut self) -> Result<(), BrokerError>;

    /// Get all current positions.
    fn positions(&self) -> Result<Vec<Position>, BrokerError>;

    /// Get account summary (equity, buying power, etc.).
    fn account(&self) -> Result<Account, BrokerError>;

    /// Submit an order. Returns order ID.
    ///
    /// On [`BrokerError::OrderUnconfirmed`] the order may be live. Do not send
    /// it again: look it up with [`find_order`](Self::find_order) first.
    fn submit_order(&self, order: &BrokerOrder) -> Result<OrderId, BrokerError>;

    /// Get status of a submitted order.
    fn order_status(&self, id: OrderId) -> Result<BrokerOrderStatus, BrokerError>;

    /// Get the open orders that [`cancel_order`](Self::cancel_order) can address.
    ///
    /// An error means that the open orders are unknown, never that there are none.
    fn open_orders(&self) -> Result<Vec<BrokerOrderStatus>, BrokerError>;

    /// Get every live order of the account, also those that this connection
    /// cannot cancel: IBKR ties an order to the API client that sent it.
    ///
    /// The list has the orders that the broker keeps without working them too
    /// ([`OrderState::Held`]).
    ///
    /// # Errors
    ///
    /// Returns an error when the list is not complete. The default
    /// implementation always does, because
    /// [`open_orders`](Self::open_orders) can be a part of the list only.
    fn all_open_orders(&self) -> Result<Vec<BrokerOrderStatus>, BrokerError> {
        Err(BrokerError::Other(
            "this broker adapter cannot list the open orders of the whole account".into(),
        ))
    }

    /// Get the live orders of the account that this connection cannot cancel.
    /// Together with [`open_orders`](Self::open_orders) they are
    /// [`all_open_orders`](Self::all_open_orders).
    ///
    /// One answer of the broker tells both that an order is live and whose it
    /// is. Two lists read one after the other cannot: an order can fill between
    /// them.
    ///
    /// # Errors
    ///
    /// Returns an error when the list is not complete. The default
    /// implementation always does.
    fn open_orders_of_others(&self) -> Result<Vec<BrokerOrderStatus>, BrokerError> {
        Err(BrokerError::Other(
            "this broker adapter cannot list the open orders of others".into(),
        ))
    }

    /// Cancel an order. `Ok` means that the broker confirmed that the order is
    /// no longer live: it is cancelled, or it filled before the cancel.
    fn cancel_order(&self, id: OrderId) -> Result<(), BrokerError>;

    /// Look up an order by its client order id, open or finished.
    ///
    /// `Ok(None)` means that the broker answered and has no such order in the
    /// period that it can report (IBKR: the current trading day).
    ///
    /// # Errors
    ///
    /// Returns an error when the broker cannot tell. The default
    /// implementation always does, so a caller must treat the order as unknown.
    fn find_order(
        &self,
        symbol: &Symbol,
        client_order_id: &str,
    ) -> Result<Option<BrokerOrderStatus>, BrokerError> {
        let _ = (symbol, client_order_id);
        Err(BrokerError::Other(
            "this broker adapter cannot look up an order by client order id".into(),
        ))
    }

    /// Get current quote for a symbol.
    fn quote(&self, symbol: &Symbol) -> Result<Quote, BrokerError>;
}

//! Broker abstraction used by rebalancer execution.

use std::time::Duration;

use nanobook::Symbol;
use nanobook_broker::ibkr::client::{IbkrClient, IbkrPositions};
use nanobook_broker::ibkr::orders;
use nanobook_broker::{
    BrokerSide, ClientOrderId,
    error::BrokerError,
    types::{Account, BrokerOrderStatus, OrderState, Position, Quote},
};

use crate::config::Config;
use crate::error::{Error, Result};

pub type BrokerResult<T> = std::result::Result<T, BrokerError>;

pub fn as_connection_error<T>(result: BrokerResult<T>) -> Result<T> {
    result.map_err(|e| Error::Connection(e.to_string()))
}

/// True for an entry of a broker's open-order list that can still fill.
///
/// IBKR reports an order as `Inactive` when it refused the order, but also when
/// it holds an order that can become active again. The adapter maps both to
/// [`OrderState::Rejected`], so in a list of *open* orders that state is not an end.
pub(crate) fn may_still_fill(order: &BrokerOrderStatus) -> bool {
    !matches!(order.status, OrderState::Filled | OrderState::Cancelled)
}

/// Refuse positions that this program would not see. The equity counts them, so
/// a run could exceed its limits.
fn complete_positions(answer: IbkrPositions) -> BrokerResult<Vec<Position>> {
    if answer.left_out.is_empty() {
        Ok(answer.positions)
    } else {
        Err(BrokerError::Other(format!(
            "the account holds positions that the rebalancer cannot handle: {}. \
             It needs an account with US-dollar stocks only",
            answer.left_out.join(", ")
        )))
    }
}

/// Minimal broker API needed by the rebalancer runtime.
pub trait BrokerGateway {
    fn account_summary(&self) -> BrokerResult<Account>;
    /// Every position of the account.
    ///
    /// Return an error when one of them cannot be listed: the equity counts it,
    /// so the limits of a run would not hold.
    fn positions(&self) -> BrokerResult<Vec<Position>>;
    fn prices(&self, symbols: &[Symbol]) -> BrokerResult<Vec<(Symbol, i64)>>;
    fn quotes(&self, symbols: &[Symbol]) -> BrokerResult<Vec<Quote>>;
    /// Live orders of the account in instruments that this gateway trades,
    /// from every source: this program, other API clients and manual entry.
    ///
    /// A row with the state `Rejected` counts as live: IBKR can still hold it.
    /// Return an error when the list cannot be read in full. A run does not
    /// start while one of these orders is in a symbol that it may trade.
    fn open_orders(&self) -> BrokerResult<Vec<BrokerOrderStatus>>;

    /// Send one limit order and wait until it is over.
    ///
    /// After `timeout`, or as soon as `stop` returns true, the implementation
    /// cancels what is left and waits for the confirmation.
    ///
    /// - `Ok`: the broker confirmed the end of the order. Nothing of it is live.
    /// - [`BrokerError::OrderUnconfirmed`], [`BrokerError::ConnectionLost`],
    ///   [`BrokerError::Connection`] and [`BrokerError::DuplicateOrder`] (the
    ///   broker has an order with this id already): the order may be live or
    ///   filled. The rebalancer stops the run and sends nothing more.
    /// - [`BrokerError::RateLimit`] and [`BrokerError::NotConnected`]: the order
    ///   was **not** sent. Only these two are tried again.
    /// - Any other error: the broker refused the order, or it was not sent.
    #[allow(clippy::too_many_arguments)]
    fn execute_limit_order(
        &self,
        symbol: Symbol,
        side: BrokerSide,
        shares: u64,
        limit_price_cents: i64,
        client_order_id: Option<&ClientOrderId>,
        timeout: Duration,
        stop: &dyn Fn() -> bool,
    ) -> BrokerResult<orders::OrderResult>;

    /// Cancel a live broker order.
    ///
    /// A run does not call this: `execute_limit_order` ends every order itself.
    fn cancel_order(&self, order_id: u64) -> BrokerResult<()> {
        let _ = order_id;
        Err(BrokerError::Other(
            "cancel_order is not supported by this broker gateway".into(),
        ))
    }
}

impl BrokerGateway for IbkrClient {
    fn account_summary(&self) -> BrokerResult<Account> {
        self.account_summary()
    }

    fn positions(&self) -> BrokerResult<Vec<Position>> {
        complete_positions(self.all_positions()?)
    }

    fn prices(&self, symbols: &[Symbol]) -> BrokerResult<Vec<(Symbol, i64)>> {
        self.prices(symbols)
    }

    fn quotes(&self, symbols: &[Symbol]) -> BrokerResult<Vec<Quote>> {
        let mut quotes = Vec::with_capacity(symbols.len());
        for &sym in symbols {
            quotes.push(self.quote(&sym)?);
        }
        Ok(quotes)
    }

    fn open_orders(&self) -> BrokerResult<Vec<BrokerOrderStatus>> {
        Ok(self
            .all_open_orders()?
            .into_iter()
            .filter(|order| order.is_usd_stock && may_still_fill(&order.status))
            .map(|order| order.status)
            .collect())
    }

    fn execute_limit_order(
        &self,
        symbol: Symbol,
        side: BrokerSide,
        shares: u64,
        limit_price_cents: i64,
        client_order_id: Option<&ClientOrderId>,
        timeout: Duration,
        stop: &dyn Fn() -> bool,
    ) -> BrokerResult<orders::OrderResult> {
        let shares = i64::try_from(shares)
            .map_err(|_| BrokerError::Order("share quantity exceeds i64::MAX".into()))?;

        self.execute_limit_order(
            symbol,
            side,
            shares,
            limit_price_cents,
            client_order_id,
            timeout,
            stop,
        )
    }

    fn cancel_order(&self, order_id: u64) -> BrokerResult<()> {
        // An order from TWS has a negative id, stored as `id as u64`.
        let narrow = order_id as i32;
        if narrow as u64 != order_id {
            return Err(BrokerError::Order(format!(
                "order id {order_id} is not an IBKR order id"
            )));
        }
        self.cancel_order(narrow)
    }
}

/// Connect to IB Gateway or TWS. Reads and orders use only the configured account.
pub fn connect_ibkr(config: &Config) -> Result<Box<dyn BrokerGateway>> {
    IbkrClient::connect(
        &config.connection.host,
        config.connection.port,
        config.connection.client_id,
    )
    .map(|client| Box::new(client.restricted_to(&config.account.id)) as Box<dyn BrokerGateway>)
    .map_err(|e| Error::Connection(e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn positions_that_cannot_be_listed_are_named_in_an_error() {
        let answer = |left_out: &[&str]| IbkrPositions {
            positions: Vec::new(),
            left_out: left_out.iter().map(ToString::to_string).collect(),
        };
        assert!(complete_positions(answer(&[])).is_ok());
        let error = complete_positions(answer(&["SAP (STK in EUR)"])).unwrap_err();
        assert!(error.to_string().contains("SAP (STK in EUR)"), "{error}");
    }
}

//! PyO3 bindings for the broker crate.

use nanobook_broker::Broker;
use nanobook_broker::ibkr::IbkrBroker as RustIbkrBroker;
use pyo3::exceptions::PyRuntimeError;
use pyo3::prelude::*;

use crate::types::parse_symbol;

/// Interactive Brokers connection.
///
/// Tested with a simulated gateway only, never with a real account, live or
/// paper. A login with more than one account is not supported: ``positions``
/// and ``account`` raise ``RuntimeError`` when the answer names a second account.
///
/// Args:
///     host: TWS/Gateway hostname (e.g., "127.0.0.1")
///     port: TWS/Gateway port (e.g., 4002 for paper, 4001 for live)
///     client_id: Unique client ID for this connection
///
/// Example::
///
///     broker = IbkrBroker("127.0.0.1", 4002, 100)
///     broker.connect()
///     positions = broker.positions()
///     broker.disconnect()
///
#[pyclass(name = "IbkrBroker")]
pub struct PyIbkrBroker {
    inner: RustIbkrBroker,
}

#[pymethods]
impl PyIbkrBroker {
    #[new]
    fn new(host: &str, port: u16, client_id: i32) -> Self {
        Self {
            inner: RustIbkrBroker::new(host, port, client_id),
        }
    }

    /// Connect to IB Gateway/TWS.
    fn connect(&mut self) -> PyResult<()> {
        self.inner
            .connect()
            .map_err(|e| PyRuntimeError::new_err(e.to_string()))
    }

    /// Disconnect from IB Gateway/TWS.
    fn disconnect(&mut self) -> PyResult<()> {
        self.inner
            .disconnect()
            .map_err(|e| PyRuntimeError::new_err(e.to_string()))
    }

    /// Get all current positions.
    ///
    /// Returns list of dicts with keys: symbol, quantity, avg_cost_cents,
    /// market_value_cents, unrealized_pnl_cents.
    fn positions(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        let positions = self
            .inner
            .positions()
            .map_err(|e| PyRuntimeError::new_err(e.to_string()))?;

        let list = pyo3::types::PyList::empty(py);
        for pos in positions {
            let dict = pyo3::types::PyDict::new(py);
            dict.set_item("symbol", pos.symbol.as_str())?;
            dict.set_item("quantity", pos.quantity)?;
            dict.set_item("avg_cost_cents", pos.avg_cost_cents)?;
            dict.set_item("market_value_cents", pos.market_value_cents)?;
            dict.set_item("unrealized_pnl_cents", pos.unrealized_pnl_cents)?;
            list.append(dict)?;
        }
        Ok(list.into_any().unbind())
    }

    /// Get account summary.
    ///
    /// Returns dict with keys: equity_cents, buying_power_cents, cash_cents,
    /// gross_position_value_cents.
    fn account(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        let account = self
            .inner
            .account()
            .map_err(|e| PyRuntimeError::new_err(e.to_string()))?;

        let dict = pyo3::types::PyDict::new(py);
        dict.set_item("equity_cents", account.equity_cents)?;
        dict.set_item("buying_power_cents", account.buying_power_cents)?;
        dict.set_item("cash_cents", account.cash_cents)?;
        dict.set_item(
            "gross_position_value_cents",
            account.gross_position_value_cents,
        )?;
        Ok(dict.into_any().unbind())
    }

    /// Submit an order.
    ///
    /// Args:
    ///     symbol: Ticker symbol (e.g., "AAPL")
    ///     side: "buy" or "sell"
    ///     quantity: Number of shares
    ///     order_type: "market", "limit", "stop", or "stop_limit"
    ///     limit_price_cents: Price in cents (required for limit and stop_limit orders)
    ///     stop_price_cents: Stop trigger price in cents (required for stop and stop_limit orders)
    ///
    /// Returns the broker-assigned order ID. The order is sent, not yet
    /// accepted: ``order_status`` tells what became of it.
    ///
    /// Raises ``ValueError`` for an unknown side or order type, a missing
    /// price, or an invalid symbol or client order ID. Raises ``RuntimeError``
    /// when the broker refuses to send the order, and when the connection failed
    /// during the send. The text of the last case says that the order may still
    /// be live.
    #[pyo3(signature = (symbol, side, quantity, order_type="market", limit_price_cents=None, client_order_id=None, stop_price_cents=None))]
    // The argument list is the Python-facing keyword API, so it is shaped by
    // what callers type rather than by Rust ergonomics. Collapsing it into a
    // struct would force Python users to build one first.
    #[allow(clippy::too_many_arguments)]
    fn submit_order(
        &self,
        symbol: &str,
        side: &str,
        quantity: u64,
        order_type: &str,
        limit_price_cents: Option<i64>,
        client_order_id: Option<String>,
        stop_price_cents: Option<i64>,
    ) -> PyResult<u64> {
        let sym = parse_symbol(symbol)?;

        let broker_side = match side.to_ascii_lowercase().as_str() {
            "buy" | "b" => nanobook_broker::BrokerSide::Buy,
            "sell" | "s" => nanobook_broker::BrokerSide::Sell,
            _ => {
                return Err(pyo3::exceptions::PyValueError::new_err(format!(
                    "Invalid side '{side}'. Use 'buy' or 'sell'."
                )));
            }
        };

        let broker_order_type = match order_type.to_ascii_lowercase().as_str() {
            "market" => nanobook_broker::BrokerOrderType::Market,
            "limit" => {
                let price = limit_price_cents.ok_or_else(|| {
                    pyo3::exceptions::PyValueError::new_err(
                        "limit_price_cents required for limit orders",
                    )
                })?;
                nanobook_broker::BrokerOrderType::Limit(nanobook::Price(price))
            }
            "stop" => {
                let price = stop_price_cents.ok_or_else(|| {
                    pyo3::exceptions::PyValueError::new_err(
                        "stop_price_cents required for stop orders",
                    )
                })?;
                nanobook_broker::BrokerOrderType::Stop(nanobook::Price(price))
            }
            "stop_limit" => {
                let stop = stop_price_cents.ok_or_else(|| {
                    pyo3::exceptions::PyValueError::new_err(
                        "stop_price_cents required for stop_limit orders",
                    )
                })?;
                let limit = limit_price_cents.ok_or_else(|| {
                    pyo3::exceptions::PyValueError::new_err(
                        "limit_price_cents required for stop_limit orders",
                    )
                })?;
                nanobook_broker::BrokerOrderType::StopLimit {
                    stop: nanobook::Price(stop),
                    limit: nanobook::Price(limit),
                }
            }
            _ => {
                return Err(pyo3::exceptions::PyValueError::new_err(format!(
                    "Invalid order_type '{order_type}'. Use 'market', 'limit', 'stop', or 'stop_limit'."
                )));
            }
        };

        let order = nanobook_broker::BrokerOrder {
            symbol: sym,
            side: broker_side,
            quantity,
            order_type: broker_order_type,
            client_order_id: client_order_id
                .map(nanobook_broker::ClientOrderId::new)
                .transpose()
                .map_err(|e| pyo3::exceptions::PyValueError::new_err(e.to_string()))?,
        };

        let id = self
            .inner
            .submit_order(&order)
            .map_err(|e| PyRuntimeError::new_err(e.to_string()))?;

        Ok(id.0)
    }

    /// Get status of a submitted order.
    ///
    /// Returns dict with keys: id, status, filled_quantity,
    /// remaining_quantity, avg_fill_price_cents.
    ///
    /// The status is ``Pending``, ``Submitted``, ``PartiallyFilled``, ``Held``,
    /// ``Filled``, ``Cancelled`` or ``Rejected``. The first four are live:
    /// ``Held`` is an order that IBKR holds as inactive, and it can still fill.
    fn order_status(&self, py: Python<'_>, order_id: u64) -> PyResult<Py<PyAny>> {
        let id = nanobook_broker::OrderId(order_id);
        let status = self
            .inner
            .order_status(id)
            .map_err(|e| PyRuntimeError::new_err(e.to_string()))?;

        let dict = pyo3::types::PyDict::new(py);
        dict.set_item("id", status.id.0)?;
        dict.set_item("status", format!("{:?}", status.status))?;
        dict.set_item("filled_quantity", status.filled_quantity)?;
        dict.set_item("remaining_quantity", status.remaining_quantity)?;
        dict.set_item("avg_fill_price_cents", status.avg_fill_price_cents)?;
        Ok(dict.into_any().unbind())
    }

    /// Cancel a pending order, and wait until IBKR confirms its end.
    ///
    /// The wait takes up to about 12 seconds. Raises ``RuntimeError`` without a
    /// confirmation. The order may then still be live, so do not replace it.
    fn cancel_order(&self, order_id: u64) -> PyResult<()> {
        let id = nanobook_broker::OrderId(order_id);
        self.inner
            .cancel_order(id)
            .map_err(|e| PyRuntimeError::new_err(e.to_string()))
    }

    /// Get current quote for a symbol.
    ///
    /// Returns dict with keys: symbol, bid_cents, ask_cents, last_cents, volume.
    fn quote(&self, py: Python<'_>, symbol: &str) -> PyResult<Py<PyAny>> {
        let sym = parse_symbol(symbol)?;
        let quote = self
            .inner
            .quote(&sym)
            .map_err(|e| PyRuntimeError::new_err(e.to_string()))?;

        let dict = pyo3::types::PyDict::new(py);
        dict.set_item("symbol", quote.symbol.as_str())?;
        dict.set_item("bid_cents", quote.bid_cents)?;
        dict.set_item("ask_cents", quote.ask_cents)?;
        dict.set_item("last_cents", quote.last_cents)?;
        dict.set_item("volume", quote.volume)?;
        Ok(dict.into_any().unbind())
    }

    fn __repr__(&self) -> String {
        "IbkrBroker(...)".to_string()
    }
}

#[cfg(feature = "binance")]
mod binance_binding {
    use super::*;

    /// Binance spot broker.
    ///
    /// Args:
    ///     api_key: Binance API key
    ///     secret_key: Binance secret key
    ///     testnet: Use Binance testnet if True
    ///
    /// Example::
    ///
    ///     broker = BinanceBroker("key", "secret", testnet=True)
    ///     broker.connect()
    ///     quote = broker.quote("BTC")
    ///     broker.disconnect()
    ///
    /// `api_key`/`secret_key` scrubbing relies on dropping the
    /// inner `BinanceBroker`, which derives `ZeroizeOnDrop` (S9).
    /// No explicit derive on `PyBinanceBroker` itself — PyO3 runs
    /// Drop when Python refcount hits zero, which triggers the
    /// inner's Drop chain transitively.
    #[pyclass(name = "BinanceBroker")]
    pub struct PyBinanceBroker {
        inner: nanobook_broker::binance::BinanceBroker,
    }

    #[pymethods]
    impl PyBinanceBroker {
        #[new]
        #[pyo3(signature = (api_key, secret_key, testnet=false, quote_asset="USDT"))]
        fn new(api_key: &str, secret_key: &str, testnet: bool, quote_asset: &str) -> Self {
            Self {
                inner: nanobook_broker::binance::BinanceBroker::new(api_key, secret_key, testnet)
                    .with_quote_asset(quote_asset),
            }
        }

        /// Connect to Binance (sends a ping).
        fn connect(&mut self) -> PyResult<()> {
            self.inner
                .connect()
                .map_err(|e| PyRuntimeError::new_err(e.to_string()))
        }

        /// Disconnect (no-op for REST, clears internal client).
        fn disconnect(&mut self) -> PyResult<()> {
            self.inner
                .disconnect()
                .map_err(|e| PyRuntimeError::new_err(e.to_string()))
        }

        /// Get all positions (non-zero balances).
        fn positions(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
            let positions = self
                .inner
                .positions()
                .map_err(|e| PyRuntimeError::new_err(e.to_string()))?;

            let list = pyo3::types::PyList::empty(py);
            for pos in positions {
                let dict = pyo3::types::PyDict::new(py);
                dict.set_item("symbol", pos.symbol.as_str())?;
                dict.set_item("quantity", pos.quantity)?;
                dict.set_item("avg_cost_cents", pos.avg_cost_cents)?;
                dict.set_item("market_value_cents", pos.market_value_cents)?;
                dict.set_item("unrealized_pnl_cents", pos.unrealized_pnl_cents)?;
                list.append(dict)?;
            }
            Ok(list.into_any().unbind())
        }

        /// Get account summary (USDT balance).
        fn account(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
            let account = self
                .inner
                .account()
                .map_err(|e| PyRuntimeError::new_err(e.to_string()))?;

            let dict = pyo3::types::PyDict::new(py);
            dict.set_item("equity_cents", account.equity_cents)?;
            dict.set_item("buying_power_cents", account.buying_power_cents)?;
            dict.set_item("cash_cents", account.cash_cents)?;
            dict.set_item(
                "gross_position_value_cents",
                account.gross_position_value_cents,
            )?;
            Ok(dict.into_any().unbind())
        }

        /// Submit an order.
        #[pyo3(signature = (symbol, side, quantity, order_type="market", limit_price_cents=None, client_order_id=None))]
        fn submit_order(
            &self,
            symbol: &str,
            side: &str,
            quantity: u64,
            order_type: &str,
            limit_price_cents: Option<i64>,
            client_order_id: Option<String>,
        ) -> PyResult<u64> {
            let sym = parse_symbol(symbol)?;

            let broker_side = match side.to_ascii_lowercase().as_str() {
                "buy" | "b" => nanobook_broker::BrokerSide::Buy,
                "sell" | "s" => nanobook_broker::BrokerSide::Sell,
                _ => {
                    return Err(pyo3::exceptions::PyValueError::new_err(format!(
                        "Invalid side '{side}'. Use 'buy' or 'sell'."
                    )));
                }
            };

            let broker_order_type = match order_type.to_ascii_lowercase().as_str() {
                "market" => nanobook_broker::BrokerOrderType::Market,
                "limit" => {
                    let price = limit_price_cents.ok_or_else(|| {
                        pyo3::exceptions::PyValueError::new_err(
                            "limit_price_cents required for limit orders",
                        )
                    })?;
                    nanobook_broker::BrokerOrderType::Limit(nanobook::Price(price))
                }
                _ => {
                    return Err(pyo3::exceptions::PyValueError::new_err(format!(
                        "Invalid order_type '{order_type}'. Use 'market' or 'limit'."
                    )));
                }
            };

            let order = nanobook_broker::BrokerOrder {
                symbol: sym,
                side: broker_side,
                quantity,
                order_type: broker_order_type,
                client_order_id: client_order_id
                    .map(nanobook_broker::ClientOrderId::new)
                    .transpose()
                    .map_err(|e| pyo3::exceptions::PyValueError::new_err(e.to_string()))?,
            };

            let id = self
                .inner
                .submit_order(&order)
                .map_err(|e| PyRuntimeError::new_err(e.to_string()))?;

            Ok(id.0)
        }

        /// Get order status.
        fn order_status(&self, py: Python<'_>, order_id: u64) -> PyResult<Py<PyAny>> {
            let id = nanobook_broker::OrderId(order_id);
            let status = self
                .inner
                .order_status(id)
                .map_err(|e| PyRuntimeError::new_err(e.to_string()))?;

            let dict = pyo3::types::PyDict::new(py);
            dict.set_item("id", status.id.0)?;
            dict.set_item("status", format!("{:?}", status.status))?;
            dict.set_item("filled_quantity", status.filled_quantity)?;
            dict.set_item("remaining_quantity", status.remaining_quantity)?;
            dict.set_item("avg_fill_price_cents", status.avg_fill_price_cents)?;
            Ok(dict.into_any().unbind())
        }

        /// Cancel an order.
        fn cancel_order(&self, order_id: u64) -> PyResult<()> {
            let id = nanobook_broker::OrderId(order_id);
            self.inner
                .cancel_order(id)
                .map_err(|e| PyRuntimeError::new_err(e.to_string()))
        }

        /// Get current quote for a symbol (e.g., "BTC").
        fn quote(&self, py: Python<'_>, symbol: &str) -> PyResult<Py<PyAny>> {
            let sym = parse_symbol(symbol)?;
            let quote = self
                .inner
                .quote(&sym)
                .map_err(|e| PyRuntimeError::new_err(e.to_string()))?;

            let dict = pyo3::types::PyDict::new(py);
            dict.set_item("symbol", quote.symbol.as_str())?;
            dict.set_item("bid_cents", quote.bid_cents)?;
            dict.set_item("ask_cents", quote.ask_cents)?;
            dict.set_item("last_cents", quote.last_cents)?;
            dict.set_item("volume", quote.volume)?;
            Ok(dict.into_any().unbind())
        }

        fn __repr__(&self) -> String {
            "BinanceBroker(...)".to_string()
        }
    }
} // mod binance_binding

#[cfg(feature = "binance")]
pub use binance_binding::PyBinanceBroker;

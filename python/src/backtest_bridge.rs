//! PyO3 binding for the fast backtest bridge.

use std::collections::HashMap;

use nanobook::Symbol;
use nanobook::backtest_bridge::{
    self, BacktestBridgeOptions, BacktestStopConfig, BarPrices, FillPolicy,
};
use pyo3::exceptions::PyValueError;
use pyo3::intern;
use pyo3::prelude::*;
use pyo3::types::{PyDict, PyList, PyString};

use crate::metrics::PyMetrics;
use crate::portfolio::PyCostModel;
use crate::types::parse_symbol;

/// A symbol read straight from a Python string, without an owned copy.
pub(crate) struct SymbolArg(Symbol);

impl<'a, 'py> FromPyObject<'a, 'py> for SymbolArg {
    type Error = PyErr;

    fn extract(obj: Borrowed<'a, 'py, PyAny>) -> PyResult<Self> {
        let name = obj.cast::<PyString>()?;
        Ok(Self(parse_symbol(name.to_str()?)?))
    }
}

/// One list of `(symbol, value)` pairs for each period, as Python passes it.
pub(crate) type ScheduleArg<T> = Vec<Vec<(SymbolArg, T)>>;

fn unwrap_schedule<T, U>(schedule: ScheduleArg<T>, value: fn(T) -> U) -> Vec<Vec<(Symbol, U)>> {
    schedule
        .into_iter()
        .map(|period| {
            period
                .into_iter()
                .map(|(symbol, item)| (symbol.0, value(item)))
                .collect()
        })
        .collect()
}

fn parse_symbol_schedule(schedule: ScheduleArg<f64>) -> Vec<Vec<(Symbol, f64)>> {
    unwrap_schedule(schedule, |value| value)
}

fn parse_bar_prices_schedule(schedule: ScheduleArg<PyBarPrices>) -> Vec<Vec<(Symbol, BarPrices)>> {
    unwrap_schedule(schedule, |bar| bar.inner)
}

/// Converts per-period `(symbol, value)` rows to Python lists of tuples.
///
/// Each symbol becomes one Python string that all of its rows share. Rows
/// usually repeat the symbols of the row before, so the same column is tried
/// before the map.
fn symbol_rows<'py>(
    py: Python<'py>,
    rows: Vec<Vec<(Symbol, f64)>>,
) -> PyResult<Bound<'py, PyList>> {
    let mut names: HashMap<Symbol, Bound<'py, PyString>> = HashMap::new();
    let mut columns: Vec<(Symbol, Bound<'py, PyString>)> = Vec::new();
    let mut converted = Vec::with_capacity(rows.len());
    for row in rows {
        columns.truncate(row.len());
        for (column, (symbol, _)) in row.iter().enumerate() {
            if columns
                .get(column)
                .is_some_and(|(known, _)| known == symbol)
            {
                continue;
            }
            let name = names
                .entry(*symbol)
                .or_insert_with(|| PyString::new(py, symbol.as_str()))
                .clone();
            match columns.get_mut(column) {
                Some(slot) => *slot = (*symbol, name),
                None => columns.push((*symbol, name)),
            }
        }
        let pairs = columns
            .iter()
            .zip(row)
            .map(|((_, name), (_, value))| (name, value));
        converted.push(PyList::new(py, pairs)?);
    }
    PyList::new(py, converted)
}

#[pyclass(name = "BarPrices", from_py_object)]
#[derive(Clone)]
pub struct PyBarPrices {
    pub inner: BarPrices,
}

#[pymethods]
impl PyBarPrices {
    #[new]
    #[pyo3(signature = (open, high, low, close))]
    fn new(open: i64, high: i64, low: i64, close: i64) -> Self {
        Self {
            inner: BarPrices {
                open,
                high,
                low,
                close,
            },
        }
    }

    #[getter]
    fn open(&self) -> i64 {
        self.inner.open
    }

    #[getter]
    fn high(&self) -> i64 {
        self.inner.high
    }

    #[getter]
    fn low(&self) -> i64 {
        self.inner.low
    }

    #[getter]
    fn close(&self) -> i64 {
        self.inner.close
    }

    fn __repr__(&self) -> String {
        format!(
            "BarPrices(open={}, high={}, low={}, close={})",
            self.inner.open, self.inner.high, self.inner.low, self.inner.close
        )
    }
}

#[pyclass(name = "FillPolicy", from_py_object)]
#[derive(Clone)]
pub struct PyFillPolicy {
    pub inner: FillPolicy,
}

#[pymethods]
impl PyFillPolicy {
    #[staticmethod]
    fn signal_bar_close() -> Self {
        Self {
            inner: FillPolicy::SignalBarClose,
        }
    }

    #[staticmethod]
    fn next_bar_open() -> Self {
        Self {
            inner: FillPolicy::NextBarOpen,
        }
    }

    #[staticmethod]
    fn next_bar_typical() -> Self {
        Self {
            inner: FillPolicy::NextBarTypical,
        }
    }

    fn __repr__(&self) -> String {
        let name = match self.inner {
            FillPolicy::SignalBarClose => "SignalBarClose",
            FillPolicy::NextBarOpen => "NextBarOpen",
            FillPolicy::NextBarTypical => "NextBarTypical",
        };
        format!("FillPolicy.{}", name)
    }
}

/// Simulate portfolio returns from a pre-computed weight schedule.
///
/// Python computes weights (factors, signals), Rust simulates the execution loop.
///
/// Args:
///     weight_schedule: List of weight dicts, one per period.
///         Each dict maps symbol (str) to weight (float).
///     price_schedule: List of price dicts, one per period (parallel with weight_schedule).
///         Each dict maps symbol (str) to price_cents (int).
///     initial_cash: Starting cash in cents (e.g., 1_000_000_00 = $1M).
///     cost_model: Transaction cost model.
///     periods_per_year: Annualization factor (252 for daily, 12 for monthly).
///     risk_free: Risk-free rate per period.
///     stop_cfg: Optional stop simulation config dictionary with supported keys:
///         ``fixed_stop_pct``, ``trailing_stop_pct``, ``atr_multiple``, ``atr_period``.
///     quantity_step: Optional order sizing granularity, in micro-shares (1 share =
///         1_000_000). Defaults to ``None``, which sizes at whole shares
///         (identical to pre-fractional-share behavior). Useful values:
///         1_000_000 = whole shares, 1_000 = 0.001 share (Alpaca minimum),
///         100 = 0.0001 share (IBKR minimum), 1 = 0.000001 share (continuous).
///     min_order_value: Optional minimum order notional in cents. Orders below
///         this are skipped. Defaults to ``None`` (no minimum).
///     no_trade_band_bps: Optional no-trade band, in basis points of equity. A
///         position is left alone until it drifts from target by more than
///         this many bps. Defaults to ``None`` (no band).
///     max_trades_per_rebalance: Optional hard cap on orders placed at one
///         rebalance. When the cap binds, the orders furthest from target
///         (largest absolute drift) are kept. Defaults to ``None`` (no cap).
///     max_order_value: Optional maximum order notional in cents. Orders
///         above this are truncated to the largest quantity that fits,
///         rather than dropped. Defaults to ``None`` (no maximum).
///     max_trades_per_day: Optional hard cap on orders placed across all
///         rebalances sharing the same ``period_day_ordinal``. Defaults to
///         ``None``. Inert if ``period_day_ordinal`` is not supplied.
///     max_trades_per_month: Optional hard cap on orders placed across all
///         rebalances sharing the same ``period_month_ordinal``. Defaults to
///         ``None``. Inert if ``period_month_ordinal`` is not supplied.
///     max_traded_value_per_month: Optional maximum total absolute notional
///         (cents) traded across all rebalances sharing the same
///         ``period_month_ordinal``. Defaults to ``None``. Inert if
///         ``period_month_ordinal`` is not supplied.
///     period_day_ordinal: Optional per-period day ordinal (e.g.
///         ``date.toordinal()``), parallel to ``weight_schedule``. Must be
///         the same length as ``weight_schedule`` or a ``ValueError`` is
///         raised. This crate has no calendar of its own, so the caller
///         supplies it; consecutive periods sharing a day is normal for a
///         24/7 venue.
///     period_month_ordinal: Optional per-period month ordinal (e.g.
///         ``year * 12 + month``), parallel to ``weight_schedule``. Must be
///         the same length as ``weight_schedule`` or a ``ValueError`` is
///         raised.
///     fill_schedule: Optional parallel bar schedule used only by
///         ``NextBarOpen`` / ``NextBarTypical``. When supplied, period ``i``
///         fills from ``fill_schedule[i]`` instead of ``price_schedule[i+1]``.
///         An empty entry means no fill for that period. When omitted,
///         behaviour is unchanged (legacy next-period fill). Ignored by
///         ``SignalBarClose``. Must be the same length as ``weight_schedule``
///         or a ``ValueError`` is raised.
///     record_executions: Record actual successful fills and period-close cash.
///         Defaults to False. Disabled ledgers are None; enabled empty runs
///         return empty lists. Execution quantity is signed raw micro-shares
///         (1 share = 1_000_000), with side "buy" or "sell". Price is effective
///         cents per share; reference_price is the unimpacted fill input in
///         cents per share (current close for stops, even on hold days without
///         a rebalance fill bar). Notional, reference_notional, cost, cash_delta
///         and cash_after are cents. Reference notional uses reference_price
///         and the final filled quantity with the same truncation and clamp.
///         Slippage cost is notional - reference_notional for buys and
///         reference_notional - notional for sells, up to truncation.
///         Cost is commission only.
///         Notional truncates abs(quantity * price) / 1_000_000 toward zero,
///         clamped to i64. Cash fields reflect actual engine cash, including
///         saturation. Sequence is zero-based execution order; period_index
///         indexes the supplied schedule, including for next-bar fill policies.
///         Kind is "Rebalance" or "StopExit".
///
/// Returns a dict with keys:
///     ``returns``, ``equity_curve``, ``final_cash``, ``metrics``, ``holdings``,
///     ``symbol_returns``, ``stop_events``, ``skipped_rebalances``,
///     ``initial_cash``, ``executions``, ``cash_snapshots``.
#[pyfunction]
#[pyo3(signature = (weight_schedule, price_schedule, initial_cash, cost_model, fill_policy, periods_per_year=252.0, risk_free=0.0, stop_cfg=None, quantity_step=None, min_order_value=None, no_trade_band_bps=None, max_trades_per_rebalance=None, max_order_value=None, max_trades_per_day=None, max_trades_per_month=None, max_traded_value_per_month=None, period_day_ordinal=None, period_month_ordinal=None, fill_schedule=None, record_executions=false))]
#[allow(clippy::too_many_arguments)]
pub fn backtest_weights(
    py: Python<'_>,
    weight_schedule: ScheduleArg<f64>,
    price_schedule: ScheduleArg<PyBarPrices>,
    initial_cash: i64,
    cost_model: PyCostModel,
    fill_policy: PyFillPolicy,
    periods_per_year: f64,
    risk_free: f64,
    stop_cfg: Option<Bound<'_, PyDict>>,
    quantity_step: Option<i64>,
    min_order_value: Option<i64>,
    no_trade_band_bps: Option<f64>,
    max_trades_per_rebalance: Option<usize>,
    max_order_value: Option<i64>,
    max_trades_per_day: Option<usize>,
    max_trades_per_month: Option<usize>,
    max_traded_value_per_month: Option<i64>,
    period_day_ordinal: Option<Vec<i64>>,
    period_month_ordinal: Option<Vec<i64>>,
    fill_schedule: Option<ScheduleArg<PyBarPrices>>,
    record_executions: bool,
) -> PyResult<Py<PyAny>> {
    // Convert Python types to Rust types.
    let rust_weights = parse_symbol_schedule(weight_schedule);
    let rust_prices = parse_bar_prices_schedule(price_schedule);
    let rust_fill = fill_schedule.map(parse_bar_prices_schedule);

    if let Some(step) = quantity_step
        && step <= 0
    {
        return Err(PyValueError::new_err(format!(
            "quantity_step must be positive, got {step}"
        )));
    }
    if let Some(value) = min_order_value
        && value < 0
    {
        return Err(PyValueError::new_err(format!(
            "min_order_value must be non-negative, got {value}"
        )));
    }
    if let Some(value) = max_order_value
        && value < 0
    {
        return Err(PyValueError::new_err(format!(
            "max_order_value must be non-negative, got {value}"
        )));
    }
    if let Some(bps) = no_trade_band_bps
        && (!bps.is_finite() || bps < 0.0)
    {
        return Err(PyValueError::new_err(format!(
            "no_trade_band_bps must be finite and non-negative, got {bps}"
        )));
    }
    if let Some(value) = max_traded_value_per_month
        && value < 0
    {
        return Err(PyValueError::new_err(format!(
            "max_traded_value_per_month must be non-negative, got {value}"
        )));
    }
    if let Some(days) = &period_day_ordinal
        && days.len() != rust_weights.len()
    {
        return Err(PyValueError::new_err(format!(
            "period_day_ordinal length ({}) must match weight_schedule length ({})",
            days.len(),
            rust_weights.len()
        )));
    }
    if let Some(months) = &period_month_ordinal
        && months.len() != rust_weights.len()
    {
        return Err(PyValueError::new_err(format!(
            "period_month_ordinal length ({}) must match weight_schedule length ({})",
            months.len(),
            rust_weights.len()
        )));
    }
    if let Some(fill) = &rust_fill
        && fill.len() != rust_weights.len()
    {
        return Err(PyValueError::new_err(format!(
            "fill_schedule length ({}) must match weight_schedule length ({})",
            fill.len(),
            rust_weights.len()
        )));
    }

    let options = BacktestBridgeOptions {
        record_executions,
        stop_cfg: parse_stop_cfg(stop_cfg)?,
        quantity_step,
        min_order_value,
        no_trade_band_bps,
        max_trades_per_rebalance,
        max_order_value,
        max_trades_per_day,
        max_trades_per_month,
        max_traded_value_per_month,
        period_day_ordinal,
        period_month_ordinal,
        fill_schedule: rust_fill,
    };

    // Release GIL during computation.
    let result = py.detach(|| {
        backtest_bridge::backtest_weights_with_options(
            &rust_weights,
            &rust_prices,
            initial_cash,
            cost_model.inner,
            fill_policy.inner,
            periods_per_year,
            risk_free,
            options,
        )
    });

    if let Some(unpriced) = result.unpriced_holding {
        return Err(PyValueError::new_err(unpriced.to_string()));
    }

    // Convert result to Python dict.
    let dict = PyDict::new(py);
    dict.set_item("initial_cash", result.initial_cash)?;
    dict.set_item("cash_snapshots", result.cash_snapshots)?;
    if let Some(executions) = result.executions {
        let records = PyList::empty(py);
        for execution in executions {
            let item = PyDict::new(py);
            item.set_item(intern!(py, "sequence"), execution.sequence)?;
            item.set_item(intern!(py, "period_index"), execution.period_index)?;
            item.set_item(
                intern!(py, "kind"),
                match execution.kind {
                    nanobook::portfolio::ExecutionKind::Rebalance => "Rebalance",
                    nanobook::portfolio::ExecutionKind::StopExit => "StopExit",
                },
            )?;
            item.set_item(intern!(py, "symbol"), execution.symbol.to_string())?;
            item.set_item(intern!(py, "quantity"), execution.quantity.raw())?;
            item.set_item(
                intern!(py, "side"),
                if execution.quantity.is_positive() {
                    "buy"
                } else {
                    "sell"
                },
            )?;
            item.set_item(intern!(py, "price"), execution.price)?;
            item.set_item(intern!(py, "reference_price"), execution.reference_price)?;
            item.set_item(intern!(py, "notional"), execution.notional)?;
            item.set_item(
                intern!(py, "reference_notional"),
                execution.reference_notional,
            )?;
            item.set_item(intern!(py, "cost"), execution.cost)?;
            item.set_item(intern!(py, "cash_delta"), execution.cash_delta)?;
            item.set_item(intern!(py, "cash_after"), execution.cash_after)?;
            records.append(item)?;
        }
        dict.set_item("executions", records)?;
    } else {
        dict.set_item("executions", py.None())?;
    }
    dict.set_item("returns", result.returns)?;
    dict.set_item("equity_curve", result.equity_curve)?;
    dict.set_item("final_cash", result.final_cash)?;
    dict.set_item("metrics", result.metrics.map(PyMetrics::from))?;
    dict.set_item("skipped_rebalances", result.skipped_rebalances)?;

    dict.set_item("holdings", symbol_rows(py, result.holdings)?)?;

    dict.set_item("symbol_returns", symbol_rows(py, result.symbol_returns)?)?;

    let stop_events = PyList::empty(py);
    for ev in result.stop_events {
        let item = PyDict::new(py);
        item.set_item("period_index", ev.period_index)?;
        item.set_item("symbol", ev.symbol.to_string())?;
        item.set_item("trigger_price", ev.trigger_price)?;
        item.set_item("exit_price", ev.exit_price)?;
        item.set_item("reason", ev.reason)?;
        stop_events.append(item)?;
    }
    dict.set_item("stop_events", stop_events)?;

    Ok(dict.into_any().unbind())
}

/// Decompose a weight/return schedule into per-symbol contribution curves and trades.
#[pyfunction]
pub fn py_decompose_backtest(
    py: Python<'_>,
    weight_schedule: ScheduleArg<f64>,
    return_schedule: ScheduleArg<f64>,
) -> PyResult<Py<PyAny>> {
    let rust_weights = parse_symbol_schedule(weight_schedule);
    let rust_returns = parse_symbol_schedule(return_schedule);

    let result = py.detach(|| backtest_bridge::decompose_backtest(&rust_weights, &rust_returns));
    let dict = PyDict::new(py);

    dict.set_item("contributions", symbol_rows(py, result.contributions)?)?;

    dict.set_item(
        "cumulative_contributions",
        symbol_rows(py, result.cumulative_contributions)?,
    )?;

    let trades = PyList::empty(py);
    for trade in result.trades {
        let item = PyDict::new(py);
        item.set_item("symbol", trade.symbol.to_string())?;
        item.set_item("entry_index", trade.entry_index)?;
        item.set_item("exit_index", trade.exit_index)?;
        item.set_item("entry_weight", trade.entry_weight)?;
        item.set_item("exit_weight", trade.exit_weight)?;
        trades.append(item)?;
    }
    dict.set_item("trades", trades)?;

    Ok(dict.into_any().unbind())
}

/// Build a reporting payload from ``backtest_weights`` output.
///
/// Read returns, equity in cents, holdings, and symbol returns from the result.
/// Use ``rolling_window`` periods and ``periods_per_year`` to annualize Sharpe.
/// Group months in 21-period blocks. Return monthly returns, rolling Sharpe, trade counts,
/// and drawdown events. Missing required fields raise ``ValueError``.
/// Legacy results may omit ``initial_cash``; use their first equity value.
#[pyfunction]
#[pyo3(signature = (backtest_result, rolling_window=63, periods_per_year=252))]
pub fn py_tear_sheet(
    py: Python<'_>,
    backtest_result: Bound<'_, PyDict>,
    rolling_window: usize,
    periods_per_year: usize,
) -> PyResult<Py<PyAny>> {
    let returns: Vec<f64> = backtest_result
        .get_item("returns")?
        .ok_or_else(|| PyValueError::new_err("backtest_result missing returns"))?
        .extract()?;
    let equity_curve: Vec<i64> = backtest_result
        .get_item("equity_curve")?
        .ok_or_else(|| PyValueError::new_err("backtest_result missing equity_curve"))?
        .extract()?;
    let holdings_raw: ScheduleArg<f64> = backtest_result
        .get_item("holdings")?
        .ok_or_else(|| PyValueError::new_err("backtest_result missing holdings"))?
        .extract()?;
    let symbol_returns_raw: ScheduleArg<f64> = backtest_result
        .get_item("symbol_returns")?
        .ok_or_else(|| PyValueError::new_err("backtest_result missing symbol_returns"))?
        .extract()?;

    let holdings = parse_symbol_schedule(holdings_raw);
    let symbol_returns = parse_symbol_schedule(symbol_returns_raw);

    let result = backtest_bridge::BacktestBridgeResult {
        initial_cash: backtest_result
            .get_item("initial_cash")?
            .and_then(|v| v.extract().ok())
            .unwrap_or_else(|| equity_curve.first().copied().unwrap_or(0)),
        executions: None,
        cash_snapshots: None,
        returns,
        equity_curve,
        final_cash: backtest_result
            .get_item("final_cash")?
            .and_then(|v| v.extract().ok())
            .unwrap_or(0),
        metrics: None,
        holdings,
        symbol_returns,
        stop_events: Vec::new(),
        skipped_rebalances: Vec::new(),
        unpriced_holding: None,
    };
    let sheet =
        py.detach(|| backtest_bridge::tear_sheet(&result, rolling_window, periods_per_year));

    let dict = PyDict::new(py);
    dict.set_item("monthly_returns", sheet.monthly_returns)?;
    dict.set_item("rolling_sharpe", sheet.rolling_sharpe)?;
    let trade_analytics = PyDict::new(py);
    trade_analytics.set_item("trade_count", sheet.trade_analytics.trade_count)?;
    trade_analytics.set_item("open_trade_count", sheet.trade_analytics.open_trade_count)?;
    trade_analytics.set_item(
        "closed_trade_count",
        sheet.trade_analytics.closed_trade_count,
    )?;
    dict.set_item("trade_analytics", trade_analytics)?;
    let drawdowns = PyList::empty(py);
    for event in sheet.drawdown_events {
        let item = PyDict::new(py);
        item.set_item("drawdown_pct", event.drawdown_pct)?;
        item.set_item("underwater_periods", event.underwater_periods)?;
        item.set_item("peak_index", event.peak_index)?;
        item.set_item("trough_index", event.trough_index)?;
        item.set_item("recovery_index", event.recovery_index)?;
        drawdowns.append(item)?;
    }
    dict.set_item("drawdown_events", drawdowns)?;
    Ok(dict.into_any().unbind())
}

/// Backward-compatible alias for older callers using ``py_backtest_weights``.
///
/// ``record_executions=False`` preserves the default disabled ledger (None).
/// When enabled, ``executions`` contains actual fills and ``cash_snapshots``
/// contains period-close cash aligned with returns. Empty runs yield empty lists.
/// ``initial_cash`` is always present. Execution ``quantity`` is signed raw
/// micro-shares (1 share = 1_000_000), ``side`` is "buy"/"sell", and ``price``
/// is effective cents per share after slippage. ``reference_price`` is the
/// unimpacted fill input in cents per share (current close for stops, even on
/// hold days without a rebalance fill bar). All other monetary fields are cents.
/// ``reference_notional`` uses reference_price and the final filled quantity
/// with the same truncation and clamp. Slippage cost is notional minus
/// reference_notional for buys, reference_notional minus notional for sells,
/// up to truncation; ``cost`` is commission only.
/// Notional truncates abs(quantity * price) / 1_000_000 toward zero and
/// clamps to i64; cash fields use actual balances, including saturation.
/// ``sequence`` is zero-based engine order, ``period_index`` indexes the supplied
/// schedule, and ``kind`` is "Rebalance" or "StopExit".
#[pyfunction]
#[pyo3(signature = (weight_schedule, price_schedule, initial_cash, cost_model, fill_policy, periods_per_year=252.0, risk_free=0.0, stop_cfg=None, quantity_step=None, min_order_value=None, no_trade_band_bps=None, max_trades_per_rebalance=None, max_order_value=None, max_trades_per_day=None, max_trades_per_month=None, max_traded_value_per_month=None, period_day_ordinal=None, period_month_ordinal=None, fill_schedule=None, record_executions=false))]
#[allow(clippy::too_many_arguments)]
pub fn py_backtest_weights(
    py: Python<'_>,
    weight_schedule: ScheduleArg<f64>,
    price_schedule: ScheduleArg<PyBarPrices>,
    initial_cash: i64,
    cost_model: PyCostModel,
    fill_policy: PyFillPolicy,
    periods_per_year: f64,
    risk_free: f64,
    stop_cfg: Option<Bound<'_, PyDict>>,
    quantity_step: Option<i64>,
    min_order_value: Option<i64>,
    no_trade_band_bps: Option<f64>,
    max_trades_per_rebalance: Option<usize>,
    max_order_value: Option<i64>,
    max_trades_per_day: Option<usize>,
    max_trades_per_month: Option<usize>,
    max_traded_value_per_month: Option<i64>,
    period_day_ordinal: Option<Vec<i64>>,
    period_month_ordinal: Option<Vec<i64>>,
    fill_schedule: Option<ScheduleArg<PyBarPrices>>,
    record_executions: bool,
) -> PyResult<Py<PyAny>> {
    backtest_weights(
        py,
        weight_schedule,
        price_schedule,
        initial_cash,
        cost_model,
        fill_policy,
        periods_per_year,
        risk_free,
        stop_cfg,
        quantity_step,
        min_order_value,
        no_trade_band_bps,
        max_trades_per_rebalance,
        max_order_value,
        max_trades_per_day,
        max_trades_per_month,
        max_traded_value_per_month,
        period_day_ordinal,
        period_month_ordinal,
        fill_schedule,
        record_executions,
    )
}

fn parse_stop_cfg(stop_cfg: Option<Bound<'_, PyDict>>) -> PyResult<Option<BacktestStopConfig>> {
    let Some(cfg) = stop_cfg else {
        return Ok(None);
    };

    let fixed_stop_pct = extract_opt_f64(&cfg, "fixed_stop_pct")?;
    let trailing_stop_pct = extract_opt_f64(&cfg, "trailing_stop_pct")?;
    let atr_multiple = extract_opt_f64(&cfg, "atr_multiple")?;

    let atr_period: usize = match cfg.get_item("atr_period")? {
        Some(v) => v.extract()?,
        None => 14,
    };

    if let Some(v) = fixed_stop_pct
        && (!(0.0..1.0).contains(&v) || !v.is_finite())
    {
        return Err(PyValueError::new_err(
            "fixed_stop_pct must be finite and in (0, 1)",
        ));
    }

    if let Some(v) = trailing_stop_pct
        && (!(0.0..1.0).contains(&v) || !v.is_finite())
    {
        return Err(PyValueError::new_err(
            "trailing_stop_pct must be finite and in (0, 1)",
        ));
    }

    if let Some(v) = atr_multiple
        && (v <= 0.0 || !v.is_finite())
    {
        return Err(PyValueError::new_err("atr_multiple must be finite and > 0"));
    }

    if atr_period == 0 {
        return Err(PyValueError::new_err("atr_period must be >= 1"));
    }

    Ok(Some(BacktestStopConfig {
        fixed_stop_pct,
        trailing_stop_pct,
        atr_multiple,
        atr_period,
    }))
}

fn extract_opt_f64(cfg: &Bound<'_, PyDict>, key: &str) -> PyResult<Option<f64>> {
    match cfg.get_item(key)? {
        Some(v) => Ok(Some(v.extract()?)),
        None => Ok(None),
    }
}

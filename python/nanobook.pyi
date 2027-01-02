from typing import List, Tuple, Optional, Dict, Any, Union, Callable

__version__: str

class IbkrBroker:
    def __init__(self, host: str, port: int, client_id: int) -> None: ...
    def connect(self) -> None: ...
    def disconnect(self) -> None: ...
    def positions(self) -> List[Dict[str, Any]]: ...
    def account(self) -> Dict[str, Any]: ...
    def submit_order(
        self,
        symbol: str,
        side: str,
        quantity: int,
        order_type: str = "market",
        limit_price_cents: Optional[int] = None,
        client_order_id: Optional[str] = None,
        stop_price_cents: Optional[int] = None,
    ) -> int: ...
    def order_status(self, order_id: int) -> Dict[str, Any]: ...
    def cancel_order(self, order_id: int) -> None: ...
    def quote(self, symbol: str) -> Dict[str, Any]: ...

# A build with the `binance` feature also has `BinanceBroker`. The wheels on PyPI
# do not, so it is not declared here.

class RiskEngine:
    def __init__(
        self,
        max_position_pct: float = 0.25,
        max_leverage: float = 1.5,
        max_drawdown_pct: float = 0.20,
        allow_short: bool = True,
        max_short_pct: float = 0.30,
        max_trade_usd: float = 100_000.0,
        max_order_value_cents: int = 10_000_000,
        max_batch_value_cents: int = 100_000_000,
    ) -> None: ...
    def check_order(
        self,
        symbol: str,
        side: str,
        quantity: int,
        price_cents: int,
        equity_cents: int,
        positions: List[Tuple[str, int]],
    ) -> List[Dict[str, Any]]: ...
    def check_batch(
        self,
        orders: List[Tuple[str, str, int, int]],
        equity_cents: int,
        positions: List[Tuple[str, int]],
        target_weights: List[Tuple[str, float]],
    ) -> List[Dict[str, Any]]: ...

class Order:
    id: int
    side: str
    price: int
    original_quantity: int
    remaining_quantity: int
    filled_quantity: int
    status: str
    time_in_force: str
    timestamp: int

class Position:
    symbol: str
    quantity: float  # fractional shares, e.g. 0.4
    quantity_micro: int  # exact raw micro-shares (1 share = 1_000_000 units)
    quantity_whole: int  # truncated whole shares
    avg_entry_price: int
    total_cost: int
    realized_pnl: int
    def unrealized_pnl(self, price: int) -> int: ...

class Event:
    kind: str
    def __init__(self, state: str) -> None: ...
    def __getstate__(self) -> str: ...
    def __setstate__(self, state: str) -> None: ...

class Trade:
    trade_id: int
    price: int
    quantity: int
    aggressor_side: str
    aggressor_order_id: int
    passive_order_id: int
    timestamp: int
    @property
    def price_float(self) -> float: ...

class LevelSnapshot:
    price: int
    quantity: int
    order_count: int
    @property
    def price_float(self) -> float: ...

class BookSnapshot:
    @property
    def bids(self) -> List[LevelSnapshot]: ...
    @property
    def asks(self) -> List[LevelSnapshot]: ...
    def imbalance(self) -> Optional[float]: ...
    def weighted_mid(self) -> Optional[float]: ...
    def mid_price(self) -> Optional[float]: ...
    def spread(self) -> Optional[int]: ...

class SubmitResult:
    order_id: int
    status: str
    filled_quantity: int
    resting_quantity: int
    cancelled_quantity: int
    @property
    def trades(self) -> List[Trade]: ...

class CancelResult:
    success: bool
    cancelled_quantity: int
    error: Optional[str]

class ModifyResult:
    success: bool
    old_order_id: int
    new_order_id: Optional[int]
    cancelled_quantity: int
    error: Optional[str]
    @property
    def trades(self) -> List[Trade]: ...

class StopSubmitResult:
    order_id: int
    status: str

class Metrics:
    total_return: float
    cagr: float
    volatility: float
    sharpe: float
    sortino: float
    max_drawdown: float
    calmar: float
    num_periods: int
    winning_periods: int
    losing_periods: int
    cvar_95: float
    win_rate: float
    profit_factor: float
    payoff_ratio: float
    kelly: float

class BacktestResult:
    portfolio: "Portfolio"
    metrics: Optional[Metrics]

class CostModel:
    def __init__(
        self,
        commission_bps: float = 0.0,
        slippage_bps: float = 0.0,
        min_commission: int = 0,
    ) -> None: ...
    @staticmethod
    def zero() -> "CostModel": ...
    def compute_cost(self, notional: int) -> int: ...

class Portfolio:
    def __init__(
        self,
        initial_cash: int,
        cost_model: CostModel,
        quantity_step: Optional[int] = None,
    ) -> None: ...
    @property
    def cash(self) -> int: ...
    @property
    def quantity_step(self) -> int: ...  # micro-shares; 1_000_000 = whole shares
    @quantity_step.setter
    def quantity_step(self, step: int) -> None: ...
    def set_quantity_step_fraction(self, fraction: float) -> None: ...
    def position(self, symbol: str) -> Optional[Position]: ...
    def positions(self) -> Dict[str, Position]: ...
    def total_equity(self, prices: List[Tuple[str, int]]) -> int: ...
    def current_weights(
        self, prices: List[Tuple[str, int]]
    ) -> List[Tuple[str, float]]: ...
    def returns(self) -> List[float]: ...
    def equity_curve(self) -> List[int]: ...
    def rebalance_simple(
        self, targets: List[Tuple[str, float]], prices: List[Tuple[str, int]]
    ) -> None: ...
    def rebalance_lob(
        self, targets: List[Tuple[str, float]], exchanges: "MultiExchange"
    ) -> None: ...
    def record_return(self, prices: List[Tuple[str, int]]) -> None: ...
    def snapshot(self, prices: List[Tuple[str, int]]) -> Dict[str, Any]: ...
    def compute_metrics(
        self, periods_per_year: float, risk_free: float
    ) -> Optional[Metrics]: ...
    def save_json(self, path: str) -> None: ...
    @staticmethod
    def load_json(path: str) -> "Portfolio": ...

class Exchange:
    def __init__(self) -> None: ...
    @staticmethod
    def replay(events: List[Event]) -> "Exchange": ...
    def submit_limit(
        self, side: str, price: int, quantity: int, tif: str = "gtc"
    ) -> SubmitResult: ...
    def submit_limit_with_owner(
        self, side: str, price: int, quantity: int, owner: int, tif: str = "gtc"
    ) -> SubmitResult: ...
    def submit_market(self, side: str, quantity: int) -> SubmitResult: ...
    def cancel(self, order_id: int) -> CancelResult: ...
    def modify(
        self, order_id: int, new_price: int, new_quantity: int
    ) -> ModifyResult: ...
    def submit_stop_market(
        self, side: str, stop_price: int, quantity: int
    ) -> StopSubmitResult: ...
    def submit_stop_limit(
        self,
        side: str,
        stop_price: int,
        limit_price: int,
        quantity: int,
        tif: str = "gtc",
    ) -> StopSubmitResult: ...
    def submit_trailing_stop_market(
        self,
        side: str,
        initial_stop_price: int,
        quantity: int,
        trail_type: str,
        trail_value: float,
        atr_period: Optional[int] = None,
    ) -> StopSubmitResult: ...
    def submit_trailing_stop_limit(
        self,
        side: str,
        initial_stop_price: int,
        limit_price: int,
        quantity: int,
        trail_type: str,
        trail_value: float,
        tif: str = "gtc",
        atr_period: Optional[int] = None,
    ) -> StopSubmitResult: ...
    def get_order(self, order_id: int) -> Optional[Order]: ...
    def get_stop_order(self, order_id: int) -> Optional[Dict[str, Any]]: ...
    def best_bid_ask(self) -> Tuple[Optional[int], Optional[int]]: ...
    def best_bid(self) -> Optional[int]: ...
    def best_ask(self) -> Optional[int]: ...
    def spread(self) -> Optional[int]: ...
    def last_trade_price(self) -> Optional[int]: ...
    def trades(self) -> List[Trade]: ...
    def events(self) -> List[Event]: ...
    def depth(self, levels: int = 10) -> BookSnapshot: ...
    def full_book(self) -> BookSnapshot: ...
    def pending_stop_count(self) -> int: ...
    def clear_trades(self) -> None: ...
    def clear_order_history(self) -> int: ...
    def compact(self) -> None: ...

class MultiExchange:
    def __init__(self) -> None: ...
    def get_or_create(self, symbol: str) -> Exchange: ...
    def symbols(self) -> List[str]: ...
    def best_prices(self) -> List[Tuple[str, Optional[int], Optional[int]]]: ...
    def submit_limit(
        self, symbol: str, side: str, price: int, quantity: int, tif: str = "gtc"
    ) -> SubmitResult: ...
    def submit_market(self, symbol: str, side: str, quantity: int) -> SubmitResult: ...
    def cancel(self, symbol: str, order_id: int) -> CancelResult: ...
    def modify(
        self, symbol: str, order_id: int, new_price: int, new_quantity: int
    ) -> ModifyResult: ...
    def len(self) -> int: ...

def compute_metrics(
    returns: List[float], periods_per_year: float = 252.0, risk_free: float = 0.0
) -> Optional[Metrics]: ...
def py_drawdown_series(equity: List[float]) -> List[Dict[str, Any]]: ...
def py_rolling_max_drawdown(equity: List[float], window: int) -> List[float]: ...
def sweep_equal_weight(
    price_series: List[List[Tuple[str, int]]],
    initial_cash: int,
    cost_model: CostModel,
    periods_per_year: float = 252.0,
    risk_free: float = 0.0,
) -> BacktestResult: ...
def run_backtest(
    strategy: Callable[[int, Dict[str, int], Portfolio], List[Tuple[str, float]]],
    price_series: List[Dict[str, int]],
    initial_cash: int,
    cost_model: CostModel,
    periods_per_year: float = 252.0,
    risk_free: float = 0.0,
) -> BacktestResult: ...
def parse_itch(path: str) -> List[Tuple[str, Event]]: ...

class BarPrices:
    def __init__(self, open: int, high: int, low: int, close: int) -> None: ...
    @property
    def open(self) -> int: ...
    @property
    def high(self) -> int: ...
    @property
    def low(self) -> int: ...
    @property
    def close(self) -> int: ...

class FillPolicy:
    SignalBarClose: "FillPolicy"
    NextBarOpen: "FillPolicy"
    NextBarTypical: "FillPolicy"
    @staticmethod
    def signal_bar_close() -> "FillPolicy": ...
    @staticmethod
    def next_bar_open() -> "FillPolicy": ...
    @staticmethod
    def next_bar_typical() -> "FillPolicy": ...

def py_backtest_weights(
    weight_schedule: List[List[Tuple[str, float]]],
    price_schedule: List[List[Tuple[str, BarPrices]]],
    initial_cash: int,
    cost_model: CostModel,
    fill_policy: FillPolicy,
    periods_per_year: float = 252.0,
    risk_free: float = 0.0,
    stop_cfg: Optional[Dict[str, Any]] = None,
    quantity_step: Optional[int] = None,
    min_order_value: Optional[int] = None,
    no_trade_band_bps: Optional[float] = None,
    max_trades_per_rebalance: Optional[int] = None,
    max_order_value: Optional[int] = None,
    max_trades_per_day: Optional[int] = None,
    max_trades_per_month: Optional[int] = None,
    max_traded_value_per_month: Optional[int] = None,
    period_day_ordinal: Optional[List[int]] = None,
    period_month_ordinal: Optional[List[int]] = None,
    fill_schedule: Optional[List[List[Tuple[str, BarPrices]]]] = None,
    record_executions: bool = False,
) -> Dict[str, Any]:
    """Cash and notionals are cents; price and reference_price are cents per share.

    price includes slippage rounding; reference_price is the unimpacted fill
    input (current close for stops, even without a rebalance fill bar).
    reference_notional uses the final filled quantity, the same truncation
    and i64 clamp as notional, and reference_price. Slippage cost in cents is
    notional - reference_notional for buys, reference_notional - notional
    for sells, up to truncation. cost is commission only.
    Execution quantity is signed raw micro-shares (1 share = 1_000_000);
    side is "buy" or "sell", kind is "Rebalance" or "StopExit". Notional
    truncates abs(quantity * price) / 1_000_000 toward zero and clamps to i64.
    Cash fields reflect actual cash changes, including saturation. Sequence
    is zero-based engine order; period_index indexes the supplied schedule.
    initial_cash is always present. executions and cash_snapshots are None
    when disabled, empty lists for enabled empty/rejected runs. Snapshots
    are period-close cash, aligned with returns and holdings.
    """
    ...

def py_decompose_backtest(
    weight_schedule: List[List[Tuple[str, float]]],
    return_schedule: List[List[Tuple[str, float]]],
) -> Dict[str, Any]: ...
def py_tear_sheet(
    backtest_result: Dict[str, Any],
    rolling_window: int = 63,
    periods_per_year: int = 252,
) -> Dict[str, Any]: ...

# v0.8 — Technical indicators (ta-lib replacements)
def py_sma(close: List[float], period: int) -> List[float]: ...
def py_ema(close: List[float], period: int) -> List[float]: ...
def py_rsi(close: List[float], period: int) -> List[float]: ...
def py_macd(
    close: List[float], fast_period: int, slow_period: int, signal_period: int
) -> Tuple[List[float], List[float], List[float]]: ...
def py_bbands(
    close: List[float], period: int, num_std_up: float, num_std_dn: float
) -> Tuple[List[float], List[float], List[float]]: ...
def py_bollinger(
    close: List[float], period: int, num_std_up: float, num_std_dn: float
) -> Tuple[List[float], List[float], List[float]]: ...
def py_atr(
    high: List[float], low: List[float], close: List[float], period: int
) -> List[float]: ...
def py_wilder_atr(
    high: List[float], low: List[float], close: List[float], period: int
) -> List[float]: ...
def py_stoch(
    high: List[float],
    low: List[float],
    close: List[float],
    fastk_period: int,
    slowk_period: int,
    slowd_period: int,
) -> Tuple[List[float], List[float]]: ...
def py_stochf(
    high: List[float],
    low: List[float],
    close: List[float],
    fastk_period: int,
    fastd_period: int,
) -> Tuple[List[float], List[float]]: ...
def py_stochrsi(
    close: List[float], timeperiod: int, fastk_period: int, fastd_period: int
) -> Tuple[List[float], List[float]]: ...
def py_plus_di(
    high: List[float], low: List[float], close: List[float], period: int
) -> List[float]: ...
def py_minus_di(
    high: List[float], low: List[float], close: List[float], period: int
) -> List[float]: ...
def py_dx(
    high: List[float], low: List[float], close: List[float], period: int
) -> List[float]: ...
def py_adx(
    high: List[float], low: List[float], close: List[float], period: int
) -> List[float]: ...
def py_cci(
    high: List[float], low: List[float], close: List[float], period: int
) -> List[float]: ...
def py_willr(
    high: List[float], low: List[float], close: List[float], period: int
) -> List[float]: ...
def py_ultosc(
    high: List[float],
    low: List[float],
    close: List[float],
    period1: int,
    period2: int,
    period3: int,
) -> List[float]: ...
def py_mom(close: List[float], period: int) -> List[float]: ...
def py_roc(close: List[float], period: int) -> List[float]: ...
def py_rocp(close: List[float], period: int) -> List[float]: ...
def py_rocr(close: List[float], period: int) -> List[float]: ...
def py_obv(close: List[float], volume: List[float]) -> List[float]: ...
def py_ad(
    high: List[float], low: List[float], close: List[float], volume: List[float]
) -> List[float]: ...
def py_adosc(
    high: List[float],
    low: List[float],
    close: List[float],
    volume: List[float],
    fast_period: int = 3,
    slow_period: int = 10,
) -> List[float]: ...
def py_natr(
    high: List[float], low: List[float], close: List[float], period: int = 14
) -> List[float]: ...
def py_trange(
    high: List[float], low: List[float], close: List[float]
) -> List[float]: ...
def py_list_supported_indicators() -> List[Dict[str, Any]]: ...

# v0.8 — Statistics (scipy replacements)
def py_spearman(x: List[float], y: List[float]) -> Tuple[float, float]: ...
def py_quintile_spread(
    scores: List[float], returns: List[float], n_quantiles: int
) -> float: ...
def py_deflated_sharpe(
    sharpe: float,
    n_trials: int,
    n_observations: int,
    trials_sharpe_variance: float,
    skewness: float,
    kurtosis: float,
) -> float: ...

# v0.8 — Cross-validation (sklearn replacement)
def py_time_series_split(
    n_samples: int, n_splits: int
) -> List[Tuple[List[int], List[int]]]: ...
def py_walkforward(
    returns: List[float],
    params: Optional[List[float]] = None,
    n_windows: int = 5,
    train_pct: float = 0.7,
    periods_per_year: float = 252.0,
    risk_free: float = 0.0,
) -> List[Dict[str, Any]]: ...

# v0.8 — Rolling metrics (quantstats replacements)
def py_rolling_sharpe(
    returns: List[float], window: int, periods_per_year: int = 252
) -> List[float]: ...
def py_rolling_volatility(
    returns: List[float], window: int, periods_per_year: int = 252
) -> List[float]: ...
def py_realized_vol(
    open: List[float],
    high: List[float],
    low: List[float],
    close: List[float],
    method: str = "close_to_close",
) -> float: ...

# v0.9 — Capability probing and advanced compute APIs
def py_capabilities() -> List[str]: ...
def py_garch_ewma_forecast(
    returns: List[float], p: int = 1, q: int = 1, mean: str = "zero"
) -> float: ...
def py_optimize_min_variance(
    returns_matrix: List[List[float]], symbols: List[str]
) -> Dict[str, float]: ...
def py_optimize_max_sharpe(
    returns_matrix: List[List[float]], symbols: List[str], risk_free: float = 0.0
) -> Dict[str, float]: ...
def py_optimize_risk_parity(
    returns_matrix: List[List[float]], symbols: List[str]
) -> Dict[str, float]: ...
def py_inverse_cvar_weights(
    returns_matrix: List[List[float]], symbols: List[str], alpha: float = 0.95
) -> Dict[str, float]: ...
def py_inverse_cdar_weights(
    returns_matrix: List[List[float]], symbols: List[str], alpha: float = 0.95
) -> Dict[str, float]: ...
def py_optimize_hrp(
    returns_matrix: List[List[float]], symbols: List[str]
) -> Dict[str, float]: ...

# v0.9 — Clean aliases (preferred for new callers)
def capabilities() -> List[str]: ...
def backtest_weights(
    weight_schedule: List[List[Tuple[str, float]]],
    price_schedule: List[List[Tuple[str, BarPrices]]],
    initial_cash: int,
    cost_model: CostModel,
    fill_policy: FillPolicy,
    periods_per_year: float = 252.0,
    risk_free: float = 0.0,
    stop_cfg: Optional[Dict[str, Any]] = None,
    fill_schedule: Optional[List[List[Tuple[str, BarPrices]]]] = None,
    *,
    quantity_step: Optional[int] = None,
    min_order_value: Optional[int] = None,
    no_trade_band_bps: Optional[float] = None,
    max_trades_per_rebalance: Optional[int] = None,
    max_order_value: Optional[int] = None,
    max_trades_per_day: Optional[int] = None,
    max_trades_per_month: Optional[int] = None,
    max_traded_value_per_month: Optional[int] = None,
    period_day_ordinal: Optional[List[int]] = None,
    period_month_ordinal: Optional[List[int]] = None,
    record_executions: bool = False,
) -> Dict[str, Any]:
    """Cash and notionals are cents; price and reference_price are cents per share.

    price includes slippage rounding; reference_price is the unimpacted fill
    input (current close for stops, even without a rebalance fill bar).
    reference_notional uses the final filled quantity, the same truncation
    and i64 clamp as notional, and reference_price. Slippage cost in cents is
    notional - reference_notional for buys, reference_notional - notional
    for sells, up to truncation. cost is commission only.
    Execution quantity is signed raw micro-shares (1 share = 1_000_000);
    side is "buy" or "sell", kind is "Rebalance" or "StopExit". Notional
    truncates abs(quantity * price) / 1_000_000 toward zero and clamps to i64.
    Cash fields reflect actual cash changes, including saturation. Sequence
    is zero-based engine order; period_index indexes the supplied schedule.
    initial_cash is always present. executions and cash_snapshots are None
    when disabled, empty lists for enabled empty/rejected runs. Snapshots
    are period-close cash, aligned with returns and holdings.
    """
    ...

def decompose_backtest(
    weight_schedule: List[List[Tuple[str, float]]],
    return_schedule: List[List[Tuple[str, float]]],
) -> Dict[str, Any]: ...
def tear_sheet(
    backtest_result: Dict[str, Any],
    rolling_window: int = 63,
    periods_per_year: int = 252,
) -> Dict[str, Any]: ...
def sma(close: List[float], period: int) -> List[float]: ...
def ema(close: List[float], period: int) -> List[float]: ...
def rsi(close: List[float], period: int = 14) -> List[float]: ...
def macd(
    close: List[float],
    fast_period: int = 12,
    slow_period: int = 26,
    signal_period: int = 9,
) -> Tuple[List[float], List[float], List[float]]: ...
def bollinger(
    close: List[float],
    period: int = 20,
    num_std_up: float = 2.0,
    num_std_dn: float = 2.0,
) -> Tuple[List[float], List[float], List[float]]: ...
def wilder_atr(
    high: List[float], low: List[float], close: List[float], period: int = 14
) -> List[float]: ...
def realized_vol(
    open: List[float],
    high: List[float],
    low: List[float],
    close: List[float],
    method: str = "close_to_close",
) -> float: ...
def drawdown_series(equity: List[float]) -> List[Dict[str, Any]]: ...
def rolling_max_drawdown(equity: List[float], window: int) -> List[float]: ...
def walkforward(
    returns: List[float],
    params: Optional[List[float]] = None,
    n_windows: int = 5,
    train_pct: float = 0.7,
    periods_per_year: float = 252.0,
    risk_free: float = 0.0,
) -> List[Dict[str, Any]]: ...
def garch_ewma_forecast(
    returns: List[float], p: int = 1, q: int = 1, mean: str = "zero"
) -> float: ...
def optimize_min_variance(
    returns_matrix: List[List[float]], symbols: List[str]
) -> Dict[str, float]: ...
def optimize_max_sharpe(
    returns_matrix: List[List[float]], symbols: List[str], risk_free: float = 0.0
) -> Dict[str, float]: ...
def optimize_risk_parity(
    returns_matrix: List[List[float]], symbols: List[str]
) -> Dict[str, float]: ...
def inverse_cvar_weights(
    returns_matrix: List[List[float]], symbols: List[str], alpha: float = 0.95
) -> Dict[str, float]: ...
def inverse_cdar_weights(
    returns_matrix: List[List[float]], symbols: List[str], alpha: float = 0.95
) -> Dict[str, float]: ...
def optimize_hrp(
    returns_matrix: List[List[float]], symbols: List[str]
) -> Dict[str, float]: ...

# Pure-Python scenarios (minimal deps)
class MonteCarloResult:
    ticker: str
    method: str
    horizon_years: float
    current_price: float
    terminal_prices: List[float]
    summary: Dict[str, Any]
    median_price: float
    mean_price: float
    implied_median_annual_return: float
    p10_price: float
    p90_price: float
    def prob_above(self, level: float) -> float: ...
    def quantile(self, q: float) -> float: ...
    def as_log_returns(self) -> List[float]: ...
    def to_price_paths(
        self,
        n_periods: int,
        *,
        seed: Optional[Union[int, Any]] = None,
        method: str = "linear",
    ) -> List[List[float]]: ...
    def to_summary_dict(self) -> Dict[str, Any]: ...

def monte_carlo_stock_valuation(
    ticker: str,
    current_price: float,
    *,
    version: str = "advanced",
    n_paths: int = 5000,
    horizon: float = 1.0,
    seed: Optional[Union[int, Any]] = 42,
    expected_annual_return: float = 0.18,
    annual_vol: float = 0.38,
    gp_growth_mean: float = 0.16,
    gp_growth_sd: float = 0.06,
    margin_boost_mean: float = 0.02,
    margin_boost_sd: float = 0.03,
    multiple_mean: float = 22.0,
    multiple_sd: float = 3.5,
    macro_shock_mean: float = -0.03,
    macro_shock_sd: float = 0.11,
    bear_skew_factor: float = 0.04,
    hurdle_rate: float = 0.08,
    bull_price: Optional[float] = None,
    bear_price: Optional[float] = None,
) -> MonteCarloResult: ...
def calibrate_from_fundamentals(
    ticker: str,
    *,
    current_price: float,
    hist_vol: Optional[float] = None,
    expected_annual_return: Optional[float] = None,
    gp_growth: Optional[float] = None,
    margin_expansion: Optional[float] = None,
    fwd_multiple: Optional[float] = None,
    macro_drag: Optional[float] = None,
) -> Dict[str, float]: ...
def compute_annualized_vol(
    returns: List[float], periods_per_year: int = 252
) -> float: ...
def terminal_prices_to_log_return_paths(
    terminal_prices: List[float],
    current_price: float,
    n_periods: int,
    *,
    seed: Optional[Union[int, Any]] = None,
    method: str = "linear",
) -> List[List[float]]: ...
def summarize_distribution(
    prices: List[float], current_price: float
) -> Dict[str, float]: ...

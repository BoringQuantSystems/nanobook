//! Binance spot broker implementation.

pub mod audit;
pub mod auth;
pub mod cache;
pub mod client;
pub mod types;
pub mod websocket;

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, SystemTime};

use nanobook::Symbol;
use time::OffsetDateTime;
use uuid::Uuid;

use crate::Broker;
use crate::error::BrokerError;
use crate::parse::parse_f64;
use crate::sync::locked;
use crate::types::*;
pub use audit::{
    check_audit_log_for_sequence, log_idempotency_rejection, log_order_failed, log_order_intent,
    log_order_submitted,
};
pub use cache::BinanceOrderCache;
use client::BinanceClient;
pub use types::{Discrepancy, DiscrepancyReport};

const POLLING_INTERVAL_MS: u64 = 5000;

/// Binance state source selection.
///
/// - WebSocket: real-time updates and lower latency, but requires connection management.
/// - Rest: reliable and stateless, but higher latency because state is refreshed by polling.
/// - Auto: attempts WebSocket first and can fall back to REST when WebSocket handling is added.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectionMode {
    WebSocket,
    Rest,
    Auto,
}

#[derive(Debug, Clone)]
pub struct CachedOrder {
    pub symbol: Symbol,
    pub quantity: i64,
    pub side: BrokerSide,
    pub status: OrderState,
    pub binance_order_id: String,
    pub client_order_id: Option<String>,
    pub submitted_at: OffsetDateTime,
}

/// Map a Binance order status string to an [`OrderState`].
///
/// An unknown status counts as live, so that nobody treats the order as done.
fn order_state_from_binance(status: &str) -> OrderState {
    match status {
        "NEW" | "PENDING_NEW" | "PENDING_CANCEL" => OrderState::Submitted,
        "PARTIALLY_FILLED" => OrderState::PartiallyFilled,
        "FILLED" => OrderState::Filled,
        "CANCELED" | "EXPIRED" | "EXPIRED_IN_MATCH" => OrderState::Cancelled,
        "REJECTED" => OrderState::Rejected,
        _ => {
            log::warn!("unknown Binance order status {status:?}: the order counts as live");
            OrderState::Submitted
        }
    }
}

/// Filled and remaining quantity in whole units.
///
/// Binance quantities can be fractions. The filled part is rounded down and the
/// remaining part is rounded up, so an open order never looks finished.
fn whole_quantities(orig: &str, executed: &str) -> Result<(u64, u64), BrokerError> {
    let orig = parse_f64(orig, "binance order.origQty")?;
    let executed = parse_f64(executed, "binance order.executedQty")?;
    if !orig.is_finite() || !executed.is_finite() {
        return Err(BrokerError::Other(
            "binance order quantity is not finite".into(),
        ));
    }
    let remaining = (orig - executed).max(0.0);
    Ok((executed as u64, (remaining - 1e-9).ceil().max(0.0) as u64))
}

/// Refuse a final status whose filled part is not a whole number.
///
/// Rounding would report a finished order with less than it really filled.
fn require_whole_fill(state: OrderState, executed: &str) -> Result<(), BrokerError> {
    let filled = parse_f64(executed, "binance order.executedQty")?;
    if !state.is_live() && filled.fract() != 0.0 {
        return Err(BrokerError::Other(format!(
            "the order ended with {filled} units filled, and this adapter counts whole units only"
        )));
    }
    Ok(())
}

/// Balances above zero, in units of 1e-8.
///
/// # Errors
///
/// Returns an error for an asset whose name [`Symbol`] cannot hold: without it
/// the list would look complete.
fn positions_from_balances(info: &types::AccountInfo) -> Result<Vec<Position>, BrokerError> {
    let mut positions = Vec::with_capacity(info.balances.len());
    for balance in &info.balances {
        let free = parse_f64(&balance.free, "binance balance.free")?;
        let locked = parse_f64(&balance.locked, "binance balance.locked")?;
        let total = free + locked;
        if total <= 0.0 {
            continue;
        }
        let symbol = Symbol::try_new(&balance.asset)
            .ok_or_else(|| BrokerError::InvalidSymbol(balance.asset.clone()))?;
        positions.push(Position {
            symbol,
            quantity: f64_to_fixed_checked(total, 1e8, "binance balance")?,
            avg_cost_cents: 0,     // Binance does not track it
            market_value_cents: 0, // would need live prices
            unrealized_pnl_cents: 0,
        });
    }
    Ok(positions)
}

fn client_id_of(raw: &str) -> Option<String> {
    (!raw.is_empty()).then(|| raw.to_string())
}

/// Binance spot broker implementing the generic Broker trait.
///
/// Uses REST API for all operations. Blocking (sync) via reqwest::blocking.
///
/// `api_key` and `secret_key` are scrubbed in memory on drop via
/// [`ZeroizeOnDrop`](zeroize::ZeroizeOnDrop). `testnet` and
/// `quote_asset` carry no secrets and are marked
/// `#[zeroize(skip)]`; `client: Option<BinanceClient>` is also
/// skipped because `BinanceClient` already scrubs its own copy of
/// the credentials on drop.
///
/// ## PyO3 caveat
///
/// Scrubbing the Rust-side copies of the credentials does NOT
/// scrub the originals if they came in through PyO3 as `&str`
/// parameters — those live in a `PyString` owned by the Python
/// interpreter and are out of Rust's reach. Pass credentials via
/// environment variables (read on the Rust side from
/// `std::env::var`) to keep them from ever transiting a
/// `PyString`. See `broker/README.md` for details.
#[derive(zeroize::ZeroizeOnDrop)]
pub struct BinanceBroker {
    api_key: String,
    secret_key: String,
    #[zeroize(skip)]
    testnet: bool,
    #[zeroize(skip)]
    client: Option<BinanceClient>,
    #[zeroize(skip)]
    connection_mode: ConnectionMode,
    /// Symbol → Binance trading pair mapping.
    /// nanobook symbols are like "BTC", Binance needs "BTCUSDT".
    #[zeroize(skip)]
    quote_asset: String,
    #[zeroize(skip)]
    order_cache: Mutex<BinanceOrderCache>,
    /// Client order ids of every order that was sent, confirmed or not.
    #[zeroize(skip)]
    sent_client_order_ids: Mutex<HashSet<String>>,
    /// One thread at a time checks a sequence number and takes it.
    #[zeroize(skip)]
    sequence_check: Mutex<()>,
    /// Trading pairs in which each order id was sent or seen. Binance numbers
    /// the orders of each pair separately, so two pairs can share an id. A poll
    /// replaces the order cache, but never removes a pair from this map.
    #[zeroize(skip)]
    pairs_by_id: Mutex<HashMap<OrderId, BTreeSet<String>>>,
    /// Last account-state REST poll timestamp. Enforces the 5-second fallback poll cadence.
    #[zeroize(skip)]
    last_account_poll: Mutex<Option<SystemTime>>,
    /// Last open-orders REST poll timestamp. Enforces the 5-second fallback poll cadence.
    #[zeroize(skip)]
    last_orders_poll: Mutex<Option<SystemTime>>,
    /// Position snapshot derived from the most recent REST account-info response.
    #[zeroize(skip)]
    position_cache: Mutex<Vec<Position>>,
    /// Optional path to audit log file for idempotency tracking.
    #[zeroize(skip)]
    audit_log_path: Option<PathBuf>,
    /// Optional sequence number for client order ID generation and audit logging.
    #[zeroize(skip)]
    sequence_number: Option<u64>,
    /// Flag indicating if reconciliation is blocked due to detected discrepancies.
    #[zeroize(skip)]
    reconciliation_blocked: bool,
}

impl BinanceBroker {
    /// Create a new Binance broker handle (not yet connected).
    ///
    /// `quote_asset` is the quote currency (default "USDT") appended to
    /// nanobook symbols to form Binance trading pairs (e.g., "BTC" → "BTCUSDT").
    pub fn new(api_key: &str, secret_key: &str, testnet: bool) -> Self {
        Self {
            api_key: api_key.to_string(),
            secret_key: secret_key.to_string(),
            testnet,
            client: None,
            connection_mode: ConnectionMode::Auto,
            quote_asset: "USDT".to_string(),
            order_cache: Mutex::new(BinanceOrderCache::new()),
            sent_client_order_ids: Mutex::new(HashSet::new()),
            sequence_check: Mutex::new(()),
            pairs_by_id: Mutex::new(HashMap::new()),
            last_account_poll: Mutex::new(None),
            last_orders_poll: Mutex::new(None),
            position_cache: Mutex::new(Vec::new()),
            audit_log_path: None,
            sequence_number: None,
            reconciliation_blocked: false,
        }
    }

    /// Set the quote asset (default "USDT").
    pub fn with_quote_asset(mut self, quote: &str) -> Self {
        self.quote_asset = quote.to_string();
        self
    }

    /// Set the audit log path for idempotency tracking.
    pub fn with_audit_log_path(mut self, path: PathBuf) -> Self {
        self.audit_log_path = Some(path);
        self
    }

    /// Set the sequence number for client order ID generation and audit logging.
    pub fn with_sequence_number(mut self, seq: u64) -> Self {
        self.sequence_number = Some(seq);
        self
    }

    /// Set the connection mode used by Binance state synchronization.
    pub fn with_connection_mode(mut self, mode: ConnectionMode) -> Self {
        self.connection_mode = mode;
        self
    }

    /// Current connection mode.
    pub fn connection_mode(&self) -> ConnectionMode {
        self.connection_mode
    }

    /// Switch to REST polling mode.
    pub fn switch_to_rest_mode(&mut self) {
        if self.connection_mode != ConnectionMode::Rest {
            log::info!(
                "switching Binance connection mode from {:?} to Rest",
                self.connection_mode
            );
        }
        self.connection_mode = ConnectionMode::Rest;
    }

    /// Switch to WebSocket mode.
    ///
    /// Automatic fallback from WebSocket error handling is intentionally left for
    /// a later phase; this phase only exposes manual transitions and REST polling.
    pub fn switch_to_websocket_mode(&mut self) {
        if self.connection_mode != ConnectionMode::WebSocket {
            log::info!(
                "switching Binance connection mode from {:?} to WebSocket",
                self.connection_mode
            );
        }
        self.connection_mode = ConnectionMode::WebSocket;
    }

    /// Return true when the REST polling interval has elapsed.
    pub fn should_poll(&self, last_poll: Option<SystemTime>) -> bool {
        let Some(last_poll) = last_poll else {
            return true;
        };

        last_poll
            .elapsed()
            .map(|elapsed| elapsed >= Duration::from_millis(POLLING_INTERVAL_MS))
            .unwrap_or(true)
    }

    /// Last account poll timestamp, exposed for fallback tests and diagnostics.
    pub fn last_account_poll(&self) -> Option<SystemTime> {
        *locked(&self.last_account_poll)
    }

    /// Last open-orders poll timestamp, exposed for fallback tests and diagnostics.
    pub fn last_orders_poll(&self) -> Option<SystemTime> {
        *locked(&self.last_orders_poll)
    }

    /// Set the account poll timestamp for deterministic interval tests.
    pub fn set_last_account_poll(&self, timestamp: Option<SystemTime>) {
        *locked(&self.last_account_poll) = timestamp;
    }

    /// Set the orders poll timestamp for deterministic interval tests.
    pub fn set_last_orders_poll(&self, timestamp: Option<SystemTime>) {
        *locked(&self.last_orders_poll) = timestamp;
    }

    /// Snapshot of positions derived from the most recent REST account poll.
    pub fn cached_positions(&self) -> Vec<Position> {
        locked(&self.position_cache).clone()
    }

    /// Convert a nanobook Symbol to a Binance trading pair string.
    fn to_binance_symbol(&self, symbol: &Symbol) -> String {
        format!("{}{}", symbol.as_str(), self.quote_asset)
    }

    /// Base asset of a Binance trading pair ("BTCUSDT" gives "BTC"), or `None`
    /// for a pair with another quote asset or when `Symbol` cannot hold it.
    fn base_symbol_of(&self, pair: &str) -> Option<Symbol> {
        Symbol::try_new(pair.strip_suffix(&self.quote_asset)?)
    }

    fn note_pair(&self, id: OrderId, pair: &str) {
        // The map stays usable after a panic in another thread.
        locked(&self.pairs_by_id)
            .entry(id)
            .or_default()
            .insert(pair.to_string());
    }

    /// Trading pair of an order. Binance needs it with every order id.
    ///
    /// Reads the open orders when this handle never saw the order. An id that
    /// exists in more than one pair is refused: a guess could cancel the wrong
    /// order. An id that was seen in one pair counts as an order of that pair;
    /// [`cancel_order_in`](Self::cancel_order_in) is for ids from elsewhere.
    fn pair_of(&self, id: OrderId) -> Result<String, BrokerError> {
        let mut pairs = locked(&self.pairs_by_id)
            .get(&id)
            .cloned()
            .unwrap_or_default();
        pairs.extend(
            locked(&self.order_cache)
                .all()
                .filter(|(cached, _)| *cached == id)
                .map(|(_, order)| self.to_binance_symbol(&order.symbol)),
        );
        if pairs.is_empty() {
            let client = self.client.as_ref().ok_or_else(|| {
                BrokerError::Order(format!(
                    "the symbol of order {} is unknown and the broker is not connected",
                    id.0
                ))
            })?;
            for order in client.open_orders()? {
                if order.order_id == id.0 {
                    self.note_pair(id, &order.symbol);
                    pairs.insert(order.symbol);
                }
            }
        }
        if pairs.len() > 1 {
            return Err(BrokerError::Order(format!(
                "order id {} exists in {pairs:?}: name the symbol with cancel_order_in or find_order",
                id.0
            )));
        }
        pairs.pop_first().ok_or_else(|| {
            BrokerError::Order(format!(
                "order {} is not open at Binance and was not sent by this handle",
                id.0
            ))
        })
    }

    /// Cancel an order of one symbol.
    ///
    /// Binance order ids are unique within a trading pair only. Use this when
    /// [`cancel_order`](Broker::cancel_order) reports that an id exists in more
    /// than one pair, and for an id that this handle did not send or list.
    pub fn cancel_order_in(&self, symbol: &Symbol, id: OrderId) -> Result<(), BrokerError> {
        let pair = self.to_binance_symbol(symbol);
        let client = self.require_client()?;
        // Also when the cancel fails: a later `cancel_order` with this id must
        // not take the order of another pair.
        self.note_pair(id, &pair);
        client.cancel_order(&pair, id.0)
    }

    fn status_from_response(
        &self,
        response: &types::OrderResponse,
    ) -> Result<BrokerOrderStatus, BrokerError> {
        let (filled_quantity, remaining_quantity) =
            whole_quantities(&response.orig_qty, &response.executed_qty)?;
        let executed = parse_f64(&response.executed_qty, "binance order.executedQty")?;
        let avg_price = if executed > 0.0 {
            let field = "binance order.cummulativeQuoteQty";
            let amount = parse_f64(&response.cummulative_quote_qty, field)?;
            if !amount.is_finite() {
                return Err(BrokerError::NonFiniteValue {
                    field,
                    value: amount,
                });
            }
            // Binance sends a negative value when the amount is not available.
            amount.max(0.0) / executed
        } else {
            0.0
        };
        let id = OrderId(response.order_id);
        let status = order_state_from_binance(&response.status);
        require_whole_fill(status, &response.executed_qty)?;
        self.note_pair(id, &response.symbol);
        let symbol = self.base_symbol_of(&response.symbol);
        if let Some(symbol) = symbol {
            locked(&self.order_cache).set_status(id, symbol, status);
        }
        Ok(BrokerOrderStatus {
            id,
            symbol,
            status,
            filled_quantity,
            remaining_quantity,
            avg_fill_price_cents: f64_cents_checked(avg_price, "binance order average price")?,
            client_order_id: client_id_of(&response.client_order_id),
        })
    }

    fn require_client(&self) -> Result<&BinanceClient, BrokerError> {
        self.client.as_ref().ok_or(BrokerError::NotConnected)
    }

    /// Parse a decimal string to cents (e.g., "185.50" → 18550).
    ///
    /// Text that is not a number, a non-finite value and an overflow are errors.
    fn parse_price_cents(s: &str, field: &'static str) -> Result<i64, BrokerError> {
        let val = parse_f64(s, field)?;
        f64_cents_checked(val, field)
    }

    pub fn cache_order(
        &self,
        order_id: OrderId,
        symbol: Symbol,
        quantity: i64,
        side: BrokerSide,
        client_order_id: Option<String>,
    ) {
        self.cache_order_in_state(
            order_id,
            symbol,
            quantity,
            side,
            OrderState::Submitted,
            client_order_id,
        );
    }

    fn cache_order_in_state(
        &self,
        order_id: OrderId,
        symbol: Symbol,
        quantity: i64,
        side: BrokerSide,
        status: OrderState,
        client_order_id: Option<String>,
    ) {
        let mut cache = locked(&self.order_cache);
        cache.insert(
            order_id,
            CachedOrder {
                symbol,
                quantity,
                side,
                status,
                binance_order_id: order_id.0.to_string(),
                client_order_id,
                submitted_at: OffsetDateTime::now_utc(),
            },
        );
    }

    /// Record the state of a cached order.
    ///
    /// Binance numbers the orders of each pair separately, so the id alone can
    /// mean an order of another symbol.
    pub fn update_cached_order_status(
        &self,
        order_id: OrderId,
        symbol: Symbol,
        status: OrderState,
    ) {
        locked(&self.order_cache).set_status(order_id, symbol, status);
    }

    /// The newest cached order with this id. Its `symbol` tells the pair: an
    /// order of another pair can have the same id.
    pub fn get_cached_order(&self, order_id: OrderId) -> Option<CachedOrder> {
        let cache = locked(&self.order_cache);
        cache.orders.get(&order_id).cloned()
    }

    pub fn clear_cache(&self) {
        let mut cache = locked(&self.order_cache);
        *cache = BinanceOrderCache::new();
    }

    /// Poll account info through REST and refresh local account-derived state.
    pub fn poll_account_info(&self) -> Result<(), BrokerError> {
        let last_poll = self.last_account_poll();
        if !self.should_poll(last_poll) {
            return Ok(());
        }

        let info = self.require_client()?.account_info()?;
        self.update_state_from_account_info(&info)?;
        *locked(&self.last_account_poll) = Some(SystemTime::now());
        Ok(())
    }

    /// Poll open orders through REST (`GET /api/v3/openOrders`) and refresh the
    /// local order cache.
    pub fn poll_open_orders(&self) -> Result<(), BrokerError> {
        let last_poll = self.last_orders_poll();
        if !self.should_poll(last_poll) {
            return Ok(());
        }

        let open_orders = self.require_client()?.open_orders()?;
        self.update_order_cache_from_open_orders(&open_orders)?;
        *locked(&self.last_orders_poll) = Some(SystemTime::now());
        Ok(())
    }

    /// Apply a REST account-info snapshot to the local position cache.
    ///
    /// The order cache is not touched: `GET /api/v3/account` does not list open
    /// orders. Use [`update_order_cache_from_open_orders`](Self::update_order_cache_from_open_orders).
    pub fn update_state_from_account_info(
        &self,
        info: &types::AccountInfo,
    ) -> Result<(), BrokerError> {
        let positions = positions_from_balances(info)?;
        *locked(&self.position_cache) = positions;
        Ok(())
    }

    /// Replace the local order cache with a snapshot of the open orders
    /// (`BinanceClient::open_orders`).
    ///
    /// An order that the snapshot lists no more can be filled, cancelled or
    /// unknown to Binance. [`reconcile_state`](Self::reconcile_state) still
    /// checks it.
    ///
    /// # Errors
    ///
    /// Returns an error, and keeps the old cache, when an order cannot be read.
    pub fn update_order_cache_from_open_orders(
        &self,
        open_orders: &[types::OrderInfo],
    ) -> Result<(), BrokerError> {
        let mut snapshot = BinanceOrderCache::new();
        for order in open_orders {
            let Some(symbol) = self.base_symbol_of(&order.symbol) else {
                continue;
            };
            let side = match order.side.as_str() {
                "SELL" => BrokerSide::Sell,
                _ => BrokerSide::Buy,
            };
            let status = order_state_from_binance(&order.status);
            let (_, quantity) = whole_quantities(&order.orig_qty, "0")?;
            self.note_pair(OrderId(order.order_id), &order.symbol);
            let earlier = snapshot.orders.insert(
                OrderId(order.order_id),
                CachedOrder {
                    symbol,
                    quantity: i64::try_from(quantity)
                        .map_err(|_| BrokerError::Order("order quantity exceeds i64".into()))?,
                    side,
                    status,
                    binance_order_id: order.order_id.to_string(),
                    client_order_id: client_id_of(&order.client_order_id),
                    submitted_at: OffsetDateTime::now_utc(),
                },
            );
            if let Some(earlier) = earlier {
                return Err(BrokerError::Order(format!(
                    "order id {} is open in {} and in {symbol}: the cache cannot hold both",
                    order.order_id, earlier.symbol
                )));
            }
        }
        locked(&self.order_cache).replace_with(snapshot);
        Ok(())
    }

    pub fn load_cache_from_disk(&self, path: &Path) -> Result<(), BrokerError> {
        let loaded = BinanceOrderCache::load_from_disk(path)?;
        // A poll replaces the cache. What was sent and where must stay known.
        for (order_id, order) in loaded.all() {
            self.note_pair(order_id, &self.to_binance_symbol(&order.symbol));
            if let Some(client_order_id) = &order.client_order_id {
                self.sent_ids().insert(client_order_id.clone());
            }
        }
        let mut cache = locked(&self.order_cache);
        *cache = loaded;
        Ok(())
    }

    pub fn save_cache_to_disk(&self, path: &Path) -> Result<(), BrokerError> {
        let cache = locked(&self.order_cache);
        cache.save_to_disk(path)
    }

    /// Generate a unique client order ID for idempotency.
    ///
    /// Format: "nanobook-{short_uuid}-{sequence_number}"
    /// The UUID ensures uniqueness across runs, and the sequence number
    /// provides traceability for ordering operations.
    /// Uses first 16 hex characters of UUID (without hyphens) to fit within 36-character limit.
    pub fn generate_client_order_id(&self, sequence_number: u64) -> String {
        let uuid = Uuid::new_v4();
        let short_uuid = uuid
            .to_string()
            .chars()
            .filter(|c| *c != '-')
            .take(16)
            .collect::<String>();
        format!("nanobook-{}-{}", short_uuid, sequence_number)
    }

    /// The set stays usable after a panic in another thread.
    fn sent_ids(&self) -> MutexGuard<'_, HashSet<String>> {
        locked(&self.sent_client_order_ids)
    }

    /// Check if a client order ID already exists in the order cache.
    ///
    /// Returns true if a duplicate is found, false otherwise.
    pub fn check_duplicate_client_order_id(&self, client_order_id: &str) -> bool {
        // The order cache can be replaced by a poll; this set only grows.
        if self.sent_ids().contains(client_order_id) {
            return true;
        }
        let cache = locked(&self.order_cache);
        cache
            .all()
            .any(|(_, order)| order.client_order_id.as_deref() == Some(client_order_id))
    }

    /// Check if reconciliation is currently blocked.
    pub fn is_reconciliation_blocked(&self) -> bool {
        self.reconciliation_blocked
    }

    /// Block reconciliation (e.g., after detecting critical discrepancies).
    pub fn block_reconciliation(&mut self) {
        self.reconciliation_blocked = true;
    }

    /// Unblock reconciliation (after manual review and resolution).
    pub fn unblock_reconciliation(&mut self) {
        self.reconciliation_blocked = false;
    }

    /// Reconcile local state with Binance account state.
    ///
    /// Queries the open orders from Binance (`GET /api/v3/openOrders`) and compares against local order cache
    /// to detect discrepancies such as orphan orders, missing orders, and position mismatches.
    ///
    /// # Returns
    /// * `Ok(DiscrepancyReport)` - Report of any discrepancies found
    /// * `Err(BrokerError)` - If query fails or not connected
    pub fn reconcile_state(&mut self) -> Result<DiscrepancyReport, BrokerError> {
        let client = self.require_client()?;
        let open_orders = client.open_orders()?;

        let mut discrepancies = Vec::new();

        // Get cached orders as a cloned vector
        let cached_orders: Vec<(OrderId, CachedOrder)> = {
            let cache = locked(&self.order_cache);
            cache.all().map(|(id, order)| (id, order.clone())).collect()
        };

        // The id alone can belong to an order of another pair.
        let same = |broker_order: &types::OrderInfo, id: &OrderId, cached: &CachedOrder| {
            broker_order.order_id == id.0
                && broker_order.symbol == self.to_binance_symbol(&cached.symbol)
        };

        // Check for orphan orders (orders on broker but not in cache)
        for broker_order in &open_orders {
            let order_id = OrderId(broker_order.order_id);
            self.note_pair(order_id, &broker_order.symbol);
            let found = cached_orders
                .iter()
                .any(|(id, cached)| same(broker_order, id, cached));
            if !found {
                discrepancies.push(Discrepancy::OrphanOrder {
                    order_id,
                    pair: broker_order.symbol.clone(),
                });
            }
        }

        // Check for missing orders (orders in cache but not on broker)
        for (order_id, cached_order) in &cached_orders {
            let found = open_orders
                .iter()
                .any(|broker_order| same(broker_order, order_id, cached_order));
            let live = cached_order.status.is_live();
            // An order that filled or was cancelled since is not missing.
            let finished = || {
                client
                    .order_status(&self.to_binance_symbol(&cached_order.symbol), order_id.0)
                    .is_ok_and(|order| {
                        let status = order_state_from_binance(&order.status);
                        locked(&self.order_cache).set_status(
                            *order_id,
                            cached_order.symbol,
                            status,
                        );
                        client::is_final(&order.status)
                    })
            };
            if !found && live && !finished() {
                discrepancies.push(Discrepancy::MissingOrder {
                    order_id: *order_id,
                    pair: self.to_binance_symbol(&cached_order.symbol),
                });
            }
        }

        // Check for order status mismatches
        for broker_order in &open_orders {
            let order_id = OrderId(broker_order.order_id);
            if let Some((_, cached_order)) = cached_orders
                .iter()
                .find(|(id, cached)| same(broker_order, id, cached))
            {
                let broker_status = order_state_from_binance(&broker_order.status);
                if cached_order.status != broker_status {
                    discrepancies.push(Discrepancy::OrderStatusMismatch {
                        order_id,
                        pair: broker_order.symbol.clone(),
                        local_status: format!("{:?}", cached_order.status),
                        broker_status,
                    });
                }
            }
        }

        let has_critical_issues = !discrepancies.is_empty();

        // Block reconciliation if critical issues found
        if has_critical_issues {
            self.reconciliation_blocked = true;
        }

        Ok(DiscrepancyReport {
            discrepancies,
            has_critical_issues,
        })
    }

    /// Submit an order with optional sequence number for client order ID generation.
    ///
    /// If `sequence_number` is Some, a client order ID will be generated using
    /// `generate_client_order_id()`. If the order already has a `client_order_id`
    /// set, that will be used instead. Duplicate detection is performed before
    /// submission to prevent duplicate orders.
    ///
    /// A sequence number that was used before is refused only with an audit log
    /// ([`with_audit_log_path`](Self::with_audit_log_path)). Without one, only the
    /// client order id counts, and an order without one gets a new id at each
    /// call.
    pub fn submit_order_with_sequence(
        &self,
        order: &BrokerOrder,
        sequence_number: Option<u64>,
    ) -> Result<OrderId, BrokerError> {
        // Determine the client order ID to use
        let client_order_id = if let Some(existing_cid) = &order.client_order_id {
            Some(existing_cid.clone())
        } else if let Some(seq) = sequence_number {
            let cid_str = self.generate_client_order_id(seq);
            Some(ClientOrderId::new(cid_str)?)
        } else {
            None
        };

        // Two threads with one sequence number: the second must see the intent
        // that the first one writes below.
        let sequence_check = locked(&self.sequence_check);

        // Check for duplicate in audit log if enabled
        if let (Some(audit_path), Some(seq)) = (&self.audit_log_path, sequence_number)
            && check_audit_log_for_sequence(audit_path, seq)
                .map_err(|e| BrokerError::Other(format!("cannot read the audit log: {e}")))?
        {
            let cid_str = client_order_id.as_ref().map(|c| c.as_str()).unwrap_or("");
            log_idempotency_rejection(
                audit_path,
                order.symbol,
                seq,
                cid_str,
                "duplicate sequence number in audit log",
            );
            return Err(BrokerError::DuplicateOrder {
                client_order_id: cid_str.to_string(),
            });
        }

        // Check for duplicate if we have a client order ID
        if let Some(ref cid) = client_order_id
            && self.check_duplicate_client_order_id(cid.as_str())
        {
            // Log idempotency rejection if audit log is enabled
            if let Some(ref audit_path) = self.audit_log_path
                && let Some(seq) = sequence_number
            {
                log_idempotency_rejection(
                    audit_path,
                    order.symbol,
                    seq,
                    cid.as_str(),
                    "duplicate client order ID in cache",
                );
            }
            return Err(BrokerError::DuplicateOrder {
                client_order_id: cid.as_str().to_string(),
            });
        }

        // Create a modified order with the client order ID
        let order_with_cid = BrokerOrder {
            client_order_id,
            ..order.clone()
        };

        let audit = self.audit_log_path.as_ref().zip(sequence_number);
        let cid_str = order_with_cid
            .client_order_id
            .as_ref()
            .map_or("", ClientOrderId::as_str);
        if let Some((path, seq)) = audit {
            log_order_intent(path, order.symbol, seq, cid_str)
                .map_err(|e| BrokerError::Other(format!("cannot write the audit log: {e}")))?;
        }
        drop(sequence_check);

        // Call the trait implementation
        let order_id = self.submit_order(&order_with_cid).inspect_err(|e| {
            // An order that may be live keeps its sequence number. "Duplicate"
            // means that an open order has this client order id already.
            if let Some((path, seq)) = audit
                && !e.order_may_be_live()
                && !matches!(e, BrokerError::DuplicateOrder { .. })
            {
                log_order_failed(path, seq, cid_str, &e.to_string());
            }
        })?;

        // Log order submission to audit log if enabled
        if let (Some(audit_path), Some(seq), Some(cid)) = (
            &self.audit_log_path,
            sequence_number,
            &order_with_cid.client_order_id,
        ) {
            log_order_submitted(audit_path, order_id, order.symbol, seq, cid.as_str());
        }

        Ok(order_id)
    }
}

impl Broker for BinanceBroker {
    fn connect(&mut self) -> Result<(), BrokerError> {
        let client = BinanceClient::new(&self.api_key, &self.secret_key, self.testnet)?;
        client.ping()?;
        self.client = Some(client);
        Ok(())
    }

    fn disconnect(&mut self) -> Result<(), BrokerError> {
        self.client = None;
        Ok(())
    }

    fn positions(&self) -> Result<Vec<Position>, BrokerError> {
        positions_from_balances(&self.require_client()?.account_info()?)
    }

    fn account(&self) -> Result<Account, BrokerError> {
        let client = self.require_client()?;
        let info = client.account_info()?;

        // Only the quote asset counts: a rough estimate of the equity.
        let mut free = 0.0;
        let mut locked = 0.0;
        for b in info.balances.iter().filter(|b| b.asset == self.quote_asset) {
            free += parse_f64(&b.free, "binance balance.free")?;
            locked += parse_f64(&b.locked, "binance balance.locked")?;
        }
        let equity_cents = f64_cents_checked(free + locked, "binance equity")?;

        Ok(Account {
            equity_cents,
            // Funds locked in open orders cannot pay for another order.
            buying_power_cents: f64_cents_checked(free, "binance free balance")?,
            cash_cents: equity_cents,
            gross_position_value_cents: 0,
        })
    }

    fn submit_order(&self, order: &BrokerOrder) -> Result<OrderId, BrokerError> {
        if self.reconciliation_blocked {
            return Err(BrokerError::Order(
                "Reconciliation blocked - manual review required".to_string(),
            ));
        }
        order.require_positive()?;
        let client = self.require_client()?;
        let binance_sym = self.to_binance_symbol(&order.symbol);
        let side = match order.side {
            BrokerSide::Buy => "BUY",
            BrokerSide::Sell => "SELL",
        };

        let (order_type, price, tif) = match order.order_type {
            BrokerOrderType::Market => ("MARKET", None, None),
            BrokerOrderType::Limit(p) => {
                let price_str = format!("{:.2}", p.0 as f64 / 100.0);
                ("LIMIT", Some(price_str), Some("GTC"))
            }
            BrokerOrderType::Stop(_) => {
                return Err(BrokerError::Order(
                    "Stop orders not yet supported for Binance".into(),
                ));
            }
            BrokerOrderType::StopLimit { .. } => {
                return Err(BrokerError::Order(
                    "Stop-limit orders not yet supported for Binance".into(),
                ));
            }
        };

        let quantity = i64::try_from(order.quantity)
            .map_err(|_| BrokerError::Order("order quantity exceeds i64".into()))?;
        let qty_str = quantity.to_string();

        // Without a client order id, an order without an answer cannot be found.
        let client_order_id = match &order.client_order_id {
            Some(cid) => cid.as_str().to_string(),
            None => self.generate_client_order_id(0),
        };
        // Take the id before the send, so that two threads cannot both send it.
        if self.check_duplicate_client_order_id(&client_order_id)
            || !self.sent_ids().insert(client_order_id.clone())
        {
            return Err(BrokerError::DuplicateOrder { client_order_id });
        }

        // Binance accepts an id again after its order ended. The clock of the
        // exchange tells such an older order apart if this one gets no answer.
        let before_send = client.server_time_ms().inspect_err(|_| {
            self.sent_ids().remove(&client_order_id);
        })?;
        let sent = client.submit_order(
            &binance_sym,
            side,
            order_type,
            &qty_str,
            price.as_deref(),
            tif,
            Some(&client_order_id),
        );
        // "Duplicate" means that an open order has this id already.
        if let Err(e) = &sent
            && !e.order_may_be_live()
            && !matches!(e, BrokerError::DuplicateOrder { .. })
        {
            self.sent_ids().remove(&client_order_id);
        }
        let resp = match sent {
            // Ask for the order. "Not found" is no proof: it can still arrive.
            // An order from before the send is no proof either.
            Err(BrokerError::OrderUnconfirmed { reason, .. }) => {
                match client.order_by_client_id(&binance_sym, &client_order_id) {
                    Ok(Some(found)) if found.time.is_some_and(|time| time > before_send) => found,
                    Ok(_) | Err(_) => {
                        return Err(BrokerError::OrderUnconfirmed {
                            order_id: None,
                            filled_quantity: 0,
                            reason: format!("client order id {client_order_id}: {reason}"),
                        });
                    }
                }
            }
            other => other?,
        };

        let order_id = OrderId(resp.order_id);
        self.note_pair(order_id, &binance_sym);
        self.cache_order_in_state(
            order_id,
            order.symbol,
            quantity,
            order.side,
            order_state_from_binance(&resp.status),
            Some(client_order_id),
        );

        Ok(order_id)
    }

    fn order_status(&self, id: OrderId) -> Result<BrokerOrderStatus, BrokerError> {
        let pair = self.pair_of(id)?;
        let response = self.require_client()?.order_status(&pair, id.0)?;
        self.status_from_response(&response)
    }

    fn open_orders(&self) -> Result<Vec<BrokerOrderStatus>, BrokerError> {
        self.require_client()?
            .open_orders()?
            .iter()
            .map(|order| {
                self.note_pair(OrderId(order.order_id), &order.symbol);
                let (filled_quantity, remaining_quantity) =
                    whole_quantities(&order.orig_qty, &order.executed_qty)?;
                Ok(BrokerOrderStatus {
                    id: OrderId(order.order_id),
                    symbol: self.base_symbol_of(&order.symbol),
                    status: order_state_from_binance(&order.status),
                    filled_quantity,
                    remaining_quantity,
                    // openOrders reports no average price.
                    avg_fill_price_cents: 0,
                    client_order_id: client_id_of(&order.client_order_id),
                })
            })
            .collect()
    }

    /// Binance lists the orders of the account, whoever sent them.
    fn all_open_orders(&self) -> Result<Vec<BrokerOrderStatus>, BrokerError> {
        self.open_orders()
    }

    fn cancel_order(&self, id: OrderId) -> Result<(), BrokerError> {
        let pair = self.pair_of(id)?;
        self.require_client()?.cancel_order(&pair, id.0)?;
        // The order may have filled instead: ask on the next status request.
        Ok(())
    }

    fn find_order(
        &self,
        symbol: &Symbol,
        client_order_id: &str,
    ) -> Result<Option<BrokerOrderStatus>, BrokerError> {
        self.require_client()?
            .order_by_client_id(&self.to_binance_symbol(symbol), client_order_id)?
            .map(|response| self.status_from_response(&response))
            .transpose()
    }

    fn quote(&self, symbol: &Symbol) -> Result<Quote, BrokerError> {
        let client = self.require_client()?;
        let binance_sym = self.to_binance_symbol(symbol);
        let ticker = client.book_ticker(&binance_sym)?;

        let bid = Self::parse_price_cents(&ticker.bid_price, "binance bid")?;
        let ask = Self::parse_price_cents(&ticker.ask_price, "binance ask")?;
        if bid <= 0 || ask <= 0 {
            // Prices below half a cent round to zero and cannot be used here.
            return Err(BrokerError::Other(format!(
                "no usable quote for {binance_sym}: bid {}, ask {}",
                ticker.bid_price, ticker.ask_price
            )));
        }
        let last = (bid + ask) / 2; // Binance bookTicker doesn't have last; use mid

        Ok(Quote {
            symbol: *symbol,
            bid_cents: bid,
            ask_cents: ask,
            last_cents: last,
            volume: 0,
            timestamp: std::time::SystemTime::now(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::Arc;
    use std::thread;

    fn read_request(stream: &mut TcpStream) -> String {
        let mut data = Vec::new();
        let mut buf = [0u8; 1024];
        loop {
            let n = stream.read(&mut buf).unwrap_or(0);
            if n == 0 {
                break;
            }
            data.extend_from_slice(&buf[..n]);
            if let Some(pos) = data.windows(4).position(|w| w == b"\r\n\r\n") {
                let head = String::from_utf8_lossy(&data[..pos]).to_lowercase();
                let body_len = head
                    .lines()
                    .find_map(|line| line.strip_prefix("content-length:"))
                    .and_then(|v| v.trim().parse::<usize>().ok())
                    .unwrap_or(0);
                if data.len() >= pos + 4 + body_len {
                    break;
                }
            }
        }
        String::from_utf8_lossy(&data).into_owned()
    }

    /// Loopback HTTP server: answers one connection per entry of `bodies`, in
    /// order, with HTTP 200 and that JSON body. Returns the base URL and the
    /// raw requests seen so far.
    fn serve(bodies: Vec<String>) -> (String, Arc<Mutex<Vec<String>>>) {
        serve_with(bodies.into_iter().map(|body| (200, body)).collect())
    }

    /// Like `serve`, with a status per answer. Status 0 closes the connection
    /// after the request, without an answer.
    fn serve_with(answers: Vec<(u16, String)>) -> (String, Arc<Mutex<Vec<String>>>) {
        let time = format!(r#"{{"serverTime":{EXCHANGE_TIME}}}"#);
        serve_exchange((200, time), answers)
    }

    /// What the clock of the test exchange shows. It is far from the clock of
    /// this computer, so a test that mixes the two fails.
    const EXCHANGE_TIME: u64 = 1_750_000_000_000;

    /// Like `serve_with`. Requests for the time get `time`, use up none of
    /// `answers`, and are not among the requests seen.
    fn serve_exchange(
        time: (u16, String),
        answers: Vec<(u16, String)>,
    ) -> (String, Arc<Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&seen);
        thread::spawn(move || {
            let mut answers = answers.into_iter().peekable();
            while answers.peek().is_some() {
                let Ok((mut stream, _)) = listener.accept() else {
                    return;
                };
                let request = read_request(&mut stream);
                let (status, body) = if request.starts_with("GET /api/v3/time ") {
                    time.clone()
                } else {
                    log.lock().unwrap().push(request);
                    answers.next().unwrap()
                };
                if status == 0 {
                    continue;
                }
                let reply = format!(
                    "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(reply.as_bytes());
            }
        });
        (base_url, seen)
    }

    fn connected_to(base_url: &str) -> BinanceBroker {
        let mut broker = BinanceBroker::new("key", "secret", true);
        broker.client = Some(BinanceClient::with_base_url(base_url));
        broker
    }

    fn open_order_json(order_id: u64, status: &str) -> String {
        format!(
            r#"{{"symbol":"BTCUSDT","orderId":{order_id},"status":"{status}","side":"BUY","origQty":"1","executedQty":"0"}}"#
        )
    }

    /// Body of `GET /api/v3/account`: Binance returns no open orders there.
    fn account_json(balances: &str) -> String {
        format!(r#"{{"balances":[{balances}],"canTrade":true}}"#)
    }

    /// Body of `GET /api/v3/openOrders`: a bare JSON array.
    fn open_orders_json(open_orders: &[String]) -> String {
        format!("[{}]", open_orders.join(","))
    }

    fn cache(broker: &BinanceBroker, id: u64, status: OrderState) {
        broker.cache_order(OrderId(id), Symbol::new("BTC"), 1, BrokerSide::Buy, None);
        broker.update_cached_order_status(OrderId(id), Symbol::new("BTC"), status);
    }

    // ---- symbol and price helpers --------------------------------------

    #[test]
    fn to_binance_symbol_appends_the_quote_asset() {
        let broker = BinanceBroker::new("key", "secret", true);
        assert_eq!(broker.to_binance_symbol(&Symbol::new("BTC")), "BTCUSDT");

        let broker = broker.with_quote_asset("EUR");
        assert_eq!(broker.to_binance_symbol(&Symbol::new("BTC")), "BTCEUR");
    }

    #[test]
    fn parse_price_cents_rounds_to_the_nearest_cent() {
        assert_eq!(
            BinanceBroker::parse_price_cents("185.50", "binance bid").unwrap(),
            18_550
        );
        // 0.126 dollars = 12.6 cents
        assert_eq!(
            BinanceBroker::parse_price_cents("0.126", "binance bid").unwrap(),
            13
        );
    }

    // ---- quote ---------------------------------------------------------

    #[test]
    fn quote_prices_bid_ask_and_mid_in_cents() {
        let (url, seen) = serve(vec![
            r#"{"symbol":"BTCUSDT","bidPrice":"184.95","bidQty":"1","askPrice":"185.05","askQty":"2"}"#
                .to_string(),
        ]);
        let broker = connected_to(&url);

        let quote = broker.quote(&Symbol::new("BTC")).unwrap();

        assert_eq!(quote.symbol, Symbol::new("BTC"));
        assert_eq!(quote.bid_cents, 18_495);
        assert_eq!(quote.ask_cents, 18_505);
        assert_eq!(quote.last_cents, 18_500);
        let requests = seen.lock().unwrap();
        assert!(
            requests[0].starts_with("GET /api/v3/ticker/bookTicker?symbol=BTCUSDT "),
            "got {}",
            requests[0]
        );
    }

    // ---- positions and account -----------------------------------------

    const BALANCES: &str = r#"{"asset":"BTC","free":"1.00000000","locked":"0.50000000"},{"asset":"ETH","free":"0","locked":"0"},{"asset":"USDT","free":"100.00","locked":"25.50"}"#;

    #[test]
    fn positions_sum_free_and_locked_and_skip_empty_balances() {
        let (url, _) = serve(vec![account_json(BALANCES)]);
        let broker = connected_to(&url);

        let positions = broker.positions().unwrap();

        let rows: Vec<(String, i64)> = positions
            .iter()
            .map(|p| (p.symbol.as_str().to_string(), p.quantity))
            .collect();
        assert_eq!(
            rows,
            vec![
                ("BTC".to_string(), 150_000_000),
                ("USDT".to_string(), 12_550_000_000),
            ]
        );
    }

    #[test]
    fn account_equity_is_the_quote_asset_balance_in_cents() {
        let (url, _) = serve(vec![account_json(BALANCES)]);
        let broker = connected_to(&url);

        let account = broker.account().unwrap();

        // USDT free 100.00 + locked 25.50; BTC and ETH are not counted.
        assert_eq!(account.equity_cents, 12_550);
        assert_eq!(account.cash_cents, 12_550);
        // Locked funds already belong to an open order.
        assert_eq!(account.buying_power_cents, 10_000);
        assert_eq!(account.gross_position_value_cents, 0);
    }

    // ---- reconcile_state -----------------------------------------------

    #[test]
    fn reconcile_state_reports_nothing_when_cache_and_broker_agree() {
        let (url, seen) = serve(vec![open_orders_json(&[
            open_order_json(1, "NEW"),
            open_order_json(2, "FILLED"),
        ])]);
        let mut broker = connected_to(&url);
        cache(&broker, 1, OrderState::Submitted);
        cache(&broker, 2, OrderState::Filled);

        let report = broker.reconcile_state().unwrap();

        // Binance lists open orders at /openOrders, not in the /account reply.
        let requests = seen.lock().unwrap();
        assert!(
            requests[0].starts_with("GET /api/v3/openOrders?"),
            "got {}",
            requests[0]
        );
        assert!(
            report.discrepancies.is_empty(),
            "{:?}",
            report.discrepancies
        );
        assert!(!report.has_critical_issues);
        assert!(!broker.is_reconciliation_blocked());
    }

    #[test]
    fn reconcile_state_reports_a_broker_order_missing_from_the_cache_as_orphan() {
        let (url, _) = serve(vec![open_orders_json(&[
            open_order_json(1, "NEW"),
            open_order_json(9, "NEW"),
        ])]);
        let mut broker = connected_to(&url);
        cache(&broker, 1, OrderState::Submitted);
        cache(&broker, 2, OrderState::Filled);

        let report = broker.reconcile_state().unwrap();

        assert_eq!(
            report.discrepancies,
            vec![Discrepancy::OrphanOrder {
                order_id: OrderId(9),
                pair: "BTCUSDT".into(),
            }]
        );
        assert!(report.has_critical_issues);
        assert!(broker.is_reconciliation_blocked());
    }

    #[test]
    fn reconcile_state_reports_a_submitted_cached_order_absent_from_the_broker_as_missing() {
        let (url, _) = serve(vec![open_orders_json(&[open_order_json(1, "NEW")])]);
        let mut broker = connected_to(&url);
        cache(&broker, 1, OrderState::Submitted);
        cache(&broker, 2, OrderState::Filled);
        cache(&broker, 3, OrderState::Submitted);

        let report = broker.reconcile_state().unwrap();

        // Order 2 is already Filled locally, so its absence is expected.
        assert_eq!(
            report.discrepancies,
            vec![Discrepancy::MissingOrder {
                order_id: OrderId(3),
                pair: "BTCUSDT".into(),
            }]
        );
        assert!(report.has_critical_issues);
        assert!(broker.is_reconciliation_blocked());
    }

    #[test]
    fn reconcile_state_maps_every_binance_status_before_comparing() {
        let statuses = [
            "PARTIALLY_FILLED",
            "FILLED",
            "CANCELED",
            "REJECTED",
            "EXPIRED",
        ];
        let open: Vec<String> = statuses
            .iter()
            .zip(11u64..)
            .map(|(status, id)| open_order_json(id, status))
            .collect();
        let (url, _) = serve(vec![open_orders_json(&open)]);
        let mut broker = connected_to(&url);
        for id in 11..=15 {
            cache(&broker, id, OrderState::Submitted);
        }

        let report = broker.reconcile_state().unwrap();

        let expected: Vec<Discrepancy> = [
            OrderState::PartiallyFilled,
            OrderState::Filled,
            OrderState::Cancelled,
            OrderState::Rejected,
            OrderState::Cancelled,
        ]
        .into_iter()
        .zip(11u64..)
        .map(|(broker_status, id)| Discrepancy::OrderStatusMismatch {
            order_id: OrderId(id),
            pair: "BTCUSDT".into(),
            local_status: "Submitted".to_string(),
            broker_status,
        })
        .collect();
        assert_eq!(report.discrepancies, expected);
        assert!(report.has_critical_issues);
    }

    // ---- open orders ---------------------------------------------------

    #[test]
    fn open_orders_reads_the_open_orders_endpoint() {
        let partial = r#"{"symbol":"BTCUSDT","orderId":8,"status":"PARTIALLY_FILLED","side":"SELL","origQty":"5","executedQty":"2"}"#;
        let (url, seen) = serve(vec![open_orders_json(&[
            open_order_json(7, "NEW"),
            partial.to_string(),
        ])]);
        let broker = connected_to(&url);

        let orders = broker.open_orders().unwrap();

        let rows: Vec<(u64, Option<Symbol>, OrderState, u64, u64)> = orders
            .iter()
            .map(|o| {
                (
                    o.id.0,
                    o.symbol,
                    o.status,
                    o.filled_quantity,
                    o.remaining_quantity,
                )
            })
            .collect();
        let btc = Some(Symbol::new("BTC"));
        assert_eq!(
            rows,
            vec![
                (7, btc, OrderState::Submitted, 0, 1),
                (8, btc, OrderState::PartiallyFilled, 2, 3),
            ]
        );
        let requests = seen.lock().unwrap();
        assert!(
            requests[0].starts_with("GET /api/v3/openOrders?"),
            "got {}",
            requests[0]
        );
        assert!(requests[0].contains("signature="), "got {}", requests[0]);
    }

    #[test]
    fn open_orders_is_empty_when_binance_lists_none() {
        let (url, _) = serve(vec![open_orders_json(&[])]);
        let broker = connected_to(&url);

        assert!(broker.open_orders().unwrap().is_empty());
    }

    #[test]
    fn poll_open_orders_refreshes_the_cache_from_the_open_orders_endpoint() {
        let (url, seen) = serve(vec![open_orders_json(&[open_order_json(21, "NEW")])]);
        let broker = connected_to(&url);
        cache(&broker, 5, OrderState::Submitted);

        broker.poll_open_orders().unwrap();

        let cached = broker.get_cached_order(OrderId(21)).unwrap();
        assert_eq!(cached.status, OrderState::Submitted);
        assert_eq!(cached.quantity, 1);
        // The snapshot replaces the cache: order 5 is not open at Binance.
        assert!(broker.get_cached_order(OrderId(5)).is_none());
        assert!(
            seen.lock().unwrap()[0].starts_with("GET /api/v3/openOrders?"),
            "got {}",
            seen.lock().unwrap()[0]
        );
    }

    #[test]
    fn poll_account_info_refreshes_positions_and_leaves_the_order_cache() {
        // /account lists no open orders, so it must not empty the order cache.
        let (url, _) = serve(vec![account_json(BALANCES)]);
        let broker = connected_to(&url);
        cache(&broker, 5, OrderState::Submitted);

        broker.poll_account_info().unwrap();

        assert_eq!(broker.cached_positions().len(), 2);
        assert!(broker.get_cached_order(OrderId(5)).is_some());
    }

    // ---- submit_order_with_sequence ------------------------------------

    #[test]
    fn submit_with_sequence_sends_and_audits_the_generated_client_order_id() {
        let dir = tempfile::TempDir::new().unwrap();
        let audit_path = dir.path().join("audit.jsonl");
        let (url, seen) = serve(vec![
            r#"{"symbol":"BTCUSDT","orderId":77,"status":"NEW","executedQty":"0"}"#.to_string(),
        ]);
        let broker = connected_to(&url).with_audit_log_path(audit_path.clone());
        let order = BrokerOrder {
            symbol: Symbol::new("BTC"),
            side: BrokerSide::Buy,
            quantity: 1,
            order_type: BrokerOrderType::Market,
            client_order_id: None,
        };

        let order_id = broker.submit_order_with_sequence(&order, Some(5)).unwrap();

        assert_eq!(order_id, OrderId(77));
        let request = seen.lock().unwrap()[0].clone();
        let sent = request
            .split("newClientOrderId=")
            .nth(1)
            .expect("request carries newClientOrderId")
            .split('&')
            .next()
            .unwrap()
            .to_string();
        assert!(sent.starts_with("nanobook-"), "got {sent}");
        assert!(sent.ends_with("-5"), "got {sent}");

        let cached = broker.get_cached_order(OrderId(77)).unwrap();
        assert_eq!(cached.client_order_id.as_deref(), Some(sent.as_str()));

        assert!(check_audit_log_for_sequence(&audit_path, 5).unwrap());
        let log = std::fs::read_to_string(&audit_path).unwrap();
        let events: Vec<serde_json::Value> = log
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        // The intent is on disk before the order is sent.
        assert_eq!(events.len(), 2);
        assert_eq!(events[0]["event_type"], "order_intent");
        assert_eq!(events[0]["sequence"], 5);
        assert_eq!(events[0]["client_order_id"], sent.as_str());
        let event = &events[1];
        assert_eq!(event["event_type"], "order_submitted");
        assert_eq!(event["order_id"], 77);
        assert_eq!(event["sequence"], 5);
        assert_eq!(event["client_order_id"], sent.as_str());
    }

    // ---- orders without a clear answer ----------------------------------

    fn buy_one(cid: &str) -> BrokerOrder {
        BrokerOrder {
            symbol: Symbol::new("BTC"),
            side: BrokerSide::Buy,
            quantity: 1,
            order_type: BrokerOrderType::Market,
            client_order_id: Some(ClientOrderId::new(cid).unwrap()),
        }
    }

    fn order_json(id: u64, status: &str, executed: &str) -> String {
        format!(
            r#"{{"symbol":"BTCUSDT","orderId":{id},"clientOrderId":"cid","status":"{status}","origQty":"2.0","executedQty":"{executed}","cummulativeQuoteQty":"101.0"}}"#
        )
    }

    fn api_error(code: i64, msg: &str) -> String {
        format!(r#"{{"code":{code},"msg":"{msg}"}}"#)
    }

    #[test]
    fn an_order_without_an_answer_is_looked_up_not_failed() {
        // By the clock of the exchange, which is far behind ours.
        let created = EXCHANGE_TIME + 1;
        let found = order_json(5, "NEW", "0")
            .replace(r#""status""#, &format!(r#""time":{created},"status""#));
        let (url, seen) = serve_with(vec![(0, String::new()), (200, found)]);
        let broker = connected_to(&url);

        assert_eq!(broker.submit_order(&buy_one("cid")).unwrap(), OrderId(5));

        let requests = seen.lock().unwrap();
        assert!(requests[0].starts_with("POST /api/v3/order "));
        assert!(requests[1].starts_with("GET /api/v3/order?symbol=BTCUSDT&origClientOrderId=cid&"));
    }

    /// Binance accepts a client order id again after its order ended. The answer
    /// to a lookup can then be the earlier order.
    #[test]
    fn an_older_order_does_not_confirm_a_new_one() {
        let without_time = order_json(5, "FILLED", "2.0");
        let created_at =
            |time: u64| without_time.replace(r#""status""#, &format!(r#""time":{time},"status""#));
        let old = created_at(1_700_000_000_000);
        let just_before = created_at(EXCHANGE_TIME - 1);
        let same_millisecond = created_at(EXCHANGE_TIME);
        for found in [old, just_before, same_millisecond, without_time.clone()] {
            let (url, _) = serve_with(vec![(0, String::new()), (200, found.clone())]);
            let broker = connected_to(&url);
            let error = broker.submit_order(&buy_one("cid")).unwrap_err();
            assert!(
                matches!(error, BrokerError::OrderUnconfirmed { order_id: None, .. }),
                "{found}: {error:?}"
            );
            assert!(broker.get_cached_order(OrderId(5)).is_none());
        }
    }

    #[test]
    fn an_order_is_not_sent_without_the_time_of_the_exchange() {
        for (time, is_limit) in [
            ((500, String::new()), false),
            ((200, "not json".to_string()), false),
            ((429, String::new()), true),
        ] {
            let (url, seen) = serve_exchange(time, vec![(200, order_json(5, "NEW", "0"))]);
            let broker = connected_to(&url);
            let error = broker.submit_order(&buy_one("cid")).unwrap_err();
            assert!(!error.order_may_be_live(), "{error:?}");
            assert_eq!(matches!(error, BrokerError::RateLimit), is_limit);
            assert!(seen.lock().unwrap().is_empty());
            // The id is free for the next attempt.
            assert!(!broker.check_duplicate_client_order_id("cid"));
            assert!(broker.sent_ids().is_empty());
        }
    }

    /// A poll that does not list an order keeps it on record until its end is
    /// known. A lookup that names the end is enough.
    #[test]
    fn a_lookup_settles_an_order_that_a_poll_no_longer_listed() {
        let (url, _) = serve_with(vec![
            (200, order_json(3, "FILLED", "2.0")),
            (200, open_orders_json(&[])),
            (503, String::new()),
        ]);
        let mut broker = connected_to(&url);
        cache(&broker, 3, OrderState::Submitted);
        broker.update_order_cache_from_open_orders(&[]).unwrap();
        broker.find_order(&Symbol::new("BTC"), "cid").unwrap();
        assert_eq!(broker.reconcile_state().unwrap().discrepancies, []);
    }

    #[test]
    fn an_order_that_cannot_be_confirmed_may_be_live_and_is_not_sent_again() {
        let unclear = [
            (0, String::new()),
            (503, "unavailable".to_string()),
            (504, api_error(-1007, "Timeout waiting for response")),
            (400, api_error(-1006, "Execution status unknown")),
            (200, "not json".to_string()),
        ];
        for answer in unclear {
            let label = format!("{answer:?}");
            let no_order = (400, api_error(-2013, "Order does not exist."));
            let (url, seen) = serve_with(vec![answer, no_order]);
            let broker = connected_to(&url);

            let error = broker.submit_order(&buy_one("cid")).unwrap_err();
            assert!(error.order_may_be_live(), "{label}: {error:?}");
            assert!(!error.to_string().contains("signature"), "{error}");

            let again = broker.submit_order(&buy_one("cid"));
            assert!(
                matches!(again, Err(BrokerError::DuplicateOrder { .. })),
                "{label}: {again:?}"
            );
            assert_eq!(seen.lock().unwrap().len(), 2, "{label}");
        }
    }

    #[test]
    fn a_refused_order_is_not_live_and_can_be_sent_again() {
        let (url, _) = serve_with(vec![
            (400, api_error(-2010, "Account has insufficient balance")),
            (200, order_json(6, "NEW", "0")),
        ]);
        let broker = connected_to(&url);

        let error = broker.submit_order(&buy_one("cid")).unwrap_err();
        assert!(
            matches!(error, BrokerError::OrderRejected { .. }),
            "{error:?}"
        );
        assert_eq!(broker.submit_order(&buy_one("cid")).unwrap(), OrderId(6));
    }

    #[test]
    fn a_duplicate_at_binance_and_a_rate_limit_have_their_own_errors() {
        let (url, _) = serve_with(vec![
            (400, api_error(-2010, "Duplicate order sent.")),
            (429, api_error(-1003, "Too many requests")),
        ]);
        let broker = connected_to(&url);
        let send = |id| broker.submit_order(&buy_one(id)).unwrap_err();
        assert!(matches!(send("cid"), BrokerError::DuplicateOrder { .. }));
        // The id stays taken: no second request goes out for it.
        assert!(matches!(send("cid"), BrokerError::DuplicateOrder { .. }));
        assert!(matches!(send("cid-2"), BrokerError::RateLimit));
    }

    #[test]
    fn an_order_that_never_left_is_a_connection_error() {
        let port = crate::test_port::RefusedPort::new();
        let error = connected_to(&format!("http://{}", port.addr()))
            .submit_order(&buy_one("cid"))
            .unwrap_err();
        assert!(matches!(error, BrokerError::Connection(_)), "{error:?}");
        assert!(!error.order_may_be_live());
    }

    #[test]
    fn every_order_carries_a_client_order_id() {
        let (url, seen) = serve(vec![order_json(5, "NEW", "0")]);
        let order = BrokerOrder {
            client_order_id: None,
            ..buy_one("unused")
        };
        connected_to(&url).submit_order(&order).unwrap();
        assert!(seen.lock().unwrap()[0].contains("&newClientOrderId=nanobook-"));
    }

    #[test]
    fn an_unconfirmed_order_keeps_its_sequence_number() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("audit.jsonl");
        let (url, seen) = serve_with(vec![
            (503, String::new()),
            (503, String::new()),
            (400, api_error(-2010, "refused")),
        ]);
        let broker = connected_to(&url).with_audit_log_path(path.clone());
        let order = BrokerOrder {
            client_order_id: None,
            ..buy_one("unused")
        };

        let error = broker
            .submit_order_with_sequence(&order, Some(1))
            .unwrap_err();
        assert!(error.order_may_be_live());
        let again = broker.submit_order_with_sequence(&order, Some(1));
        assert!(matches!(again, Err(BrokerError::DuplicateOrder { .. })));
        assert_eq!(seen.lock().unwrap().len(), 2, "no second order was sent");

        // A refused order frees its number.
        assert!(broker.submit_order_with_sequence(&order, Some(2)).is_err());
        assert!(!check_audit_log_for_sequence(&path, 2).unwrap());
    }

    /// "Duplicate" means that an open order has the client order id already.
    #[test]
    fn a_duplicate_at_binance_keeps_its_sequence_number() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("audit.jsonl");
        let (url, _) = serve_with(vec![(400, api_error(-2010, "Duplicate order sent."))]);
        let broker = connected_to(&url).with_audit_log_path(path.clone());
        let error = broker
            .submit_order_with_sequence(&buy_one("cid"), Some(1))
            .unwrap_err();
        assert!(
            matches!(error, BrokerError::DuplicateOrder { .. }),
            "{error:?}"
        );
        assert!(check_audit_log_for_sequence(&path, 1).unwrap());
    }

    #[test]
    fn a_cancel_without_effect_reports_the_fills_so_far() {
        for (executed, expected, readable) in [("1.5", 1, true), ("inf", 0, false), ("?", 0, false)]
        {
            let (url, _) = serve_with(vec![
                (400, api_error(-2011, "Unknown order sent.")),
                (200, order_json(3, "PARTIALLY_FILLED", executed)),
            ]);
            let broker = connected_to(&url);
            cache(&broker, 3, OrderState::Submitted);
            match broker.cancel_order(OrderId(3)).unwrap_err() {
                BrokerError::OrderUnconfirmed {
                    filled_quantity,
                    reason,
                    ..
                } => {
                    assert_eq!(filled_quantity, expected, "{executed}");
                    assert_eq!(!reason.contains("its fills"), readable, "{reason}");
                }
                other => panic!("{other:?}"),
            }
        }
    }

    #[test]
    fn an_empty_cache_holds_no_unsettled_order() {
        let (url, _) = serve(vec![open_orders_json(&[])]);
        let mut broker = connected_to(&url);
        cache(&broker, 3, OrderState::Submitted);
        broker.cache_order(OrderId(3), Symbol::new("ETH"), 1, BrokerSide::Buy, None);
        broker.clear_cache();
        assert_eq!(broker.reconcile_state().unwrap().discrepancies, []);
    }

    #[test]
    fn an_unreadable_audit_log_stops_the_order() {
        let dir = tempfile::TempDir::new().unwrap();
        let (url, seen) = serve(vec![order_json(5, "NEW", "0")]);
        let broker = connected_to(&url).with_audit_log_path(dir.path().to_path_buf());
        assert!(
            broker
                .submit_order_with_sequence(&buy_one("cid"), Some(1))
                .is_err()
        );
        assert!(seen.lock().unwrap().is_empty());
    }

    // ---- order status and cancel ----------------------------------------

    #[test]
    fn order_status_asks_binance() {
        let (url, seen) = serve(vec![order_json(3, "PARTIALLY_FILLED", "0.5")]);
        let broker = connected_to(&url);
        cache(&broker, 3, OrderState::Submitted);

        let status = broker.order_status(OrderId(3)).unwrap();

        assert_eq!(status.status, OrderState::PartiallyFilled);
        // 1.5 of 2 units remain: the open part is rounded up.
        assert_eq!((status.filled_quantity, status.remaining_quantity), (0, 2));
        assert_eq!(status.avg_fill_price_cents, 20_200);
        assert_eq!(status.client_order_id.as_deref(), Some("cid"));
        assert!(seen.lock().unwrap()[0].starts_with("GET /api/v3/order?symbol=BTCUSDT&orderId=3&"));
        let cached = broker.get_cached_order(OrderId(3)).unwrap();
        assert_eq!(cached.status, OrderState::PartiallyFilled);
    }

    #[test]
    fn a_fraction_filled_at_the_end_is_an_error_not_zero() {
        let (url, _) = serve(vec![order_json(3, "CANCELED", "0.5")]);
        let error = connected_to(&url)
            .find_order(&Symbol::new("BTC"), "cid")
            .unwrap_err();
        assert!(error.to_string().contains("0.5"), "{error}");
    }

    #[test]
    fn a_filled_order_keeps_its_pair_after_a_poll() {
        let (url, seen) = serve(vec![
            order_json(42, "NEW", "0"),
            open_orders_json(&[]),
            order_json(42, "FILLED", "2"),
        ]);
        let broker = connected_to(&url);
        let id = broker
            .submit_order(&BrokerOrder {
                symbol: Symbol::new("BTC"),
                side: BrokerSide::Buy,
                quantity: 2,
                order_type: BrokerOrderType::Limit(nanobook::Price(20_200)),
                client_order_id: None,
            })
            .unwrap();
        broker.poll_open_orders().unwrap();

        assert_eq!(broker.order_status(id).unwrap().status, OrderState::Filled);
        assert!(
            seen.lock().unwrap()[2].starts_with("GET /api/v3/order?symbol=BTCUSDT&orderId=42&")
        );
    }

    #[test]
    fn an_id_in_two_pairs_is_never_guessed() {
        let row = |pair: &str| {
            format!(
                r#"{{"symbol":"{pair}","orderId":42,"status":"NEW","side":"BUY","origQty":"1","executedQty":"0"}}"#
            )
        };
        let both = open_orders_json(&[row("BTCUSDT"), row("ETHUSDT")]);
        let (url, seen) = serve(vec![
            both.clone(),
            both.clone(),
            both,
            order_json(42, "CANCELED", "0"),
        ]);
        let broker = connected_to(&url);

        // Never seen before: both rows count.
        let error = broker.cancel_order(OrderId(42)).unwrap_err();
        assert!(error.to_string().contains("ETHUSDT"), "{error}");
        // The cache cannot hold both, and says so.
        assert!(broker.poll_open_orders().is_err());
        // Known from the open orders: still refused.
        assert_eq!(broker.open_orders().unwrap().len(), 2);
        assert!(broker.cancel_order(OrderId(42)).is_err());
        assert_eq!(seen.lock().unwrap().len(), 3);

        broker
            .cancel_order_in(&Symbol::new("ETH"), OrderId(42))
            .unwrap();
        assert!(
            seen.lock().unwrap()[3].starts_with("DELETE /api/v3/order?symbol=ETHUSDT&orderId=42&")
        );
    }

    #[test]
    fn reconcile_does_not_take_an_order_of_another_pair_for_ours() {
        let eth = r#"{"symbol":"ETHUSDT","orderId":3,"status":"NEW","side":"BUY","origQty":"1","executedQty":"0"}"#;
        let (url, _) = serve(vec![
            open_orders_json(&[eth.to_string()]),
            order_json(3, "FILLED", "2"),
        ]);
        let mut broker = connected_to(&url);
        cache(&broker, 3, OrderState::Submitted);

        let report = broker.reconcile_state().unwrap();
        assert_eq!(
            report.discrepancies,
            [Discrepancy::OrphanOrder {
                order_id: OrderId(3),
                pair: "ETHUSDT".into(),
            }]
        );
    }

    /// Two threads can send in two pairs at once, and get the same number.
    #[test]
    fn a_status_goes_to_the_order_of_its_own_pair() {
        let broker = BinanceBroker::new("key", "secret", true);
        cache(&broker, 3, OrderState::Submitted);
        broker.cache_order(OrderId(3), Symbol::new("ETH"), 1, BrokerSide::Buy, None);
        // Both pairs are known, so the number alone does not name an order.
        let error = broker.pair_of(OrderId(3)).unwrap_err();
        assert!(error.to_string().contains("BTCUSDT"), "{error}");

        broker.update_cached_order_status(OrderId(3), Symbol::new("BTC"), OrderState::Filled);
        let eth = broker.get_cached_order(OrderId(3)).unwrap();
        assert_eq!(
            (eth.symbol, eth.status),
            (Symbol::new("ETH"), OrderState::Submitted)
        );
        // The end of the BTC order is known, so it is not on record any more.
        assert_eq!(locked(&broker.order_cache).all().count(), 1);
    }

    /// BTC order 3 and ETH order 3: the cache holds only the second one.
    #[test]
    fn reconcile_checks_both_orders_that_share_an_id() {
        let eth = r#"{"symbol":"ETHUSDT","orderId":3,"status":"NEW","side":"BUY","origQty":"1","executedQty":"0"}"#;
        let open = open_orders_json(&[eth.to_string()]);
        let run = |poll: bool, restart: bool, btc: (u16, String)| {
            let mut answers = vec![(200, open.clone()); 1 + usize::from(poll)];
            answers.extend([btc, (200, open.clone())]);
            let (url, seen) = serve_with(answers);
            let mut broker = connected_to(&url);
            cache(&broker, 3, OrderState::Submitted);
            broker.cache_order(OrderId(3), Symbol::new("ETH"), 1, BrokerSide::Buy, None);
            if poll {
                broker.poll_open_orders().unwrap();
            }
            if restart {
                let dir = tempfile::tempdir().unwrap();
                let path = dir.path().join("orders.json");
                broker.save_cache_to_disk(&path).unwrap();
                broker.clear_cache();
                broker.load_cache_from_disk(&path).unwrap();
            }
            let report = broker.reconcile_state().unwrap();
            let asked = seen.lock().unwrap()[1 + usize::from(poll)].clone();
            assert!(asked.contains("symbol=BTCUSDT&orderId=3&"), "{asked}");
            let eth = broker.get_cached_order(OrderId(3)).unwrap();
            assert_eq!(
                (eth.symbol, eth.status),
                (Symbol::new("ETH"), OrderState::Submitted)
            );
            (broker, report.discrepancies)
        };
        for (poll, restart) in [(false, false), (true, false), (false, true)] {
            let filled = (200, order_json(3, "FILLED", "2"));
            let (mut broker, found) = run(poll, restart, filled);
            assert_eq!(found, []);
            // The end is known now, so the next check does not ask again.
            assert_eq!(broker.reconcile_state().unwrap().discrepancies, []);

            let unknown = (400, api_error(-2013, "Order does not exist."));
            let missing = Discrepancy::MissingOrder {
                order_id: OrderId(3),
                pair: "BTCUSDT".into(),
            };
            assert_eq!(run(poll, restart, unknown).1, [missing]);
        }
    }

    #[test]
    fn a_poll_does_not_hide_an_order_that_binance_does_not_know() {
        let (url, _) = serve_with(vec![
            (200, open_orders_json(&[])),
            (200, open_orders_json(&[])),
            (400, api_error(-2013, "Order does not exist.")),
        ]);
        let mut broker = connected_to(&url);
        cache(&broker, 3, OrderState::Submitted);
        broker.poll_open_orders().unwrap();
        assert!(broker.get_cached_order(OrderId(3)).is_none());
        assert_eq!(
            broker.reconcile_state().unwrap().discrepancies,
            [Discrepancy::MissingOrder {
                order_id: OrderId(3),
                pair: "BTCUSDT".into(),
            }]
        );
    }

    #[test]
    fn a_listed_order_is_on_record_once() {
        let order = r#"{"symbol":"BTCUSDT","orderId":3,"status":"NEW","side":"BUY","origQty":"2","executedQty":"0"}"#;
        let broker = BinanceBroker::new("key", "secret", true);
        cache(&broker, 3, OrderState::Submitted);
        broker.update_order_cache_from_open_orders(&[]).unwrap();
        let listed: types::OrderInfo = serde_json::from_str(order).unwrap();
        broker
            .update_order_cache_from_open_orders(&[listed])
            .unwrap();
        assert_eq!(broker.order_cache.lock().unwrap().all().count(), 1);
    }

    #[test]
    fn order_status_of_an_unknown_order_is_an_error() {
        let (url, _) = serve(vec![open_orders_json(&[])]);
        assert!(connected_to(&url).order_status(OrderId(3)).is_err());
    }

    #[test]
    fn cancel_finds_the_pair_of_an_order_from_elsewhere() {
        let foreign = r#"{"symbol":"ETHBTC","orderId":9,"status":"NEW","side":"BUY","origQty":"0.4","executedQty":"0"}"#;
        let (url, seen) = serve(vec![
            open_orders_json(&[foreign.to_string()]),
            order_json(9, "CANCELED", "0"),
        ]);
        connected_to(&url).cancel_order(OrderId(9)).unwrap();
        assert!(
            seen.lock().unwrap()[1].starts_with("DELETE /api/v3/order?symbol=ETHBTC&orderId=9&")
        );
    }

    /// A cancelled order is not in the open orders any more.
    #[test]
    fn the_pair_of_a_cancelled_order_is_remembered() {
        let row = open_order_json(9, "NEW");
        let cancelled = || order_json(9, "CANCELED", "0");
        let status_is_known = |broker: &BinanceBroker| {
            let status = broker.order_status(OrderId(9)).unwrap();
            assert_eq!(status.status, OrderState::Cancelled);
        };

        let listed = open_orders_json(&[row]);
        let (url, _) = serve(vec![listed.clone(), cancelled(), cancelled()]);
        let broker = connected_to(&url);
        broker.cancel_order(OrderId(9)).unwrap();
        status_is_known(&broker);

        let (url, _) = serve(vec![cancelled(), cancelled()]);
        let broker = connected_to(&url);
        broker
            .cancel_order_in(&Symbol::new("BTC"), OrderId(9))
            .unwrap();
        status_is_known(&broker);

        let (url, _) = serve(vec![listed, cancelled(), cancelled()]);
        let mut broker = connected_to(&url);
        broker.reconcile_state().unwrap();
        broker.cancel_order(OrderId(9)).unwrap();
        status_is_known(&broker);
    }

    #[test]
    fn cancel_is_ok_only_when_the_order_is_not_live() {
        let too_late = || (400, api_error(-2011, "Unknown order sent."));
        let cancel = |answers: Vec<(u16, String)>| {
            let (url, _) = serve_with(answers);
            let broker = connected_to(&url);
            cache(&broker, 3, OrderState::Submitted);
            broker.cancel_order(OrderId(3))
        };
        assert!(cancel(vec![too_late(), (200, order_json(3, "FILLED", "2.0"))]).is_ok());
        assert!(
            cancel(vec![
                (0, String::new()),
                (200, order_json(3, "CANCELED", "0"))
            ])
            .is_ok()
        );

        for answers in [
            vec![too_late(), (200, order_json(3, "NEW", "0"))],
            vec![(503, String::new()), (503, String::new())],
        ] {
            let error = cancel(answers).unwrap_err();
            assert!(error.order_may_be_live(), "{error:?}");
        }
    }

    #[test]
    fn find_order_tells_absent_from_unknown() {
        let (url, _) = serve_with(vec![
            (200, order_json(3, "FILLED", "2.0")),
            (400, api_error(-2013, "Order does not exist.")),
            (503, String::new()),
        ]);
        let broker = connected_to(&url);
        let find = || broker.find_order(&Symbol::new("BTC"), "cid");
        assert_eq!(find().unwrap().unwrap().status, OrderState::Filled);
        assert!(find().unwrap().is_none());
        assert!(find().is_err());
    }

    #[test]
    fn reconcile_state_accepts_an_order_that_finished_since() {
        for (local, remote) in [
            (OrderState::Submitted, "FILLED"),
            (OrderState::PartiallyFilled, "CANCELED"),
        ] {
            let (url, _) = serve(vec![open_orders_json(&[]), order_json(3, remote, "2.0")]);
            let mut broker = connected_to(&url);
            cache(&broker, 3, local);
            let report = broker.reconcile_state().unwrap();
            assert!(report.discrepancies.is_empty(), "{remote}");
            let cached = broker.get_cached_order(OrderId(3)).unwrap();
            assert_eq!(cached.status, order_state_from_binance(remote));
        }
    }

    #[test]
    fn open_orders_round_fractions_so_that_no_order_looks_finished() {
        let order = r#"{"symbol":"ETHBTC","orderId":9,"clientOrderId":"mine","status":"NEW","side":"BUY","origQty":"0.50000000","executedQty":"0.00000000"}"#;
        let (url, _) = serve(vec![open_orders_json(&[order.to_string()])]);
        let open = connected_to(&url).open_orders().unwrap();
        assert_eq!(
            (open[0].filled_quantity, open[0].remaining_quantity),
            (0, 1)
        );
        assert_eq!(open[0].client_order_id.as_deref(), Some("mine"));
        assert_eq!(open[0].symbol, None, "ETHBTC is not a USDT pair");

        let broken = order.replace("0.50000000", "x");
        let (url, _) = serve(vec![open_orders_json(&[broken])]);
        assert!(connected_to(&url).open_orders().is_err());
    }

    #[test]
    fn a_poll_keeps_client_order_ids_for_the_duplicate_check() {
        let open = r#"{"symbol":"BTCUSDT","orderId":9,"clientOrderId":"theirs","status":"NEW","side":"BUY","origQty":"1","executedQty":"0"}"#;
        let (url, _) = serve(vec![
            order_json(5, "NEW", "0"),
            open_orders_json(&[open.to_string()]),
        ]);
        let broker = connected_to(&url);
        broker.submit_order(&buy_one("cid")).unwrap();
        broker.poll_open_orders().unwrap();
        assert!(broker.check_duplicate_client_order_id("theirs"));
        assert!(broker.check_duplicate_client_order_id("cid"));
    }

    #[test]
    fn an_unknown_status_counts_as_live() {
        for status in ["PENDING_NEW", "PENDING_CANCEL", "SOMETHING_NEW"] {
            assert_eq!(order_state_from_binance(status), OrderState::Submitted);
        }
        assert_eq!(
            order_state_from_binance("EXPIRED_IN_MATCH"),
            OrderState::Cancelled
        );
    }

    #[test]
    fn unreadable_numbers_and_empty_books_are_errors() {
        let (url, _) = serve(vec![
            account_json(r#"{"asset":"USDT","free":"x","locked":"0"}"#),
            account_json(r#"{"asset":"BTC","free":"1","locked":"x"}"#),
            r#"{"symbol":"BTCUSDT","bidPrice":"0.001","bidQty":"1","askPrice":"0.002","askQty":"2"}"#
                .to_string(),
        ]);
        let broker = connected_to(&url);
        assert!(broker.account().is_err());
        assert!(broker.positions().is_err());
        assert!(broker.quote(&Symbol::new("BTC")).is_err());
    }

    // ---- disconnect ----------------------------------------------------

    #[test]
    fn a_loaded_cache_keeps_pairs_and_client_order_ids() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("orders.json");
        let before = connected_to("http://127.0.0.1:1");
        let cid = Some("cid".to_string());
        before.cache_order(OrderId(42), Symbol::new("BTC"), 1, BrokerSide::Buy, cid);
        before.update_cached_order_status(OrderId(42), Symbol::new("BTC"), OrderState::Filled);
        before.save_cache_to_disk(&path).unwrap();

        // After a restart, another pair has an open order with the same id.
        let row = r#"{"symbol":"ETHUSDT","orderId":42,"status":"NEW","side":"BUY","origQty":"1","executedQty":"0"}"#;
        let (url, seen) = serve(vec![open_orders_json(&[row.to_string()])]);
        let broker = connected_to(&url);
        broker.load_cache_from_disk(&path).unwrap();
        broker.poll_open_orders().unwrap();

        let error = broker.cancel_order(OrderId(42)).unwrap_err().to_string();
        assert!(
            error.contains("BTCUSDT") && error.contains("ETHUSDT"),
            "{error}"
        );
        let again = broker.submit_order(&buy_one("cid"));
        assert!(matches!(again, Err(BrokerError::DuplicateOrder { .. })));
        assert_eq!(seen.lock().unwrap().len(), 1, "only the poll went out");
    }

    #[test]
    fn a_failed_cancel_of_one_pair_never_leads_to_the_other() {
        let (url, seen) = serve_with(vec![(503, String::new()); 4]);
        let broker = connected_to(&url);
        broker.cache_order(OrderId(7), Symbol::new("BTC"), 1, BrokerSide::Buy, None);
        assert!(
            broker
                .cancel_order_in(&Symbol::new("ETH"), OrderId(7))
                .is_err()
        );
        let sent = seen.lock().unwrap().len();

        assert!(broker.cancel_order(OrderId(7)).is_err());
        assert_eq!(
            seen.lock().unwrap().len(),
            sent,
            "the BTC order is not touched"
        );
    }

    #[test]
    fn two_threads_cannot_send_one_client_order_id() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let broker = connected_to(&format!("http://{}", listener.local_addr().unwrap()));
        let (first_is_out, wait_for_first) = std::sync::mpsc::channel();
        let (second_is_done, wait_for_second) = std::sync::mpsc::channel::<()>();
        thread::scope(|scope| {
            scope.spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                assert!(read_request(&mut stream).starts_with("GET /api/v3/time "));
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 X\r\nContent-Length: 16\r\nConnection: close\r\n\r\n\
                     {{\"serverTime\":1}}"
                );
                drop(stream);
                let (mut stream, _) = listener.accept().unwrap();
                read_request(&mut stream);
                first_is_out.send(()).unwrap();
                wait_for_second.recv().unwrap();
                let body = order_json(6, "NEW", "0");
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            });
            let first = scope.spawn(|| broker.submit_order(&buy_one("cid")));
            wait_for_first.recv().unwrap();
            let second = broker.check_duplicate_client_order_id("cid")
                && matches!(
                    broker.submit_order(&buy_one("cid")),
                    Err(BrokerError::DuplicateOrder { .. })
                );
            second_is_done.send(()).unwrap();
            assert_eq!(first.join().unwrap().unwrap(), OrderId(6));
            assert!(
                second,
                "the id is taken while the first order is on its way"
            );
        });
    }

    #[test]
    fn an_order_without_a_quantity_or_a_price_is_not_sent() {
        let (url, seen) = serve(vec![order_json(6, "NEW", "0"), order_json(7, "NEW", "0")]);
        let broker = connected_to(&url);
        let empty = BrokerOrder {
            quantity: 0,
            ..buy_one("empty")
        };
        let free = BrokerOrder {
            order_type: BrokerOrderType::Limit(nanobook::Price(0)),
            ..buy_one("free")
        };
        for order in [empty, free] {
            let result = broker.submit_order(&order);
            assert!(matches!(result, Err(BrokerError::Order(_))), "{result:?}");
        }
        assert_eq!(seen.lock().unwrap().len(), 0);
    }

    #[test]
    fn an_amount_that_is_not_a_number_is_an_error() {
        let answer = r#"{"symbol":"BTCUSDT","orderId":5,"status":"FILLED","origQty":"1","executedQty":"1","cummulativeQuoteQty":"NaN"}"#;
        let (url, _) = serve(vec![answer.to_string()]);
        let result = connected_to(&url).find_order(&Symbol::new("BTC"), "cid");
        assert!(
            matches!(result, Err(BrokerError::NonFiniteValue { .. })),
            "{result:?}"
        );
    }

    #[test]
    fn an_asset_with_a_long_name_does_not_disappear() {
        let long = r#"{"asset":"LD1000SATS","free":"3","locked":"0"}"#;
        let (url, _) = serve(vec![account_json(long), account_json(long)]);
        let broker = connected_to(&url);
        for result in [broker.positions().map(|_| ()), broker.poll_account_info()] {
            let error = result.unwrap_err().to_string();
            assert!(error.contains("LD1000SATS"), "{error}");
        }
    }

    #[test]
    fn disconnect_drops_the_client() {
        let mut broker = connected_to("http://127.0.0.1:9");
        assert!(broker.client.is_some());

        broker.disconnect().unwrap();

        assert!(broker.client.is_none());
        assert!(matches!(broker.positions(), Err(BrokerError::NotConnected)));
    }
}

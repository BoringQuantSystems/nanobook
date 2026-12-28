//! IBKR connection: orders, positions, market data and account summary.
//!
//! # How order reports are read
//!
//! The client holds the one global order-update stream of `ibapi` for the life
//! of the connection. That stream carries every order status, execution and
//! commission in the order of arrival, also after a cancel request. The stream
//! of a single order stops at the cancel, so it only supplies the notices,
//! which are the one report type that the global stream does not tie to an order.
//! The statuses in that stream tell where each notice belongs: it counts after as
//! many statuses of the global stream as came before it in its own.
//!
//! # Lost connection
//!
//! `ibapi` can reconnect by itself, but the reports sent in between are gone.
//! The client therefore treats any drop as [`BrokerError::ConnectionLost`] and
//! refuses new orders until [`IbkrClient::reconnect`].

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Mutex, MutexGuard, TryLockError};
use std::time::{Duration, Instant, SystemTime};

use ibapi::accounts::types::AccountGroup;
use ibapi::accounts::{AccountSummaryResult, PositionUpdate};
use ibapi::client::blocking::{Client, Subscription};
use ibapi::contracts::{Contract, SecurityType};
use ibapi::market_data::realtime::{TickType, TickTypes};
use ibapi::orders::{
    CancelOrder, ExecutionFilter, Order, OrderData, OrderStatus, OrderUpdate, PlaceOrder,
};
use log::{debug, info, warn};
use nanobook::Symbol;

use crate::error::BrokerError;
use crate::types::{
    Account, BestQuote, BrokerOrder, BrokerOrderStatus, BrokerSide, ClientOrderId, OrderId,
    OrderState, Position, Quote, f64_cents_checked,
};

use super::market_data::best_quote_from_quote;
use super::orders::{
    self, OrderResult, broker_order_status_from_ibkr_parts, broker_order_status_from_order_data,
};
use super::tracker::{self, OrderEvent, OrderTracker, OrderWire, Poll};

/// Longest wait for the full answer to a position, account or order query.
const QUERY_TIMEOUT: Duration = Duration::from_secs(20);

/// Longest wait for a market data snapshot. IBKR ends one after about 11 s.
const QUOTE_TIMEOUT: Duration = Duration::from_secs(15);

/// IBKR reports that the link is down or was down. Reports may be missing.
/// 1100 link lost, 1101 and 1102 link restored, 1300 the socket port was reset.
fn is_connection_lost(code: i32) -> bool {
    matches!(code, 1100..=1102 | 1300)
}

fn not_connected() -> BrokerError {
    BrokerError::Connection("not connected to TWS/Gateway".into())
}

type UpdatesGuard<'a> = MutexGuard<'a, Option<Subscription<OrderUpdate>>>;

/// Time to wait for a closing connection. Afterwards it closes in the background.
const CLOSE_WAIT: Duration = Duration::from_secs(3);

/// Time to look for a left-over end marker in the open-order channel.
const MARKER_WAIT: Duration = Duration::from_millis(20);

/// How often [`IbkrClient::find_order`] reads everything while the order moves.
const LOOKUP_ROUNDS: usize = 5;

/// Pause between these rounds, so that IBKR can write its records.
const LOOKUP_PAUSE: Duration = Duration::from_millis(100);

/// Close a connection without blocking the caller for long.
///
/// Dropping a `Client` waits for its reader thread. While the socket is down
/// that thread runs its own reconnect attempts, which can take minutes.
fn close(updates: Option<Subscription<OrderUpdate>>, client: Option<Client>) {
    let Some(client) = client else { return };
    let (closed, wait) = std::sync::mpsc::channel();
    let spawned = std::thread::Builder::new()
        .name("ibkr-close".into())
        .spawn(move || {
            drop(updates);
            drop(client);
            let _ = closed.send(());
        });
    if let Err(e) = spawned {
        warn!("No thread to close the IBKR connection: {e}");
    } else if wait.recv_timeout(CLOSE_WAIT).is_err() {
        warn!("The old IBKR connection is still closing in the background");
    }
}

/// The positions of the account.
#[derive(Debug, Clone)]
pub struct IbkrPositions {
    /// US-dollar stocks. A fraction of a share is cut off.
    pub positions: Vec<Position>,
    /// Positions that [`Position`] cannot hold or that are not US-dollar
    /// stocks, such as `SAP (STK in EUR)`. The equity counts them.
    pub left_out: Vec<String>,
}

/// One open order as IBKR reports it, from any client or from TWS itself.
#[derive(Debug, Clone)]
pub struct IbkrOpenOrder {
    /// API client that sent the order. 0 for orders entered in TWS.
    pub client_id: i32,
    /// IBKR's own order number, unique across clients.
    pub perm_id: i32,
    pub account: String,
    /// True for a US-dollar stock order, the only kind this crate sends.
    pub is_usd_stock: bool,
    /// The order id in here is unique only together with `client_id`.
    pub status: BrokerOrderStatus,
}

impl IbkrOpenOrder {
    /// True when `client_id` can cancel this order.
    ///
    /// An order from TWS has the client id 0 too, but no order id of the API
    /// until client 0 binds it. IBKR reports 0 and refuses to cancel it.
    fn is_addressable_by(&self, client_id: i32) -> bool {
        self.client_id == client_id && self.status.id.0 != 0
    }
}

/// An order that this client sent, with the streams that carry its notices.
struct SentOrder {
    symbol: Symbol,
    client_order_id: Option<String>,
    tracker: OrderTracker,
    notices: NoticeStreams,
}

impl SentOrder {
    /// Apply the notices that are due. Returns false when a stream broke.
    fn apply_notices(&mut self, client_id: i32) -> bool {
        let intact = self.notices.collect(client_id);
        while let Some(event) = self.notices.next_due() {
            self.tracker.apply(&event);
        }
        intact
    }
}

/// The per-order streams. The newest one receives the notices for the order.
///
/// All of them stay open until the order is final: dropping an old one also
/// removes the newer one inside `ibapi`.
#[derive(Default)]
struct NoticeStreams {
    placed: Option<Subscription<PlaceOrder>>,
    cancels: Vec<Subscription<CancelOrder>>,
    /// The notices that are not applied yet, each with the number of statuses
    /// that came before it.
    waiting: VecDeque<(usize, OrderEvent)>,
    /// Statuses of the order in these streams, and in the global stream.
    own_statuses: usize,
    global_statuses: usize,
}

impl NoticeStreams {
    fn new(placed: Subscription<PlaceOrder>) -> Self {
        Self {
            placed: Some(placed),
            ..Self::default()
        }
    }

    /// Read what waits in the streams. Returns false when a stream broke.
    ///
    /// `ibapi` hands out one message after the other. So everything that IBKR sent
    /// before a report of the global stream is here once that report is read.
    fn collect(&mut self, client_id: i32) -> bool {
        let Self {
            placed,
            cancels,
            waiting,
            own_statuses,
            ..
        } = self;
        let mut push = |own_statuses: usize, notice: ibapi::messages::Notice| {
            let event = OrderEvent::Notice {
                code: notice.code,
                message: redact_ids(&notice.message),
            };
            waiting.push_back((own_statuses, event));
        };
        let mut intact = true;
        if let Some(stream) = placed {
            while let Some(update) = stream.try_next() {
                match update {
                    PlaceOrder::Message(notice) => push(*own_statuses, notice),
                    PlaceOrder::OrderStatus(s) if s.client_id == client_id => *own_statuses += 1,
                    _ => {}
                }
            }
            intact &= stream.error().is_none();
        }
        for stream in cancels {
            while let Some(update) = stream.try_next() {
                match update {
                    CancelOrder::Notice(notice) => push(*own_statuses, notice),
                    CancelOrder::OrderStatus(s) if s.client_id == client_id => *own_statuses += 1,
                    CancelOrder::OrderStatus(_) => {}
                }
            }
            intact &= stream.error().is_none();
        }
        intact
    }

    /// The next notice whose earlier statuses are all applied.
    fn next_due(&mut self) -> Option<OrderEvent> {
        let (earlier, _) = self.waiting.front()?;
        if *earlier > self.global_statuses {
            return None;
        }
        self.waiting.pop_front().map(|(_, event)| event)
    }

    /// Count a report of the global stream about this order.
    fn count(&mut self, event: &OrderEvent) {
        self.global_statuses += usize::from(matches!(event, OrderEvent::Status { .. }));
    }
}

/// Locally tracked order submitted by this IBKR client instance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CachedOrder {
    pub order_id: i32,
    pub symbol: Symbol,
    pub quantity: i64,
    pub side: String,
    pub status: String,
    pub submitted_at: Instant,
}

/// Deduplication key for order-status callbacks.
///
/// TWS may send duplicate OrderStatus callbacks for the same fill event.
/// We deduplicate based on the combination of order ID, status string,
/// and filled quantity to ensure position changes only once per unique fill.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct OrderCallbackKey {
    pub order_id: i32,
    pub status: String,
    pub filled_quantity: i64, // Converted from f64 for hashing
}

/// Wraps the ibapi blocking client with convenience methods.
///
/// Unlike `BinanceBroker`, `IbkrClient` holds no credentials —
/// IBKR authentication happens at the TWS/Gateway socket layer
/// via `(host, port, client_id)` rather than via API-key strings
/// in process memory. There is nothing this struct owns that
/// benefits from `ZeroizeOnDrop`, so the derive is deliberately
/// absent. If a future refactor adds a secret-bearing field,
/// re-evaluate: ibapi's `Client` does not implement `Zeroize` and
/// would need `#[zeroize(skip)]`.
pub struct IbkrClient {
    /// Every order report, in the order of arrival. The lock also makes sure
    /// that one thread at a time runs an order or an order query.
    updates: Mutex<Option<Subscription<OrderUpdate>>>,
    /// `None` after a reconnect that failed.
    client: Option<Client>,
    client_id: i32,
    /// Account that this client trades and reads. `None`: the only account of
    /// the login; a login with several accounts is then refused.
    account: Option<String>,
    /// Number of accounts of the login, as the gateway named them after the
    /// connection.
    login_accounts: usize,
    /// Set when reports may be missing. Only a reconnect clears it.
    unreliable: AtomicBool,
    sent: Mutex<HashMap<i32, SentOrder>>,
    /// Orders of this client id that a list of open orders showed in the
    /// account. An earlier connection can have sent them.
    listed: Mutex<HashSet<i32>>,
    /// Highest order id in any report, from any client. IBKR wants the id of a
    /// new order above all of them.
    highest_order_id: AtomicI32,
    /// True after the first order of this connection.
    has_sent: AtomicBool,
    best_quotes: Mutex<HashMap<Symbol, BestQuote>>,
    order_cache: Mutex<HashMap<i32, CachedOrder>>,
    /// Deduplication cache for order-status callbacks to handle TWS duplicates.
    /// Key: (order_id, status, filled_quantity), Value: timestamp when first seen.
    /// TTL: 5 minutes to prevent unbounded growth.
    callback_cache: Mutex<HashMap<OrderCallbackKey, Instant>>,
}

fn open_connection(
    host: &str,
    port: u16,
    client_id: i32,
) -> Result<(Client, Subscription<OrderUpdate>, usize), ibapi::Error> {
    let client = Client::connect(&format!("{host}:{port}"), client_id)?;
    // Open the stream before any order, so that no report is missed.
    let updates = client.order_update_stream()?;
    let login_accounts = client.managed_accounts()?.len();
    Ok((client, updates, login_accounts))
}

impl IbkrClient {
    /// Connect to IB Gateway/TWS.
    pub fn connect(host: &str, port: u16, client_id: i32) -> Result<Self, BrokerError> {
        info!("Connecting to IB Gateway at {host}:{port}...");
        let (client, updates, login_accounts) =
            open_connection(host, port, client_id).map_err(|e| {
                BrokerError::Connection(format!(
                    "failed to connect to {host}:{port}: {}",
                    redacted(&e)
                ))
            })?;

        info!("Connected (client_id={client_id})");
        Ok(Self {
            updates: Mutex::new(Some(updates)),
            client: Some(client),
            client_id,
            account: None,
            login_accounts,
            unreliable: AtomicBool::new(false),
            sent: Mutex::new(HashMap::new()),
            listed: Mutex::new(HashSet::new()),
            highest_order_id: AtomicI32::new(0),
            has_sent: AtomicBool::new(false),
            best_quotes: Mutex::new(HashMap::new()),
            order_cache: Mutex::new(HashMap::new()),
            callback_cache: Mutex::new(HashMap::new()),
        })
    }

    /// Trade and read only `account`.
    ///
    /// Every order carries the account id, and positions, balances and open
    /// orders of other accounts are left out. A login with several accounts
    /// must set this.
    ///
    /// Closes the connection when the account changes after an order was sent:
    /// the order belongs to the earlier account. Connect again.
    #[must_use]
    pub fn restricted_to(mut self, account: &str) -> Self {
        if self.account.as_deref() != Some(account) {
            if self.has_sent.load(Ordering::SeqCst) {
                self.close();
            }
            self.forget_listed();
            self.account = Some(account.to_string());
        }
        self
    }

    /// The account set with [`restricted_to`](Self::restricted_to).
    pub fn account_id(&self) -> Option<&str> {
        self.account.as_deref()
    }

    /// True while the connection is up and no report can have been missed.
    pub fn is_reliable(&self) -> bool {
        self.is_connected() && !self.unreliable.load(Ordering::SeqCst)
    }

    fn is_connected(&self) -> bool {
        self.client.as_ref().is_some_and(Client::is_connected)
    }

    fn require_reliable(&self) -> Result<(), BrokerError> {
        if self.is_reliable() {
            Ok(())
        } else {
            Err(BrokerError::Connection(
                "the IBKR connection was interrupted; reconnect before the next request".into(),
            ))
        }
    }

    fn mark_unreliable(&self) {
        self.unreliable.store(true, Ordering::SeqCst);
    }

    fn lock_updates(&self) -> Result<UpdatesGuard<'_>, BrokerError> {
        self.updates
            .lock()
            .map_err(|_| BrokerError::Other("order-update stream lock poisoned".into()))
    }

    fn lock_listed(&self) -> Result<MutexGuard<'_, HashSet<i32>>, BrokerError> {
        self.listed
            .lock()
            .map_err(|_| BrokerError::Other("listed-order set poisoned".into()))
    }

    fn lock_sent(&self) -> Result<MutexGuard<'_, HashMap<i32, SentOrder>>, BrokerError> {
        self.sent
            .lock()
            .map_err(|_| BrokerError::Other("sent-order map poisoned".into()))
    }

    /// Reconnect to IB Gateway/TWS after a disconnect.
    ///
    /// This method re-establishes the connection and queries current positions
    /// to detect any partial fills that may have occurred during the disconnect.
    ///
    /// The reconnection process:
    /// 1. Establishes a new connection to TWS/Gateway
    /// 2. Queries current positions via positions() API
    /// 3. Returns the current positions for reconciliation
    ///
    /// # Arguments
    /// * `host` - TWS/Gateway host address
    /// * `port` - TWS/Gateway port
    /// * `client_id` - Client ID for the new connection
    ///
    /// # Returns
    /// * `Ok(Vec<Position>)` - Current positions after reconnect (for reconciliation)
    /// * `Err(BrokerError)` - If reconnection or position query fails
    pub fn reconnect(
        &mut self,
        host: &str,
        port: u16,
        client_id: i32,
    ) -> Result<Vec<Position>, BrokerError> {
        info!("Reconnecting to IB Gateway at {host}:{port}...");

        // Close the old connection first: the gateway refuses a second one with
        // the same client id.
        self.mark_unreliable();
        self.close();

        // Establish new connection
        let (client, updates, login_accounts) =
            open_connection(host, port, client_id).map_err(|e| {
                BrokerError::Connection(format!(
                    "failed to reconnect to {host}:{port}: {}",
                    redacted(&e)
                ))
            })?;

        info!("Reconnected (client_id={client_id})");
        self.updates = Mutex::new(Some(updates));
        self.client = Some(client);
        self.client_id = client_id;
        self.login_accounts = login_accounts;
        self.unreliable.store(false, Ordering::SeqCst);

        // Clear local caches on reconnect to avoid stale callback/order state.
        {
            let mut cache = self
                .callback_cache
                .lock()
                .map_err(|_| BrokerError::Other("callback cache poisoned".into()))?;
            cache.clear();
        }
        self.clear_order_cache()?;

        // Query current positions to detect partial fills during disconnect
        info!("Querying positions after reconnect for reconciliation...");
        let positions = self.positions()?;

        info!(
            "Reconnect complete: {} positions fetched for reconciliation",
            positions.len()
        );

        Ok(positions)
    }

    /// Get the underlying ibapi client.
    ///
    /// Do not send or cancel orders through it, and do not open its order-update
    /// stream: this client would then miss order reports.
    ///
    /// # Errors
    ///
    /// Returns an error after a failed reconnect.
    pub fn inner(&self) -> Result<&Client, BrokerError> {
        self.client.as_ref().ok_or_else(not_connected)
    }

    fn forget_listed(&mut self) {
        if let Ok(listed) = self.listed.get_mut() {
            listed.clear();
        }
    }

    /// Close the connection. The streams go first: they keep the socket open.
    fn close(&mut self) {
        self.forget_listed();
        if let Ok(sent) = self.sent.get_mut() {
            sent.clear();
        }
        let updates = self.updates.get_mut().ok().and_then(Option::take);
        close(updates, self.client.take());
    }

    /// Send an order and return its id at once.
    ///
    /// The broker can still refuse the order after this returns. Read the state
    /// with [`order_status`](Self::order_status).
    ///
    /// # Errors
    ///
    /// [`BrokerError::OrderUnconfirmed`] when the connection failed during the
    /// send. The order may then be live. For any other error nothing was sent,
    /// also when the login has several accounts and none is set.
    pub fn submit_order(&self, order: &BrokerOrder) -> Result<OrderId, BrokerError> {
        let updates = self.lock_updates()?;
        let updates = updates.as_ref().ok_or_else(not_connected)?;
        self.pump(updates)?;
        let best_quote = self.cached_best_quote(&order.symbol)?;
        let mut ib_order = orders::encode_ibkr_order(order, best_quote.as_ref())?;
        if let Some(cid) = &order.client_order_id {
            ib_order.order_ref = cid.as_str().to_string();
        }
        let (order_id, placed) = self.send(order.symbol, &mut ib_order)?;
        self.remember(order_id, order.symbol, order.side, &ib_order, placed)?;
        Ok(OrderId(order_id as u64))
    }

    /// Send a limit order and wait for its final state.
    ///
    /// The order is cancelled after `timeout` or when `stop` returns true. The
    /// call then waits up to 10 s for the broker to confirm.
    ///
    /// # Errors
    ///
    /// - [`BrokerError::OrderUnconfirmed`], [`BrokerError::ConnectionLost`]:
    ///   **the order may still be live or filled.** Do not send it again. Look
    ///   it up with [`find_order`](Self::find_order) after a reconnect.
    /// - [`BrokerError::OrderRejected`]: refused, nothing filled.
    /// - [`BrokerError::Stopped`]: `stop` was true before the order went out.
    /// - Any other error: the order was not sent.
    #[allow(clippy::too_many_arguments)]
    pub fn execute_limit_order(
        &self,
        symbol: Symbol,
        side: BrokerSide,
        shares: i64,
        limit_price_cents: i64,
        client_order_id: Option<&ClientOrderId>,
        timeout: Duration,
        stop: &dyn Fn() -> bool,
    ) -> Result<OrderResult, BrokerError> {
        if shares <= 0 || limit_price_cents <= 0 {
            return Err(BrokerError::Order(format!(
                "shares ({shares}) and limit price ({limit_price_cents} cents) must be positive"
            )));
        }
        let updates = self.lock_updates()?;
        let updates = updates.as_ref().ok_or_else(not_connected)?;
        self.pump(updates)?;
        // The wait for the lock and for the reports can take a while.
        if stop() {
            return Err(BrokerError::Stopped);
        }

        let mut ib_order =
            orders::build_limit_order(side, shares, limit_price_cents, client_order_id);
        let (order_id, placed) = self.send(symbol, &mut ib_order)?;
        let started = Instant::now();

        let mut wire = LiveWire {
            client: self,
            updates,
            order_id,
            notices: NoticeStreams::new(placed),
            queue: VecDeque::new(),
            started,
            stop,
        };
        let mut order_tracker = OrderTracker::new(shares as f64);
        let report = tracker::wait_for_end(&mut wire, &mut order_tracker, order_id, timeout)?;

        info!(
            "Order {order_id}: {:?} -- filled {} @ ${:.2}",
            report.outcome, report.filled, report.avg_price
        );
        Ok(OrderResult {
            symbol,
            order_id,
            filled_shares: report.filled.round() as i64,
            avg_fill_price: report.avg_price,
            commission: report.commission,
            status: report.outcome,
        })
    }

    /// Cancel an order of this client and wait for the confirmation.
    ///
    /// `Ok` means that the order is no longer live: it was cancelled, refused or
    /// filled. An order that another connection sent with the same client id can
    /// be cancelled too, when it is open in the account of
    /// [`restricted_to`](Self::restricted_to). Without that account, this client
    /// id's orders in every account of the login count.
    ///
    /// The client reads the list of open orders to find such an order. While IBKR
    /// does not answer that request, the order cannot be cancelled here, because
    /// it could belong to another account. Cancel it in TWS then.
    ///
    /// # Errors
    ///
    /// [`BrokerError::CancelReject`] when the order is not an open order of this
    /// client in that account. Nothing was sent then.
    ///
    /// [`BrokerError::OrderUnconfirmed`] when the broker does not confirm within
    /// 10 s. The order may still be live.
    pub fn cancel_order(&self, order_id: i32) -> Result<(), BrokerError> {
        self.require_own_order(order_id)?;
        let updates = self.lock_updates()?;
        let updates = updates.as_ref().ok_or_else(not_connected)?;
        self.pump(updates)?;
        let sent = self.lock_sent()?.remove(&order_id);
        let (symbol, client_order_id, mut order_tracker, notices) = match sent {
            Some(order) => (
                Some(order.symbol),
                order.client_order_id,
                order.tracker,
                order.notices,
            ),
            // The size is unknown, so only a final status can end the wait.
            None => (None, None, OrderTracker::new(0.0), NoticeStreams::default()),
        };
        let mut wire = LiveWire {
            client: self,
            updates,
            order_id,
            notices,
            queue: VecDeque::new(),
            started: Instant::now(),
            stop: &|| false,
        };
        let result = match order_tracker.end() {
            Some(_) => Ok(()),
            None => {
                // A zero timeout sends the cancel at once.
                match tracker::wait_for_end(&mut wire, &mut order_tracker, order_id, Duration::ZERO)
                {
                    // "Never accepted" is no proof for an order that this
                    // connection did not send.
                    Err(BrokerError::OrderRejected { reason, .. }) if symbol.is_none() => {
                        Err(BrokerError::CancelReject { order_id, reason })
                    }
                    // The order is over. Only its price is not sure.
                    Err(BrokerError::OrderUnconfirmed { .. })
                        if order_tracker.shares_are_final() =>
                    {
                        Ok(())
                    }
                    Ok(_) | Err(BrokerError::OrderRejected { .. }) => Ok(()),
                    Err(e) => Err(e),
                }
            }
        };
        let LiveWire { notices, queue, .. } = wire;
        for event in &queue {
            order_tracker.apply(event);
        }
        if let Some(symbol) = symbol {
            self.lock_sent()?.insert(
                order_id,
                SentOrder {
                    symbol,
                    client_order_id,
                    tracker: order_tracker,
                    notices,
                },
            );
        }
        result
    }

    /// Refuse an order that belongs to another account of the login.
    ///
    /// What this connection sent went to its own account. The number of any
    /// other order says nothing about its account, so the broker has to.
    fn require_own_order(&self, order_id: i32) -> Result<(), BrokerError> {
        let is_known =
            || -> Result<bool, BrokerError> {
                Ok(self.lock_sent()?.contains_key(&order_id)
                    || self.lock_listed()?.contains(&order_id))
            };
        if self.account.is_none() || is_known()? {
            return Ok(());
        }
        self.all_open_orders()?;
        if is_known()? {
            return Ok(());
        }
        Err(BrokerError::CancelReject {
            order_id,
            reason: "this client has no such open order in the account".into(),
        })
    }

    /// State of an order that this connection sent with
    /// [`submit_order`](Self::submit_order), or of an open order of this client id.
    ///
    /// # Errors
    ///
    /// Also when the connection was interrupted and the order had not ended:
    /// its last known state can be out of date.
    pub fn order_status(&self, order_id: i32) -> Result<BrokerOrderStatus, BrokerError> {
        {
            let updates = self.lock_updates()?;
            let updates = updates.as_ref().ok_or_else(not_connected)?;
            self.pump(updates)?;
            if let Some(order) = self.lock_sent()?.get(&order_id) {
                // After a lost connection only final figures still hold.
                if !order.tracker.shares_are_final() {
                    self.require_reliable()?;
                }
                return sent_order_status(order_id, order);
            }
        }
        self.open_orders()?
            .into_iter()
            .find(|status| status.id.0 == order_id as u64)
            .ok_or_else(|| {
                BrokerError::Order(format!(
                    "order {order_id} is not open and this connection did not send it"
                ))
            })
    }

    /// Fail when no account is chosen and the login does not have exactly one.
    fn require_an_account(&self) -> Result<(), BrokerError> {
        if self.account.is_none() && self.login_accounts != 1 {
            return Err(BrokerError::Other(format!(
                "the login has {} accounts; set the account id",
                self.login_accounts
            )));
        }
        Ok(())
    }

    /// Give the order an id and an account, and send it.
    fn send(
        &self,
        symbol: Symbol,
        ib_order: &mut Order,
    ) -> Result<(i32, Subscription<PlaceOrder>), BrokerError> {
        self.require_reliable()?;
        self.require_an_account()?;
        if let Some(account) = &self.account {
            ib_order.account = account.clone();
        }
        let contract = Contract::stock(symbol.as_str()).build();
        // The local counter starts at the id that TWS gave at the handshake.
        let order_id = new_order_id(
            self.inner()?.next_order_id(),
            self.highest_order_id.load(Ordering::SeqCst),
        )?;
        self.highest_order_id.store(order_id, Ordering::SeqCst);
        self.has_sent.store(true, Ordering::SeqCst);
        info!(
            "Submitting: {:?} {} {} {} @ {:?} (id={order_id})",
            ib_order.action,
            ib_order.total_quantity,
            symbol,
            ib_order.order_type,
            ib_order.limit_price
        );
        match self.inner()?.place_order(order_id, &contract, ib_order) {
            Ok(placed) => Ok((order_id, placed)),
            Err(e) if fails_before_send(&e) => Err(BrokerError::Order(format!(
                "failed to place order {order_id}: {}",
                redacted(&e)
            ))),
            Err(e) => {
                self.mark_unreliable();
                Err(BrokerError::OrderUnconfirmed {
                    order_id: u64::try_from(order_id).ok(),
                    filled_quantity: 0,
                    reason: format!("the connection failed during the send: {}", redacted(&e)),
                })
            }
        }
    }

    fn remember(
        &self,
        order_id: i32,
        symbol: Symbol,
        side: BrokerSide,
        ib_order: &Order,
        placed: Subscription<PlaceOrder>,
    ) -> Result<(), BrokerError> {
        self.lock_sent()?.insert(
            order_id,
            SentOrder {
                symbol,
                client_order_id: Some(ib_order.order_ref.clone()).filter(|r| !r.is_empty()),
                tracker: OrderTracker::new(ib_order.total_quantity),
                notices: NoticeStreams::new(placed),
            },
        );
        let side = match side {
            BrokerSide::Buy => "Buy",
            BrokerSide::Sell => "Sell",
        };
        self.cache_order(
            order_id,
            symbol,
            ib_order.total_quantity as i64,
            side.to_string(),
        )
    }

    /// Apply every waiting report without blocking.
    fn pump(&self, updates: &Subscription<OrderUpdate>) -> Result<(), BrokerError> {
        while let Some(update) = self.next_update(updates, Duration::ZERO)? {
            self.note(&update)?;
        }
        let mut sent = self.lock_sent()?;
        for order in sent.values_mut() {
            if !order.apply_notices(self.client_id) {
                self.mark_unreliable();
            }
            if order.tracker.end().is_some() {
                order.notices = NoticeStreams::default();
            }
        }
        Ok(())
    }

    /// The next order report, or `None` when none arrives within `wait`.
    ///
    /// `ibapi` answers `None` for a report that it cannot read, too. Such a
    /// report could be the fill or the order in question, so it is an error.
    fn next_update(
        &self,
        updates: &Subscription<OrderUpdate>,
        wait: Duration,
    ) -> Result<Option<OrderUpdate>, BrokerError> {
        let update = if wait.is_zero() {
            updates.try_next()
        } else {
            updates.next_timeout(wait)
        };
        if update.is_none()
            && let Some(e) = updates.error()
        {
            self.mark_unreliable();
            return Err(BrokerError::Connection(format!(
                "an order report could not be read: {}",
                redacted(&e)
            )));
        }
        Ok(update)
    }

    /// Apply one report to the orders sent with `submit_order`.
    fn note(&self, update: &OrderUpdate) -> Result<(), BrokerError> {
        let seen = match update {
            OrderUpdate::OpenOrder(data) => data.order_id,
            OrderUpdate::OrderStatus(status) => status.order_id,
            _ => 0,
        };
        self.highest_order_id.fetch_max(seen, Ordering::SeqCst);
        if let OrderUpdate::Message(notice) = update {
            if is_connection_lost(notice.code) {
                let text = redact_ids(&notice.message);
                warn!("AUDIT: IBKR notice {}: {text}", notice.code);
                self.mark_unreliable();
            }
            return Ok(());
        }
        let Some((order_id, event)) = order_event(update, self.client_id) else {
            return Ok(());
        };
        if let OrderUpdate::OrderStatus(status) = update
            && status.client_id == self.client_id
        {
            self.update_cached_order_status(status.order_id, status.status.clone())?;
        }
        let mut sent = self.lock_sent()?;
        // A commission names no order, only its execution.
        let owner = match &event {
            OrderEvent::Commission { execution_id, .. } => sent
                .iter()
                .find(|(_, order)| order.tracker.has_execution(execution_id))
                .map(|(id, _)| *id),
            _ => None,
        };
        for (id, order) in sent.iter_mut() {
            let concerns = match order_id.or(owner) {
                Some(event_id) => event_id == *id,
                // The execution is not known yet. A finished order that has all
                // of its commissions does not collect those of the others.
                None => order.tracker.end().is_none() || !order.tracker.is_settled(),
            };
            if concerns {
                if !order.apply_notices(self.client_id) {
                    self.mark_unreliable();
                }
                order.tracker.apply(&event);
                order.notices.count(&event);
            }
        }
        Ok(())
    }

    pub fn cache_order(
        &self,
        order_id: i32,
        symbol: Symbol,
        quantity: i64,
        side: String,
    ) -> Result<(), BrokerError> {
        let mut cache = self
            .order_cache
            .lock()
            .map_err(|_| BrokerError::Other("order cache poisoned".into()))?;
        cache.insert(
            order_id,
            CachedOrder {
                order_id,
                symbol,
                quantity,
                side,
                status: "Submitted".to_string(),
                submitted_at: Instant::now(),
            },
        );
        Ok(())
    }

    pub fn update_cached_order_status(
        &self,
        order_id: i32,
        status: String,
    ) -> Result<(), BrokerError> {
        let mut cache = self
            .order_cache
            .lock()
            .map_err(|_| BrokerError::Other("order cache poisoned".into()))?;
        if let Some(order) = cache.get_mut(&order_id) {
            order.status = status;
        }
        Ok(())
    }

    pub fn get_cached_order(&self, order_id: i32) -> Result<Option<CachedOrder>, BrokerError> {
        let cache = self
            .order_cache
            .lock()
            .map_err(|_| BrokerError::Other("order cache poisoned".into()))?;
        Ok(cache.get(&order_id).cloned())
    }

    pub fn cached_orders(&self) -> Result<Vec<CachedOrder>, BrokerError> {
        let cache = self
            .order_cache
            .lock()
            .map_err(|_| BrokerError::Other("order cache poisoned".into()))?;
        Ok(cache.values().cloned().collect())
    }

    pub fn clear_order_cache(&self) -> Result<(), BrokerError> {
        let mut cache = self
            .order_cache
            .lock()
            .map_err(|_| BrokerError::Other("order cache poisoned".into()))?;
        cache.clear();
        Ok(())
    }

    fn cached_best_quote(&self, symbol: &Symbol) -> Result<Option<BestQuote>, BrokerError> {
        let quotes = self
            .best_quotes
            .lock()
            .map_err(|_| BrokerError::Other("best quote cache poisoned".into()))?;
        Ok(quotes.get(symbol).copied())
    }

    fn cache_best_quote(&self, symbol: Symbol, quote: BestQuote) -> Result<(), BrokerError> {
        let mut quotes = self
            .best_quotes
            .lock()
            .map_err(|_| BrokerError::Other("best quote cache poisoned".into()))?;
        quotes.insert(symbol, quote);
        Ok(())
    }

    /// Check if an order-status callback is a duplicate.
    ///
    /// Returns true if this exact (order_id, status, filled_quantity) combination
    /// has been seen within the TTL window (5 minutes).
    pub fn is_duplicate_callback(&self, order_id: i32, status: &str, filled_quantity: f64) -> bool {
        let key = OrderCallbackKey {
            order_id,
            status: status.to_string(),
            filled_quantity: filled_quantity.round() as i64,
        };

        let mut cache = self
            .callback_cache
            .lock()
            .map_err(|_| BrokerError::Other("callback cache poisoned".into()));

        if let Ok(ref mut cache) = cache {
            // Clean up expired entries (TTL: 5 minutes)
            let ttl = Duration::from_secs(300);
            cache.retain(|_, timestamp| timestamp.elapsed() < ttl);

            // Check if this is a duplicate
            if cache.contains_key(&key) {
                return true;
            }
        }

        false
    }

    /// Record that an order-status callback has been processed.
    pub fn record_processed_callback(
        &self,
        order_id: i32,
        status: &str,
        filled_quantity: f64,
    ) -> Result<(), BrokerError> {
        let key = OrderCallbackKey {
            order_id,
            status: status.to_string(),
            filled_quantity: filled_quantity.round() as i64,
        };

        let mut cache = self
            .callback_cache
            .lock()
            .map_err(|_| BrokerError::Other("callback cache poisoned".into()))?;

        // Clean up expired entries before inserting (TTL: 5 minutes)
        let ttl = Duration::from_secs(300);
        cache.retain(|_, timestamp| timestamp.elapsed() < ttl);

        cache.insert(key, Instant::now());
        Ok(())
    }

    /// Get a reference to the deduplication cache for order-status callbacks.
    ///
    /// This is used by `execute_limit_order` to detect and skip duplicate
    /// callbacks from TWS.
    pub fn dedup_cache(&self) -> &Mutex<HashMap<OrderCallbackKey, Instant>> {
        &self.callback_cache
    }

    /// Fetch the current US-dollar stock positions.
    ///
    /// Options, other currencies, symbols over 8 bytes and other accounts are
    /// left out. [`all_positions`](Self::all_positions) names what is left out.
    ///
    /// # Errors
    ///
    /// Returns an error when the list is not complete, or when the login has
    /// several accounts and none is set.
    pub fn positions(&self) -> Result<Vec<Position>, BrokerError> {
        Ok(self.all_positions()?.positions)
    }

    /// Fetch the current positions, and name those that this crate cannot hold.
    ///
    /// # Errors
    ///
    /// The same as [`positions`](Self::positions).
    pub fn all_positions(&self) -> Result<IbkrPositions, BrokerError> {
        self.check_link()?;
        self.require_an_account()?;
        // The answers of all position requests share one channel, and changes
        // from before this call can still wait in it.
        {
            let earlier = self.request_positions()?;
            self.read_positions(&earlier)?;
            while earlier.try_next().is_some() {}
            if let Some(e) = earlier.error() {
                self.mark_unreliable();
                return Err(incomplete("positions", Some(e)));
            }
        }
        let updates = self.read_positions(&self.request_positions()?)?;
        self.check_link()?;
        positions_from_updates(updates, self.account.as_deref())
    }

    fn request_positions(&self) -> Result<Subscription<PositionUpdate>, BrokerError> {
        self.inner()?.positions().map_err(|e| {
            BrokerError::Connection(format!("failed to request positions: {}", redacted(&e)))
        })
    }

    fn read_positions(
        &self,
        answers: &Subscription<PositionUpdate>,
    ) -> Result<Vec<PositionUpdate>, BrokerError> {
        read_until(answers, QUERY_TIMEOUT, "positions", |update| {
            matches!(update, PositionUpdate::PositionEnd)
        })
        // The rest of an incomplete answer could end up in the next one.
        .inspect_err(|_| self.mark_unreliable())
    }

    /// Fail when the connection was interrupted, also between TWS and IBKR.
    ///
    /// The answers to other requests do not show such a break: they can hold
    /// old values. The order reports do. While an order runs, it reads them.
    fn check_link(&self) -> Result<(), BrokerError> {
        match self.updates.try_lock() {
            Ok(updates) => self.pump(updates.as_ref().ok_or_else(not_connected)?)?,
            Err(TryLockError::WouldBlock) => {}
            Err(TryLockError::Poisoned(_)) => {
                return Err(BrokerError::Other(
                    "order-update stream lock poisoned".into(),
                ));
            }
        }
        self.require_reliable()
    }

    /// Fetch the open orders of this client id.
    ///
    /// These are the orders that [`cancel_order`](Self::cancel_order) can
    /// address. [`all_open_orders`](Self::all_open_orders) also lists the others.
    pub fn open_orders(&self) -> Result<Vec<BrokerOrderStatus>, BrokerError> {
        let (own, others) = self.open_orders_by_sender()?;
        if !others.is_empty() {
            warn!(
                "{} open orders belong to other API clients or to TWS and are left out",
                others.len()
            );
        }
        Ok(own)
    }

    /// Fetch the open orders of the account that other API clients or TWS sent.
    ///
    /// Only their sender can cancel them. For client 0, an order from TWS is one
    /// of them too as long as it has no order id of the API.
    pub fn open_orders_of_others(&self) -> Result<Vec<BrokerOrderStatus>, BrokerError> {
        let (_, others) = self.open_orders_by_sender()?;
        Ok(others)
    }

    /// The open orders that this client can cancel and those of others, from one answer.
    fn open_orders_by_sender(
        &self,
    ) -> Result<(Vec<BrokerOrderStatus>, Vec<BrokerOrderStatus>), BrokerError> {
        let (mut own, mut others) = (Vec::new(), Vec::new());
        for order in self.all_open_orders()? {
            if order.is_addressable_by(self.client_id) {
                own.push(order.status);
            } else {
                others.push(order.status);
            }
        }
        Ok((own, others))
    }

    /// Fetch every open order of the account, from all API clients and TWS.
    ///
    /// # Errors
    ///
    /// Returns an error when the list is not complete.
    pub fn all_open_orders(&self) -> Result<Vec<IbkrOpenOrder>, BrokerError> {
        let updates = self.lock_updates()?;
        let updates = updates.as_ref().ok_or_else(not_connected)?;
        self.pump(updates)?;
        self.require_reliable()?;

        // This channel only tells when the answer is complete: an order with a
        // stream of its own is missing here and old reports can be left over.
        // The order-update stream carries every order, before the end marker.
        //
        // The channel can also hold an end marker from before this call. So ask
        // twice and drop what waits in between: the marker that ends the second
        // wait then belongs to one of these two answers, and both are new.
        self.request_open_orders()
            .and_then(|()| self.request_open_orders())
            .inspect_err(|_| self.mark_unreliable())?;

        let mut book = OpenOrderBook::default();
        while let Some(update) = self.next_update(updates, Duration::ZERO)? {
            self.note(&update)?;
            book.apply(&update)?;
        }
        self.require_reliable()?;
        let open = book.into_open_orders(self.account.as_deref())?;
        let own = open
            .iter()
            .filter(|order| order.is_addressable_by(self.client_id));
        self.lock_listed()?
            .extend(own.filter_map(|order| i32::try_from(order.status.id.0 as i64).ok()));
        Ok(open)
    }

    /// Request the open orders, wait for an end marker, and drop every other
    /// marker that waits already.
    fn request_open_orders(&self) -> Result<(), BrokerError> {
        let answers = self.inner()?.all_open_orders().map_err(|e| {
            BrokerError::Connection(format!("failed to request open orders: {}", redacted(&e)))
        })?;
        wait_for_stream_end(&answers, QUERY_TIMEOUT, "open orders", |_| ())?;
        loop {
            let started = Instant::now();
            // `None` before the time is over is one more marker.
            let more = answers.next_timeout(MARKER_WAIT).is_some();
            if let Some(e) = answers.error() {
                return Err(incomplete("open orders", Some(e)));
            }
            if !more && started.elapsed() >= MARKER_WAIT {
                return Ok(());
            }
        }
    }

    /// Look up an order by the client order id that was sent with it.
    ///
    /// Reads the open orders, then the executions and the completed orders of
    /// the current trading day. `Ok(None)` means that IBKR knows no such order
    /// for that period.
    ///
    /// An average price of 0 means that IBKR did not list all the executions.
    /// While IBKR corrects an execution, the quantity and the price can be those
    /// from before the correction, unless a completed record names the quantity.
    ///
    /// Compare `filled_quantity` with the size of the order: when IBKR lists
    /// executions but no completed record, the state is `Cancelled` even if the
    /// order filled in full.
    ///
    /// # Errors
    ///
    /// Also when an open order or an execution with this client order id is from
    /// another API client. IBKR does not name the client of a completed order. So
    /// the id must be one that only this client uses.
    ///
    /// Also when the order was open during the look and IBKR does not tell how it
    /// ended, when the executions hold more shares than an open order or a completed
    /// record can have, and when several orders carry the client order id and one answer cannot
    /// describe them: several open ones, several finished ones, or executions
    /// whose order IBKR does not name next to an order that it names.
    pub fn find_order(
        &self,
        symbol: &Symbol,
        client_order_id: &str,
    ) -> Result<Option<BrokerOrderStatus>, BrokerError> {
        // The order can arrive, fill and end while the reads run, so no single
        // read tells its state. One round of reads does when the list of open
        // orders shows the same before and after it.
        let (mut is_known, mut has_reread) = (false, false);
        // An order of an earlier round can be in no list now.
        let mut seen = BTreeSet::new();
        let started = Instant::now();
        for round in 0..LOOKUP_ROUNDS {
            if round > 0 {
                // A slow gateway gets no more rounds after this time.
                if started.elapsed() >= QUERY_TIMEOUT {
                    break;
                }
                std::thread::sleep(LOOKUP_PAUSE);
            }
            let before = self.open_order_of(symbol, client_order_id)?;
            let (fills, mut perm_ids, completed) = {
                let updates = self.lock_updates()?;
                let updates = updates.as_ref().ok_or_else(not_connected)?;
                let (fills, perm_ids) = self.executions_of(updates, symbol, client_order_id)?;
                let completed = self.completed_order(symbol, client_order_id)?;
                self.pump(updates)?;
                self.require_reliable()?;
                (fills, perm_ids, completed)
            };
            let open = self.open_order_of(symbol, client_order_id)?;

            let number = |order: &IbkrOpenOrder| order.perm_id;
            perm_ids.extend(completed.as_ref().map(|data| data.order.perm_id));
            // One answer cannot describe two orders: their fills would be mixed.
            // 0 means that IBKR did not tell the number. In one round it can be
            // any order. Later the same order can have its number.
            seen.extend(perm_ids.iter().chain(before.as_ref().map(|o| &o.perm_id)));
            seen.extend(open.as_ref().map(number));
            seen.remove(&0);
            if seen.len() > 1 {
                return Err(ambiguous(symbol, client_order_id, seen.len()));
            }
            let is_same = before.as_ref().map(number) == open.as_ref().map(number);
            // A fill of an order that is in no list: it was over before this
            // round only when an earlier round knew the order.
            let is_over = open.is_some() || completed.is_some() || is_known;
            is_known = is_known || before.is_some() || open.is_some() || fills.filled() > 0.0;
            if !is_same || (is_known && !is_over) {
                continue;
            }
            perm_ids.extend(open.as_ref().map(number));
            if perm_ids.len() > 1 {
                return Err(ambiguous(symbol, client_order_id, perm_ids.len()));
            }
            // The record of the completed order can count a fill that came
            // after the executions were read.
            let recorded = completed.as_ref().map_or(0.0, recorded_fill);
            if open.is_none() && recorded > fills.filled() && !has_reread {
                has_reread = true;
                continue;
            }
            // IBKR corrects an execution by a new report. Until it comes, the
            // executions can hold more shares than the order.
            if open.is_none() && recorded > 0.0 && fills.filled() > recorded {
                continue;
            }
            let found = match open {
                Some(open) => match with_executions(open.status, &fills) {
                    Some(open) => Some(open),
                    None => continue,
                },
                None => finished_order(symbol, client_order_id, &fills, completed),
            };
            // "No such order" is wrong for an order that was open a moment ago.
            if found.is_some() || !is_known {
                return Ok(found);
            }
        }
        Err(BrokerError::Connection(format!(
            "IBKR has no settled record of the order {client_order_id} in {symbol} yet: \
             look it up again"
        )))
    }

    /// The one open order with this client order id.
    fn open_order_of(
        &self,
        symbol: &Symbol,
        client_order_id: &str,
    ) -> Result<Option<IbkrOpenOrder>, BrokerError> {
        let mut open = self.all_open_orders()?;
        open.retain(|order| {
            order.is_usd_stock
                && order.status.client_order_id.as_deref() == Some(client_order_id)
                && order.status.symbol == Some(*symbol)
        });
        if open.len() > 1 {
            return Err(ambiguous(symbol, client_order_id, open.len()));
        }
        if let Some(order) = open.first() {
            self.require_own(symbol, client_order_id, order.client_id)?;
        }
        Ok(open.pop())
    }

    /// Refuse an order that another API client sent with the id of ours. It proves
    /// nothing about ours, which can still be on its way.
    fn require_own(
        &self,
        symbol: &Symbol,
        client_order_id: &str,
        sender: i32,
    ) -> Result<(), BrokerError> {
        if sender == self.client_id {
            return Ok(());
        }
        Err(BrokerError::Order(format!(
            "an order in {symbol} with the client order id {client_order_id} was sent by API \
             client {sender}, not by client {}: look it up in TWS",
            self.client_id
        )))
    }

    /// Executions of the current day for one client order id, and IBKR's own
    /// numbers of the orders that they belong to.
    fn executions_of(
        &self,
        updates: &Subscription<OrderUpdate>,
        symbol: &Symbol,
        client_order_id: &str,
    ) -> Result<(OrderTracker, BTreeSet<i32>), BrokerError> {
        self.pump(updates)?;
        let filter = ExecutionFilter {
            account_code: self.account.clone().unwrap_or_default(),
            ..ExecutionFilter::default()
        };
        let subscription = self.inner()?.executions(filter).map_err(|e| {
            BrokerError::Connection(format!("failed to request executions: {}", redacted(&e)))
        })?;
        wait_for_stream_end(&subscription, QUERY_TIMEOUT, "executions", |_| ())
            .inspect_err(|_| self.mark_unreliable())?;

        let mut fills = OrderTracker::new(0.0);
        let mut perm_ids = BTreeSet::new();
        while let Some(update) = self.next_update(updates, Duration::ZERO)? {
            self.note(&update)?;
            if let OrderUpdate::ExecutionData(data) = &update
                && data.execution.order_reference == client_order_id
                && is_stock_in(&data.contract, symbol)
                // The request names the account, but this stream has the
                // reports of the whole login.
                && self.is_our_account(&data.execution.account_number)
            {
                self.require_own(symbol, client_order_id, data.execution.client_id)?;
                perm_ids.insert(data.execution.perm_id);
                fills.apply(&OrderEvent::Execution {
                    id: data.execution.execution_id.clone(),
                    shares: data.execution.shares,
                    price: data.execution.price,
                });
            }
        }
        Ok((fills, perm_ids))
    }

    /// Completed orders come from every account of the login.
    fn completed_order(
        &self,
        symbol: &Symbol,
        client_order_id: &str,
    ) -> Result<Option<OrderData>, BrokerError> {
        let subscription = self.inner()?.completed_orders(false).map_err(|e| {
            BrokerError::Connection(format!(
                "failed to request completed orders: {}",
                redacted(&e)
            ))
        })?;
        let mut found: Vec<OrderData> = Vec::new();
        wait_for_stream_end(&subscription, QUERY_TIMEOUT, "completed orders", |update| {
            if let ibapi::orders::Orders::OrderData(data) = update
                && data.order.order_ref == client_order_id
                && is_stock_in(&data.contract, symbol)
                && self.is_our_account(&data.order.account)
            {
                found.retain(|known| known.order.perm_id != data.order.perm_id);
                found.push(data);
            }
        })
        .inspect_err(|_| self.mark_unreliable())?;
        if found.len() > 1 {
            return Err(ambiguous(symbol, client_order_id, found.len()));
        }
        Ok(found.pop())
    }

    fn is_our_account(&self, account: &str) -> bool {
        is_account(self.account.as_deref(), account)
    }

    /// Fetch account summary (equity, cash, buying power).
    ///
    /// # Errors
    ///
    /// Returns an error when a value is missing, is not a number or is not in
    /// US dollars, or when the login has several accounts and none is set.
    pub fn account_summary(&self) -> Result<Account, BrokerError> {
        self.check_link()?;
        self.require_an_account()?;
        let group = AccountGroup("All".to_string());
        let subscription = self
            .inner()?
            .account_summary(&group, &ACCOUNT_TAGS)
            .map_err(|e| {
                BrokerError::Connection(format!(
                    "failed to request account summary: {}",
                    redacted(&e)
                ))
            })?;

        let summaries = read_until(&subscription, QUERY_TIMEOUT, "account summary", |update| {
            matches!(update, AccountSummaryResult::End)
        })?;
        self.check_link()?;
        account_from_summaries(summaries, self.account.as_deref())
    }

    /// Fetch a live quote for a symbol.
    ///
    /// Without a bid and an ask, the price is that of the last trade, and
    /// `timestamp` is the time of that trade. It is 1970 when IBKR does not
    /// tell the time, so the quote counts as stale.
    ///
    /// # Errors
    ///
    /// Also when trading in the symbol is halted.
    pub fn quote(&self, symbol: &Symbol) -> Result<Quote, BrokerError> {
        self.check_link()?;
        let contract = Contract::stock(symbol.as_str()).build();
        let subscription = self
            .inner()?
            .market_data(&contract)
            .snapshot()
            .subscribe()
            .map_err(|e| {
                BrokerError::Connection(format!("market data request failed: {}", redacted(&e)))
            })?;

        // A snapshot without an end marker is still usable when it has a price.
        let deadline = Instant::now() + QUOTE_TIMEOUT;
        let quote = quote_from_ticks(
            symbol,
            std::iter::from_fn(|| {
                subscription.next_timeout(deadline.saturating_duration_since(Instant::now()))
            }),
        )?;
        self.check_link()?;

        if let Some(best_quote) = best_quote_from_quote(&quote) {
            self.cache_best_quote(*symbol, best_quote)?;
        }

        Ok(quote)
    }

    /// Fetch bid/ask midpoint price for a symbol, in cents.
    pub fn mid_price(&self, symbol: &Symbol) -> Result<i64, BrokerError> {
        let q = self.quote(symbol)?;
        mid_cents(&q)
    }

    /// Fetch live prices (bid/ask midpoint) for a set of symbols.
    pub fn prices(&self, symbols: &[Symbol]) -> Result<Vec<(Symbol, i64)>, BrokerError> {
        let mut prices = Vec::with_capacity(symbols.len());
        for &sym in symbols {
            let mid = self.mid_price(&sym)?;
            debug!("{}: ${:.2}", sym, mid as f64 / 100.0);
            prices.push((sym, mid));
        }
        Ok(prices)
    }
}

impl Drop for IbkrClient {
    fn drop(&mut self) {
        self.close();
    }
}

/// The live connection of one order, for [`tracker::wait_for_end`].
struct LiveWire<'a> {
    client: &'a IbkrClient,
    updates: &'a Subscription<OrderUpdate>,
    order_id: i32,
    notices: NoticeStreams,
    queue: VecDeque<OrderEvent>,
    started: Instant,
    stop: &'a dyn Fn() -> bool,
}

impl LiveWire<'_> {
    fn queue_notices(&mut self) {
        while let Some(notice) = self.notices.next_due() {
            self.queue.push_back(notice);
        }
    }
}

impl OrderWire for LiveWire<'_> {
    fn poll(&mut self, wait: Duration) -> Poll {
        if let Some(event) = self.queue.pop_front() {
            return Poll::Event(event);
        }
        // Read the connection state before the reports. Then an empty stream
        // proves that no report from before the break is left.
        let connected = self.client.is_connected();
        let update = match self.client.next_update(self.updates, wait) {
            Ok(update) => update,
            Err(e) => return Poll::Lost(redact_ids(&e.to_string())),
        };
        let idle = update.is_none();
        // The order of the messages decides: a status before the refusal can miss
        // a fill, and a status after it is the end.
        let intact = self.notices.collect(self.client.client_id);
        self.queue_notices();
        if let Some(update) = update {
            if let Err(e) = self.client.note(&update) {
                return Poll::Lost(redact_ids(&e.to_string()));
            }
            if let OrderUpdate::Message(notice) = &update
                && is_connection_lost(notice.code)
            {
                let text = redact_ids(&notice.message);
                return Poll::Lost(format!("[{}] {text}", notice.code));
            }
            if let Some((id, event)) = order_event(&update, self.client.client_id)
                && id.is_none_or(|id| id == self.order_id)
            {
                self.notices.count(&event);
                self.queue.push_back(event);
                self.queue_notices();
            }
        }
        if let Some(event) = self.queue.pop_front() {
            return Poll::Event(event);
        }
        if idle && !(connected && intact) {
            self.client.mark_unreliable();
            return Poll::Lost("the socket to TWS/Gateway closed".into());
        }
        Poll::Idle
    }

    fn cancel(&mut self) -> Result<(), BrokerError> {
        let stream = self
            .client
            .inner()?
            .cancel_order(self.order_id, "")
            .map_err(|e| BrokerError::Connection(redacted(&e)))?;
        self.notices.cancels.push(stream);
        Ok(())
    }

    fn elapsed(&self) -> Duration {
        self.started.elapsed()
    }

    fn stop_requested(&self) -> bool {
        (self.stop)()
    }
}

/// Replace every IBKR account number in a broker message, such as `U1234567`
/// or `DU1234567`. These messages reach the log.
fn redact_ids(text: &str) -> String {
    let is_account = |word: &str| {
        let digits = word.trim_start_matches(|c: char| c.is_ascii_uppercase());
        (1..=3).contains(&(word.len() - digits.len()))
            && digits.len() >= 5
            && digits.bytes().all(|b| b.is_ascii_digit())
    };
    text.split_inclusive(|c: char| !c.is_ascii_alphanumeric())
        .map(|part| {
            let word = part.trim_end_matches(|c: char| !c.is_ascii_alphanumeric());
            if is_account(word) {
                format!("<account>{}", &part[word.len()..])
            } else {
                part.to_string()
            }
        })
        .collect()
}

/// The text of an `ibapi` error without account numbers.
fn redacted(error: &ibapi::Error) -> String {
    redact_ids(&error.to_string())
}

/// True when `ibapi` refused the order itself, so nothing went to the socket.
fn fails_before_send(error: &ibapi::Error) -> bool {
    matches!(
        error,
        ibapi::Error::ServerVersion(..)
            | ibapi::Error::InvalidArgument(_)
            | ibapi::Error::NotImplemented
            | ibapi::Error::Simple(_)
    )
}

/// The part of a report that matters to one order of `client_id`.
///
/// Order ids repeat across API clients, so reports of other clients are left
/// out. A commission names only the execution; its order id is `None`.
fn order_event(update: &OrderUpdate, client_id: i32) -> Option<(Option<i32>, OrderEvent)> {
    match update {
        OrderUpdate::OrderStatus(s) if s.client_id == client_id => Some((
            Some(s.order_id),
            OrderEvent::Status {
                status: s.status.clone(),
                filled: s.filled,
                avg_price: s.average_fill_price,
            },
        )),
        OrderUpdate::ExecutionData(data) if data.execution.client_id == client_id => Some((
            Some(data.execution.order_id),
            OrderEvent::Execution {
                id: data.execution.execution_id.clone(),
                shares: data.execution.shares,
                price: data.execution.price,
            },
        )),
        OrderUpdate::CommissionReport(report) => Some((
            None,
            OrderEvent::Commission {
                execution_id: report.execution_id.clone(),
                amount: report.commission,
            },
        )),
        _ => None,
    }
}

fn sent_order_status(order_id: i32, order: &SentOrder) -> Result<BrokerOrderStatus, BrokerError> {
    let filled = order.tracker.filled();
    Ok(BrokerOrderStatus {
        id: OrderId(order_id as u64),
        symbol: Some(order.symbol),
        status: order.tracker.state(),
        filled_quantity: filled.round() as u64,
        remaining_quantity: (order.tracker.total() - filled).max(0.0).round() as u64,
        avg_fill_price_cents: f64_cents_checked(
            order.tracker.avg_price(),
            "ibkr order.average_fill_price",
        )?,
        client_order_id: order.client_order_id.clone(),
    })
}

/// The answer to an open-order request, folded by order.
#[derive(Default)]
struct OpenOrderBook {
    orders: HashMap<OrderKey, IbkrOpenOrder>,
    statuses: HashMap<OrderKey, OrderStatus>,
}

/// IBKR's permanent id, or the client and order id while there is none.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum OrderKey {
    Permanent(i32),
    Client(i32, i32),
}

impl OrderKey {
    fn new(perm_id: i32, client_id: i32, order_id: i32) -> Self {
        if perm_id != 0 {
            Self::Permanent(perm_id)
        } else {
            Self::Client(client_id, order_id)
        }
    }
}

impl OpenOrderBook {
    fn apply(&mut self, update: &OrderUpdate) -> Result<(), BrokerError> {
        match update {
            OrderUpdate::OpenOrder(data) => {
                let key = OrderKey::new(data.order.perm_id, data.order.client_id, data.order_id);
                self.orders.insert(
                    key,
                    IbkrOpenOrder {
                        client_id: data.order.client_id,
                        perm_id: data.order.perm_id,
                        account: data.order.account.clone(),
                        is_usd_stock: is_usd_stock(&data.contract),
                        status: broker_order_status_from_order_data(data)?,
                    },
                );
            }
            OrderUpdate::OrderStatus(status) => {
                let key = OrderKey::new(status.perm_id, status.client_id, status.order_id);
                self.statuses.insert(key, status.clone());
            }
            _ => {}
        }
        Ok(())
    }

    /// # Errors
    ///
    /// Returns an error when the newest report of an order cannot be read: the
    /// older one could hide that the order is live.
    fn into_open_orders(self, account: Option<&str>) -> Result<Vec<IbkrOpenOrder>, BrokerError> {
        let Self { orders, statuses } = self;
        let mut open = Vec::new();
        for (key, mut order) in orders {
            if !is_account(account, &order.account) {
                continue;
            }
            if let Some(latest) = statuses.get(&key) {
                order.status = BrokerOrderStatus {
                    symbol: order.status.symbol,
                    client_order_id: order.status.client_order_id.take(),
                    ..broker_order_status_from_ibkr_parts(
                        latest.order_id,
                        &latest.status,
                        latest.filled,
                        latest.remaining,
                        latest.average_fill_price,
                    )?
                };
            }
            if order.status.is_live() {
                open.push(order);
            }
        }
        open.sort_by_key(|order| (order.client_id, order.status.id.0, order.perm_id));
        Ok(open)
    }
}

/// Several orders carry one client order id.
fn ambiguous(symbol: &Symbol, client_order_id: &str, count: usize) -> BrokerError {
    BrokerError::Order(format!(
        "{count} orders in {symbol} carry the client order id {client_order_id}: \
         look them up in TWS"
    ))
}

/// True for a report of `wanted`. A report without an account counts too.
fn is_account(wanted: Option<&str>, reported: &str) -> bool {
    wanted.is_none_or(|wanted| reported.is_empty() || reported == wanted)
}

/// Id for a new order: the local counter, or one above every id in a report.
fn new_order_id(counter: i32, highest_seen: i32) -> Result<i32, BrokerError> {
    highest_seen
        .checked_add(1)
        .map(|above| above.max(counter))
        .ok_or_else(|| BrokerError::Order("there is no free IBKR order id left".into()))
}

/// The filled shares in the record of a completed order.
fn recorded_fill(completed: &OrderData) -> f64 {
    Some(completed.order.filled_quantity)
        .filter(|quantity| quantity.is_finite() && *quantity < 1e15)
        .unwrap_or(0.0)
}

/// Add the executions that the last status of an open order does not count yet.
/// When both count the same shares, the executions have the corrected price.
///
/// `None` when the executions name the full size: an open order has shares left,
/// so the list or an execution is old.
fn with_executions(open: BrokerOrderStatus, fills: &OrderTracker) -> Option<BrokerOrderStatus> {
    let executed = fills.filled().round() as u64;
    if executed == 0 || executed < open.filled_quantity {
        return Some(open);
    }
    let total = open.filled_quantity + open.remaining_quantity;
    if executed >= total {
        return None;
    }
    Some(BrokerOrderStatus {
        status: match open.status {
            OrderState::Held => OrderState::Held,
            _ => OrderState::PartiallyFilled,
        },
        filled_quantity: executed,
        remaining_quantity: total - executed,
        avg_fill_price_cents: average_cents(fills),
        ..open
    })
}

fn average_cents(fills: &OrderTracker) -> i64 {
    f64_cents_checked(fills.avg_price(), "ibkr execution.price").unwrap_or(0)
}

/// Build the state of a finished order from its executions and its completed record.
fn finished_order(
    symbol: &Symbol,
    client_order_id: &str,
    fills: &OrderTracker,
    completed: Option<OrderData>,
) -> Option<BrokerOrderStatus> {
    let executed = fills.filled();
    if executed <= 0.0 && completed.is_none() {
        return None;
    }
    let (order_id, total, text) = match &completed {
        Some(data) => (
            data.order_id.max(0) as u64,
            data.order.total_quantity,
            data.order_state.status.as_str(),
        ),
        None => (0, 0.0, ""),
    };
    let filled = executed.max(completed.as_ref().map_or(0.0, recorded_fill));
    let status = match text {
        "Filled" => OrderState::Filled,
        // The last fill can pass a cancel request on its way.
        _ if total > 0.0 && filled >= total => OrderState::Filled,
        // It was not in the list of open orders, so it is refused, not held.
        "Inactive" => OrderState::Rejected,
        // Also for executions without a completed record. The order is not open
        // any more, so what it filled is final, but its size is not known here.
        _ => OrderState::Cancelled,
    };
    Some(BrokerOrderStatus {
        id: OrderId(order_id),
        symbol: Some(*symbol),
        status,
        filled_quantity: filled.round() as u64,
        remaining_quantity: (total - filled).max(0.0).round() as u64,
        // The price of some shares is not the price of all of them.
        avg_fill_price_cents: if executed >= filled {
            average_cents(fills)
        } else {
            0
        },
        client_order_id: Some(client_order_id.to_string()),
    })
}

/// Read a request stream up to and including the item that ends it.
fn read_until<S: TimedStream>(
    subscription: &S,
    timeout: Duration,
    what: &str,
    is_end: impl Fn(&S::Item) -> bool,
) -> Result<Vec<S::Item>, BrokerError> {
    let deadline = Instant::now() + timeout;
    let mut items = Vec::new();
    loop {
        match subscription.next_within(deadline.saturating_duration_since(Instant::now())) {
            Some(item) => {
                let end = is_end(&item);
                items.push(item);
                if end {
                    return Ok(items);
                }
            }
            None => {
                return Err(incomplete(what, subscription.failure()));
            }
        }
    }
}

/// Read a request stream until `ibapi` reports its end.
fn wait_for_stream_end<S: TimedStream>(
    subscription: &S,
    timeout: Duration,
    what: &str,
    mut each: impl FnMut(S::Item),
) -> Result<(), BrokerError> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(item) =
            subscription.next_within(deadline.saturating_duration_since(Instant::now()))
        {
            each(item);
            continue;
        }
        let failure = subscription.failure();
        // `None` stands for the end, a failure or a timeout.
        if failure.is_none() && Instant::now() < deadline {
            return Ok(());
        }
        return Err(incomplete(what, failure));
    }
}

fn incomplete(what: &str, failure: Option<ibapi::Error>) -> BrokerError {
    match failure {
        Some(e) => BrokerError::Connection(format!(
            "the {what} answer is not complete: {}",
            redacted(&e)
        )),
        None => BrokerError::Connection(format!("the {what} answer is not complete: timeout")),
    }
}

/// A stream that can be read with a time limit.
trait TimedStream {
    type Item;
    fn next_within(&self, wait: Duration) -> Option<Self::Item>;
    fn failure(&self) -> Option<ibapi::Error>;
}

macro_rules! timed_stream {
    ($($item:ty),+) => {$(
        impl TimedStream for Subscription<$item> {
            type Item = $item;
            fn next_within(&self, wait: Duration) -> Option<$item> {
                self.next_timeout(wait)
            }
            fn failure(&self) -> Option<ibapi::Error> {
                self.error()
            }
        }
    )+};
}
timed_stream!(
    PositionUpdate,
    AccountSummaryResult,
    ibapi::orders::Orders,
    ibapi::orders::Executions
);

fn is_usd_stock(contract: &Contract) -> bool {
    contract.security_type == SecurityType::Stock && contract.currency.to_string() == "USD"
}

/// True for the contract that this crate sends orders for: the stock in US dollars.
fn is_stock_in(contract: &Contract, symbol: &Symbol) -> bool {
    is_usd_stock(contract) && contract.symbol.to_string() == symbol.as_str()
}

/// Fail when the items belong to several accounts and none is chosen.
fn require_one_account<'a>(accounts: impl IntoIterator<Item = &'a str>) -> Result<(), BrokerError> {
    let distinct: HashSet<&str> = accounts.into_iter().filter(|a| !a.is_empty()).collect();
    if distinct.len() > 1 {
        return Err(BrokerError::Other(format!(
            "the login has {} accounts; set the account id",
            distinct.len()
        )));
    }
    Ok(())
}

/// Fold a complete position answer into broker positions.
///
/// Symbols over 8 bytes, options and other currencies are only named.
fn positions_from_updates(
    updates: impl IntoIterator<Item = PositionUpdate>,
    account: Option<&str>,
) -> Result<IbkrPositions, BrokerError> {
    let mut complete = false;
    let mut held = Vec::new();
    for update in updates {
        match update {
            PositionUpdate::Position(pos) => held.push(pos),
            PositionUpdate::PositionEnd => {
                complete = true;
                break;
            }
        }
    }
    if !complete {
        return Err(incomplete("positions", None));
    }
    match account {
        Some(account) => held.retain(|pos| pos.account == account),
        None => require_one_account(held.iter().map(|pos| pos.account.as_str()))?,
    }

    let mut positions: Vec<Position> = Vec::with_capacity(held.len());
    let mut left_out: Vec<(i32, String)> = Vec::new();
    for pos in &held {
        if !pos.position.is_finite() {
            return Err(BrokerError::NonFiniteValue {
                field: "ibkr position.position",
                value: pos.position,
            });
        }
        let contract = &pos.contract;
        let symbol = Symbol::try_new(contract.symbol.as_str()).filter(|_| is_usd_stock(contract));
        let Some(symbol) = symbol else {
            let key = (
                contract.contract_id,
                format!(
                    "{} ({} in {})",
                    contract.symbol, contract.security_type, contract.currency
                ),
            );
            // The last report of a position holds, here too.
            left_out.retain(|known| *known != key);
            if pos.position != 0.0 {
                left_out.push(key);
            }
            continue;
        };
        if pos.position.fract() != 0.0 {
            warn!("The position in {symbol} has a fraction of a share, which is left out");
        }
        let quantity = pos.position as i64;
        let avg_cost_cents = f64_cents_checked(pos.average_cost, "ibkr position.average_cost")?;
        let position = Position {
            symbol,
            quantity,
            avg_cost_cents,
            market_value_cents: quantity.abs().saturating_mul(avg_cost_cents), // approximate
            unrealized_pnl_cents: 0, // would need live prices for exact value
        };
        // IBKR can repeat a position that changed during the answer: the last one holds.
        match positions.iter_mut().find(|known| known.symbol == symbol) {
            Some(known) => *known = position,
            None => positions.push(position),
        }
    }
    let left_out: Vec<String> = left_out.into_iter().map(|(_, name)| name).collect();
    if !left_out.is_empty() {
        warn!("Positions left out: {}", left_out.join(", "));
    }

    // Demoted to debug in S7: the position count is a coarse
    // signal of account activity and shouldn't appear in
    // aggregated info-level logs.
    debug!("Fetched {} positions", positions.len());
    Ok(IbkrPositions {
        positions,
        left_out,
    })
}

/// Account values that every summary must hold.
const ACCOUNT_TAGS: [&str; 3] = ["NetLiquidation", "TotalCashValue", "BuyingPower"];

/// Build the account from a complete account-summary answer.
fn account_from_summaries(
    summaries: impl IntoIterator<Item = AccountSummaryResult>,
    account: Option<&str>,
) -> Result<Account, BrokerError> {
    let mut complete = false;
    let mut rows = Vec::new();
    for result in summaries {
        match result {
            AccountSummaryResult::Summary(row) => rows.push(row),
            AccountSummaryResult::End => {
                complete = true;
                break;
            }
        }
    }
    if !complete {
        return Err(incomplete("account summary", None));
    }
    match account {
        Some(account) => {
            rows.retain(|row| row.account == account);
            if rows.is_empty() {
                return Err(BrokerError::Other(
                    "the configured account is not an account of this login".into(),
                ));
            }
        }
        None => require_one_account(rows.iter().map(|row| row.account.as_str()))?,
    }

    let value = |tag: &'static str| -> Result<f64, BrokerError> {
        let row = rows
            .iter()
            .find(|row| row.tag == tag)
            .ok_or_else(|| BrokerError::Other(format!("the account summary has no {tag}")))?;
        // Prices are in US dollars, so another base currency gives wrong sizes.
        if row.currency != "USD" {
            return Err(BrokerError::Other(format!(
                "{tag} is in '{}', but only US-dollar accounts are supported",
                row.currency
            )));
        }
        row.value
            .trim()
            .parse()
            .map_err(|_| BrokerError::Other(format!("{tag} is not a number: '{}'", row.value)))
    };
    let equity = value("NetLiquidation")?;
    let cash = value("TotalCashValue")?;
    let buying_power = value("BuyingPower")?;

    // Equity, cash and buying power are financial PII: never log them above debug.
    debug!("Account: equity=${equity:.2}, cash=${cash:.2}, buying_power=${buying_power:.2}");

    Ok(Account {
        equity_cents: f64_cents_checked(equity, "ibkr NetLiquidation")?,
        cash_cents: f64_cents_checked(cash, "ibkr TotalCashValue")?,
        buying_power_cents: f64_cents_checked(buying_power, "ibkr BuyingPower")?,
        gross_position_value_cents: f64_cents_checked(equity - cash, "ibkr gross_position_value")?,
    })
}

/// Build a quote from a snapshot tick stream.
fn quote_from_ticks(
    symbol: &Symbol,
    ticks: impl IntoIterator<Item = TickTypes>,
) -> Result<Quote, BrokerError> {
    let mut bid = None;
    let mut ask = None;
    let mut last = None;
    let mut last_trade = SystemTime::UNIX_EPOCH;

    for tick in ticks {
        match tick {
            // 1 is a general halt, 2 a volatility pause.
            TickTypes::Generic(tick) if tick.tick_type == TickType::Halted && tick.value > 0.0 => {
                return Err(BrokerError::Other(format!("trading in {symbol} is halted")));
            }
            TickTypes::String(tick) if tick.tick_type == TickType::LastTimestamp => {
                last_trade = tick
                    .value
                    .trim()
                    .parse()
                    .ok()
                    .and_then(|secs| SystemTime::UNIX_EPOCH.checked_add(Duration::from_secs(secs)))
                    .unwrap_or(SystemTime::UNIX_EPOCH);
            }
            TickTypes::Price(price_tick) => match price_tick.tick_type {
                TickType::Bid => bid = Some(price_tick.price),
                TickType::Ask => ask = Some(price_tick.price),
                TickType::Last => last = Some(price_tick.price),
                _ => {}
            },
            TickTypes::PriceSize(ps) => match ps.price_tick_type {
                TickType::Bid => bid = Some(ps.price),
                TickType::Ask => ask = Some(ps.price),
                TickType::Last => last = Some(ps.price),
                _ => {}
            },
            TickTypes::SnapshotEnd => break,
            _ => {}
        }
    }

    let bid_cents = bid
        .map(|b| f64_cents_checked(b, "ibkr tick.bid"))
        .transpose()?
        .unwrap_or(0);
    let ask_cents = ask
        .map(|a| f64_cents_checked(a, "ibkr tick.ask"))
        .transpose()?
        .unwrap_or(0);
    let last_cents = last
        .map(|l| f64_cents_checked(l, "ibkr tick.last"))
        .transpose()?
        .unwrap_or(0);

    // Require at least one valid price
    if bid_cents <= 0 && ask_cents <= 0 && last_cents <= 0 {
        return Err(BrokerError::Connection("no valid price received".into()));
    }

    Ok(Quote {
        symbol: *symbol,
        bid_cents,
        ask_cents,
        last_cents,
        volume: 0, // snapshot doesn't provide volume
        // A snapshot sends the bid and the ask only while they are live. The last
        // price can be from the day before.
        timestamp: if bid_cents > 0 || ask_cents > 0 {
            SystemTime::now()
        } else {
            last_trade
        },
    })
}

/// Bid/ask midpoint in cents, falling back to one side, then to the last price.
fn mid_cents(q: &Quote) -> Result<i64, BrokerError> {
    let mid = match (q.bid_cents, q.ask_cents) {
        (b, a) if b > 0 && a > 0 => b + (a - b) / 2,
        (b, _) if b > 0 => b,
        (_, a) if a > 0 => a,
        _ => q.last_cents,
    };
    if mid <= 0 {
        return Err(BrokerError::Connection("no valid price received".into()));
    }
    Ok(mid)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ibapi::accounts::{AccountSummary, Position as IbPosition};
    use ibapi::market_data::realtime::{TickPrice, TickPriceSize};
    use std::time::SystemTime;

    fn summary(tag: &str, value: &str) -> AccountSummaryResult {
        AccountSummaryResult::Summary(AccountSummary {
            tag: tag.to_string(),
            value: value.to_string(),
            currency: "USD".to_string(),
            ..Default::default()
        })
    }

    /// IBKR can correct a price without a new status for the order.
    #[test]
    fn an_open_order_takes_the_corrected_price_of_its_executions() {
        let open = BrokerOrderStatus {
            id: OrderId(7),
            status: OrderState::PartiallyFilled,
            filled_quantity: 40,
            remaining_quantity: 60,
            avg_fill_price_cents: 10_000,
            symbol: Some(Symbol::new("AAPL")),
            client_order_id: None,
        };
        let look = |executions: &[(&str, f64, f64)]| {
            let mut fills = OrderTracker::new(0.0);
            for &(id, shares, price) in executions {
                fills.apply(&OrderEvent::Execution {
                    id: id.into(),
                    shares,
                    price,
                });
            }
            let found = with_executions(open.clone(), &fills)?;
            assert_eq!(found.status, OrderState::PartiallyFilled);
            Some((found.filled_quantity, found.avg_fill_price_cents))
        };
        let first = ("1.1.01", 40.0, 100.0);
        assert_eq!(look(&[first, ("1.1.02", 40.0, 99.0)]), Some((40, 9_900)));
        // Fewer shares than the status counts: an execution is missing.
        assert_eq!(look(&[("1.1.01", 30.0, 99.0)]), Some((40, 10_000)));
        assert_eq!(look(&[]), Some((40, 10_000)));
        assert_eq!(look(&[first, ("2.1.01", 20.0, 103.0)]), Some((60, 10_100)));
        // The full size, but the order is open: neither number is sure.
        assert_eq!(look(&[first, ("2.1.01", 60.0, 103.0)]), None);
    }

    #[test]
    fn broker_messages_do_not_show_account_numbers() {
        for (text, masked) in [
            (
                "Order rejected - account U1234567: no funds",
                "Order rejected - account <account>: no funds",
            ),
            ("DU1234567", "<account>"),
            ("(DFU123456), F7654321.", "(<account>), <account>."),
            // Symbols, order numbers, versions and prices stay.
            (
                "Can't find order 1234567 for BRK2024, TLS12 at 101.25",
                "Can't find order 1234567 for BRK2024, TLS12 at 101.25",
            ),
            ("é U12345é", "é <account>é"),
            ("", ""),
        ] {
            assert_eq!(redact_ids(text), masked);
        }
    }

    #[test]
    fn account_routes_each_tag_and_derives_gross_value() {
        let account = account_from_summaries(
            vec![
                summary("NetLiquidation", "100000.00"),
                summary("TotalCashValue", "40000.00"),
                summary("BuyingPower", "250000.00"),
                summary("AvailableFunds", "1.00"),
                AccountSummaryResult::End,
                summary("NetLiquidation", "1.00"),
            ],
            None,
        )
        .unwrap();

        assert_eq!(account.equity_cents, 10_000_000);
        assert_eq!(account.cash_cents, 4_000_000);
        assert_eq!(account.buying_power_cents, 25_000_000);
        assert_eq!(account.gross_position_value_cents, 6_000_000);
    }

    #[test]
    fn account_without_an_end_or_a_readable_value_is_an_error() {
        let rows = |cash: &str| {
            vec![
                summary("NetLiquidation", "100.00"),
                summary("TotalCashValue", cash),
                summary("BuyingPower", "100.00"),
            ]
        };
        assert!(account_from_summaries(rows("40.00"), None).is_err());
        for cash in ["", "n/a", "NaN"] {
            let mut answer = rows(cash);
            answer.push(AccountSummaryResult::End);
            assert!(account_from_summaries(answer, None).is_err(), "{cash:?}");
        }
    }

    fn aapl() -> Symbol {
        Symbol::new("AAPL")
    }

    fn price(tick_type: TickType, price: f64) -> TickTypes {
        TickTypes::Price(TickPrice {
            tick_type,
            price,
            ..Default::default()
        })
    }

    fn price_size(tick_type: TickType, price: f64) -> TickTypes {
        TickTypes::PriceSize(TickPriceSize {
            price_tick_type: tick_type,
            price,
            ..Default::default()
        })
    }

    fn cents(quote: &Quote) -> (i64, i64, i64) {
        (quote.bid_cents, quote.ask_cents, quote.last_cents)
    }

    #[test]
    fn quote_reads_bid_ask_last_from_price_ticks() {
        let quote = quote_from_ticks(
            &aapl(),
            vec![
                price(TickType::Bid, 184.95),
                price(TickType::Ask, 185.05),
                price(TickType::Last, 185.00),
                TickTypes::SnapshotEnd,
            ],
        )
        .unwrap();

        assert_eq!(quote.symbol, aapl());
        assert_eq!(cents(&quote), (18_495, 18_505, 18_500));
        assert_eq!(quote.volume, 0);
        assert!(quote.timestamp <= SystemTime::now());
    }

    #[test]
    fn quote_reads_bid_ask_last_from_price_size_ticks() {
        let quote = quote_from_ticks(
            &aapl(),
            vec![
                price_size(TickType::Bid, 184.95),
                price_size(TickType::Ask, 185.05),
                price_size(TickType::Last, 185.00),
                TickTypes::SnapshotEnd,
            ],
        )
        .unwrap();

        assert_eq!(cents(&quote), (18_495, 18_505, 18_500));
    }

    #[test]
    fn quote_ignores_ticks_after_the_snapshot_end() {
        let result = quote_from_ticks(
            &aapl(),
            vec![TickTypes::SnapshotEnd, price(TickType::Bid, 99.0)],
        );

        assert!(matches!(
            result,
            Err(BrokerError::Connection(m)) if m == "no valid price received"
        ));
    }

    #[test]
    fn quote_accepts_a_single_valid_side() {
        let bid = quote_from_ticks(&aapl(), vec![price(TickType::Bid, 184.95)]).unwrap();
        assert_eq!(cents(&bid), (18_495, 0, 0));

        let ask = quote_from_ticks(&aapl(), vec![price(TickType::Ask, 185.05)]).unwrap();
        assert_eq!(cents(&ask), (0, 18_505, 0));

        let last = quote_from_ticks(&aapl(), vec![price(TickType::Last, 185.0)]).unwrap();
        assert_eq!(cents(&last), (0, 0, 18_500));
    }

    #[test]
    fn quote_without_a_positive_price_is_an_error() {
        for ticks in [
            vec![TickTypes::SnapshotEnd],
            vec![price(TickType::Bid, 0.0)],
            vec![price(TickType::Bid, 0.0), price(TickType::Ask, 0.0)],
        ] {
            let result = quote_from_ticks(&aapl(), ticks);

            assert!(matches!(
                result,
                Err(BrokerError::Connection(m)) if m == "no valid price received"
            ));
        }
    }

    #[test]
    fn positions_convert_cost_and_value_and_name_long_symbols() {
        let held = |symbol: &str, position: f64, average_cost: f64| {
            PositionUpdate::Position(IbPosition {
                contract: Contract::stock(symbol).build(),
                position,
                average_cost,
                ..Default::default()
            })
        };

        let positions = positions_from_updates(
            vec![
                held("AAPL", -10.0, 185.0),
                held("TOOLONGSYM", 5.0, 1.0),
                PositionUpdate::PositionEnd,
                held("MSFT", 1.0, 1.0),
            ],
            None,
        )
        .unwrap();

        assert_eq!(positions.left_out, ["TOOLONGSYM (STK in USD)"]);
        let positions = positions.positions;
        assert_eq!(positions.len(), 1);
        let p = &positions[0];
        assert_eq!(p.symbol, aapl());
        assert_eq!(p.quantity, -10);
        assert_eq!(p.avg_cost_cents, 18_500);
        assert_eq!(p.market_value_cents, 185_000);
        assert_eq!(p.unrealized_pnl_cents, 0);
    }

    fn quote_of(bid_cents: i64, ask_cents: i64, last_cents: i64) -> Quote {
        Quote {
            symbol: aapl(),
            bid_cents,
            ask_cents,
            last_cents,
            volume: 0,
            timestamp: SystemTime::now(),
        }
    }

    #[test]
    fn mid_is_the_midpoint_then_one_side_then_last() {
        let mid = |b, a, l| mid_cents(&quote_of(b, a, l)).unwrap();

        assert_eq!(mid(18_495, 18_505, 18_400), 18_500);
        assert_eq!(mid(100, 103, 50), 101);
        assert_eq!(mid(18_495, 0, 18_400), 18_495);
        assert_eq!(mid(0, 18_505, 18_400), 18_505);
        assert_eq!(mid(0, 0, 18_400), 18_400);
    }

    #[test]
    fn mid_without_a_positive_price_is_an_error() {
        for (b, a, l) in [(0, 0, 0), (0, 0, -5)] {
            assert!(matches!(
                mid_cents(&quote_of(b, a, l)),
                Err(BrokerError::Connection(m)) if m == "no valid price received"
            ));
        }
    }
}

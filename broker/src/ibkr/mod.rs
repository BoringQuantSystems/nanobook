//! Interactive Brokers (IBKR) broker implementation.

pub mod client;
pub mod market_data;
pub mod orders;
#[cfg(test)]
mod random_messages;
mod tracker;

use nanobook::Symbol;
use std::thread;
use std::time::Duration;

use crate::Broker;
use crate::error::BrokerError;
use crate::types::*;
use client::IbkrClient;

/// Connection state tracking for IBKR broker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectionState {
    Connected,
    Disconnected,
    Reconnecting,
}

#[derive(Debug, Clone)]
pub struct DiscrepancyReport {
    pub discrepancies: Vec<Discrepancy>,
    pub has_critical_issues: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Discrepancy {
    OrphanOrder {
        order_id: OrderId,
    },
    MissingOrder {
        order_id: OrderId,
    },
    OrderStatusMismatch {
        order_id: OrderId,
        local_status: String,
        broker_status: OrderState,
    },
    PositionMismatch {
        symbol: Symbol,
        local_quantity: i64,
        broker_quantity: i64,
    },
}

/// Interactive Brokers broker, wrapping the TWS/Gateway blocking API.
pub struct IbkrBroker {
    host: String,
    port: u16,
    client_id: i32,
    account: Option<String>,
    client: Option<IbkrClient>,
    connection_state: ConnectionState,
    reconciliation_blocked: bool,
}

impl IbkrBroker {
    /// Create a new IBKR broker handle (not yet connected).
    pub fn new(host: &str, port: u16, client_id: i32) -> Self {
        Self {
            host: host.to_string(),
            port,
            client_id,
            account: None,
            client: None,
            connection_state: ConnectionState::Disconnected,
            reconciliation_blocked: false,
        }
    }

    /// Trade and read only `account`. See [`IbkrClient::restricted_to`].
    ///
    /// Closes an open connection when the account changes: its orders and
    /// positions belong to the earlier account. Call `connect` again.
    #[must_use]
    pub fn restricted_to(mut self, account: &str) -> Self {
        if self.account.as_deref() != Some(account) {
            self.account = Some(account.to_string());
            self.client = None;
            self.connection_state = ConnectionState::Disconnected;
        }
        self
    }

    /// Get the underlying client (for advanced operations).
    /// Returns `None` if not connected.
    pub fn client(&self) -> Option<&IbkrClient> {
        self.client.as_ref()
    }

    fn require_client(&self) -> Result<&IbkrClient, BrokerError> {
        self.client.as_ref().ok_or(BrokerError::NotConnected)
    }

    /// Reconnect to IB Gateway/TWS after a disconnect.
    ///
    /// This method re-establishes the connection and queries current positions
    /// to detect any partial fills that may have occurred during the disconnect.
    ///
    /// # Returns
    /// * `Ok(Vec<Position>)` - Current positions after reconnect (for reconciliation)
    /// * `Err(BrokerError)` - If reconnection or position query fails
    pub fn reconnect(&mut self) -> Result<Vec<Position>, BrokerError> {
        let client = self.client.as_mut().ok_or(BrokerError::NotConnected)?;
        let positions = client.reconnect(&self.host, self.port, self.client_id);
        self.connection_state = match positions {
            Ok(_) => ConnectionState::Connected,
            Err(_) => ConnectionState::Disconnected,
        };
        positions
    }

    /// Check if the broker is currently connected.
    pub fn is_connected(&self) -> bool {
        self.connection_state == ConnectionState::Connected
    }

    /// Get the current connection state.
    pub fn connection_state(&self) -> ConnectionState {
        self.connection_state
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

    /// Reconnect with exponential backoff.
    ///
    /// This method attempts to reconnect with exponential backoff:
    /// 1s, 2s, 4s, 8s, 16s (max delay). Maximum 5 attempts.
    ///
    /// # Returns
    /// * `Ok(())` - Successfully reconnected
    /// * `Err(BrokerError::ReconnectFailed)` - All attempts failed
    pub fn reconnect_with_backoff(&mut self) -> Result<(), BrokerError> {
        self.reconnect_with_backoff_using(&mut thread::sleep)
    }

    /// `reconnect_with_backoff` with the sleep injected.
    fn reconnect_with_backoff_using(
        &mut self,
        sleep: &mut dyn FnMut(Duration),
    ) -> Result<(), BrokerError> {
        const MAX_ATTEMPTS: u32 = 5;
        const INITIAL_DELAY_MS: u64 = 1000;
        const MAX_DELAY_MS: u64 = 16000;

        let mut last_error = String::from("unknown error");

        for attempt in 1..=MAX_ATTEMPTS {
            self.connection_state = ConnectionState::Reconnecting;

            // Calculate backoff delay (exponential, capped at MAX_DELAY_MS)
            let delay_ms = (INITIAL_DELAY_MS * 2_u64.pow(attempt - 1)).min(MAX_DELAY_MS);
            let delay = Duration::from_millis(delay_ms);

            // Sleep before attempting reconnect (except for first attempt)
            if attempt > 1 {
                sleep(delay);
            }

            // Attempt reconnect
            match self.reconnect() {
                Ok(_) => return Ok(()),
                Err(e) => {
                    last_error = e.to_string();
                    // Continue to next attempt
                }
            }
        }

        // All attempts failed
        self.connection_state = ConnectionState::Disconnected;
        Err(BrokerError::ReconnectFailed {
            attempts: MAX_ATTEMPTS,
            reason: last_error,
        })
    }

    pub fn reconcile_state(&mut self) -> Result<DiscrepancyReport, BrokerError> {
        let client = self.require_client()?;
        let open_orders = self.open_orders()?;
        let _positions = self.positions()?;
        let cached_orders = client.cached_orders()?;

        let report = diff_orders(&open_orders, cached_orders, |order_id| {
            client.get_cached_order(order_id)
        })?;

        // Block reconciliation if critical issues found
        if report.has_critical_issues {
            self.reconciliation_blocked = true;
        }

        Ok(report)
    }
}

/// Compare the broker's open orders with the locally cached orders.
/// `lookup` returns the cached order for a broker order id.
fn diff_orders(
    open_orders: &[BrokerOrderStatus],
    cached_orders: Vec<client::CachedOrder>,
    lookup: impl Fn(i32) -> Result<Option<client::CachedOrder>, BrokerError>,
) -> Result<DiscrepancyReport, BrokerError> {
    let mut discrepancies = Vec::new();
    for broker_order in open_orders {
        match lookup(ibkr_order_id(broker_order.id)?)? {
            Some(cached) => {
                let local_status = orders::map_ibkr_order_status(&cached.status);
                if local_status != broker_order.status {
                    discrepancies.push(Discrepancy::OrderStatusMismatch {
                        order_id: broker_order.id,
                        local_status: cached.status,
                        broker_status: broker_order.status,
                    });
                }
            }
            None => discrepancies.push(Discrepancy::OrphanOrder {
                order_id: broker_order.id,
            }),
        }
    }

    for cached in cached_orders {
        // A finished order is not open, so the broker does not list it. A held
        // order that is not listed any more is finished too: when it becomes
        // active again, a report changes its status here.
        let finished = matches!(
            orders::map_ibkr_order_status(&cached.status),
            OrderState::Held | OrderState::Filled | OrderState::Cancelled | OrderState::Rejected
        );
        if finished {
            continue;
        }
        if !open_orders
            .iter()
            .any(|broker_order| broker_order.id.0 == cached.order_id as u64)
        {
            discrepancies.push(Discrepancy::MissingOrder {
                order_id: OrderId(cached.order_id as u64),
            });
        }
    }

    let has_critical_issues = !discrepancies.is_empty();

    Ok(DiscrepancyReport {
        has_critical_issues,
        discrepancies,
    })
}

/// IBKR order ids are 32-bit. A cut-off id would address another order.
///
/// Client 0 sees orders from TWS with negative ids, stored as `id as u64`.
fn ibkr_order_id(id: OrderId) -> Result<i32, BrokerError> {
    i32::try_from(id.0.cast_signed())
        .map_err(|_| BrokerError::Order(format!("order id {} is not an IBKR order id", id.0)))
}

impl Broker for IbkrBroker {
    fn connect(&mut self) -> Result<(), BrokerError> {
        let mut client = IbkrClient::connect(&self.host, self.port, self.client_id)?;
        if let Some(account) = &self.account {
            client = client.restricted_to(account);
        }
        self.client = Some(client);
        self.connection_state = ConnectionState::Connected;
        Ok(())
    }

    fn disconnect(&mut self) -> Result<(), BrokerError> {
        self.client = None;
        self.connection_state = ConnectionState::Disconnected;
        Ok(())
    }

    fn positions(&self) -> Result<Vec<Position>, BrokerError> {
        self.require_client()?.positions()
    }

    fn account(&self) -> Result<Account, BrokerError> {
        self.require_client()?.account_summary()
    }

    fn submit_order(&self, order: &BrokerOrder) -> Result<OrderId, BrokerError> {
        if self.reconciliation_blocked {
            return Err(BrokerError::Order(
                "Reconciliation blocked - manual review required".to_string(),
            ));
        }
        let client = self.require_client()?;
        client.submit_order(order)
    }

    fn order_status(&self, id: OrderId) -> Result<BrokerOrderStatus, BrokerError> {
        self.require_client()?.order_status(ibkr_order_id(id)?)
    }

    fn open_orders(&self) -> Result<Vec<BrokerOrderStatus>, BrokerError> {
        self.require_client()?.open_orders()
    }

    fn all_open_orders(&self) -> Result<Vec<BrokerOrderStatus>, BrokerError> {
        let orders = self.require_client()?.all_open_orders()?;
        Ok(orders.into_iter().map(|order| order.status).collect())
    }

    fn open_orders_of_others(&self) -> Result<Vec<BrokerOrderStatus>, BrokerError> {
        self.require_client()?.open_orders_of_others()
    }

    fn cancel_order(&self, id: OrderId) -> Result<(), BrokerError> {
        self.require_client()?.cancel_order(ibkr_order_id(id)?)
    }

    fn find_order(
        &self,
        symbol: &Symbol,
        client_order_id: &str,
    ) -> Result<Option<BrokerOrderStatus>, BrokerError> {
        self.require_client()?.find_order(symbol, client_order_id)
    }

    fn quote(&self, symbol: &Symbol) -> Result<Quote, BrokerError> {
        self.require_client()?.quote(symbol)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn is_connected_follows_the_connection_state() {
        let mut broker = IbkrBroker::new("127.0.0.1", 1, 100);
        assert!(!broker.is_connected());

        broker.connection_state = ConnectionState::Connected;
        assert!(broker.is_connected());

        broker.connection_state = ConnectionState::Reconnecting;
        assert!(!broker.is_connected());
    }

    #[test]
    fn disconnect_resets_the_connection_state() {
        let mut broker = IbkrBroker::new("127.0.0.1", 1, 100);
        broker.connection_state = ConnectionState::Connected;

        broker.disconnect().unwrap();

        assert_eq!(broker.connection_state(), ConnectionState::Disconnected);
        assert!(!broker.is_connected());
        assert!(broker.client().is_none());
    }

    #[test]
    fn another_account_needs_a_new_connection() {
        let mut broker = IbkrBroker::new("127.0.0.1", 1, 100).restricted_to("DU1");
        broker.connection_state = ConnectionState::Connected;

        let broker = broker.restricted_to("DU1");
        assert!(broker.is_connected());

        let broker = broker.restricted_to("DU2");
        assert_eq!(broker.connection_state(), ConnectionState::Disconnected);
        assert_eq!(broker.account.as_deref(), Some("DU2"));
    }

    fn open(id: u64, status: OrderState) -> BrokerOrderStatus {
        BrokerOrderStatus {
            id: OrderId(id),
            symbol: None,
            status,
            filled_quantity: 0,
            remaining_quantity: 0,
            avg_fill_price_cents: 0,
            client_order_id: None,
        }
    }

    fn cached(id: i32, status: &str) -> client::CachedOrder {
        client::CachedOrder {
            order_id: id,
            symbol: Symbol::new("AAPL"),
            quantity: 100,
            side: "Buy".to_string(),
            status: status.to_string(),
            submitted_at: std::time::Instant::now(),
        }
    }

    fn diff(
        open_orders: &[BrokerOrderStatus],
        cached_orders: Vec<client::CachedOrder>,
    ) -> DiscrepancyReport {
        let lookup = cached_orders.clone();
        diff_orders(open_orders, cached_orders, |id| {
            Ok(lookup.iter().find(|c| c.order_id == id).cloned())
        })
        .unwrap()
    }

    #[test]
    fn diff_orders_reports_nothing_when_broker_and_cache_agree() {
        let report = diff(
            &[open(1, OrderState::Submitted), open(2, OrderState::Filled)],
            vec![cached(1, "Submitted"), cached(2, "Filled")],
        );

        assert!(report.discrepancies.is_empty());
        assert!(!report.has_critical_issues);
    }

    #[test]
    fn diff_orders_reports_a_status_mismatch() {
        let report = diff(
            &[open(1, OrderState::PartiallyFilled)],
            vec![cached(1, "Submitted")],
        );

        assert_eq!(
            report.discrepancies,
            vec![Discrepancy::OrderStatusMismatch {
                order_id: OrderId(1),
                local_status: "Submitted".to_string(),
                broker_status: OrderState::PartiallyFilled,
            }]
        );
        assert!(report.has_critical_issues);
    }

    #[test]
    fn diff_orders_reports_an_uncached_broker_order_as_orphan() {
        let report = diff(&[open(9, OrderState::Submitted)], Vec::new());

        assert_eq!(
            report.discrepancies,
            vec![Discrepancy::OrphanOrder {
                order_id: OrderId(9)
            }]
        );
        assert!(report.has_critical_issues);
    }

    #[test]
    fn diff_orders_reports_a_cached_order_absent_from_the_broker_as_missing() {
        let report = diff(
            &[open(1, OrderState::Submitted)],
            vec![cached(1, "Submitted"), cached(3, "Submitted")],
        );

        assert_eq!(
            report.discrepancies,
            vec![Discrepancy::MissingOrder {
                order_id: OrderId(3)
            }]
        );
        assert!(report.has_critical_issues);
    }

    #[test]
    fn diff_orders_does_not_miss_a_finished_order() {
        for status in ["Filled", "Cancelled", "ApiCancelled", "Inactive"] {
            let report = diff(&[], vec![cached(3, status)]);
            assert!(report.discrepancies.is_empty(), "{status}");
        }
    }

    #[test]
    fn an_order_id_over_32_bits_is_refused() {
        assert_eq!(ibkr_order_id(OrderId(7)).unwrap(), 7);
        assert_eq!(ibkr_order_id(OrderId(-1_i32 as u64)).unwrap(), -1);
        assert!(ibkr_order_id(OrderId((1 << 32) + 7)).is_err());
    }

    #[test]
    fn backoff_sleeps_double_up_to_the_cap_and_the_last_error_is_reported() {
        let mut broker = IbkrBroker::new("127.0.0.1", 1, 100);
        let mut sleeps = Vec::new();

        let result = broker.reconnect_with_backoff_using(&mut |d| sleeps.push(d.as_millis()));

        // No sleep before the first attempt; then 2 s, 4 s, 8 s, 16 s.
        assert_eq!(sleeps, vec![2_000, 4_000, 8_000, 16_000]);
        match result {
            Err(BrokerError::ReconnectFailed { attempts, reason }) => {
                assert_eq!(attempts, 5);
                assert_eq!(reason, "not connected");
            }
            other => panic!("expected ReconnectFailed, got {other:?}"),
        }
        assert_eq!(broker.connection_state(), ConnectionState::Disconnected);
    }
}

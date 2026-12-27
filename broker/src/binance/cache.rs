//! Local Binance order cache persistence.

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::fs;
use std::path::Path;

use nanobook::Symbol;
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

use super::CachedOrder;
use crate::error::BrokerError;
use crate::types::{BrokerSide, OrderId, OrderState};

#[derive(Debug, Clone, Default)]
pub struct BinanceOrderCache {
    pub orders: HashMap<OrderId, CachedOrder>,
    /// Orders that left `orders` before their end was known. An order of
    /// another pair with the same id took their place, or a poll did not list
    /// them. `BinanceBroker::reconcile_state` asks Binance how they ended.
    unsettled: Vec<(OrderId, CachedOrder)>,
}

impl BinanceOrderCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// Add an order. An order of another pair with the same id stays on record
    /// until its end is known.
    pub(super) fn insert(&mut self, order_id: OrderId, order: CachedOrder) {
        let symbol = order.symbol;
        self.unsettled
            .retain(|(id, other)| (*id, other.symbol) != (order_id, symbol));
        if let Some(earlier) = self.orders.insert(order_id, order)
            && earlier.symbol != symbol
        {
            self.keep_unsettled(order_id, earlier);
        }
    }

    fn keep_unsettled(&mut self, order_id: OrderId, order: CachedOrder) {
        let is_known = self
            .unsettled
            .iter()
            .any(|(id, known)| (*id, known.symbol) == (order_id, order.symbol));
        if order.status.is_live() && !is_known {
            self.unsettled.push((order_id, order));
        }
    }

    /// Replace `orders` with a list of the open orders, or with a saved cache. An
    /// order that was live and is not in it stays on record until its end is known.
    pub(super) fn replace_with(&mut self, newer: Self) {
        let earlier = std::mem::replace(self, newer);
        for (order_id, order) in earlier.orders.into_iter().chain(earlier.unsettled) {
            if self
                .orders
                .get(&order_id)
                .is_none_or(|listed| listed.symbol != order.symbol)
            {
                self.keep_unsettled(order_id, order);
            }
        }
    }

    /// Every order on record.
    pub(super) fn all(&self) -> impl Iterator<Item = (OrderId, &CachedOrder)> {
        self.orders
            .iter()
            .map(|(order_id, order)| (*order_id, order))
            .chain(self.unsettled.iter().map(|(id, order)| (*id, order)))
    }

    /// Record what Binance says about one order. The id alone can belong to an
    /// order of another pair.
    pub(super) fn set_status(&mut self, order_id: OrderId, symbol: Symbol, status: OrderState) {
        if let Some(order) = self.orders.get_mut(&order_id)
            && order.symbol == symbol
        {
            order.status = status;
        }
        for (id, order) in &mut self.unsettled {
            if (*id, order.symbol) == (order_id, symbol) {
                order.status = status;
            }
        }
        self.unsettled.retain(|(_, order)| order.status.is_live());
    }

    pub fn save_to_disk(&self, path: &Path) -> Result<(), BrokerError> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| {
                BrokerError::Other(format!(
                    "failed to create Binance order cache directory: {e}"
                ))
            })?;
        }
        let entries: Vec<CachedOrderRecord> = self
            .all()
            .map(|(order_id, order)| CachedOrderRecord::from_cached(order_id, order))
            .collect();
        let json = serde_json::to_string_pretty(&entries).map_err(|e| {
            BrokerError::Other(format!("failed to serialize Binance order cache: {e}"))
        })?;
        fs::write(path, json)
            .map_err(|e| BrokerError::Other(format!("failed to write Binance order cache: {e}")))
    }

    pub fn load_from_disk(path: &Path) -> Result<Self, BrokerError> {
        if !path.exists() {
            return Ok(Self::new());
        }

        let json = fs::read_to_string(path)
            .map_err(|e| BrokerError::Other(format!("failed to read Binance order cache: {e}")))?;
        let entries: Vec<CachedOrderRecord> = serde_json::from_str(&json).map_err(|e| {
            BrokerError::Other(format!("failed to deserialize Binance order cache: {e}"))
        })?;
        let mut cache = Self::new();
        for entry in entries {
            let (order_id, order) = entry.into_cached()?;
            // The orders of `orders` come first in the file.
            match cache.orders.entry(order_id) {
                Entry::Vacant(place) => {
                    place.insert(order);
                }
                Entry::Occupied(_) if order.status.is_live() => {
                    cache.unsettled.push((order_id, order));
                }
                Entry::Occupied(_) => {}
            }
        }
        Ok(cache)
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct CachedOrderRecord {
    order_id: u64,
    symbol: String,
    quantity: i64,
    side: String,
    status: String,
    binance_order_id: String,
    client_order_id: Option<String>,
    #[serde(with = "time::serde::rfc3339")]
    submitted_at: OffsetDateTime,
}

impl CachedOrderRecord {
    fn from_cached(order_id: OrderId, order: &CachedOrder) -> Self {
        Self {
            order_id: order_id.0,
            symbol: order.symbol.as_str().to_string(),
            quantity: order.quantity,
            side: serialize_side(order.side).to_string(),
            status: serialize_status(order.status).to_string(),
            binance_order_id: order.binance_order_id.clone(),
            client_order_id: order.client_order_id.clone(),
            submitted_at: order.submitted_at,
        }
    }

    fn into_cached(self) -> Result<(OrderId, CachedOrder), BrokerError> {
        let symbol = Symbol::try_new(&self.symbol)
            .ok_or_else(|| BrokerError::InvalidSymbol(self.symbol.clone()))?;
        Ok((
            OrderId(self.order_id),
            CachedOrder {
                symbol,
                quantity: self.quantity,
                side: deserialize_side(&self.side)?,
                status: deserialize_status(&self.status)?,
                binance_order_id: self.binance_order_id,
                client_order_id: self.client_order_id,
                submitted_at: self.submitted_at,
            },
        ))
    }
}

fn serialize_side(side: BrokerSide) -> &'static str {
    match side {
        BrokerSide::Buy => "buy",
        BrokerSide::Sell => "sell",
    }
}

fn deserialize_side(side: &str) -> Result<BrokerSide, BrokerError> {
    match side {
        "buy" => Ok(BrokerSide::Buy),
        "sell" => Ok(BrokerSide::Sell),
        _ => Err(BrokerError::Other(format!(
            "invalid Binance cached order side: {side}"
        ))),
    }
}

fn serialize_status(status: OrderState) -> &'static str {
    match status {
        OrderState::Pending => "pending",
        OrderState::Submitted => "submitted",
        OrderState::PartiallyFilled => "partially_filled",
        OrderState::Held => "held",
        OrderState::Filled => "filled",
        OrderState::Cancelled => "cancelled",
        OrderState::Rejected => "rejected",
    }
}

fn deserialize_status(status: &str) -> Result<OrderState, BrokerError> {
    match status {
        "pending" => Ok(OrderState::Pending),
        "submitted" => Ok(OrderState::Submitted),
        "partially_filled" => Ok(OrderState::PartiallyFilled),
        "held" => Ok(OrderState::Held),
        "filled" => Ok(OrderState::Filled),
        "cancelled" => Ok(OrderState::Cancelled),
        "rejected" => Ok(OrderState::Rejected),
        _ => Err(BrokerError::Other(format!(
            "invalid Binance cached order status: {status}"
        ))),
    }
}

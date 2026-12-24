//! Order storage indexed by [`OrderId`].
//!
//! The exchange assigns order IDs in sequence, so the ID is already an index.
//! [`OrderStore`] keeps orders in fixed-size pages and finds one with two
//! array reads. It never hashes an ID and never moves stored orders when it
//! grows, which a hash table does each time it doubles.
//!
//! Callers of `OrderBook::add_order` can choose any ID. An ID far beyond the
//! pages in use goes to a small hash map, so a large ID costs no page memory.

use rustc_hash::FxHashMap;

use crate::{Order, OrderId};

/// Orders per page. A power of two, so the split of an ID is a shift and a mask.
const PAGE_LEN: usize = 1 << PAGE_BITS;
const PAGE_BITS: u32 = 8;

/// Largest number of new pages that one insert can add to the page table.
///
/// Stop orders and rejected orders use IDs without a slot here, so a gap in
/// the sequence is normal. A longer jump is a caller-chosen ID.
const MAX_PAGE_JUMP: usize = 1024;

/// A run of `PAGE_LEN` consecutive IDs. The vector ends at the last used slot.
type Page = Vec<Option<Order>>;

/// All orders of a book, live and historical, by ID.
#[derive(Clone, Debug, Default)]
pub(crate) struct OrderStore {
    pages: Vec<Page>,
    /// Orders whose ID was beyond the reach of the page table at insertion.
    sparse: FxHashMap<OrderId, Order>,
    /// Number of stored orders, in pages and in `sparse`.
    len: usize,
}

/// Splits an ID into its page number and its slot in that page.
#[inline]
fn split(id: OrderId) -> (usize, usize) {
    // A page number beyond `usize` is out of reach of the page table.
    let page = usize::try_from(id.0 >> PAGE_BITS).unwrap_or(usize::MAX);
    let slot = (id.0 & (PAGE_LEN as u64 - 1)) as usize;
    (page, slot)
}

impl OrderStore {
    #[inline]
    pub(crate) fn get(&self, id: OrderId) -> Option<&Order> {
        let (page, slot) = split(id);
        match self.pages.get(page).and_then(|p| p.get(slot)) {
            Some(Some(order)) => Some(order),
            _ if self.sparse.is_empty() => None,
            _ => self.sparse.get(&id),
        }
    }

    #[inline]
    pub(crate) fn get_mut(&mut self, id: OrderId) -> Option<&mut Order> {
        let (page, slot) = split(id);
        match self.pages.get_mut(page).and_then(|p| p.get_mut(slot)) {
            Some(Some(order)) => Some(order),
            _ if self.sparse.is_empty() => None,
            _ => self.sparse.get_mut(&id),
        }
    }

    #[inline]
    pub(crate) fn contains(&self, id: OrderId) -> bool {
        self.get(id).is_some()
    }

    #[inline]
    pub(crate) fn len(&self) -> usize {
        self.len
    }

    /// Stores `order` under its own ID and replaces an order with the same ID.
    pub(crate) fn insert(&mut self, order: Order) {
        let id = order.id;
        // The page table can grow past an ID that `sparse` already holds.
        // Replace such an order in place: an ID lives in one location only.
        if !self.sparse.is_empty()
            && let Some(stored) = self.sparse.get_mut(&id)
        {
            *stored = order;
            return;
        }

        let (page, slot) = split(id);
        if page >= self.pages.len() {
            if page - self.pages.len() >= MAX_PAGE_JUMP {
                self.sparse.insert(id, order);
                self.len += 1;
                return;
            }
            self.pages.resize_with(page + 1, Page::new);
        }

        let page_slots = &mut self.pages[page];
        if slot < page_slots.len() {
            if page_slots[slot].replace(order).is_none() {
                self.len += 1;
            }
            return;
        }
        // The first page grows step by step to keep a short book small. A later
        // page belongs to a busy book and gets its full size at once.
        if page > 0 && page_slots.capacity() == 0 {
            page_slots.reserve_exact(PAGE_LEN);
        }
        page_slots.resize_with(slot, || None);
        page_slots.push(Some(order));
        self.len += 1;
    }

    /// Returns all stored orders, in no particular order.
    pub(crate) fn values(&self) -> impl Iterator<Item = &Order> {
        self.pages
            .iter()
            .flatten()
            .flatten()
            .chain(self.sparse.values())
    }

    /// Removes each order for which `keep` returns false and frees empty pages.
    pub(crate) fn retain(&mut self, mut keep: impl FnMut(&Order) -> bool) {
        self.sparse.retain(|_, order| keep(order));
        self.len = self.sparse.len();
        for page in &mut self.pages {
            let mut kept = 0;
            for slot in page.iter_mut() {
                if slot.as_ref().is_some_and(&mut keep) {
                    kept += 1;
                } else {
                    *slot = None;
                }
            }
            if kept == 0 {
                *page = Page::new();
            }
            self.len += kept;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Price, Side, TimeInForce};
    use proptest::prelude::*;

    fn order(id: u64, quantity: u64) -> Order {
        Order::new(
            OrderId(id),
            Side::Buy,
            Price(100),
            quantity,
            1,
            TimeInForce::GTC,
        )
    }

    #[test]
    fn a_very_large_id_uses_no_pages() {
        let mut store = OrderStore::default();
        store.insert(order(1, 10));
        store.insert(order(u64::MAX, 20));
        assert_eq!(store.pages.len(), 1);
        assert_eq!(store.len(), 2);
        assert_eq!(store.get(OrderId(u64::MAX)), Some(&order(u64::MAX, 20)));
        assert_eq!(store.get(OrderId(u64::MAX - 1)), None);
    }

    #[test]
    fn a_sparse_order_stays_unique_when_the_pages_reach_its_id() {
        let far = (MAX_PAGE_JUMP * PAGE_LEN) as u64;
        let mut store = OrderStore::default();
        store.insert(order(far, 1));
        assert_eq!(store.sparse.len(), 1);
        store.insert(order(1, 1));
        store.insert(order(far + 1, 1));
        assert!(store.pages.len() > MAX_PAGE_JUMP);

        store.insert(order(far, 2));
        assert_eq!(store.len(), 3);
        assert_eq!(store.get(OrderId(far)), Some(&order(far, 2)));
        assert_eq!(store.values().count(), 3);
    }

    #[test]
    fn retain_frees_the_pages_that_become_empty() {
        let mut store = OrderStore::default();
        for id in 0..3 * PAGE_LEN as u64 {
            store.insert(order(id, id));
        }
        store.retain(|o| o.id.0 == 300);
        assert_eq!(store.len(), 1);
        assert_eq!(store.pages[0].capacity(), 0);
        assert_eq!(store.get(OrderId(300)), Some(&order(300, 300)));
        assert_eq!(store.pages[2].capacity(), 0);
    }

    proptest! {
        /// The store gives the same answers as a hash map for any use.
        #[test]
        fn matches_a_hash_map(
            steps in prop::collection::vec(
                (0u8..12, prop_oneof![
                    8 => 0u64..2_000,
                    2 => 0u64..1_000_000,
                    1 => any::<u64>(),
                ], 1u64..9),
                1..200,
            )
        ) {
            let mut store = OrderStore::default();
            let mut model: FxHashMap<OrderId, Order> = FxHashMap::default();
            for (action, id, quantity) in steps {
                let key = OrderId(id);
                match action {
                    0 => {
                        store.retain(|o| o.remaining_quantity > quantity);
                        model.retain(|_, o| o.remaining_quantity > quantity);
                    }
                    1 | 2 => {
                        let stored = store.get_mut(key).map(|o| {
                            o.remaining_quantity = quantity;
                        });
                        let expected = model.get_mut(&key).map(|o| {
                            o.remaining_quantity = quantity;
                        });
                        prop_assert_eq!(stored, expected);
                    }
                    _ => {
                        store.insert(order(id, quantity));
                        model.insert(key, order(id, quantity));
                    }
                }
                prop_assert_eq!(store.get(key), model.get(&key));
                prop_assert_eq!(store.contains(key), model.contains_key(&key));
                prop_assert_eq!(store.len(), model.len());
            }
            let mut stored: Vec<Order> = store.values().cloned().collect();
            let mut expected: Vec<Order> = model.values().cloned().collect();
            stored.sort_by_key(|o| o.id.0);
            expected.sort_by_key(|o| o.id.0);
            prop_assert_eq!(stored, expected);
        }
    }
}

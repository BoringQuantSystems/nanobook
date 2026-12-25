//! Order storage indexed by [`OrderId`].
//!
//! The exchange assigns order IDs in sequence, so the ID is already an index.
//! [`OrderStore`] keeps orders in fixed-size pages and finds one with one or
//! two array reads. It never hashes an ID. Only the first page moves its orders
//! when it grows; a hash table moves all orders each time it doubles.
//!
//! The first page is a field of the store, not an entry of the page table. A
//! short book then has one allocation, the same as with a hash table.
//!
//! Callers of `OrderBook::add_order` can choose any ID. An ID far beyond the
//! pages in use goes to a hash map, so a large ID costs no page memory. IDs with
//! wide gaps go there too: a new page opens only while the store holds enough
//! orders for the pages that are open.

use rustc_hash::FxHashMap;

use crate::{Order, OrderId};

/// Orders per page. A power of two, so the split of an ID is a shift and a mask.
const PAGE_LEN: usize = 1 << PAGE_BITS;
const PAGE_BITS: u32 = 10;

/// Largest number of new pages that one insert can add to the page table.
///
/// Stop orders and rejected orders use IDs without a slot here, so a gap in
/// the sequence is normal. A longer jump is a caller-chosen ID.
const MAX_PAGE_JUMP: usize = 256;

/// Smallest number of stored orders for each page: a page is half full.
///
/// An insert opens a further page only while the store holds this many orders
/// for each open page. So page memory depends on the number of orders, not on
/// the gaps between their IDs.
///
/// A cleanup keeps at most one page table entry for this many orders in the
/// table, rounded up. So the length of the table depends on the orders left,
/// not on the number of orders that a session ever sent.
const ORDERS_PER_PAGE: usize = PAGE_LEN / 2;

/// A run of `PAGE_LEN` consecutive IDs. The vector ends at the last used slot.
type Page = Vec<Option<Order>>;

/// All orders of a book, live and historical, by ID.
#[derive(Clone, Debug, Default)]
pub(crate) struct OrderStore {
    /// IDs below `PAGE_LEN`. Grows step by step to keep a short book small.
    first: Page,
    /// All other IDs. Behind a pointer, because most books never need it.
    later: Option<Box<Later>>,
    /// Number of stored orders, in `first` and in `later`.
    len: usize,
}

/// The orders whose ID is `PAGE_LEN` or more.
#[derive(Clone, Debug, Default)]
struct Later {
    /// Number of leading pages that a cleanup removed. Entry 0 of `pages`
    /// starts at ID `(1 + removed) * PAGE_LEN`.
    removed: u64,
    pages: Vec<Page>,
    /// Number of entries of `pages` that hold memory.
    open: usize,
    /// Orders whose ID had no page at insertion: far beyond the end of the
    /// table, in a removed page, or in a page that could not open.
    sparse: FxHashMap<OrderId, Order>,
}

/// Stores `order` in `slot` and returns true if the slot was free.
#[inline]
fn put(page: &mut Page, slot: usize, order: Order) -> bool {
    if slot < page.len() {
        return page[slot].replace(order).is_none();
    }
    page.resize_with(slot, || None);
    page.push(Some(order));
    true
}

/// Removes each order for which `keep` returns false and returns the number of
/// orders left. An empty page gives its memory back.
fn retain_in(page: &mut Page, mut keep: impl FnMut(&Order) -> bool) -> usize {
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
    kept
}

impl Later {
    /// Splits an ID of `PAGE_LEN` or more into its entry in `pages` and its
    /// slot in that page.
    #[inline]
    fn split(&self, id: OrderId) -> (usize, usize) {
        debug_assert!(id.0 >= PAGE_LEN as u64);
        // For a removed page the subtraction wraps to a number far beyond the
        // end of the table, so the caller looks in `sparse`.
        let page = ((id.0 >> PAGE_BITS) - 1).wrapping_sub(self.removed);
        let slot = (id.0 & (PAGE_LEN as u64 - 1)) as usize;
        (usize::try_from(page).unwrap_or(usize::MAX), slot)
    }

    #[inline]
    fn get(&self, id: OrderId) -> Option<&Order> {
        let (page, slot) = self.split(id);
        match self.pages.get(page).and_then(|p| p.get(slot)) {
            Some(Some(order)) => Some(order),
            _ if self.sparse.is_empty() => None,
            _ => self.sparse.get(&id),
        }
    }

    #[inline]
    fn get_mut(&mut self, id: OrderId) -> Option<&mut Order> {
        let (page, slot) = self.split(id);
        match self.pages.get_mut(page).and_then(|p| p.get_mut(slot)) {
            Some(Some(order)) => Some(order),
            _ if self.sparse.is_empty() => None,
            _ => self.sparse.get_mut(&id),
        }
    }

    /// Stores `order` and returns true if its ID was free. `stored` is the
    /// number of orders in the whole store.
    fn insert(&mut self, order: Order, stored: usize) -> bool {
        let id = order.id;
        // The page table can grow past an ID that `sparse` already holds.
        // Replace such an order in place: an ID lives in one location only.
        if !self.sparse.is_empty()
            && let Some(stored) = self.sparse.get_mut(&id)
        {
            *stored = order;
            return false;
        }

        let (page, slot) = self.split(id);
        if self.pages.get(page).is_none_or(|p| p.capacity() == 0) && !self.open_page(page, stored) {
            return self.sparse.insert(id, order).is_none();
        }
        put(&mut self.pages[page], slot, order)
    }

    /// Gives entry `page` its memory. Returns false if the entry is out of reach
    /// or if the `stored` orders are too few for one more page.
    fn open_page(&mut self, page: usize, stored: usize) -> bool {
        if page.saturating_sub(self.pages.len()) >= MAX_PAGE_JUMP
            || self.open * ORDERS_PER_PAGE > stored
        {
            return false;
        }
        if page >= self.pages.len() {
            self.pages.resize_with(page + 1, Page::new);
        }
        // A later page belongs to a busy book and gets its full size at once.
        self.pages[page].reserve_exact(PAGE_LEN);
        self.open += 1;
        true
    }

    /// Removes the oldest pages while the table is too long for the `paged`
    /// orders in it. The orders of a removed page go to `sparse`.
    fn shorten(&mut self, mut paged: usize) {
        let mut removed = 0;
        while self.pages.len() - removed > paged.div_ceil(ORDERS_PER_PAGE) {
            // The key comes from the slot, not from `order.id`: a caller can
            // change that field, and the price queue still holds the old ID.
            let start = (1 + self.removed + removed as u64) << PAGE_BITS;
            for (id, slot) in (start..).zip(self.pages[removed].drain(..)) {
                if let Some(order) = slot {
                    self.sparse.insert(OrderId(id), order);
                    paged -= 1;
                }
            }
            removed += 1;
        }
        if removed == 0 {
            return;
        }
        self.pages.drain(..removed);
        self.pages.shrink_to_fit();
        self.removed += removed as u64;
    }
}

impl OrderStore {
    #[inline]
    pub(crate) fn get(&self, id: OrderId) -> Option<&Order> {
        if id.0 < PAGE_LEN as u64 {
            return self.first.get(id.0 as usize)?.as_ref();
        }
        self.later.as_ref()?.get(id)
    }

    #[inline]
    pub(crate) fn get_mut(&mut self, id: OrderId) -> Option<&mut Order> {
        if id.0 < PAGE_LEN as u64 {
            return self.first.get_mut(id.0 as usize)?.as_mut();
        }
        self.later.as_mut()?.get_mut(id)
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
        let id = order.id.0;
        let is_new = if id < PAGE_LEN as u64 {
            put(&mut self.first, id as usize, order)
        } else {
            self.later.get_or_insert_default().insert(order, self.len)
        };
        self.len += usize::from(is_new);
    }

    /// Returns all stored orders, in no particular order.
    pub(crate) fn values(&self) -> impl Iterator<Item = &Order> {
        let later = self.later.iter().flat_map(|later| {
            let pages = later.pages.iter().flatten().flatten();
            pages.chain(later.sparse.values())
        });
        self.first.iter().flatten().chain(later)
    }

    /// Removes each order for which `keep` returns false and frees empty pages.
    pub(crate) fn retain(&mut self, mut keep: impl FnMut(&Order) -> bool) {
        self.len = retain_in(&mut self.first, &mut keep);
        if let Some(later) = &mut self.later {
            let mut paged = 0;
            for page in &mut later.pages {
                paged += retain_in(page, &mut keep);
            }
            self.len += paged;
            later.sparse.retain(|_, order| keep(order));
            self.len += later.sparse.len();
            later.shorten(paged);
            later.open = later.pages.iter().filter(|p| p.capacity() > 0).count();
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

    fn later(store: &OrderStore) -> &Later {
        store.later.as_ref().expect("the store has a later part")
    }

    #[test]
    fn a_very_large_id_uses_no_pages() {
        let mut store = OrderStore::default();
        store.insert(order(1, 10));
        store.insert(order(u64::MAX, 20));
        assert!(later(&store).pages.is_empty());
        assert_eq!(store.len(), 2);
        assert_eq!(store.get(OrderId(u64::MAX)), Some(&order(u64::MAX, 20)));
        assert_eq!(store.get(OrderId(u64::MAX - 1)), None);
    }

    #[test]
    fn a_sparse_order_stays_unique_when_the_pages_reach_its_id() {
        let far = ((MAX_PAGE_JUMP + 1) * PAGE_LEN) as u64;
        let mut store = OrderStore::default();
        store.insert(order(far, 1));
        assert_eq!(later(&store).sparse.len(), 1);
        // Enough orders in one page, so that a second page can open.
        for id in PAGE_LEN..PAGE_LEN + ORDERS_PER_PAGE {
            store.insert(order(id as u64, 1));
        }
        store.insert(order(far + 1, 1));
        assert!(later(&store).pages.len() > MAX_PAGE_JUMP);

        store.insert(order(far, 2));
        assert_eq!(store.len(), ORDERS_PER_PAGE + 2);
        assert_eq!(store.get(OrderId(far)), Some(&order(far, 2)));
        assert_eq!(store.values().count(), ORDERS_PER_PAGE + 2);
    }

    /// Memory of a hash map: one control byte per bucket, 7 of 8 in use.
    fn map_bytes(map: &FxHashMap<OrderId, Order>) -> usize {
        map.capacity().div_ceil(7) * 8 * (size_of::<(OrderId, Order)>() + 1)
    }

    fn page_bytes(page: &Page) -> usize {
        page.capacity() * size_of::<Option<Order>>()
    }

    /// A market feed numbers the orders of all symbols together, so the book of
    /// one symbol sees wide gaps. The store may use three times the memory of a
    /// plain hash map, not more.
    #[test]
    fn gaps_between_ids_cost_little_more_memory_than_a_hash_map() {
        let gaps = [1, 2, 3, 10, 100, 500, 1_000, 1_024, 5_000, 262_144, 1 << 40];
        for gap in gaps {
            let mut store = OrderStore::default();
            let mut map = FxHashMap::default();
            for i in 1..=20_000 {
                let id = i * gap;
                store.insert(order(id, id));
                map.insert(OrderId(id), order(id, id));
                if [1_000, 3_000, 10_000, 20_000].contains(&i) {
                    let mut bytes = page_bytes(&store.first);
                    if let Some(later) = &store.later {
                        bytes += later.pages.iter().map(page_bytes).sum::<usize>()
                            + later.pages.capacity() * size_of::<Page>()
                            + map_bytes(&later.sparse);
                    }
                    let limit = 3 * map_bytes(&map);
                    assert!(bytes <= limit, "gap {gap}, {i} orders: {bytes} > {limit}");
                }
            }
            assert!(map.iter().all(|(id, order)| store.get(*id) == Some(order)));
        }
    }

    #[test]
    fn consecutive_ids_stay_in_pages() {
        let mut store = OrderStore::default();
        for id in 1..20 * PAGE_LEN as u64 {
            store.insert(order(id, id));
        }
        assert!(later(&store).sparse.is_empty());
        assert_eq!(later(&store).open, 19);
    }

    #[test]
    fn retain_frees_the_pages_that_become_empty() {
        let mut store = OrderStore::default();
        for id in 0..3 * PAGE_LEN as u64 {
            store.insert(order(id, id));
        }
        let kept = PAGE_LEN as u64 + 7;
        store.retain(|o| o.id.0 == kept);
        assert_eq!(store.len(), 1);
        assert_eq!(store.first.capacity(), 0);
        assert_eq!(store.get(OrderId(kept)), Some(&order(kept, kept)));
        // The order left its page, because the empty pages after it must go too.
        assert!(later(&store).pages.is_empty());
        assert_eq!(later(&store).sparse.len(), 1);
    }

    #[test]
    fn repeated_cleanup_keeps_the_page_table_short() {
        // Two old orders stay active for the whole session, one of them alone in
        // a later page. The newest order also stays active at each cleanup.
        let old = [PAGE_LEN as u64 + 3, 5 * PAGE_LEN as u64];
        let mut store = OrderStore::default();
        for id in 1..=100 * PAGE_LEN as u64 {
            store.insert(order(id, id));
            if id % 700 == 0 {
                store.retain(|o| o.id.0 == id || old.contains(&o.id.0));
                let pages = store.later.as_ref().map_or(0, |l| l.pages.len());
                assert!(pages <= 1, "{pages} pages after order {id}");
                for id in old.into_iter().chain([id]).filter(|&o| o <= id) {
                    assert_eq!(store.get(OrderId(id)), Some(&order(id, id)));
                }
            }
        }
        store.retain(|o| old.contains(&o.id.0));
        assert_eq!(store.len(), 2);

        // An ID in a removed page is still usable.
        store.insert(order(PAGE_LEN as u64, 5));
        assert_eq!(
            store.get(OrderId(PAGE_LEN as u64)),
            Some(&order(PAGE_LEN as u64, 5))
        );
        assert_eq!(store.len(), 3);
    }

    #[test]
    fn cleanup_keeps_the_id_under_which_an_order_was_stored() {
        let mut book = crate::OrderBook::new();
        let (first, last) = (PAGE_LEN as u64, 2 * PAGE_LEN as u64);
        book.add_order(order(first, 10));
        book.add_order(order(last, 10));
        book.get_order_mut(OrderId(first)).unwrap().id = OrderId(99);
        book.clear_history();
        assert_eq!(book.cancel_order(OrderId(first)), Some(10));
        assert_eq!(book.cancel_order(OrderId(last)), Some(10));
    }

    /// The page table stays short through the public call that a long session uses.
    #[test]
    fn clear_order_history_gives_the_memory_back() {
        let mut exchange = crate::Exchange::new();
        for _ in 0..20 {
            for _ in 0..2 * PAGE_LEN {
                // Nothing rests on the other side, so each IOC order ends at once.
                exchange.submit_limit(Side::Buy, Price(100), 1, TimeInForce::IOC);
            }
            assert_eq!(exchange.clear_order_history(), 2 * PAGE_LEN);
            let store = &exchange.book.orders;
            assert_eq!(store.len(), 0);
            assert_eq!(store.first.capacity(), 0);
            assert_eq!(later(store).pages.capacity(), 0);
        }
        let result = exchange.submit_limit(Side::Buy, Price(100), 1, TimeInForce::GTC);
        assert!(exchange.get_order(result.order_id).is_some());
    }

    proptest! {
        /// The store gives the same answers as a hash map for any use.
        #[test]
        fn matches_a_hash_map(
            steps in prop::collection::vec(
                (0u8..13, prop_oneof![
                    8 => 0u64..3_000,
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
                    // A caller can change the ID field of a stored order.
                    3 => {
                        if let Some(o) = store.get_mut(key) {
                            o.id = OrderId(id / 2);
                        }
                        if let Some(o) = model.get_mut(&key) {
                            o.id = OrderId(id / 2);
                        }
                    }
                    _ => {
                        store.insert(order(id, quantity));
                        model.insert(key, order(id, quantity));
                    }
                }
                prop_assert_eq!(store.get(key), model.get(&key));
                prop_assert_eq!(store.contains(key), model.contains_key(&key));
                prop_assert_eq!(store.len(), model.len());
                if let Some(later) = &store.later {
                    let open = later.pages.iter().filter(|p| p.capacity() > 0).count();
                    prop_assert_eq!(open, later.open);
                }
            }
            let mut stored: Vec<Order> = store.values().cloned().collect();
            let mut expected: Vec<Order> = model.values().cloned().collect();
            stored.sort_by_key(|o| (o.id.0, o.original_quantity, o.remaining_quantity));
            expected.sort_by_key(|o| (o.id.0, o.original_quantity, o.remaining_quantity));
            prop_assert_eq!(stored, expected);
        }
    }
}

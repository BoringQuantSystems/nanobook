//! Locks that outlive a panic in another thread.

use std::sync::{Mutex, MutexGuard, PoisonError};

/// Lock `mutex`, also when another thread panicked while it held the lock.
///
/// Use this only for data that is complete after every single change, such as
/// a map or a time. A second panic here would hide what is known about an order
/// that was already sent.
pub(crate) fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_panic_in_another_thread_does_not_lose_the_data() {
        let orders = Mutex::new(vec![7]);
        let panicked = std::thread::scope(|scope| {
            scope
                .spawn(|| {
                    let _held = locked(&orders);
                    panic!("this panic is part of the test");
                })
                .join()
                .is_err()
        });
        assert!(panicked && orders.is_poisoned());
        assert_eq!(*locked(&orders), [7]);
    }
}

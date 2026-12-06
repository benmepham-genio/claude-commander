//! Per-key locks shared by cache misses. Weak entries do not retain dead keys.
use std::collections::HashMap;
use std::hash::Hash;
use std::sync::{Arc, Mutex, Weak};
use tokio::sync::Mutex as AsyncMutex;

pub(crate) struct Flights<K>(Mutex<HashMap<K, Weak<AsyncMutex<()>>>>);
impl<K> Default for Flights<K> {
    fn default() -> Self {
        Self(Mutex::new(HashMap::new()))
    }
}
impl<K: Eq + Hash> Flights<K> {
    pub fn for_key(&self, key: K) -> Arc<AsyncMutex<()>> {
        // The map holds only weak handles, so a panic mid-update leaves
        // nothing inconsistent to protect: recover rather than propagate.
        let mut flights = self.0.lock().unwrap_or_else(|e| e.into_inner());
        flights.retain(|_, flight| flight.strong_count() != 0);
        let flight = flights.entry(key).or_default();
        if let Some(lock) = flight.upgrade() {
            return lock;
        }
        let lock = Arc::new(AsyncMutex::new(()));
        *flight = Arc::downgrade(&lock);
        lock
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The map keeps only keys with a holder: a lock nobody holds is dropped
    /// the next time any lock is taken, and two takers of one key share it.
    #[test]
    fn locks_are_shared_and_pruned() {
        let flights = Flights::default();
        let held = flights.for_key("a");
        assert!(Arc::ptr_eq(&held, &flights.for_key("a")));
        drop(held);
        let _b = flights.for_key("b");
        assert_eq!(
            flights.0.lock().unwrap().len(),
            1,
            "a's lock must have been dropped"
        );
    }
}

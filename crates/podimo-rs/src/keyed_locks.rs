//! One async mutex per key, so only one task at a time does the upstream
//! work for that key and the others wait for its cached result.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};

#[derive(Clone, Default)]
pub(crate) struct KeyedLocks {
    locks: Arc<Mutex<HashMap<String, Arc<AsyncMutex<()>>>>>,
}

impl KeyedLocks {
    pub(crate) async fn lock(&self, key: &str) -> OwnedMutexGuard<()> {
        let lock = {
            let mut locks = self.locks.lock().expect("not poisoned");
            // Entries nobody holds or waits for: only the map's own
            // reference is left. Dropping them keeps the map small.
            locks.retain(|_, lock| Arc::strong_count(lock) > 1);
            Arc::clone(locks.entry(key.to_string()).or_default())
        };
        lock.lock_owned().await
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.locks.lock().expect("not poisoned").len()
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    const WAIT: Duration = Duration::from_millis(50);

    #[tokio::test]
    async fn a_held_key_blocks_until_its_guard_is_dropped() {
        let locks = KeyedLocks::default();
        let guard = locks.lock("a").await;
        assert!(tokio::time::timeout(WAIT, locks.lock("a")).await.is_err());
        drop(guard);
        assert!(tokio::time::timeout(WAIT, locks.lock("a")).await.is_ok());
    }

    #[tokio::test]
    async fn other_keys_do_not_wait() {
        let locks = KeyedLocks::default();
        let _a = locks.lock("a").await;
        assert!(tokio::time::timeout(WAIT, locks.lock("b")).await.is_ok());
    }

    #[tokio::test]
    async fn unused_entries_are_dropped() {
        let locks = KeyedLocks::default();
        drop(locks.lock("a").await);
        drop(locks.lock("b").await);
        drop(locks.lock("c").await);
        let _d = locks.lock("d").await;
        assert_eq!(locks.len(), 1);
    }
}

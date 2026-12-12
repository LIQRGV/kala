//! One decoded copy of a full checkpoint per process. Handles opened from
//! the same verified file read the same immutable base and keep only their
//! own changes, so a second handle on a world costs what it wrote since.
//!
//! This module only maps a key to a base that some handle still holds.
//! Verifying a checkpoint file stays with the code that loads it: a base is
//! looked up after that file's digests have been checked, and offered after
//! its payload decoded.
use crate::log::EntryId;
use crate::store::{GrownMap, PrefixVec};
use crate::world::index::Indexes;
use crate::world::journal::{Chain, StoredEntry};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, Weak};

/// What makes two full checkpoints the same bytes over the same journal:
/// the journal file's identity and the digest of the checkpoint's header
/// fields and payload.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct BaseKey {
    journal: (u64, u64),
    payload_digest: [u8; 32],
}

impl BaseKey {
    pub(super) fn new(journal: (u64, u64), payload_digest: [u8; 32]) -> Self {
        Self {
            journal,
            payload_digest,
        }
    }
}

/// The derived state a full checkpoint holds, as decoded: never changed
/// afterwards. A handle starts from clones of these fields, which share
/// every base table, and writes only to its own overlays. The catalog is
/// not here: it is small and each handle decodes its own.
pub(crate) struct DecodedBase {
    pub(super) indexes: Indexes,
    pub(super) chains: GrownMap<EntryId, Chain>,
    pub(super) entries: PrefixVec<StoredEntry>,
}

impl std::fmt::Debug for DecodedBase {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DecodedBase")
            .field("entries", &self.entries.len())
            .finish_non_exhaustive()
    }
}

/// Where checkpoint loading finds a base another handle already decoded,
/// and leaves one it had to decode itself.
pub(crate) trait BaseProvider: Sync {
    /// The live base decoded from the bytes `key` identifies, if any.
    fn lookup(&self, key: &BaseKey) -> Option<Arc<DecodedBase>>;

    /// Makes `base` available under `key` and returns the base to use: the
    /// one given, or one another handle offered first.
    fn offer(&self, key: BaseKey, base: Arc<DecodedBase>) -> Arc<DecodedBase>;
}

/// Shares nothing: every load decodes and owns its base. Doctor checks a
/// checkpoint file against the journal with this, never against memory.
pub(crate) struct Unshared;

impl BaseProvider for Unshared {
    fn lookup(&self, _: &BaseKey) -> Option<Arc<DecodedBase>> {
        None
    }

    fn offer(&self, _: BaseKey, base: Arc<DecodedBase>) -> Arc<DecodedBase> {
        base
    }
}

/// The bases some handle still holds, by key. The registry keeps none of
/// them alive: an entry ends with the last handle on its base.
#[derive(Debug, Default)]
pub struct BaseRegistry {
    live: Mutex<BTreeMap<BaseKey, Weak<DecodedBase>>>,
}

impl BaseRegistry {
    /// An empty registry, separate from the process-wide one. Tests open
    /// through their own so they share nothing with each other.
    pub const fn new() -> Self {
        Self {
            live: Mutex::new(BTreeMap::new()),
        }
    }

    /// How many bases are held by at least one handle.
    #[cfg(any(test, feature = "test-hooks"))]
    pub fn live(&self) -> usize {
        self.entries().len()
    }

    // A panic elsewhere cannot leave the map half-written: every critical
    // section is a single map operation.
    fn entries(&self) -> std::sync::MutexGuard<'_, BTreeMap<BaseKey, Weak<DecodedBase>>> {
        let mut live = self.live.lock().unwrap_or_else(|e| e.into_inner());
        live.retain(|_, base| base.strong_count() != 0);
        live
    }
}

impl BaseProvider for BaseRegistry {
    fn lookup(&self, key: &BaseKey) -> Option<Arc<DecodedBase>> {
        self.entries().get(key)?.upgrade()
    }

    fn offer(&self, key: BaseKey, base: Arc<DecodedBase>) -> Arc<DecodedBase> {
        let mut live = self.entries();
        if let Some(first) = live.get(&key).and_then(Weak::upgrade) {
            return first;
        }
        live.insert(key, Arc::downgrade(&base));
        base
    }
}

static PROCESS: BaseRegistry = BaseRegistry::new();

/// The registry every ordinary open in this process uses.
pub(crate) fn process_bases() -> &'static BaseRegistry {
    &PROCESS
}

#[cfg(test)]
mod tests {
    use super::{BaseKey, BaseProvider, BaseRegistry, DecodedBase, Unshared};
    use crate::store::{GrownMap, PrefixVec};
    use crate::value_table::fnv1a64;
    use crate::world::index::Indexes;
    use std::sync::Arc;

    fn base() -> Arc<DecodedBase> {
        Arc::new(DecodedBase {
            indexes: Indexes::new(fnv1a64),
            chains: GrownMap::default(),
            entries: PrefixVec::default(),
        })
    }

    fn key(n: u8) -> BaseKey {
        BaseKey::new((1, 2), [n; 32])
    }

    #[test]
    fn registry_returns_the_first_live_base_for_a_key() {
        let registry = BaseRegistry::new();
        assert!(registry.lookup(&key(1)).is_none());
        let first = registry.offer(key(1), base());
        let again = registry.offer(key(1), base());
        assert!(Arc::ptr_eq(&first, &again));
        assert!(Arc::ptr_eq(&first, &registry.lookup(&key(1)).unwrap()));
        assert_eq!(registry.live(), 1);
    }

    #[test]
    fn keys_differ_by_journal_and_by_digest() {
        let registry = BaseRegistry::new();
        let held = [
            registry.offer(key(1), base()),
            registry.offer(key(2), base()),
            registry.offer(BaseKey::new((1, 3), [1; 32]), base()),
            registry.offer(BaseKey::new((9, 2), [1; 32]), base()),
        ];
        assert_eq!(registry.live(), 4);
        for (i, a) in held.iter().enumerate() {
            for b in &held[i + 1..] {
                assert!(!Arc::ptr_eq(a, b));
            }
        }
    }

    #[test]
    fn an_entry_ends_with_its_last_holder() {
        let registry = BaseRegistry::new();
        let first = registry.offer(key(1), base());
        let second = registry.lookup(&key(1)).unwrap();
        drop(first);
        assert_eq!(registry.live(), 1);
        drop(second);
        assert_eq!(registry.live(), 0);
        assert!(registry.lookup(&key(1)).is_none());
        // The key is free for a base decoded later.
        let later = registry.offer(key(1), base());
        assert!(Arc::ptr_eq(&later, &registry.lookup(&key(1)).unwrap()));
    }

    #[test]
    fn unshared_keeps_nothing() {
        let own = base();
        assert!(Arc::ptr_eq(&own, &Unshared.offer(key(1), own.clone())));
        assert!(Unshared.lookup(&key(1)).is_none());
    }

    #[test]
    fn a_base_can_be_handed_between_threads() {
        fn shared<T: Send + Sync>() {}
        shared::<DecodedBase>();
        shared::<BaseRegistry>();
    }
}

//! Tiny in-memory TTL cache for dashboard reads of slow / rate-limited
//! upstreams (Gamma metadata, reward scoring, balance, Data API).
//!
//! Four read styles:
//!   * [`TtlCache::get_or_fetch`] — await a fresh value (fetches on miss/stale).
//!   * [`TtlCache::get_swr`] — stale-while-revalidate: return whatever is cached
//!     *now* (possibly stale or `None`) and refresh in the background, so a
//!     page or status strip never blocks on the network.
//!   * [`TtlCache::get_swr_capped`] — `get_swr` that never returns a value too
//!     old to show, and says whether one is on its way, for money numbers that
//!     must not show hours-old values as current.
//!   * [`TtlCache::get_swr_or_fetch`] — like `get_swr` while the value is a
//!     little stale, but a key never fetched, or one too old to show, waits for
//!     the fetch instead of showing nothing or something long out of date.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// Entry cap for caches that don't choose their own. Several caches are keyed by
/// user-influenced text (search box, slugs), so none may grow without bound.
pub const DEFAULT_CAPACITY: usize = 256;

/// Lock that survives poisoning: the guarded maps hold plain data that is valid
/// after a panic elsewhere, and one panicked task must not wedge every later read.
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

pub struct TtlCache<V> {
    ttl: Duration,
    /// Optional per-value freshness (e.g. a failed lookup retries sooner).
    ttl_for: Option<fn(&V) -> Duration>,
    capacity: usize,
    entries: Mutex<HashMap<String, Entry<V>>>,
    /// Keys with a background refresh in flight (dedupes `get_swr` refreshes).
    refreshing: Mutex<HashSet<String>>,
    /// Keys whose last background refresh ended without a value, until one
    /// lands: when [`Self::get_swr_capped`] may try the key again.
    failed: Mutex<HashMap<String, Instant>>,
}

/// One cached value.
struct Entry<V> {
    /// When it was stored: its age counts from here.
    at: Instant,
    /// When it was asked for. An answer asked for earlier than the one
    /// cached never replaces it, however late it lands.
    asked: Instant,
    /// How long it stays fresh.
    ttl: Duration,
    value: V,
}

/// What [`TtlCache::get_swr_capped`] has to show.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Capped<V> {
    /// A value fresh or recent enough to show.
    Value(V),
    /// Nothing to show yet: a refresh is on its way.
    Pending,
    /// Nothing to show, and nothing expected soon: the last refresh failed
    /// and the key is cooling down before the next try.
    Unavailable,
}

impl<V> Capped<V> {
    pub fn value(self) -> Option<V> {
        match self {
            Capped::Value(v) => Some(v),
            Capped::Pending | Capped::Unavailable => None,
        }
    }

    pub fn is_pending(&self) -> bool {
        matches!(self, Capped::Pending)
    }

    pub fn map<U>(self, f: impl FnOnce(V) -> U) -> Capped<U> {
        match self {
            Capped::Value(v) => Capped::Value(f(v)),
            Capped::Pending => Capped::Pending,
            Capped::Unavailable => Capped::Unavailable,
        }
    }
}

/// Frees a key's `refreshing` slot when the refresh task ends — including when
/// the fetch panics, which would otherwise leave the key un-refreshable forever.
struct RefreshGuard<V: Clone + Send + 'static> {
    cache: Arc<TtlCache<V>>,
    key: String,
    /// When the refresh started: see [`TtlCache::put_answer`].
    asked: Instant,
    landed: bool,
}

impl<V: Clone + Send + 'static> RefreshGuard<V> {
    fn land(&mut self, value: V) {
        self.cache.put_answer(&self.key, value, self.asked);
        self.landed = true;
    }
}

impl<V: Clone + Send + 'static> Drop for RefreshGuard<V> {
    fn drop(&mut self) {
        lock(&self.cache.refreshing).remove(&self.key);
        if !self.landed {
            let mut failed = lock(&self.cache.failed);
            // Keys can be user-influenced text: bounded like the entries. Losing
            // a mark only lets a failing key be tried a little sooner.
            if failed.len() >= self.cache.capacity {
                failed.clear();
            }
            // One TTL of cooldown: a failing upstream is asked no more often
            // than a working one.
            failed.insert(self.key.clone(), Instant::now() + self.cache.ttl);
        }
    }
}

impl<V: Clone + Send + 'static> TtlCache<V> {
    pub fn new(ttl: Duration) -> Self {
        Self::with_capacity(ttl, DEFAULT_CAPACITY)
    }

    pub fn with_capacity(ttl: Duration, capacity: usize) -> Self {
        Self {
            ttl,
            ttl_for: None,
            capacity: capacity.max(1),
            entries: Mutex::new(HashMap::new()),
            refreshing: Mutex::new(HashSet::new()),
            failed: Mutex::new(HashMap::new()),
        }
    }

    /// Let each value choose how long it stays fresh, instead of the cache-wide TTL.
    pub fn with_ttl_for(mut self, ttl_for: fn(&V) -> Duration) -> Self {
        self.ttl_for = Some(ttl_for);
        self
    }

    /// Number of cached entries (fresh or stale).
    pub fn len(&self) -> usize {
        lock(&self.entries).len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Cached value and whether it is still fresh.
    pub fn peek(&self, key: &str) -> Option<(V, bool)> {
        self.peek_aged(key).map(|(v, fresh, _)| (v, fresh))
    }

    /// Cached value, whether it is still fresh, and how old it is.
    fn peek_aged(&self, key: &str) -> Option<(V, bool, Duration)> {
        let entries = lock(&self.entries);
        entries.get(key).map(|e| {
            let age = e.at.elapsed();
            (e.value.clone(), age < e.ttl, age)
        })
    }

    /// Cached value young enough to show (see [`Self::useless_after`]),
    /// without fetching anything.
    pub fn peek_capped(&self, key: &str) -> Option<V> {
        self.peek_showable(key).and_then(|(v, showable)| showable.then_some(v))
    }

    /// Cached value and whether it is young enough to show, read under one
    /// lock: a value landing meanwhile can't make "none yet" look like "too old".
    pub fn peek_showable(&self, key: &str) -> Option<(V, bool)> {
        self.peek_aged(key).map(|(v, _, age)| (v, age < self.useless_after()))
    }

    /// Age past which an entry is too old to show as anything useful: eviction
    /// drops it first, and [`Self::get_swr_or_fetch`] waits for a new value.
    fn useless_after(&self) -> Duration {
        self.ttl.saturating_mul(4)
    }

    /// Insert, keeping the cache within capacity: a new key into a full cache first
    /// drops entries past a few TTLs (they can't be served as anything useful),
    /// then the oldest entry until there is room.
    pub fn put(&self, key: &str, value: V) {
        self.put_at(key, value, Instant::now());
    }

    /// [`Self::put`] with the time the value was fetched (tests age entries this way).
    pub(crate) fn put_at(&self, key: &str, value: V, at: Instant) {
        self.insert(key, value, at, at, true);
    }

    /// Cache `value`, the answer to a fetch started at `asked`, unless the
    /// cached value was asked for later: two fetches of a key at once may
    /// answer out of order, and the older answer must not replace the newer.
    pub fn put_answer(&self, key: &str, value: V, asked: Instant) {
        self.insert(key, value, Instant::now(), asked, false);
    }

    /// Store `value` as stored at `at` and asked for at `asked`; with
    /// `replace_newer` false, a cached value asked for after `asked` stays.
    fn insert(&self, key: &str, value: V, at: Instant, asked: Instant, replace_newer: bool) {
        let mut entries = lock(&self.entries);
        if !replace_newer && entries.get(key).is_some_and(|e| e.asked > asked) {
            return;
        }
        lock(&self.failed).remove(key);
        if !entries.contains_key(key) && entries.len() >= self.capacity {
            let horizon = self.useless_after();
            entries.retain(|_, e| e.at.elapsed() < horizon);
            while entries.len() >= self.capacity {
                let Some(oldest) = entries.iter().min_by_key(|(_, e)| e.at).map(|(k, _)| k.clone()) else {
                    break;
                };
                entries.remove(&oldest);
            }
        }
        let ttl = self.ttl_for.map_or(self.ttl, |f| f(&value));
        entries.insert(key.to_string(), Entry { at, asked, ttl, value });
    }

    /// Fresh cached value, or await `fetch` and cache its success (unless a
    /// newer answer landed meanwhile: see [`Self::put_answer`]). Errors are
    /// not cached; a stale value is returned instead of an error if one exists.
    pub async fn get_or_fetch<F, Fut, E>(&self, key: &str, fetch: F) -> Result<V, E>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<V, E>>,
    {
        let stale = match self.peek(key) {
            Some((v, true)) => return Ok(v),
            Some((v, false)) => Some(v),
            None => None,
        };
        let asked = Instant::now();
        match fetch().await {
            Ok(v) => {
                self.put_answer(key, v.clone(), asked);
                Ok(v)
            }
            Err(e) => stale.ok_or(e),
        }
    }

    /// Stale-while-revalidate: returns the cached value immediately (or `None`)
    /// and, if it is missing or stale, refreshes it in a background task.
    pub fn get_swr<F, Fut, E>(self: &Arc<Self>, key: &str, fetch: F) -> Option<V>
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: Future<Output = Result<V, E>> + Send + 'static,
        E: Send + 'static,
    {
        let current = self.peek(key);
        if !matches!(current, Some((_, true))) {
            self.refresh_in_background(key, fetch);
        }
        current.map(|(v, _)| v)
    }

    /// [`Self::get_swr`], but a value too old to show (4 TTLs or more: nothing
    /// read it for that long, so it may predate a fill or a payout since) is
    /// never returned. Without a value to show, the read says whether one is
    /// on its way (so a page can look again soon) or the last refresh failed
    /// less than a TTL ago: then no refresh starts, so a failing upstream isn't
    /// hammered, until the key is due again. Never waits.
    pub fn get_swr_capped<F, Fut, E>(self: &Arc<Self>, key: &str, fetch: F) -> Capped<V>
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: Future<Output = Result<V, E>> + Send + 'static,
        E: Send + 'static,
    {
        let current = self.peek_aged(key);
        let cooling = lock(&self.failed).get(key).is_some_and(|due| Instant::now() < *due);
        if !matches!(current, Some((_, true, _))) && !cooling {
            self.refresh_in_background(key, fetch);
        }
        match current {
            Some((v, _, age)) if age < self.useless_after() => Capped::Value(v),
            _ if cooling => Capped::Unavailable,
            _ => Capped::Pending,
        }
    }

    /// Cached value at once while it is fresh or only a little stale (younger
    /// than 4 TTLs), with a stale one refreshed in the background. A key never
    /// fetched, or one too old to show (it may predate a fill since), awaits
    /// `fetch` as [`Self::get_or_fetch`] does, so the page shows data rather
    /// than nothing or something long out of date. Errors are not cached, and a
    /// failed fetch or refresh keeps the last value.
    ///
    /// At most one background refresh per key runs at a time; two reads of a
    /// key that must wait each run their own fetch.
    pub async fn get_swr_or_fetch<F, Fut, E>(self: &Arc<Self>, key: &str, fetch: F) -> Result<V, E>
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: Future<Output = Result<V, E>> + Send + 'static,
        E: Send + 'static,
    {
        match self.peek_aged(key) {
            Some((v, true, _)) => Ok(v),
            Some((v, false, age)) if age < self.useless_after() => {
                self.refresh_in_background(key, fetch);
                Ok(v)
            }
            _ => self.get_or_fetch(key, fetch).await,
        }
    }

    /// Run `fetch` in a background task and cache its success, unless a refresh
    /// for `key` is already in flight. A failure leaves the cached value as is.
    fn refresh_in_background<F, Fut, E>(self: &Arc<Self>, key: &str, fetch: F)
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: Future<Output = Result<V, E>> + Send + 'static,
        E: Send + 'static,
    {
        if !lock(&self.refreshing).insert(key.to_string()) {
            return;
        }
        let mut guard =
            RefreshGuard { cache: Arc::clone(self), key: key.to_string(), asked: Instant::now(), landed: false };
        tokio::spawn(async move {
            if let Ok(v) = fetch().await {
                guard.land(v);
            }
            // `guard` drops here (or during unwind), releasing the refresh slot
            // and marking a refresh that brought no value as failed.
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn get_or_fetch_caches_and_falls_back_to_stale() {
        let c: TtlCache<u32> = TtlCache::new(Duration::from_millis(30));
        let v: Result<u32, ()> = c.get_or_fetch("k", || async { Ok(1) }).await;
        assert_eq!(v, Ok(1));
        // Fresh hit — fetch not called.
        let v: Result<u32, ()> = c.get_or_fetch("k", || async { panic!("should be cached") }).await;
        assert_eq!(v, Ok(1));
        tokio::time::sleep(Duration::from_millis(40)).await;
        // Stale + failing fetch → stale value rather than an error.
        let v: Result<u32, &str> = c.get_or_fetch("k", || async { Err("down") }).await;
        assert_eq!(v, Ok(1));
    }

    #[tokio::test]
    async fn swr_returns_immediately_then_fills() {
        let c: Arc<TtlCache<u32>> = Arc::new(TtlCache::new(Duration::from_secs(60)));
        assert_eq!(c.get_swr("k", || async { Ok::<_, ()>(7) }), None);
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(c.get_swr("k", || async { Ok::<_, ()>(8) }), Some(7));
    }

    /// Short, so `ago` never reaches back past boot: on Windows an `Instant`
    /// counts from boot, and a fresh CI runner may have been up for less than
    /// the oldest age these tests use (5 TTLs).
    const TTL: Duration = Duration::from_secs(10);

    /// The moment `age` ago.
    fn ago(age: Duration) -> Instant {
        Instant::now().checked_sub(age).unwrap()
    }

    /// A cache holding `k` = 1, stale but young enough to show at once.
    fn stale_cache() -> Arc<TtlCache<u32>> {
        let c = Arc::new(TtlCache::new(TTL));
        c.put_at("k", 1, ago(TTL * 3 / 2));
        assert_eq!(c.peek("k"), Some((1, false)));
        c
    }

    /// Let background refreshes run (the test runtime is single-threaded) until
    /// `key` holds `want`.
    async fn settle(c: &TtlCache<u32>, key: &str, want: u32) {
        for _ in 0..100 {
            if c.peek(key).map(|(v, _)| v) == Some(want) {
                return;
            }
            tokio::task::yield_now().await;
        }
        panic!("{key} never became {want}: {:?}", c.peek(key));
    }

    async fn yield_a_while() {
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
    }

    #[tokio::test]
    async fn swr_or_fetch_serves_a_stale_value_without_waiting_for_the_refresh() {
        use futures_util::FutureExt;
        let c = stale_cache();
        let (tx, rx) = tokio::sync::oneshot::channel::<u32>();
        let read = c.get_swr_or_fetch("k", move || async move { rx.await.map_err(|_| "dropped") });
        assert_eq!(read.now_or_never(), Some(Ok(1)), "a stale value is served at once");
        // The refresh carries on in the background and lands for the next read.
        tx.send(2).unwrap();
        settle(&c, "k", 2).await;
    }

    /// A value past the useless horizon (4 TTLs) may predate whatever changed
    /// since, e.g. a fill hours ago: the read waits for a new one instead.
    #[tokio::test]
    async fn swr_or_fetch_waits_for_a_value_too_old_to_show() {
        use futures_util::FutureExt;
        let c: Arc<TtlCache<u32>> = Arc::new(TtlCache::new(TTL));
        // Just inside the horizon: served at once, even with a fetch that never ends.
        c.put_at("k", 1, ago(TTL * 4 - Duration::from_secs(1)));
        let read = c.get_swr_or_fetch("k", std::future::pending::<Result<u32, ()>>);
        assert_eq!(read.now_or_never(), Some(Ok(1)));
        // Past it: the fetch is awaited and its value served and cached.
        let c: Arc<TtlCache<u32>> = Arc::new(TtlCache::new(TTL));
        c.put_at("k", 1, ago(TTL * 5));
        assert_eq!(c.get_swr_or_fetch("k", || async { Ok::<_, &str>(2) }).await, Ok(2), "too old to show");
        assert_eq!(c.peek("k"), Some((2, true)));
        // A failed fetch still falls back to the old value, as `get_or_fetch` does.
        c.put_at("k", 1, ago(TTL * 5));
        assert_eq!(c.get_swr_or_fetch("k", || async { Err::<u32, _>("down") }).await, Ok(1));
        assert_eq!(c.peek("k"), Some((1, false)), "the error is not cached");
    }

    #[tokio::test]
    async fn swr_or_fetch_runs_one_refresh_per_key_at_a_time() {
        use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
        let c = stale_cache();
        let calls = Arc::new(AtomicUsize::new(0));
        let (tx, rx) = tokio::sync::oneshot::channel::<u32>();
        let n = Arc::clone(&calls);
        let first = c.get_swr_or_fetch("k", move || {
            n.fetch_add(1, SeqCst);
            async move { rx.await.map_err(|_| ()) }
        });
        assert_eq!(first.await, Ok(1));
        yield_a_while().await;
        let n = Arc::clone(&calls);
        let second = c.get_swr_or_fetch("k", move || {
            n.fetch_add(1, SeqCst);
            async { Ok::<_, ()>(9) }
        });
        assert_eq!(second.await, Ok(1), "still the stale value while the first refresh is out");
        yield_a_while().await;
        assert_eq!(calls.load(SeqCst), 1, "no second refresh while one is in flight");
        tx.send(2).unwrap();
        settle(&c, "k", 2).await;
    }

    #[tokio::test]
    async fn swr_or_fetch_keeps_the_last_value_when_a_refresh_fails() {
        let c = stale_cache();
        assert_eq!(c.get_swr_or_fetch("k", || async { Err::<u32, _>("down") }).await, Ok(1));
        yield_a_while().await;
        assert_eq!(c.peek("k").map(|(v, _)| v), Some(1), "a failure never replaces the value");
        // The failed refresh freed its slot: the next stale read refreshes again.
        assert_eq!(c.get_swr_or_fetch("k", || async { Ok::<_, &str>(3) }).await, Ok(1));
        settle(&c, "k", 3).await;
    }

    /// Two reads at once: the one asked first answers last. Its older answer
    /// goes to its caller but never replaces the newer one in the cache, for
    /// an awaited read and for a background refresh alike.
    #[tokio::test]
    async fn an_older_answer_landing_last_never_replaces_a_newer_one() {
        let c: Arc<TtlCache<u32>> = Arc::new(TtlCache::new(TTL));
        let (tx, rx) = tokio::sync::oneshot::channel::<u32>();
        let older = tokio::spawn({
            let c = Arc::clone(&c);
            async move { c.get_or_fetch("k", move || async move { rx.await.map_err(|_| ()) }).await }
        });
        yield_a_while().await;
        assert_eq!(c.get_or_fetch("k", || async { Ok::<_, ()>(2) }).await, Ok(2));
        tx.send(1).unwrap();
        assert_eq!(older.await.unwrap(), Ok(1), "its caller still gets its own answer");
        assert_eq!(c.peek("k"), Some((2, true)));

        c.put_at("k", 2, ago(TTL * 2));
        let (tx, rx) = tokio::sync::oneshot::channel::<u32>();
        assert_eq!(c.get_swr("k", move || async move { rx.await.map_err(|_| ()) }), Some(2));
        yield_a_while().await;
        assert_eq!(c.get_or_fetch("k", || async { Ok::<_, ()>(3) }).await, Ok(3));
        tx.send(1).unwrap();
        yield_a_while().await;
        assert_eq!(c.peek("k"), Some((3, true)), "the refresh asked first lands last and is dropped");
    }

    #[test]
    fn peek_capped_hides_only_a_value_too_old_to_show() {
        let c: TtlCache<u32> = TtlCache::new(TTL);
        assert_eq!(c.peek_capped("k"), None);
        c.put_at("k", 1, ago(TTL * 3 / 2));
        assert_eq!(c.peek_capped("k"), Some(1), "stale but young enough to show");
        c.put_at("k", 1, ago(TTL * 4 + Duration::from_secs(1)));
        assert_eq!(c.peek_capped("k"), None);
        assert_eq!(c.peek("k"), Some((1, false)), "still cached");
    }

    #[tokio::test]
    async fn swr_or_fetch_awaits_only_a_cold_key_and_never_caches_an_error() {
        use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
        let c: Arc<TtlCache<u32>> = Arc::new(TtlCache::new(Duration::from_secs(60)));
        assert_eq!(c.get_swr_or_fetch("k", || async { Err::<u32, _>("down") }).await, Err("down"));
        assert!(c.peek("k").is_none(), "an error is never cached");
        assert_eq!(c.get_swr_or_fetch("k", || async { Ok::<_, &str>(4) }).await, Ok(4));
        assert_eq!(c.peek("k"), Some((4, true)));
        // A fresh value is served without any refresh.
        let calls = Arc::new(AtomicUsize::new(0));
        let n = Arc::clone(&calls);
        let read = c.get_swr_or_fetch("k", move || {
            n.fetch_add(1, SeqCst);
            async { Ok::<_, &str>(5) }
        });
        assert_eq!(read.await, Ok(4));
        yield_a_while().await;
        assert_eq!(calls.load(SeqCst), 0);
    }

    #[tokio::test]
    async fn swr_capped_serves_a_fresh_or_a_little_stale_value() {
        let c: Arc<TtlCache<u32>> = Arc::new(TtlCache::new(TTL));
        c.put("k", 1);
        assert_eq!(c.get_swr_capped("k", || async { Err::<u32, _>("not asked: fresh") }), Capped::Value(1));
        let c = stale_cache();
        assert_eq!(c.get_swr_capped("k", || async { Ok::<_, ()>(2) }), Capped::Value(1), "a little stale");
        settle(&c, "k", 2).await;
    }

    /// A value past the useless horizon (4 TTLs) is never served: the read
    /// says one is on its way, and the refresh lands for a later read.
    #[tokio::test]
    async fn swr_capped_never_serves_a_value_too_old_to_show() {
        let c: Arc<TtlCache<u32>> = Arc::new(TtlCache::new(TTL));
        c.put_at("k", 1, ago(TTL * 4 - Duration::from_secs(1)));
        assert_eq!(c.get_swr_capped("k", std::future::pending::<Result<u32, ()>>), Capped::Value(1), "inside");
        let c: Arc<TtlCache<u32>> = Arc::new(TtlCache::new(TTL));
        c.put_at("k", 1, ago(TTL * 5));
        let (tx, rx) = tokio::sync::oneshot::channel::<u32>();
        let read = c.get_swr_capped("k", move || async move { rx.await.map_err(|_| "dropped") });
        assert_eq!(read, Capped::Pending, "never the old value");
        tx.send(2).unwrap();
        settle(&c, "k", 2).await;
        assert_eq!(c.get_swr_capped("k", || async { Err::<u32, _>("not asked: fresh") }), Capped::Value(2));
        // A key never read is on its way too.
        assert_eq!(c.get_swr_capped("new", std::future::pending::<Result<u32, ()>>), Capped::Pending);
    }

    /// After a failed refresh the read says so and asks nothing for one TTL
    /// (a page then stops looking again soon); once due, it tries again, one
    /// refresh at a time, as on its way, and a landed value clears it.
    #[tokio::test]
    async fn swr_capped_cools_down_after_a_failed_refresh_then_tries_again() {
        use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
        let ttl = Duration::from_millis(200);
        let c: Arc<TtlCache<u32>> = Arc::new(TtlCache::new(ttl));
        c.put_at("k", 1, ago(ttl * 5));
        assert_eq!(c.get_swr_capped("k", || async { Err::<u32, _>("down") }), Capped::Pending);
        yield_a_while().await;
        let calls = Arc::new(AtomicUsize::new(0));
        let counted = |calls: &Arc<AtomicUsize>, v: Result<u32, &'static str>| {
            let n = Arc::clone(calls);
            move || {
                n.fetch_add(1, SeqCst);
                async move { v }
            }
        };
        let read = c.get_swr_capped("k", counted(&calls, Ok(9)));
        assert_eq!(read, Capped::Unavailable, "not the old value, and not pending");
        yield_a_while().await;
        assert_eq!(calls.load(SeqCst), 0, "nothing asked while cooling down");
        tokio::time::sleep(ttl + Duration::from_millis(50)).await;
        let (tx, rx) = tokio::sync::oneshot::channel::<u32>();
        let read = c.get_swr_capped("k", move || async move { rx.await.map_err(|_| "dropped") });
        assert_eq!(read, Capped::Pending, "due again: on its way");
        assert_eq!(c.get_swr_capped("k", counted(&calls, Ok(9))), Capped::Pending);
        yield_a_while().await;
        assert_eq!(calls.load(SeqCst), 0, "no second refresh while one is in flight");
        tx.send(2).unwrap();
        settle(&c, "k", 2).await;
        assert_eq!(c.get_swr_capped("k", || async { Err::<u32, _>("not asked: fresh") }), Capped::Value(2));
    }

    #[test]
    fn never_exceeds_capacity_and_evicts_the_oldest_first() {
        let c: TtlCache<u32> = TtlCache::with_capacity(Duration::from_secs(60), 3);
        for (i, k) in ["a", "b", "c"].into_iter().enumerate() {
            c.put(k, i as u32);
            std::thread::sleep(Duration::from_millis(2));
        }
        c.put("d", 3);
        assert_eq!(c.len(), 3);
        assert!(c.peek("a").is_none(), "oldest entry is evicted");
        assert!(c.peek("b").is_some() && c.peek("c").is_some() && c.peek("d").is_some());
        // Overwriting an existing key never evicts anything.
        c.put("b", 99);
        assert_eq!(c.len(), 3);
        assert_eq!(c.peek("b").unwrap().0, 99);
        // A flood of distinct keys stays bounded.
        for i in 0..1000 {
            c.put(&format!("k{i}"), i);
        }
        assert_eq!(c.len(), 3);
    }

    #[test]
    fn expired_entries_are_dropped_before_live_ones_when_full() {
        let c: TtlCache<u32> = TtlCache::with_capacity(Duration::from_millis(5), 2);
        c.put("old", 1);
        std::thread::sleep(Duration::from_millis(30)); // > 4 × ttl
        c.put("live", 2);
        c.put("new", 3); // full: "old" is expired and goes, "live" survives
        assert!(c.peek("old").is_none());
        assert!(c.peek("live").is_some() && c.peek("new").is_some());
    }

    #[test]
    fn values_can_choose_their_own_freshness() {
        let c: TtlCache<u32> = TtlCache::new(Duration::from_secs(60)).with_ttl_for(|v| {
            if *v == 0 {
                Duration::from_millis(5)
            } else {
                Duration::from_secs(60)
            }
        });
        c.put("ok", 1);
        c.put("failed", 0);
        std::thread::sleep(Duration::from_millis(20));
        assert_eq!(c.peek("ok"), Some((1, true)));
        assert_eq!(c.peek("failed"), Some((0, false)), "short-lived value is stale already");
    }

    #[tokio::test]
    async fn a_panicking_refresh_frees_its_slot() {
        let c: Arc<TtlCache<u32>> = Arc::new(TtlCache::new(Duration::from_secs(60)));
        let _ = c.get_swr("k", || async {
            if true {
                panic!("upstream exploded");
            }
            Ok::<u32, ()>(0)
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        // The slot was released, so the next read can start a working refresh.
        assert_eq!(c.get_swr("k", || async { Ok::<_, ()>(5) }), None);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(c.peek("k").map(|(v, _)| v), Some(5));
    }
}

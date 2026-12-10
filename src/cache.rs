//! Tiny in-memory TTL cache for dashboard reads of slow / rate-limited
//! upstreams (Gamma metadata, reward scoring, balance, Data API).
//!
//! Four read styles:
//!   * [`TtlCache::get_or_fetch`] — await a fresh value (fetches on miss/stale).
//!   * [`TtlCache::get_swr`] — stale-while-revalidate: return whatever is cached
//!     *now* (possibly stale or `None`) and refresh in the background, so a
//!     page or status strip never blocks on the network.
//!   * [`TtlCache::get_swr_or_fetch`] — like `get_swr` while the value is a
//!     little stale, but a key never fetched, or one too old to show, waits for
//!     the fetch instead of showing nothing or something long out of date.
//!   * [`TtlCache::get_swr_or_wait`] — `get_swr_or_fetch` with a cap on that
//!     wait, for a page that shows "no value" rather than hold up its other
//!     numbers for a slow upstream.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use tokio::sync::Notify;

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
    /// key → (stored at, fresh for, value)
    entries: Mutex<HashMap<String, (Instant, Duration, V)>>,
    /// Keys with a background refresh in flight (dedupes `get_swr` refreshes).
    refreshing: Mutex<HashSet<String>>,
    /// Woken whenever a background refresh ends, for reads waiting on one.
    refresh_ended: Notify,
}

/// Frees a key's `refreshing` slot when the refresh task ends — including when
/// the fetch panics, which would otherwise leave the key un-refreshable forever.
struct RefreshGuard<V: Clone + Send + 'static> {
    cache: Arc<TtlCache<V>>,
    key: String,
}

impl<V: Clone + Send + 'static> Drop for RefreshGuard<V> {
    fn drop(&mut self) {
        lock(&self.cache.refreshing).remove(&self.key);
        self.cache.refresh_ended.notify_waiters();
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
            refresh_ended: Notify::new(),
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
        entries.get(key).map(|(at, ttl, v)| {
            let age = at.elapsed();
            (v.clone(), age < *ttl, age)
        })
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
        let mut entries = lock(&self.entries);
        if !entries.contains_key(key) && entries.len() >= self.capacity {
            let horizon = self.useless_after();
            entries.retain(|_, (at, _, _)| at.elapsed() < horizon);
            while entries.len() >= self.capacity {
                let Some(oldest) = entries.iter().min_by_key(|(_, (at, _, _))| *at).map(|(k, _)| k.clone()) else {
                    break;
                };
                entries.remove(&oldest);
            }
        }
        let ttl = self.ttl_for.map_or(self.ttl, |f| f(&value));
        entries.insert(key.to_string(), (at, ttl, value));
    }

    /// Fresh cached value, or await `fetch` and cache its success. Errors are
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
        match fetch().await {
            Ok(v) => {
                self.put(key, v.clone());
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

    /// [`Self::get_swr_or_fetch`] for a page that must not wait long: a key
    /// never fetched, or one too old to show, waits at most `wait` for a
    /// background refresh, which carries on past that and caches its value for
    /// later reads. `None` when no value lands in time or the refresh fails:
    /// never the value too old to show, and never an error passed off as one.
    ///
    /// Reads that wait on a key share its one refresh.
    pub async fn get_swr_or_wait<F, Fut, E>(self: &Arc<Self>, key: &str, fetch: F, wait: Duration) -> Option<V>
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: Future<Output = Result<V, E>> + Send + 'static,
        E: Send + 'static,
    {
        match self.peek_aged(key) {
            Some((v, true, _)) => return Some(v),
            Some((v, false, age)) if age < self.useless_after() => {
                self.refresh_in_background(key, fetch);
                return Some(v);
            }
            _ => self.refresh_in_background(key, fetch),
        }
        tokio::time::timeout(wait, self.refreshed(key)).await.ok().flatten()
    }

    /// Wait until no refresh of `key` is in flight, then its value if one young
    /// enough to show is cached (`None` after a failed refresh).
    async fn refreshed(&self, key: &str) -> Option<V> {
        loop {
            let ended = self.refresh_ended.notified();
            let mut ended = std::pin::pin!(ended);
            // Registered before the check, so a refresh ending in between still wakes us.
            ended.as_mut().enable();
            if !lock(&self.refreshing).contains(key) {
                return self.peek_aged(key).filter(|(_, _, age)| *age < self.useless_after()).map(|(v, _, _)| v);
            }
            ended.await;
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
        let guard = RefreshGuard { cache: Arc::clone(self), key: key.to_string() };
        tokio::spawn(async move {
            if let Ok(v) = fetch().await {
                guard.cache.put(&guard.key, v);
            }
            // `guard` drops here (or during unwind), releasing the refresh slot.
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

    /// Long enough that a wait for a refresh that lands never runs out.
    const WAIT: Duration = Duration::from_secs(8);

    #[tokio::test]
    async fn swr_or_wait_serves_a_fresh_or_a_little_stale_value_at_once() {
        use futures_util::FutureExt;
        let c: Arc<TtlCache<u32>> = Arc::new(TtlCache::new(TTL));
        c.put("k", 1);
        let read = c.get_swr_or_wait("k", || async { Err::<u32, _>("not asked: fresh") }, WAIT);
        assert_eq!(read.now_or_never(), Some(Some(1)));
        let c = stale_cache();
        let read = c.get_swr_or_wait("k", || async { Ok::<_, ()>(2) }, WAIT);
        assert_eq!(read.now_or_never(), Some(Some(1)), "a little stale: served at once");
        settle(&c, "k", 2).await;
    }

    #[tokio::test]
    async fn swr_or_wait_waits_for_a_value_too_old_to_show_and_never_shows_it() {
        let c: Arc<TtlCache<u32>> = Arc::new(TtlCache::new(TTL));
        c.put_at("k", 1, ago(TTL * 5));
        assert_eq!(c.get_swr_or_wait("k", || async { Ok::<_, ()>(2) }, WAIT).await, Some(2));
        assert_eq!(c.peek("k"), Some((2, true)));
        c.put_at("k", 1, ago(TTL * 5));
        assert_eq!(c.get_swr_or_wait("k", || async { Err::<u32, _>("down") }, WAIT).await, None, "failed");
        assert_eq!(c.peek("k"), Some((1, false)), "the error is not cached");
        // A key never read waits too.
        assert_eq!(c.get_swr_or_wait("new", || async { Ok::<_, ()>(3) }, WAIT).await, Some(3));
    }

    /// The wait is bounded, but the refresh isn't cut short by it: its value
    /// lands for the next read.
    #[tokio::test(start_paused = true)]
    async fn swr_or_wait_gives_up_after_the_wait_and_the_refresh_lands_later() {
        let c: Arc<TtlCache<u32>> = Arc::new(TtlCache::new(TTL));
        c.put_at("k", 1, ago(TTL * 5));
        let (tx, rx) = tokio::sync::oneshot::channel::<u32>();
        let started = tokio::time::Instant::now();
        let read = c.get_swr_or_wait("k", move || async move { rx.await.map_err(|_| "dropped") }, WAIT).await;
        assert_eq!(read, None);
        assert_eq!(started.elapsed(), WAIT);
        tx.send(2).unwrap();
        settle(&c, "k", 2).await;
    }

    #[tokio::test]
    async fn swr_or_wait_reads_waiting_on_a_key_share_one_refresh() {
        use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
        let c: Arc<TtlCache<u32>> = Arc::new(TtlCache::new(TTL));
        c.put_at("k", 1, ago(TTL * 5));
        let calls = Arc::new(AtomicUsize::new(0));
        let (tx, rx) = tokio::sync::oneshot::channel::<u32>();
        let n = Arc::clone(&calls);
        let first = c.get_swr_or_wait(
            "k",
            move || {
                n.fetch_add(1, SeqCst);
                async move { rx.await.map_err(|_| ()) }
            },
            WAIT,
        );
        let n = Arc::clone(&calls);
        let second = c.get_swr_or_wait(
            "k",
            move || {
                n.fetch_add(1, SeqCst);
                async { Ok::<_, ()>(9) }
            },
            WAIT,
        );
        let answer = async {
            yield_a_while().await;
            tx.send(2).unwrap();
        };
        let (first, second, ()) = tokio::join!(first, second, answer);
        assert_eq!((first, second), (Some(2), Some(2)));
        assert_eq!(calls.load(SeqCst), 1);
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

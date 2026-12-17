//! Samples "Today so far" once a minute while the engine runs, into
//! `today_samples`, for the rewards chart's Today range.
//!
//! The sampler is the one fetcher of today's reward entries: it reads them
//! into `Caches::reward_markets` under today's key every minute, and while it
//! feeds a day (`RewardFeed`) pages only read that key. Before its first
//! value of a day, a fresh value a page just fetched is used instead of a
//! second fetch.

use std::future::Future;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, NaiveDate, Utc};
use polymarket_client_sdk_v2::clob::types::response::UserRewardsEarningResponse;
use rust_decimal::Decimal;
use tokio::task::JoinHandle;

use super::rewards::{fetch_entries_on, total_earned};
use super::state::{Caches, WebState};
use super::today_samples::{self, Sample};

/// How often today's total is sampled.
pub const SAMPLE_EVERY: Duration = Duration::from_secs(60);

/// The longest wait between reads while they fail.
const MAX_BACKOFF: Duration = Duration::from_secs(15 * 60);

/// Today's reward entries as Polymarket gives them.
type Entries = Arc<Vec<UserRewardsEarningResponse>>;

/// Start sampling: at once, then every [`SAMPLE_EVERY`] (longer while reads
/// fail). Ends when `stop` resolves; the caller awaits the handle so no
/// write is cut short.
pub fn spawn<S>(state: &WebState, stop: S) -> JoinHandle<()>
where
    S: Future<Output = ()> + Send + 'static,
{
    let dir = today_samples::dir_in(state.store.dir());
    let engine = state.engine_handle.clone();
    let entries = move |day: NaiveDate| {
        let engine = engine.clone();
        async move { engine.get().await.map(|(executor, _)| fetch_entries_on(executor, day)) }
    };
    tokio::spawn(run(dir, Arc::clone(&state.caches), entries, Utc::now, stop))
}

/// Clears the feed when the sampler ends, however it ends (stopped, aborted
/// or panicked), so pages go back to fetching for themselves.
struct FeedRelease(Arc<Caches>);

impl Drop for FeedRelease {
    fn drop(&mut self) {
        self.0.reward_feed.set(None);
    }
}

/// The sampler: `entries(day)` gives the fetch of `day`'s entries, `None`
/// while the engine isn't running; `now` is the clock.
async fn run<E, EFut, F, C, S>(dir: PathBuf, caches: Arc<Caches>, entries: E, now: C, stop: S)
where
    E: Fn(NaiveDate) -> EFut,
    EFut: Future<Output = Option<F>>,
    F: Future<Output = eyre::Result<Entries>>,
    C: Fn() -> DateTime<Utc>,
    S: Future<Output = ()>,
{
    let _release = FeedRelease(Arc::clone(&caches));
    tokio::pin!(stop);
    let mut backoff = Backoff::default();
    let mut pruned_on: Option<NaiveDate> = None;
    let mut writes_failing = false;
    loop {
        let at = now();
        let day = at.date_naive();
        if pruned_on != Some(day) {
            pruned_on = Some(day);
            match today_samples::prune(&dir, day).await {
                Ok(0) => {}
                Ok(n) => tracing::info!(
                    "today's rewards samples: {n} day file(s) past {} days deleted",
                    today_samples::KEEP_DAYS
                ),
                Err(e) => tracing::warn!("today's rewards samples: old day files not deleted: {e}"),
            }
        }
        let read = tokio::select! {
            read = read_total(&caches, day, &entries) => read,
            () = &mut stop => break,
        };
        if let Read::Total(total) = &read {
            // Not raced with `stop`: a write once begun is finished.
            match today_samples::append(&dir, &Sample { at, total: *total }).await {
                Ok(()) if writes_failing => {
                    writes_failing = false;
                    tracing::info!("today's rewards samples are saved again");
                }
                Ok(()) => {}
                Err(e) if !writes_failing => {
                    writes_failing = true;
                    tracing::warn!("today's rewards sample not saved: {e} (no more warnings until one is saved)");
                }
                Err(_) => {}
            }
        }
        let (wait, change) = backoff.after(&read);
        match (change, &read) {
            (Some(Change::Failing), Read::Failed(e)) => tracing::warn!(
                "today's rewards couldn't be read: {e:#}. Nothing is sampled until a read succeeds; retrying in {}s",
                wait.as_secs()
            ),
            (Some(Change::Recovered { failed }), _) => {
                tracing::info!("today's rewards read again after {failed} failed read(s)");
            }
            _ => {}
        }
        tokio::select! {
            () = tokio::time::sleep(wait) => {}
            () = &mut stop => break,
        }
    }
}

/// What one read of today's total gave.
#[derive(Debug)]
enum Read {
    /// The engine isn't running: nothing to read with.
    NoEngine,
    Total(Decimal),
    Failed(eyre::Report),
}

/// `day`'s total: a fresh value a page fetched while the sampler didn't feed
/// the day yet, or a fetch whose entries go into the cache for the pages.
/// A failed fetch is a failure, never the last value.
async fn read_total<E, EFut, F>(caches: &Caches, day: NaiveDate, entries: &E) -> Read
where
    E: Fn(NaiveDate) -> EFut,
    EFut: Future<Output = Option<F>>,
    F: Future<Output = eyre::Result<Entries>>,
{
    let Some(fetch) = entries(day).await else { return Read::NoEngine };
    let key = day.to_string();
    if !caches.reward_feed.feeds(&key) {
        if let Some((cached, true)) = caches.reward_markets.peek(&key) {
            caches.reward_feed.set(Some(day));
            return Read::Total(total_earned(&cached));
        }
    }
    match fetch.await {
        Ok(fetched) => {
            caches.reward_markets.put(&key, Arc::clone(&fetched));
            caches.reward_feed.set(Some(day));
            Read::Total(total_earned(&fetched))
        }
        Err(e) => Read::Failed(e),
    }
}

/// A change worth one log line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Change {
    /// The first failed read after a success (or since start).
    Failing,
    /// A read succeeded after `failed` failed ones.
    Recovered { failed: u32 },
}

/// How long to wait before the next read. A minute, as long as reads succeed
/// and after a single failure; on a 429 or a second failure in a row the wait
/// doubles, up to [`MAX_BACKOFF`], and the next success brings it back to a
/// minute.
#[derive(Debug)]
struct Backoff {
    wait: Duration,
    failed: u32,
}

impl Default for Backoff {
    fn default() -> Self {
        Backoff { wait: SAMPLE_EVERY, failed: 0 }
    }
}

impl Backoff {
    fn after(&mut self, read: &Read) -> (Duration, Option<Change>) {
        let change = match read {
            // Nothing was asked: the wait and the streak stay as they are.
            Read::NoEngine => None,
            Read::Total(_) => {
                let change = (self.failed > 0).then_some(Change::Recovered { failed: self.failed });
                *self = Backoff::default();
                change
            }
            Read::Failed(e) => {
                self.failed = self.failed.saturating_add(1);
                self.wait = if is_rate_limited(e) || self.failed > 1 {
                    self.wait.saturating_mul(2).min(MAX_BACKOFF)
                } else {
                    SAMPLE_EVERY
                };
                (self.failed == 1).then_some(Change::Failing)
            }
        };
        (self.wait, change)
    }
}

/// Polymarket answered 429 Too Many Requests.
fn is_rate_limited(e: &eyre::Report) -> bool {
    use polymarket_client_sdk_v2::error::{Error, Kind, Status, StatusCode};
    e.chain().filter_map(|cause| cause.downcast_ref::<Error>()).any(|e| {
        e.kind() == Kind::Status
            && e.downcast_ref::<Status>().is_some_and(|s| s.status_code == StatusCode::TOO_MANY_REQUESTS)
    })
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::path::Path;
    use std::sync::Mutex;

    use chrono::TimeDelta;
    use rust_decimal_macros::dec;

    use super::*;
    use crate::cache::{Capped, TtlCache};
    use crate::web::today_samples::{samples_on, DaySamples};

    fn at(rfc3339: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(rfc3339).unwrap().with_timezone(&Utc)
    }

    fn day(s: &str) -> NaiveDate {
        s.parse().unwrap()
    }

    fn temp_dir() -> PathBuf {
        std::env::temp_dir().join(format!("polyfarmer-sampler-{}", uuid::Uuid::new_v4())).join(today_samples::DIR)
    }

    fn earning(amount: Decimal) -> UserRewardsEarningResponse {
        let zero = format!("0x{}", "0".repeat(40));
        serde_json::from_value(serde_json::json!({
            "condition_id": format!("0x{}", "1".repeat(64)),
            "question": "Q", "market_slug": "m", "event_slug": "e", "image": "",
            "rewards_max_spread": "3", "rewards_min_size": "50", "market_competitiveness": "1",
            "maker_address": zero, "earning_percentage": "1.5",
            "earnings": [{ "asset_address": zero, "earnings": amount, "asset_rate": "1" }],
        }))
        .unwrap()
    }

    fn entries_of(total: Decimal) -> Entries {
        Arc::new(vec![earning(total)])
    }

    /// What a fake fetch answers.
    enum Answer {
        Total(Decimal),
        Fail(&'static str),
        /// Never answers.
        Hang,
    }

    type Fetch = std::pin::Pin<Box<dyn Future<Output = eyre::Result<Entries>> + Send>>;

    /// A fake Polymarket: answers fetches from a script (a total of 1 once it
    /// runs out) and records the day of each.
    #[derive(Clone)]
    struct Fake {
        engine: bool,
        script: Arc<Mutex<VecDeque<Answer>>>,
        calls: Arc<Mutex<Vec<NaiveDate>>>,
    }

    impl Fake {
        fn new(script: impl IntoIterator<Item = Answer>) -> Self {
            Fake { engine: true, script: Arc::new(Mutex::new(script.into_iter().collect())), calls: Arc::default() }
        }

        fn without_engine() -> Self {
            Fake { engine: false, ..Fake::new([]) }
        }

        fn calls(&self) -> Vec<NaiveDate> {
            self.calls.lock().unwrap().clone()
        }

        fn entries(&self) -> impl Fn(NaiveDate) -> std::future::Ready<Option<Fetch>> + Send + 'static {
            let fake = self.clone();
            move |day| {
                let fake = fake.clone();
                std::future::ready(fake.engine.then(move || {
                    let fetch: Fetch = Box::pin(async move {
                        fake.calls.lock().unwrap().push(day);
                        let answer = fake.script.lock().unwrap().pop_front().unwrap_or(Answer::Total(dec!(1)));
                        match answer {
                            Answer::Total(total) => Ok(entries_of(total)),
                            Answer::Fail(why) => Err(eyre::eyre!(why)),
                            Answer::Hang => std::future::pending().await,
                        }
                    });
                    fetch
                }))
            }
        }
    }

    /// A clock that starts at `start` and runs with Tokio's (paused) time.
    fn clock(start: DateTime<Utc>) -> impl Fn() -> DateTime<Utc> + Send + 'static {
        let t0 = tokio::time::Instant::now();
        move || start + TimeDelta::from_std(t0.elapsed()).unwrap()
    }

    /// A running sampler over `fake`, from `start`, with its stop switch.
    struct Running {
        task: JoinHandle<()>,
        stop: tokio::sync::oneshot::Sender<()>,
    }

    fn start(dir: &Path, caches: &Arc<Caches>, fake: &Fake, start: DateTime<Utc>) -> Running {
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let task = tokio::spawn(run(dir.to_path_buf(), Arc::clone(caches), fake.entries(), clock(start), async {
            let _ = stopped.await;
        }));
        Running { task, stop }
    }

    impl Running {
        async fn stop(self) {
            self.stop.send(()).unwrap();
            tokio::time::timeout(Duration::from_secs(1), self.task).await.unwrap().unwrap();
        }
    }

    /// Let the sampler run for `d` of (paused) time.
    async fn run_for(d: Duration) {
        tokio::time::sleep(d).await;
    }

    async fn totals(dir: &Path, d: NaiveDate) -> Vec<Decimal> {
        samples_on(dir, d).await.unwrap().samples.iter().map(|s| s.total).collect()
    }

    #[tokio::test(start_paused = true)]
    async fn without_the_engine_nothing_is_fetched_or_sampled() {
        let dir = temp_dir();
        let caches = Arc::new(Caches::default());
        let fake = Fake::without_engine();
        let sampler = start(&dir, &caches, &fake, at("2026-12-17T10:00:00Z"));
        run_for(Duration::from_secs(300)).await;
        sampler.stop().await;
        assert!(fake.calls().is_empty());
        assert_eq!(samples_on(&dir, day("2026-12-17")).await.unwrap(), DaySamples::default());
        assert!(!caches.reward_feed.feeds("2026-12-17"));
    }

    /// One sample a minute, each the day's total at that moment.
    #[tokio::test(start_paused = true)]
    async fn it_samples_today_every_minute_and_feeds_the_pages() {
        let dir = temp_dir();
        let caches = Arc::new(Caches::default());
        let fake = Fake::new([Answer::Total(dec!(0)), Answer::Total(dec!(0.5)), Answer::Total(dec!(1.25))]);
        let sampler = start(&dir, &caches, &fake, at("2026-12-17T10:00:00Z"));
        run_for(Duration::from_secs(150)).await;
        sampler.stop().await;
        let read = samples_on(&dir, day("2026-12-17")).await.unwrap();
        let times: Vec<_> = read.samples.iter().map(|s| s.at).collect();
        assert_eq!(times, [at("2026-12-17T10:00:00Z"), at("2026-12-17T10:01:00Z"), at("2026-12-17T10:02:00Z")]);
        assert_eq!(totals(&dir, day("2026-12-17")).await, [dec!(0), dec!(0.5), dec!(1.25)]);
        let cached = caches.reward_markets.peek("2026-12-17").unwrap().0;
        assert_eq!(total_earned(&cached), dec!(1.25), "the pages read the sampler's last fetch");
        assert!(!caches.reward_feed.feeds("2026-12-17"), "a stopped sampler feeds nothing");
    }

    /// A failed read records nothing: not a 0, and not the cached value of
    /// the minute before.
    #[tokio::test(start_paused = true)]
    async fn a_failed_read_records_nothing() {
        let dir = temp_dir();
        let caches = Arc::new(Caches::default());
        let fake = Fake::new([Answer::Total(dec!(1)), Answer::Fail("502 Bad Gateway"), Answer::Total(dec!(2))]);
        let sampler = start(&dir, &caches, &fake, at("2026-12-17T10:00:00Z"));
        run_for(Duration::from_secs(150)).await;
        sampler.stop().await;
        assert_eq!(fake.calls().len(), 3);
        let read = samples_on(&dir, day("2026-12-17")).await.unwrap();
        let times: Vec<_> = read.samples.iter().map(|s| (s.at, s.total)).collect();
        assert_eq!(times, [(at("2026-12-17T10:00:00Z"), dec!(1)), (at("2026-12-17T10:02:00Z"), dec!(2))]);
    }

    /// Samples after midnight UTC go to the new day, read for the new day.
    #[tokio::test(start_paused = true)]
    async fn the_day_rolls_at_midnight_utc() {
        let dir = temp_dir();
        let caches = Arc::new(Caches::default());
        let fake = Fake::new([5, 6, 0, 1].map(|n| Answer::Total(Decimal::from(n))));
        let sampler = start(&dir, &caches, &fake, at("2026-12-16T23:58:30Z"));
        run_for(Duration::from_secs(200)).await;
        sampler.stop().await;
        assert_eq!(fake.calls(), [day("2026-12-16"), day("2026-12-16"), day("2026-12-17"), day("2026-12-17")]);
        assert_eq!(totals(&dir, day("2026-12-16")).await, [dec!(5), dec!(6)]);
        assert_eq!(totals(&dir, day("2026-12-17")).await, [dec!(0), dec!(1)], "the new day starts at 0");
    }

    /// Before the sampler feeds the day, a value a page just fetched is
    /// sampled without a second fetch; from then on the sampler fetches.
    #[tokio::test(start_paused = true)]
    async fn a_fresh_value_a_page_fetched_is_shared() {
        let dir = temp_dir();
        let caches = Arc::new(Caches::default());
        caches.reward_markets.put("2026-12-17", entries_of(dec!(3)));
        let fake = Fake::new([Answer::Total(dec!(4))]);
        let sampler = start(&dir, &caches, &fake, at("2026-12-17T10:00:00Z"));
        run_for(Duration::from_secs(1)).await;
        assert!(fake.calls().is_empty(), "no second fetch");
        assert!(caches.reward_feed.feeds("2026-12-17"));
        run_for(Duration::from_secs(60)).await;
        sampler.stop().await;
        assert_eq!(fake.calls().len(), 1, "feeding the day, it fetches every minute");
        assert_eq!(totals(&dir, day("2026-12-17")).await, [dec!(3), dec!(4)]);
    }

    /// Stop ends the task at once, even with a read on its way, and leaves
    /// the pages fetching for themselves.
    #[tokio::test(start_paused = true)]
    async fn stop_ends_the_task_even_mid_read() {
        let dir = temp_dir();
        let caches = Arc::new(Caches::default());
        let fake = Fake::new([Answer::Total(dec!(1)), Answer::Hang]);
        let sampler = start(&dir, &caches, &fake, at("2026-12-17T10:00:00Z"));
        run_for(Duration::from_secs(61)).await;
        assert_eq!(fake.calls().len(), 2, "the second read hangs");
        assert!(caches.reward_feed.feeds("2026-12-17"));
        sampler.stop().await;
        assert!(!caches.reward_feed.feeds("2026-12-17"));
    }

    /// Old day files go at startup.
    #[tokio::test(start_paused = true)]
    async fn old_days_are_pruned_at_start() {
        let dir = temp_dir();
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("2026-11-01.jsonl"), b"").unwrap();
        let caches = Arc::new(Caches::default());
        let sampler = start(&dir, &caches, &Fake::without_engine(), at("2026-12-17T10:00:00Z"));
        run_for(Duration::from_secs(1)).await;
        sampler.stop().await;
        assert!(!dir.join("2026-11-01.jsonl").exists());
    }

    fn failed(why: &str) -> Read {
        Read::Failed(eyre::eyre!("{why}"))
    }

    fn rate_limited() -> Read {
        use polymarket_client_sdk_v2::error::{Error, StatusCode};
        let e = Error::status(
            StatusCode::TOO_MANY_REQUESTS,
            reqwest::Method::GET,
            "/rewards/user/markets".into(),
            "slow down",
        );
        Read::Failed(eyre::Report::from(e))
    }

    #[test]
    fn only_a_429_counts_as_rate_limited() {
        use polymarket_client_sdk_v2::error::{Error, StatusCode};
        assert!(matches!(rate_limited(), Read::Failed(e) if is_rate_limited(&e)));
        let e = Error::status(StatusCode::BAD_GATEWAY, reqwest::Method::GET, "/rewards/user/markets".into(), "down");
        assert!(!is_rate_limited(&eyre::Report::from(e)));
        assert!(!is_rate_limited(&eyre::eyre!("reading rewards timed out after 10s")));
        let wrapped = eyre::Report::from(Error::status(
            StatusCode::TOO_MANY_REQUESTS,
            reqwest::Method::GET,
            "/x".into(),
            "slow down",
        ))
        .wrap_err("reading rewards");
        assert!(is_rate_limited(&wrapped), "found under a context");
    }

    /// A single failure keeps the minute; a second in a row or a 429 doubles
    /// the wait up to 15 minutes; a success brings back the minute. One
    /// change is reported when failing starts and one when it ends.
    #[test]
    fn the_wait_doubles_while_reads_fail_and_resets_on_success() {
        let m = |n: u64| Duration::from_secs(60 * n);
        let mut b = Backoff::default();
        let steps = [
            (Read::Total(dec!(1)), m(1), None),
            (failed("timed out"), m(1), Some(Change::Failing)),
            (failed("timed out"), m(2), None),
            (failed("timed out"), m(4), None),
            (failed("timed out"), m(8), None),
            (failed("timed out"), m(15), None),
            (failed("timed out"), m(15), None),
            (Read::NoEngine, m(15), None),
            (Read::Total(dec!(2)), m(1), Some(Change::Recovered { failed: 6 })),
            (rate_limited(), m(2), Some(Change::Failing)),
            (rate_limited(), m(4), None),
            (Read::Total(dec!(3)), m(1), Some(Change::Recovered { failed: 2 })),
            (Read::NoEngine, m(1), None),
        ];
        for (i, (read, wait, change)) in steps.into_iter().enumerate() {
            assert_eq!(b.after(&read), (wait, change), "step {i}: {read:?}");
        }
    }

    /// While the sampler feeds today, any number of page reads fetch nothing,
    /// even of a value past its freshness; without it, a stale value is
    /// refreshed by the page as before.
    #[tokio::test]
    async fn pages_never_fetch_while_the_sampler_feeds_today() {
        use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
        let e = crate::engine::test_support::env(Vec::new());
        let store = crate::creds::CredentialStore::open(e.dir.join("data")).unwrap();
        let mut state = WebState::new(Arc::new(store), Arc::clone(&e.state));
        let ttl = Duration::from_secs(10);
        state.caches = Arc::new(Caches { reward_markets: Arc::new(TtlCache::new(ttl)), ..Default::default() });
        let today = Utc::now().date_naive();
        let key = today.to_string();
        let stale_at = std::time::Instant::now().checked_sub(ttl * 2).unwrap();
        state.caches.reward_markets.put_at(&key, entries_of(dec!(7)), stale_at);
        let fetches = Arc::new(AtomicUsize::new(0));
        let read = |state: &WebState| {
            let n = Arc::clone(&fetches);
            super::super::dashboard::rewards_read_on(
                state,
                &key,
                Some(move || async move {
                    n.fetch_add(1, SeqCst);
                    Ok(entries_of(dec!(8)))
                }),
            )
        };

        state.caches.reward_feed.set(Some(today));
        for _ in 0..20 {
            assert_eq!(read(&state), Capped::Value(dec!(7)));
        }
        tokio::task::yield_now().await;
        assert_eq!(fetches.load(SeqCst), 0, "the sampler is the only fetcher");
        // Too old to show: nothing, and still no fetch of the page's own.
        state.caches.reward_markets.put_at(
            &key,
            entries_of(dec!(7)),
            std::time::Instant::now().checked_sub(ttl * 5).unwrap(),
        );
        assert_eq!(read(&state), Capped::Unavailable);
        tokio::task::yield_now().await;
        assert_eq!(fetches.load(SeqCst), 0);

        state.caches.reward_markets.put_at(&key, entries_of(dec!(7)), stale_at);
        state.caches.reward_feed.set(None);
        assert_eq!(read(&state), Capped::Value(dec!(7)));
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
        assert_eq!(fetches.load(SeqCst), 1, "without the sampler the page refreshes as before");
        assert_eq!(read(&state), Capped::Value(dec!(8)));
    }
}

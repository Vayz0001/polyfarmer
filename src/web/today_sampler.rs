//! Samples "Today so far" once a minute while the engine runs, into
//! `today_samples`, for the rewards chart's Today range.
//!
//! The sampler is the one fetcher of today's reward entries: from its start
//! (`FeedState::Running`) pages only read today's key of
//! `Caches::reward_markets`, and it fills that key once a minute, at once
//! when the engine starts and at each UTC midnight.
//!
//! A market that paid today but drops out of Polymarket's list during the
//! day keeps counting: the sampler adds its last seen row back to every list
//! it caches (`today_rows`), and tells the pages which markets those are
//! (`Caches::reward_unlisted`). Only the sampler does: pages that fetch for
//! themselves (no sampler) show the list as Polymarket gives it.

use std::future::Future;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use alloy::primitives::Address;
use chrono::{DateTime, NaiveDate, Utc};
use polymarket_client_sdk_v2::clob::types::response::UserRewardsEarningResponse;
use rust_decimal::Decimal;
use tokio::task::JoinHandle;

use super::rewards::{fetch_entries_on, total_earned};
use super::state::{Caches, FeedState, WebState};
use super::today_rows::{self, LoadError, SeenRows};
use super::today_samples::{self, Sample};

/// How often today's total is sampled.
pub const SAMPLE_EVERY: Duration = Duration::from_secs(60);

/// How often to look for the engine until it runs: its first sample follows
/// its start within this (a local lock read, no network).
const ENGINE_POLL: Duration = Duration::from_secs(1);

/// The longest wait between reads while they fail.
const MAX_BACKOFF: Duration = Duration::from_secs(15 * 60);

/// Today's reward entries as Polymarket gives them.
type Entries = Arc<Vec<UserRewardsEarningResponse>>;

/// Start sampling: as soon as the engine runs, then every [`SAMPLE_EVERY`]
/// (longer while reads fail). Ends when `stop` resolves; the caller awaits
/// the handle so no write is cut short.
pub fn spawn<S>(state: &WebState, stop: S) -> JoinHandle<()>
where
    S: Future<Output = ()> + Send + 'static,
{
    let dir = today_samples::dir_in(state.store.dir());
    let engine = state.engine_handle.clone();
    let entries = move |day: NaiveDate| {
        let engine = engine.clone();
        async move {
            engine.get().await.map(|(executor, _)| {
                let wallet = executor.wallet();
                (wallet, fetch_entries_on(executor, day))
            })
        }
    };
    tokio::spawn(run(dir, Arc::clone(&state.caches), entries, Utc::now, stop))
}

/// Turns the feed off when the sampler ends, however it ends (stopped,
/// aborted or panicked), so pages go back to fetching for themselves.
struct FeedRelease(Arc<Caches>);

impl Drop for FeedRelease {
    fn drop(&mut self) {
        self.0.reward_feed.set(FeedState::Off);
        self.0.reward_unlisted.set(Arc::default());
    }
}

/// The sampler: `entries(day)` gives the wallet and the fetch of its entries
/// on `day`, `None` while the engine isn't running; `now` is the clock.
async fn run<E, EFut, F, C, S>(dir: PathBuf, caches: Arc<Caches>, entries: E, now: C, stop: S)
where
    E: Fn(NaiveDate) -> EFut,
    EFut: Future<Output = Option<(Address, F)>>,
    F: Future<Output = eyre::Result<Entries>>,
    C: Fn() -> DateTime<Utc>,
    S: Future<Output = ()>,
{
    let mut failing = false;
    let _release = FeedRelease(Arc::clone(&caches));
    tokio::pin!(stop);
    let mut backoff = Backoff::default();
    let mut pruned_on: Option<NaiveDate> = None;
    let mut prunes_failing = false;
    let mut writes_failing = false;
    let mut rows = Rows::default();
    loop {
        let at = now();
        let day = at.date_naive();
        caches.reward_feed.set(FeedState::Running { day, failing });
        if pruned_on != Some(day) {
            pruned_on = Some(day);
            prunes_failing = prune(&dir, day, prunes_failing).await;
        }
        let read = tokio::select! {
            read = read_total(&caches, &dir, day, &entries, &mut rows) => read,
            () = &mut stop => break,
        };
        match &read {
            Read::NoEngine => {}
            Read::Total { wallet, total } => {
                failing = false;
                caches.reward_feed.set(FeedState::Running { day, failing });
                // Not raced with `stop`: a write once begun is finished.
                let written = today_samples::append(&dir, *wallet, &Sample { at, total: *total }).await;
                writes_failing = log_write(written, writes_failing);
                rows.save(&dir).await;
            }
            Read::Failed(_) => {
                failing = true;
                caches.reward_feed.set(FeedState::Running { day, failing });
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
            () = tokio::time::sleep(next_wait(day, now(), wait, backoff.failing())) => {}
            () = &mut stop => break,
        }
    }
}

/// Delete old day files, logging the first failure of a streak and its end.
/// Whether it failed.
async fn prune(dir: &std::path::Path, today: NaiveDate, was_failing: bool) -> bool {
    let (deleted, failed) = match today_samples::prune(dir, today).await {
        Ok(pruned) => {
            (pruned.deleted, pruned.failed.into_iter().map(|(path, e)| format!("{}: {e}", path.display())).collect())
        }
        Err(e) => (0, vec![format!("{}: {e}", dir.display())]),
    };
    if deleted > 0 {
        tracing::info!("today's rewards samples: {deleted} day file(s) past {} days deleted", today_samples::KEEP_DAYS);
    }
    match failed.first() {
        Some(first) if !was_failing => tracing::warn!(
            "today's rewards samples: {} old file(s) not deleted, the rest were (first: {first}); retried daily, no \
             more warnings until it succeeds",
            failed.len()
        ),
        None if was_failing => tracing::info!("today's rewards samples: old files deleted again"),
        _ => {}
    }
    !failed.is_empty()
}

/// Log a sample write's outcome: the first failure of a streak and its end.
/// Whether it failed.
fn log_write(written: std::io::Result<()>, was_failing: bool) -> bool {
    match written {
        Ok(()) => {
            if was_failing {
                tracing::info!("today's rewards samples are saved again");
            }
            false
        }
        Err(e) => {
            if !was_failing {
                tracing::warn!("today's rewards sample not saved: {e} (no more warnings until one is saved)");
            }
            true
        }
    }
}

/// Log a rows save's outcome: the first failure of a streak and its end.
/// Whether it failed. An unsaved change is saved again after the next read.
fn log_rows_saved(saved: std::io::Result<()>, was_failing: bool) -> bool {
    match saved {
        Ok(()) => {
            if was_failing {
                tracing::info!("today's reward rows are saved again");
            }
            false
        }
        Err(e) => {
            if !was_failing {
                tracing::warn!(
                    "today's reward rows not saved: {e}. A restart today would forget markets Polymarket no longer \
                     lists (no more warnings until they are saved)"
                );
            }
            true
        }
    }
}

/// The wait before the next read: `wait`, but a read that would fall after
/// the next UTC midnight is made at midnight, so the new day is sampled from
/// its start; at once if the day rolled during this read. While reads fail
/// the backoff holds.
fn next_wait(day: NaiveDate, now: DateTime<Utc>, wait: Duration, failing: bool) -> Duration {
    if failing {
        return wait;
    }
    if now.date_naive() != day {
        return Duration::ZERO;
    }
    let Some(midnight) = day.succ_opt().and_then(|next| next.and_hms_opt(0, 0, 0)) else { return wait };
    (midnight.and_utc() - now).to_std().map_or(wait, |until| wait.min(until))
}

/// What one read of today's total gave.
#[derive(Debug)]
enum Read {
    /// The engine isn't running: nothing to read with.
    NoEngine,
    /// `wallet`'s total.
    Total {
        wallet: Address,
        total: Decimal,
    },
    Failed(eyre::Report),
}

/// `day`'s total, fetched, its entries cached for the pages with the markets
/// Polymarket no longer lists added back from `rows` (read from the samples
/// folder `dir` for a new wallet or day). A failed fetch is a failure, never
/// the last value.
async fn read_total<E, EFut, F>(
    caches: &Caches,
    dir: &std::path::Path,
    day: NaiveDate,
    entries: &E,
    rows: &mut Rows,
) -> Read
where
    E: Fn(NaiveDate) -> EFut,
    EFut: Future<Output = Option<(Address, F)>>,
    F: Future<Output = eyre::Result<Entries>>,
{
    let Some((wallet, fetch)) = entries(day).await else { return Read::NoEngine };
    let asked = std::time::Instant::now();
    match fetch.await {
        Ok(fetched) => {
            let merged = rows.of(dir, wallet, day).await.merge(&fetched);
            caches.reward_unlisted.set(merged.unlisted);
            caches.reward_markets.put_answer(&day.to_string(), Arc::clone(&merged.entries), asked);
            Read::Total { wallet, total: total_earned(&merged.entries) }
        }
        Err(e) => Read::Failed(e),
    }
}

/// The day's reward rows as last seen (`today_rows`), and whether their
/// file's reads and saves are failing, so each streak is logged once.
#[derive(Debug, Default)]
struct Rows {
    /// The rows of the wallet and day sampled, their file read (or found
    /// missing, or set aside); `None` until then. Only these are saved.
    seen: Option<SeenRows>,
    /// The rows seen while their file can't be read: never saved, and taken
    /// over the file's rows once it reads again (they are newer).
    pending: Option<SeenRows>,
    load_failing: bool,
    save_failing: bool,
}

impl Rows {
    /// `wallet`'s rows of `day`, from their file in the samples folder `dir`
    /// for a new wallet or day. A file that is no rows is set aside (logged)
    /// and replaced at the next save. While it can't be read for now, the
    /// rows seen meanwhile are kept apart, it is read again at the next
    /// read, and nothing is saved over it.
    async fn of(&mut self, dir: &std::path::Path, wallet: Address, day: NaiveDate) -> &mut SeenRows {
        if self.seen.as_ref().is_some_and(|seen| seen.is_for(wallet, day)) {
            // Inserts nothing: they are there. (Returning `as_mut()` from an
            // `if let` here would hold the borrow past it.)
            return self.seen.get_or_insert_with(|| SeenRows::new(wallet, day));
        }
        self.seen = None;
        if !self.pending.as_ref().is_some_and(|pending| pending.is_for(wallet, day)) {
            self.pending = None;
        }
        let mut loaded = match today_rows::load(dir, wallet, day).await {
            Ok(seen) => {
                if self.load_failing {
                    tracing::info!("today's reward rows are read again");
                }
                seen
            }
            Err(LoadError::Invalid(e)) => {
                tracing::warn!(
                    "today's reward rows set aside: {e:#}. Markets Polymarket stopped listing earlier today may be \
                     missing from today's total"
                );
                SeenRows::new(wallet, day)
            }
            Err(LoadError::Unreadable(e)) => {
                if !self.load_failing {
                    tracing::warn!(
                        "today's reward rows couldn't be read: {e:#}. Only markets seen since count if Polymarket \
                         no longer lists them; retried at each read (no more warnings until then)"
                    );
                }
                self.load_failing = true;
                return self.pending.get_or_insert_with(|| SeenRows::new(wallet, day));
            }
        };
        self.load_failing = false;
        if let Some(pending) = self.pending.take() {
            loaded.absorb(pending);
        }
        self.seen.insert(loaded)
    }

    /// Save the rows if they changed since last saved.
    async fn save(&mut self, dir: &std::path::Path) {
        if let Some(seen) = self.seen.as_mut().filter(|seen| seen.unsaved()) {
            self.save_failing = log_rows_saved(today_rows::save(dir, seen).await, self.save_failing);
        }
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
/// minute. Without the engine, [`ENGINE_POLL`].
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
        match read {
            // Nothing was asked: the backoff stays as it is.
            Read::NoEngine => (ENGINE_POLL, None),
            Read::Total { .. } => {
                let change = (self.failed > 0).then_some(Change::Recovered { failed: self.failed });
                *self = Backoff::default();
                (self.wait, change)
            }
            Read::Failed(e) => {
                self.failed = self.failed.saturating_add(1);
                self.wait = if is_rate_limited(e) || self.failed > 1 {
                    self.wait.saturating_mul(2).min(MAX_BACKOFF)
                } else {
                    SAMPLE_EVERY
                };
                (self.wait, (self.failed == 1).then_some(Change::Failing))
            }
        }
    }

    /// The last read failed.
    fn failing(&self) -> bool {
        self.failed > 0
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
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
    use std::sync::Mutex;

    use chrono::TimeDelta;
    use rust_decimal_macros::dec;

    use super::*;
    use crate::cache::{Capped, TtlCache};
    use crate::web::rewards::TodayRead;
    use crate::web::today_samples::{samples_on, DaySamples};

    /// The wallet the fake engine trades from.
    const WALLET: Address = Address::repeat_byte(0x5A);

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
        /// A total, after a while.
        Slow(Duration, Decimal),
        Fail(&'static str),
        /// Never answers.
        Hang,
    }

    type Fetch = std::pin::Pin<Box<dyn Future<Output = eyre::Result<Entries>> + Send>>;

    /// A fake engine: answers fetches from a script (a total of 1 once it
    /// runs out) and records the day and the moment of each.
    #[derive(Clone)]
    struct Fake {
        engine: Arc<AtomicBool>,
        script: Arc<Mutex<VecDeque<Answer>>>,
        calls: Arc<Mutex<Vec<NaiveDate>>>,
        times: Arc<Mutex<Vec<tokio::time::Instant>>>,
    }

    impl Fake {
        fn new(script: impl IntoIterator<Item = Answer>) -> Self {
            Fake {
                engine: Arc::new(AtomicBool::new(true)),
                script: Arc::new(Mutex::new(script.into_iter().collect())),
                calls: Arc::default(),
                times: Arc::default(),
            }
        }

        fn without_engine() -> Self {
            let fake = Fake::new([]);
            fake.engine.store(false, SeqCst);
            fake
        }

        fn calls(&self) -> Vec<NaiveDate> {
            self.calls.lock().unwrap().clone()
        }

        /// When each fetch was made, in whole seconds from `t0`.
        fn seconds_since(&self, t0: tokio::time::Instant) -> Vec<u64> {
            self.times.lock().unwrap().iter().map(|t| (*t - t0).as_secs()).collect()
        }

        fn entries(&self) -> impl Fn(NaiveDate) -> std::future::Ready<Option<(Address, Fetch)>> + Send + 'static {
            let fake = self.clone();
            move |day| {
                let fake = fake.clone();
                std::future::ready(fake.engine.load(SeqCst).then(move || {
                    let fetch: Fetch = Box::pin(async move {
                        fake.calls.lock().unwrap().push(day);
                        fake.times.lock().unwrap().push(tokio::time::Instant::now());
                        let answer = fake.script.lock().unwrap().pop_front().unwrap_or(Answer::Total(dec!(1)));
                        match answer {
                            Answer::Total(total) => Ok(entries_of(total)),
                            Answer::Slow(after, total) => {
                                tokio::time::sleep(after).await;
                                Ok(entries_of(total))
                            }
                            Answer::Fail(why) => Err(eyre::eyre!(why)),
                            Answer::Hang => std::future::pending().await,
                        }
                    });
                    (WALLET, fetch)
                }))
            }
        }
    }

    /// A clock that starts at `start` and runs with Tokio's (paused) time.
    fn clock(start: DateTime<Utc>) -> impl Fn() -> DateTime<Utc> + Send + 'static {
        let t0 = tokio::time::Instant::now();
        move || start + TimeDelta::from_std(t0.elapsed()).unwrap()
    }

    /// A running sampler, with its stop switch.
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
        samples_on(dir, WALLET, d).await.unwrap().samples.iter().map(|s| s.total).collect()
    }

    /// The day the page tests read, whatever the machine's date.
    fn pinned() -> NaiveDate {
        day("2026-12-17")
    }

    /// The sampler running for `day`, its reads not failing.
    fn running(day: NaiveDate) -> FeedState {
        FeedState::Running { day, failing: false }
    }

    #[tokio::test(start_paused = true)]
    async fn without_the_engine_nothing_is_fetched_or_sampled() {
        let dir = temp_dir();
        let caches = Arc::new(Caches::default());
        let fake = Fake::without_engine();
        let sampler = start(&dir, &caches, &fake, at("2026-12-17T10:00:00Z"));
        run_for(Duration::from_secs(300)).await;
        assert_eq!(caches.reward_feed.state(), running(day("2026-12-17")));
        sampler.stop().await;
        assert!(fake.calls().is_empty());
        assert_eq!(samples_on(&dir, WALLET, day("2026-12-17")).await.unwrap(), DaySamples::default());
        assert_eq!(caches.reward_feed.state(), FeedState::Off);
    }

    /// One sample a minute, each the day's total at that moment, in the
    /// engine wallet's series.
    #[tokio::test(start_paused = true)]
    async fn it_samples_today_every_minute_and_feeds_the_pages() {
        let dir = temp_dir();
        let caches = Arc::new(Caches::default());
        let fake = Fake::new([Answer::Total(dec!(0)), Answer::Total(dec!(0.5)), Answer::Total(dec!(1.25))]);
        let sampler = start(&dir, &caches, &fake, at("2026-12-17T10:00:00Z"));
        run_for(Duration::from_secs(150)).await;
        sampler.stop().await;
        let read = samples_on(&dir, WALLET, day("2026-12-17")).await.unwrap();
        let times: Vec<_> = read.samples.iter().map(|s| s.at).collect();
        assert_eq!(times, [at("2026-12-17T10:00:00Z"), at("2026-12-17T10:01:00Z"), at("2026-12-17T10:02:00Z")]);
        assert_eq!(totals(&dir, day("2026-12-17")).await, [dec!(0), dec!(0.5), dec!(1.25)]);
        let cached = caches.reward_markets.peek("2026-12-17").unwrap().0;
        assert_eq!(total_earned(&cached), dec!(1.25), "the pages read the sampler's last fetch");
        assert_eq!(caches.reward_feed.state(), FeedState::Off, "a stopped sampler feeds nothing");
    }

    /// A failed read records nothing: not a 0, and not the cached value of
    /// the minute before. The pages are told it is failing until a read works.
    #[tokio::test(start_paused = true)]
    async fn a_failed_read_records_nothing() {
        let dir = temp_dir();
        let caches = Arc::new(Caches::default());
        let fake = Fake::new([Answer::Total(dec!(1)), Answer::Fail("502 Bad Gateway"), Answer::Total(dec!(2))]);
        let sampler = start(&dir, &caches, &fake, at("2026-12-17T10:00:00Z"));
        run_for(Duration::from_secs(90)).await;
        assert_eq!(caches.reward_feed.state(), FeedState::Running { day: day("2026-12-17"), failing: true });
        run_for(Duration::from_secs(60)).await;
        assert_eq!(caches.reward_feed.state(), running(day("2026-12-17")));
        sampler.stop().await;
        assert_eq!(fake.calls().len(), 3);
        let read = samples_on(&dir, WALLET, day("2026-12-17")).await.unwrap();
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
        run_for(Duration::from_secs(155)).await;
        sampler.stop().await;
        assert_eq!(fake.calls(), [day("2026-12-16"), day("2026-12-16"), day("2026-12-17"), day("2026-12-17")]);
        assert_eq!(totals(&dir, day("2026-12-16")).await, [dec!(5), dec!(6)]);
        assert_eq!(totals(&dir, day("2026-12-17")).await, [dec!(0), dec!(1)], "the new day starts at 0");
    }

    /// The sampler reads the new day at midnight, not up to a minute later;
    /// one read a minute from there.
    #[tokio::test(start_paused = true)]
    async fn at_midnight_the_new_day_is_read_at_once() {
        let dir = temp_dir();
        let caches = Arc::new(Caches::default());
        let fake = Fake::new([]);
        let t0 = tokio::time::Instant::now();
        let sampler = start(&dir, &caches, &fake, at("2026-12-16T23:59:30Z"));
        run_for(Duration::from_secs(100)).await;
        sampler.stop().await;
        assert_eq!(fake.seconds_since(t0), [0, 30, 90]);
        assert_eq!(fake.calls(), [day("2026-12-16"), day("2026-12-17"), day("2026-12-17")]);
    }

    /// A read that ends after midnight is followed at once by the new day's.
    #[test]
    fn a_read_that_crosses_midnight_is_followed_at_once() {
        let minute = SAMPLE_EVERY;
        assert_eq!(next_wait(day("2026-12-16"), at("2026-12-17T00:00:02Z"), minute, false), Duration::ZERO);
        assert_eq!(next_wait(day("2026-12-16"), at("2026-12-16T23:59:45Z"), minute, false), Duration::from_secs(15));
        assert_eq!(next_wait(day("2026-12-16"), at("2026-12-16T12:00:00Z"), minute, false), minute);
        let backoff = Duration::from_secs(240);
        assert_eq!(
            next_wait(day("2026-12-16"), at("2026-12-16T23:59:45Z"), backoff, true),
            backoff,
            "the backoff holds"
        );
    }

    /// The engine starting is noticed within a second, and read at once.
    #[tokio::test(start_paused = true)]
    async fn the_first_sample_follows_the_engine_start() {
        let dir = temp_dir();
        let caches = Arc::new(Caches::default());
        let fake = Fake::without_engine();
        let t0 = tokio::time::Instant::now();
        let sampler = start(&dir, &caches, &fake, at("2026-12-17T10:00:00Z"));
        run_for(Duration::from_millis(10_500)).await;
        fake.engine.store(true, SeqCst);
        run_for(Duration::from_secs(70)).await;
        sampler.stop().await;
        assert_eq!(fake.seconds_since(t0), [11, 71]);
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
        sampler.stop().await;
        assert_eq!(caches.reward_feed.state(), FeedState::Off);
    }

    /// Old day files go at startup.
    #[tokio::test(start_paused = true)]
    async fn old_days_are_pruned_at_start() {
        let dir = temp_dir();
        let old = dir.join(format!("{WALLET:#x}")).join("2026-11-01.jsonl");
        std::fs::create_dir_all(old.parent().unwrap()).unwrap();
        std::fs::write(&old, b"").unwrap();
        let caches = Arc::new(Caches::default());
        let sampler = start(&dir, &caches, &Fake::without_engine(), at("2026-12-17T10:00:00Z"));
        run_for(Duration::from_secs(1)).await;
        sampler.stop().await;
        assert!(!old.exists());
    }

    /// A web state over caches with `ttl`, and today's date in it.
    fn web_state(ttl: Duration) -> (crate::engine::test_support::Env, WebState, NaiveDate) {
        let e = crate::engine::test_support::env(Vec::new());
        let store = crate::creds::CredentialStore::open(e.dir.join("data")).unwrap();
        let mut state = WebState::new(Arc::new(store), Arc::clone(&e.state));
        state.caches = Arc::new(Caches { reward_markets: Arc::new(TtlCache::new(ttl)), ..Default::default() });
        (e, state, pinned())
    }

    /// A page fetch that counts its calls.
    fn counting(
        n: &Arc<AtomicUsize>,
        total: Decimal,
    ) -> impl FnOnce() -> std::future::Ready<eyre::Result<Entries>> + Send + 'static {
        let n = Arc::clone(n);
        move || {
            n.fetch_add(1, SeqCst);
            std::future::ready(Ok(entries_of(total)))
        }
    }

    /// While the sampler runs, every page reads today's total from the cache,
    /// waiting for its first value, then the latest within 4 TTLs, and
    /// fetches nothing of its own.
    #[tokio::test(start_paused = true)]
    async fn pages_fetch_nothing_while_the_sampler_runs() {
        let (_e, state, today) = web_state(SAMPLE_EVERY);
        let key = today.to_string();
        let fake = Fake::new([Answer::Slow(Duration::from_secs(5), dec!(2))]);
        let t0 = tokio::time::Instant::now();
        let sampler = start(&temp_dir(), &state.caches, &fake, today.and_hms_opt(12, 0, 0).unwrap().and_utc());
        let fetches = Arc::new(AtomicUsize::new(0));
        let read =
            |state: &WebState| super::super::dashboard::rewards_read_on(state, &key, Some(counting(&fetches, dec!(9))));
        run_for(Duration::from_secs(1)).await;
        assert_eq!(read(&state), Capped::Pending, "the first read is on its way");
        assert!(super::super::rewards::entries_cached_with(&state, &key, Some(counting(&fetches, dec!(9)))).is_none());
        let rewards_page = super::super::rewards::entries_with(&state, &key, Some(counting(&fetches, dec!(9)))).await;
        assert!(matches!(rewards_page, TodayRead::Pending), "the Rewards page waits too");
        for _ in 0..180 {
            run_for(Duration::from_secs(1)).await;
            if tokio::time::Instant::now() - t0 > Duration::from_secs(6) {
                assert_eq!(read(&state).value().map(|t| t >= dec!(1)), Some(true));
            }
        }
        sampler.stop().await;
        assert_eq!(fetches.load(SeqCst), 0, "no page fetched");
        assert_eq!(fake.seconds_since(t0), [0, 65, 125], "one fetch a minute, all the sampler's");
    }

    /// While the sampler runs, a value too old to show, or none while its
    /// reads fail, is unavailable on every page (and kept apart from "engine
    /// not running"), and still nothing is fetched. Another day's key, or no
    /// sampler, is fetched by the page as before.
    #[tokio::test]
    async fn the_fed_reads_on_every_page() {
        let ttl = Duration::from_secs(10);
        let (_e, state, today) = web_state(ttl);
        let key = today.to_string();
        let caches = &state.caches;
        let fetches = Arc::new(AtomicUsize::new(0));
        let overview =
            |state: &WebState| super::super::dashboard::rewards_read_on(state, &key, Some(counting(&fetches, dec!(9))));
        let market = |state: &WebState| {
            super::super::rewards::entries_cached_with(state, &key, Some(counting(&fetches, dec!(9))))
        };
        let ago = |age: Duration| std::time::Instant::now().checked_sub(age).unwrap();

        caches.reward_feed.set(running(today));
        caches.reward_markets.put_at(&key, entries_of(dec!(7)), ago(ttl * 2));
        for _ in 0..20 {
            assert_eq!(overview(&state), Capped::Value(dec!(7)), "stale, but young enough to show");
            assert!(market(&state).is_some());
        }
        let rewards = super::super::rewards::entries_with(&state, &key, Some(counting(&fetches, dec!(9)))).await;
        assert!(matches!(rewards, TodayRead::Ready(_)));

        caches.reward_markets.put_at(&key, entries_of(dec!(7)), ago(ttl * 5));
        assert_eq!(overview(&state), Capped::Unavailable);
        assert!(market(&state).is_none(), "market view");
        let rewards = super::super::rewards::entries_with(&state, &key, Some(counting(&fetches, dec!(9)))).await;
        assert!(matches!(rewards, TodayRead::Failed(_)), "Rewards KPIs, table and Now: unavailable");
        let no_engine = super::super::rewards::entries_with(
            &state,
            &key,
            None::<fn() -> std::future::Ready<eyre::Result<Entries>>>,
        )
        .await;
        assert!(matches!(no_engine, TodayRead::Ready(_)), "without the engine nothing is fed: as before");

        let empty = web_state(ttl);
        empty.1.caches.reward_feed.set(FeedState::Running { day: today, failing: true });
        assert_eq!(
            super::super::dashboard::rewards_read_on(&empty.1, &key, Some(counting(&fetches, dec!(9)))),
            Capped::Unavailable
        );
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
        assert_eq!(fetches.load(SeqCst), 0, "the sampler is the only fetcher");

        let yesterday = (today - chrono::Days::new(1)).to_string();
        assert_eq!(
            super::super::dashboard::rewards_read_on(&state, &yesterday, Some(counting(&fetches, dec!(3)))),
            Capped::Pending
        );
        caches.reward_feed.set(FeedState::Off);
        assert_eq!(overview(&state), Capped::Pending, "too old to show: the page refreshes it");
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
        assert_eq!(fetches.load(SeqCst), 2, "another day's key and no sampler: the page fetches as before");
        assert_eq!(overview(&state), Capped::Value(dec!(9)));
    }

    /// Before the sampler's first value, the Rewards page shows today as on
    /// its way, not as a failure, and logs nothing; only a real failure
    /// (reads failing, or a value too old to show) is one.
    #[tokio::test]
    async fn the_rewards_page_shows_the_first_read_as_loading_not_failed() {
        let (e, state, today) = web_state(SAMPLE_EVERY);
        let key = today.to_string();
        e.state.write().await.configs = vec![crate::engine::test_support::leg("a", dec!(0.01))];
        let logs = crate::engine::test_support::Captured::default();
        let _logger = logs.install();
        let fetches = Arc::new(AtomicUsize::new(0));
        let read = || super::super::rewards::entries_with(&state, &key, Some(counting(&fetches, dec!(9))));

        state.caches.reward_feed.set(running(today));
        let table = super::super::rewards::table_from(&state, read().await).await.0;
        let kpis = super::super::rewards::kpis_from(&state, today, read().await, Ok(Vec::new()));
        assert!(!table.contains("Could not load") && !table.contains("alert err"), "{table}");
        assert!(table.contains("rewards are on their way") && table.contains("<b>—</b>"), "the row waits: {table}");
        assert!(!kpis.contains("answer, retrying"), "{kpis}");
        assert!(kpis.contains("on its way"), "{kpis}");
        assert!(!logs.text().contains("WARN"), "{}", logs.text());

        state.caches.reward_feed.set(FeedState::Running { day: today, failing: true });
        let table = super::super::rewards::table_from(&state, read().await).await.0;
        let kpis = super::super::rewards::kpis_from(&state, today, read().await, Ok(Vec::new()));
        assert!(table.contains("Could not load"), "{table}");
        assert!(kpis.contains("answer, retrying"), "{kpis}");
        assert!(logs.text().contains("WARN"), "a real failure is logged");
        assert_eq!(fetches.load(SeqCst), 0);
    }

    /// The Rewards table looks again 2 s after a Pending read, as the
    /// Overview tile does, and only then: a ready, failed or engine-off table
    /// waits for its 30 s poll, so the look-again can't loop.
    #[tokio::test]
    async fn the_rewards_table_looks_again_soon_only_while_pending() {
        use super::super::rewards::table_from;
        const REPOLL: &str = r##"<div hidden data-pf-repoll hx-get="/rewards/table" hx-trigger="load delay:2s" hx-target="#rewards-today" hx-swap="innerHTML"></div>"##;
        let (e, state, _) = web_state(SAMPLE_EVERY);
        e.state.write().await.configs = vec![crate::engine::test_support::leg("a", dec!(0.01))];
        let html = |today| async { table_from(&state, today).await.0 };

        let pending = html(TodayRead::Pending).await;
        assert_eq!(pending.matches(REPOLL).count(), 1, "{pending}");
        let empty = web_state(SAMPLE_EVERY);
        let pending_no_rows = table_from(&empty.1, TodayRead::Pending).await.0;
        assert_eq!(pending_no_rows.matches(REPOLL).count(), 1, "no farmed market yet: {pending_no_rows}");
        for (read, what) in [
            (TodayRead::Ready(entries_of(dec!(1))), "ready"),
            (TodayRead::Ready(Arc::new(Vec::new())), "ready, nothing earned"),
            (TodayRead::Failed(eyre::eyre!("down")), "failed"),
            (TodayRead::NoEngine, "engine not running"),
        ] {
            let other = html(read).await;
            assert!(!other.contains("data-pf-repoll"), "{what}: {other}");
        }
    }

    /// A page racing the sampler's first answer never takes "no value yet"
    /// for "too old": each read classifies one snapshot of the cache. The
    /// key appears and disappears (a one-entry cache, another key evicting
    /// it) while pages read it; every value in it is fresh.
    #[test]
    fn a_read_racing_the_first_answer_is_never_a_false_failure() {
        let caches = Arc::new(Caches {
            reward_markets: Arc::new(TtlCache::with_capacity(SAMPLE_EVERY, 1)),
            ..Default::default()
        });
        let key = pinned().to_string();
        caches.reward_feed.set(running(pinned()));
        let stop = Arc::new(AtomicBool::new(false));
        let writer = std::thread::spawn({
            let (caches, stop, key) = (Arc::clone(&caches), Arc::clone(&stop), key.clone());
            move || {
                while !stop.load(SeqCst) {
                    caches.reward_markets.put(&key, entries_of(dec!(1)));
                    caches.reward_markets.put("other", entries_of(dec!(1)));
                }
            }
        });
        let started = std::time::Instant::now();
        let mut false_failures = 0;
        while started.elapsed() < Duration::from_secs(2) && false_failures == 0 {
            if caches.fed_entries(&key) == Some(Capped::Unavailable) {
                false_failures += 1;
            }
        }
        stop.store(true, SeqCst);
        writer.join().unwrap();
        assert_eq!(false_failures, 0);
    }

    /// The feed follows the sampler's own clock, not the wall clock: a page
    /// reading the sampler's day is fed, whatever today is for the machine.
    #[tokio::test(start_paused = true)]
    async fn pages_follow_the_samplers_day_not_the_wall_clock() {
        let (_e, state, _) = web_state(SAMPLE_EVERY);
        let fake = Fake::new([Answer::Hang]);
        let sampler = start(&temp_dir(), &state.caches, &fake, at("2020-02-29T12:00:00Z"));
        run_for(Duration::from_secs(1)).await;
        let fetches = Arc::new(AtomicUsize::new(0));
        let read = super::super::dashboard::rewards_read_on(&state, "2020-02-29", Some(counting(&fetches, dec!(9))));
        assert_eq!(read, Capped::Pending);
        let next_day =
            super::super::dashboard::rewards_read_on(&state, "2020-03-01", Some(counting(&fetches, dec!(9))));
        assert_eq!(next_day, Capped::Pending, "after midnight, before the sampler's midnight read");
        let yesterday =
            super::super::dashboard::rewards_read_on(&state, "2020-02-28", Some(counting(&fetches, dec!(9))));
        assert_eq!(yesterday, Capped::Pending, "another day: the page fetches it");
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
        sampler.stop().await;
        assert_eq!(fetches.load(SeqCst), 1, "only yesterday's key was fetched by the page");
    }

    /// The KPI row reads today again after waiting for the payouts: a first
    /// sample that landed meanwhile shows, not "on its way".
    #[tokio::test]
    async fn the_kpi_row_shows_a_first_sample_that_lands_while_payouts_load() {
        let (_e, state, today) = web_state(SAMPLE_EVERY);
        let key = today.to_string();
        state.caches.reward_feed.set(running(today));
        let fetches = Arc::new(AtomicUsize::new(0));
        let payouts = async {
            tokio::task::yield_now().await;
            state.caches.reward_markets.put(&key, entries_of(dec!(2)));
            Ok(Vec::new())
        };
        let kpis = super::super::rewards::kpis_with(
            &state,
            today,
            || super::super::rewards::entries_with(&state, &key, Some(counting(&fetches, dec!(9)))),
            payouts,
        )
        .await;
        assert!(kpis.contains("$2.00") && !kpis.contains("on its way"), "{kpis}");
        assert_eq!(fetches.load(SeqCst), 0);
    }

    /// The KPI row looks again in 2 s while today is on its way, and only then.
    #[tokio::test]
    async fn the_kpi_row_looks_again_soon_only_while_pending() {
        use super::super::rewards::kpis_from;
        const REPOLL: &str = r##"<div hidden data-pf-repoll hx-get="/rewards/kpis" hx-trigger="load delay:2s" hx-target="#rewards-kpis" hx-swap="innerHTML"></div>"##;
        let (_e, state, today) = web_state(SAMPLE_EVERY);
        let pending = kpis_from(&state, today, TodayRead::Pending, Ok(Vec::new()));
        assert_eq!(pending.matches(REPOLL).count(), 1, "{pending}");
        for (read, what) in [
            (TodayRead::Ready(entries_of(dec!(1))), "ready"),
            (TodayRead::Failed(eyre::eyre!("down")), "failed"),
            (TodayRead::NoEngine, "engine not running"),
        ] {
            let other = kpis_from(&state, today, read, Ok(Vec::new()));
            assert!(!other.contains("data-pf-repoll"), "{what}: {other}");
        }
    }

    /// While Pending, a table with no farmed markets says today is on its
    /// way, not "No markets yet" (a wallet may earn from removed markets).
    #[tokio::test]
    async fn a_pending_table_without_farmed_markets_shows_loading() {
        let (_e, state, _) = web_state(SAMPLE_EVERY);
        let html = super::super::rewards::table_from(&state, TodayRead::Pending).await.0;
        assert!(!html.contains("No markets yet"), "{html}");
        assert!(html.contains("rewards are on their way"), "{html}");
        let ready = super::super::rewards::table_from(&state, TodayRead::Ready(Arc::new(Vec::new()))).await.0;
        assert!(ready.contains("No markets yet"), "{ready}");
    }

    fn failed(why: &str) -> Read {
        Read::Failed(eyre::eyre!("{why}"))
    }

    fn total(n: Decimal) -> Read {
        Read::Total { wallet: WALLET, total: n }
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
    /// change is reported when failing starts and one when it ends. Without
    /// the engine it looks again every second and the backoff is kept.
    #[test]
    fn the_wait_doubles_while_reads_fail_and_resets_on_success() {
        let m = |n: u64| Duration::from_secs(60 * n);
        let mut b = Backoff::default();
        let steps = [
            (total(dec!(1)), m(1), None),
            (failed("timed out"), m(1), Some(Change::Failing)),
            (failed("timed out"), m(2), None),
            (failed("timed out"), m(4), None),
            (Read::NoEngine, ENGINE_POLL, None),
            (failed("timed out"), m(8), None),
            (failed("timed out"), m(15), None),
            (failed("timed out"), m(15), None),
            (total(dec!(2)), m(1), Some(Change::Recovered { failed: 6 })),
            (rate_limited(), m(2), Some(Change::Failing)),
            (rate_limited(), m(4), None),
            (total(dec!(3)), m(1), Some(Change::Recovered { failed: 2 })),
            (Read::NoEngine, ENGINE_POLL, None),
        ];
        for (i, (read, wait, change)) in steps.into_iter().enumerate() {
            assert_eq!(b.after(&read), (wait, change), "step {i}: {read:?}");
        }
    }
}

/// Markets that drop out of Polymarket's list during the day.
#[cfg(test)]
mod unlisted_tests {
    use std::collections::VecDeque;
    use std::path::Path;
    use std::sync::Mutex;

    use alloy::primitives::B256;
    use chrono::TimeDelta;
    use rust_decimal_macros::dec;

    use super::*;
    use crate::web::rewards::{entries_with, kpis_from, table_from, TodayRead};
    use crate::web::today_samples::samples_on;

    const WALLET: Address = Address::repeat_byte(0x5A);
    const FARMED: u8 = 0xA1;
    const OTHER: u8 = 0xB2;
    const PUTIN: u8 = 0xF8;

    fn at(rfc3339: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(rfc3339).unwrap().with_timezone(&Utc)
    }

    fn day(s: &str) -> NaiveDate {
        s.parse().unwrap()
    }

    fn temp_dir() -> PathBuf {
        std::env::temp_dir().join(format!("polyfarmer-unlisted-{}", uuid::Uuid::new_v4())).join(today_samples::DIR)
    }

    /// Polymarket's row for the market `id`, paid `amount` so far today.
    fn row(id: u8, question: &str, amount: &str) -> UserRewardsEarningResponse {
        let zero = format!("0x{}", "0".repeat(40));
        serde_json::from_value(serde_json::json!({
            "condition_id": B256::repeat_byte(id).to_string(),
            "question": question, "market_slug": format!("m-{id}"), "event_slug": "e", "image": "",
            "rewards_max_spread": "3", "rewards_min_size": "50", "market_competitiveness": "1",
            "rewards_config": [{ "asset_address": zero, "start_date": "2026-12-01", "end_date": "2500-12-31",
                                 "rate_per_day": "25", "total_rewards": "1000" }],
            "maker_address": zero, "earning_percentage": "2.5",
            "earnings": [{ "asset_address": zero, "earnings": amount, "asset_rate": "1" }],
        }))
        .unwrap()
    }

    fn putin(amount: &str) -> UserRewardsEarningResponse {
        row(PUTIN, "Putin and Zelenskyy meet in 2026?", amount)
    }

    /// A fake engine answering each read from a script, then repeating its
    /// last answer.
    #[derive(Clone)]
    struct Script(Arc<Mutex<(VecDeque<Answer>, Entries)>>);

    /// One read's answer: the list Polymarket gives, or why it failed.
    type Answer = Result<Vec<UserRewardsEarningResponse>, &'static str>;

    type Fetch = std::pin::Pin<Box<dyn Future<Output = eyre::Result<Entries>> + Send>>;

    impl Script {
        fn new(answers: impl IntoIterator<Item = Answer>) -> Self {
            Script(Arc::new(Mutex::new((answers.into_iter().collect(), Arc::new(Vec::new())))))
        }

        fn entries(&self) -> impl Fn(NaiveDate) -> std::future::Ready<Option<(Address, Fetch)>> + Send + 'static {
            let script = self.clone();
            move |_| {
                let script = script.clone();
                let fetch: Fetch = Box::pin(async move {
                    let mut s = script.0.lock().unwrap();
                    match s.0.pop_front() {
                        Some(Ok(rows)) => {
                            s.1 = Arc::new(rows);
                            Ok(Arc::clone(&s.1))
                        }
                        Some(Err(why)) => Err(eyre::eyre!(why)),
                        None => Ok(Arc::clone(&s.1)),
                    }
                });
                std::future::ready(Some((WALLET, fetch)))
            }
        }
    }

    struct Running {
        task: JoinHandle<()>,
        stop: tokio::sync::oneshot::Sender<()>,
    }

    fn start(dir: &Path, caches: &Arc<Caches>, script: &Script, start: DateTime<Utc>) -> Running {
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let t0 = tokio::time::Instant::now();
        let clock = move || start + TimeDelta::from_std(t0.elapsed()).unwrap();
        let task = tokio::spawn(run(dir.to_path_buf(), Arc::clone(caches), script.entries(), clock, async {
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

    async fn totals(dir: &Path, d: NaiveDate) -> Vec<Decimal> {
        samples_on(dir, WALLET, d).await.unwrap().samples.iter().map(|s| s.total).collect()
    }

    fn web_state() -> (crate::engine::test_support::Env, WebState) {
        let e = crate::engine::test_support::env(Vec::new());
        let store = crate::creds::CredentialStore::open(e.dir.join("data")).unwrap();
        let state = WebState::new(Arc::new(store), Arc::clone(&e.state));
        (e, state)
    }

    /// A page's fetch, which must never run while the sampler does.
    fn no_fetch() -> Option<impl FnOnce() -> std::future::Ready<eyre::Result<Entries>> + Send + 'static> {
        Some(|| -> std::future::Ready<eyre::Result<Entries>> { panic!("a page fetched while the sampler runs") })
    }

    /// The `<tr>` of the market asking `question`.
    fn table_row<'a>(html: &'a str, question: &str) -> &'a str {
        let (before, after) = html.split_once(question).unwrap_or_else(|| panic!("no row for {question}: {html}"));
        let start = before.rfind("<tr>").unwrap();
        let end = after.find("</tr>").unwrap();
        &html[start..before.len() + question.len() + end]
    }

    fn rows_file(dir: &Path, d: NaiveDate) -> PathBuf {
        dir.join(format!("{WALLET:#x}")).join(format!("{d}.rows.json"))
    }

    /// The owner's case (2026-12-17): $27.56 earned across three markets,
    /// then Polymarket stops listing one (it left the rewards program) whose
    /// $3.71 it still pays. Every surface keeps counting it, and the table
    /// shows it as no longer listed.
    #[tokio::test(start_paused = true)]
    async fn a_market_that_drops_out_of_the_list_still_counts_today() {
        let dir = temp_dir();
        let (_e, state) = web_state();
        let today = day("2026-12-17");
        let key = today.to_string();
        let script = Script::new([
            Ok(vec![row(FARMED, "Farmed market", "20.00"), row(OTHER, "Other market", "3.85"), putin("3.71")]),
            Ok(vec![row(FARMED, "Farmed market", "20.10"), row(OTHER, "Other market", "3.85")]),
        ]);
        let sampler = start(&dir, &state.caches, &script, at("2026-12-17T12:03:00Z"));
        tokio::time::sleep(Duration::from_secs(90)).await;

        assert_eq!(totals(&dir, today).await, [dec!(27.56), dec!(27.66)], "the sampler's readings");
        let cached = state.caches.reward_markets.peek(&key).unwrap().0;
        assert_eq!(total_earned(&cached), dec!(27.66), "what every page reads");
        let overview = crate::web::dashboard::rewards_read_on(&state, &key, no_fetch());
        assert_eq!(overview, crate::cache::Capped::Value(dec!(27.66)), "Overview tile, share card, chart Now");
        let read = || entries_with(&state, &key, no_fetch());
        let kpis = kpis_from(&state, today, read().await, Ok(Vec::new()));
        assert!(kpis.contains("$27.66"), "Rewards KPI: {kpis}");
        let table = table_from(&state, read().await).await.0;
        let (_, footer) = table.split_once("<tfoot>").unwrap();
        assert!(footer.contains("$27.66"), "Total today: {footer}");
        let gone = table_row(&table, "Putin and Zelenskyy meet in 2026?");
        assert!(gone.contains("$3.71") && gone.contains("No longer listed"), "{gone}");
        let listed = table_row(&table, "Farmed market");
        assert!(!listed.contains("No longer listed"), "{listed}");
        sampler.stop().await;
    }

    /// A market listed again shows its fresh row, even one that paid less;
    /// a failed read changes nothing; when it drops out again its last row
    /// as listed counts.
    #[tokio::test(start_paused = true)]
    async fn a_market_listed_again_uses_its_fresh_row() {
        let dir = temp_dir();
        let caches = Arc::new(Caches::default());
        let farmed = || row(FARMED, "Farmed market", "10.00");
        let script = Script::new([
            Ok(vec![farmed(), putin("3.71")]),
            Ok(vec![farmed()]),
            Err("502 Bad Gateway"),
            Ok(vec![farmed()]),
            Ok(vec![farmed(), putin("3.80")]),
            Ok(vec![farmed(), putin("1.00")]),
            Ok(vec![farmed()]),
        ]);
        let sampler = start(&dir, &caches, &script, at("2026-12-17T12:00:00Z"));
        tokio::time::sleep(Duration::from_secs(60 * 6 + 30)).await;
        sampler.stop().await;
        assert_eq!(
            totals(&dir, day("2026-12-17")).await,
            [dec!(13.71), dec!(13.71), dec!(13.71), dec!(13.80), dec!(11.00), dec!(11.00)]
        );
    }

    /// A restart during the day keeps the rows of markets no longer listed.
    #[tokio::test(start_paused = true)]
    async fn a_restart_mid_day_keeps_markets_no_longer_listed() {
        let dir = temp_dir();
        let farmed = || row(FARMED, "Farmed market", "10.00");
        let before = Script::new([Ok(vec![farmed(), putin("3.71")])]);
        let sampler = start(&dir, &Arc::new(Caches::default()), &before, at("2026-12-17T11:00:00Z"));
        tokio::time::sleep(Duration::from_secs(30)).await;
        sampler.stop().await;

        let caches = Arc::new(Caches::default());
        let after = Script::new([Ok(vec![farmed()])]);
        let sampler = start(&dir, &caches, &after, at("2026-12-17T13:00:00Z"));
        tokio::time::sleep(Duration::from_secs(30)).await;
        sampler.stop().await;
        assert_eq!(totals(&dir, day("2026-12-17")).await, [dec!(13.71), dec!(13.71)]);
        let cached = caches.reward_markets.peek("2026-12-17").unwrap().0;
        assert!(cached.iter().any(|e| e.question == "Putin and Zelenskyy meet in 2026?"), "{cached:?}");
    }

    /// A new UTC day starts with no market carried over from the day before.
    #[tokio::test(start_paused = true)]
    async fn midnight_starts_the_day_without_carried_markets() {
        let dir = temp_dir();
        let caches = Arc::new(Caches::default());
        let script = Script::new([
            Ok(vec![row(FARMED, "Farmed market", "1.00"), putin("3.71")]),
            Ok(vec![row(FARMED, "Farmed market", "0.10")]),
            Ok(vec![row(FARMED, "Farmed market", "0.20")]),
        ]);
        let sampler = start(&dir, &caches, &script, at("2026-12-16T23:59:30Z"));
        tokio::time::sleep(Duration::from_secs(100)).await;
        sampler.stop().await;
        assert_eq!(totals(&dir, day("2026-12-16")).await, [dec!(4.71)]);
        assert_eq!(totals(&dir, day("2026-12-17")).await, [dec!(0.10), dec!(0.20)]);
        let (_e, state) = web_state();
        let table = table_from(&state, TodayRead::Ready(caches.reward_markets.peek("2026-12-17").unwrap().0)).await.0;
        assert!(!table.contains("Putin"), "yesterday's market is not today's: {table}");
    }

    /// A rows file that can't be read is logged and set aside: sampling goes on.
    #[tokio::test(start_paused = true)]
    async fn a_bad_rows_file_is_logged_and_ignored() {
        for bad in [&b"{not json"[..], br#"{"day":"2026-12-17","rows":[{"condition_id":"0x12"}]}"#, b""] {
            let dir = temp_dir();
            let file = rows_file(&dir, day("2026-12-17"));
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(&file, bad).unwrap();
            let logs = crate::engine::test_support::Captured::default();
            let _logger = logs.install();
            let script = Script::new([Ok(vec![row(FARMED, "Farmed market", "2.00")])]);
            let sampler = start(&dir, &Arc::new(Caches::default()), &script, at("2026-12-17T10:00:00Z"));
            tokio::time::sleep(Duration::from_secs(30)).await;
            sampler.stop().await;
            assert_eq!(totals(&dir, day("2026-12-17")).await, [dec!(2.00)]);
            assert!(logs.text().contains("WARN") && logs.text().contains(".rows.json"), "{}", logs.text());
        }
    }

    /// Rows files go with the samples, past the days kept.
    #[tokio::test(start_paused = true)]
    async fn old_rows_files_are_pruned_with_the_samples() {
        let dir = temp_dir();
        let old = rows_file(&dir, day("2026-11-01"));
        let kept = rows_file(&dir, day("2026-12-01"));
        std::fs::create_dir_all(old.parent().unwrap()).unwrap();
        std::fs::write(&old, b"{}").unwrap();
        std::fs::write(&kept, b"{}").unwrap();
        let script = Script::new([]);
        let sampler = start(&dir, &Arc::new(Caches::default()), &script, at("2026-12-17T10:00:00Z"));
        tokio::time::sleep(Duration::from_secs(1)).await;
        sampler.stop().await;
        assert!(!old.exists() && kept.exists());
    }

    /// A rows file that can't be read for now (here: no permission) is read
    /// again on the next read, never taken for none and saved over.
    #[cfg(unix)]
    #[tokio::test(start_paused = true)]
    async fn an_unreadable_rows_file_is_read_again_not_replaced() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir();
        let farmed = || row(FARMED, "Farmed market", "10.00");
        let before = Script::new([Ok(vec![farmed(), putin("3.71")])]);
        let sampler = start(&dir, &Arc::new(Caches::default()), &before, at("2026-12-17T11:00:00Z"));
        tokio::time::sleep(Duration::from_secs(30)).await;
        sampler.stop().await;
        let file = rows_file(&dir, day("2026-12-17"));
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::read(&file).is_ok() {
            return; // Root reads it anyway: nothing to test here.
        }

        let after = Script::new([Ok(vec![farmed()])]);
        let sampler = start(&dir, &Arc::new(Caches::default()), &after, at("2026-12-17T13:00:00Z"));
        tokio::time::sleep(Duration::from_secs(30)).await;
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
        tokio::time::sleep(Duration::from_secs(60)).await;
        sampler.stop().await;
        assert_eq!(totals(&dir, day("2026-12-17")).await, [dec!(13.71), dec!(10.00), dec!(13.71)]);
    }

    /// A market no longer listed shows its amount, with "—" for its share
    /// and its pool: Polymarket no longer gives them.
    #[tokio::test(start_paused = true)]
    async fn a_market_no_longer_listed_shows_no_share_or_pool() {
        let dir = temp_dir();
        let (_e, state) = web_state();
        let key = "2026-12-17";
        let script = Script::new([
            Ok(vec![row(FARMED, "Farmed market", "20.00"), putin("3.71")]),
            Ok(vec![row(FARMED, "Farmed market", "20.10")]),
        ]);
        let sampler = start(&dir, &state.caches, &script, at("2026-12-17T12:03:00Z"));
        tokio::time::sleep(Duration::from_secs(90)).await;
        let table = table_from(&state, entries_with(&state, key, no_fetch()).await).await.0;
        sampler.stop().await;
        let cells = |html: &str| -> Vec<String> {
            html.split("<td")
                .skip(1)
                .map(|c| c.split_once('>').unwrap().1.split("</td>").next().unwrap().to_string())
                .collect()
        };
        let gone = cells(table_row(&table, "Putin and Zelenskyy meet in 2026?"));
        assert_eq!(gone[2], "<b>—</b>", "share: {gone:?}");
        assert!(gone[3].contains("$3.71"), "{gone:?}");
        assert_eq!(gone[4], "—", "pool: {gone:?}");
        let listed = cells(table_row(&table, "Farmed market"));
        assert_eq!(listed[2], "<b>2.50%</b>", "{listed:?}");
        assert_eq!(listed[4], "$25", "{listed:?}");
    }

    /// What the sampler sees while the rows file can't be read is kept: when
    /// the file reads again, its rows and those seen since are merged (the
    /// ones seen since win), so a market seen only meanwhile, then dropped
    /// from the list, still counts, and is saved.
    #[cfg(unix)]
    #[tokio::test(start_paused = true)]
    async fn rows_seen_while_the_file_is_unreadable_are_kept() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir();
        let farmed = || row(FARMED, "Farmed market", "10.00");
        let before = Script::new([Ok(vec![farmed()])]);
        let sampler = start(&dir, &Arc::new(Caches::default()), &before, at("2026-12-17T11:00:00Z"));
        tokio::time::sleep(Duration::from_secs(30)).await;
        sampler.stop().await;
        let file = rows_file(&dir, day("2026-12-17"));
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::read(&file).is_ok() {
            return; // Root reads it anyway: nothing to test here.
        }

        let after = Script::new([Ok(vec![farmed(), putin("3.71")]), Ok(vec![farmed()])]);
        let sampler = start(&dir, &Arc::new(Caches::default()), &after, at("2026-12-17T13:00:00Z"));
        tokio::time::sleep(Duration::from_secs(30)).await;
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
        tokio::time::sleep(Duration::from_secs(60)).await;
        sampler.stop().await;
        assert_eq!(totals(&dir, day("2026-12-17")).await, [dec!(10.00), dec!(13.71), dec!(13.71)]);
        let saved = std::fs::read_to_string(&file).unwrap();
        assert!(saved.contains("Putin and Zelenskyy meet in 2026?") && saved.contains("Farmed market"), "{saved}");
    }
}

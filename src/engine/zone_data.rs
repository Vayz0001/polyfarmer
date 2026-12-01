//! Each market's reward terms (max spread, min size, program on or off), read
//! from Polymarket and cached for the zone math in [`crate::engine::zone`].
//! Not wired into the engine yet.
//!
//! How the engine is meant to call it: [`ZoneCache::refresh`] from the 30 s
//! timer task, never from the quote loop, with every market it farms; the quote
//! loop only reads [`ZoneCache::get`], which takes one short lock and never
//! waits on the network. No lock is held across an await.

use crate::engine::executor::Executor;
use crate::engine::zone::ZoneTerms;
use crate::sync_ext::LockExt as _;
use eyre::{bail, eyre, Result};
use polymarket_client_sdk_v2::clob::types::response::Rewards;
use rust_decimal::Decimal;
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::Mutex;
use std::time::Duration;
use tokio::sync::Semaphore;
use tokio::time::Instant;
use tracing::warn;

/// Terms older than this are unknown: the program may have changed or ended.
const STALE_AFTER: Duration = Duration::from_secs(15 * 60);
/// Time limit on one read, as the executor's other reads (its `READ_LIMIT`).
const FETCH_LIMIT: Duration = Duration::from_secs(10);
const MAX_CONCURRENT_FETCHES: usize = 4;

/// A market's reward program as Polymarket last described it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RewardTerms {
    Active(ZoneTerms),
    NoProgram,
}

impl RewardTerms {
    /// From the `rewards` of `GET /markets/{condition_id}`: `max_spread` in
    /// cents, `min_size` in shares, `rates[].rewards_daily_rate` in USD a day.
    /// A program runs when some daily rate is positive. Terms no real program
    /// has, a negative daily rate among them, are an error, not "no program".
    pub fn from_rewards(rewards: &Rewards) -> Result<Self> {
        if let Some(r) = rewards.rates.iter().find(|r| r.rewards_daily_rate < Decimal::ZERO) {
            bail!("reward daily rate {} is negative", r.rewards_daily_rate);
        }
        if !rewards.rates.iter().any(|r| r.rewards_daily_rate > Decimal::ZERO) {
            return Ok(Self::NoProgram);
        }
        Ok(Self::Active(ZoneTerms::new(rewards.max_spread, rewards.min_size)?))
    }
}

/// Where a market's reward terms come from.
pub trait ZoneSource: Send + Sync {
    fn reward_terms(&self, condition_id: &str) -> impl Future<Output = Result<RewardTerms>> + Send;
}

impl ZoneSource for Executor {
    async fn reward_terms(&self, condition_id: &str) -> Result<RewardTerms> {
        let market = tokio::time::timeout(FETCH_LIMIT, self.client.market(condition_id))
            .await
            .map_err(|_| eyre!("reading the reward terms timed out after {}s", FETCH_LIMIT.as_secs()))??;
        RewardTerms::from_rewards(&market.rewards)
    }
}

/// What the cache can say about a market's reward zone right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ZoneInfo {
    Known(ZoneTerms),
    NoProgram,
    /// Never read, every read failed, or the last good answer is stale.
    Unknown,
}

#[derive(Debug, Clone, Copy)]
struct Answer {
    terms: RewardTerms,
    fetched_at: Instant,
    /// Which request produced it: a reply from an older request is dropped.
    request: u64,
}

#[derive(Debug, Default)]
struct Entry {
    answer: Option<Answer>,
    /// The request reading this market now, and when it was claimed.
    in_flight: Option<(u64, Instant)>,
}

impl Entry {
    /// A read is out and not abandoned: a refresh held unpolled for
    /// [`STALE_AFTER`] can't keep the market unknown for good.
    fn reading(&self, now: Instant) -> bool {
        self.in_flight.is_some_and(|(_, since)| now.saturating_duration_since(since) < STALE_AFTER)
    }
}

#[derive(Debug, Default)]
struct State {
    entries: HashMap<String, Entry>,
    next_request: u64,
}

/// Reward terms per market, keyed by lower-cased condition id.
#[derive(Debug)]
pub struct ZoneCache {
    state: Mutex<State>,
    fetches: Semaphore,
}

impl Default for ZoneCache {
    fn default() -> Self {
        Self { state: Mutex::default(), fetches: Semaphore::new(MAX_CONCURRENT_FETCHES) }
    }
}

/// Condition ids are hex: compare them without regard to case.
fn key(condition_id: &str) -> Cow<'_, str> {
    if condition_id.bytes().any(|b| b.is_ascii_uppercase()) {
        Cow::Owned(condition_id.to_ascii_lowercase())
    } else {
        Cow::Borrowed(condition_id)
    }
}

/// `0x` and 64 hex digits, as [`key`] gives it: the shape of a condition id.
fn is_condition_id(key: &str) -> bool {
    key.strip_prefix("0x").is_some_and(|hex| hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// One market's read in progress. Dropping it (the refresh was cancelled)
/// lets the next refresh read that market again.
struct Claim<'a> {
    cache: &'a ZoneCache,
    key: String,
    request: u64,
}

impl Drop for Claim<'_> {
    fn drop(&mut self) {
        let mut state = self.cache.state.lock_or_recover();
        if let Some(entry) = state.entries.get_mut(&self.key) {
            if entry.in_flight.is_some_and(|(r, _)| r == self.request) {
                entry.in_flight = None;
            }
        }
    }
}

impl ZoneCache {
    /// An empty cache: every market unknown.
    pub fn new() -> Self {
        Self::default()
    }

    /// The market's terms as of `now`. A "no program" answer replaces any
    /// terms read before it; a failed read leaves the last good answer until
    /// it is stale.
    pub fn get(&self, condition_id: &str, now: Instant) -> ZoneInfo {
        let state = self.state.lock_or_recover();
        let answer = state.entries.get(key(condition_id).as_ref()).and_then(|e| e.answer);
        match answer {
            Some(a) if now.saturating_duration_since(a.fetched_at) <= STALE_AFTER => match a.terms {
                RewardTerms::Active(terms) => ZoneInfo::Known(terms),
                RewardTerms::NoProgram => ZoneInfo::NoProgram,
            },
            _ => ZoneInfo::Unknown,
        }
    }

    /// Read the terms of every market in `condition_ids`, at most
    /// [`MAX_CONCURRENT_FETCHES`] at a time across all refreshes, each read
    /// time-limited. A market already being read is not read twice. Markets
    /// not in `condition_ids` are forgotten, so pass all the engine farms.
    /// An id that is not a condition id is never read (it would go into the
    /// request's URL path): it stays unknown.
    pub async fn refresh<S: ZoneSource>(&self, source: &S, condition_ids: &[&str]) {
        let keys: HashSet<String> =
            condition_ids.iter().map(|id| key(id).into_owned()).filter(|k| is_condition_id(k)).collect();
        let claims: Vec<Claim<'_>> = {
            let now = Instant::now();
            let mut state = self.state.lock_or_recover();
            state.entries.retain(|k, e| keys.contains(k) || e.reading(now));
            keys.into_iter().filter_map(|k| self.claim(&mut state, k, now)).collect()
        };
        futures_util::future::join_all(claims.into_iter().map(|c| self.read(source, c))).await;
    }

    /// Mark the market as being read, unless a read is already out.
    fn claim(&self, state: &mut State, key: String, now: Instant) -> Option<Claim<'_>> {
        state.next_request += 1;
        let request = state.next_request;
        let entry = state.entries.entry(key.clone()).or_default();
        if entry.reading(now) {
            return None;
        }
        entry.in_flight = Some((request, now));
        Some(Claim { cache: self, key, request })
    }

    async fn read<S: ZoneSource>(&self, source: &S, claim: Claim<'_>) {
        // The semaphore is never closed, so this always gets a permit.
        let Ok(_permit) = self.fetches.acquire().await else { return };
        let started = Instant::now();
        // Bounded here too: the source is any `ZoneSource`, not only the executor.
        let reply = match tokio::time::timeout(FETCH_LIMIT, source.reward_terms(&claim.key)).await {
            Ok(reply) => reply,
            Err(_) => Err(eyre!("timed out after {}s", FETCH_LIMIT.as_secs())),
        };
        let terms = match reply {
            Ok(terms) => terms,
            Err(e) => {
                warn!("Reading the reward terms of {} failed: {e:#}", claim.key);
                return;
            }
        };
        let mut state = self.state.lock_or_recover();
        let Some(entry) = state.entries.get_mut(&claim.key) else { return };
        if entry.answer.is_some_and(|a| a.request > claim.request) {
            return;
        }
        entry.answer = Some(Answer { terms, fetched_at: started, request: claim.request });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal_macros::dec;
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::oneshot;

    const CID: &str = "0x4c325469d9b516ef4e6b8f73a81a12607dec075e3c2fd454f91765aaeafc4760";

    fn rewards(json: &str) -> Rewards {
        serde_json::from_str(json).unwrap()
    }

    /// A rewarded market as `GET /markets/{id}` returned it on 2026-12-01.
    fn live(rate: &str, min_size: &str, max_spread: &str) -> Rewards {
        rewards(&format!(
            r#"{{"rates": [{{"asset_address": "0x2791Bca1f2de4661ED88A30C99A7a9449Aa84174",
               "rewards_daily_rate": {rate}}}], "min_size": {min_size}, "max_spread": {max_spread}}}"#
        ))
    }

    fn active(cents: Decimal, shares: Decimal) -> RewardTerms {
        RewardTerms::Active(ZoneTerms::new(cents, shares).unwrap())
    }

    fn known(cents: Decimal, shares: Decimal) -> ZoneInfo {
        ZoneInfo::Known(ZoneTerms::new(cents, shares).unwrap())
    }

    enum Step {
        Reply(RewardTerms),
        /// A `rewards` object, read as the executor reads it.
        Raw(&'static str),
        Fail,
        Hang,
        After(Duration, RewardTerms),
        Gate(oneshot::Receiver<RewardTerms>),
    }

    /// Replies in order per market; counts calls and the most at once.
    #[derive(Default)]
    struct Fake {
        steps: Mutex<HashMap<String, VecDeque<Step>>>,
        calls: AtomicUsize,
        running: AtomicUsize,
        peak: AtomicUsize,
    }

    impl Fake {
        fn then(self, cid: &str, step: Step) -> Self {
            self.steps.lock().unwrap().entry(cid.to_owned()).or_default().push_back(step);
            self
        }
        fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }
    }

    impl ZoneSource for Fake {
        async fn reward_terms(&self, condition_id: &str) -> Result<RewardTerms> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let step = self.steps.lock().unwrap().get_mut(condition_id).and_then(VecDeque::pop_front);
            let running = self.running.fetch_add(1, Ordering::SeqCst) + 1;
            self.peak.fetch_max(running, Ordering::SeqCst);
            let reply = match step {
                Some(Step::Reply(t)) => Ok(t),
                Some(Step::Raw(json)) => RewardTerms::from_rewards(&rewards(json)),
                Some(Step::After(d, t)) => {
                    tokio::time::sleep(d).await;
                    Ok(t)
                }
                Some(Step::Gate(rx)) => rx.await.map_err(|e| eyre!("{e}")),
                Some(Step::Hang) => std::future::pending().await,
                Some(Step::Fail) | None => Err(eyre!("502 from the fake")),
            };
            self.running.fetch_sub(1, Ordering::SeqCst);
            reply
        }
    }

    #[test]
    fn terms_come_in_cents_and_shares_as_polymarket_sends_them() {
        let t = RewardTerms::from_rewards(&live("38", "100", "3.5")).unwrap();
        assert_eq!(t, active(dec!(3.5), dec!(100)));
        // Read as cents: the same number as a price (0.035) would be another program.
        assert_ne!(t, active(dec!(0.035), dec!(100)));
        assert_ne!(t, active(dec!(3.5), dec!(1)));
        assert_eq!(RewardTerms::from_rewards(&live("0.5", "200", "1.5")).unwrap(), active(dec!(1.5), dec!(200)));
    }

    #[test]
    fn no_positive_daily_rate_is_no_program() {
        // The unrewarded shape `GET /markets` returns.
        for r in
            [r#"{"rates": null, "min_size": 0, "max_spread": 0}"#, r#"{"rates": [], "min_size": 50, "max_spread": 3}"#]
        {
            assert_eq!(RewardTerms::from_rewards(&rewards(r)).unwrap(), RewardTerms::NoProgram, "{r}");
        }
        assert_eq!(RewardTerms::from_rewards(&live("0", "100", "3.5")).unwrap(), RewardTerms::NoProgram);
    }

    #[tokio::test(start_paused = true)]
    async fn terms_no_program_has_are_unknown() {
        for (spread, size) in [("0", "100"), ("50.5", "100"), ("3", "-1"), ("-2", "100")] {
            assert!(RewardTerms::from_rewards(&live("10", size, spread)).is_err(), "{spread} {size}");
        }
        let bad = r#"{"rates": [{"asset_address": "0x2791Bca1f2de4661ED88A30C99A7a9449Aa84174",
            "rewards_daily_rate": 10}], "min_size": 50, "max_spread": 0}"#;
        let fake = Fake::default().then(CID, Step::Raw(bad));
        let cache = ZoneCache::new();
        cache.refresh(&fake, &[CID]).await;
        assert_eq!(cache.get(CID, Instant::now()), ZoneInfo::Unknown);
        // A bad reply after good terms is a failed read: the good terms stay.
        let fake = Fake::default().then(CID, Step::Reply(active(dec!(3), dec!(50)))).then(CID, Step::Raw(bad));
        cache.refresh(&fake, &[CID]).await;
        cache.refresh(&fake, &[CID]).await;
        assert_eq!((fake.calls(), cache.get(CID, Instant::now())), (2, known(dec!(3), dec!(50))));
    }

    #[tokio::test(start_paused = true)]
    async fn terms_are_unknown_once_older_than_15_minutes() {
        let fake = Fake::default().then(CID, Step::Reply(active(dec!(3), dec!(50))));
        let cache = ZoneCache::new();
        let start = Instant::now();
        cache.refresh(&fake, &[CID]).await;
        assert_eq!(cache.get(CID, start + STALE_AFTER), known(dec!(3), dec!(50)));
        assert_eq!(cache.get(CID, start + STALE_AFTER + Duration::from_millis(1)), ZoneInfo::Unknown);
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_read_keeps_the_last_good_terms_until_they_are_stale() {
        let fake = Fake::default()
            .then(CID, Step::Reply(active(dec!(3), dec!(50))))
            .then(CID, Step::Fail)
            .then(CID, Step::Fail);
        let cache = ZoneCache::new();
        let start = Instant::now();
        cache.refresh(&fake, &[CID]).await;
        tokio::time::advance(Duration::from_secs(600)).await;
        cache.refresh(&fake, &[CID]).await;
        assert_eq!(cache.get(CID, Instant::now()), known(dec!(3), dec!(50)));
        tokio::time::advance(Duration::from_secs(600)).await;
        cache.refresh(&fake, &[CID]).await;
        // Failures don't renew the old answer: stale 15 min after the good read.
        assert_eq!(cache.get(CID, start + STALE_AFTER), known(dec!(3), dec!(50)));
        assert_eq!(cache.get(CID, Instant::now()), ZoneInfo::Unknown);
        assert_eq!(fake.calls(), 3);
    }

    #[tokio::test(start_paused = true)]
    async fn no_program_replaces_cached_terms() {
        let fake = Fake::default()
            .then(CID, Step::Reply(active(dec!(3), dec!(50))))
            .then(CID, Step::Reply(RewardTerms::NoProgram))
            .then(CID, Step::Reply(active(dec!(4), dec!(20))));
        let cache = ZoneCache::new();
        cache.refresh(&fake, &[CID]).await;
        cache.refresh(&fake, &[CID]).await;
        assert_eq!(cache.get(CID, Instant::now()), ZoneInfo::NoProgram);
        cache.refresh(&fake, &[CID]).await;
        assert_eq!(cache.get(CID, Instant::now()), known(dec!(4), dec!(20)));
    }

    #[tokio::test(start_paused = true)]
    async fn condition_ids_match_in_any_case() {
        let upper = CID.to_ascii_uppercase().replacen("0X", "0x", 1);
        let fake = Fake::default().then(CID, Step::Reply(active(dec!(3), dec!(50))));
        let cache = ZoneCache::new();
        cache.refresh(&fake, &[&upper, CID]).await;
        assert_eq!(fake.calls(), 1, "one market, read once, by its lower-case id");
        assert_eq!(cache.get(&upper, Instant::now()), known(dec!(3), dec!(50)));
        assert_eq!(cache.get(CID, Instant::now()), known(dec!(3), dec!(50)));
    }

    #[tokio::test(start_paused = true)]
    async fn two_refreshes_at_once_read_a_market_once() {
        let fake = Fake::default().then(CID, Step::After(Duration::from_secs(2), active(dec!(3), dec!(50))));
        let cache = ZoneCache::new();
        tokio::join!(cache.refresh(&fake, &[CID]), cache.refresh(&fake, &[CID]));
        assert_eq!(fake.calls(), 1);
        assert_eq!(cache.get(CID, Instant::now()), known(dec!(3), dec!(50)));
    }

    #[tokio::test(start_paused = true)]
    async fn at_most_four_reads_run_at_once() {
        let ids: Vec<String> = (0..10).map(|i| format!("0x{i:064x}")).collect();
        let fake = ids
            .iter()
            .fold(Fake::default(), |f, id| f.then(id, Step::After(Duration::from_secs(1), active(dec!(3), dec!(50)))));
        let cache = ZoneCache::new();
        let refs: Vec<&str> = ids.iter().map(String::as_str).collect();
        let start = Instant::now();
        // Two refreshes share the bound.
        tokio::join!(cache.refresh(&fake, &refs[..5]), cache.refresh(&fake, &refs[5..]));
        assert_eq!(fake.peak.load(Ordering::SeqCst), MAX_CONCURRENT_FETCHES);
        assert_eq!(fake.calls(), 10);
        assert_eq!(start.elapsed(), Duration::from_secs(3));
        assert!(ids.iter().all(|id| cache.get(id, Instant::now()) == known(dec!(3), dec!(50))));
    }

    /// A refresh held unpolled past the stale time is abandoned; when it is
    /// polled again its older reply must not replace the newer one.
    #[tokio::test(start_paused = true)]
    async fn an_older_reply_finishing_after_a_newer_one_is_dropped() {
        let (send_old, gate) = oneshot::channel();
        let fake = Fake::default().then(CID, Step::Gate(gate)).then(CID, Step::Reply(active(dec!(4), dec!(20))));
        let cache = ZoneCache::new();
        let old = cache.refresh(&fake, &[CID]);
        tokio::pin!(old);
        assert!(futures_util::poll!(&mut old).is_pending());
        // Still in flight before the stale time: no second read.
        cache.refresh(&fake, &[CID]).await;
        assert_eq!(fake.calls(), 1);
        tokio::time::advance(STALE_AFTER).await;
        cache.refresh(&fake, &[CID]).await;
        assert_eq!(fake.calls(), 2);
        send_old.send(active(dec!(3), dec!(50))).unwrap();
        old.await;
        assert_eq!(cache.get(CID, Instant::now()), known(dec!(4), dec!(20)));
    }

    #[tokio::test(start_paused = true)]
    async fn a_hanging_read_times_out_and_the_market_is_read_again() {
        let fake = Fake::default().then(CID, Step::Hang).then(CID, Step::Reply(active(dec!(3), dec!(50))));
        let cache = ZoneCache::new();
        let start = Instant::now();
        cache.refresh(&fake, &[CID]).await;
        assert_eq!(start.elapsed(), FETCH_LIMIT);
        assert_eq!(cache.get(CID, Instant::now()), ZoneInfo::Unknown);
        cache.refresh(&fake, &[CID]).await;
        assert_eq!((fake.calls(), cache.get(CID, Instant::now())), (2, known(dec!(3), dec!(50))));
    }

    #[tokio::test(start_paused = true)]
    async fn markets_left_out_of_a_refresh_are_forgotten() {
        let other = "0x00000000000000000000000000000000000000000000000000000000000000aa";
        let fake = Fake::default()
            .then(CID, Step::Reply(active(dec!(3), dec!(50))))
            .then(other, Step::Reply(active(dec!(3), dec!(50))))
            .then(other, Step::Reply(active(dec!(3), dec!(50))));
        let cache = ZoneCache::new();
        cache.refresh(&fake, &[CID, other]).await;
        cache.refresh(&fake, &[other]).await;
        assert_eq!(cache.get(CID, Instant::now()), ZoneInfo::Unknown);
        assert_eq!(cache.state.lock().unwrap().entries.len(), 1);
    }

    /// A negative daily rate is a bad reply, not "no program" (which would
    /// read as an answer and replace good terms): the last good terms stay.
    #[tokio::test(start_paused = true)]
    async fn a_negative_daily_rate_is_an_error_not_no_program() {
        for rate in ["-1", "-0.01"] {
            assert!(RewardTerms::from_rewards(&live(rate, "100", "3.5")).is_err(), "{rate}");
        }
        let rate = |r: &str| {
            format!(r#"{{"asset_address": "0x2791Bca1f2de4661ED88A30C99A7a9449Aa84174", "rewards_daily_rate": {r}}}"#)
        };
        let mixed = format!(r#"{{"rates": [{}, {}], "min_size": 50, "max_spread": 3}}"#, rate("5"), rate("-5"));
        assert!(RewardTerms::from_rewards(&rewards(&mixed)).is_err(), "one negative among positive ones");
        let negative = r#"{"rates": [{"asset_address": "0x2791Bca1f2de4661ED88A30C99A7a9449Aa84174",
            "rewards_daily_rate": -1}], "min_size": 50, "max_spread": 3}"#;
        let fake = Fake::default().then(CID, Step::Reply(active(dec!(3), dec!(50)))).then(CID, Step::Raw(negative));
        let cache = ZoneCache::new();
        cache.refresh(&fake, &[CID]).await;
        cache.refresh(&fake, &[CID]).await;
        assert_eq!((fake.calls(), cache.get(CID, Instant::now())), (2, known(dec!(3), dec!(50))));
    }

    /// Only `0x` and 64 hex digits is a condition id. Anything else would go
    /// into the request's URL path: it is never read, and stays unknown.
    #[tokio::test(start_paused = true)]
    async fn ids_that_are_not_condition_ids_are_never_read() {
        let bad: Vec<String> = vec![
            String::new(),
            "0x".into(),
            "0xabc".into(),
            "0xMarket".into(),
            CID[..65].into(),
            format!("{CID}0"),
            CID.replacen("0x", "1x", 1),
            format!("0x{}", "g".repeat(64)),
            format!("0x{}/../x", &CID[2..61]),
            format!("{CID} "),
        ];
        let refs: Vec<&str> = bad.iter().map(String::as_str).collect();
        let fake = refs.iter().fold(Fake::default(), |f, id| f.then(id, Step::Reply(active(dec!(3), dec!(50)))));
        let cache = ZoneCache::new();
        cache.refresh(&fake, &refs).await;
        assert_eq!(fake.calls(), 0);
        assert!(refs.iter().all(|id| cache.get(id, Instant::now()) == ZoneInfo::Unknown));
        assert!(cache.state.lock().unwrap().entries.is_empty());
        // A real one beside them is read, in upper case too.
        let upper = CID.to_ascii_uppercase().replacen("0X", "0x", 1);
        let fake = Fake::default().then(CID, Step::Reply(active(dec!(3), dec!(50))));
        cache.refresh(&fake, &["0xabc", &upper]).await;
        assert_eq!((fake.calls(), cache.get(CID, Instant::now())), (1, known(dec!(3), dec!(50))));
    }
}

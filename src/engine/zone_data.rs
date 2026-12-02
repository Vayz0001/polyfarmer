//! Each market's reward terms (max spread, min size, program on or off), read
//! from Polymarket and cached for the zone math in [`crate::engine::zone`].
//!
//! A task of its own ([`spawn`]) calls [`ZoneCache::refresh`] every minute
//! with every market that has the reward-zone fallback on, never the quote
//! loop; the quote loop only reads [`ZoneCache::get`], which takes one short
//! lock and never waits on the network. No lock is held across an await.
//!
//! The per-market switch itself is saved in zone.json ([`load_on`] at
//! startup, [`set_zone`] and [`prune_zone_if_no_legs`] after).

use crate::engine::executor::Executor;
use crate::engine::ws_manager::AppState;
use crate::engine::zone::ZoneTerms;
use crate::sync_ext::LockExt as _;
use crate::types::MarketConfig;
use eyre::{bail, eyre, Result, WrapErr as _};
use polymarket_client_sdk_v2::clob::types::response::Rewards;
use rust_decimal::Decimal;
use std::borrow::Cow;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::future::Future;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{watch, Notify, RwLock, Semaphore};
use tokio::time::Instant;
use tracing::{info, warn};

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
    /// Its last read failed (already warned about).
    failing: bool,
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
pub(crate) fn is_condition_id(key: &str) -> bool {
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
        // Refreshes come every minute: one warning per market per outage.
        let failing = |state: &mut State, now_failing: bool| {
            state.entries.get_mut(&claim.key).is_some_and(|e| std::mem::replace(&mut e.failing, now_failing))
        };
        let terms = match reply {
            Ok(terms) => terms,
            Err(e) => {
                if !failing(&mut self.state.lock_or_recover(), true) {
                    warn!("Reading the reward terms of {} failed: {e:#}", claim.key);
                }
                return;
            }
        };
        let mut state = self.state.lock_or_recover();
        if failing(&mut state, false) {
            info!("Reading the reward terms of {} works again", claim.key);
        }
        let Some(entry) = state.entries.get_mut(&claim.key) else { return };
        if entry.answer.is_some_and(|a| a.request > claim.request) {
            return;
        }
        entry.answer = Some(Answer { terms, fetched_at: started, request: claim.request });
    }
}

/// Whether a leg in `configs` farms market `key` (lower-cased).
fn has_leg(configs: &[MarketConfig], key: &str) -> bool {
    configs.iter().any(|c| c.condition_id.eq_ignore_ascii_case(key))
}

/// The markets with the reward-zone fallback on at startup: those
/// `zone_file` lists ([`crate::storage::load_zone_markets`]) that a leg in
/// `configs` farms. One without a leg (its last leg removed while saving
/// the switch failed, or a hand edit) stays off and is dropped here only:
/// the next switch change saves the file without it. Those are counted in
/// the log, not named: the file can be edited by hand, and a pasted secret
/// has a condition id's shape. A file that can't be loaded is an error, for
/// the start to stop on.
pub fn load_on(zone_file: &Path, configs: &[MarketConfig]) -> Result<HashSet<String>> {
    let saved = crate::storage::load_zone_markets(zone_file).wrap_err(
        "The reward-zone switches can't be loaded. Fix the file, or delete it to start with the reward zone off on \
         every market",
    )?;
    let ignored = saved.iter().filter(|id| !has_leg(configs, id)).count();
    if ignored > 0 {
        info!("Reward-zone switches with no farmed market, ignored: {ignored}");
    }
    Ok(saved.into_iter().filter(|id| has_leg(configs, id)).collect())
}

/// Turns the reward-zone fallback of market `condition_id` (any case) on or
/// off, under the caller's write lock on the engine's state (`s`): no other
/// change lands between reading the switches and saving them. Saves
/// zone.json first and turns the switch only once it is saved, so after an
/// error it is as it was. Returns whether it changed: a switch already as
/// asked (a stale page) writes nothing.
///
/// Only a market a leg farms can be turned on (add its legs first): a
/// switch without one would never be read nor used. An id that is not a
/// condition id is an error.
///
/// After a change the caller makes the engine react, once it has released
/// the lock: `AppState::zone_wake.notify_one()` so the terms of a market
/// turned on are read at once, and the quote loop's nudge so every leg
/// decides again with the switch as it is now.
pub fn set_zone(s: &mut AppState, condition_id: &str, on: bool) -> Result<bool> {
    let id = key(condition_id).into_owned();
    if !is_condition_id(&id) {
        bail!("the market's id is not a condition id");
    }
    if s.zone_fallback.contains(&id) == on {
        return Ok(false);
    }
    if on && !has_leg(&s.configs, &id) {
        bail!("no leg farms market {id}");
    }
    let mut next: BTreeSet<String> = s.zone_fallback.iter().cloned().collect();
    if on {
        next.insert(id);
    } else {
        next.remove(&id);
    }
    crate::storage::save_zone_markets(&s.zone_file, &next)?;
    s.zone_fallback = next.into_iter().collect();
    Ok(true)
}

/// After the caller removed legs, under the same write lock: forgets market
/// `condition_id`'s switch once no leg farms it, so adding the market again
/// starts with it off. Saved first, as [`set_zone`]: after an error the
/// switch stays, in memory and in the file, where no leg uses it and no
/// refresh reads it. Returns whether it was forgotten. Nothing to wake or
/// nudge: the next refresh forgets its terms.
pub fn prune_zone_if_no_legs(s: &mut AppState, condition_id: &str) -> Result<bool> {
    let id = key(condition_id);
    if !s.zone_fallback.contains(id.as_ref()) || has_leg(&s.configs, &id) {
        return Ok(false);
    }
    set_zone(s, &id, false)
}

/// How often the reward terms are read.
pub const REFRESH_EVERY: Duration = Duration::from_secs(60);

/// Read the reward terms of the markets with the reward-zone fallback on
/// (`AppState::zone_fallback`) that a leg farms into `AppState::zone_cache`
/// every [`REFRESH_EVERY`], and at once on `AppState::zone_wake`, on a task
/// of its own until `stop`.
pub fn spawn(state: Arc<RwLock<AppState>>, executor: Arc<Executor>, nudge: Arc<Notify>, stop: watch::Receiver<bool>) {
    tokio::spawn(refresh_loop(state, executor, nudge, stop));
}

/// Each round reads every market on at that moment that a leg farms (one
/// switched off or left without a leg is forgotten; with none, nothing is
/// read). A wake runs the same full round at once. A refresh changes no decision
/// by itself, so after one that changed a market's answer from what the
/// engine read just before it the engine is nudged to decide again at once:
/// terms that went stale between two rounds (unknown since) and come back
/// unchanged are news too. Each refresh is polled to completion (its reads
/// are time-limited); the stop is seen between them. No lock is held across
/// an await.
async fn refresh_loop<S: ZoneSource>(
    state: Arc<RwLock<AppState>>,
    source: Arc<S>,
    nudge: Arc<Notify>,
    mut stop: watch::Receiver<bool>,
) {
    let (cache, wake) = {
        let s = state.read().await;
        (Arc::clone(&s.zone_cache), Arc::clone(&s.zone_wake))
    };
    let mut ticker = tokio::time::interval(REFRESH_EVERY);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = ticker.tick() => {}
            () = wake.notified() => {}
            changed = stop.changed() => {
                if changed.is_err() || *stop.borrow() {
                    return;
                }
                continue;
            }
        }
        let markets: Vec<String> = {
            let s = state.read().await;
            s.zone_fallback.iter().filter(|id| has_leg(&s.configs, id)).cloned().collect()
        };
        let ids: Vec<&str> = markets.iter().map(String::as_str).collect();
        let answers = |now: Instant| -> Vec<ZoneInfo> { ids.iter().map(|m| cache.get(m, now)).collect() };
        let before = answers(Instant::now());
        cache.refresh(&*source, &ids).await;
        if answers(Instant::now()) != before {
            nudge.notify_one();
        }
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

    /// Refreshes come every minute: a market whose reads keep failing warns
    /// once per outage, and says when its reads work again.
    #[tokio::test(start_paused = true)]
    async fn a_failing_market_warns_once_per_outage_and_says_when_it_works_again() {
        let fake = [Step::Fail, Step::Fail, Step::Fail, Step::Reply(active(dec!(3), dec!(50))), Step::Fail, Step::Fail]
            .into_iter()
            .fold(Fake::default(), |f, step| f.then(CID, step));
        let (cache, log) = (ZoneCache::new(), crate::engine::test_support::Captured::default());
        {
            let _logger = log.install();
            for _ in 0..6 {
                cache.refresh(&fake, &[CID]).await;
            }
        }
        let logged = log.text();
        assert_eq!(logged.matches(&format!("Reading the reward terms of {CID} failed")).count(), 2, "{logged}");
        assert_eq!(logged.matches(&format!("Reading the reward terms of {CID} works again")).count(), 1, "{logged}");
    }

    const OTHER: &str = "0x00000000000000000000000000000000000000000000000000000000000000aa";

    /// A leg on market `cid`, with `cid` as its id too.
    fn leg_on(cid: &str) -> MarketConfig {
        let mut c = crate::engine::test_support::leg(cid, dec!(0.01));
        c.condition_id = cid.to_string();
        c
    }

    /// `cid` with its hex digits in upper case.
    fn upper(cid: &str) -> String {
        cid.to_ascii_uppercase().replacen("0X", "0x", 1)
    }

    /// The engine's state with a leg on each of `markets` and the
    /// reward-zone fallback on for them.
    fn engine(markets: &[&str]) -> Arc<RwLock<AppState>> {
        let mut s = AppState::new(std::path::PathBuf::from("unused.json"));
        s.zone_fallback = markets.iter().map(|m| m.to_ascii_lowercase()).collect();
        s.configs = markets.iter().map(|m| leg_on(m)).collect();
        Arc::new(RwLock::new(s))
    }

    /// The refresh task, as `spawn` starts it, and its stop signal.
    fn start(state: &Arc<RwLock<AppState>>, fake: Fake, nudge: &Arc<Notify>) -> (watch::Sender<bool>, Arc<Fake>) {
        let (stop, stop_rx) = watch::channel(false);
        let fake = Arc::new(fake);
        tokio::spawn(refresh_loop(Arc::clone(state), Arc::clone(&fake), Arc::clone(nudge), stop_rx));
        (stop, fake)
    }

    async fn nudged(nudge: &Notify) -> bool {
        tokio::time::timeout(Duration::from_secs(1), nudge.notified()).await.is_ok()
    }

    /// With the switch off everywhere the task reads nothing at all.
    #[tokio::test(start_paused = true)]
    async fn with_the_switch_off_everywhere_nothing_is_read() {
        let nudge = Arc::new(Notify::new());
        let (_stop, fake) = start(&engine(&[]), Fake::default().then(CID, Step::Fail), &nudge);
        tokio::time::sleep(REFRESH_EVERY * 5).await;
        assert_eq!(fake.calls(), 0);
    }

    /// A refresh changes nothing by itself: after one that changed a market's
    /// answer the engine is nudged to decide again, and only then. Each
    /// refresh reads the markets that are on at that moment, every minute.
    #[tokio::test(start_paused = true)]
    async fn a_refresh_that_changes_an_answer_nudges_the_engine() {
        let other = "0x00000000000000000000000000000000000000000000000000000000000000aa";
        let fake = Fake::default()
            .then(CID, Step::Reply(active(dec!(3), dec!(50))))
            .then(CID, Step::Reply(active(dec!(3), dec!(50))))
            .then(CID, Step::Reply(RewardTerms::NoProgram))
            .then(other, Step::Fail);
        let (state, nudge, t0) = (engine(&[CID]), Arc::new(Notify::new()), Instant::now());
        let (_stop, fake) = start(&state, fake, &nudge);
        let cache = Arc::clone(&state.read().await.zone_cache);
        assert!(nudged(&nudge).await, "unknown -> known, at once");
        assert_eq!(cache.get(CID, Instant::now()), known(dec!(3), dec!(50)));
        tokio::time::sleep_until(t0 + REFRESH_EVERY + Duration::from_secs(1)).await;
        assert!(!nudged(&nudge).await, "the same answer");
        assert_eq!(fake.calls(), 2);
        tokio::time::sleep_until(t0 + REFRESH_EVERY * 2 + Duration::from_secs(1)).await;
        assert!(nudged(&nudge).await, "known -> no program");
        {
            let mut s = state.write().await;
            s.zone_fallback = HashSet::from([other.to_string()]);
            s.configs.push(leg_on(other));
        }
        tokio::time::sleep_until(t0 + REFRESH_EVERY * 3 + Duration::from_secs(1)).await;
        assert!(!nudged(&nudge).await, "a market switched on and still unknown");
        assert_eq!((fake.calls(), cache.get(CID, Instant::now())), (4, ZoneInfo::Unknown), "switched off: forgotten");
    }

    /// N3: terms that went stale during an outage (the engine has decided
    /// without the zone since) and then come back unchanged are news to the
    /// engine: it is nudged, while the failed reads nudge nothing.
    #[tokio::test(start_paused = true)]
    async fn terms_that_went_stale_and_come_back_the_same_nudge_the_engine() {
        let terms = active(dec!(3), dec!(50));
        let fake = (0..15).fold(Fake::default().then(CID, Step::Reply(terms)), |f, _| f.then(CID, Step::Fail));
        let (state, nudge, t0) = (engine(&[CID]), Arc::new(Notify::new()), Instant::now());
        let (_stop, fake) = start(&state, fake.then(CID, Step::Reply(terms)), &nudge);
        let cache = Arc::clone(&state.read().await.zone_cache);
        assert!(nudged(&nudge).await, "unknown -> known");
        // Fifteen failed reads: stale 15 minutes after the good one.
        tokio::time::sleep_until(t0 + REFRESH_EVERY * 15 + Duration::from_secs(1)).await;
        assert_eq!((fake.calls(), cache.get(CID, Instant::now())), (16, ZoneInfo::Unknown));
        assert!(!nudged(&nudge).await, "failed reads change nothing");
        // The same terms again.
        tokio::time::sleep_until(t0 + REFRESH_EVERY * 16 + Duration::from_secs(1)).await;
        assert_eq!((fake.calls(), cache.get(CID, Instant::now())), (17, known(dec!(3), dec!(50))));
        assert!(nudged(&nudge).await, "unknown -> known again");
    }

    /// A refresh in progress when the stop comes is polled to completion,
    /// then the task ends; no refresh starts after the stop.
    #[tokio::test(start_paused = true)]
    async fn the_stop_signal_ends_the_task_after_the_refresh_in_progress() {
        let fake = Fake::default().then(CID, Step::After(Duration::from_secs(5), active(dec!(3), dec!(50))));
        let (state, nudge) = (engine(&[CID]), Arc::new(Notify::new()));
        let (stop, stop_rx) = watch::channel(false);
        let fake = Arc::new(fake);
        let task = tokio::spawn(refresh_loop(Arc::clone(&state), Arc::clone(&fake), Arc::clone(&nudge), stop_rx));
        tokio::time::sleep(Duration::from_secs(1)).await;
        stop.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(10), task).await.unwrap().unwrap();
        assert_eq!(state.read().await.zone_cache.get(CID, Instant::now()), known(dec!(3), dec!(50)));
        tokio::time::sleep(REFRESH_EVERY * 2).await;
        assert_eq!(fake.calls(), 1);
    }

    /// A switch just turned on wakes the task: the terms of every market on
    /// are read at once, not at the next round. The stop still ends it.
    #[tokio::test(start_paused = true)]
    async fn a_wake_reads_the_terms_at_once_and_the_stop_still_ends_the_task() {
        let fake = Fake::default()
            .then(CID, Step::Reply(active(dec!(3), dec!(50))))
            .then(CID, Step::Reply(active(dec!(3), dec!(50))))
            .then(OTHER, Step::Reply(active(dec!(2), dec!(20))));
        let (state, nudge, t0) = (engine(&[CID]), Arc::new(Notify::new()), Instant::now());
        let (stop, stop_rx) = watch::channel(false);
        let fake = Arc::new(fake);
        let task = tokio::spawn(refresh_loop(Arc::clone(&state), Arc::clone(&fake), Arc::clone(&nudge), stop_rx));
        assert!(nudged(&nudge).await, "the first round");
        tokio::time::sleep(Duration::from_secs(10)).await;
        let wake = {
            let mut s = state.write().await;
            s.configs.push(leg_on(OTHER));
            s.zone_fallback.insert(OTHER.to_string());
            Arc::clone(&s.zone_wake)
        };
        wake.notify_one();
        assert!(nudged(&nudge).await, "read at once");
        assert!(t0.elapsed() < REFRESH_EVERY, "{:?}", t0.elapsed());
        let cache = Arc::clone(&state.read().await.zone_cache);
        assert_eq!(cache.get(OTHER, Instant::now()), known(dec!(2), dec!(20)));
        assert_eq!((fake.calls(), cache.get(CID, Instant::now())), (3, known(dec!(3), dec!(50))), "all on, read again");
        stop.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(10), task).await.unwrap().unwrap();
        wake.notify_one();
        tokio::time::sleep(REFRESH_EVERY * 2).await;
        assert_eq!(fake.calls(), 3, "nothing read after the stop");
    }

    /// W11: a market on that no leg farms (its last leg removed while the
    /// switch's save failed) is not read.
    #[tokio::test(start_paused = true)]
    async fn a_market_on_without_a_leg_is_not_read() {
        let fake = Fake::default().then(CID, Step::Reply(active(dec!(3), dec!(50)))).then(OTHER, Step::Fail);
        let state = engine(&[CID]);
        state.write().await.zone_fallback.insert(OTHER.to_string());
        let nudge = Arc::new(Notify::new());
        let (_stop, fake) = start(&state, fake, &nudge);
        assert!(nudged(&nudge).await);
        assert_eq!(fake.calls(), 1, "only the market with a leg");
    }

    /// What zone.json says now, sorted.
    fn saved(s: &AppState) -> Vec<String> {
        crate::storage::load_zone_markets(&s.zone_file).unwrap().into_iter().collect()
    }

    /// The switch is saved, then turned: on and off, each market apart, in
    /// any case. Setting it as it already is (a stale page) writes nothing.
    #[tokio::test]
    async fn the_switch_is_saved_then_turned_and_only_when_it_changes() {
        let e = crate::engine::test_support::env(vec![leg_on(CID), leg_on(OTHER)]);
        let mut s = e.state.write().await;
        assert!(set_zone(&mut s, &upper(CID), true).unwrap());
        assert_eq!((saved(&s), s.zone_fallback.clone()), (vec![CID.to_string()], HashSet::from([CID.to_string()])));
        assert!(set_zone(&mut s, OTHER, true).unwrap());
        assert_eq!(saved(&s), [OTHER, CID]);
        std::fs::remove_file(&s.zone_file).unwrap();
        assert!(!set_zone(&mut s, CID, true).unwrap(), "already on");
        assert!(!s.zone_file.exists(), "nothing written");
        assert!(set_zone(&mut s, CID, false).unwrap());
        assert_eq!((saved(&s), s.zone_fallback.clone()), (vec![OTHER.to_string()], HashSet::from([OTHER.to_string()])));
        std::fs::remove_file(&s.zone_file).unwrap();
        assert!(!set_zone(&mut s, CID, false).unwrap(), "already off");
        assert!(!s.zone_file.exists(), "nothing written");
    }

    /// The file is saved first: a save that fails leaves the switch as it
    /// was, on or off, and says so.
    #[tokio::test]
    async fn a_failed_save_leaves_the_switch_as_it_was() {
        let e = crate::engine::test_support::env(vec![leg_on(CID), leg_on(OTHER)]);
        let mut s = e.state.write().await;
        assert!(set_zone(&mut s, CID, true).unwrap());
        s.zone_file = e.dir.join("missing").join("zone.json");
        assert!(set_zone(&mut s, OTHER, true).is_err());
        assert!(set_zone(&mut s, CID, false).is_err());
        s.configs.retain(|c| c.condition_id != CID);
        assert!(prune_zone_if_no_legs(&mut s, CID).is_err());
        assert_eq!(s.zone_fallback, HashSet::from([CID.to_string()]));
    }

    /// Only a condition id some leg farms can be turned on: any other entry
    /// would never be read nor used.
    #[tokio::test]
    async fn only_a_farmed_market_can_be_turned_on() {
        let e = crate::engine::test_support::env(vec![leg_on(CID)]);
        let mut s = e.state.write().await;
        for id in [OTHER, "0xabc", "", "0xabc/../x"] {
            assert!(set_zone(&mut s, id, true).is_err(), "{id:?}");
        }
        assert!(set_zone(&mut s, "0xabc", false).is_err());
        assert!(s.zone_fallback.is_empty());
        assert!(!s.zone_file.exists(), "nothing written");
    }

    /// Owner's pick: once a market's last leg is removed its switch is
    /// forgotten, so adding it again starts off. While a leg is left it stays.
    #[tokio::test]
    async fn a_market_whose_last_leg_is_removed_forgets_its_switch() {
        let mut no = leg_on(CID);
        no.id = "no".into();
        let e = crate::engine::test_support::env(vec![leg_on(CID), no, leg_on(OTHER)]);
        let mut s = e.state.write().await;
        set_zone(&mut s, CID, true).unwrap();
        set_zone(&mut s, OTHER, true).unwrap();
        s.configs.retain(|c| c.id != CID);
        assert!(!prune_zone_if_no_legs(&mut s, CID).unwrap(), "its No leg is left");
        assert_eq!(saved(&s), [OTHER, CID]);
        s.configs.retain(|c| c.id != "no");
        assert!(prune_zone_if_no_legs(&mut s, &upper(CID)).unwrap());
        assert_eq!((saved(&s), s.zone_fallback.clone()), (vec![OTHER.to_string()], HashSet::from([OTHER.to_string()])));
        assert!(!prune_zone_if_no_legs(&mut s, CID).unwrap(), "already forgotten");
    }

    /// At startup the switches saved for markets some leg farms are on; one
    /// without a leg is dropped in memory only, the file is not written. No
    /// file: off everywhere. A file that can't be loaded is an error.
    #[test]
    fn startup_turns_on_the_saved_switches_of_farmed_markets_only() {
        let dir = std::env::temp_dir().join(format!("pf-zone-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("zone.json");
        let text = format!("[\"{OTHER}\", \"{}\"]\n", upper(CID));
        std::fs::write(&path, &text).unwrap();
        let mut leg = leg_on(CID);
        leg.condition_id = upper(CID);
        assert_eq!(load_on(&path, &[leg]).unwrap(), HashSet::from([CID.to_string()]));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text, "not written");
        assert!(load_on(&dir.join("none.json"), &[leg_on(CID)]).unwrap().is_empty());
        std::fs::write(&path, "not json").unwrap();
        let err = format!("{:#}", load_on(&path, &[leg_on(CID)]).unwrap_err());
        assert!(err.contains(&path.display().to_string()), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Switches no leg farms are only counted in the log, never named: the
    /// file can be edited by hand, and a pasted secret has an id's shape.
    #[test]
    fn switches_without_a_farmed_market_are_counted_not_named() {
        let dir = std::env::temp_dir().join(format!("pf-zone-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("zone.json");
        let third = OTHER.replacen("aa", "bb", 1);
        std::fs::write(&path, format!("[\"{OTHER}\", \"{CID}\", \"{third}\"]")).unwrap();
        let log = crate::engine::test_support::Captured::default();
        let on = {
            let _logger = log.install();
            load_on(&path, &[leg_on(CID)]).unwrap()
        };
        assert_eq!(on, HashSet::from([CID.to_string()]));
        let logged = log.text();
        assert!(logged.contains("Reward-zone switches with no farmed market, ignored: 2"), "{logged}");
        assert!(
            !logged.contains(&OTHER[2..]) && !logged.contains(&third[2..]) && !logged.contains(&CID[2..]),
            "{logged}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}

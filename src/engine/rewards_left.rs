//! Watches whether each farmed market is still in Polymarket's liquidity
//! rewards program, and tells the owner once when one leaves it.
//!
//! Polymarket's public `GET /rewards/markets/{condition_id}` answers a
//! market in the program with its reward config and one out of it with an
//! empty list. `/rewards/markets/multi` has no filter on condition ids
//! (checked December 2026: it ignores `condition_ids`), so each farmed market
//! is read on its own, spread over a slow round, one read at a time.
//!
//! Only a clean empty answer counts, and only two in a row: a failed read,
//! a 429 or a read past its time limit says nothing about the program, and
//! starts the count again. Only markets with a leg not expired are read. The
//! alert goes out once per departure; the markets told are saved beside
//! markets.json, so a restart doesn't tell them again, and a market seen
//! back in the program is told again if it leaves again. Nothing is paused
//! or changed: the owner decides (alert only, by the owner's choice).

use crate::engine::alerts::{Alerter, LegAlert};
use crate::engine::ws_manager::AppState;
use crate::engine::zone_data::is_condition_id;
use crate::types::{AlertKind, AlertLevel, MarketConfig};
use chrono::{DateTime, Utc};
use eyre::{eyre, Result};
use serde::Deserialize;
use std::collections::{BTreeSet, HashMap};
use std::future::Future;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{watch, RwLock};
use tokio::time::Instant;
use tracing::{error, warn};

const PROGRAM_URL: &str = "https://clob.polymarket.com/rewards/markets";
/// Time limit on one read, as the engine's other reads.
const FETCH_LIMIT: Duration = Duration::from_secs(10);
/// Every farmed market is read once per round, the reads spread evenly over it.
pub(crate) const ROUND_EVERY: Duration = Duration::from_secs(10 * 60);
/// The least time between two reads, however many markets are farmed.
const MIN_GAP: Duration = Duration::from_secs(2);
/// After a failed read the next waits this long, doubling on each failure
/// in a row up to [`BACKOFF_MAX`]; a good read goes back to the round's pace.
const BACKOFF_START: Duration = Duration::from_secs(60);
const BACKOFF_MAX: Duration = Duration::from_secs(30 * 60);
/// Clean empty answers in a row before a market counts as out of the program.
const EMPTIES_TO_TELL: u8 = 2;
const TITLE: &str = "Rewards ended";

/// Whether Polymarket pays liquidity rewards on a market.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Program {
    In,
    Out,
}

/// Where a market's reward program status comes from.
pub trait ProgramSource: Send + Sync {
    fn program(&self, condition_id: &str) -> impl Future<Output = Result<Program>> + Send;
}

/// Polymarket's public reward config, read with no credentials.
pub struct PublicRewards(reqwest::Client);

impl PublicRewards {
    pub fn new() -> Result<Self> {
        Ok(Self(reqwest::Client::builder().timeout(FETCH_LIMIT).build()?))
    }
}

impl ProgramSource for PublicRewards {
    async fn program(&self, condition_id: &str) -> Result<Program> {
        let resp = self.0.get(format!("{PROGRAM_URL}/{condition_id}")).send().await?;
        let status = resp.status().as_u16();
        let body = resp.text().await?;
        read_answer(condition_id, status, &body)
    }
}

/// Polymarket's answer about `condition_id`: in the program when it lists
/// the market, out of it on a successful empty list. Any other status
/// (a 429 among them) or shape is an error, never "out".
fn read_answer(condition_id: &str, status: u16, body: &str) -> Result<Program> {
    #[derive(Deserialize)]
    struct Answer {
        data: Vec<Listed>,
    }
    #[derive(Deserialize)]
    struct Listed {
        condition_id: String,
    }
    if status != 200 {
        return Err(eyre!("HTTP {status}"));
    }
    let answer: Answer = serde_json::from_str(body).map_err(|e| eyre!("unreadable answer: {e}"))?;
    if answer.data.is_empty() {
        return Ok(Program::Out);
    }
    if answer.data.iter().any(|m| m.condition_id.eq_ignore_ascii_case(condition_id)) {
        return Ok(Program::In);
    }
    Err(eyre!("the answer lists other markets"))
}

/// The markets told out of the program, and the clean empty answers in a
/// row of each market not told yet.
pub(crate) struct Watcher {
    file: PathBuf,
    told: BTreeSet<String>,
    empties: HashMap<String, u8>,
}

impl Watcher {
    /// The markets told so far, from `file`. A file that can't be read is
    /// logged and taken as none told: a departure may then be told twice,
    /// never missed.
    pub(crate) async fn load(file: PathBuf) -> Self {
        let path = file.clone();
        let told = match tokio::task::spawn_blocking(move || crate::storage::load_zone_markets(&path)).await {
            Ok(Ok(told)) => told,
            Ok(Err(e)) => {
                error!("Reward programs: can't read the markets told out ({e:#}); a market out may be told again");
                BTreeSet::new()
            }
            Err(e) => {
                error!("Reward programs: reading the markets told out stopped ({e}); a market out may be told again");
                BTreeSet::new()
            }
        };
        Self { file, told, empties: HashMap::new() }
    }

    /// Market `cid` (lowercase) answered `program`: tell it once it has been
    /// out twice in a row and not told yet; forget the telling once it is back in.
    /// Once `stop` is set the answer is dropped: nothing is told or saved.
    pub(crate) async fn heard(
        &mut self,
        state: &RwLock<AppState>,
        alerter: &Alerter,
        cid: &str,
        program: Program,
        stop: &watch::Receiver<bool>,
    ) {
        if *stop.borrow() {
            return;
        }
        match program {
            Program::In => {
                self.empties.remove(cid);
                if self.told.remove(cid) {
                    self.save().await;
                }
            }
            Program::Out => {
                let empties = self.empties.entry(cid.to_string()).or_default();
                *empties = empties.saturating_add(1);
                if *empties < EMPTIES_TO_TELL || self.told.contains(cid) {
                    return;
                }
                // Read when telling: a leg removed or paused since the round began counts.
                let Some((leg, detail)) = describe(&state.read().await.configs, cid, Utc::now()) else {
                    return;
                };
                // The stop may have come while waiting for the state.
                if *stop.borrow() {
                    return;
                }
                leg.headed(alerter, AlertLevel::Warn, AlertKind::Expired, TITLE, detail);
                self.told.insert(cid.to_string());
                self.save().await;
            }
        }
    }

    /// Reading market `cid` failed: its empty answers so far no longer count
    /// as in a row.
    pub(crate) fn failed(&mut self, cid: &str) {
        self.empties.remove(cid);
    }

    /// Forget the markets no leg farms any more, so one added again later
    /// starts afresh.
    pub(crate) async fn keep_only(&mut self, markets: &BTreeSet<String>) {
        self.empties.retain(|cid, _| markets.contains(cid));
        let before = self.told.len();
        self.told.retain(|cid| markets.contains(cid));
        if self.told.len() != before {
            self.save().await;
        }
    }

    /// A failed save is logged: this run still tells each departure once,
    /// the next start may tell one again.
    async fn save(&self) {
        let (path, told) = (self.file.clone(), self.told.clone());
        match tokio::task::spawn_blocking(move || crate::storage::save_zone_markets(&path, &told)).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => error!("Reward programs: can't save the markets told out: {e:#}"),
            Err(e) => error!("Reward programs: saving the markets told out stopped: {e}"),
        }
    }
}

/// The alert about market `cid` leaving the program: about its first live
/// leg (else its first unexpired one), saying which legs are still active
/// (unpaused, unexpired). It never says they farm: an empty answer is also
/// what a closed market gets, and a leg's expiry is the owner's (7 days by
/// default, or never), not the market's end, so a market can close while
/// its legs are active. `None` when every leg on it has expired or none is
/// left: it farms nothing to tell about.
fn describe(configs: &[MarketConfig], cid: &str, now: DateTime<Utc>) -> Option<(LegAlert, String)> {
    let legs: Vec<&MarketConfig> = configs.iter().filter(|c| c.condition_id.eq_ignore_ascii_case(cid)).collect();
    let live = |c: &&&MarketConfig| !c.paused && c.expires_at > now;
    let first = legs.iter().find(live).or_else(|| legs.iter().find(|c| c.expires_at > now))?;
    let what = match (legs.iter().filter(live).count(), legs.len()) {
        (0, 1) => "The leg is paused.".to_string(),
        (0, n) if legs.iter().all(|c| c.paused) => format!("Its {n} legs are paused."),
        (0, n) => format!("None of its {n} legs is active: each is paused or expired."),
        (1, 1) => "The leg stays active until you pause or remove it.".to_string(),
        (f, n) if f == n => format!("Its {n} legs stay active until you pause or remove them."),
        (1, n) => format!("1 of its {n} legs stays active until you pause or remove it."),
        (f, n) => format!("{f} of its {n} legs stay active until you pause or remove them."),
    };
    let said = format!("Polymarket no longer pays rewards on this market (it may have closed). {what}");
    Some((LegAlert::from(*first), said))
}

/// The distinct condition ids of the markets with a leg not expired,
/// lowercase. Paused legs count: their market's program matters once they
/// are resumed. A market whose legs have all expired farms nothing: it is
/// watched again once one is extended. Expiry is the owner's (7 days by
/// default, or never), not the market's end: a farmed market that closes
/// before its legs expire answers empty too, and is told once ("it may have
/// closed"). An id that isn't a condition id is never read.
fn farmed(configs: &[MarketConfig], now: DateTime<Utc>) -> BTreeSet<String> {
    configs
        .iter()
        .filter(|c| c.expires_at > now)
        .map(|c| c.condition_id.to_ascii_lowercase())
        .filter(|cid| is_condition_id(cid))
        .collect()
}

/// Whether market `cid` (lowercase) has a leg not expired: [`farmed`] for one market.
fn farms(configs: &[MarketConfig], cid: &str, now: DateTime<Utc>) -> bool {
    configs.iter().any(|c| c.expires_at > now && c.condition_id.eq_ignore_ascii_case(cid))
}

/// Start watching the farmed markets' reward programs until `stop`.
pub fn spawn(state: Arc<RwLock<AppState>>, alerter: Arc<Alerter>, file: PathBuf, stop: watch::Receiver<bool>) {
    match PublicRewards::new() {
        Ok(source) => {
            tokio::spawn(watch_loop(state, alerter, Arc::new(source), file, stop));
        }
        Err(e) => error!("Can't watch the reward programs (HTTP client): {e}"),
    }
}

/// Reads one farmed market at a time, the one read longest ago (one never
/// read first). Reads are [`ROUND_EVERY`] / the number of markets apart (at
/// least [`MIN_GAP`]); after a failure the backoff, when longer. No market is
/// read again within [`ROUND_EVERY`] of its last read, whatever was added or
/// failed meanwhile, removed and added again included. A market is checked
/// again right before its read: one whose legs all expired or went during
/// the wait is skipped. The stop is heard during every wait and every read,
/// and before an answer is told or saved: an answer that comes after it is
/// dropped. No lock is held across an await.
async fn watch_loop<S: ProgramSource>(
    state: Arc<RwLock<AppState>>,
    alerter: Arc<Alerter>,
    source: Arc<S>,
    file: PathBuf,
    mut stop: watch::Receiver<bool>,
) {
    let mut watcher = Watcher::load(file).await;
    let mut last_read: HashMap<String, Instant> = HashMap::new();
    let mut backoff: Option<Duration> = None;
    let mut previous = Instant::now();
    loop {
        let markets = farmed(&state.read().await.configs, Utc::now());
        watcher.keep_only(&markets).await;
        // A market gone from the legs keeps its last read until its round is
        // up, so removing and adding it again can't bring a read forward.
        let now = Instant::now();
        last_read.retain(|cid, at| markets.contains(cid) || now.duration_since(*at) < ROUND_EVERY);
        let Some(cid) = markets.iter().min_by_key(|cid| last_read.get(*cid)).cloned() else {
            if stopped_by(&mut stop, Instant::now() + ROUND_EVERY).await {
                return;
            }
            continue;
        };
        let pace = (ROUND_EVERY / u32::try_from(markets.len()).unwrap_or(u32::MAX)).max(MIN_GAP);
        let mut due = previous + backoff.map_or(pace, |b| b.max(pace));
        if let Some(at) = last_read.get(&cid) {
            due = due.max(*at + ROUND_EVERY);
        }
        if stopped_by(&mut stop, due).await {
            return;
        }
        // The legs may have changed during the wait: a market no leg farms any
        // more is not read.
        if !farms(&state.read().await.configs, &cid, Utc::now()) {
            continue;
        }
        last_read.insert(cid.clone(), Instant::now());
        let answer = tokio::select! {
            biased;
            () = stop_requested(&mut stop) => return,
            answer = tokio::time::timeout(FETCH_LIMIT, source.program(&cid)) => {
                answer.unwrap_or_else(|_| Err(eyre!("no answer within {}s", FETCH_LIMIT.as_secs())))
            }
        };
        previous = Instant::now();
        match answer {
            Ok(program) => {
                backoff = None;
                watcher.heard(&state, &alerter, &cid, program, &stop).await;
            }
            Err(e) => {
                watcher.failed(&cid);
                let wait = backoff.map_or(BACKOFF_START, |b| (b * 2).min(BACKOFF_MAX));
                warn!("Reward programs: can't read {cid} ({e:#}); backing off {}s", wait.as_secs());
                backoff = Some(wait);
            }
        }
    }
}

/// Resolves once a stop is asked for, or the sender is gone (as good as one).
async fn stop_requested(stop: &mut watch::Receiver<bool>) {
    let _ = stop.wait_for(|stopping| *stopping).await;
}

/// Wait until `deadline`, or less if the stop comes first: then `true`.
async fn stopped_by(stop: &mut watch::Receiver<bool>, deadline: Instant) -> bool {
    tokio::select! {
        biased;
        () = stop_requested(stop) => true,
        () = tokio::time::sleep_until(deadline) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::test_support::{alerts, env, leg, Env};
    use std::sync::Mutex;
    use tokio::sync::{mpsc, Notify};

    const A: &str = "0x00000000000000000000000000000000000000000000000000000000000000aa";
    const B: &str = "0x00000000000000000000000000000000000000000000000000000000000000bb";

    fn on(id: &str, cid: &str) -> MarketConfig {
        MarketConfig {
            condition_id: cid.into(),
            label: format!("leg {id}"),
            ..leg(id, rust_decimal_macros::dec!(0.01))
        }
    }
    fn expired(mut c: MarketConfig) -> MarketConfig {
        c.expires_at = Utc::now() - chrono::Duration::minutes(1);
        c
    }
    fn paused(mut c: MarketConfig) -> MarketConfig {
        c.paused = true;
        c
    }
    fn told(e: &Env) -> usize {
        alerts(e).matches(TITLE).count()
    }
    fn file(e: &Env) -> PathBuf {
        crate::storage::rewards_ended_file(&e.dir.join("markets.json"))
    }
    async fn watcher(e: &Env) -> Watcher {
        Watcher::load(file(e)).await
    }
    /// An alerter writing `e`'s alerts.json with its short duplicate filter
    /// empty, so a repeated alert can't hide behind it.
    fn fresh_alerter(e: &Env) -> Arc<Alerter> {
        Arc::new(Alerter::new(&e.dir.join("alerts.json"), tokio::sync::broadcast::channel(8).0))
    }
    /// Each answer heard with a fresh alerter: a second telling always shows.
    async fn hear(w: &mut Watcher, e: &Env, cid: &str, answers: &[Program]) {
        for p in answers {
            w.heard(&e.state, &fresh_alerter(e), cid, *p, &watch::channel(false).1).await;
        }
    }
    use Program::{In, Out};

    #[test]
    fn an_empty_list_is_out_a_listed_market_in_and_anything_else_an_error() {
        let empty = r#"{"data":[],"next_cursor":"LTE=","limit":100,"count":0}"#;
        let listed =
            format!(r#"{{"data":[{{"condition_id":"{A}","rewards_config":[{{"rate_per_day":3}}]}}],"count":1}}"#);
        assert_eq!(read_answer(A, 200, empty).unwrap(), Out);
        assert_eq!(read_answer(A, 200, &listed).unwrap(), In);
        assert_eq!(read_answer(&A.to_uppercase().replacen("0X", "0x", 1), 200, &listed).unwrap(), In, "any case");
        assert!(read_answer(A, 429, empty).is_err(), "a 429 is not out");
        assert!(read_answer(A, 500, empty).is_err(), "an outage is not out");
        assert!(read_answer(A, 200, "").is_err(), "no body is not out");
        assert!(read_answer(A, 200, "<html>busy</html>").is_err());
        assert!(read_answer(A, 200, r#"{"count":0}"#).is_err(), "no list is not out");
        let other = format!(r#"{{"data":[{{"condition_id":"{B}"}}],"count":1}}"#);
        assert!(read_answer(A, 200, &other).is_err(), "another market's answer is not ours");
    }

    /// The live answers saved on 2026-12-17 (see the handoff): the market that
    /// left the program, and one still in it.
    #[test]
    fn polymarkets_real_answers_read_as_out_and_in() {
        let left = "0xf8bfad34f437f48cf5c69c4daa12337b4572cd785504b6daf9c3ba2ee94d12ec";
        let body = r#"{"data":[],"next_cursor":"LTE=","limit":100,"count":0}"#;
        assert_eq!(read_answer(left, 200, body).unwrap(), Out);
        let still = "0xe29822e77f5df42458bcfcb7ebedb2dc3216a5af87ea0cc5c788770e492e2dfa";
        let body = r#"{"data":[{"condition_id":"0xe29822e77f5df42458bcfcb7ebedb2dc3216a5af87ea0cc5c788770e492e2dfa","question":"Will Putin meet with Zelenskyy by December 31, 2027?","market_slug":"will-putin-meet-with-zelenskyy-by-december-31-2027","event_slug":"will-putin-meet-with-zelenskyy-by","image":"https://polymarket-upload.s3.us-east-2.amazonaws.com/will-putin-meet-with-zelenskyy-by-june-30-2026-oZqHqcIyNutL.jpg","tokens":[{"token_id":"12896278254835333655406362152624705360325849047257406241326072138209819569142","outcome":"Yes","price":0.175},{"token_id":"27962989115048802486723232821436859971982521898469842439049005587401957951488","outcome":"No","price":0.825}],"rewards_config":[{"asset_address":"0x2791Bca1f2de4661ED88A30C99A7a9449Aa84174","start_date":"2026-12-17","end_date":"2500-12-31","id":5672460,"rate_per_day":3,"total_rewards":0,"total_days":173140}],"rewards_max_spread":4.5,"rewards_min_size":20,"market_competitiveness":651.502251}],"next_cursor":"LTE=","limit":100,"count":1}"#;
        assert_eq!(read_answer(still, 200, body).unwrap(), In);
    }

    #[tokio::test]
    async fn leaving_the_program_is_told_once_after_two_empty_answers() {
        let e = env(vec![on("a", A)]);
        let mut w = watcher(&e).await;
        hear(&mut w, &e, A, &[In, Out]).await;
        assert_eq!(told(&e), 0, "one empty answer may be a flap");
        hear(&mut w, &e, A, &[Out]).await;
        assert_eq!(told(&e), 1);
        hear(&mut w, &e, A, &[Out, Out, Out]).await;
        assert_eq!(told(&e), 1, "told once");
        let alert: crate::types::Alert = serde_json::from_str(alerts(&e).lines().next().unwrap()).unwrap();
        assert_eq!((alert.kind, alert.level, alert.market.as_deref()), (AlertKind::Expired, AlertLevel::Warn, Some(A)));
        assert_eq!(
            alert.message,
            "Rewards ended · leg a\nPolymarket no longer pays rewards on this market (it may have closed). \
             The leg stays active until you pause or remove it."
        );
    }

    #[tokio::test]
    async fn an_answer_in_the_program_between_two_empties_starts_the_count_again() {
        let e = env(vec![on("a", A)]);
        let mut w = watcher(&e).await;
        hear(&mut w, &e, A, &[Out, In, Out, In, Out]).await;
        assert_eq!(told(&e), 0);
    }

    /// Only two clean empties with no failed read between them count.
    #[tokio::test]
    async fn a_failed_read_between_two_empties_starts_the_count_again() {
        let e = env(vec![on("a", A)]);
        let mut w = watcher(&e).await;
        hear(&mut w, &e, A, &[Out]).await;
        w.failed(A);
        hear(&mut w, &e, A, &[Out]).await;
        assert_eq!(told(&e), 0, "empty, failed, empty");
        hear(&mut w, &e, A, &[Out]).await;
        assert_eq!(told(&e), 1);
    }

    #[tokio::test]
    async fn a_market_never_in_the_program_is_told_once() {
        let e = env(vec![on("a", A)]);
        let mut w = watcher(&e).await;
        hear(&mut w, &e, A, &[Out, Out, Out, Out]).await;
        assert_eq!(told(&e), 1);
    }

    #[tokio::test]
    async fn a_restart_does_not_tell_again() {
        let e = env(vec![on("a", A)]);
        let mut w = watcher(&e).await;
        hear(&mut w, &e, A, &[Out, Out]).await;
        assert_eq!(told(&e), 1);
        let mut restarted = watcher(&e).await;
        hear(&mut restarted, &e, A, &[Out, Out, Out]).await;
        assert_eq!(told(&e), 1, "told before the restart");
    }

    #[tokio::test]
    async fn back_in_the_program_and_out_again_is_told_again_across_restarts() {
        let e = env(vec![on("a", A)]);
        let mut w = watcher(&e).await;
        hear(&mut w, &e, A, &[Out, Out, In]).await;
        let mut restarted = watcher(&e).await;
        hear(&mut restarted, &e, A, &[Out, Out]).await;
        assert_eq!(told(&e), 2);
    }

    #[tokio::test]
    async fn several_legs_on_one_market_get_one_alert_naming_them() {
        let e = env(vec![on("a", A), on("b", A), paused(on("c", A)), on("d", B)]);
        let mut w = watcher(&e).await;
        hear(&mut w, &e, A, &[Out, Out]).await;
        assert_eq!(told(&e), 1);
        assert!(alerts(&e).contains("2 of its 3 legs stay active until you pause or remove them."), "{}", alerts(&e));
    }

    /// Only live legs (unpaused, unexpired) are said to be active, and none
    /// is said to farm: the market may have closed.
    #[tokio::test]
    async fn the_alert_counts_only_live_legs_as_active() {
        let cases = [
            (vec![on("a", A), expired(on("b", A))], "1 of its 2 legs stays active until you pause or remove it."),
            (vec![paused(on("a", A)), expired(on("b", A))], "None of its 2 legs is active: each is paused or expired."),
            (vec![paused(on("a", A)), paused(on("b", A))], "Its 2 legs are paused."),
            (vec![on("a", A), on("b", A)], "Its 2 legs stay active until you pause or remove them."),
        ];
        for (legs, said) in cases {
            let e = env(legs);
            let mut w = watcher(&e).await;
            hear(&mut w, &e, A, &[Out, Out]).await;
            assert_eq!(told(&e), 1);
            assert!(alerts(&e).contains(said), "{said}: {}", alerts(&e));
            assert!(!alerts(&e).contains("farming"), "{}", alerts(&e));
        }
    }

    /// A leg set to never expire (100 years) on a market that closed: the
    /// market answers empty, and the alert doesn't claim the leg farms.
    #[tokio::test]
    async fn a_never_expiring_leg_on_a_closed_market_is_not_said_to_farm() {
        let mut never = on("a", A);
        never.expires_at = Utc::now() + chrono::Duration::days(36_500);
        let e = env(vec![never]);
        let mut w = watcher(&e).await;
        hear(&mut w, &e, A, &[Out, Out]).await;
        assert_eq!(told(&e), 1);
        let text = alerts(&e);
        assert!(text.contains("no longer pays rewards on this market (it may have closed)."), "{text}");
        assert!(text.contains("The leg stays active until you pause or remove it."), "{text}");
        assert!(!text.contains("farming"), "{text}");
    }

    /// Paused legs are watched too: when every leg on the market is paused,
    /// the alert says so instead of "stays active".
    #[tokio::test]
    async fn a_market_whose_legs_are_all_paused_is_still_told() {
        let e = env(vec![paused(on("a", A))]);
        let mut w = watcher(&e).await;
        hear(&mut w, &e, A, &[Out, Out]).await;
        assert_eq!(told(&e), 1);
        assert!(alerts(&e).contains("The leg is paused."), "{}", alerts(&e));
    }

    /// A market whose legs have all expired has stopped farming: nothing is
    /// told, whatever it answers.
    #[tokio::test]
    async fn a_market_whose_legs_have_all_expired_is_not_told() {
        let e = env(vec![expired(on("a", A)), expired(paused(on("b", A)))]);
        let mut w = watcher(&e).await;
        hear(&mut w, &e, A, &[Out, Out, Out]).await;
        assert_eq!(told(&e), 0);
    }

    #[tokio::test]
    async fn a_market_no_leg_farms_any_more_is_not_told() {
        let e = env(vec![on("a", A)]);
        let mut w = watcher(&e).await;
        hear(&mut w, &e, A, &[Out]).await;
        e.state.write().await.configs.clear();
        hear(&mut w, &e, A, &[Out]).await;
        assert_eq!(told(&e), 0);
    }

    /// A market no leg farms is forgotten: added again later, still out of the
    /// program, it is told again (once).
    #[tokio::test]
    async fn a_market_removed_and_added_again_is_told_again() {
        let e = env(vec![on("a", A)]);
        let mut w = watcher(&e).await;
        hear(&mut w, &e, A, &[Out, Out]).await;
        w.keep_only(&BTreeSet::new()).await;
        let mut restarted = watcher(&e).await;
        restarted.keep_only(&BTreeSet::from([A.to_string()])).await;
        hear(&mut restarted, &e, A, &[Out, Out]).await;
        assert_eq!(told(&e), 2);
    }

    #[tokio::test]
    async fn the_markets_told_are_saved_sorted_and_load_back() {
        let e = env(vec![on("a", A), on("b", B)]);
        let mut w = watcher(&e).await;
        hear(&mut w, &e, B, &[Out, Out]).await;
        hear(&mut w, &e, A, &[Out, Out]).await;
        let saved = std::fs::read_to_string(file(&e)).unwrap();
        assert_eq!(saved, format!("[\n  \"{A}\",\n  \"{B}\"\n]\n"));
        assert_eq!(watcher(&e).await.told, BTreeSet::from([A.to_string(), B.to_string()]));
    }

    /// Before this feature there is no file: nothing has been told, and
    /// markets.json is not touched (no field was added to a leg).
    #[tokio::test]
    async fn no_file_is_nothing_told_and_an_unreadable_one_too() {
        let e = env(vec![on("a", A)]);
        assert!(watcher(&e).await.told.is_empty());
        std::fs::write(file(&e), "not json").unwrap();
        assert!(watcher(&e).await.told.is_empty());
        let before = std::fs::read_to_string(e.dir.join("markets.json")).unwrap();
        let mut w = watcher(&e).await;
        hear(&mut w, &e, A, &[Out, Out]).await;
        assert_eq!(std::fs::read_to_string(e.dir.join("markets.json")).unwrap(), before);
    }

    /// Paused legs count; a market whose legs have all expired doesn't, until
    /// one is extended.
    #[test]
    fn each_farmed_market_once_in_lowercase_paused_included_expired_and_bad_ids_skipped() {
        const C: &str = "0x00000000000000000000000000000000000000000000000000000000000000cc";
        let configs = [
            on("a", A),
            on("a2", &A.to_uppercase().replacen("0X", "0x", 1)),
            paused(on("b", B)),
            expired(on("c", C)),
            on("x", "0xnope"),
        ];
        assert_eq!(farmed(&configs, Utc::now()), BTreeSet::from([A.to_string(), B.to_string()]));
        let extended = [on("c", C), expired(on("c2", C))];
        assert_eq!(farmed(&extended, Utc::now()), BTreeSet::from([C.to_string()]));
    }

    // ── The loop, on a paused clock ─────────────────────────────────────────

    /// Answers each read of a market in `fixed` with its answer, and the
    /// others with the next of a script (the last one for ever after);
    /// reports each read: the market and when.
    struct Scripted {
        script: Mutex<Vec<Answer>>,
        fixed: HashMap<String, Answer>,
        reads: mpsc::UnboundedSender<(String, Instant)>,
        gate: Arc<Notify>,
    }
    #[derive(Clone, Copy)]
    enum Answer {
        Is(Program),
        Fails,
        Hangs,
        /// Out, once the gate opens.
        OutAfterGate,
    }
    impl ProgramSource for Scripted {
        async fn program(&self, condition_id: &str) -> Result<Program> {
            let _ = self.reads.send((condition_id.to_string(), Instant::now()));
            let answer = match self.fixed.get(condition_id) {
                Some(a) => *a,
                None => {
                    let mut script = self.script.lock().unwrap();
                    if script.len() > 1 {
                        script.remove(0)
                    } else {
                        script[0]
                    }
                }
            };
            match answer {
                Answer::Is(p) => Ok(p),
                Answer::Fails => Err(eyre!("429 Too Many Requests")),
                Answer::Hangs => std::future::pending().await,
                Answer::OutAfterGate => {
                    self.gate.notified().await;
                    Ok(Out)
                }
            }
        }
    }

    struct Running {
        reads: mpsc::UnboundedReceiver<(String, Instant)>,
        stop: watch::Sender<bool>,
        task: tokio::task::JoinHandle<()>,
        gate: Arc<Notify>,
    }
    fn start(e: &Env, alerter: Arc<Alerter>, script: Vec<Answer>, fixed: &[(&str, Answer)]) -> Running {
        let (tx, reads) = mpsc::unbounded_channel();
        let gate = Arc::new(Notify::new());
        let fixed = fixed.iter().map(|(m, a)| (m.to_string(), *a)).collect();
        let source = Arc::new(Scripted { script: Mutex::new(script), fixed, reads: tx, gate: Arc::clone(&gate) });
        let (stop, stop_rx) = watch::channel(false);
        let task = tokio::spawn(watch_loop(Arc::clone(&e.state), alerter, source, file(e), stop_rx));
        Running { reads, stop, task, gate }
    }
    impl Running {
        async fn next(&mut self, n: usize) -> Vec<(String, Instant)> {
            let mut reads = Vec::new();
            while reads.len() < n {
                reads.push(self.reads.recv().await.unwrap());
            }
            reads
        }
        async fn stop(self) {
            self.stop.send(true).unwrap();
            self.task.await.unwrap();
        }
    }

    /// Runs the loop on `e` with `script` until `n` reads were made; returns
    /// them. The loop is stopped after.
    async fn run(e: &Env, script: Vec<Answer>, n: usize) -> Vec<(String, Instant)> {
        let mut running = start(e, Arc::clone(&e.alerter), script, &[]);
        let reads = running.next(n).await;
        running.stop().await;
        reads
    }
    fn gaps(reads: &[(String, Instant)]) -> Vec<Duration> {
        reads.windows(2).map(|w| w[1].1 - w[0].1).collect()
    }
    /// No market is read twice within a round.
    fn assert_each_market_once_a_round(reads: &[(String, Instant)]) {
        let mut last: HashMap<&str, Instant> = HashMap::new();
        for (m, at) in reads {
            if let Some(before) = last.insert(m, *at) {
                assert!(*at - before >= ROUND_EVERY, "{m} read {:?} after its last read", *at - before);
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn each_market_is_read_once_a_round_spread_over_it() {
        let e = env(vec![on("a", A), on("a2", A), on("b", B)]);
        let reads = run(&e, vec![Answer::Is(In)], 6).await;
        let markets: Vec<&str> = reads.iter().map(|(m, _)| m.as_str()).collect();
        assert_eq!(markets, [A, B, A, B, A, B], "one read per market, not per leg");
        assert!(gaps(&reads).iter().all(|g| *g == ROUND_EVERY / 2), "{:?}", gaps(&reads));
    }

    #[tokio::test(start_paused = true)]
    async fn many_markets_are_still_read_no_closer_than_the_least_gap() {
        let legs: Vec<MarketConfig> = (0..1000).map(|i| on(&format!("l{i}"), &format!("0x{i:064x}"))).collect();
        let e = env(legs);
        let reads = run(&e, vec![Answer::Is(In)], 5).await;
        assert!(gaps(&reads).iter().all(|g| *g == MIN_GAP), "{:?}", gaps(&reads));
    }

    /// Markets added during a round are read in turn: the one already read
    /// is not read again before its round is up.
    #[tokio::test(start_paused = true)]
    async fn markets_added_mid_round_never_bring_a_read_forward() {
        let e = env(vec![on("a", A)]);
        let mut running = start(&e, Arc::clone(&e.alerter), vec![Answer::Is(In)], &[]);
        let mut reads = running.next(1).await;
        let more: Vec<MarketConfig> = (1..60).map(|i| on(&format!("l{i}"), &format!("0x{:064x}", i + 0x100))).collect();
        e.state.write().await.configs.extend(more);
        reads.extend(running.next(130).await);
        running.stop().await;
        assert_each_market_once_a_round(&reads);
        assert!(gaps(&reads).iter().all(|g| *g >= ROUND_EVERY / 60), "{:?}", gaps(&reads));
    }

    /// A failure lengthens the wait, never shortens it: one market failing
    /// is still read at most once a round, backing off past it.
    #[tokio::test(start_paused = true)]
    async fn failures_back_off_doubling_and_never_read_sooner_than_the_round() {
        let e = env(vec![on("a", A)]);
        let fails = vec![Answer::Fails; 7];
        let reads = run(&e, [fails, vec![Answer::Is(In)]].concat(), 10).await;
        let m = |s: u64| Duration::from_secs(s * 60);
        assert_eq!(gaps(&reads), [m(10), m(10), m(10), m(10), m(16), m(30), m(30), m(10), m(10)]);
    }

    /// Market A answers empty and B fails: B's backoff never brings A's
    /// reads closer than a round, and A is told once.
    #[tokio::test(start_paused = true)]
    async fn one_market_failing_never_hurries_the_others() {
        let e = env(vec![on("a", A), on("b", B)]);
        let mut running = start(&e, Arc::clone(&e.alerter), vec![Answer::Is(Out)], &[(B, Answer::Fails)]);
        let reads = running.next(12).await;
        running.stop().await;
        assert_each_market_once_a_round(&reads);
        assert!(gaps(&reads).iter().all(|g| *g >= ROUND_EVERY / 2), "{:?}", gaps(&reads));
        assert_eq!(told(&e), 1);
    }

    /// Failed reads, 429s and reads past their time limit never tell, and a
    /// read that never answers doesn't stop the watch.
    #[tokio::test(start_paused = true)]
    async fn outages_rate_limits_and_timeouts_never_tell() {
        let e = env(vec![on("a", A)]);
        let script = vec![Answer::Is(Out), Answer::Fails, Answer::Hangs, Answer::Fails, Answer::Hangs];
        let reads = run(&e, script, 6).await;
        assert_eq!(told(&e), 0);
        let after_a_hang = ROUND_EVERY + FETCH_LIMIT;
        assert_eq!(gaps(&reads), [ROUND_EVERY, ROUND_EVERY, after_a_hang, ROUND_EVERY, after_a_hang]);
    }

    /// The loop resets the count on a failure: empty, failed, empty, In
    /// never tells.
    #[tokio::test(start_paused = true)]
    async fn the_loop_never_tells_empties_with_a_failure_between() {
        let e = env(vec![on("a", A)]);
        let script = vec![Answer::Is(Out), Answer::Fails, Answer::Is(Out), Answer::Is(In)];
        run(&e, script, 5).await;
        assert_eq!(told(&e), 0);
    }

    /// Told once, and a restart (a fresh alerter, no duplicate filter) still
    /// tells nothing more.
    #[tokio::test(start_paused = true)]
    async fn the_loop_tells_a_market_that_left_once() {
        let e = env(vec![on("a", A)]);
        run(&e, vec![Answer::Is(In), Answer::Is(Out)], 6).await;
        assert_eq!(told(&e), 1);
        let mut restarted = start(&e, fresh_alerter(&e), vec![Answer::Is(Out)], &[]);
        restarted.next(4).await;
        restarted.stop().await;
        assert_eq!(told(&e), 1);
    }

    /// The loop doesn't read a market whose legs have all expired.
    #[tokio::test(start_paused = true)]
    async fn a_closed_market_with_expired_legs_is_not_read() {
        let e = env(vec![expired(on("a", A)), on("b", B)]);
        let reads = run(&e, vec![Answer::Is(Out)], 4).await;
        assert!(reads.iter().all(|(m, _)| m == B), "{reads:?}");
    }

    /// A stop that comes while a read is in flight ends the watch: the answer
    /// arriving after it tells nothing and saves nothing.
    #[tokio::test(start_paused = true)]
    async fn a_stop_during_a_read_tells_and_saves_nothing() {
        let e = env(vec![on("a", A)]);
        let mut running = start(&e, Arc::clone(&e.alerter), vec![Answer::Is(Out), Answer::OutAfterGate], &[]);
        running.next(2).await;
        running.stop.send(true).unwrap();
        running.gate.notify_one();
        tokio::time::timeout(Duration::from_secs(1), running.task).await.unwrap().unwrap();
        assert_eq!(told(&e), 0);
        assert!(!file(&e).exists());
    }

    #[tokio::test(start_paused = true)]
    async fn with_no_legs_nothing_is_read_and_the_stop_is_heard() {
        let e = env(vec![]);
        let mut running = start(&e, Arc::clone(&e.alerter), vec![Answer::Is(In)], &[]);
        tokio::time::sleep(ROUND_EVERY * 5).await;
        running.stop.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(1), running.task).await.unwrap().unwrap();
        assert!(running.reads.try_recv().is_err());
    }

    /// The market chosen next loses its last leg while the loop waits to read
    /// it: it is not read.
    #[tokio::test(start_paused = true)]
    async fn a_market_whose_last_leg_expires_during_the_wait_is_not_read() {
        let e = env(vec![on("a", A), on("b", B)]);
        let mut running = start(&e, Arc::clone(&e.alerter), vec![Answer::Is(In)], &[]);
        let first = running.next(1).await;
        assert_eq!(first[0].0, A);
        // The loop has chosen B and waits for its turn.
        let b = e.state.read().await.configs.iter().position(|c| c.condition_id == B).unwrap();
        e.state.write().await.configs[b].expires_at = Utc::now() - chrono::Duration::seconds(1);
        let reads = running.next(3).await;
        running.stop().await;
        assert!(reads.iter().all(|(m, _)| m == A), "{reads:?}");
    }

    /// A removed then re-added market keeps its last read: re-adding it
    /// within its round doesn't bring its next read forward.
    #[tokio::test(start_paused = true)]
    async fn removing_and_re_adding_a_market_never_brings_its_read_forward() {
        const C: &str = "0x00000000000000000000000000000000000000000000000000000000000000cc";
        const D: &str = "0x00000000000000000000000000000000000000000000000000000000000000dd";
        let e = env(vec![on("a", A), on("b", B), on("c", C), on("d", D)]);
        let mut running = start(&e, Arc::clone(&e.alerter), vec![Answer::Is(In)], &[]);
        let mut reads = running.next(1).await;
        assert_eq!(reads[0].0, A);
        let a = e.state.write().await.configs.remove(0);
        reads.extend(running.next(1).await);
        e.state.write().await.configs.push(a);
        reads.extend(running.next(8).await);
        running.stop().await;
        assert!(reads.iter().filter(|(m, _)| m == A).count() >= 2, "{reads:?}");
        assert_each_market_once_a_round(&reads);
    }

    /// The answer wins over the stop, and the stop comes while the alert is
    /// being decided (the state lock is held meanwhile): nothing is told or saved.
    #[tokio::test(start_paused = true)]
    async fn a_stop_after_the_answer_but_before_the_alert_tells_and_saves_nothing() {
        let e = env(vec![on("a", A)]);
        let mut running = start(&e, Arc::clone(&e.alerter), vec![Answer::Is(Out), Answer::OutAfterGate], &[]);
        running.next(2).await;
        let held = e.state.write().await;
        running.gate.notify_one();
        // The loop takes the answer, then waits for the state lock to decide.
        tokio::time::sleep(Duration::from_millis(1)).await;
        running.stop.send(true).unwrap();
        drop(held);
        tokio::time::timeout(Duration::from_secs(1), running.task).await.unwrap().unwrap();
        assert_eq!(told(&e), 0);
        assert!(!file(&e).exists());
    }
}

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
//! a 429 or a read past its time limit says nothing about the program. The
//! alert goes out once per departure; the markets told are saved beside
//! markets.json, so a restart doesn't tell them again, and a market seen
//! back in the program is told again if it leaves again. Nothing is paused
//! or changed: the owner decides (alert only, by the owner's choice).

use crate::engine::alerts::{Alerter, LegAlert};
use crate::engine::ws_manager::AppState;
use crate::engine::zone_data::is_condition_id;
use crate::types::{AlertKind, AlertLevel, MarketConfig};
use eyre::{eyre, Result};
use serde::Deserialize;
use std::collections::{BTreeSet, HashMap};
use std::future::Future;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{watch, RwLock};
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
    pub(crate) async fn heard(&mut self, state: &RwLock<AppState>, alerter: &Alerter, cid: &str, program: Program) {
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
                let Some((leg, detail)) = describe(&state.read().await.configs, cid) else {
                    return;
                };
                leg.headed(alerter, AlertLevel::Warn, AlertKind::Expired, TITLE, detail);
                self.told.insert(cid.to_string());
                self.save().await;
            }
        }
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

/// The alert about market `cid` leaving the program: about its first leg,
/// saying what its legs still do. `None` when no leg farms it.
fn describe(configs: &[MarketConfig], cid: &str) -> Option<(LegAlert, String)> {
    let legs: Vec<&MarketConfig> = configs.iter().filter(|c| c.condition_id.eq_ignore_ascii_case(cid)).collect();
    let first = legs.first()?;
    let farming = legs.iter().filter(|c| !c.paused).count();
    let what = match (farming, legs.len()) {
        (0, 1) => "The leg is paused.".to_string(),
        (0, n) => format!("Its {n} legs are paused."),
        (1, 1) => "The leg keeps farming until you pause or remove it.".to_string(),
        (f, n) if f == n => format!("Its {n} legs keep farming until you pause or remove them."),
        (1, n) => format!("1 of its {n} legs keeps farming until you pause or remove it."),
        (f, n) => format!("{f} of its {n} legs keep farming until you pause or remove them."),
    };
    Some((LegAlert::from(*first), format!("Polymarket no longer pays rewards on this market. {what}")))
}

/// The distinct condition ids the legs farm, lowercase. Paused and expired
/// legs count: their market's program matters once they are resumed or
/// extended. An id that isn't a condition id is never read.
fn farmed(configs: &[MarketConfig]) -> BTreeSet<String> {
    configs.iter().map(|c| c.condition_id.to_ascii_lowercase()).filter(|cid| is_condition_id(cid)).collect()
}

/// Start watching the farmed markets' reward programs until `stop`.
pub fn spawn(state: Arc<RwLock<AppState>>, alerter: Arc<Alerter>, stop: watch::Receiver<bool>) {
    match PublicRewards::new() {
        Ok(source) => {
            tokio::spawn(watch_loop(state, alerter, Arc::new(source), stop));
        }
        Err(e) => error!("Can't watch the reward programs (HTTP client): {e}"),
    }
}

/// Reads each farmed market in turn, one read every [`ROUND_EVERY`] / the
/// number of markets (at least [`MIN_GAP`] apart), after a failure every
/// backoff. The stop is seen during every wait; no lock is held across an await.
async fn watch_loop<S: ProgramSource>(
    state: Arc<RwLock<AppState>>,
    alerter: Arc<Alerter>,
    source: Arc<S>,
    mut stop: watch::Receiver<bool>,
) {
    let markets_file = state.read().await.markets_file.clone();
    let mut watcher = Watcher::load(crate::storage::rewards_ended_file(&markets_file)).await;
    let mut backoff: Option<Duration> = None;
    loop {
        let markets = farmed(&state.read().await.configs);
        watcher.keep_only(&markets).await;
        if markets.is_empty() {
            if stopped(&mut stop, ROUND_EVERY).await {
                return;
            }
            continue;
        }
        let pace = (ROUND_EVERY / u32::try_from(markets.len()).unwrap_or(u32::MAX)).max(MIN_GAP);
        for cid in &markets {
            if stopped(&mut stop, backoff.unwrap_or(pace)).await {
                return;
            }
            let answer = tokio::time::timeout(FETCH_LIMIT, source.program(cid))
                .await
                .unwrap_or_else(|_| Err(eyre!("no answer within {}s", FETCH_LIMIT.as_secs())));
            match answer {
                Ok(program) => {
                    backoff = None;
                    watcher.heard(&state, &alerter, cid, program).await;
                }
                Err(e) => {
                    let wait = backoff.map_or(BACKOFF_START, |b| (b * 2).min(BACKOFF_MAX));
                    warn!("Reward programs: can't read {cid} ({e:#}); next read in {}s", wait.as_secs());
                    backoff = Some(wait);
                }
            }
        }
    }
}

/// Wait `wait`, or less if the stop comes first: then `true`.
async fn stopped(stop: &mut watch::Receiver<bool>, wait: Duration) -> bool {
    let sleep = tokio::time::sleep(wait);
    tokio::pin!(sleep);
    loop {
        tokio::select! {
            () = &mut sleep => return *stop.borrow(),
            changed = stop.changed() => {
                if changed.is_err() || *stop.borrow() {
                    return true;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::test_support::{alerts, env, leg, Env};
    use std::sync::Mutex;
    use tokio::sync::mpsc;
    use tokio::time::Instant;

    const A: &str = "0x00000000000000000000000000000000000000000000000000000000000000aa";
    const B: &str = "0x00000000000000000000000000000000000000000000000000000000000000bb";

    fn on(id: &str, cid: &str) -> MarketConfig {
        MarketConfig {
            condition_id: cid.into(),
            label: format!("leg {id}"),
            ..leg(id, rust_decimal_macros::dec!(0.01))
        }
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
    async fn hear(w: &mut Watcher, e: &Env, cid: &str, answers: &[Program]) {
        hear_with(w, e, &e.alerter, cid, answers).await;
    }
    async fn hear_with(w: &mut Watcher, e: &Env, alerter: &Alerter, cid: &str, answers: &[Program]) {
        for p in answers {
            w.heard(&e.state, alerter, cid, *p).await;
        }
    }
    /// The alerter of a restarted bot, writing `e`'s alerts.json: a new
    /// process, so the alerter's short duplicate filter starts empty.
    fn restarted_alerter(e: &Env) -> Alerter {
        Alerter::new(&e.dir.join("alerts.json"), tokio::sync::broadcast::channel(8).0)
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
            "Rewards ended · leg a\nPolymarket no longer pays rewards on this market. \
             The leg keeps farming until you pause or remove it."
        );
    }

    #[tokio::test]
    async fn an_answer_in_the_program_between_two_empties_starts_the_count_again() {
        let e = env(vec![on("a", A)]);
        let mut w = watcher(&e).await;
        hear(&mut w, &e, A, &[Out, In, Out, In, Out]).await;
        assert_eq!(told(&e), 0);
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
        hear_with(&mut restarted, &e, &restarted_alerter(&e), A, &[Out, Out]).await;
        assert_eq!(told(&e), 2);
    }

    #[tokio::test]
    async fn several_legs_on_one_market_get_one_alert_naming_them() {
        let mut paused = on("c", A);
        paused.paused = true;
        let e = env(vec![on("a", A), on("b", A), paused, on("d", B)]);
        let mut w = watcher(&e).await;
        hear(&mut w, &e, A, &[Out, Out]).await;
        assert_eq!(told(&e), 1);
        assert!(alerts(&e).contains("2 of its 3 legs keep farming until you pause or remove them."), "{}", alerts(&e));
    }

    /// Paused legs are watched too: when every leg on the market is paused,
    /// the alert says so instead of "keeps farming".
    #[tokio::test]
    async fn a_market_whose_legs_are_all_paused_is_still_told() {
        let mut a = on("a", A);
        a.paused = true;
        let e = env(vec![a]);
        let mut w = watcher(&e).await;
        hear(&mut w, &e, A, &[Out, Out]).await;
        assert_eq!(told(&e), 1);
        assert!(alerts(&e).contains("The leg is paused."), "{}", alerts(&e));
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
        hear_with(&mut restarted, &e, &restarted_alerter(&e), A, &[Out, Out]).await;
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

    #[test]
    fn each_farmed_market_once_in_lowercase_paused_included_bad_ids_skipped() {
        let mut paused = on("b", B);
        paused.paused = true;
        let configs = [on("a", A), on("a2", &A.to_uppercase().replacen("0X", "0x", 1)), paused, on("x", "0xnope")];
        assert_eq!(farmed(&configs), BTreeSet::from([A.to_string(), B.to_string()]));
    }

    // ── The loop, on a paused clock ─────────────────────────────────────────

    /// Answers each read with the next of a script (the last one for ever
    /// after), and reports each read: the market and when.
    struct Scripted {
        script: Mutex<Vec<Answer>>,
        reads: mpsc::UnboundedSender<(String, Instant)>,
    }
    #[derive(Clone, Copy)]
    enum Answer {
        Is(Program),
        Fails,
        Hangs,
    }
    impl ProgramSource for Scripted {
        async fn program(&self, condition_id: &str) -> Result<Program> {
            let _ = self.reads.send((condition_id.to_string(), Instant::now()));
            let answer = {
                let mut script = self.script.lock().unwrap();
                if script.len() > 1 {
                    script.remove(0)
                } else {
                    script[0]
                }
            };
            match answer {
                Answer::Is(p) => Ok(p),
                Answer::Fails => Err(eyre!("429 Too Many Requests")),
                Answer::Hangs => std::future::pending().await,
            }
        }
    }

    /// Runs the loop on `e` with `script` until `n` reads were made; returns
    /// them. The loop is stopped after.
    async fn run(e: &Env, script: Vec<Answer>, n: usize) -> Vec<(String, Instant)> {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let source = Arc::new(Scripted { script: Mutex::new(script), reads: tx });
        let (stop_tx, stop) = watch::channel(false);
        let task = tokio::spawn(watch_loop(Arc::clone(&e.state), Arc::clone(&e.alerter), source, stop));
        let mut reads = Vec::new();
        while reads.len() < n {
            reads.push(rx.recv().await.unwrap());
        }
        stop_tx.send(true).unwrap();
        task.await.unwrap();
        reads
    }
    fn gaps(reads: &[(String, Instant)]) -> Vec<Duration> {
        reads.windows(2).map(|w| w[1].1 - w[0].1).collect()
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

    #[tokio::test(start_paused = true)]
    async fn failures_back_off_doubling_and_a_good_read_resumes_the_pace() {
        let e = env(vec![on("a", A)]);
        let fails = vec![Answer::Fails; 7];
        let reads = run(&e, [fails, vec![Answer::Is(In)]].concat(), 10).await;
        let m = |s: u64| Duration::from_secs(s * 60);
        assert_eq!(gaps(&reads), [m(1), m(2), m(4), m(8), m(16), m(30), m(30), ROUND_EVERY, ROUND_EVERY]);
    }

    /// Failed reads, 429s and reads past their time limit never tell, and a
    /// read that never answers doesn't stop the watch.
    #[tokio::test(start_paused = true)]
    async fn outages_rate_limits_and_timeouts_never_tell() {
        let e = env(vec![on("a", A)]);
        let script = vec![Answer::Is(Out), Answer::Fails, Answer::Hangs, Answer::Fails, Answer::Hangs];
        let reads = run(&e, script, 6).await;
        assert_eq!(told(&e), 0);
        assert_eq!(gaps(&reads)[1], BACKOFF_START, "{:?}", gaps(&reads));
        assert_eq!(gaps(&reads)[2], FETCH_LIMIT + BACKOFF_START * 2, "a hung read is cut at its limit, then backs off");
    }

    #[tokio::test(start_paused = true)]
    async fn the_loop_tells_a_market_that_left_once() {
        let e = env(vec![on("a", A)]);
        run(&e, vec![Answer::Is(In), Answer::Is(Out)], 6).await;
        assert_eq!(told(&e), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn with_no_legs_nothing_is_read_and_the_stop_is_heard() {
        let e = env(vec![]);
        let (tx, mut rx) = mpsc::unbounded_channel();
        let source = Arc::new(Scripted { script: Mutex::new(vec![Answer::Is(In)]), reads: tx });
        let (stop_tx, stop) = watch::channel(false);
        let task = tokio::spawn(watch_loop(Arc::clone(&e.state), Arc::clone(&e.alerter), source, stop));
        tokio::time::sleep(ROUND_EVERY * 5).await;
        stop_tx.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(1), task).await.unwrap().unwrap();
        assert!(rx.try_recv().is_err());
    }
}

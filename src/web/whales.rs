//! The "Whales" filter on the Farms page: the legs on whose side one other
//! holder is worth more than the leg's Min depth. It only informs: nothing
//! here reaches the engine or the disk.
//!
//! Holder lists come from Polymarket's public Data API, asked for in the
//! background while the Farms table is being drawn ([`known_holders`]). A leg
//! whose holders or book aren't known is [`WhaleCheck::Unknown`], never "no".

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use futures_util::StreamExt as _;
use rust_decimal::Decimal;
use tokio::time::Instant;

use crate::cache::TtlCache;
use crate::rewards::market_data;
use crate::rewards::market_flow::{self, TokenHoldings, HOLDER_MARKETS_PER_REQUEST};

use super::dashboard::{depth_amounts, usd, usd_unrounded, LegRow, MarketRow};
use super::state::WebState;

/// Once an answer is this old, every farm is asked about again.
pub(super) const FRESH_FOR: Duration = Duration::from_secs(5 * 60);
/// An answer this old no longer stands for the holders now.
const SHOWN_FOR: Duration = Duration::from_secs(20 * 60);
/// A farm whose request failed isn't asked about again sooner than this.
const RETRY_AFTER: Duration = Duration::from_secs(60);
/// Requests of one job at a time.
const IN_FLIGHT: usize = 4;

/// Whether a leg has a whale: the biggest other holder of its outcome, valued
/// at the best bid, is worth more than its Min depth.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WhaleCheck {
    Yes(Whale),
    No,
    Unknown(Missing),
}

/// Why a leg's check has no answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Missing {
    /// Its holders haven't been answered for yet.
    Asking,
    /// The last request for its holders failed.
    Failed,
    /// Its holders aren't what is missing: it has no order book yet, or a
    /// market id that can't be asked about.
    Other,
}

/// How a leg's whale is shown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Whale {
    /// The holder's shares at the best bid: "$122.5k".
    pub worth: String,
    /// Hover text with the whole comparison.
    pub title: String,
}

impl WhaleCheck {
    pub fn whale(&self) -> Option<&Whale> {
        match self {
            Self::Yes(whale) => Some(whale),
            Self::No | Self::Unknown(_) => None,
        }
    }

    pub fn is_unknown(&self) -> bool {
        matches!(self, Self::Unknown(_))
    }
}

/// What is known about one farm's holders.
#[derive(Clone)]
pub struct FarmHolders {
    /// The last good reply, which covers its whole batch, and when it came.
    answer: Option<(Arc<TokenHoldings>, Instant)>,
    /// When the last request for it ended, and whether it failed.
    asked: Instant,
    failed: bool,
}

impl FarmHolders {
    /// The answer, while it is young enough to show.
    fn shown(&self) -> Option<&TokenHoldings> {
        self.answer.as_ref().filter(|(_, at)| at.elapsed() < SHOWN_FOR).map(|(held, _)| held.as_ref())
    }
}

/// Farms by lower-case condition id.
pub type Known = Arc<HashMap<String, FarmHolders>>;

/// Cache key of the one entry with every farm's holders.
const KNOWN: &str = "known";
/// Cache key of the one background job that writes [`KNOWN`]: never stored, so
/// a job starts whenever one is due and none is running (as
/// `dashboard::scoring_verdicts` does).
const LOOKUP: &str = "lookup";

/// Mark the legs of `rows` that have a whale, for the Farms table, and have
/// Polymarket asked for the holders that are due. Never waits for an answer.
pub(super) fn with_whales(state: &WebState, mut rows: Vec<MarketRow>) -> Vec<MarketRow> {
    let known = known_holders(&state.caches.holders, farms_to_ask(&rows), |ids| async move {
        market_flow::holders_by_token(&ids).await
    });
    mark(&mut rows, &known, state.wallet_address().as_deref());
    rows
}

/// The farms with a leg that can have a whale, each once.
fn farms_to_ask(rows: &[MarketRow]) -> Vec<String> {
    let mut seen = HashSet::new();
    rows.iter()
        .filter(|r| r.legs.iter().any(|leg| leg.min_depth_usd > Decimal::ZERO))
        .filter(|r| market_flow::valid_condition_id(&r.condition_id))
        .map(|r| r.condition_id.to_ascii_lowercase())
        .filter(|cid| seen.insert(cid.clone()))
        .collect()
}

/// The farms to ask about now: new ones, failed ones after a pause, and every
/// other one once any of them has an old answer.
fn due(farms: &[String], known: &Known) -> Vec<String> {
    let is_old = |f: &FarmHolders| !f.failed && f.asked.elapsed() >= FRESH_FOR;
    let recheck = farms.iter().filter_map(|cid| known.get(cid)).any(is_old);
    let is_due = |cid: &&String| match known.get(*cid) {
        None => true,
        Some(f) if f.failed => f.asked.elapsed() >= RETRY_AFTER,
        Some(_) => recheck,
    };
    farms.iter().filter(is_due).cloned().collect()
}

/// What is known about the holders of `farms`, at once. What is due is looked
/// up in the background, one job at a time, a batch of markets per `lookup`.
fn known_holders<F, Fut>(cache: &Arc<TtlCache<Known>>, farms: Vec<String>, lookup: F) -> Known
where
    F: Fn(Vec<String>) -> Fut + Send + 'static,
    Fut: Future<Output = eyre::Result<TokenHoldings>> + Send + 'static,
{
    let known = cache.peek(KNOWN).map(|(k, _)| k).unwrap_or_default();
    let all_farmed = farms.iter().filter(|cid| known.contains_key(*cid)).count() == known.len();
    if due(&farms, &known).is_empty() && all_farmed {
        return known;
    }
    let store = Arc::clone(cache);
    cache.get_swr(LOOKUP, move || async move {
        // Only this job writes KNOWN. Read again: a job may have ended since.
        let known = store.peek(KNOWN).map(|(k, _)| k).unwrap_or_default();
        let requests: Vec<_> = due(&farms, &known)
            .chunks(HOLDER_MARKETS_PER_REQUEST)
            .map(|batch| {
                let (batch, reply) = (batch.to_vec(), lookup(batch.to_vec()));
                async move {
                    let reply = reply.await;
                    (batch, reply, Instant::now())
                }
            })
            .collect();
        let replies: Vec<_> = futures_util::stream::iter(requests).buffer_unordered(IN_FLIGHT).collect().await;
        let mut next: HashMap<String, FarmHolders> =
            farms.iter().filter_map(|cid| Some((cid.clone(), known.get(cid)?.clone()))).collect();
        for (batch, reply, asked) in replies {
            let answer = match reply {
                Ok(held) => Some((Arc::new(held), asked)),
                Err(e) => {
                    tracing::debug!("holders of {} farms unavailable: {e:#}", batch.len());
                    None
                }
            };
            for cid in batch {
                let failed = answer.is_none();
                // A failed request says nothing new: the last answer stays.
                let answer = answer.clone().or_else(|| next.get(&cid)?.answer.clone());
                next.insert(cid, FarmHolders { answer, asked, failed });
            }
        }
        store.put(KNOWN, Arc::new(next));
        Err::<Known, ()>(())
    });
    known
}

/// Check every leg of `rows` against the setting and the book it was drawn
/// with, so a row and its warning are never from two moments.
fn mark(rows: &mut [MarketRow], known: &Known, own: Option<&str>) {
    for row in rows {
        for leg in &mut row.legs {
            leg.whale = check(&row.condition_id, leg, known, own);
        }
    }
}

/// A wallet's hex digits: ours may be saved without the 0x.
fn digits(wallet: &str) -> &str {
    wallet.strip_prefix("0x").or_else(|| wallet.strip_prefix("0X")).unwrap_or(wallet)
}

/// Whether a leg of market `condition_id` has a whale, by what is `known` of
/// the market's holders. `own` is our wallet: what it holds doesn't count.
fn check(condition_id: &str, leg: &LegRow, known: &Known, own: Option<&str>) -> WhaleCheck {
    let min_depth = leg.min_depth_usd;
    if min_depth <= Decimal::ZERO {
        return WhaleCheck::No;
    }
    if !market_flow::valid_condition_id(condition_id) {
        return WhaleCheck::Unknown(Missing::Other);
    }
    let farm = known.get(&condition_id.to_ascii_lowercase());
    let Some(held) = farm.and_then(FarmHolders::shown) else {
        let failed = farm.is_some_and(|f| f.failed);
        return WhaleCheck::Unknown(if failed { Missing::Failed } else { Missing::Asking });
    };
    let Some((best_bid, _)) = leg.top else { return WhaleCheck::Unknown(Missing::Other) };
    let others = held
        .get(&leg.token_id)
        .into_iter()
        .flatten()
        .filter(|h| !own.is_some_and(|own| digits(own).eq_ignore_ascii_case(digits(&h.wallet))));
    let (Some(bid), Some(shares)) = (best_bid, others.map(|h| h.shares).max()) else { return WhaleCheck::No };
    // Too large to compute is no answer.
    let Some(worth) = shares.checked_mul(bid) else { return WhaleCheck::Unknown(Missing::Other) };
    if worth <= min_depth {
        return WhaleCheck::No;
    }
    let count = market_data::fmt_shares(shares);
    let (is_worth, setting) = match depth_amounts(worth, min_depth) {
        (a, b) if a == b => (usd_unrounded(worth, true), usd_unrounded(min_depth, true)),
        amounts => amounts,
    };
    WhaleCheck::Yes(Whale {
        worth: usd(worth),
        title: format!(
            "Biggest {} holder: {} shares x {}¢ = {is_worth}. Your Min depth: {setting}.",
            leg.side_label,
            count.strip_suffix(".00").unwrap_or(&count),
            market_data::exact_cents(bid, leg.tick_size),
        ),
    })
}

/// How many farms have a whale, for the filter's button: "–" instead of a 0
/// while some farm isn't known.
pub(super) fn count(rows: &[MarketRow]) -> String {
    let farms = |is: fn(&WhaleCheck) -> bool| rows.iter().filter(|r| r.legs.iter().any(|leg| is(&leg.whale))).count();
    match farms(|w| w.whale().is_some()) {
        0 if farms(WhaleCheck::is_unknown) > 0 => "–".to_string(),
        n => n.to_string(),
    }
}

/// The line over the list while holders aren't known: they are on their way,
/// or how many farms' request failed. `None` when no holders are missing.
pub(super) fn note(rows: &[MarketRow]) -> Option<String> {
    let farms = |why| rows.iter().filter(|r| r.legs.iter().any(|leg| leg.whale == WhaleCheck::Unknown(why))).count();
    match farms(Missing::Failed) {
        0 => (farms(Missing::Asking) > 0).then(|| "Checking holders…".to_string()),
        n => {
            let s = if n == 1 { "" } else { "s" };
            Some(format!("{n} farm{s} not checked: Polymarket didn't answer. Trying again."))
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use rust_decimal_macros::dec;

    use super::super::dashboard::{build_rows, leg_row};
    use super::*;
    use crate::engine::orderbook::TokenBook;
    use crate::engine::test_support;
    use crate::rewards::market_flow::Holding;
    use crate::types::MarketConfig;

    const OWN: &str = "0x25fF40795E25bB5F2a8DCC26F134EA81E224e0cF";
    const OTHER: &str = "0x1111111111111111111111111111111111111111";

    fn farm(n: usize) -> String {
        format!("0x{n:064x}")
    }

    fn farms(ns: std::ops::Range<usize>) -> Vec<String> {
        ns.map(farm).collect()
    }

    /// A Yes leg of farm 0 on token "yes", with a Min depth of $110,000.
    fn leg() -> MarketConfig {
        MarketConfig {
            condition_id: farm(0),
            token_id: "yes".into(),
            url: String::new(),
            min_depth_between: dec!(110000),
            ..test_support::leg("yes", dec!(0.001))
        }
    }

    fn book(best_bid: Option<Decimal>) -> TokenBook {
        TokenBook { best_bid, ..TokenBook::default() }
    }

    /// Farm 0 answered for just now, with these holders by token.
    fn answered(held: &[(&str, &[(&str, Decimal)])]) -> Known {
        let holdings = |list: &[(&str, Decimal)]| -> Vec<Holding> {
            list.iter().map(|(wallet, shares)| Holding { wallet: wallet.to_lowercase(), shares: *shares }).collect()
        };
        let held: TokenHoldings = held.iter().map(|(token, list)| (token.to_string(), holdings(list))).collect();
        let (now, held) = (Instant::now(), Arc::new(held));
        Arc::new(HashMap::from([(farm(0), FarmHolders { answer: Some((held, now)), asked: now, failed: false })]))
    }

    /// The check of leg `c`, drawn with this `book`.
    fn check(c: &MarketConfig, book: Option<&TokenBook>, known: &Known, own: Option<&str>) -> WhaleCheck {
        let top = book.map(|b| (b.best_bid, b.best_ask));
        super::check(&c.condition_id, &leg_row(c, 0, None, top.as_ref(), None, &HashMap::new()), known, own)
    }

    fn whale(check: &WhaleCheck) -> &Whale {
        check.whale().unwrap_or_else(|| panic!("no whale: {check:?}"))
    }

    #[test]
    fn a_whale_is_worth_strictly_more_than_the_min_depth() {
        let at = book(Some(dec!(0.5)));
        let check = |shares| check(&leg(), Some(&at), &answered(&[("yes", &[(OTHER, shares)])]), None);
        assert_eq!(check(dec!(219999)), WhaleCheck::No);
        assert_eq!(check(dec!(220000)), WhaleCheck::No, "equal is no whale");
        let one_cent_over = check(dec!(220000.02));
        assert_eq!(whale(&one_cent_over).worth, "$110.0k");
        assert_eq!(
            whale(&one_cent_over).title,
            "Biggest Yes holder: 220,000.02 shares x 50.0¢ = $110,000.01. Your Min depth: $110,000.",
            "two amounts that round alike are shown exactly"
        );
    }

    #[test]
    fn the_title_says_the_whole_comparison() {
        let known = answered(&[("yes", &[(OTHER, dec!(465922))])]);
        let found = check(&leg(), Some(&book(Some(dec!(0.263)))), &known, None);
        assert_eq!(whale(&found).worth, "$122.5k");
        assert_eq!(
            whale(&found).title,
            "Biggest Yes holder: 465,922 shares x 26.3¢ = $122.5k. Your Min depth: $110.0k."
        );
    }

    #[test]
    fn two_amounts_under_1000_dollars_never_read_the_same() {
        let small = MarketConfig { min_depth_between: dec!(800), ..leg() };
        let title = |shares| {
            let known = answered(&[("yes", &[(OTHER, shares)])]);
            whale(&check(&small, Some(&book(Some(dec!(0.4)))), &known, None)).title.clone()
        };
        assert_eq!(
            title(dec!(2000.01)),
            "Biggest Yes holder: 2,000.01 shares x 40.0¢ = $800.004. Your Min depth: $800.00."
        );
        assert!(title(dec!(2001)).ends_with("= $800.40. Your Min depth: $800.00."), "cents where they tell them apart");
    }

    #[tokio::test]
    async fn a_min_depth_of_zero_never_has_a_whale() {
        let off = MarketConfig { min_depth_between: Decimal::ZERO, ..leg() };
        let known = answered(&[("yes", &[(OTHER, dec!(9000000))])]);
        assert_eq!(check(&off, Some(&book(Some(dec!(0.5)))), &known, None), WhaleCheck::No);
        assert_eq!(check(&off, None, &Known::default(), None), WhaleCheck::No, "known without an answer");
        let rows = build_rows(&web_state(&test_support::env(vec![off]))).await;
        assert!(farms_to_ask(&rows).is_empty(), "and nobody is asked");
    }

    #[test]
    fn our_own_wallet_is_left_out_and_holders_are_never_added_up() {
        let at = book(Some(dec!(0.5)));
        let others = [(OWN, dec!(9000000)), (OTHER, dec!(200000)), ("0x22", dec!(200000))];
        let known = answered(&[("yes", &others)]);
        for own in [OWN.to_string(), OWN.to_lowercase(), format!("0x{}", OWN[2..].to_uppercase())] {
            assert_eq!(check(&leg(), Some(&at), &known, Some(&own)), WhaleCheck::No, "{own}");
        }
        assert_eq!(whale(&check(&leg(), Some(&at), &known, None)).worth, "$4.5M");
        // The biggest one left counts, wherever it stands in the list.
        let known = answered(&[("yes", &[(OWN, dec!(9000000)), ("0x22", dec!(1)), (OTHER, dec!(300000))])]);
        assert_eq!(whale(&check(&leg(), Some(&at), &known, Some(OWN))).worth, "$150.0k");
    }

    #[test]
    fn our_own_wallet_is_left_out_however_it_is_spelled() {
        let at = book(Some(dec!(0.5)));
        let known = answered(&[("yes", &[(OWN, dec!(9000000))])]);
        let bare = &OWN[2..];
        for own in [OWN.into(), bare.into(), bare.to_lowercase(), bare.to_uppercase(), format!("0X{bare}")] {
            assert_eq!(check(&leg(), Some(&at), &known, Some(&own)), WhaleCheck::No, "{own}");
        }
    }

    #[test]
    fn no_bids_is_no_and_no_book_or_answer_is_not_known() {
        let known = answered(&[("yes", &[(OTHER, dec!(9000000))])]);
        let at = book(Some(dec!(0.5)));
        assert_eq!(check(&leg(), Some(&book(None)), &known, None), WhaleCheck::No);
        assert_eq!(check(&leg(), None, &known, None), WhaleCheck::Unknown(Missing::Other));
        assert_eq!(check(&leg(), Some(&at), &Known::default(), None), WhaleCheck::Unknown(Missing::Asking));
        assert_eq!(check(&leg(), Some(&at), &answered(&[]), None), WhaleCheck::No, "a token not listed has no holder");
        let odd = MarketConfig { condition_id: "0xb000".into(), ..leg() };
        assert_eq!(check(&odd, Some(&at), &known, None), WhaleCheck::Unknown(Missing::Other));
    }

    /// Each leg is checked against its own outcome, setting and book, and a
    /// paused or expired one like any other.
    #[tokio::test]
    async fn each_leg_is_checked_by_its_own_side_paused_and_expired_too() {
        let known = answered(&[("yes", &[(OTHER, dec!(300000))]), ("no", &[(OTHER, dec!(250000))])]);
        for (paused, hours) in [(false, 24), (true, 24), (false, -1), (true, -1)] {
            let expires_at = chrono::Utc::now() + chrono::Duration::hours(hours);
            let yes = MarketConfig { paused, expires_at, ..leg() };
            let no = MarketConfig { id: "no".into(), token_id: "no".into(), token_label: "No".into(), ..yes.clone() };
            let e = test_support::env(vec![yes, no]);
            let state = web_state(&e);
            e.state.write().await.books.insert("yes".into(), book(Some(dec!(0.4))));
            e.state.write().await.books.insert("no".into(), book(Some(dec!(0.6))));
            let mut rows = build_rows(&state).await;
            mark(&mut rows, &known, None);
            let [yes, no] = rows[0].legs.as_slice() else { panic!("two legs") };
            assert_eq!(whale(&yes.whale).worth, "$120.0k", "paused {paused}, {hours} h");
            assert!(whale(&no.whale).title.starts_with("Biggest No holder: 250,000 shares x 60"), "{:?}", no.whale);
            assert_eq!(count(&rows), "1", "farms, not legs");
            e.state.write().await.books.insert("no".into(), book(Some(dec!(0.4))));
            let mut rows = build_rows(&state).await;
            mark(&mut rows, &known, None);
            assert_eq!(rows[0].legs[1].whale, WhaleCheck::No, "$100,000 on the No side");
        }
    }

    /// A setting or price changed while the table is drawn is in the next one.
    #[tokio::test]
    async fn a_leg_is_checked_with_the_setting_and_book_it_is_drawn_with() {
        let e = test_support::env(vec![leg()]);
        let state = web_state(&e);
        state.caches.holders.put(KNOWN, answered(&[("yes", &[(OTHER, dec!(300000))])]));
        e.state.write().await.books.insert("yes".into(), book(Some(dec!(0.4))));
        let rows = build_rows(&state).await;
        let mut engine = e.state.write().await;
        engine.configs[0].min_depth_between = dec!(50000);
        engine.books.insert("yes".into(), book(Some(dec!(0.6))));
        drop(engine);
        let rows = with_whales(&state, rows);
        assert_eq!(rows[0].legs[0].min_depth, "$110.0k");
        assert_eq!(
            whale(&rows[0].legs[0].whale).title,
            "Biggest Yes holder: 300,000 shares x 40.0¢ = $120.0k. Your Min depth: $110.0k."
        );
    }

    fn web_state(e: &test_support::Env) -> WebState {
        let store = crate::creds::CredentialStore::open(e.dir.join("data")).unwrap();
        WebState::new(Arc::new(store), Arc::clone(&e.state))
    }

    /// Stands in for Polymarket: records each request, and fails those with a
    /// farm in `failing`. While `gate` is locked no request is answered.
    #[derive(Clone, Default)]
    struct Api {
        asked: Arc<Mutex<Vec<Vec<String>>>>,
        failing: Arc<Mutex<Vec<String>>>,
        gate: Arc<tokio::sync::Mutex<()>>,
    }

    impl Api {
        /// One render of the Farms table with `farms`, then every answer.
        async fn render(&self, cache: &Arc<TtlCache<Known>>, farms: &[String]) -> Known {
            let api = self.clone();
            let known = known_holders(cache, farms.to_vec(), move |ids| {
                let api = api.clone();
                async move {
                    api.asked.lock().unwrap().push(ids.clone());
                    let _open = api.gate.lock().await;
                    let fails = ids.iter().any(|id| api.failing.lock().unwrap().contains(id));
                    if fails {
                        Err(eyre::eyre!("timeout"))
                    } else {
                        Ok(TokenHoldings::new())
                    }
                }
            });
            for _ in 0..50 {
                tokio::task::yield_now().await;
            }
            known
        }

        fn take_asked(&self) -> Vec<Vec<String>> {
            std::mem::take(&mut *self.asked.lock().unwrap())
        }
    }

    fn cache() -> Arc<TtlCache<Known>> {
        Arc::clone(&super::super::state::Caches::default().holders)
    }

    fn shown(known: &Known) -> usize {
        known.values().filter(|f| f.shown().is_some()).count()
    }

    #[tokio::test(start_paused = true)]
    async fn farms_are_asked_for_20_at_a_time_and_again_after_5_minutes() {
        let (cache, api) = (cache(), Api::default());
        assert_eq!(shown(&api.render(&cache, &farms(0..45)).await), 0, "the first render waits for nothing");
        let asked = api.take_asked();
        assert_eq!(asked.iter().map(Vec::len).collect::<Vec<_>>(), [20, 20, 5]);
        assert_eq!(asked.concat(), farms(0..45), "each farm once");

        tokio::time::advance(Duration::from_secs(5 * 60 - 1)).await;
        assert_eq!(shown(&api.render(&cache, &farms(0..45)).await), 45);
        assert!(api.take_asked().is_empty(), "nothing before 5 minutes");
        // A new farm is asked about at once, on its own.
        api.render(&cache, &farms(0..46)).await;
        assert_eq!(api.take_asked(), [farms(45..46)]);
        tokio::time::advance(Duration::from_secs(1)).await;
        assert_eq!(shown(&api.render(&cache, &farms(0..46)).await), 46, "old answers show while they are renewed");
        assert_eq!(api.take_asked().concat(), farms(0..46), "all of them again");
        // Farms that are gone leave the map, and nobody is asked for that.
        api.render(&cache, &farms(0..2)).await;
        assert_eq!(api.render(&cache, &farms(0..2)).await.len(), 2);
        assert!(api.take_asked().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_batch_leaves_the_others_and_is_asked_again_once_a_minute() {
        let (cache, api) = (cache(), Api::default());
        let all = farms(0..45);
        api.failing.lock().unwrap().push(farm(25));
        api.render(&cache, &all).await;
        api.take_asked();
        let known = api.render(&cache, &all).await;
        assert_eq!(shown(&known), 25);
        assert!(known.get(&farm(20)).unwrap().failed && !known.get(&farm(40)).unwrap().failed);
        for _ in 0..11 {
            tokio::time::advance(Duration::from_secs(5)).await;
            api.render(&cache, &all).await;
        }
        assert!(api.take_asked().is_empty(), "no storm");
        tokio::time::advance(Duration::from_secs(5)).await;
        api.render(&cache, &all).await;
        assert_eq!(api.take_asked(), [farms(20..40)], "only the failed batch");
        api.failing.lock().unwrap().clear();
        tokio::time::advance(RETRY_AFTER).await;
        api.render(&cache, &all).await;
        assert_eq!(shown(&api.render(&cache, &all).await), 45);
    }

    #[tokio::test(start_paused = true)]
    async fn an_answer_is_shown_for_20_minutes() {
        let (cache, api) = (cache(), Api::default());
        api.render(&cache, &farms(0..1)).await;
        api.failing.lock().unwrap().push(farm(0));
        tokio::time::advance(Duration::from_secs(5 * 60)).await;
        api.render(&cache, &farms(0..1)).await;
        tokio::time::advance(Duration::from_secs(15 * 60 - 1)).await;
        let at = book(Some(dec!(0.5)));
        let known = api.render(&cache, &farms(0..1)).await;
        assert_eq!(check(&leg(), Some(&at), &known, None), WhaleCheck::No, "19:59, through failed requests");
        tokio::time::advance(Duration::from_secs(1)).await;
        let known = api.render(&cache, &farms(0..1)).await;
        assert_eq!(check(&leg(), Some(&at), &known, None), WhaleCheck::Unknown(Missing::Failed), "20:00");
    }

    #[tokio::test(start_paused = true)]
    async fn an_answer_is_as_old_as_its_own_reply() {
        let cache = cache();
        known_holders(&cache, farms(0..40), |ids| async move {
            if ids.contains(&farm(20)) {
                tokio::time::sleep(Duration::from_secs(8)).await;
            }
            Ok(TokenHoldings::new())
        });
        tokio::time::sleep(Duration::from_secs(20 * 60 - 1)).await;
        let shown_now = || shown(&cache.peek(KNOWN).unwrap().0);
        assert_eq!(shown_now(), 40, "19:59 after the first reply");
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(shown_now(), 20, "20:00: only the batch that came 8 seconds later");
        tokio::time::sleep(Duration::from_secs(8)).await;
        assert_eq!(shown_now(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn one_job_runs_at_a_time() {
        let (cache, api) = (cache(), Api::default());
        let closed = api.gate.lock().await;
        api.render(&cache, &farms(0..1)).await;
        for _ in 0..3 {
            assert_eq!(shown(&api.render(&cache, &farms(0..2)).await), 0);
        }
        assert_eq!(api.take_asked(), [farms(0..1)], "nothing else while the first is out");
        drop(closed);
        api.render(&cache, &farms(0..2)).await;
        api.render(&cache, &farms(0..2)).await;
        assert_eq!(api.take_asked(), [farms(1..2)], "then the farm added meanwhile");
    }

    /// The Overview and the market page build their rows without the holders.
    #[tokio::test]
    async fn only_the_farms_table_asks_for_holders() {
        let e = test_support::env(vec![leg()]);
        let state = web_state(&e);
        let rows = build_rows(&state).await;
        assert_eq!(count(&rows), "–");
        // A job already running would keep this one from starting.
        let api = Api::default();
        api.render(&state.caches.holders, &farms(0..1)).await;
        assert_eq!(api.take_asked(), [farms(0..1)], "nobody had asked before");
    }

    #[tokio::test]
    async fn the_line_over_the_list_says_what_is_missing() {
        let e = test_support::env(
            (0..3).map(|n| MarketConfig { id: format!("l{n}"), condition_id: farm(n), ..leg() }).collect(),
        );
        let mut rows = build_rows(&web_state(&e)).await;
        let mut say = |checks: [WhaleCheck; 3]| {
            for (row, check) in rows.iter_mut().zip(checks) {
                row.legs[0].whale = check;
            }
            (count(&rows), note(&rows))
        };
        let (asking, failed, other) = (
            WhaleCheck::Unknown(Missing::Asking),
            WhaleCheck::Unknown(Missing::Failed),
            WhaleCheck::Unknown(Missing::Other),
        );
        let yes = WhaleCheck::Yes(Whale { worth: "$1".into(), title: String::new() });
        let text = |s: &str| Some(s.to_string());
        assert_eq!(say([asking.clone(), asking.clone(), asking.clone()]), ("–".into(), text("Checking holders…")));
        assert_eq!(
            say([failed.clone(), failed.clone(), yes.clone()]),
            ("1".into(), text("2 farms not checked: Polymarket didn't answer. Trying again."))
        );
        assert_eq!(
            say([failed, asking, WhaleCheck::No]),
            ("–".into(), text("1 farm not checked: Polymarket didn't answer. Trying again."))
        );
        assert_eq!(say([other, WhaleCheck::No, WhaleCheck::No]), ("–".into(), None), "no book: not known, no line");
        assert_eq!(say([WhaleCheck::No, WhaleCheck::No, WhaleCheck::No]), ("0".into(), None));
    }
}

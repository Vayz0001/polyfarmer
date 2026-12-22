//! Live figures for the Watchlist tab of Find Markets, read when the tab is
//! opened: nothing here runs in the background.
//!
//! Two public sources, joined by condition id:
//!   * Polymarket's `GET /rewards/markets/{condition_id}`: the market's
//!     reward program (daily rate, zone, min size, competition) and its
//!     outcome prices, the figures the reward listing behind Find Markets
//!     shows. `/rewards/markets/multi` has no filter on condition ids, so
//!     each market is read on its own, a few at a time. A successful
//!     empty list means the market is out of the program; the reading rules
//!     are those of `engine::rewards_left`, so "rewards ended" means the same
//!     on the tab as in its alert.
//!   * Gamma's `/markets`, asked in batches by condition id like
//!     [`super::market_liquidity`]: spread, 24h volume, liquidity, end date
//!     and whether the market closed. Gamma answers with open markets only
//!     unless asked for closed ones, so the markets its first answer lacks
//!     are asked for once more among the closed.
//!
//! Every read has its own time limit and the whole load one deadline: what
//! was read by then is kept, the rest is [`Read::Unread`]. Answers are cached
//! for a few minutes per market; a failed read is not tried again for a
//! short while, and a 429 stops the reward reads for that long, so a tab
//! opened again and again never hammers a failing Polymarket. Loads running
//! at once (two browser tabs) share all of it: the bound on reward reads in
//! flight, the cool-down, and each other's answers.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::LazyLock;
use std::time::Duration;

use chrono::{DateTime, Utc};
use eyre::{eyre, Result};
use futures_util::stream::{self, StreamExt};
use polymarket_client_sdk_v2::gamma::types::request::MarketsRequest;
use polymarket_client_sdk_v2::gamma::types::response::Market;
use polymarket_client_sdk_v2::types::B256;
use rust_decimal::Decimal;
use serde::Deserialize;
use tokio::sync::Semaphore;
use tokio::time::Instant;
use tracing::warn;

use super::gamma_resolve::{bounded, GAMMA};
use super::market_liquidity::{Liquidity, BATCH};
use super::markets_browse::{RewardsMultiConfig, RewardsMultiToken};
use crate::cache::TtlCache;

const PROGRAM_URL: &str = "https://clob.polymarket.com/rewards/markets";
/// Reward reads in flight at once, over every load there is.
const IN_FLIGHT: usize = 8;
/// Gamma calls one load has in flight at once: a full watchlist is two batches.
const GAMMA_IN_FLIGHT: usize = 2;
/// Time limit on one read, as the engine's and Gamma's other reads.
const READ_LIMIT: Duration = Duration::from_secs(10);
/// How long an answer stands, like the liquidity cache beside it.
const TTL: Duration = Duration::from_secs(180);
/// How long a failed read is left alone, and every reward read after a 429.
const RETRY_AFTER: Duration = Duration::from_secs(30);
/// Room for a full watchlist with markets starred and unstarred around it.
const CAPACITY: usize = 512;

/// A market's entry in Polymarket's reward program.
#[derive(Debug, Clone, Deserialize)]
pub struct Listed {
    pub condition_id: String,
    #[serde(default)]
    pub tokens: Vec<RewardsMultiToken>,
    #[serde(default)]
    pub rewards_config: Vec<RewardsMultiConfig>,
    /// The reward zone, in cents.
    pub rewards_max_spread: Decimal,
    /// In shares.
    pub rewards_min_size: Decimal,
    pub market_competitiveness: Option<Decimal>,
}

/// What Polymarket's reward program says about a market.
#[derive(Debug, Clone)]
pub enum Rewards {
    Listed(Listed),
    /// A successful empty answer: Polymarket pays no rewards on the market
    /// (it left the program, never was in it, or closed).
    Ended,
}

/// Why a reward read gave no answer.
#[derive(Debug)]
enum ReadError {
    /// HTTP 429: Polymarket wants fewer requests.
    Throttled,
    Failed(eyre::Report),
}

/// Which of Gamma's two market lists a call asks: `/markets` leaves closed
/// markets out unless asked for them alone (checked 2026-12-22).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Listing {
    Open,
    Closed,
}

/// Gamma's figures for one market.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GammaMarket {
    /// Each outcome with its price, when Gamma names and prices them all.
    pub outcomes: Vec<(String, Decimal)>,
    /// As a price (0.01 is 1¢).
    pub spread: Option<Decimal>,
    pub volume_24hr: Option<Decimal>,
    pub liquidity: Liquidity,
    pub ends_at: Option<DateTime<Utc>>,
    pub closed: bool,
}

/// What Gamma says about a market.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Gamma {
    Found(GammaMarket),
    /// Gamma answered and has the market neither open nor closed.
    Missing,
}

/// One source's answer about a market.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Read<T> {
    Known(T),
    /// No answer: the read failed, ran out of time or was not sent (a
    /// recent failure, a 429, the deadline). Never "ended" and never zero.
    Unread,
}

/// Everything read about one market.
#[derive(Debug, Clone)]
pub struct Figures {
    pub rewards: Read<Rewards>,
    pub gamma: Read<Gamma>,
}

/// Where the figures come from.
trait Source: Sync {
    /// The reward program's answer about one market.
    fn rewards(&self, condition_id: &str) -> impl Future<Output = Result<Rewards, ReadError>> + Send;
    /// Gamma's figures for the markets among `ids` that are on `listing`.
    fn gamma(&self, ids: Vec<B256>, listing: Listing) -> impl Future<Output = Result<Vec<(B256, GammaMarket)>>> + Send;
}

/// One shared client for the reward reads. Holds the build error text
/// instead of panicking; each read reports it.
static HTTP: LazyLock<Result<reqwest::Client, String>> =
    LazyLock::new(|| reqwest::Client::builder().timeout(READ_LIMIT).build().map_err(|e| e.to_string()));

/// Polymarket's public endpoints, read with no credentials.
struct Polymarket;

impl Source for Polymarket {
    async fn rewards(&self, condition_id: &str) -> Result<Rewards, ReadError> {
        let http = HTTP.as_ref().map_err(|e| ReadError::Failed(eyre!("HTTP client unavailable: {e}")))?;
        read_program(http, PROGRAM_URL, condition_id).await
    }

    async fn gamma(&self, ids: Vec<B256>, listing: Listing) -> Result<Vec<(B256, GammaMarket)>> {
        let request = gamma_request(ids, listing)?;
        let markets = bounded("Gamma watchlist lookup", GAMMA.markets(&request)).await?;
        Ok(markets.into_iter().filter_map(|m| m.condition_id.map(|id| (id, gamma_market(m)))).collect())
    }
}

/// The reward program's answer about `condition_id`, from `GET {base}/{condition_id}`.
async fn read_program(http: &reqwest::Client, base: &str, condition_id: &str) -> Result<Rewards, ReadError> {
    let failed = |e: reqwest::Error| ReadError::Failed(e.into());
    let resp = http.get(format!("{base}/{condition_id}")).send().await.map_err(failed)?;
    let status = resp.status().as_u16();
    // Only a 200 is read further: a 429 whose body fails to arrive is still
    // a 429, and must start the cool-down.
    let body = if status == 200 { resp.text().await.map_err(failed)? } else { String::new() };
    read_rewards(condition_id, status, &body)
}

/// The Gamma request for one batch: every id, a `limit` that fits them all
/// (Gamma's default of 20 cuts a batch short), and the list to look in.
fn gamma_request(ids: Vec<B256>, listing: Listing) -> Result<MarketsRequest> {
    let limit = i32::try_from(ids.len())?;
    let closed = match listing {
        Listing::Open => None,
        Listing::Closed => Some(true),
    };
    Ok(MarketsRequest::builder().condition_ids(ids).limit(limit).maybe_closed(closed).build())
}

/// Polymarket's answer about `condition_id`'s reward program: its entry when
/// the answer lists the market, [`Rewards::Ended`] on a successful empty
/// list. Any other status or shape is an error, never "ended": the rules of
/// `engine::rewards_left`.
fn read_rewards(condition_id: &str, status: u16, body: &str) -> Result<Rewards, ReadError> {
    #[derive(Deserialize)]
    struct Answer {
        data: Vec<serde_json::Value>,
    }
    match status {
        200 => {}
        429 => return Err(ReadError::Throttled),
        _ => return Err(ReadError::Failed(eyre!("HTTP {status}"))),
    }
    let answer: Answer = serde_json::from_str(body).map_err(|e| ReadError::Failed(eyre!("unreadable answer: {e}")))?;
    if answer.data.is_empty() {
        return Ok(Rewards::Ended);
    }
    let ours = |entry: &serde_json::Value| {
        entry.get("condition_id").and_then(|id| id.as_str()).is_some_and(|id| id.eq_ignore_ascii_case(condition_id))
    };
    let Some(entry) = answer.data.into_iter().find(ours) else {
        return Err(ReadError::Failed(eyre!("the answer lists other markets")));
    };
    let listed = Listed::deserialize(entry).map_err(|e| ReadError::Failed(eyre!("unreadable reward entry: {e}")))?;
    Ok(Rewards::Listed(listed))
}

/// The figures the tab reads from one of Gamma's markets.
fn gamma_market(m: Market) -> GammaMarket {
    let outcomes = match (m.outcomes, m.outcome_prices) {
        (Some(names), Some(prices)) if names.len() == prices.len() => names.into_iter().zip(prices).collect(),
        _ => Vec::new(),
    };
    GammaMarket {
        outcomes,
        spread: m.spread,
        volume_24hr: m.volume_24hr,
        liquidity: m.liquidity_num.map_or(Liquidity::Unknown, Liquidity::Known),
        ends_at: m.end_date,
        closed: m.closed.unwrap_or(false),
    }
}

/// What every load shares: the answers kept between loads, each market
/// under its condition id, and the reward reads' turns.
struct Caches {
    rewards: TtlCache<Rewards>,
    gamma: TtlCache<Gamma>,
    /// Reads that failed a moment ago (see [`rewards_key`], [`gamma_key`])
    /// and [`THROTTLED`]: none is sent again while its mark is fresh.
    failed: TtlCache<()>,
    /// A permit per reward read in flight, [`IN_FLIGHT`] in all.
    turns: Semaphore,
}

/// The mark in [`Caches::failed`] for "Polymarket answered a reward read with 429".
const THROTTLED: &str = "throttled";

fn rewards_key(id: &str) -> String {
    format!("rewards:{id}")
}

fn gamma_key(id: &str) -> String {
    format!("gamma:{id}")
}

impl Caches {
    fn new() -> Self {
        Self {
            rewards: TtlCache::with_capacity(TTL, CAPACITY),
            gamma: TtlCache::with_capacity(TTL, CAPACITY),
            // A mark per reward read, one per Gamma market, and the 429's.
            failed: TtlCache::with_capacity(RETRY_AFTER, 2 * CAPACITY + 1),
            turns: Semaphore::new(IN_FLIGHT),
        }
    }

    fn failed_recently(&self, key: &str) -> bool {
        matches!(self.failed.peek(key), Some(((), true)))
    }
}

static CACHES: LazyLock<Caches> = LazyLock::new(Caches::new);

/// The figures of each market in `condition_ids` (lowercase), by condition
/// id: cached answers as they are, the rest read from Polymarket and Gamma
/// until `deadline`. Every id asked for is in the answer, whatever failed.
pub async fn load(condition_ids: &[String], deadline: Instant) -> HashMap<String, Figures> {
    load_from(&CACHES, &Polymarket, condition_ids, deadline).await
}

/// [`load`] with its caches and sources passed in.
async fn load_from<S: Source>(
    caches: &Caches,
    source: &S,
    condition_ids: &[String],
    deadline: Instant,
) -> HashMap<String, Figures> {
    let mut seen = HashSet::new();
    let asked: Vec<&String> = condition_ids.iter().filter(|id| seen.insert(id.as_str())).collect();
    // Only a condition id ever goes into a URL; anything else stays unread.
    let ids: Vec<(B256, String)> =
        asked.iter().filter_map(|id| id.parse::<B256>().ok().map(|parsed| (parsed, (*id).clone()))).collect();
    let (mut rewards, mut gamma) =
        tokio::join!(rewards_of(caches, source, &ids, deadline), gamma_of(caches, source, &ids, deadline));
    asked
        .into_iter()
        .map(|id| {
            let figures = Figures {
                rewards: rewards.remove(id).unwrap_or(Read::Unread),
                gamma: gamma.remove(id).unwrap_or(Read::Unread),
            };
            (id.clone(), figures)
        })
        .collect()
}

/// The reward program's answer about each market that has one: cached, or
/// read now, each read in its turn, until `deadline`. A market left out is
/// unread.
async fn rewards_of<S: Source>(
    caches: &Caches,
    source: &S,
    ids: &[(B256, String)],
    deadline: Instant,
) -> HashMap<String, Read<Rewards>> {
    let mut found = HashMap::with_capacity(ids.len());
    let mut misses = Vec::new();
    for (_, id) in ids {
        match caches.rewards.peek(id) {
            Some((rewards, true)) => {
                found.insert(id.clone(), Read::Known(rewards));
            }
            _ if caches.failed_recently(&rewards_key(id)) => {}
            _ => misses.push(id.clone()),
        }
    }
    if misses.is_empty() || caches.failed_recently(THROTTLED) || Instant::now() >= deadline {
        return found;
    }
    // A load has no more markets waiting for a turn than there are turns.
    let mut turns = stream::iter(misses)
        .map(|id| async move { (take_turn(caches, source, &id).await, id) })
        .buffer_unordered(IN_FLIGHT);
    // Leaving the loop early drops the stream, and with it the reads still in flight.
    loop {
        match tokio::time::timeout_at(deadline, turns.next()).await {
            Ok(Some((Turn::Known(rewards), id))) => {
                found.insert(id, Read::Known(rewards));
            }
            Ok(Some((Turn::Unread, _))) => {}
            Ok(Some((Turn::Throttled, _))) | Ok(None) => break,
            Err(_) => {
                warn!("Watchlist: the reward programs were not all read in time");
                break;
            }
        }
    }
    found
}

/// How one market's turn at the reward program went.
enum Turn {
    /// Its answer: read now, or by another load while this one waited.
    Known(Rewards),
    /// No answer: the read failed, or was not sent because it failed a
    /// moment ago or the reward reads are cooling down.
    Unread,
    /// Polymarket answered this read with 429.
    Throttled,
}

/// Read `id`'s reward program when a turn is free, unless the wait made
/// the read needless (another load has the answer) or unwanted (it failed a
/// moment ago, or Polymarket answered 429). What the read says is in the
/// caches before the turn is given up, so the next read in line sees it.
async fn take_turn<S: Source>(caches: &Caches, source: &S, id: &str) -> Turn {
    let _turn = match caches.turns.acquire().await {
        Ok(turn) => turn,
        Err(e) => {
            warn!("Watchlist: no turn to read the reward program of {id}: {e}");
            return Turn::Unread;
        }
    };
    if let Some((rewards, true)) = caches.rewards.peek(id) {
        return Turn::Known(rewards);
    }
    if caches.failed_recently(THROTTLED) || caches.failed_recently(&rewards_key(id)) {
        return Turn::Unread;
    }
    let asked = std::time::Instant::now();
    let read = tokio::time::timeout(READ_LIMIT, source.rewards(id))
        .await
        .unwrap_or_else(|_| Err(ReadError::Failed(eyre!("no answer within {}s", READ_LIMIT.as_secs()))));
    match read {
        Ok(rewards) => {
            caches.rewards.put_answer(id, rewards.clone(), asked);
            Turn::Known(rewards)
        }
        Err(ReadError::Failed(e)) => {
            warn!("Watchlist: can't read the reward program of {id}: {e:#}");
            caches.failed.put(&rewards_key(id), ());
            Turn::Unread
        }
        Err(ReadError::Throttled) => {
            warn!("Watchlist: Polymarket answered 429; reward programs are not read again for a while");
            caches.failed.put(THROTTLED, ());
            Turn::Throttled
        }
    }
}

/// Gamma's answer about each market that has one: cached, or asked now,
/// first among the open markets, then, for the ones that answer lacks,
/// among the closed. A market left out is unread.
async fn gamma_of<S: Source>(
    caches: &Caches,
    source: &S,
    ids: &[(B256, String)],
    deadline: Instant,
) -> HashMap<String, Read<Gamma>> {
    let mut found = HashMap::with_capacity(ids.len());
    let mut misses = Vec::new();
    for (parsed, id) in ids {
        match caches.gamma.peek(id) {
            Some((gamma, true)) => {
                found.insert(id.clone(), Read::Known(gamma));
            }
            _ if caches.failed_recently(&gamma_key(id)) => {}
            _ => misses.push((*parsed, id.clone())),
        }
    }
    // One time for every answer of this load, the earliest any of them was
    // asked for: an answer about a market Gamma has closed, or lacks, takes
    // two calls, and is no newer than the first.
    let asked = std::time::Instant::now();
    let mut unlisted = Vec::new();
    for (batch, answer) in gamma_calls(source, &misses, Listing::Open, deadline).await {
        let Some(mut markets) = heard(caches, &batch, answer) else { continue };
        for (parsed, id) in batch {
            match markets.remove(&parsed) {
                Some(market) => {
                    caches.gamma.put_answer(&id, Gamma::Found(market.clone()), asked);
                    found.insert(id, Read::Known(Gamma::Found(market)));
                }
                None => unlisted.push((parsed, id)),
            }
        }
    }
    for (batch, answer) in gamma_calls(source, &unlisted, Listing::Closed, deadline).await {
        let Some(mut markets) = heard(caches, &batch, answer) else { continue };
        for (parsed, id) in batch {
            let gamma = markets.remove(&parsed).map_or(Gamma::Missing, Gamma::Found);
            caches.gamma.put_answer(&id, gamma.clone(), asked);
            found.insert(id, Read::Known(gamma));
        }
    }
    found
}

/// One market of a Gamma call: its id as Gamma takes it and as text.
type Asked = (B256, String);

/// One Gamma call per [`BATCH`] of `ids` on `listing`, [`GAMMA_IN_FLIGHT`]
/// at a time: each batch that answered or failed by `deadline`, with its
/// answer. A batch cut off by the deadline is left out.
async fn gamma_calls<S: Source>(
    source: &S,
    ids: &[Asked],
    listing: Listing,
    deadline: Instant,
) -> Vec<(Vec<Asked>, Result<Vec<(B256, GammaMarket)>>)> {
    // Past the deadline nothing is started, only to be dropped at once.
    if Instant::now() >= deadline {
        return Vec::new();
    }
    let batches: Vec<Vec<Asked>> = ids.chunks(BATCH).map(<[_]>::to_vec).collect();
    let mut calls = stream::iter(batches)
        .map(|batch| async move {
            let call = source.gamma(batch.iter().map(|(parsed, _)| *parsed).collect(), listing);
            let answer = tokio::time::timeout(READ_LIMIT, call)
                .await
                .unwrap_or_else(|_| Err(eyre!("no answer within {}s", READ_LIMIT.as_secs())));
            (batch, answer)
        })
        .buffer_unordered(GAMMA_IN_FLIGHT);
    let mut done = Vec::new();
    loop {
        match tokio::time::timeout_at(deadline, calls.next()).await {
            Ok(Some(call)) => done.push(call),
            Ok(None) => break,
            Err(_) => {
                warn!("Watchlist: Gamma was not all read in time");
                break;
            }
        }
    }
    done
}

/// Gamma's markets by condition id from one call's `answer`. A failed call
/// is logged and its `batch` left alone for a while: `None`.
fn heard(
    caches: &Caches,
    batch: &[Asked],
    answer: Result<Vec<(B256, GammaMarket)>>,
) -> Option<HashMap<B256, GammaMarket>> {
    match answer {
        Ok(markets) => Some(markets.into_iter().collect()),
        Err(e) => {
            warn!("Watchlist: can't read {} markets from Gamma: {e:#}", batch.len());
            for (_, id) in batch {
                caches.failed.put(&gamma_key(id), ());
            }
            None
        }
    }
}

/// Put `figures` in the shared caches as if just read, so a test of the
/// tab's handler reads them without a call.
#[cfg(test)]
pub(crate) fn seed(condition_id: &str, figures: &Figures) {
    if let Read::Known(rewards) = &figures.rewards {
        CACHES.rewards.put(condition_id, rewards.clone());
    }
    if let Read::Known(gamma) = &figures.gamma {
        CACHES.gamma.put(condition_id, gamma.clone());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal_macros::dec;
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;

    // Polymarket's public answers, saved on 2026-12-22. The reward answers
    // are whole; Gamma's are cut to the fields the tab reads and a few
    // beside them (the full ones run to several kilobytes of description).
    const PATRIOTS: &str = "0x01bd4258c2cf938d2364f069e5675480b4000000000000000000000000000000";
    const REWARDS_LISTED: &str = r#"{"data":[{"condition_id":"0x01bd4258c2cf938d2364f069e5675480b4000000000000000000000000000000","question":"Patriots vs. Chiefs","market_slug":"nfl-ne-kc-2026-12-22","event_slug":"nfl-ne-kc-2026-12-22","image":"https://polymarket-upload.s3.us-east-2.amazonaws.com/nfl.png","tokens":[{"token_id":"786704852076552463504022955028188397020925997174550111174972217858910584832","outcome":"Patriots","price":0.075},{"token_id":"786704852076552463504022955028188397020925997174550111174972217858910584833","outcome":"Chiefs","price":0.925}],"rewards_config":[{"asset_address":"0x2791Bca1f2de4661ED88A30C99A7a9449Aa84174","start_date":"2026-12-22","end_date":"2500-12-31","id":6065522,"rate_per_day":15771.428571,"total_rewards":0,"total_days":173135}],"rewards_max_spread":2.5,"rewards_min_size":1000,"market_competitiveness":5.894652}],"next_cursor":"LTE=","limit":100,"count":1}"#;
    /// The answer about a market that closed an hour before (and about an
    /// id Polymarket never had: the two are the same).
    const ETHEREUM: &str = "0x01103914a58adbe8c7366a8993f64f738c000000000000000000000000000000";
    const REWARDS_ENDED: &str = r#"{"data":[],"next_cursor":"LTE=","limit":100,"count":0}"#;
    const GAMMA_OPEN: &str = r#"[{"id":"7651786","question":"Patriots vs. Chiefs","conditionId":"0x01bd4258c2cf938d2364f069e5675480b4000000000000000000000000000000","slug":"nfl-ne-kc-2026-12-22","endDate":"2026-12-22T01:15:00Z","image":"https://polymarket-upload.s3.us-east-2.amazonaws.com/nfl.png","outcomes":"[\"Patriots\", \"Chiefs\"]","outcomePrices":"[\"0.105\", \"0.895\"]","active":true,"closed":false,"liquidityNum":454251.8313131,"volume24hr":1749148.03752,"spread":0.01,"bestBid":0.1,"bestAsk":0.11,"acceptingOrders":true,"rewardsMinSize":1000,"rewardsMaxSpread":2.5,"clobRewards":[{"id":"6065522","conditionId":"0x01bd4258c2cf938d2364f069e5675480b4000000000000000000000000000000","assetAddress":"0x2791Bca1f2de4661ED88A30C99A7a9449Aa84174","rewardsAmount":0,"rewardsDailyRate":15771.428571,"startDate":"2026-12-22","endDate":"2500-12-31"}]}]"#;
    /// Asked with `closed=true`. Without it Gamma left this market out of
    /// its answer; it still carries a reward min size and zone though the
    /// program has no entry for it, so Gamma's reward fields don't say
    /// whether rewards ended.
    const GAMMA_CLOSED: &str = r#"[{"id":"7975405","question":"Ethereum above 1,400 on December 21, 10PM ET?","conditionId":"0x01103914a58adbe8c7366a8993f64f738c000000000000000000000000000000","slug":"ethereum-above-1400-on-december-21-2026-10pm-et","endDate":"2026-12-22T03:00:00Z","image":"https://polymarket-upload.s3.us-east-2.amazonaws.com/ETH+fullsize.jpg","outcomes":"[\"Yes\", \"No\"]","outcomePrices":"[\"1\", \"0\"]","active":true,"closed":true,"closedTime":"2026-12-22 03:16:40.303312+00","liquidityNum":0,"volume24hr":10,"spread":0.001,"bestBid":0.999,"bestAsk":1,"acceptingOrders":false,"rewardsMinSize":50,"rewardsMaxSpread":4.5}]"#;

    /// Condition id `n`.
    fn cid(n: usize) -> String {
        format!("0x{n:064x}")
    }

    fn ids(range: std::ops::Range<usize>) -> Vec<String> {
        range.map(cid).collect()
    }

    fn b256(id: &str) -> B256 {
        id.parse().unwrap()
    }

    fn key_of(id: B256) -> String {
        format!("{id:#x}")
    }

    fn listed(id: &str, rate: Decimal) -> Rewards {
        Rewards::Listed(Listed {
            condition_id: id.to_string(),
            tokens: Vec::new(),
            rewards_config: vec![RewardsMultiConfig { rate_per_day: rate }],
            rewards_max_spread: dec!(3),
            rewards_min_size: dec!(50),
            market_competitiveness: Some(dec!(2)),
        })
    }

    fn gamma_figures(closed: bool) -> GammaMarket {
        GammaMarket {
            outcomes: vec![("Yes".to_string(), dec!(0.4)), ("No".to_string(), dec!(0.6))],
            spread: Some(dec!(0.02)),
            volume_24hr: Some(dec!(1500)),
            liquidity: Liquidity::Known(dec!(25000)),
            ends_at: None,
            closed,
        }
    }

    /// How the fake answers a reward read.
    #[derive(Clone, Copy)]
    enum Says {
        Listed,
        Ended,
        Fails,
        Throttles,
        /// Never answers.
        Hangs,
    }

    /// What a scripted Gamma call answers.
    #[derive(Clone, Copy)]
    enum GammaHas {
        /// What it would have without a script.
        Markets,
        /// None of the markets asked for.
        Nothing,
    }

    /// A Polymarket that lists every market for rewards and has it open on
    /// Gamma, unless told otherwise. It counts what it is asked.
    #[derive(Default)]
    struct Fake {
        rewards: Mutex<HashMap<String, Says>>,
        /// Markets Gamma has among the closed, and ones it lacks.
        closed: Mutex<HashSet<String>>,
        unknown: Mutex<HashSet<String>>,
        gamma_down: Mutex<bool>,
        /// How long each reward read takes.
        delay: Mutex<Duration>,
        /// A market's next reward reads, in turn: how long each takes and
        /// what it says. After them, as `rewards` and `delay` say.
        scripted: Mutex<HashMap<String, VecDeque<(Duration, Says)>>>,
        /// The next Gamma calls, in turn: how long each takes and whether
        /// it has the markets it is asked for.
        gamma_script: Mutex<VecDeque<(Duration, GammaHas)>>,
        asked_rewards: Mutex<Vec<String>>,
        asked_gamma: Mutex<Vec<(Listing, Vec<String>)>>,
        in_flight: AtomicUsize,
        most_in_flight: AtomicUsize,
    }

    impl Fake {
        fn says(self, id: &str, says: Says) -> Self {
            self.rewards.lock().unwrap().insert(id.to_string(), says);
            self
        }
        fn closed(self, id: &str) -> Self {
            self.closed.lock().unwrap().insert(id.to_string());
            self
        }
        fn unknown(self, id: &str) -> Self {
            self.unknown.lock().unwrap().insert(id.to_string());
            self
        }
        fn gamma_down(self) -> Self {
            *self.gamma_down.lock().unwrap() = true;
            self
        }
        fn slow(self, delay: Duration) -> Self {
            *self.delay.lock().unwrap() = delay;
            self
        }
        /// The next reward read of `id` not yet scripted takes `delay` and says `says`.
        fn then(self, id: &str, delay: Duration, says: Says) -> Self {
            self.scripted.lock().unwrap().entry(id.to_string()).or_default().push_back((delay, says));
            self
        }
        /// The next Gamma call not yet scripted takes `delay` and has `has`.
        fn then_gamma(self, delay: Duration, has: GammaHas) -> Self {
            self.gamma_script.lock().unwrap().push_back((delay, has));
            self
        }
        fn set(&self, id: &str, says: Says) {
            self.rewards.lock().unwrap().insert(id.to_string(), says);
        }
        /// The reward reads so far, sorted, and forgotten.
        fn take_rewards(&self) -> Vec<String> {
            let mut asked = std::mem::take(&mut *self.asked_rewards.lock().unwrap());
            asked.sort();
            asked
        }
        fn take_gamma(&self) -> Vec<(Listing, Vec<String>)> {
            std::mem::take(&mut *self.asked_gamma.lock().unwrap())
        }
    }

    impl Source for Fake {
        async fn rewards(&self, condition_id: &str) -> Result<Rewards, ReadError> {
            self.asked_rewards.lock().unwrap().push(condition_id.to_string());
            let scripted = self.scripted.lock().unwrap().get_mut(condition_id).and_then(VecDeque::pop_front);
            let (delay, says) = scripted.unwrap_or_else(|| {
                let says = self.rewards.lock().unwrap().get(condition_id).copied().unwrap_or(Says::Listed);
                (*self.delay.lock().unwrap(), says)
            });
            let now = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
            self.most_in_flight.fetch_max(now, Ordering::SeqCst);
            tokio::time::sleep(delay).await;
            self.in_flight.fetch_sub(1, Ordering::SeqCst);
            match says {
                Says::Listed => Ok(listed(condition_id, dec!(10))),
                Says::Ended => Ok(Rewards::Ended),
                Says::Fails => Err(ReadError::Failed(eyre!("HTTP 500"))),
                Says::Throttles => Err(ReadError::Throttled),
                Says::Hangs => std::future::pending().await,
            }
        }

        async fn gamma(&self, ids: Vec<B256>, listing: Listing) -> Result<Vec<(B256, GammaMarket)>> {
            let keys: Vec<String> = ids.iter().map(|id| key_of(*id)).collect();
            self.asked_gamma.lock().unwrap().push((listing, keys.clone()));
            if *self.gamma_down.lock().unwrap() {
                return Err(eyre!("gamma down"));
            }
            let scripted = self.gamma_script.lock().unwrap().pop_front();
            if let Some((delay, has)) = scripted {
                tokio::time::sleep(delay).await;
                if matches!(has, GammaHas::Nothing) {
                    return Ok(Vec::new());
                }
            }
            let (closed, unknown) = (self.closed.lock().unwrap().clone(), self.unknown.lock().unwrap().clone());
            Ok(ids
                .into_iter()
                .zip(keys)
                .filter(|(_, key)| !unknown.contains(key) && closed.contains(key) == (listing == Listing::Closed))
                .map(|(id, _)| (id, gamma_figures(listing == Listing::Closed)))
                .collect())
        }
    }

    fn caches() -> Caches {
        Caches::new()
    }

    /// A time `age` ago, on the caches' clock.
    fn ago(age: Duration) -> std::time::Instant {
        std::time::Instant::now().checked_sub(age).unwrap()
    }

    /// Lets [`RETRY_AFTER`] go by for the failed reads marked `keys`.
    fn wait_out(caches: &Caches, keys: &[String]) {
        for key in keys {
            assert!(caches.failed_recently(key), "{key} is not marked as failed");
            caches.failed.put_at(key, (), ago(RETRY_AFTER + Duration::from_secs(1)));
        }
    }

    /// A deadline no test reaches.
    fn later() -> Instant {
        Instant::now() + Duration::from_secs(15)
    }

    fn is_listed(f: &Figures) -> bool {
        matches!(f.rewards, Read::Known(Rewards::Listed(_)))
    }

    #[test]
    fn an_empty_list_is_ended_a_listed_market_its_figures_and_anything_else_an_error() {
        let a = cid(0xaa);
        let listed = format!(
            r#"{{"data":[{{"condition_id":"{a}","rewards_config":[{{"rate_per_day":3}},{{"rate_per_day":1.5}}],
               "rewards_max_spread":4.5,"rewards_min_size":20}}],"count":1}}"#
        );
        assert!(matches!(read_rewards(&a, 200, REWARDS_ENDED), Ok(Rewards::Ended)));
        for asked in [a.clone(), a.to_uppercase().replacen("0X", "0x", 1)] {
            let Ok(Rewards::Listed(m)) = read_rewards(&asked, 200, &listed) else { panic!("listed, in any case") };
            assert_eq!(m.rewards_config.iter().map(|c| c.rate_per_day).sum::<Decimal>(), dec!(4.5));
            assert_eq!((m.rewards_max_spread, m.rewards_min_size), (dec!(4.5), dec!(20)));
            assert_eq!((m.market_competitiveness, m.tokens.len()), (None, 0));
        }
        assert!(matches!(read_rewards(&a, 429, REWARDS_ENDED), Err(ReadError::Throttled)), "a 429 is not ended");
        let failed = |status: u16, body: &str| matches!(read_rewards(&a, status, body), Err(ReadError::Failed(_)));
        assert!(failed(500, REWARDS_ENDED), "an outage is not ended");
        assert!(failed(200, ""), "no body is not ended");
        assert!(failed(200, "<html>busy</html>"));
        assert!(failed(200, r#"{"count":0}"#), "no list is not ended");
        let other = listed.replace(&a, &cid(0xbb));
        assert!(failed(200, &other), "another market's answer is not ours");
        let no_zone = format!(r#"{{"data":[{{"condition_id":"{a}","rewards_min_size":20}}],"count":1}}"#);
        assert!(failed(200, &no_zone), "an entry without its figures is not read as figures");
    }

    #[test]
    fn polymarkets_saved_reward_answers_read_as_listed_and_ended() {
        let Ok(Rewards::Listed(m)) = read_rewards(PATRIOTS, 200, REWARDS_LISTED) else { panic!("listed") };
        assert_eq!(m.rewards_config.iter().map(|c| c.rate_per_day).sum::<Decimal>(), dec!(15771.428571));
        assert_eq!((m.rewards_max_spread, m.rewards_min_size), (dec!(2.5), dec!(1000)));
        assert_eq!(m.market_competitiveness, Some(dec!(5.894652)));
        let tokens: Vec<(&str, Decimal)> = m.tokens.iter().map(|t| (t.outcome.as_str(), t.price)).collect();
        assert_eq!(tokens, [("Patriots", dec!(0.075)), ("Chiefs", dec!(0.925))]);
        assert!(matches!(read_rewards(ETHEREUM, 200, REWARDS_ENDED), Ok(Rewards::Ended)));
    }

    #[test]
    fn gammas_saved_answers_give_the_figures_of_an_open_and_a_closed_market() {
        let parse = |body: &str| -> Vec<(B256, GammaMarket)> {
            let markets: Vec<Market> = serde_json::from_str(body).unwrap();
            markets.into_iter().map(|m| (m.condition_id.unwrap(), gamma_market(m))).collect()
        };
        let open = parse(GAMMA_OPEN);
        assert_eq!(open.len(), 1);
        assert_eq!(key_of(open[0].0), PATRIOTS);
        assert_eq!(
            open[0].1,
            GammaMarket {
                outcomes: vec![("Patriots".to_string(), dec!(0.105)), ("Chiefs".to_string(), dec!(0.895))],
                spread: Some(dec!(0.01)),
                volume_24hr: Some(dec!(1749148.03752)),
                liquidity: Liquidity::Known(dec!(454251.8313131)),
                ends_at: Some("2026-12-22T01:15:00Z".parse().unwrap()),
                closed: false,
            }
        );
        let closed = parse(GAMMA_CLOSED);
        assert_eq!(key_of(closed[0].0), ETHEREUM);
        assert_eq!(
            closed[0].1,
            GammaMarket {
                outcomes: vec![("Yes".to_string(), dec!(1)), ("No".to_string(), dec!(0))],
                spread: Some(dec!(0.001)),
                volume_24hr: Some(dec!(10)),
                liquidity: Liquidity::Known(dec!(0)),
                ends_at: Some("2026-12-22T03:00:00Z".parse().unwrap()),
                closed: true,
            }
        );
    }

    #[test]
    fn a_gamma_market_without_its_figures_has_none_rather_than_zeros() {
        let bare: Market = serde_json::from_str(r#"{"id":"1","outcomes":"[\"Yes\", \"No\"]"}"#).unwrap();
        assert_eq!(
            gamma_market(bare),
            GammaMarket {
                outcomes: Vec::new(),
                spread: None,
                volume_24hr: None,
                liquidity: Liquidity::Unknown,
                ends_at: None,
                closed: false,
            },
            "outcomes without a price each are left out"
        );
    }

    #[test]
    fn a_gamma_call_names_every_id_fits_them_in_its_limit_and_asks_for_closed_markets_only_when_told() {
        let asked: Vec<B256> = ids(0..100).iter().map(|id| b256(id)).collect();
        let open = gamma_request(asked.clone(), Listing::Open).unwrap();
        assert_eq!((open.limit, open.closed), (Some(100), None));
        assert_eq!(open.condition_ids, asked);
        let closed = gamma_request(asked.clone(), Listing::Closed).unwrap();
        assert_eq!((closed.limit, closed.closed), (Some(100), Some(true)));
        assert_eq!(closed.condition_ids, asked);
    }

    #[tokio::test(start_paused = true)]
    async fn every_market_gets_its_rewards_and_its_gamma_figures() {
        let (fake, asked) = (Fake::default(), ids(0..3));
        let found = load_from(&caches(), &fake, &asked, later()).await;
        assert_eq!(found.len(), 3);
        for id in &asked {
            let Read::Known(Rewards::Listed(m)) = &found[id].rewards else { panic!("{id} listed") };
            assert_eq!(&m.condition_id, id);
            assert_eq!(found[id].gamma, Read::Known(Gamma::Found(gamma_figures(false))));
        }
        assert_eq!(fake.take_rewards(), asked, "one reward read per market");
        assert_eq!(fake.take_gamma(), [(Listing::Open, asked.clone())], "one Gamma call for them all");
    }

    #[tokio::test(start_paused = true)]
    async fn a_second_load_within_the_ttl_makes_no_calls() {
        let (fake, caches) = (Fake::default().says(&cid(1), Says::Ended).unknown(&cid(2)).closed(&cid(3)), caches());
        let asked = ids(0..4);
        let first = load_from(&caches, &fake, &asked, later()).await;
        assert_eq!(fake.take_rewards().len(), 4);
        assert_eq!(fake.take_gamma().len(), 2);
        let second = load_from(&caches, &fake, &asked, later()).await;
        assert_eq!((fake.take_rewards(), fake.take_gamma()), (Vec::new(), Vec::new()), "all from the cache");
        for id in &asked {
            assert_eq!(is_listed(&first[id]), is_listed(&second[id]), "{id}");
            assert_eq!(first[id].gamma, second[id].gamma, "{id}");
        }
        assert!(matches!(second[&cid(1)].rewards, Read::Known(Rewards::Ended)), "an ended answer is cached too");
        assert_eq!(second[&cid(2)].gamma, Read::Known(Gamma::Missing), "and a market Gamma lacks");
        // Only what is new is asked for.
        let mut more = asked.clone();
        more.push(cid(9));
        load_from(&caches, &fake, &more, later()).await;
        assert_eq!(fake.take_rewards(), [cid(9)]);
        assert_eq!(fake.take_gamma(), [(Listing::Open, vec![cid(9)])]);
    }

    #[tokio::test(start_paused = true)]
    async fn an_answer_past_its_ttl_is_read_again() {
        let (fake, caches) = (Fake::default(), caches());
        let asked = ids(0..2);
        load_from(&caches, &fake, &asked, later()).await;
        let old = ago(TTL + Duration::from_secs(1));
        caches.rewards.put_at(&cid(0), Rewards::Ended, old);
        caches.gamma.put_at(&cid(1), Gamma::Missing, old);
        fake.take_rewards();
        fake.take_gamma();
        let found = load_from(&caches, &fake, &asked, later()).await;
        assert!(is_listed(&found[&cid(0)]), "the old answer is not shown");
        assert_eq!(found[&cid(1)].gamma, Read::Known(Gamma::Found(gamma_figures(false))));
        assert_eq!(fake.take_rewards(), [cid(0)]);
        assert_eq!(fake.take_gamma(), [(Listing::Open, vec![cid(1)])]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_market_out_of_the_program_is_ended_and_a_closed_one_is_found_among_gammas_closed() {
        let (gone, shut) = (cid(1), cid(2));
        let fake = Fake::default().says(&gone, Says::Ended).says(&shut, Says::Ended).closed(&shut);
        let asked = ids(0..3);
        let found = load_from(&caches(), &fake, &asked, later()).await;
        assert!(is_listed(&found[&cid(0)]));
        assert!(matches!(found[&gone].rewards, Read::Known(Rewards::Ended)));
        assert_eq!(found[&gone].gamma, Read::Known(Gamma::Found(gamma_figures(false))), "still open on Gamma");
        assert!(matches!(found[&shut].rewards, Read::Known(Rewards::Ended)));
        assert_eq!(found[&shut].gamma, Read::Known(Gamma::Found(gamma_figures(true))));
        assert_eq!(
            fake.take_gamma(),
            [(Listing::Open, asked.clone()), (Listing::Closed, vec![shut.clone()])],
            "only the market the open answer lacked is asked for among the closed"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_market_gamma_has_neither_open_nor_closed_is_missing_not_unread() {
        let fake = Fake::default().unknown(&cid(1));
        let found = load_from(&caches(), &fake, &ids(0..2), later()).await;
        assert_eq!(found[&cid(1)].gamma, Read::Known(Gamma::Missing));
        assert!(is_listed(&found[&cid(1)]), "its rewards are read all the same");
        assert_eq!(found[&cid(0)].gamma, Read::Known(Gamma::Found(gamma_figures(false))));
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_reward_read_is_unread_for_that_market_alone_and_left_alone_for_a_while() {
        let caches = caches();
        let fake = Fake::default().says(&cid(1), Says::Fails);
        let asked = ids(0..3);
        let found = load_from(&caches, &fake, &asked, later()).await;
        assert_eq!(found.len(), 3, "the failed market is still in the answer");
        assert!(matches!(found[&cid(1)].rewards, Read::Unread), "failed is unread, never ended");
        assert_eq!(found[&cid(1)].gamma, Read::Known(Gamma::Found(gamma_figures(false))), "Gamma's figures stand");
        assert!(is_listed(&found[&cid(0)]) && is_listed(&found[&cid(2)]));
        assert_eq!(fake.take_rewards(), asked);

        // Opened again at once: the failed read is not sent again.
        let again = load_from(&caches, &fake, &asked, later()).await;
        assert!(matches!(again[&cid(1)].rewards, Read::Unread));
        assert_eq!(fake.take_rewards(), Vec::<String>::new());

        // Once the failure has aged, the next load asks again, and only for it.
        wait_out(&caches, &[rewards_key(&cid(1))]);
        fake.set(&cid(1), Says::Listed);
        let healed = load_from(&caches, &fake, &asked, later()).await;
        assert!(is_listed(&healed[&cid(1)]));
        assert_eq!(fake.take_rewards(), [cid(1)]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_gamma_call_leaves_its_markets_unread_and_is_left_alone_for_a_while() {
        let caches = caches();
        let fake = Fake::default().gamma_down();
        let asked = ids(0..2);
        let found = load_from(&caches, &fake, &asked, later()).await;
        for id in &asked {
            assert_eq!(found[id].gamma, Read::Unread, "{id}: a failed call is unread, not missing");
            assert!(is_listed(&found[id]), "{id}: the rewards stand");
        }
        assert_eq!(fake.take_gamma().len(), 1, "the closed list is not asked about markets the open call failed on");
        load_from(&caches, &fake, &asked, later()).await;
        assert_eq!(fake.take_gamma(), Vec::new(), "not asked again at once");
        wait_out(&caches, &[gamma_key(&cid(0)), gamma_key(&cid(1))]);
        *fake.gamma_down.lock().unwrap() = false;
        let healed = load_from(&caches, &fake, &asked, later()).await;
        assert_eq!(healed[&cid(0)].gamma, Read::Known(Gamma::Found(gamma_figures(false))));
        assert_eq!(fake.take_gamma(), [(Listing::Open, asked.clone())]);
    }

    #[tokio::test(start_paused = true)]
    async fn when_nothing_answers_every_market_is_still_there_unread() {
        let asked = ids(0..5);
        let mut fake = Fake::default().gamma_down();
        for id in &asked {
            fake = fake.says(id, Says::Fails);
        }
        let found = load_from(&caches(), &fake, &asked, later()).await;
        assert_eq!(found.len(), 5);
        assert!(found.values().all(|f| matches!(f.rewards, Read::Unread) && f.gamma == Read::Unread));
    }

    #[tokio::test(start_paused = true)]
    async fn a_read_that_never_answers_is_given_up_after_its_own_time_limit() {
        let fake = Fake::default().says(&cid(1), Says::Hangs);
        let started = Instant::now();
        let found = load_from(&caches(), &fake, &ids(0..3), started + Duration::from_secs(60)).await;
        assert_eq!(started.elapsed(), READ_LIMIT, "the hung read holds the load for its limit, no longer");
        assert!(matches!(found[&cid(1)].rewards, Read::Unread));
        assert!(is_listed(&found[&cid(0)]) && is_listed(&found[&cid(2)]));
    }

    /// The deadline is one for the whole load: what was read by then is
    /// kept (and cached), the rest is unread, and the next load asks only
    /// for the rest.
    #[tokio::test(start_paused = true)]
    async fn the_deadline_keeps_what_was_read_and_leaves_the_rest_unread() {
        let caches = caches();
        // 1s a read, 8 at a time: 24 of 40 are read in the 3.5s there are.
        let fake = Fake::default().slow(Duration::from_secs(1));
        let asked = ids(0..40);
        let started = Instant::now();
        let found = load_from(&caches, &fake, &asked, started + Duration::from_millis(3500)).await;
        assert_eq!(started.elapsed(), Duration::from_millis(3500), "the load ends on its deadline");
        assert_eq!(found.len(), 40);
        let read: Vec<&String> = asked.iter().filter(|id| is_listed(&found[*id])).collect();
        assert_eq!(read.len(), 3 * IN_FLIGHT);
        assert!(asked.iter().all(|id| is_listed(&found[id]) || matches!(found[id].rewards, Read::Unread)));
        assert!(found.values().all(|f| matches!(f.gamma, Read::Known(Gamma::Found(_)))), "Gamma was quick");
        assert_eq!(fake.in_flight.load(Ordering::SeqCst), 4 * IN_FLIGHT - 3 * IN_FLIGHT, "cut off, never finished");
        let sent = fake.take_rewards();
        assert_eq!(sent.len(), 4 * IN_FLIGHT, "nothing is sent past the deadline");

        // The next load reads only what the deadline cut off: a read that
        // ran out of time is not a failure to leave alone.
        let found = load_from(&caches, &fake, &asked, later()).await;
        assert!(asked.iter().all(|id| is_listed(&found[id])));
        let mut expected: Vec<String> = asked.iter().filter(|id| !read.contains(id)).cloned().collect();
        expected.sort();
        assert_eq!(fake.take_rewards(), expected);
    }

    #[tokio::test(start_paused = true)]
    async fn a_deadline_already_past_sends_nothing_new_and_still_answers_from_the_cache() {
        let (fake, caches) = (Fake::default().slow(Duration::from_millis(5)), caches());
        load_from(&caches, &fake, &ids(0..1), later()).await;
        fake.take_rewards();
        fake.take_gamma();
        let found = load_from(&caches, &fake, &ids(0..2), Instant::now()).await;
        assert!(is_listed(&found[&cid(0)]), "cached");
        assert!(matches!(found[&cid(1)].rewards, Read::Unread));
        assert_eq!(found[&cid(1)].gamma, Read::Unread);
        assert_eq!((fake.take_rewards(), fake.take_gamma()), (Vec::new(), Vec::new()), "nothing is started");
    }

    /// A full watchlist: no more than [`IN_FLIGHT`] reward reads at once,
    /// and Gamma asked a hundred ids a call.
    #[tokio::test(start_paused = true)]
    async fn a_full_watchlist_is_read_a_few_markets_at_a_time_and_gamma_in_batches() {
        let fake = Fake::default().slow(Duration::from_millis(50));
        let mut asked = ids(0..200);
        asked.push(cid(0));
        let found = load_from(&caches(), &fake, &asked, later()).await;
        assert_eq!(found.len(), 200);
        assert!(found.values().all(is_listed));
        assert_eq!(fake.most_in_flight.load(Ordering::SeqCst), IN_FLIGHT);
        assert_eq!(fake.take_rewards().len(), 200, "a market named twice is read once");
        let mut sizes: Vec<(Listing, usize)> = fake.take_gamma().iter().map(|(l, ids)| (*l, ids.len())).collect();
        sizes.sort_by_key(|(_, n)| *n);
        assert_eq!(sizes, [(Listing::Open, 100), (Listing::Open, 100)]);
    }

    /// A 429 stops the reward reads at once, for this load and the ones
    /// right after: the markets not read are unread, and Gamma is still read.
    #[tokio::test(start_paused = true)]
    async fn a_429_stops_the_reward_reads_for_a_while() {
        let caches = caches();
        let mut fake = Fake::default().slow(Duration::from_millis(10));
        let asked = ids(0..40);
        for id in &asked {
            fake = fake.says(id, Says::Throttles);
        }
        let found = load_from(&caches, &fake, &asked, later()).await;
        assert!(found.values().all(|f| matches!(f.rewards, Read::Unread)));
        assert!(found.values().all(|f| matches!(f.gamma, Read::Known(Gamma::Found(_)))));
        assert_eq!(fake.take_rewards().len(), IN_FLIGHT, "only the reads already out when the 429 came");

        for id in &asked {
            fake.set(id, Says::Listed);
        }
        let again = load_from(&caches, &fake, &asked, later()).await;
        assert!(again.values().all(|f| matches!(f.rewards, Read::Unread)));
        assert_eq!(fake.take_rewards(), Vec::<String>::new(), "no reward read while it cools down");

        wait_out(&caches, &[THROTTLED.to_string()]);
        let healed = load_from(&caches, &fake, &asked, later()).await;
        assert!(healed.values().all(is_listed));
        assert_eq!(fake.take_rewards().len(), 40);
    }

    /// Two loads can read a market at once and hear back out of order. The
    /// cache keeps the answer asked for last, whichever arrives last: here
    /// the first read is slow and says what was true when it was asked (out
    /// of the program), the second is asked a second later and hears of the
    /// listing at once.
    #[tokio::test(start_paused = true)]
    async fn an_older_reward_answer_arriving_late_does_not_replace_a_newer_one() {
        let (caches, id) = (caches(), cid(1));
        let fake =
            Fake::default().then(&id, Duration::from_secs(2), Says::Ended).then(&id, Duration::ZERO, Says::Listed);
        let asked = vec![id.clone()];
        let (older, newer) = tokio::join!(load_from(&caches, &fake, &asked, later()), async {
            tokio::time::sleep(Duration::from_secs(1)).await;
            load_from(&caches, &fake, &asked, later()).await
        });
        assert!(matches!(older[&id].rewards, Read::Known(Rewards::Ended)), "each load shows what it heard");
        assert!(is_listed(&newer[&id]));
        assert_eq!(fake.take_rewards().len(), 2, "both loads read the market");

        let after = load_from(&caches, &fake, &asked, later()).await;
        assert!(is_listed(&after[&id]), "the older answer came last and must not stand for the TTL");
        assert_eq!(fake.take_rewards(), Vec::<String>::new(), "answered from the cache");
    }

    /// The same for Gamma: a slow call that has the market neither open nor
    /// closed must not replace the answer of a call made after it.
    #[tokio::test(start_paused = true)]
    async fn an_older_gamma_answer_arriving_late_does_not_replace_a_newer_one() {
        let (caches, id) = (caches(), cid(1));
        // The first load's open call, the second load's, then the first load's closed call.
        let fake = Fake::default()
            .then_gamma(Duration::from_secs(2), GammaHas::Nothing)
            .then_gamma(Duration::ZERO, GammaHas::Markets)
            .then_gamma(Duration::ZERO, GammaHas::Nothing);
        let asked = vec![id.clone()];
        let (older, newer) = tokio::join!(load_from(&caches, &fake, &asked, later()), async {
            tokio::time::sleep(Duration::from_secs(1)).await;
            load_from(&caches, &fake, &asked, later()).await
        });
        assert_eq!(older[&id].gamma, Read::Known(Gamma::Missing), "each load shows what it heard");
        assert_eq!(newer[&id].gamma, Read::Known(Gamma::Found(gamma_figures(false))));
        assert_eq!(fake.take_gamma().len(), 3);

        let after = load_from(&caches, &fake, &asked, later()).await;
        assert_eq!(after[&id].gamma, Read::Known(Gamma::Found(gamma_figures(false))), "the older answer came last");
        assert_eq!(fake.take_gamma(), Vec::new(), "answered from the cache");
    }

    /// The bound on reward reads is one for all loads: two tabs opened at
    /// once read no more markets at a time than one does.
    #[tokio::test(start_paused = true)]
    async fn two_loads_at_once_share_the_bound_on_reward_reads() {
        let (caches, fake) = (caches(), Fake::default().slow(Duration::from_millis(50)));
        let (one, other) = (ids(0..40), ids(100..140));
        let (first, second) =
            tokio::join!(load_from(&caches, &fake, &one, later()), load_from(&caches, &fake, &other, later()));
        assert!(first.len() == 40 && first.values().all(is_listed));
        assert!(second.len() == 40 && second.values().all(is_listed));
        assert_eq!(fake.most_in_flight.load(Ordering::SeqCst), IN_FLIGHT);
        assert_eq!(fake.take_rewards().len(), 80);
    }

    /// The same watchlist opened twice at once: the load that waits its turn
    /// finds the other's answers in the cache and reads nothing twice.
    #[tokio::test(start_paused = true)]
    async fn a_load_waiting_its_turn_uses_what_another_load_read_meanwhile() {
        let (caches, fake) = (caches(), Fake::default().slow(Duration::from_millis(50)));
        let asked = ids(0..40);
        let (first, second) =
            tokio::join!(load_from(&caches, &fake, &asked, later()), load_from(&caches, &fake, &asked, later()));
        assert!(first.len() == 40 && first.values().all(is_listed));
        assert!(second.len() == 40 && second.values().all(is_listed));
        assert_eq!(fake.take_rewards(), asked, "each market is read once");
        assert_eq!(fake.most_in_flight.load(Ordering::SeqCst), IN_FLIGHT);
    }

    /// A 429 heard by one load stops the reads another load has not sent
    /// yet: the answers already on their way are kept, nothing new goes out.
    #[tokio::test(start_paused = true)]
    async fn a_429_heard_by_one_load_stops_the_reads_another_has_not_sent_yet() {
        let caches = caches();
        let throttled = cid(100);
        // 1s a read; the other load's one read is refused 0.1s after it goes out.
        let fake =
            Fake::default().slow(Duration::from_secs(1)).then(&throttled, Duration::from_millis(100), Says::Throttles);
        let (many, one) = (ids(0..40), vec![throttled.clone()]);
        let (running, refused) =
            tokio::join!(load_from(&caches, &fake, &many, later()), load_from(&caches, &fake, &one, later()));
        assert!(matches!(refused[&throttled].rewards, Read::Unread));
        // The running load had 8 answers when the refused read took its
        // turn, and 7 more reads out when the 429 came.
        let read = many.iter().filter(|id| is_listed(&running[*id])).count();
        assert_eq!(read, 2 * IN_FLIGHT - 1, "the reads already out are kept");
        assert!(many.iter().all(|id| is_listed(&running[id]) || matches!(running[id].rewards, Read::Unread)));
        assert_eq!(fake.take_rewards().len(), 2 * IN_FLIGHT, "nothing goes out after the 429");
        assert!(
            running.values().all(|f| matches!(f.gamma, Read::Known(Gamma::Found(_)))),
            "Gamma is read all the same"
        );
    }

    /// One HTTP answer from a listener on this machine: `status`, a body
    /// promised to be `promised` bytes long, `body`, then the connection is
    /// closed. Returns the base URL.
    async fn answering(status: &'static str, promised: usize, body: &'static str) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/rewards/markets", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let (mut request, mut buf) = (Vec::new(), [0u8; 1024]);
            while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                match sock.read(&mut buf).await {
                    Ok(0) | Err(_) => return,
                    Ok(n) => request.extend_from_slice(&buf[..n]),
                }
            }
            let answer = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {promised}\r\nConnection: close\r\n\r\n{body}"
            );
            sock.write_all(answer.as_bytes()).await.unwrap();
            sock.shutdown().await.unwrap();
        });
        base
    }

    /// A 429 says all it has to in its status line. Its body may never
    /// arrive whole, and the cool-down must not be lost with it.
    #[tokio::test]
    async fn a_429_is_a_429_even_when_its_body_cannot_be_read() {
        let http = reqwest::Client::builder().timeout(Duration::from_secs(5)).build().unwrap();
        let id = cid(1);
        // 500 bytes promised, a few sent.
        let base = answering("429 Too Many Requests", 500, r#"{"error":"#).await;
        let read = read_program(&http, &base, &id).await;
        assert!(matches!(read, Err(ReadError::Throttled)), "{read:?}");
        let base = answering("200 OK", 500, r#"{"data":[]"#).await;
        let read = read_program(&http, &base, &id).await;
        assert!(matches!(read, Err(ReadError::Failed(_))), "a cut 200 is neither an answer nor a 429: {read:?}");
        let base = answering("200 OK", REWARDS_ENDED.len(), REWARDS_ENDED).await;
        let read = read_program(&http, &base, &id).await;
        assert!(matches!(read, Ok(Rewards::Ended)), "the listener's whole answers are read: {read:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn text_that_is_not_a_condition_id_never_goes_out() {
        let fake = Fake::default();
        let asked = vec!["0x123".to_string(), "x/../y?z=1".to_string()];
        let found = load_from(&caches(), &fake, &asked, later()).await;
        assert_eq!(found.len(), 2);
        assert!(found.values().all(|f| matches!(f.rewards, Read::Unread) && f.gamma == Read::Unread));
        assert_eq!((fake.take_rewards(), fake.take_gamma()), (Vec::new(), Vec::new()));
    }

    #[tokio::test(start_paused = true)]
    async fn no_markets_means_no_calls() {
        let fake = Fake::default();
        assert!(load_from(&caches(), &fake, &[], later()).await.is_empty());
        assert_eq!((fake.take_rewards(), fake.take_gamma()), (Vec::new(), Vec::new()));
    }
}

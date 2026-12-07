//! Browse reward-eligible markets via `GET /rewards/markets/multi` — public,
//! unauthenticated, purpose-built search/sort/filter/pagination. Not wrapped
//! by the SDK (which only wraps `/rewards/markets/current`), so this is a
//! plain `reqwest` call rather than a gap to work around.
//!
//! Find Markets' filters come in two kinds. Category, first-outcome price and
//! 24h volume go upstream, so Polymarket's cursor stays exact. The rest
//! (daily reward, min size, time left, farmed, $0 pools, liquidity, and the end
//! date passed) are checked here on the rows that come back, so [`scan`] reads
//! on through whole pages until a page's worth match, the list ends or a cap
//! is hit.

use chrono::{DateTime, TimeDelta, Utc};
use eyre::Result;
use rust_decimal::Decimal;
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use super::market_liquidity::Liquidity;

const REWARDS_MULTI_URL: &str = "https://clob.polymarket.com/rewards/markets/multi";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
/// Polymarket's "no more pages" cursor (base64 of "-1").
pub const TERMINAL_CURSOR: &str = "LTE=";
/// Polymarket's first-page cursor (base64 of "0").
pub const INITIAL_CURSOR: &str = "MA==";

#[derive(Debug, Deserialize, Clone)]
pub struct RewardsMultiResponse {
    pub count: u32,
    pub next_cursor: Option<String>,
    pub data: Vec<RewardsMultiMarket>,
}

#[derive(Debug, Deserialize, Clone)]
pub struct RewardsMultiMarket {
    pub condition_id: String,
    pub event_slug: String,
    pub market_slug: String,
    pub image: Option<String>,
    pub one_day_price_change: Option<Decimal>,
    pub question: String,
    pub rewards_max_spread: Decimal,
    pub rewards_min_size: Decimal,
    pub spread: Decimal,
    pub end_date: Option<String>,
    pub volume_24hr: Option<Decimal>,
    #[serde(default)]
    pub tokens: Vec<RewardsMultiToken>,
    #[serde(default)]
    pub rewards_config: Vec<RewardsMultiConfig>,
}

impl RewardsMultiMarket {
    /// USDC per day across the market's reward programs.
    pub fn daily_pool(&self) -> Decimal {
        self.rewards_config.iter().map(|c| c.rate_per_day).sum()
    }

    /// The market's end date, when it has one in a format we can read.
    pub fn ends_at(&self) -> Option<DateTime<Utc>> {
        self.end_date.as_deref().and_then(parse_end_date)
    }
}

/// The rewards API sends Postgres-style timestamps ("2029-01-01 04:59:00+00");
/// accept those and RFC 3339.
pub fn parse_end_date(s: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(s)
        .or_else(|_| DateTime::parse_from_str(&format!("{s}00"), "%Y-%m-%d %H:%M:%S%z"))
        .ok()
        .map(|d| d.with_timezone(&Utc))
}

#[derive(Debug, Deserialize, Clone)]
pub struct RewardsMultiToken {
    pub token_id: String,
    pub outcome: String,
    pub price: Decimal,
}

#[derive(Debug, Deserialize, Clone)]
pub struct RewardsMultiConfig {
    pub rate_per_day: Decimal,
}

/// A category Find Markets can filter on. Polymarket's `tag_slug` was checked
/// to return markets for each of these (December 2026). An unknown slug returns
/// nothing rather than an error, so no other text goes upstream.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Category {
    Crypto,
    Politics,
    Sports,
    Finance,
    Geopolitics,
    Tech,
    Economy,
    Elections,
    World,
    Weather,
    PopCulture,
}

impl Category {
    pub const ALL: [Self; 11] = [
        Self::Crypto,
        Self::Politics,
        Self::Sports,
        Self::Finance,
        Self::Geopolitics,
        Self::Tech,
        Self::Economy,
        Self::Elections,
        Self::World,
        Self::Weather,
        Self::PopCulture,
    ];

    pub fn slug(self) -> &'static str {
        match self {
            Self::Crypto => "crypto",
            Self::Politics => "politics",
            Self::Sports => "sports",
            Self::Finance => "finance",
            Self::Geopolitics => "geopolitics",
            Self::Tech => "tech",
            Self::Economy => "economy",
            Self::Elections => "elections",
            Self::World => "world",
            Self::Weather => "weather",
            Self::PopCulture => "pop-culture",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Crypto => "Crypto",
            Self::Politics => "Politics",
            Self::Sports => "Sports",
            Self::Finance => "Finance",
            Self::Geopolitics => "Geopolitics",
            Self::Tech => "Tech",
            Self::Economy => "Economy",
            Self::Elections => "Elections",
            Self::World => "World",
            Self::Weather => "Weather",
            Self::PopCulture => "Pop culture",
        }
    }

    pub fn from_slug(slug: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|c| c.slug() == slug)
    }
}

/// One request for the listing. `order_by`: one of "rate_per_day" |
/// "competitiveness" | "spread" | "volume_24hr" | "one_day_price_change" |
/// "end_date" | "question" | ... per the official API reference. `position`:
/// "ASC" | "DESC". Polymarket applies the filters itself, so the cursor stays
/// exact inside the filtered list.
#[derive(Debug, Default, Clone)]
pub struct BrowseQuery {
    pub q: Option<String>,
    pub order_by: Option<String>,
    pub position: Option<String>,
    pub page_size: Option<u32>,
    pub next_cursor: Option<String>,
    /// Markets in any of these.
    pub categories: Vec<Category>,
    /// Bounds on the first outcome's price ("Yes" on most markets), as prices
    /// (0.3, not 30¢). Inclusive.
    pub min_price: Option<Decimal>,
    pub max_price: Option<Decimal>,
    pub min_volume_24hr: Option<Decimal>,
}

impl BrowseQuery {
    /// The query string Polymarket gets, in a fixed order. Each category is
    /// its own `tag_slug`: Polymarket reads repeats as "any of".
    pub fn pairs(&self) -> Vec<(&'static str, String)> {
        let mut pairs = Vec::new();
        if let Some(q) = &self.q {
            pairs.push(("q", q.clone()));
        }
        if let Some(v) = &self.order_by {
            pairs.push(("order_by", v.clone()));
        }
        if let Some(v) = &self.position {
            pairs.push(("position", v.clone()));
        }
        if let Some(v) = self.page_size {
            pairs.push(("page_size", v.to_string()));
        }
        pairs.extend(self.categories.iter().map(|c| ("tag_slug", c.slug().to_string())));
        for (key, v) in
            [("min_price", self.min_price), ("max_price", self.max_price), ("min_volume_24hr", self.min_volume_24hr)]
        {
            if let Some(v) = v {
                pairs.push((key, v.normalize().to_string()));
            }
        }
        if let Some(v) = &self.next_cursor {
            pairs.push(("next_cursor", v.clone()));
        }
        pairs
    }

    /// Cache key for this exact request: two queries share it only when
    /// Polymarket would get the same query string.
    pub fn cache_key(&self) -> String {
        format!("{:?}", self.pairs())
    }

    fn by_rewards_high_to_low(&self) -> bool {
        self.order_by.as_deref() == Some("rate_per_day") && self.position.as_deref() == Some("DESC")
    }
}

/// One shared client (connection pool + TLS config) for every browse request.
/// Holds the build error text instead of panicking; each request reports it.
static HTTP: std::sync::LazyLock<Result<reqwest::Client, String>> =
    std::sync::LazyLock::new(|| reqwest::Client::builder().timeout(REQUEST_TIMEOUT).build().map_err(|e| e.to_string()));

pub async fn browse(query: &BrowseQuery) -> Result<RewardsMultiResponse> {
    let http = HTTP.as_ref().map_err(|e| eyre::eyre!("HTTP client unavailable: {e}"))?;
    let resp = http.get(REWARDS_MULTI_URL).query(&query.pairs()).send().await?.error_for_status()?;
    Ok(resp.json().await?)
}

// ── Filters checked on the rows ─────────────────────────────────────────────

/// An inclusive range with at least one end set, its minimum no higher than
/// its maximum.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Band {
    min: Option<Decimal>,
    max: Option<Decimal>,
}

/// A range whose minimum is above its maximum.
#[derive(Debug, PartialEq, Eq)]
pub struct Inverted;

impl Band {
    /// `None` when neither end is set.
    pub fn new(min: Option<Decimal>, max: Option<Decimal>) -> Result<Option<Self>, Inverted> {
        match (min, max) {
            (None, None) => Ok(None),
            (Some(lo), Some(hi)) if lo > hi => Err(Inverted),
            _ => Ok(Some(Self { min, max })),
        }
    }

    pub fn min(&self) -> Option<Decimal> {
        self.min
    }

    pub fn max(&self) -> Option<Decimal> {
        self.max
    }

    pub fn contains(&self, v: Decimal) -> bool {
        self.min.is_none_or(|lo| v >= lo) && self.max.is_none_or(|hi| v <= hi)
    }
}

/// The least time a market must have before its end date.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MinTimeLeft {
    Day,
    Week,
    Month,
}

impl MinTimeLeft {
    pub const ALL: [Self; 3] = [Self::Day, Self::Week, Self::Month];

    pub fn days(self) -> i64 {
        match self {
            Self::Day => 1,
            Self::Week => 7,
            Self::Month => 30,
        }
    }
}

/// Markets whose reward pool pays nothing today.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ZeroRewards {
    #[default]
    Hide,
    Show,
}

/// Markets you already farm.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Farmed {
    #[default]
    Show,
    Hide,
}

/// The filters Polymarket can't apply, checked on each row that comes back.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RowFilters {
    /// USDC per day across the market's reward programs.
    pub min_daily_reward: Option<Decimal>,
    /// Largest acceptable reward min size, in shares.
    pub max_min_size: Option<Decimal>,
    /// A market without an end date passes.
    pub min_time_left: Option<MinTimeLeft>,
    pub farmed: Farmed,
    pub zero_rewards: ZeroRewards,
    /// Gamma's liquidity, in USDC. A market Gamma has no figure for fails it.
    pub liquidity: Option<Band>,
}

impl RowFilters {
    /// Every filter but liquidity, which needs a Gamma lookup. `farmed` holds
    /// condition ids in lowercase. A market past its end date can't be farmed,
    /// so it fails whatever the filters (the listing still has finished games).
    pub fn keeps(&self, m: &RewardsMultiMarket, farmed: &[String], now: DateTime<Utc>) -> bool {
        let short_of_time = |left: MinTimeLeft| m.ends_at().is_some_and(|end| end - now < TimeDelta::days(left.days()));
        !m.ends_at().is_some_and(|end| end <= now)
            && !self.below_reward_floor(m)
            && !self.max_min_size.is_some_and(|max| m.rewards_min_size > max)
            && !self.min_time_left.is_some_and(short_of_time)
            && !(self.farmed == Farmed::Hide && farmed.contains(&m.condition_id.to_lowercase()))
    }

    /// The row pays less than the reward filters ask: nothing while $0 pools
    /// are hidden, or under the minimum.
    fn below_reward_floor(&self, m: &RewardsMultiMarket) -> bool {
        let pool = m.daily_pool();
        (self.zero_rewards == ZeroRewards::Hide && pool <= Decimal::ZERO)
            || self.min_daily_reward.is_some_and(|min| pool < min)
    }
}

// ── Reading on until a page's worth match ────────────────────────────────────

/// Matches one request tries to show.
pub const SCAN_TARGET: u32 = 30;
/// Most markets one request checks while filling a page.
pub const SCAN_CAP: u32 = 1_500;
/// Most listing pages one request reads. A page's rows that pass the row
/// filters cost at most one Gamma call per 100, so a request makes at most 6
/// listing calls and 21 Gamma calls: far below Polymarket's limits of 200 and
/// 300 per 10 s.
pub const MAX_PAGES: u32 = 6;
/// The first page of every request: a view whose first rows all pass (say,
/// the default view when they all pay and none has ended) is this one call.
pub const FIRST_PAGE: u32 = 30;
/// Polymarket's largest page.
const LARGEST_PAGE: u32 = 500;
/// Later pages grow with how thin the matches are; few sizes, so pages a
/// different filter already read are often in the cache.
const PAGE_SIZES: [u32; 4] = [FIRST_PAGE, 100, 250, LARGEST_PAGE];

pub struct ScanRequest<'a> {
    /// Search, sort and listing filters, and the cursor to start at. The page
    /// size is chosen per page.
    pub query: BrowseQuery,
    pub filters: &'a RowFilters,
    /// Condition ids of the markets you farm, in lowercase.
    pub farmed: &'a [String],
    pub now: DateTime<Utc>,
    /// Every call this request makes must be done by then.
    pub deadline: tokio::time::Instant,
}

pub struct ScanRow {
    pub market: RewardsMultiMarket,
    /// `None` when it wasn't looked up (Gamma failed or ran out of time).
    pub liquidity: Option<Liquidity>,
}

/// Why a request stopped reading.
#[derive(Debug, PartialEq, Eq)]
pub enum ScanEnd {
    /// A page's worth matched.
    Filled,
    /// No more rows, or none left that can match: under daily rewards high to
    /// low, the first row below the reward filters means all after it are too.
    Exhausted,
    /// [`SCAN_CAP`] markets or [`MAX_PAGES`] pages read.
    Capped,
    /// A later page failed or ran out of time; the cursor points at it.
    Interrupted(String),
}

/// Whether the liquidity filter was applied.
#[derive(Debug, PartialEq, Eq)]
pub enum LiquidityFilter {
    Off,
    Applied,
    /// Gamma failed: the rows are not filtered by liquidity at all.
    NotApplied(String),
}

pub struct Scan {
    pub rows: Vec<ScanRow>,
    pub checked: u32,
    pub shown: u32,
    /// Failed a filter, liquidity included.
    pub hidden: u32,
    /// Passed every other filter, but Gamma has no liquidity for them.
    pub no_liquidity_data: u32,
    /// Where the next request starts; `None` when nothing is left.
    pub next_cursor: Option<String>,
    pub end: ScanEnd,
    pub liquidity_filter: LiquidityFilter,
    /// Why the shown rows have no liquidity figures, when Gamma failed.
    pub liquidity_error: Option<String>,
}

#[derive(Debug)]
pub enum ScanError {
    Failed(eyre::Report),
    TimedOut,
}

/// Read listing pages from `req.query`'s cursor, keeping the rows that pass
/// every filter, until [`SCAN_TARGET`] match, the list ends, [`SCAN_CAP`]
/// markets or [`MAX_PAGES`] pages are read, or a later page fails. Pages are
/// read whole, so the next request starts at Polymarket's own cursor. A
/// market the listing repeats (it can shift between pages) is checked once,
/// but every row read counts toward the cap. The shown rows get their
/// liquidity too. Only a failed first page is an error.
pub async fn scan<P, PF, L, LF>(req: ScanRequest<'_>, fetch_page: P, lookup_liquidity: L) -> Result<Scan, ScanError>
where
    P: Fn(BrowseQuery) -> PF,
    PF: Future<Output = Result<Arc<RewardsMultiResponse>>>,
    L: Fn(Vec<String>) -> LF,
    LF: Future<Output = Result<HashMap<String, Liquidity>>>,
{
    let band = req.filters.liquidity;
    let floor_ends_list = req.query.by_rewards_high_to_low();
    let mut cursor = req.query.next_cursor.clone();
    // `read` counts every row for the work cap; `checked` counts markets once.
    let (mut read, mut checked, mut pages) = (0u32, 0u32, 0u32);
    let mut seen: HashSet<String> = HashSet::new();
    let mut candidates: Vec<ScanRow> = Vec::new();
    let mut liquidity_error: Option<String> = None;
    let end = loop {
        let size = next_page_size(read, matches(&candidates, band, liquidity_error.is_some()));
        let query = BrowseQuery { page_size: Some(size), next_cursor: cursor.clone(), ..req.query.clone() };
        let page = match tokio::time::timeout_at(req.deadline, fetch_page(query)).await {
            Ok(Ok(page)) => page,
            Ok(Err(e)) if pages == 0 => return Err(ScanError::Failed(e)),
            Err(_) if pages == 0 => return Err(ScanError::TimedOut),
            Ok(Err(e)) => break ScanEnd::Interrupted(e.to_string()),
            Err(_) => break ScanEnd::Interrupted("Polymarket took too long to answer".to_string()),
        };
        pages += 1;
        let first_new = candidates.len();
        let mut past_floor = false;
        for m in &page.data {
            read = read.saturating_add(1);
            if !seen.insert(m.condition_id.to_lowercase()) {
                continue;
            }
            checked = checked.saturating_add(1);
            // Past the floor every row fails it: counted, not evaluated.
            if past_floor {
                continue;
            }
            if req.filters.keeps(m, req.farmed, req.now) {
                candidates.push(ScanRow { market: m.clone(), liquidity: None });
            } else if floor_ends_list && req.filters.below_reward_floor(m) {
                past_floor = true;
            }
        }
        if band.is_some() && liquidity_error.is_none() {
            if let Some(new) = candidates.get_mut(first_new..) {
                liquidity_error = attach_liquidity(new, &lookup_liquidity, req.deadline).await.err();
            }
        }
        cursor = page.next_cursor.clone().filter(|c| !c.is_empty() && c != TERMINAL_CURSOR && !past_floor);
        if cursor.is_none() {
            break ScanEnd::Exhausted;
        }
        if matches(&candidates, band, liquidity_error.is_some()) >= SCAN_TARGET {
            break ScanEnd::Filled;
        }
        if read >= SCAN_CAP || pages >= MAX_PAGES {
            break ScanEnd::Capped;
        }
    };

    let applied = band.filter(|_| liquidity_error.is_none());
    let (mut rows, mut shown, mut no_liquidity_data) = (Vec::new(), 0u32, 0u32);
    for row in candidates {
        match (applied, row.liquidity) {
            (Some(b), Some(Liquidity::Known(v))) if !b.contains(v) => {}
            (Some(_), Some(Liquidity::Known(_))) | (None, _) => {
                shown += 1;
                rows.push(row);
            }
            (Some(_), _) => no_liquidity_data += 1,
        }
    }
    let mut column_error = liquidity_error.clone();
    if band.is_none() {
        column_error = attach_liquidity(&mut rows, &lookup_liquidity, req.deadline).await.err();
    }
    Ok(Scan {
        rows,
        checked,
        shown,
        hidden: checked.saturating_sub(shown).saturating_sub(no_liquidity_data),
        no_liquidity_data,
        next_cursor: cursor,
        end,
        liquidity_filter: match (band, liquidity_error) {
            (None, _) => LiquidityFilter::Off,
            (Some(_), None) => LiquidityFilter::Applied,
            (Some(_), Some(e)) => LiquidityFilter::NotApplied(e),
        },
        liquidity_error: column_error,
    })
}

/// Rows that pass every filter so far. Without liquidity to filter on (the
/// filter is off, or Gamma failed), every row that passed the others counts.
fn matches(rows: &[ScanRow], band: Option<Band>, liquidity_failed: bool) -> u32 {
    rows.iter()
        .filter(|r| match (band, liquidity_failed, r.liquidity) {
            (Some(b), false, Some(Liquidity::Known(v))) => b.contains(v),
            (Some(_), false, _) => false,
            _ => true,
        })
        .fold(0u32, |n, _| n.saturating_add(1))
}

/// The next listing page's size: [`FIRST_PAGE`] first, then the smallest size
/// that should bring the rest of a page's worth at the match rate so far (with
/// a quarter to spare), never past [`SCAN_CAP`] rows read.
fn next_page_size(read: u32, matched: u32) -> u32 {
    if read == 0 {
        return FIRST_PAGE;
    }
    let needed = u64::from(SCAN_TARGET.saturating_sub(matched));
    let want = match u64::from(matched) {
        0 => u64::MAX,
        m => (needed * u64::from(read)).div_ceil(m) * 5 / 4,
    };
    let size = PAGE_SIZES.into_iter().find(|s| u64::from(*s) >= want).unwrap_or(LARGEST_PAGE);
    size.min(SCAN_CAP.saturating_sub(read))
}

/// Look up the liquidity of `rows`, by the deadline.
async fn attach_liquidity<L, LF>(rows: &mut [ScanRow], lookup: &L, deadline: tokio::time::Instant) -> Result<(), String>
where
    L: Fn(Vec<String>) -> LF,
    LF: Future<Output = Result<HashMap<String, Liquidity>>>,
{
    if rows.is_empty() {
        return Ok(());
    }
    let ids = rows.iter().map(|r| r.market.condition_id.clone()).collect();
    let found = match tokio::time::timeout_at(deadline, lookup(ids)).await {
        Ok(Ok(found)) => found,
        Ok(Err(e)) => return Err(e.to_string()),
        Err(_) => return Err("Gamma took too long to answer".to_string()),
    };
    for r in rows {
        r.liquidity = Some(found.get(&r.market.condition_id.to_lowercase()).copied().unwrap_or(Liquidity::Unknown));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal_macros::dec;
    use std::sync::Mutex;

    /// Market `i`: paying `pool` a day, min size 20, ending in 60 days.
    fn market(i: usize, pool: Decimal) -> RewardsMultiMarket {
        RewardsMultiMarket {
            condition_id: format!("0x{i:064X}"),
            event_slug: format!("e{i}"),
            market_slug: format!("m{i}"),
            image: None,
            one_day_price_change: None,
            question: format!("Market {i}?"),
            rewards_max_spread: dec!(4.5),
            rewards_min_size: dec!(20),
            spread: dec!(0.01),
            end_date: Some((Utc::now() + TimeDelta::days(60)).to_rfc3339()),
            volume_24hr: None,
            tokens: Vec::new(),
            rewards_config: if pool.is_zero() { Vec::new() } else { vec![RewardsMultiConfig { rate_per_day: pool }] },
        }
    }

    /// `n` markets; those `pays(i)` is true for pay $10 a day, the rest $0.
    fn markets(n: usize, pays: impl Fn(usize) -> bool) -> Vec<RewardsMultiMarket> {
        (0..n).map(|i| market(i, if pays(i) { dec!(10) } else { Decimal::ZERO })).collect()
    }

    /// The listing, served by offset like Polymarket's: cursor "at-N" starts
    /// at row N. Records every (cursor, page size) asked for.
    struct Listing {
        markets: Vec<RewardsMultiMarket>,
        asked: Mutex<Vec<(Option<String>, u32)>>,
        fails_at: Option<&'static str>,
    }

    impl Listing {
        fn new(markets: Vec<RewardsMultiMarket>) -> Self {
            Self { markets, asked: Mutex::new(Vec::new()), fails_at: None }
        }

        fn page(&self, q: BrowseQuery) -> Result<Arc<RewardsMultiResponse>> {
            let size = q.page_size.unwrap();
            self.asked.lock().unwrap().push((q.next_cursor.clone(), size));
            if q.next_cursor.as_deref().is_some_and(|c| Some(c) == self.fails_at) {
                eyre::bail!("listing down");
            }
            let from: usize = q.next_cursor.as_deref().map_or(0, |c| c.strip_prefix("at-").unwrap().parse().unwrap());
            let to = (from + usize::try_from(size).unwrap()).min(self.markets.len());
            let next = if to >= self.markets.len() { TERMINAL_CURSOR.to_string() } else { format!("at-{to}") };
            let data = self.markets[from..to].to_vec();
            Ok(Arc::new(RewardsMultiResponse {
                count: u32::try_from(data.len()).unwrap(),
                next_cursor: Some(next),
                data,
            }))
        }

        fn asked(&self) -> Vec<(Option<String>, u32)> {
            self.asked.lock().unwrap().clone()
        }
    }

    fn at(n: usize) -> Option<String> {
        Some(format!("at-{n}"))
    }

    fn request<'a>(order_by: &str, filters: &'a RowFilters, farmed: &'a [String]) -> ScanRequest<'a> {
        ScanRequest {
            query: BrowseQuery {
                order_by: Some(order_by.to_string()),
                position: Some("DESC".to_string()),
                ..Default::default()
            },
            filters,
            farmed,
            now: Utc::now(),
            deadline: tokio::time::Instant::now() + Duration::from_secs(15),
        }
    }

    type Found = HashMap<String, Liquidity>;

    /// A Gamma that knows no market.
    fn no_gamma(_: Vec<String>) -> std::future::Ready<Result<Found>> {
        std::future::ready(Ok(Found::new()))
    }

    fn failing_gamma(_: Vec<String>) -> std::future::Ready<Result<Found>> {
        std::future::ready(Err(eyre::eyre!("gamma down")))
    }

    async fn run(listing: &Listing, req: ScanRequest<'_>) -> Scan {
        scan(req, |q| std::future::ready(listing.page(q)), no_gamma).await.unwrap()
    }

    #[test]
    fn the_listing_query_repeats_tag_slug_and_sends_prices_as_decimals() {
        let query = BrowseQuery {
            q: Some("btc & co".into()),
            order_by: Some("rate_per_day".into()),
            position: Some("DESC".into()),
            page_size: Some(30),
            next_cursor: Some("MzA=".into()),
            categories: vec![Category::Crypto, Category::PopCulture],
            min_price: Some(dec!(30) / dec!(100)),
            max_price: Some(dec!(0.750)),
            min_volume_24hr: Some(dec!(10000.00)),
        };
        let pairs = query.pairs();
        let pairs: Vec<(&str, &str)> = pairs.iter().map(|(k, v)| (*k, v.as_str())).collect();
        assert_eq!(
            pairs,
            vec![
                ("q", "btc & co"),
                ("order_by", "rate_per_day"),
                ("position", "DESC"),
                ("page_size", "30"),
                ("tag_slug", "crypto"),
                ("tag_slug", "pop-culture"),
                ("min_price", "0.3"),
                ("max_price", "0.75"),
                ("min_volume_24hr", "10000"),
                ("next_cursor", "MzA="),
            ]
        );
        // Nothing is sent for a filter that isn't set.
        let bare = BrowseQuery { order_by: Some("spread".into()), ..Default::default() };
        assert_eq!(bare.pairs(), vec![("order_by", "spread".to_string())]);
        // The cache key follows the query string exactly.
        assert_eq!(query.cache_key(), query.clone().cache_key());
        for other in [
            BrowseQuery { categories: vec![Category::Crypto], ..query.clone() },
            BrowseQuery { min_price: None, ..query.clone() },
            BrowseQuery { page_size: Some(100), ..query.clone() },
            BrowseQuery { next_cursor: None, ..query.clone() },
            BrowseQuery { q: Some("btc".into()), ..query.clone() },
        ] {
            assert_ne!(other.cache_key(), query.cache_key());
        }
    }

    #[test]
    fn every_category_slug_reads_back() {
        for c in Category::ALL {
            assert_eq!(Category::from_slug(c.slug()), Some(c));
        }
        assert_eq!(Category::from_slug("culture"), None, "returns nothing upstream: not offered");
        assert_eq!(Category::from_slug("Crypto"), None);
    }

    #[test]
    fn a_band_is_inclusive_and_never_inverted() {
        assert_eq!(Band::new(None, None), Ok(None));
        assert_eq!(Band::new(Some(dec!(80)), Some(dec!(20))), Err(Inverted));
        let band = Band::new(Some(dec!(10000)), Some(dec!(100000))).unwrap().unwrap();
        assert!(band.contains(dec!(10000)) && band.contains(dec!(100000)) && band.contains(dec!(50000)));
        assert!(!band.contains(dec!(9999.99)) && !band.contains(dec!(100000.01)));
        let floor = Band::new(Some(dec!(5)), None).unwrap().unwrap();
        assert!(floor.contains(dec!(1000000)) && !floor.contains(dec!(4)));
    }

    #[test]
    fn row_filters_each_drop_what_they_should() {
        let now = Utc::now();
        let keeps = |f: &RowFilters, m: &RewardsMultiMarket| f.keeps(m, &[], now);
        let paying = market(1, dec!(100));
        let unpaid = market(2, Decimal::ZERO);

        // $0 pools are hidden unless asked for.
        let default = RowFilters::default();
        assert!(keeps(&default, &paying) && !keeps(&default, &unpaid));
        assert!(keeps(&RowFilters { zero_rewards: ZeroRewards::Show, ..RowFilters::default() }, &unpaid));

        let reward = RowFilters { min_daily_reward: Some(dec!(100)), ..RowFilters::default() };
        assert!(keeps(&reward, &paying) && !keeps(&reward, &market(3, dec!(99.99))));

        let size = RowFilters { max_min_size: Some(dec!(20)), ..RowFilters::default() };
        assert!(keeps(&size, &paying));
        assert!(!keeps(&size, &RewardsMultiMarket { rewards_min_size: dec!(50), ..paying.clone() }));

        let week = RowFilters { min_time_left: Some(MinTimeLeft::Week), ..RowFilters::default() };
        let ending = |end: Option<String>| RewardsMultiMarket { end_date: end, ..paying.clone() };
        assert!(keeps(&week, &ending(Some((now + TimeDelta::days(8)).to_rfc3339()))));
        assert!(!keeps(&week, &ending(Some((now + TimeDelta::days(6)).to_rfc3339()))));
        assert!(!keeps(&week, &ending(Some((now - TimeDelta::days(1)).to_rfc3339()))), "already ended");
        assert!(keeps(&week, &ending(None)), "a market with no end date passes");
        assert!(!keeps(&week, &ending(Some("2020-01-01 04:59:00+00".into()))), "Postgres-style dates read");

        let not_farmed = RowFilters { farmed: Farmed::Hide, ..RowFilters::default() };
        let farmed = [paying.condition_id.to_lowercase()];
        assert!(!not_farmed.keeps(&paying, &farmed, now), "farmed ids match whatever the case");
        assert!(not_farmed.keeps(&market(4, dec!(1)), &farmed, now));
        assert!(RowFilters::default().keeps(&paying, &farmed, now), "farmed markets show unless hidden");
    }

    /// A market past its end date can't be farmed: it is hidden whatever the
    /// filters, $0 pools shown or not, and counted with the other hidden rows.
    #[tokio::test]
    async fn ended_markets_are_hidden_and_counted() {
        let now = Utc::now();
        let ending = |i: usize, end: DateTime<Utc>| RewardsMultiMarket {
            end_date: Some(end.to_rfc3339()),
            ..market(i, dec!(500))
        };
        let ended = ending(0, now - TimeDelta::hours(1));
        let show_zero = RowFilters { zero_rewards: ZeroRewards::Show, ..RowFilters::default() };
        for f in [&RowFilters::default(), &show_zero] {
            assert!(!f.keeps(&ended, &[], now), "{f:?}");
            assert!(!f.keeps(&ending(1, now), &[], now), "ends this instant: {f:?}");
            assert!(f.keeps(&ending(2, now + TimeDelta::minutes(1)), &[], now), "{f:?}");
            assert!(f.keeps(&RewardsMultiMarket { end_date: None, ..ended.clone() }, &[], now), "{f:?}");
        }

        // The default view, the ended games paying the most: they are hidden,
        // counted, and the page still fills from the rows after them.
        let mut list: Vec<RewardsMultiMarket> = (0..12).map(|i| ending(i, now - TimeDelta::days(1))).collect();
        list.extend((12..100).map(|i| market(i, dec!(10))));
        for filters in [RowFilters::default(), show_zero] {
            let listing = Listing::new(list.clone());
            let scan = run(&listing, request("rate_per_day", &filters, &[])).await;
            assert!(scan.rows.iter().all(|r| r.market.daily_pool() == dec!(10)), "{filters:?}");
            assert_eq!(scan.hidden, 12, "{filters:?}: {:?}", listing.asked());
            assert!(scan.shown >= SCAN_TARGET && scan.shown + 12 == scan.checked, "{filters:?}");
        }
    }

    #[tokio::test]
    async fn no_row_filters_read_one_page_as_before() {
        let listing = Listing::new(markets(100, |i| i % 2 == 0));
        let show_all = RowFilters { zero_rewards: ZeroRewards::Show, ..RowFilters::default() };
        let scan = run(&listing, request("spread", &show_all, &[])).await;
        assert_eq!(listing.asked(), vec![(None, 30)]);
        assert_eq!((scan.shown, scan.checked, scan.hidden), (30, 30, 0));
        assert_eq!((scan.end, scan.next_cursor), (ScanEnd::Filled, at(30)));
    }

    #[tokio::test]
    async fn the_default_view_is_one_page_when_its_rows_all_pay() {
        let listing = Listing::new(markets(100, |_| true));
        let scan = run(&listing, request("rate_per_day", &RowFilters::default(), &[])).await;
        assert_eq!(listing.asked(), vec![(None, 30)]);
        assert_eq!((scan.shown, scan.end, scan.next_cursor), (30, ScanEnd::Filled, at(30)));
    }

    #[tokio::test]
    async fn reads_whole_pages_until_a_pages_worth_match() {
        // One market in four pays; sorted by spread, so $0 ones are anywhere.
        let listing = Listing::new(markets(2000, |i| i % 4 == 0));
        let scan = run(&listing, request("spread", &RowFilters::default(), &[])).await;
        // 8 of the first 30 matched: 22 more at that rate need about 103 rows.
        assert_eq!(listing.asked(), vec![(None, 30), (at(30), 250)]);
        assert_eq!((scan.shown, scan.checked, scan.hidden), (70, 280, 210));
        assert_eq!((scan.end, scan.next_cursor), (ScanEnd::Filled, at(280)), "next starts at Polymarket's cursor");
        assert!(scan.rows.iter().all(|r| r.market.daily_pool() > Decimal::ZERO));
        // A request from that cursor carries on from there.
        let default = RowFilters::default();
        let mut next = request("spread", &default, &[]);
        next.query.next_cursor = at(280);
        run(&listing, next).await;
        assert_eq!(listing.asked().get(2), Some(&(at(280), 30)));
    }

    #[tokio::test]
    async fn stops_at_the_end_of_the_list() {
        let listing = Listing::new(markets(50, |i| i % 10 == 0));
        let scan = run(&listing, request("spread", &RowFilters::default(), &[])).await;
        assert_eq!(listing.asked(), vec![(None, 30), (at(30), 500)]);
        assert_eq!((scan.shown, scan.checked, scan.hidden), (5, 50, 45));
        assert_eq!((scan.end, scan.next_cursor), (ScanEnd::Exhausted, None));
    }

    #[tokio::test]
    async fn stops_at_the_scan_cap_with_the_cursor_to_keep_looking() {
        let listing = Listing::new(markets(5000, |i| i == 4000));
        let scan = run(&listing, request("spread", &RowFilters::default(), &[])).await;
        assert_eq!(listing.asked(), vec![(None, 30), (at(30), 500), (at(530), 500), (at(1030), 470)]);
        assert_eq!((scan.shown, scan.checked), (0, SCAN_CAP));
        assert_eq!((scan.end, scan.next_cursor), (ScanEnd::Capped, at(1500)));
    }

    /// The listing can shift while a scan reads on, so a market seen on one
    /// page comes back on the next: it is shown and counted once.
    #[tokio::test]
    async fn a_market_repeated_on_a_later_page_is_shown_and_counted_once() {
        // 29 match on the first page; the second starts with the 29th again
        // (in lowercase), and the 30th match is further on.
        let mut list = markets(1000, |i| i < 29 || i == 100);
        list[30] = RewardsMultiMarket { condition_id: list[28].condition_id.to_lowercase(), ..list[28].clone() };
        let listing = Listing::new(list);
        let scan = run(&listing, request("spread", &RowFilters::default(), &[])).await;
        let mut ids: Vec<String> = scan.rows.iter().map(|r| r.market.condition_id.to_lowercase()).collect();
        ids.sort();
        ids.dedup();
        assert_eq!((ids.len(), scan.rows.len(), scan.shown), (30, 30, 30), "{:?}", listing.asked());
        assert!(scan.rows.iter().any(|r| r.market.question == "Market 100?"));
        assert_eq!(scan.end, ScanEnd::Filled);
        let read: u32 = listing.asked().iter().map(|(_, size)| size).sum();
        assert_eq!(scan.checked, read - 1, "the repeat isn't another market checked");
        assert_eq!(scan.hidden, scan.checked - scan.shown);
    }

    /// Repeats still count toward the work cap: a listing that keeps
    /// repeating itself can't stretch a scan.
    #[tokio::test]
    async fn repeated_markets_still_count_toward_the_scan_cap() {
        let listing = Listing::new(vec![market(0, Decimal::ZERO); 5000]);
        let scan = run(&listing, request("spread", &RowFilters::default(), &[])).await;
        assert_eq!(listing.asked(), vec![(None, 30), (at(30), 500), (at(530), 500), (at(1030), 470)]);
        assert_eq!((scan.end, scan.checked, scan.shown), (ScanEnd::Capped, 1, 0));
    }

    #[tokio::test]
    async fn stops_after_the_page_cap_even_on_small_pages() {
        // 29 match at once, then none: every later page is a small one.
        let listing = Listing::new(markets(5000, |i| i < 29));
        let scan = run(&listing, request("spread", &RowFilters::default(), &[])).await;
        let asked = listing.asked();
        assert_eq!(asked.len(), usize::try_from(MAX_PAGES).unwrap(), "{asked:?}");
        assert!(asked.iter().all(|(_, size)| *size == FIRST_PAGE), "{asked:?}");
        assert_eq!((scan.shown, scan.checked, scan.end), (29, 180, ScanEnd::Capped));
    }

    #[tokio::test]
    async fn under_rewards_high_to_low_the_first_unpaid_market_ends_the_list() {
        let listing = Listing::new(markets(1000, |i| i < 20));
        let scan = run(&listing, request("rate_per_day", &RowFilters::default(), &[])).await;
        assert_eq!(listing.asked(), vec![(None, 30)], "nothing after it can pay");
        assert_eq!((scan.shown, scan.end, scan.next_cursor), (20, ScanEnd::Exhausted, None));
        // Under another sort, $0 markets can be anywhere: it reads on.
        let listing = Listing::new(markets(1000, |i| i < 20));
        run(&listing, request("volume_24hr", &RowFilters::default(), &[])).await;
        assert!(listing.asked().len() > 1);
    }

    /// Rows after the first unpaid one under rewards high to low are known
    /// to fail the floor: each still counts as checked and hidden, though no
    /// later page is read.
    #[tokio::test]
    async fn rows_past_the_reward_floor_count_as_checked_and_hidden() {
        let listing = Listing::new(markets(1000, |i| i < 20));
        let scan = run(&listing, request("rate_per_day", &RowFilters::default(), &[])).await;
        assert_eq!(listing.asked(), vec![(None, 30)]);
        assert_eq!((scan.shown, scan.checked, scan.hidden), (20, 30, 10));
    }

    #[tokio::test]
    async fn a_later_page_that_fails_keeps_what_was_read_and_points_at_it() {
        let mut listing = Listing::new(markets(2000, |i| i % 4 == 0));
        listing.fails_at = Some("at-30");
        let scan = run(&listing, request("spread", &RowFilters::default(), &[])).await;
        assert_eq!((scan.shown, scan.checked), (8, 30));
        assert_eq!(scan.end, ScanEnd::Interrupted("listing down".into()));
        assert_eq!(scan.next_cursor, at(30), "Load more retries the page that failed");
    }

    #[tokio::test]
    async fn a_first_page_that_fails_is_an_error() {
        let mut listing = Listing::new(markets(100, |_| true));
        listing.fails_at = Some("at-60");
        let default = RowFilters::default();
        let mut req = request("spread", &default, &[]);
        req.query.next_cursor = at(60);
        let err = scan(req, |q| std::future::ready(listing.page(q)), no_gamma).await.err();
        assert!(matches!(err, Some(ScanError::Failed(e)) if e.to_string() == "listing down"));
    }

    #[tokio::test]
    async fn liquidity_is_joined_by_condition_id_and_unknown_markets_are_counted() {
        // Uppercase ids in the listing; Gamma's answers are keyed in lowercase.
        let listing = Listing::new(markets(40, |i| i < 36));
        let mut found = Found::new();
        for (i, m) in listing.markets.iter().enumerate().take(36) {
            let v = match i % 3 {
                0 => Liquidity::Known(dec!(50000)),
                1 => Liquidity::Known(dec!(5000)),
                _ => Liquidity::Unknown,
            };
            found.insert(m.condition_id.to_lowercase(), v);
        }
        let asked = Mutex::new(Vec::new());
        let band = Band::new(Some(dec!(10000)), Some(dec!(100000))).unwrap();
        let filters = RowFilters { liquidity: band, ..RowFilters::default() };
        let scan = scan(
            request("spread", &filters, &[]),
            |q| std::future::ready(listing.page(q)),
            |ids: Vec<String>| {
                asked.lock().unwrap().push(ids.len());
                std::future::ready(Ok(found.clone()))
            },
        )
        .await
        .unwrap();
        assert_eq!(scan.liquidity_filter, LiquidityFilter::Applied);
        assert_eq!((scan.shown, scan.hidden, scan.no_liquidity_data, scan.checked), (12, 16, 12, 40));
        assert!(scan.rows.iter().all(|r| r.liquidity == Some(Liquidity::Known(dec!(50000)))));
        // Only markets that passed the other filters were looked up, once per page.
        assert_eq!(asked.into_inner().unwrap(), vec![30, 6]);
        assert_eq!(scan.end, ScanEnd::Exhausted);
    }

    #[tokio::test]
    async fn when_gamma_fails_the_liquidity_filter_is_not_applied_and_says_so() {
        let listing = Listing::new(markets(100, |_| true));
        let calls = Mutex::new(0);
        let filters = RowFilters { liquidity: Band::new(Some(dec!(10000)), None).unwrap(), ..RowFilters::default() };
        let scan = scan(
            request("spread", &filters, &[]),
            |q| std::future::ready(listing.page(q)),
            |ids: Vec<String>| {
                *calls.lock().unwrap() += 1;
                failing_gamma(ids)
            },
        )
        .await
        .unwrap();
        assert_eq!(scan.liquidity_filter, LiquidityFilter::NotApplied("gamma down".into()));
        assert_eq!(scan.liquidity_error.as_deref(), Some("gamma down"));
        // The rows are the ones the other filters kept, none hidden for liquidity.
        assert_eq!((scan.shown, scan.hidden, scan.no_liquidity_data), (30, 0, 0));
        assert!(scan.rows.iter().all(|r| r.liquidity.is_none()));
        assert_eq!(*calls.lock().unwrap(), 1, "Gamma is not asked again in the same request");
    }

    #[tokio::test]
    async fn shown_rows_get_their_liquidity_without_the_filter() {
        let listing = Listing::new(markets(100, |_| true));
        let first = listing.markets[0].condition_id.to_lowercase();
        let answer = Found::from([(first, Liquidity::Known(dec!(1234)))]);
        let scan = scan(
            request("spread", &RowFilters::default(), &[]),
            |q| std::future::ready(listing.page(q)),
            |ids: Vec<String>| {
                assert_eq!(ids.len(), 30, "one lookup for the shown rows");
                std::future::ready(Ok(answer.clone()))
            },
        )
        .await
        .unwrap();
        assert_eq!(scan.liquidity_filter, LiquidityFilter::Off);
        assert_eq!(scan.rows[0].liquidity, Some(Liquidity::Known(dec!(1234))));
        assert_eq!(scan.rows[1].liquidity, Some(Liquidity::Unknown));

        let failed = super::scan(
            request("spread", &RowFilters::default(), &[]),
            |q| std::future::ready(listing.page(q)),
            failing_gamma,
        )
        .await
        .unwrap();
        assert_eq!(failed.liquidity_error.as_deref(), Some("gamma down"));
        assert_eq!(failed.shown, 30, "the rows still show, without liquidity");
    }
}

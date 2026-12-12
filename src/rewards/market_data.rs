//! Market data for the interactive market view: order book, price history,
//! midpoint — plus the pure "farming math" (does this placement qualify for
//! rewards? what's the fill risk? where should we suggest placing?).
//!
//! All reads are public and **unauthenticated**: `order_book`/`midpoint` go
//! through a cached CLOB client (the SDK's generic client impl, not the
//! authenticated one), price history through the public Data API. So this works
//! regardless of whether the trading engine is running. No secrets involved.
//!
//! The pure helpers (`evaluate_placement`, `placement_presets`) carry no
//! network/IO so they're unit-tested below.

use std::str::FromStr;
use std::sync::LazyLock;
use std::time::Duration;

use alloy::primitives::U256;
use eyre::Result;
use polymarket_client_sdk_v2::clob::types::request::{MidpointRequest, OrderBookSummaryRequest};
use polymarket_client_sdk_v2::clob::types::Interval;
use polymarket_client_sdk_v2::clob::{Client, Config as ClobConfig};
use rust_decimal::prelude::ToPrimitive;
use rust_decimal::{Decimal, RoundingStrategy};
use rust_decimal_macros::dec;
use serde::Deserialize;

use crate::engine::orderbook::TokenBook;

const CLOB_URL: &str = "https://clob.polymarket.com";
const DATA_API: &str = "https://data-api.polymarket.com/v2";
const HISTORY_TIMEOUT: Duration = Duration::from_secs(8);
const HISTORY_MAX_PAGES: usize = 3;

/// Cached unauthenticated client (connection reuse across market-data reads).
/// `Client::new` is sync and only fails on a bad URL; it holds the error text
/// instead of panicking and each read reports it.
static CLIENT: LazyLock<Result<Client, String>> =
    LazyLock::new(|| Client::new(CLOB_URL, ClobConfig::default()).map_err(|e| e.to_string()));

fn client() -> Result<&'static Client> {
    CLIENT.as_ref().map_err(|e| eyre::eyre!("CLOB client unavailable: {e}"))
}

fn token_u256(token_id: &str) -> Result<U256> {
    U256::from_str(token_id).map_err(|e| eyre::eyre!("invalid token_id {token_id}: {e}"))
}

// ── Network reads ───────────────────────────────────────────────────────────

/// Authoritative midpoint (the API uses last-trade when the spread is wide).
pub async fn fetch_midpoint(token_id: &str) -> Result<Decimal> {
    let req = MidpointRequest::builder().token_id(token_u256(token_id)?).build();
    Ok(client()?.midpoint(&req).await?.mid)
}

/// One unix-second timestamped price point per `(t, p)`, oldest first, from
/// the Data API (the CLOB's `/prices-history` answers 410 Gone since Dec 2026).
pub async fn fetch_history(token_id: &str, interval: Interval) -> Result<Vec<(i64, Decimal)>> {
    let token = token_u256(token_id)?;
    history_pages(token, interval, async |query| get_history_page(query).await).await
}

/// Holds the build error text instead of panicking; each request reports it.
static HTTP: LazyLock<Result<reqwest::Client, String>> = LazyLock::new(|| {
    reqwest::Client::builder()
        .timeout(HISTORY_TIMEOUT)
        // Stay on Polymarket's API host.
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| e.to_string())
});

#[derive(Deserialize)]
struct HistoryPage {
    // Required: an error body without `data` is an error, not an empty history.
    data: Vec<HistoryPoint>,
    pagination: Option<HistoryPagination>,
}

#[derive(Deserialize)]
struct HistoryPoint {
    timestamp: i64,
    price: Decimal,
}

#[derive(Deserialize)]
struct HistoryPagination {
    has_more: bool,
    next_cursor: Option<String>,
}

fn history_query(token: U256, interval: Interval) -> Vec<(&'static str, String)> {
    vec![("token_id", token.to_string()), ("interval", interval.to_string())]
}

async fn get_history_page(query: &[(&str, String)]) -> Result<HistoryPage> {
    let http = HTTP.as_ref().map_err(|e| eyre::eyre!("HTTP client unavailable: {e}"))?;
    let resp = http.get(format!("{DATA_API}/prices-history")).query(query).send().await?;
    let status = resp.status();
    if !status.is_success() {
        return Err(eyre::eyre!("price history: Polymarket answered HTTP {}", status.as_u16()));
    }
    parse_history_page(&resp.bytes().await?)
}

fn parse_history_page(body: &[u8]) -> Result<HistoryPage> {
    // serde's message would quote the offending value; keep only where it was.
    serde_json::from_slice(body).map_err(|e| {
        eyre::eyre!("price history: unexpected reply from Polymarket (line {}, column {})", e.line(), e.column())
    })
}

/// Follows the cursor because pages run oldest first: stopping early would
/// drop the latest prices, the part of the chart that matters most. The server
/// picks the resolution per range, so one page (up to 10,000 points) has held
/// every range so far; past the cap the history is an error, not a cut chart.
async fn history_pages(
    token: U256,
    interval: Interval,
    mut fetch: impl AsyncFnMut(&[(&str, String)]) -> Result<HistoryPage>,
) -> Result<Vec<(i64, Decimal)>> {
    let mut query = history_query(token, interval);
    let base = query.len();
    let mut points = Vec::new();
    for _ in 0..HISTORY_MAX_PAGES {
        let page = fetch(&query).await?;
        points.extend(page.data.into_iter().map(|p| (p.timestamp, p.price)));
        let Some(more) = page.pagination.filter(|p| p.has_more) else {
            // The chart reads first-to-last as oldest-to-latest.
            points.sort_by_key(|(t, _)| *t);
            return Ok(points);
        };
        let cursor = more
            .next_cursor
            .filter(|c| !c.is_empty())
            .ok_or_else(|| eyre::eyre!("price history: more pages but no cursor"))?;
        query.truncate(base);
        query.push(("cursor", cursor));
    }
    Err(eyre::eyre!("price history: more than {HISTORY_MAX_PAGES} pages"))
}

/// A normalized snapshot of one token's book — bids sorted best-first
/// (descending price), asks best-first (ascending price), regardless of the
/// order the API returns them in.
pub struct BookSnapshot {
    pub bids: Vec<(Decimal, Decimal)>,
    pub asks: Vec<(Decimal, Decimal)>,
    pub best_bid: Option<Decimal>,
    pub best_ask: Option<Decimal>,
    pub tick_size: Decimal,
    pub min_order_size: Decimal,
}

pub async fn fetch_book(token_id: &str) -> Result<BookSnapshot> {
    let req = OrderBookSummaryRequest::builder().token_id(token_u256(token_id)?).build();
    let resp = client()?.order_book(&req).await?;

    let mut bids: Vec<(Decimal, Decimal)> = resp.bids.iter().map(|l| (l.price, l.size)).collect();
    let mut asks: Vec<(Decimal, Decimal)> = resp.asks.iter().map(|l| (l.price, l.size)).collect();
    bids.sort_by_key(|(p, _)| std::cmp::Reverse(*p)); // best (highest) bid first
    asks.sort_by_key(|(p, _)| *p); // best (lowest) ask first

    Ok(BookSnapshot {
        best_bid: bids.first().map(|(p, _)| *p),
        best_ask: asks.first().map(|(p, _)| *p),
        tick_size: Decimal::from(resp.tick_size),
        min_order_size: resp.min_order_size,
        bids,
        asks,
    })
}

// ── Farming math (pure, tested) ───────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FillRisk {
    Low,
    Medium,
    High,
}

impl FillRisk {
    pub fn label(self) -> &'static str {
        match self {
            FillRisk::Low => "low",
            FillRisk::Medium => "medium",
            FillRisk::High => "high",
        }
    }
}

/// Result of evaluating a candidate resting BUY at `your_price` for `order_size`.
/// `max_spread_cents` and `min_size` come straight from the market's reward
/// config; `both_sides` halves the size across the two outcome legs.
pub struct PlacementEval {
    pub qualifies: bool,
    /// Distance below the midpoint, in cents (negative if at/above midpoint).
    pub cents_from_mid: Decimal,
    /// USD that actually rests on this side ( = order_size, or /2 if both_sides).
    pub per_side_size: Decimal,
    /// Shares that rest on this side ( = per-side USD / price). The reward
    /// minimum is a SHARE count, so this is what `per_side_meets_min` checks.
    pub per_side_shares: Decimal,
    pub per_side_meets_min: bool,
    pub fill_risk: FillRisk,
    /// Polymarket's per-order scoring weight at this distance from the
    /// midpoint, ((v − s) / v)² — 1.0 at the midpoint, 0 at the band edge.
    /// Before the single/two-sided adjustment (see [`effective_weight`]).
    pub score_weight: Decimal,
}

pub fn evaluate_placement(
    book: &BookSnapshot,
    midpoint: Decimal,
    max_spread_cents: Decimal,
    min_size: Decimal,
    your_price: Decimal,
    order_size: Decimal,
    both_sides: bool,
) -> PlacementEval {
    let cents_from_mid = (midpoint - your_price) * dec!(100);
    let per_side_size = if both_sides { order_size / dec!(2) } else { order_size };

    // The reward minimum is a SHARE count, not USD — compare shares
    // (per-side USD / price), not the dollar amount.
    let per_side_shares = if your_price > dec!(0) { (per_side_size / your_price).round_dp(2) } else { dec!(0) };
    let per_side_meets_min = per_side_shares >= min_size;

    // Reward-qualifying: within max_spread of the midpoint (we farm the bid
    // side, so the order sits at or below the midpoint) AND each resting order
    // meets the minimum size.
    let within_band = cents_from_mid >= dec!(0) && cents_from_mid <= max_spread_cents;
    let qualifies = within_band && per_side_meets_min;

    PlacementEval {
        qualifies,
        cents_from_mid,
        per_side_size,
        per_side_shares,
        per_side_meets_min,
        // Fill risk compares USDC depth-ahead to USD size, so it stays in USD.
        fill_risk: fill_risk(book, your_price, per_side_size),
        score_weight: score_weight(midpoint, your_price, max_spread_cents),
    }
}

/// Heuristic: how exposed is a resting BUY at `your_price` to being filled?
/// Driven by how much bid depth sits *ahead* of it (higher-priced bids fill
/// first). At/above the best bid = front of the queue = high. Thresholds are
/// deliberately simple and can be tuned later.
fn fill_risk(book: &BookSnapshot, your_price: Decimal, size: Decimal) -> FillRisk {
    let best_bid = match book.best_bid {
        Some(b) => b,
        None => return FillRisk::High,
    };
    if your_price >= best_bid {
        return FillRisk::High;
    }
    let depth_ahead: Decimal =
        book.bids.iter().filter(|(p, _)| *p > your_price && *p <= best_bid).map(|(p, s)| p * s).sum();
    if size <= dec!(0) {
        return FillRisk::Medium;
    }
    let ratio = depth_ahead / size;
    if ratio >= dec!(3) {
        FillRisk::Low
    } else if ratio >= dec!(1) {
        FillRisk::Medium
    } else {
        FillRisk::High
    }
}

// ── Reward scoring model ────────────────────────────────────────────────────
// Mirrors Polymarket's liquidity-rewards rules (docs: programs/liquidity-rewards):
//   * each order scores S(v, s) = ((v − s) / v)² · size, where v is the market's
//     max spread and s the order's distance from the midpoint (both in cents);
//   * with the midpoint in [0.10, 0.90], one-sided liquidity still scores but
//     divided by c = 3; outside that range it must be two-sided to score at all.

/// The single-sided scaling factor `c` (currently 3.0 on all markets).
pub const SINGLE_SIDED_FACTOR: Decimal = dec!(3);

/// Per-order scoring weight in [0, 1]: `((v − s) / v)²`, 0 outside the band.
pub fn score_weight(midpoint: Decimal, price: Decimal, max_spread_cents: Decimal) -> Decimal {
    if max_spread_cents <= dec!(0) {
        return dec!(0);
    }
    let s = ((midpoint - price) * dec!(100)).abs();
    if s >= max_spread_cents {
        return dec!(0);
    }
    let r = (max_spread_cents - s) / max_spread_cents;
    r * r
}

/// Whether one-sided liquidity can score at this midpoint (in [0.10, 0.90]).
pub fn single_sided_allowed(midpoint: Decimal) -> bool {
    midpoint >= dec!(0.10) && midpoint <= dec!(0.90)
}

/// Effective weight after Polymarket's two-sided rule, given this leg's weight
/// and the complementary leg's (`None` / 0 = one-sided):
/// `max(min(a, b), max(a, b) / c)` when single-sided is allowed, else `min(a, b)`.
pub fn effective_weight(midpoint: Decimal, this_leg: Decimal, other_leg: Option<Decimal>) -> Decimal {
    let other = other_leg.unwrap_or(dec!(0));
    let lo = this_leg.min(other);
    if single_sided_allowed(midpoint) {
        lo.max(this_leg.max(other) / SINGLE_SIDED_FACTOR)
    } else {
        lo
    }
}

/// A named starting placement offered as a one-click chip.
#[derive(Debug, Clone, PartialEq)]
pub struct Preset {
    pub key: &'static str,
    pub label: &'static str,
    pub price: Decimal,
    /// Scoring weight at `price` (before the two-sided adjustment).
    pub weight: Decimal,
}

/// Starting placements trading reward weight against fill risk: the lowest
/// tick-aligned price reaching each target weight (25% / 50% / 75%), kept
/// strictly below the best bid (the engine pegs below it). Presets that
/// collapse onto the same price, or would score nothing, are dropped.
pub fn placement_presets(
    midpoint: Decimal,
    max_spread_cents: Decimal,
    tick: Decimal,
    best_bid: Option<Decimal>,
) -> Vec<Preset> {
    // 1 − √target, precomputed (rust_decimal has no sqrt without `maths`).
    const TARGETS: [(&str, &str, Decimal); 3] = [
        ("safer", "Safer", dec!(0.5)),              // 25% weight
        ("balanced", "Balanced", dec!(0.29289322)), // 50%
        ("tight", "Tight", dec!(0.13397460)),       // 75%
    ];
    if max_spread_cents <= dec!(0) || tick <= dec!(0) {
        return Vec::new();
    }
    let mut out: Vec<Preset> = Vec::new();
    for (key, label, one_minus_sqrt) in TARGETS {
        let max_s = max_spread_cents * one_minus_sqrt / dec!(100);
        let mut price = ((midpoint - max_s) / tick).ceil() * tick;
        if let Some(bb) = best_bid {
            if price >= bb {
                price = bb - tick;
            }
        }
        let price = price.normalize();
        if price <= dec!(0) || price >= dec!(1) {
            continue;
        }
        let weight = score_weight(midpoint, price, max_spread_cents);
        if weight <= dec!(0) || out.iter().any(|p| p.price == price) {
            continue;
        }
        out.push(Preset { key, label, price, weight });
    }
    out
}

/// Midpoint from the top of book, when both sides exist.
pub fn book_midpoint(book: &BookSnapshot) -> Option<Decimal> {
    match (book.best_bid, book.best_ask) {
        (Some(b), Some(a)) => Some((b + a) / dec!(2)),
        _ => None,
    }
}

/// Sorted snapshot of a live [`TokenBook`] (the engine's / book hub's WS-fed
/// book), so the same ladder + placement math runs on either source.
pub fn snapshot_from_token_book(book: &TokenBook, tick_size: Decimal) -> BookSnapshot {
    let mut bids: Vec<(Decimal, Decimal)> = book.bids.iter().map(|(p, s)| (*p, *s)).collect();
    let mut asks: Vec<(Decimal, Decimal)> = book.asks.iter().map(|(p, s)| (*p, *s)).collect();
    bids.sort_by_key(|(p, _)| std::cmp::Reverse(*p));
    asks.sort_by_key(|(p, _)| *p);
    BookSnapshot {
        best_bid: book.best_bid.or_else(|| bids.first().map(|(p, _)| *p)),
        best_ask: book.best_ask.or_else(|| asks.first().map(|(p, _)| *p)),
        tick_size,
        min_order_size: dec!(0),
        bids,
        asks,
    }
}

// ── Order-book ladder view-model (presentation) ──────────────────────────────

pub struct LadderRow {
    pub price_cents: String, // "34" on a 1¢ tick, "34.0" on 0.1¢
    pub price_raw: String,   // "0.34" — the value click-to-set writes
    pub size: String,        // shares at this level in full: "16,013.50"
    pub total: String,       // cumulative shares from the best level, compact and rounded: "74.8k", "<1"
    pub total_usd: String,   // cumulative USD depth (Σ price × size) from the best level
    pub depth_pct: u32,      // 0-100: `total` as a share of the deeper side's total
    pub side: &'static str,  // "ask" | "bid"
    pub in_band: bool,       // within the reward-qualifying zone
    pub is_best: bool,
    /// One of YOUR live engine orders rests at this level (the "YOU" badge).
    pub is_live_mine: bool,
    /// On a "YOU" row: other traders' USD ahead of your order, e.g. "$59".
    pub ahead_usd: Option<String>,
    /// On an ask row: your live order on the other outcome, which rests here
    /// as a sell at 1 − its price, e.g. "YOUR YES @ 89.4¢".
    pub mirror_tag: Option<String>,
}

/// Your engine orders on one market, as the ladder of one of its outcomes
/// marks them.
#[derive(Default)]
pub struct YourOrders {
    /// Prices of your live orders on this outcome: the "YOU" rows.
    pub live: Vec<Decimal>,
    /// Every order of yours resting on this outcome's book (price, USD), as
    /// the engine counts them: never depth ahead of you.
    pub resting: Vec<(Decimal, Decimal)>,
    /// The other outcome's label, e.g. "Yes" (binary markets).
    pub other_label: String,
    /// Prices of your live orders on the other outcome.
    pub other_live: Vec<Decimal>,
}

pub struct Ladder {
    pub asks: Vec<LadderRow>, // displayed high→low (best ask is last)
    pub bids: Vec<LadderRow>, // displayed high→low (best bid is first)
    pub midpoint_cents: String,
    pub spread_cents: String,
    pub best_bid_cents: String,
    pub best_ask_cents: String,
    pub band_lo_cents: String, // reward-zone lower bound (display)
    pub band_hi_cents: String, // reward-zone upper bound (display)
    pub in_zone_usdc: String,  // qualifying liquidity in the band (display, e.g. "$9.5k")
    pub in_zone_raw: String,
    /// Raw top-of-book + midpoint (price units) for the client-side reward math.
    pub best_bid_raw: String,
    pub best_ask_raw: String,
    pub midpoint_raw: String,
    pub has_book: bool,
}

/// Build the display ladder: top `per_side` levels each side, cumulative-depth
/// bars (running share totals from the best level, scaled to the deeper side's
/// total so bids and asks compare), reward band shaded. Reward band
/// = within `max_spread_cents` of the midpoint on either side. `yours` are
/// your engine orders on this market (marked on the ladder).
/// `group` is the price-bucket size for the grouping control (== tick → raw).
pub fn build_ladder(
    book: &BookSnapshot,
    midpoint: Decimal,
    max_spread_cents: Decimal,
    per_side: usize,
    yours: &YourOrders,
    group: Decimal,
) -> Ladder {
    let band = max_spread_cents / dec!(100);
    let band_lo = midpoint - band;
    let band_hi = midpoint + band;

    // The price bucket of `group` (the grouping control) a price falls in:
    // bids floor and asks ceil, both away from the spread. group == tick (or
    // 0) → identity, also for quotes off a tick that has since changed.
    let grouped = group > book.tick_size;
    let bucket = |p: Decimal, is_bid: bool| -> Decimal {
        if !grouped {
            p
        } else if is_bid {
            (p / group).floor() * group
        } else {
            (p / group).ceil() * group
        }
    };
    struct Bucket {
        price: Decimal,
        shares: Decimal,
        usd: Decimal,
    }

    // Levels are sorted best-first, so a displayed bucket is complete when
    // the next bucket starts. Its rounded price is a label, not a valuation.
    let bucketize = |levels: &[(Decimal, Decimal)], is_bid: bool| {
        let mut out: Vec<Bucket> = Vec::new();
        for &(price, shares) in levels {
            let b = bucket(price, is_bid);
            match out.last_mut() {
                Some(last) if grouped && last.price == b => {
                    last.shares += shares;
                    last.usd += price * shares;
                }
                _ => {
                    if out.len() == per_side {
                        break;
                    }
                    out.push(Bucket { price: b, shares, usd: price * shares });
                }
            }
        }
        out
    };
    let bid_levels = bucketize(&book.bids, true);
    let ask_levels = bucketize(&book.asks, false);
    // Your live orders are bids — bucket them the same way bid levels are.
    let mine: Vec<Decimal> = yours.live.iter().map(|y| bucket(*y, true).normalize()).collect();
    // Other traders' USD ahead of your order nearest the front of bid bucket
    // `b`, as the engine counts depth ahead: bids above it up to the best bid,
    // your own resting orders left out.
    let bid_book = (!yours.live.is_empty())
        .then(|| TokenBook { bids: book.bids.iter().copied().collect(), ..TokenBook::default() });
    let ahead_of = |b: Decimal| -> Option<String> {
        let front = yours.live.iter().filter(|y| bucket(**y, true).normalize() == b).max()?;
        let ahead = match (&bid_book, book.best_bid) {
            (Some(bids), Some(best)) => bids.others_depth_between(*front, best, &yours.resting),
            _ => dec!(0),
        };
        Some(fmt_usd(ahead))
    };
    // Your live orders on the other outcome: a BUY there at p rests here as a
    // SELL at 1 − p, in the ask bucket 1 − p falls in.
    let mirror_tag = |b: Decimal| -> Option<String> {
        let mut here: Vec<Decimal> =
            yours.other_live.iter().copied().filter(|p| bucket(dec!(1) - p, false).normalize() == b).collect();
        if here.is_empty() {
            return None;
        }
        here.sort_by(|a, b| b.cmp(a));
        let prices: Vec<String> = here.iter().map(|p| format!("{}¢", exact_cents(*p, book.tick_size))).collect();
        Some(format!("YOUR {} @ {}", yours.other_label.to_uppercase(), prices.join(", ")))
    };

    let shares = |levels: &[Bucket]| levels.iter().map(|b| b.shares).sum::<Decimal>();
    // "Total" column = cumulative shares from the best level outward; the depth
    // bar draws the same running total, so it agrees with the number beside it.
    // Both sides share one scale: the deeper side's total is 100%.
    let deepest = shares(&bid_levels).max(shares(&ask_levels));

    let pct = |total: Decimal| -> u32 {
        if deepest <= dec!(0) {
            0
        } else {
            ((total / deepest) * dec!(100)).round().to_u32().unwrap_or(0).min(100)
        }
    };
    // Buckets show the bucket's decimals. Raw levels show at least the tick's
    // and never drop a digit: the tick a book carries can be out of date.
    let row = |p: Decimal, s: Decimal, cumv: Decimal, usd: Decimal, side: &'static str, is_best: bool| LadderRow {
        price_cents: if grouped { grid_cents(p, group) } else { exact_cents(p, book.tick_size) },
        price_raw: p.normalize().to_string(),
        size: fmt_shares(s),
        total: fmt_compact(cumv, ""),
        total_usd: fmt_usd(usd),
        depth_pct: pct(cumv),
        side,
        in_band: p > band_lo && p < band_hi,
        is_best,
        is_live_mine: side == "bid" && mine.contains(&p.normalize()),
        ahead_usd: if side == "bid" { ahead_of(p.normalize()) } else { None },
        mirror_tag: if side == "ask" { mirror_tag(p.normalize()) } else { None },
    };

    let rows = |levels: Vec<Bucket>, side| {
        let mut shares = dec!(0);
        let mut usd = dec!(0);
        levels
            .into_iter()
            .enumerate()
            .map(|(i, b)| {
                shares += b.shares;
                usd += b.usd;
                row(b.price, b.shares, shares, usd, side, i == 0)
            })
            .collect::<Vec<_>>()
    };
    // Asks display high→low so the best ask sits just above the midpoint line.
    let mut asks = rows(ask_levels, "ask");
    asks.reverse();
    let bids = rows(bid_levels, "bid");

    let spread = match (book.best_bid, book.best_ask) {
        (Some(b), Some(a)) => exact_cents(a - b, book.tick_size),
        _ => "—".to_string(),
    };
    let cents = |o: Option<Decimal>| o.map(|p| exact_cents(p, book.tick_size)).unwrap_or_else(|| "—".to_string());

    // Qualifying liquidity in the reward band — the full book within
    // [mid − max_spread, mid + max_spread], both sides, in USDC notional. A
    // factual read on how crowded the reward zone already is.
    let in_zone: Decimal = book
        .bids
        .iter()
        .chain(book.asks.iter())
        .filter(|(p, _)| *p > band_lo && *p < band_hi)
        .map(|(p, s)| p * s)
        .sum();

    Ladder {
        has_book: !asks.is_empty() || !bids.is_empty(),
        asks,
        bids,
        midpoint_cents: exact_cents(midpoint, book.tick_size),
        spread_cents: spread,
        best_bid_cents: cents(book.best_bid),
        best_ask_cents: cents(book.best_ask),
        band_lo_cents: exact_cents(band_lo.max(dec!(0)), book.tick_size),
        band_hi_cents: exact_cents(band_hi.min(dec!(1)), book.tick_size),
        in_zone_usdc: fmt_usd(in_zone),
        in_zone_raw: in_zone.round_dp(2).to_string(),
        best_bid_raw: book.best_bid.map(|p| p.normalize().to_string()).unwrap_or_default(),
        best_ask_raw: book.best_ask.map(|p| p.normalize().to_string()).unwrap_or_default(),
        midpoint_raw: midpoint.normalize().to_string(),
    }
}

/// The most decimals a price in cents can need: the finest tick is 0.01¢ and
/// a midpoint between two such ticks adds one. Further digits are noise from
/// an API's floats.
const MAX_CENT_DECIMALS: u32 = 3;

/// Decimals a price grid has in cents: a 1¢ tick (or 5¢ bucket) → 0, 0.1¢ →
/// 1, 0.01¢ → 2.
fn cent_decimals(grid: Decimal) -> u32 {
    grid.checked_mul(dec!(100)).map_or(0, |c| c.normalize().scale()).min(MAX_CENT_DECIMALS)
}

/// A price on `grid` in cents, as Polymarket shows it: exactly the grid's
/// decimals, rounded half away from zero (`{:.N}` on a Decimal truncates).
/// 0.61 on a 1¢ tick → "61", 0.45 on 0.1¢ → "45.0", 0.0455 on 0.01¢ → "4.55".
pub fn grid_cents(p: Decimal, grid: Decimal) -> String {
    let dp = cent_decimals(grid);
    let mut c = (p * dec!(100)).round_dp_with_strategy(dp, RoundingStrategy::MidpointAwayFromZero);
    c.rescale(dp);
    c.to_string()
}

/// A price that can fall between ticks (midpoint, zone edge, distance,
/// change) in cents: the `tick`'s decimals plus only the digits it needs to
/// be exact, so 0.645 on a 1¢ tick → "64.5". A zero tick (unknown) shows it
/// exact with trailing zeros trimmed.
pub fn exact_cents(p: Decimal, tick: Decimal) -> String {
    let mut c =
        (p * dec!(100)).round_dp_with_strategy(MAX_CENT_DECIMALS, RoundingStrategy::MidpointAwayFromZero).normalize();
    let dp = cent_decimals(tick);
    if c.scale() < dp {
        c.rescale(dp);
    }
    c.to_string()
}

/// A share count in full, as Polymarket's book shows it: thousands
/// separators and 2 decimals, rounded half away from zero ("16,013.50").
pub fn fmt_shares(s: Decimal) -> String {
    let mut r = s.round_dp_with_strategy(2, RoundingStrategy::MidpointAwayFromZero);
    r.rescale(2);
    let txt = r.abs().to_string();
    let (int, frac) = txt.split_once('.').unwrap_or((txt.as_str(), "00"));
    let mut out = String::from(if r.is_sign_negative() && !r.is_zero() { "-" } else { "" });
    for (i, ch) in int.chars().enumerate() {
        if i > 0 && (int.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    format!("{out}.{frac}")
}

/// Compact dollars: "$999", "$1.5k", "$2.3M", rounded half away from zero
/// (`{:.N}` on a Decimal truncates). A positive amount under a dollar shows as
/// "<$1" rather than "$0".
pub fn fmt_usd(v: Decimal) -> String {
    fmt_compact(v, "$")
}

/// [`fmt_usd`]'s compact form for any `unit` ("" for a share total).
fn fmt_compact(v: Decimal, unit: &str) -> String {
    let round = |x: Decimal, dp: u32| x.round_dp_with_strategy(dp, RoundingStrategy::MidpointAwayFromZero);
    if v >= dec!(999950) {
        format!("{unit}{:.1}M", round(v / dec!(1000000), 1))
    } else if v >= dec!(999.5) {
        format!("{unit}{:.1}k", round(v / dec!(1000), 1))
    } else if v > Decimal::ZERO && v < Decimal::ONE {
        format!("<{unit}1")
    } else {
        format!("{unit}{:.0}", round(v, 0))
    }
}

/// Low / high / first→last change (all in cents, formatted) over the given
/// price history — for the chart caption. `None` if there's too little history.
pub fn history_range(points: &[(i64, Decimal)]) -> Option<(String, String, String)> {
    if points.len() < 2 {
        return None;
    }
    let mut lo = points[0].1;
    let mut hi = points[0].1;
    for (_, p) in points {
        if *p < lo {
            lo = *p;
        }
        if *p > hi {
            hi = *p;
        }
    }
    // The history's tick isn't known here: each value exact, zeros trimmed.
    let change = points[points.len() - 1].1 - points[0].1;
    let sign = if change >= dec!(0) { "+" } else { "" };
    let cents = |p: Decimal| exact_cents(p, Decimal::ZERO);
    Some((cents(lo), cents(hi), format!("{sign}{}", cents(change))))
}

/// Caption for the chart, labelled by range (e.g. "All-time +2.3¢ · range 8–22¢").
/// `range_label` is "24h" | "1W" | "All-time". Falls back gracefully on thin data.
pub fn chart_caption(points: &[(i64, Decimal)], range_label: &str) -> String {
    match history_range(points) {
        Some((lo, hi, chg)) => format!("{range_label} {chg}\u{00a2} \u{00b7} range {lo}\u{2013}{hi}\u{00a2}"),
        None => format!("{range_label} \u{00b7} not enough history yet"),
    }
}

// ── Price chart (server-rendered inline SVG — no JS/dep) ──────────────────────

/// Build a clean sparkline of the price history: a soft gradient area under a
/// crisp price line, auto-scaled to the data with a little vertical breathing
/// room, plus a faint dotted guide at the latest price. Returns `<svg>…</svg>`
/// markup (render with `|safe`). The reward band is shown on the order-book
/// ladder (where placement happens), not here — keeping the chart uncluttered.
pub fn price_chart_svg(points: &[(i64, Decimal)]) -> String {
    const W: f64 = 600.0;
    const H: f64 = 220.0;
    const PAD_Y: f64 = 16.0;
    if points.len() < 2 {
        return format!(
            "<svg viewBox=\"0 0 {W} {H}\" class=\"chart-svg\" preserveAspectRatio=\"none\">\
             <text x=\"{}\" y=\"{}\" class=\"chart-empty\" text-anchor=\"middle\">Not enough price history yet</text></svg>",
            W / 2.0, H / 2.0
        );
    }
    // Cap to ~120 points (stride-downsample, always keeping the last point) so a
    // wide range like "Max" stays a small, smooth SVG regardless of API density.
    const MAX_POINTS: usize = 120;
    let to_f = |d: Decimal| d.to_string().parse::<f64>().unwrap_or(0.0);
    let kept: Vec<(i64, f64)> = if points.len() > MAX_POINTS {
        let stride = points.len().div_ceil(MAX_POINTS);
        let last = points.len() - 1;
        points
            .iter()
            .enumerate()
            .filter(|(i, _)| i % stride == 0 || *i == last)
            .map(|(_, (t, p))| (*t, to_f(*p)))
            .collect()
    } else {
        points.iter().map(|(t, p)| (*t, to_f(*p))).collect()
    };
    let prices: Vec<f64> = kept.iter().map(|(_, p)| *p).collect();
    let (mut lo, mut hi) = (f64::INFINITY, f64::NEG_INFINITY);
    for &p in &prices {
        lo = lo.min(p);
        hi = hi.max(p);
    }
    if (hi - lo).abs() < f64::EPSILON {
        lo -= 0.01;
        hi += 0.01;
    }
    // Pad the value range ~10% each side so the line never hugs the edges.
    let pad = (hi - lo) * 0.10;
    lo -= pad;
    hi += pad;
    let span = hi - lo;

    // `n` is the length of the (possibly downsampled) `prices`, not of the
    // original points, so the line spans the full width.
    let n = prices.len() as f64;
    let x = |i: usize| (i as f64) / (n - 1.0) * W;
    let y = |p: f64| PAD_Y + (1.0 - (p - lo) / span) * (H - 2.0 * PAD_Y);

    let line: String = prices
        .iter()
        .enumerate()
        .map(|(i, &p)| format!("{}{:.1},{:.1}", if i == 0 { "M" } else { "L" }, x(i), y(p)))
        .collect::<Vec<_>>()
        .join(" ");
    // Close the area down to the baseline and back to the start.
    let last_i = prices.len() - 1;
    let area = format!("{line} L{:.1},{H:.1} L0.0,{H:.1} Z", x(last_i));
    let last_y = y(prices[last_i]);
    // Unique gradient id per SVG (several charts share the page → no dup ids).
    let gid = format!("pf-area-{:x}", points.first().map(|(t, _)| *t).unwrap_or(0) as u64 ^ (prices.len() as u64));

    // For the hover readout (app.js): each plotted point as "unix-seconds,cents"
    // to the finest tick (0.01¢), and the padded value range the y axis maps.
    let pts: String =
        kept.iter().map(|(t, p)| format!("{t},{}", (p * 10000.0).round() / 100.0)).collect::<Vec<_>>().join(";");
    format!(
        "<svg viewBox=\"0 0 {W} {H}\" class=\"chart-svg\" preserveAspectRatio=\"none\" \
         data-pts=\"{pts}\" data-lo=\"{lo:.6}\" data-hi=\"{hi:.6}\" data-h=\"{H}\" data-pad=\"{PAD_Y}\" \
         tabindex=\"0\" role=\"img\" aria-label=\"Price history. Hover, or use the arrow keys, to read a point.\">\
         <defs><linearGradient id=\"{gid}\" x1=\"0\" y1=\"0\" x2=\"0\" y2=\"1\">\
         <stop offset=\"0\" stop-color=\"rgb(108,140,255)\" stop-opacity=\"0.22\"/>\
         <stop offset=\"1\" stop-color=\"rgb(108,140,255)\" stop-opacity=\"0\"/></linearGradient></defs>\
         <path d=\"{area}\" fill=\"url(#{gid})\"/>\
         <line x1=\"0\" y1=\"{last_y:.1}\" x2=\"{W}\" y2=\"{last_y:.1}\" class=\"chart-guide\" vector-effect=\"non-scaling-stroke\"/>\
         <path d=\"{line}\" class=\"chart-line\" fill=\"none\" vector-effect=\"non-scaling-stroke\"/></svg>"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The chart carries each plotted point for the hover readout: the
    /// timestamps survive downsampling, the last point is always kept, and
    /// prices are in cents, rounded.
    #[test]
    fn price_chart_embeds_points_for_hover() {
        let pts: Vec<(i64, Decimal)> =
            (0..500).map(|i| (1_700_000_000 + i * 60, dec!(0.3) + Decimal::new(i, 5))).collect();
        let svg = price_chart_svg(&pts);
        let data = svg.split("data-pts=\"").nth(1).unwrap().split('"').next().unwrap();
        let parsed: Vec<(i64, f64)> = data
            .split(';')
            .map(|p| {
                let (t, c) = p.split_once(',').unwrap();
                (t.parse().unwrap(), c.parse().unwrap())
            })
            .collect();
        assert!(parsed.len() <= 120 && parsed.len() > 100, "{}", parsed.len());
        assert_eq!(parsed[0], (1_700_000_000, 30.0));
        assert_eq!(parsed.last().unwrap().0, 1_700_000_000 + 499 * 60, "last point kept");
        assert!((parsed.last().unwrap().1 - 30.5).abs() < 1e-9, "0.30499 → 30.5¢");
        assert!(parsed.windows(2).all(|w| w[0].0 < w[1].0), "in time order");
        assert!(svg.contains("data-lo=\"") && svg.contains("data-hi=\"") && svg.contains("tabindex=\"0\""));
        // Too little history: the plain placeholder, no hover data.
        assert!(!price_chart_svg(&pts[..1]).contains("data-pts"));
    }

    fn book(best_bid: Decimal, levels: &[(Decimal, Decimal)]) -> BookSnapshot {
        BookSnapshot {
            bids: levels.to_vec(),
            asks: vec![],
            best_bid: Some(best_bid),
            best_ask: None,
            tick_size: dec!(0.01),
            min_order_size: dec!(20),
        }
    }

    /// Your live orders on this outcome at `prices`, and nothing else.
    fn live(prices: &[Decimal]) -> YourOrders {
        YourOrders { live: prices.to_vec(), ..YourOrders::default() }
    }

    #[test]
    fn qualifies_within_band_and_min() {
        let b = book(dec!(0.40), &[(dec!(0.40), dec!(1000))]);
        // midpoint 0.42, max spread 3c → band [0.39, 0.42). Place at 0.40 (2c off).
        let e = evaluate_placement(&b, dec!(0.42), dec!(3), dec!(20), dec!(0.40), dec!(50), false);
        assert!(e.qualifies);
        assert_eq!(e.cents_from_mid, dec!(2.00));
        assert!(e.per_side_meets_min);
    }

    #[test]
    fn does_not_qualify_outside_band() {
        let b = book(dec!(0.40), &[(dec!(0.40), dec!(1000))]);
        // 5c below midpoint, band only 3c → out.
        let e = evaluate_placement(&b, dec!(0.42), dec!(3), dec!(20), dec!(0.37), dec!(50), false);
        assert!(!e.qualifies);
    }

    #[test]
    fn both_sides_halves_size_and_can_break_min() {
        let b = book(dec!(0.40), &[(dec!(0.40), dec!(1000))]);
        // Min is a SHARE count (20). $12 split → $6/side; at 0.40 that's only
        // 15 shares/side < 20 → does not qualify even though it's in band.
        let e = evaluate_placement(&b, dec!(0.42), dec!(3), dec!(20), dec!(0.40), dec!(12), true);
        assert_eq!(e.per_side_size, dec!(6));
        assert_eq!(e.per_side_shares, dec!(15));
        assert!(!e.per_side_meets_min);
        assert!(!e.qualifies);
    }

    #[test]
    fn fill_risk_high_at_or_above_best_bid() {
        let b = book(dec!(0.40), &[(dec!(0.40), dec!(1000))]);
        let e = evaluate_placement(&b, dec!(0.42), dec!(5), dec!(20), dec!(0.40), dec!(50), false);
        assert_eq!(e.fill_risk, FillRisk::High);
    }

    #[test]
    fn fill_risk_low_with_depth_ahead() {
        // Lots of depth between our 0.38 and best bid 0.40 → low risk.
        let b = book(dec!(0.40), &[(dec!(0.40), dec!(1000)), (dec!(0.39), dec!(1000))]);
        let e = evaluate_placement(&b, dec!(0.42), dec!(5), dec!(20), dec!(0.38), dec!(50), false);
        assert_eq!(e.fill_risk, FillRisk::Low);
    }

    #[test]
    fn score_weight_is_quadratic_and_zero_at_band_edge() {
        // v = 4c. At the midpoint → 1; 2c away → (2/4)² = 0.25; at/after edge → 0.
        assert_eq!(score_weight(dec!(0.50), dec!(0.50), dec!(4)), dec!(1));
        assert_eq!(score_weight(dec!(0.50), dec!(0.48), dec!(4)), dec!(0.25));
        assert_eq!(score_weight(dec!(0.50), dec!(0.46), dec!(4)), dec!(0));
        assert_eq!(score_weight(dec!(0.50), dec!(0.40), dec!(4)), dec!(0));
        // No reward program → 0.
        assert_eq!(score_weight(dec!(0.50), dec!(0.49), dec!(0)), dec!(0));
    }

    #[test]
    fn one_sided_is_divided_by_three_in_range_and_zero_outside() {
        let w = dec!(0.9);
        // Midpoint inside [0.10, 0.90]: one-sided scores w / 3.
        assert_eq!(effective_weight(dec!(0.50), w, None), dec!(0.3));
        // Outside: one-sided scores nothing.
        assert_eq!(effective_weight(dec!(0.05), w, None), dec!(0));
        assert_eq!(effective_weight(dec!(0.95), w, None), dec!(0));
        // Two-sided outside the range: the weaker leg counts.
        assert_eq!(effective_weight(dec!(0.05), w, Some(dec!(0.4))), dec!(0.4));
        // Two-sided inside: max(min(a,b), max(a,b)/3).
        assert_eq!(effective_weight(dec!(0.50), w, Some(dec!(0.6))), dec!(0.6));
        assert_eq!(effective_weight(dec!(0.50), w, Some(dec!(0.1))), dec!(0.3));
    }

    #[test]
    fn presets_hit_their_target_weight_and_stay_below_best_bid() {
        // mid 0.50, v = 10c, tick 0.001: plenty of resolution.
        let ps = placement_presets(dec!(0.50), dec!(10), dec!(0.001), Some(dec!(0.499)));
        let keys: Vec<_> = ps.iter().map(|p| p.key).collect();
        assert_eq!(keys, vec!["safer", "balanced", "tight"]);
        for (p, target) in ps.iter().zip([dec!(0.25), dec!(0.5), dec!(0.75)]) {
            assert!(p.weight >= target, "{} weight {} < {}", p.key, p.weight, target);
            assert!(p.price < dec!(0.499));
        }
        // Safer: s ≤ 5c → 0.450, weight exactly 0.25.
        assert_eq!(ps[0].price, dec!(0.45));
        assert_eq!(ps[0].weight, dec!(0.25));
    }

    #[test]
    fn presets_never_suggest_a_zero_score_price() {
        // Coarse tick vs. a tight band: presets may collapse but never score 0.
        let ps = placement_presets(dec!(0.505), dec!(3), dec!(0.01), Some(dec!(0.50)));
        assert!(!ps.is_empty());
        assert!(ps.iter().all(|p| p.weight > dec!(0) && p.price < dec!(0.50)));
        // No rewards → no presets.
        assert!(placement_presets(dec!(0.50), dec!(0), dec!(0.01), None).is_empty());
    }

    #[test]
    fn ladder_marks_your_live_orders() {
        let mut b = book(dec!(0.40), &[(dec!(0.40), dec!(100)), (dec!(0.38), dec!(50))]);
        b.asks = vec![(dec!(0.42), dec!(10))];
        b.best_ask = Some(dec!(0.42));
        let l = build_ladder(&b, dec!(0.41), dec!(3), 10, &live(&[dec!(0.38)]), dec!(0.01));
        let marked: Vec<_> = l.bids.iter().filter(|r| r.is_live_mine).map(|r| r.price_raw.clone()).collect();
        assert_eq!(marked, vec!["0.38".to_string()]);
        assert!(l.asks.iter().all(|r| !r.is_live_mine));
    }

    #[test]
    fn depth_bars_follow_the_running_total_on_one_scale_for_both_sides() {
        // A big wall far out (300) after small near levels: per-level bars would
        // draw the 100-share row bigger than the 150-total row next to it.
        let mut b = book(dec!(0.40), &[(dec!(0.40), dec!(100)), (dec!(0.39), dec!(50)), (dec!(0.38), dec!(300))]);
        b.asks = vec![(dec!(0.42), dec!(200)), (dec!(0.43), dec!(50))];
        b.best_ask = Some(dec!(0.42));
        let l = build_ladder(&b, dec!(0.41), dec!(3), 10, &YourOrders::default(), dec!(0.01));
        // Bids total 100 → 150 → 450; asks 200 → 250. The deeper side (450) is 100%.
        let bid_pct: Vec<u32> = l.bids.iter().map(|r| r.depth_pct).collect();
        assert_eq!(bid_pct, vec![22, 33, 100]);
        let bid_tot: Vec<&str> = l.bids.iter().map(|r| r.total.as_str()).collect();
        assert_eq!(bid_tot, vec!["100", "150", "450"]);
        // Asks are listed high → low (best ask next to the spread), so their bars
        // shrink toward the spread: 0.43 (total 250) then 0.42 (total 200).
        let ask_pct: Vec<(String, u32)> = l.asks.iter().map(|r| (r.price_raw.clone(), r.depth_pct)).collect();
        assert_eq!(ask_pct, vec![("0.43".to_string(), 56), ("0.42".to_string(), 44)]);
        // Bars never shrink moving away from the spread.
        assert!(l.bids.windows(2).all(|w| w[0].depth_pct <= w[1].depth_pct));
        assert!(l.asks.windows(2).all(|w| w[0].depth_pct >= w[1].depth_pct));
        // An empty book draws no bars (no division by zero).
        let empty = BookSnapshot {
            bids: vec![],
            asks: vec![],
            best_bid: None,
            best_ask: None,
            tick_size: dec!(0.01),
            min_order_size: dec!(5),
        };
        let l = build_ladder(&empty, dec!(0.5), dec!(3), 10, &YourOrders::default(), dec!(0.01));
        assert!(l.bids.is_empty() && l.asks.is_empty());
        // Grouping (5¢ buckets) keeps bars and totals in step.
        let g = build_ladder(&b, dec!(0.41), dec!(3), 10, &YourOrders::default(), dec!(0.05));
        assert_eq!(g.bids.len(), 2, "0.40 | 0.39+0.38 → 0.35 bucket");
        assert_eq!(g.bids.last().unwrap().depth_pct, 100);
        assert_eq!(g.bids[0].total, "100");
    }

    #[test]
    fn ladder_shows_cumulative_usd_depth() {
        // bids: 100 @ 0.40 = $40, then 50 @ 0.38 = $19 → cumulative $40, $59.
        let b = book(dec!(0.40), &[(dec!(0.40), dec!(100)), (dec!(0.38), dec!(50))]);
        let l = build_ladder(&b, dec!(0.41), dec!(3), 10, &YourOrders::default(), dec!(0.01));
        assert_eq!(l.bids[0].total_usd, "$40");
        assert_eq!(l.bids[1].total_usd, "$59");
        assert_eq!(l.bids[1].total, "150");
    }

    #[test]
    fn fmt_usd_rounds_and_never_shows_zero_for_dust() {
        assert_eq!(fmt_usd(dec!(0)), "$0");
        assert_eq!(fmt_usd(dec!(0.4)), "<$1", "a tiny level isn't $0");
        assert_eq!(fmt_usd(dec!(0.99)), "<$1");
        assert_eq!(fmt_usd(dec!(1)), "$1");
        assert_eq!(fmt_usd(dec!(1.5)), "$2", "half away from zero");
        assert_eq!(fmt_usd(dec!(999.4)), "$999");
        assert_eq!(fmt_usd(dec!(999.5)), "$1.0k", "never \"$1000\"");
        assert_eq!(fmt_usd(dec!(1549)), "$1.5k");
        assert_eq!(fmt_usd(dec!(1550)), "$1.6k", "rounded, not truncated");
        assert_eq!(fmt_usd(dec!(999949)), "$999.9k");
        assert_eq!(fmt_usd(dec!(999950)), "$1.0M", "never \"$1000.0k\"");
        assert_eq!(fmt_usd(dec!(2345678)), "$2.3M");
    }

    /// A book with these bids and asks on a `tick` grid (best = first level).
    fn book_on(tick: Decimal, bids: &[(Decimal, Decimal)], asks: &[(Decimal, Decimal)]) -> BookSnapshot {
        BookSnapshot {
            bids: bids.to_vec(),
            asks: asks.to_vec(),
            best_bid: bids.first().map(|l| l.0),
            best_ask: asks.first().map(|l| l.0),
            tick_size: tick,
            min_order_size: dec!(5),
        }
    }

    #[test]
    fn grouped_ladder_preserves_cumulative_usd_on_both_sides() {
        let b = book_on(
            dec!(0.001),
            &[(dec!(0.20), dec!(100)), (dec!(0.038), dec!(100)), (dec!(0.032), dec!(100))],
            &[(dec!(0.80), dec!(100)), (dec!(0.962), dec!(100)), (dec!(0.968), dec!(100))],
        );
        for group in [dec!(0.01), dec!(0.05), dec!(0.10)] {
            let l = build_ladder(&b, dec!(0.50), dec!(3), 2, &YourOrders::default(), group);
            // The two low bids add $7 even in the 0¢ bucket; the two high asks add $193.
            assert_eq!(
                (
                    l.bids[0].total_usd.as_str(),
                    l.bids[1].total_usd.as_str(),
                    l.asks[1].total_usd.as_str(),
                    l.asks[0].total_usd.as_str(),
                ),
                ("$20", "$27", "$80", "$273"),
                "group {group}",
            );
        }
    }

    fn prices(rows: &[LadderRow]) -> Vec<&str> {
        rows.iter().map(|r| r.price_cents.as_str()).collect()
    }

    /// Prices show the tick's decimals, as Polymarket shows them: 0.01¢
    /// levels stay distinct, a 1¢ book has no ".0", a 0.1¢ book keeps it.
    #[test]
    fn ladder_prices_carry_exactly_the_ticks_decimals() {
        let fine = book_on(
            dec!(0.0001),
            &[(dec!(0.0459), dec!(1)), (dec!(0.0456), dec!(1)), (dec!(0.0455), dec!(1)), (dec!(0.0001), dec!(1))],
            &[(dec!(0.0461), dec!(1)), (dec!(0.9999), dec!(1))],
        );
        let l = build_ladder(&fine, dec!(0.046), dec!(3), 10, &YourOrders::default(), dec!(0.0001));
        assert_eq!(prices(&l.bids), vec!["4.59", "4.56", "4.55", "0.01"]);
        assert_eq!(prices(&l.asks), vec!["99.99", "4.61"]);
        assert_eq!((l.best_bid_cents.as_str(), l.best_ask_cents.as_str()), ("4.59", "4.61"));
        assert_eq!((l.spread_cents.as_str(), l.midpoint_cents.as_str()), ("0.02", "4.60"));
        assert_eq!((l.band_lo_cents.as_str(), l.band_hi_cents.as_str()), ("1.60", "7.60"));

        let cent = book_on(dec!(0.01), &[(dec!(0.64), dec!(1)), (dec!(0.61), dec!(1))], &[(dec!(0.65), dec!(1))]);
        let l = build_ladder(&cent, dec!(0.645), dec!(3.5), 10, &YourOrders::default(), dec!(0.01));
        assert_eq!(prices(&l.bids), vec!["64", "61"]);
        assert_eq!((l.best_bid_cents.as_str(), l.spread_cents.as_str()), ("64", "1"));
        assert_eq!(l.midpoint_cents, "64.5", "a midpoint between ticks keeps its half cent");
        assert_eq!((l.band_lo_cents.as_str(), l.band_hi_cents.as_str()), ("61", "68"));
        // 5¢ buckets show whole cents.
        let g = build_ladder(&cent, dec!(0.645), dec!(3.5), 10, &YourOrders::default(), dec!(0.05));
        assert_eq!(prices(&g.bids), vec!["60"]);

        let tenth = book_on(dec!(0.001), &[(dec!(0.454), dec!(1)), (dec!(0.45), dec!(1))], &[(dec!(1), dec!(1))]);
        let l = build_ladder(&tenth, dec!(0.5), dec!(3), 10, &YourOrders::default(), dec!(0.001));
        assert_eq!(prices(&l.bids), vec!["45.4", "45.0"]);
        assert_eq!(prices(&l.asks), vec!["100.0"]);
        // An empty side of a zero-price book still formats.
        let zero = book_on(dec!(0.01), &[(dec!(0), dec!(1))], &[]);
        let l = build_ladder(&zero, dec!(0), dec!(3), 10, &YourOrders::default(), dec!(0.01));
        assert_eq!((prices(&l.bids), l.best_ask_cents.as_str()), (vec!["0"], "—"));
    }

    /// After a live tick change (1¢ → 0.1¢) the book still carries the old
    /// tick: quotes between its levels keep their digits and never merge.
    #[test]
    fn ladder_quotes_off_a_stale_tick_keep_their_digits() {
        let b = book_on(dec!(0.01), &[(dec!(0.965), dec!(1)), (dec!(0.96), dec!(1))], &[(dec!(0.97), dec!(1))]);
        let l = build_ladder(&b, dec!(0.9675), dec!(3), 10, &YourOrders::default(), dec!(0.01));
        assert_eq!((l.best_bid_cents.as_str(), l.best_ask_cents.as_str()), ("96.5", "97"));
        assert_eq!(l.spread_cents, "0.5");
        assert_eq!(prices(&l.bids), vec!["96.5", "96"]);
        assert_eq!(prices(&l.asks), vec!["97"]);
        // Grouped into 1¢ buckets on a 0.1¢ book, rows keep the bucket's decimals.
        let fine = BookSnapshot { tick_size: dec!(0.001), ..b };
        let g = build_ladder(&fine, dec!(0.9675), dec!(3), 10, &YourOrders::default(), dec!(0.01));
        assert_eq!(prices(&g.bids), vec!["96"]);
    }

    /// The shares column is the full count with thousands separators and 2
    /// decimals; the running totals stay compact but are rounded, not cut.
    #[test]
    fn ladder_shares_are_full_and_totals_are_rounded() {
        let b = book_on(
            dec!(0.01),
            &[(dec!(0.40), dec!(12.9)), (dec!(0.39), dec!(16013.5)), (dec!(0.38), dec!(0))],
            &[(dec!(0.42), dec!(1999.99))],
        );
        let l = build_ladder(&b, dec!(0.41), dec!(3), 10, &YourOrders::default(), dec!(0.01));
        let sizes: Vec<&str> = l.bids.iter().map(|r| r.size.as_str()).collect();
        assert_eq!(sizes, vec!["12.90", "16,013.50", "0.00"]);
        let totals: Vec<&str> = l.bids.iter().map(|r| r.total.as_str()).collect();
        assert_eq!(totals, vec!["13", "16.0k", "16.0k"]);
        assert_eq!((l.asks[0].size.as_str(), l.asks[0].total.as_str()), ("1,999.99", "2.0k"));
    }

    /// The chart caption keeps every digit of the range and the change.
    #[test]
    fn history_range_never_cuts_a_digit() {
        let pts = [(1, dec!(0.10)), (2, dec!(0.0541)), (3, dec!(0.0541))];
        assert_eq!(history_range(&pts), Some(("5.41".into(), "10".into(), "-4.59".into())));
        let up = [(1, dec!(0.61)), (2, dec!(0.645))];
        assert_eq!(history_range(&up), Some(("61".into(), "64.5".into(), "+3.5".into())));
    }

    /// The ask rows that carry a mirrored tag: (price, tag).
    fn mirrored(l: &Ladder) -> Vec<(String, String)> {
        l.asks.iter().filter_map(|r| r.mirror_tag.clone().map(|t| (r.price_raw.clone(), t))).collect()
    }

    /// A BUY on the other outcome at p rests on this book as a SELL at 1 − p:
    /// that ask row carries "YOUR YES @ p¢", p being our real price. Asks are
    /// grouped by rounding up (bids round down), so with 1¢/5¢/10¢ buckets
    /// the tag follows the bucket the ladder puts 1 − p in.
    #[test]
    fn ladder_marks_your_other_outcome_order_on_its_mirrored_ask() {
        // The No book (tick 0.001). Our live Yes bids at 90.0¢ and 89.4¢ rest
        // here as asks at 0.100 and 0.106.
        let mut b = book(dec!(0.09), &[(dec!(0.09), dec!(100))]);
        b.asks = vec![
            (dec!(0.10), dec!(5)),
            (dec!(0.101), dec!(10)),
            (dec!(0.106), dec!(500)),
            (dec!(0.112), dec!(20)),
            (dec!(0.16), dec!(30)),
        ];
        b.best_ask = Some(dec!(0.10));
        b.tick_size = dec!(0.001);
        let yours = YourOrders {
            other_label: "Yes".into(),
            other_live: vec![dec!(0.90), dec!(0.894)],
            ..YourOrders::default()
        };
        let at = |group| mirrored(&build_ladder(&b, dec!(0.095), dec!(3), 10, &yours, group));
        let tag = |px: &str, t: &str| (px.to_string(), t.to_string());
        let (yes90, yes894) = ("YOUR YES @ 90.0¢", "YOUR YES @ 89.4¢");
        // Raw tick: the exact levels.
        assert_eq!(at(dec!(0.001)), vec![tag("0.106", yes894), tag("0.1", yes90)]);
        // 1¢: 0.106 rounds up to 0.11; 0.100 is its own bucket.
        assert_eq!(at(dec!(0.01)), vec![tag("0.11", yes894), tag("0.1", yes90)]);
        // 5¢: 0.101-0.112 share 0.15; 0.100 stays 0.10, never 0.15.
        assert_eq!(at(dec!(0.05)), vec![tag("0.15", yes894), tag("0.1", yes90)]);
        // 10¢: everything above 0.10 is 0.2.
        assert_eq!(at(dec!(0.10)), vec![tag("0.2", yes894), tag("0.1", yes90)]);
        // Two of our orders in one bucket share its row, highest first.
        let two = YourOrders { other_live: vec![dec!(0.892), dec!(0.894)], ..yours };
        let l = build_ladder(&b, dec!(0.095), dec!(3), 10, &two, dec!(0.10));
        assert_eq!(mirrored(&l), vec![tag("0.2", "YOUR YES @ 89.4¢, 89.2¢")]);
        // Bids never carry a mirrored tag, and no ask is a "YOU" row.
        assert!(l.bids.iter().all(|r| r.mirror_tag.is_none()));
        assert!(l.asks.iter().all(|r| !r.is_live_mine));
    }

    /// Without an order on the other outcome no ask is tagged, and our own
    /// bids on this outcome are never mirrored onto this book's asks.
    #[test]
    fn ladder_tags_no_ask_without_an_order_on_the_other_outcome() {
        let mut b = book(dec!(0.40), &[(dec!(0.40), dec!(100)), (dec!(0.38), dec!(50))]);
        b.asks = vec![(dec!(0.42), dec!(10)), (dec!(0.62), dec!(10))];
        b.best_ask = Some(dec!(0.42));
        let l = build_ladder(&b, dec!(0.41), dec!(3), 10, &live(&[dec!(0.38)]), dec!(0.01));
        assert!(mirrored(&l).is_empty());
    }

    /// The "YOU" row says how much of other traders' money is ahead of the
    /// order: bids above its price up to the best bid, our own orders left out
    /// (as the engine counts depth ahead).
    #[test]
    fn your_bid_row_shows_other_peoples_money_ahead_of_it() {
        // $40 at 0.40; $39 at 0.39, $20 of it ours (another leg); our order
        // at 0.38; more below it. Ahead of 0.38: $40 + $19 = $59.
        let b = book(
            dec!(0.40),
            &[(dec!(0.40), dec!(100)), (dec!(0.39), dec!(100)), (dec!(0.38), dec!(200)), (dec!(0.37), dec!(50))],
        );
        let yours = YourOrders {
            live: vec![dec!(0.38)],
            resting: vec![(dec!(0.39), dec!(20)), (dec!(0.38), dec!(50))],
            ..YourOrders::default()
        };
        let ahead = |l: &Ladder| -> Vec<(String, Option<String>)> {
            l.bids.iter().map(|r| (r.price_raw.clone(), r.ahead_usd.clone())).collect()
        };
        let row = |px: &str, a: Option<&str>| (px.to_string(), a.map(str::to_string));
        let l = build_ladder(&b, dec!(0.41), dec!(3), 10, &yours, dec!(0.01));
        assert_eq!(ahead(&l), vec![row("0.4", None), row("0.39", None), row("0.38", Some("$59")), row("0.37", None)]);
        // Grouped (5¢): our row is the 0.35 bucket; the amount is still for our real price.
        let g = build_ladder(&b, dec!(0.41), dec!(3), 10, &yours, dec!(0.05));
        assert_eq!(ahead(&g), vec![row("0.4", None), row("0.35", Some("$59"))]);
        // At the best bid nothing is ahead.
        let front = YourOrders { live: vec![dec!(0.40)], ..YourOrders::default() };
        let l = build_ladder(&b, dec!(0.41), dec!(3), 10, &front, dec!(0.01));
        assert_eq!(l.bids[0].ahead_usd.as_deref(), Some("$0"));
        // Two of ours in one bucket: the tag is for the one nearer the front.
        let two = YourOrders { live: vec![dec!(0.37), dec!(0.38)], ..yours };
        let g = build_ladder(&b, dec!(0.41), dec!(3), 10, &two, dec!(0.05));
        assert_eq!(g.bids[1].ahead_usd.as_deref(), Some("$59"));
    }

    const TOKEN: &str = "71321045679252212594626385532706912750332728571942532289631379312455583992563";

    fn token() -> U256 {
        token_u256(TOKEN).unwrap()
    }

    /// Runs the pager over canned reply bodies, one per call, recording each query.
    async fn pages(bodies: &[&str]) -> (Result<Vec<(i64, Decimal)>>, Vec<Vec<(String, String)>>) {
        let mut calls: Vec<Vec<(String, String)>> = Vec::new();
        let result = history_pages(token(), Interval::OneWeek, async |query| {
            calls.push(query.iter().map(|(k, v)| (k.to_string(), v.clone())).collect());
            parse_history_page(bodies[calls.len() - 1].as_bytes())
        })
        .await;
        (result, calls)
    }

    fn pair(k: &str, v: &str) -> (String, String) {
        (k.to_string(), v.to_string())
    }

    #[test]
    fn history_query_names_the_token_and_range_the_data_api_accepts() {
        for (interval, name) in [(Interval::OneDay, "1d"), (Interval::OneWeek, "1w"), (Interval::Max, "max")] {
            let query = history_query(token(), interval);
            assert_eq!(query, vec![("token_id", TOKEN.to_string()), ("interval", name.to_string())]);
        }
    }

    #[tokio::test]
    async fn history_parses_a_data_api_page_with_exact_prices() {
        // Shape as returned by GET /v2/prices-history (trimmed), Dec 2026.
        let body = r#"{"data":[{"timestamp":1796473500,"price":0.4415,"resolution_seconds":300},
            {"timestamp":1796473800,"price":0.215,"resolution_seconds":300},
            {"timestamp":1796474100,"price":1,"resolution_seconds":300}],
            "pagination":{"limit":10000,"offset":0,"has_more":false,"next_cursor":null}}"#;
        let (points, calls) = pages(&[body]).await;
        assert_eq!(points.unwrap(), vec![(1796473500, dec!(0.4415)), (1796473800, dec!(0.215)), (1796474100, dec!(1))]);
        assert_eq!(calls, vec![vec![pair("token_id", TOKEN), pair("interval", "1w")]]);
    }

    #[tokio::test]
    async fn history_with_no_points_is_empty_not_an_error() {
        let body = r#"{"data":[],"pagination":{"limit":10000,"offset":0,"has_more":false,"next_cursor":null}}"#;
        assert_eq!(pages(&[body]).await.0.unwrap(), vec![]);
        // No pagination block at all is a single page too.
        assert_eq!(pages(&[r#"{"data":[]}"#]).await.0.unwrap(), vec![]);
    }

    #[tokio::test]
    async fn history_error_or_junk_body_is_an_error_not_an_empty_history() {
        for body in [
            r#"{"error":"CLOB price history has been retired"}"#,
            r#"{"error":"invalid params"}"#,
            "<html>Bad gateway</html>",
            "",
            r#"{"data":[{"timestamp":1796473500}]}"#,
            r#"{"data":[{"timestamp":1796473500,"price":"n/a"}]}"#,
            r#"{"data":{"timestamp":1796473500,"price":0.4}}"#,
        ] {
            assert!(pages(&[body]).await.0.is_err(), "{body}");
        }
    }

    #[tokio::test]
    async fn history_follows_the_cursor_and_keeps_the_latest_prices() {
        let first = r#"{"data":[{"timestamp":100,"price":0.51},{"timestamp":200,"price":0.215}],
            "pagination":{"limit":2,"offset":0,"has_more":true,"next_cursor":"eyJwYWdlIjoyfQ"}}"#;
        let second = r#"{"data":[{"timestamp":300,"price":0.235}],
            "pagination":{"limit":2,"offset":2,"has_more":false,"next_cursor":null}}"#;
        let (points, calls) = pages(&[first, second]).await;
        assert_eq!(points.unwrap(), vec![(100, dec!(0.51)), (200, dec!(0.215)), (300, dec!(0.235))]);
        let base = vec![pair("token_id", TOKEN), pair("interval", "1w")];
        let mut paged = base.clone();
        paged.push(pair("cursor", "eyJwYWdlIjoyfQ"));
        assert_eq!(calls, vec![base, paged]);
    }

    #[tokio::test]
    async fn history_points_come_out_oldest_first() {
        let first = r#"{"data":[{"timestamp":300,"price":0.3}],"pagination":{"has_more":true,"next_cursor":"c2"}}"#;
        let second = r#"{"data":[{"timestamp":100,"price":0.1},{"timestamp":200,"price":0.2}]}"#;
        let points = pages(&[first, second]).await.0.unwrap();
        assert_eq!(points.iter().map(|(t, _)| *t).collect::<Vec<_>>(), [100, 200, 300]);
    }

    #[tokio::test]
    async fn history_that_wont_finish_paging_is_an_error_not_a_cut_chart() {
        let more = r#"{"data":[{"timestamp":100,"price":0.5}],"pagination":{"has_more":true,"next_cursor":"same"}}"#;
        let (result, calls) = pages(&[more; HISTORY_MAX_PAGES + 1]).await;
        assert!(result.is_err());
        assert_eq!(calls.len(), HISTORY_MAX_PAGES);
        for cursor in ["null", r#""""#] {
            let body = format!(r#"{{"data":[],"pagination":{{"has_more":true,"next_cursor":{cursor}}}}}"#);
            let (result, calls) = pages(&[&body]).await;
            assert!(result.is_err(), "{body}");
            assert_eq!(calls.len(), 1);
        }
        // A failed later page fails the whole history.
        let (result, _) = pages(&[more, r#"{"error":"rate limited"}"#]).await;
        assert!(result.is_err());
    }
}

#[cfg(test)]
mod live {
    use polymarket_client_sdk_v2::clob::types::Interval;
    use rust_decimal::Decimal;

    #[tokio::test]
    #[ignore = "network"]
    async fn a_busy_market_has_price_history_for_every_range() {
        #[derive(serde::Deserialize)]
        struct M {
            #[serde(rename = "clobTokenIds")]
            token_ids: String,
        }
        let url = "https://gamma-api.polymarket.com/markets?active=true&closed=false&order=volume24hr&ascending=false&limit=1";
        let m: Vec<M> = reqwest::get(url).await.unwrap().json().await.unwrap();
        let tokens: Vec<String> = serde_json::from_str(&m[0].token_ids).unwrap();
        for interval in [Interval::OneDay, Interval::OneWeek, Interval::Max] {
            let points = super::fetch_history(&tokens[0], interval).await.unwrap();
            assert!(points.len() >= 2, "{interval}: {} points", points.len());
            assert!(points.windows(2).all(|w| w[0].0 < w[1].0), "{interval}: not in time order");
            assert!(points.iter().all(|(_, p)| (Decimal::ZERO..=Decimal::ONE).contains(p)));
        }
    }
}

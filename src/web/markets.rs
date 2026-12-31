//! Market lifecycle: browse reward-eligible markets, resolve a pasted URL, the
//! interactive market view (live book, price chart, placement preview), and
//! add / edit / pause / resume / remove. Write-through — handlers mutate
//! `AppState` directly and persist atomically while still holding the engine
//! lock (rollback on save failure).

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use askama::Template;
use axum::body::Bytes;
use axum::extract::rejection::FormRejection;
use axum::extract::{FromRequest, Path, Query, RawForm, State};
use axum::http::HeaderMap;
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::Form;
use chrono::Utc;
use futures_util::stream::Stream;
use polymarket_client_sdk_v2::clob::types::Interval;
use rust_decimal::{Decimal, RoundingStrategy};
use rust_decimal_macros::dec;
use serde::de::DeserializeOwned;
use serde::Deserialize;
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::{Notify, OwnedRwLockWriteGuard, RwLock};
use tower_sessions::Session;

use crate::cache::TtlCache;
use crate::engine::alerts::{count, Alerter};
use crate::engine::executor::Executor;
use crate::engine::placer::{readable_error, Fate, OrderApi};
use crate::engine::ws_manager::AppState;
use crate::engine::{pairing, zone_data};
use crate::notify::{MarketToggles, Notifications, NotifySettings};
use crate::rewards::gamma_resolve::{self, MarketRef};
use crate::rewards::market_liquidity::{self, Liquidity};
#[cfg(test)]
use crate::rewards::markets_browse::parse_end_date;
use crate::rewards::markets_browse::{
    Band, BrowseQuery, Category, Farmed, LiquidityFilter, MinTimeLeft, RowFilters, Scan, ScanEnd, ScanError,
    ScanRequest, ZeroRewards, INITIAL_CURSOR, SCAN_TARGET,
};
use crate::rewards::{market_data, market_flow, markets_browse};
use crate::types::{AlertKind, EnginePhase, MarketConfig, OrderStatus, WsCommand};

use super::auth::{csrf_token, verify_csrf};
use super::dashboard::{
    cents, last_call_until, render_markets_table, render_markets_table_partly, until, usd_exact, with_notice_toast,
};
use super::input;
use super::rewards;
use super::setup_paste;
use super::shell::{render, shell, Shell};
use super::state::{EngineHandle, WebState};
use super::watchlist::{ConditionId, WatchedMarket};

/// Hard upper bound on any handler-initiated network call — a request
/// handler must not hang on a flaky upstream.
const NETWORK_TIMEOUT: Duration = Duration::from_secs(8);
/// Book levels per side on the ladder (the ladder area scrolls).
const LADDER_LEVELS: usize = 50;
/// Live-book pushes are coalesced to at most one per this interval.
const BOOK_PUSH_MIN_INTERVAL: Duration = Duration::from_millis(250);

/// Find Markets' listing pages, keyed by the exact query Polymarket gets (so a
/// filter checked on the rows reuses the pages another one read). A cold page
/// takes Polymarket 1–3 s, so pages are served stale-while-revalidate: instant
/// after the first load. A 500-row page is about 0.5 MB parsed.
static BROWSE: LazyLock<Arc<TtlCache<Arc<markets_browse::RewardsMultiResponse>>>> =
    LazyLock::new(|| Arc::new(TtlCache::with_capacity(Duration::from_secs(60), 64)));
/// Time limit on one Find Markets request, every page and Gamma call in it.
pub(super) const BROWSE_TIMEOUT: Duration = Duration::from_secs(15);

/// Schemes a pasted market URL may have. Anything else (file:, javascript:,
/// data:, …) can't be a Polymarket link, so it is rejected up front. The URL
/// itself is never fetched; only the slug taken from it is sent to Gamma.
const ALLOWED_URL_SCHEMES: &[&str] = &["http", "https"];

/// Sanitize a user-entered market/event URL before resolving it.
///
/// Pasted URLs can contain invisible control characters (NUL, BEL, ESC, …)
/// that slip through copy/paste, OCR, or hand-editing and confuse the link
/// reader (`gamma_resolve::resolve_url`) into producing garbage. They are stripped here.
/// Share links (e.g. `.../event/some-market?tid=123` or `...#fragment`) also
/// carry query strings and fragments that would leak into the slug, so
/// everything from the first `?` or `#` onward is cut as well. The scheme is
/// then validated: only `http`/`https` are accepted, so a pasted `javascript:`
/// or `file:` URL is rejected before the slug is parsed (the pasted URL is
/// never fetched; only the extracted slug is sent to the Gamma API).
///
/// Returns the cleaned URL on success, or an error message suitable for the
/// user-facing error template.
fn sanitize_market_url(raw: &str) -> Result<String, String> {
    let cleaned: String = raw.chars().filter(|&c| !c.is_control()).collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        return Err("Paste a Polymarket market or event URL first.".into());
    }
    // A bare slug ("lol-blg-gen-2026-11-14") is read as an event page link.
    if gamma_resolve::valid_slug(trimmed) {
        return Ok(format!("https://polymarket.com/event/{trimmed}"));
    }

    // If the input starts with a URI scheme (RFC 3986 `scheme:`), the scheme
    // must be http or https. This is detected even without `//` — e.g.
    // `javascript:alert(1)` has a scheme and is rejected, not treated as
    // scheme-less. Host:port inputs (`polymarket.com:443`) are NOT schemes:
    // a dotted head is a hostname, so they fall through and get `https://`
    // prepended, same as plain scheme-less URLs (`polymarket.com/event/x`).
    let normalized = match split_scheme(trimmed) {
        Some((scheme, rest)) => {
            if !ALLOWED_URL_SCHEMES.iter().any(|s| *s == scheme) {
                return Err(format!("URL scheme must be http or https (got \"{scheme}\")."));
            }
            if rest.starts_with("//") {
                trimmed.to_string()
            } else {
                // `http:host/path` (no `//`) — normalise to `http://host/path`.
                format!("{scheme}://{rest}")
            }
        }
        None => format!("https://{}", trimmed),
    };

    // Drop query strings and fragments: share links append tracking params
    // (?tid=...) and anchors (#...) that would otherwise pollute the slug
    // the extractor derives from the path.
    let path_only = match normalized.find(['?', '#']) {
        Some(idx) => &normalized[..idx],
        None => &normalized,
    };
    if path_only.is_empty() {
        return Err("Paste a Polymarket market or event URL first.".into());
    }
    Ok(path_only.to_string())
}

/// What text pasted or typed into a market box asks for.
#[derive(Debug, PartialEq)]
enum Pasted {
    /// A market view on a polyfarmer dashboard (ours or a friend's): only the
    /// validated slug is kept, so opening it never leaves this dashboard.
    DashboardSlug(String),
    /// A Polymarket link or bare slug, cleaned by [`sanitize_market_url`].
    PolymarketUrl(String),
    /// Plain words for the market search.
    Search(String),
}

/// The message for refused secret-shaped text. It never repeats the text.
const SECRET_REFUSED: &str = "That looks like a key or secret, so it wasn't pasted.";

/// Read a market box's text: a dashboard market link, plain words (with a space,
/// or one word that is neither a slug nor link-shaped), else a Polymarket link.
/// A bare slug needs a hyphen: Polymarket slugs always have one, so a lone
/// word such as "bitcoin" is a search, not a slug. Secret-shaped text is
/// refused first, so it never reaches a redirect, a search or Polymarket.
fn read_pasted(raw: &str) -> Result<Pasted, String> {
    if looks_secret(raw) {
        return Err(SECRET_REFUSED.into());
    }
    let cleaned: String = raw.chars().filter(|&c| !c.is_control()).collect();
    let text = cleaned.trim();
    if let Some(slug) = dashboard_view_slug(text) {
        return slug.map(Pasted::DashboardSlug);
    }
    // A web link may carry spaces in its query or fragment, so it is a link
    // before the "a space means words" rule applies.
    let web_link = is_polymarket_host(text)
        || split_scheme(text).is_some_and(|(scheme, _)| ALLOWED_URL_SCHEMES.contains(&scheme.as_str()));
    let bare_slug = gamma_resolve::valid_slug(text) && text.contains('-');
    let link_shaped = web_link
        || (!text.contains(char::is_whitespace)
            && (bare_slug || split_scheme(text).is_some() || text.contains(['/', '.'])));
    if !text.is_empty() && !link_shaped {
        return Ok(Pasted::Search(text.to_string()));
    }
    sanitize_market_url(text).map(Pasted::PolymarketUrl)
}

/// Scheme-less text starting with the Polymarket host (`polymarket.com/…`).
fn is_polymarket_host(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    ["polymarket.com", "www.polymarket.com"].iter().any(|host| {
        lower.strip_prefix(host).is_some_and(|rest| rest.is_empty() || rest.starts_with(['/', '?', '#', ':']))
    })
}

/// Whether text holds a wallet key: a run of 64+ hex digits (with or without
/// `0x`) or a PEM private key. Checked as given and with control characters
/// removed, so a key split by a tab or newline is still caught.
fn looks_secret(raw: &str) -> bool {
    let is_key = |text: &str| {
        text.split(|c: char| !c.is_ascii_hexdigit()).any(|run| run.len() >= 64) || text.contains("PRIVATE KEY")
    };
    let cleaned: String = raw.chars().filter(|&c| !c.is_control()).collect();
    is_key(raw) || is_key(&cleaned)
}

/// The market slug of a dashboard link (`http(s)://<any host>/markets/view?slug=…`),
/// or `None` when the text is not such a link. The host is ignored on purpose:
/// only the slug is used, and it must pass [`gamma_resolve::valid_slug`].
fn dashboard_view_slug(text: &str) -> Option<Result<String, String>> {
    let url = reqwest::Url::parse(text).ok()?;
    let is_view = matches!(url.scheme(), "http" | "https")
        && url.host_str().is_some_and(|h| !h.is_empty())
        && matches!(url.path(), "/markets/view" | "/markets/view/");
    if !is_view {
        return None;
    }
    let slug = url.query_pairs().find(|(k, _)| k == "slug").map(|(_, v)| v.into_owned()).unwrap_or_default();
    Some(if gamma_resolve::valid_slug(&slug) {
        Ok(slug)
    } else {
        Err("This dashboard link doesn't name a valid market.".into())
    })
}

/// `/markets/browse` searching for `words` (cut like the browse page cuts them),
/// percent-encoded so the words stay one query value.
fn browse_search_path(words: &str) -> String {
    format!("/markets/browse?q={}", url_component(&input::search_text(words)))
}

/// `s` percent-encoded as one URL query value: only unreserved characters stay.
fn url_component(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => char::from(b).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// Splits a leading URI scheme off `input` per RFC 3986
/// (`^[a-zA-Z][a-zA-Z0-9+.-]*:`), returning `(scheme_lowercased, rest)`.
/// A dotted head (e.g. `polymarket.com:443`) is a host:port, not a scheme,
/// so `None` is returned for it — callers treat that as scheme-less.
fn split_scheme(input: &str) -> Option<(String, &str)> {
    let idx = input.find(':')?;
    let head = &input[..idx];
    let mut chars = head.chars();
    if !chars.next()?.is_ascii_alphabetic() {
        return None;
    }
    if !head.chars().all(|c| c.is_ascii_alphanumeric() || c == '+' || c == '-' || c == '.') {
        return None;
    }
    if head.contains('.') {
        return None; // dotted head = hostname (host:port), not a scheme
    }
    Some((head.to_ascii_lowercase(), &input[idx + 1..]))
}

/// Cache key of a search's first listing page without listing filters, as
/// a request reads it (tests seed the cache with it).
#[cfg(test)]
fn browse_key(q: &str, sort: &str, dir: &str, cursor: &str) -> String {
    BrowseQuery {
        q: Some(q.to_string()).filter(|q| !q.is_empty()),
        order_by: Some(sort.to_string()),
        position: Some(dir.to_string()),
        page_size: Some(markets_browse::FIRST_PAGE),
        next_cursor: Some(cursor.to_string()).filter(|c| !c.is_empty()),
        ..Default::default()
    }
    .cache_key()
}

/// One listing page through [`BROWSE`]: a cached page (even a stale one) at
/// once, refreshed behind the scenes; otherwise fetched and cached.
async fn cached_page(query: BrowseQuery) -> eyre::Result<Arc<markets_browse::RewardsMultiResponse>> {
    let key = query.cache_key();
    if let Some((page, _)) = BROWSE.peek(&key) {
        BROWSE.get_swr(&key, move || async move { markets_browse::browse(&query).await.map(Arc::new) });
        return Ok(page);
    }
    BROWSE.get_or_fetch(&key, || async { markets_browse::browse(&query).await.map(Arc::new) }).await
}

/// Warm the default browse view (top daily pools, $0 pools hidden) and its
/// liquidity in the background, so the first visit to "Find markets" doesn't
/// wait on Polymarket.
pub fn prewarm_browse() {
    tokio::spawn(async {
        let query =
            BrowseQuery { page_size: Some(markets_browse::FIRST_PAGE), ..BrowseParams::default().listing_query() };
        match cached_page(query).await {
            Ok(page) => {
                let ids: Vec<String> = page.data.iter().map(|m| m.condition_id.clone()).collect();
                if let Err(e) = market_liquidity::lookup(&ids).await {
                    tracing::debug!("Find Markets prewarm: liquidity not loaded: {e}");
                }
            }
            Err(e) => tracing::debug!("Find Markets prewarm: markets not loaded: {e}"),
        }
    });
}

/// What the watchlist keeps of a market, as a page just showed it.
pub(super) struct ListedMarket {
    pub slug: String,
    pub question: String,
    pub image: Option<String>,
    pub outcomes: Vec<String>,
}

/// How long a listed market counts as recent. One listed longer ago is still
/// used (a question, image and outcome names don't change) until the index
/// needs its room.
const LISTED_TTL: Duration = Duration::from_secs(600);
/// The most listed markets remembered: dozens of Load mores.
const LISTED_CAPACITY: usize = 2_000;

/// The markets the pages served (Find Markets' rows, a market's own page),
/// by condition id, so starring one just shown needs no second lookup.
static LISTED: LazyLock<TtlCache<Arc<ListedMarket>>> =
    LazyLock::new(|| TtlCache::with_capacity(LISTED_TTL, LISTED_CAPACITY));

/// Remember the markets of `rows` for [`listed_market`].
pub(super) fn remember_listed(rows: &[BrowseRow]) {
    for row in rows {
        if LISTED.peek(&row.condition_id).is_some() {
            continue;
        }
        let listed = ListedMarket {
            slug: row.market_slug.clone(),
            question: row.question.clone(),
            image: row.image.clone(),
            outcomes: row.outcomes.clone(),
        };
        LISTED.put(&row.condition_id, Arc::new(listed));
    }
}

/// Remember the market a market page is built from for [`listed_market`], as
/// the page shows it now: what Find Markets listed of it may be older.
fn remember_opened(mr: &MarketRef) {
    let Some(id) = ConditionId::parse(&mr.condition_id) else { return };
    let opened = ListedMarket {
        slug: mr.market_slug.clone(),
        question: mr.question.clone(),
        image: mr.image.clone(),
        outcomes: mr.outcomes.clone(),
    };
    LISTED.put(id.as_str(), Arc::new(opened));
}

/// The market as a page last showed it, if one did lately.
pub(super) fn listed_market(id: &ConditionId) -> Option<Arc<ListedMarket>> {
    LISTED.peek(id.as_str()).map(|(market, _)| market)
}

/// Price history barely moves at chart resolution — cache per token+range.
static HISTORY: LazyLock<TtlCache<Vec<(i64, Decimal)>>> = LazyLock::new(|| TtlCache::new(Duration::from_secs(60)));

/// A market by its slug, for every view and fragment. A key-shaped slug is
/// refused first: it is never looked up or logged.
pub(super) async fn load_market(slug: &str) -> Result<MarketRef, String> {
    if looks_secret(slug) {
        return Err("That looks like a key or secret, so it wasn't opened.".to_string());
    }
    if !usable_slug(slug) {
        return Err("That doesn't look like a Polymarket market link.".to_string());
    }
    match tokio::time::timeout(NETWORK_TIMEOUT, gamma_resolve::market_by_slug_cached(slug)).await {
        Ok(Ok(m)) => Ok(m),
        Ok(Err(e)) => Err(market_load_error(slug, &e.to_string())),
        Err(_) => Err("Request to Polymarket timed out — try again.".to_string()),
    }
}

/// A slug Polymarket could have. Anything else (a `<script>`, a path) is
/// refused before it is sent: Polymarket's firewall answers it with an HTML
/// page, not a market.
fn usable_slug(slug: &str) -> bool {
    slug.len() <= input::MAX_SLUG_LEN && gamma_resolve::valid_slug(slug)
}

/// What the owner reads when Gamma can't give `slug`: a missing market said
/// as the paste box says it, else what Polymarket answered. The full error
/// goes to the log.
fn market_load_error(slug: &str, error: &str) -> String {
    tracing::warn!("Market {slug} not loaded: {error}");
    if error.contains("error(404 ") {
        format!("Polymarket has no market called \"{slug}\".")
    } else {
        format!("Could not load this market: {}", readable_error(error))
    }
}

/// The live (WS-fed) book when the hub has it, else a REST snapshot.
async fn current_book(state: &WebState, mr: &MarketRef, side: usize) -> Option<market_data::BookSnapshot> {
    let token = &mr.token_ids[side];
    if let Some(b) = state.book_hub.snapshot(token, mr.tick_size) {
        return Some(b);
    }
    tokio::time::timeout(NETWORK_TIMEOUT, market_data::fetch_book(token)).await.ok().and_then(Result::ok)
}

/// Midpoint from the book's top; REST midpoint / Gamma price as fallbacks.
async fn midpoint_for(mr: &MarketRef, side: usize, book: Option<&market_data::BookSnapshot>) -> Decimal {
    if let Some(m) = book.and_then(market_data::book_midpoint) {
        return m;
    }
    match tokio::time::timeout(NETWORK_TIMEOUT, market_data::fetch_midpoint(&mr.token_ids[side])).await {
        Ok(Ok(m)) => m,
        _ => mr.outcome_prices.get(side).copied().unwrap_or(dec!(0.5)),
    }
}

/// Prices of your live engine orders resting on `token`.
fn live_on(s: &AppState, token: &str) -> Vec<Decimal> {
    s.configs
        .iter()
        .filter(|c| c.token_id == token)
        .filter_map(|c| match s.order_status.get(&c.id) {
            Some(OrderStatus::Live { price, .. }) => Some(*price),
            _ => None,
        })
        .collect()
}

/// The other outcome of a binary market; `None` on any other market.
fn other_outcome(mr: &MarketRef, side: usize) -> Option<usize> {
    match (mr.token_ids.len(), side) {
        (2, 0) => Some(1),
        (2, 1) => Some(0),
        _ => None,
    }
}

/// Your engine orders on `mr`, as the ladder of outcome `side` marks them:
/// your live orders there, everything of yours resting on its book (as the
/// engine counts depth ahead), and your live orders on the other outcome of
/// a binary market, which rest on this book's asks.
fn your_orders(s: &AppState, mr: &MarketRef, side: usize) -> market_data::YourOrders {
    let Some(token) = mr.token_ids.get(side) else { return market_data::YourOrders::default() };
    let other = other_outcome(mr, side);
    market_data::YourOrders {
        live: live_on(s, token),
        resting: pairing::own_orders(s, token),
        other_label: other.and_then(|o| mr.outcomes.get(o)).cloned().unwrap_or_default(),
        other_live: other.and_then(|o| mr.token_ids.get(o)).map(|t| live_on(s, t)).unwrap_or_default(),
    }
}

async fn your_orders_now(state: &WebState, mr: &MarketRef, side: usize) -> market_data::YourOrders {
    your_orders(&*state.engine.read().await, mr, side)
}

// ── Interactive market view ──────────────────────────────────────────────────

/// Said for a link whose `side` isn't an outcome number.
const OUTCOME_UNREADABLE: &str = "That link doesn't name an outcome of this market.";

/// The outcome a market link asks for: the first when it names none, `None`
/// when it names one that is blank, not a number, or past the two every
/// tradeable market has ([`MarketRef`]). Known before any lookup.
fn requested_outcome(side: Option<&str>) -> Option<usize> {
    match side {
        None => Some(0),
        Some(side) => side.trim().parse().ok().filter(|side| *side < 2),
    }
}

#[derive(Deserialize)]
pub struct ViewParams {
    /// Missing in a hand-typed link: the view then says the link is unusable.
    #[serde(default)]
    pub slug: String,
    /// Which outcome (0 or 1) is selected; the first when absent. Read as
    /// text so one that isn't a number gets the error view, not a bare 400
    /// and never an order form for another outcome.
    pub side: Option<String>,
    /// "one" | "both" — farm one outcome or both legs. Defaults to "one".
    pub sides: Option<String>,
    /// [`SETUP_NOTICE`]: a pasted setup opened this market without its values.
    pub notice: Option<String>,
}

/// The `notice` naming [`setup_paste::SETUP_UNAPPLIED`] (a code, never text).
const SETUP_NOTICE: &str = "setup-unapplied";

/// One outcome's pre-rendered data. Both sides are embedded so switching the
/// outcome tab is a client-side swap; the live book streams every outcome.
pub struct SideView {
    pub idx: usize,
    pub label: String,
    pub price_cents: String,
    /// Price (¢) suggested when this outcome is selected — the "balanced"
    /// reward-weight vs fill-risk starting point, "" if no reward program.
    /// Shown as the bid box's placeholder: no bid is picked until you pick one.
    pub default_price_cents: String,
    pub selected: bool,
    /// This outcome's token id (to tell which outcomes you already farm).
    pub token: String,
}

/// An order-book price-grouping choice (raw tick + coarser cent buckets).
pub struct GroupOpt {
    pub value: String, // group size in price units, e.g. "0.001"
    pub label: String, // "0.1¢" / "1¢" / "5¢"
    pub selected: bool,
}

/// Grouping choices: the market's raw tick plus up to two coarser cent buckets.
fn group_options(tick: Decimal) -> Vec<GroupOpt> {
    let tick_cents = tick * dec!(100);
    let mut cs: Vec<Decimal> = vec![tick_cents];
    for c in [dec!(1), dec!(5), dec!(10)] {
        if c > tick_cents {
            cs.push(c);
        }
    }
    cs.truncate(3);
    cs.into_iter()
        .enumerate()
        .map(|(i, c)| GroupOpt {
            value: (c / dec!(100)).normalize().to_string(),
            label: format!("{}\u{00a2}", c.normalize()),
            selected: i == 0,
        })
        .collect()
}

/// Sensible suggested bid: the Balanced preset (≈50% reward weight), else the
/// first available one.
fn default_price_cents(mid: Decimal, max_spread: Decimal, tick: Decimal, best_bid: Option<Decimal>) -> String {
    let presets = market_data::placement_presets(mid, max_spread, tick, best_bid);
    presets
        .iter()
        .find(|p| p.key == "balanced")
        .or_else(|| presets.first())
        .map(|p| (p.price * dec!(100)).normalize().to_string())
        .unwrap_or_default()
}

#[derive(Template)]
#[template(path = "market_view.html")]
struct MarketViewTemplate {
    shell: Shell,
    csrf_token: String,
    slug: String,
    url: String,
    condition_id: String,
    question: String,
    image: Option<String>,
    group_item_title: Option<String>,
    has_rewards: bool,
    /// What the market pays in liquidity rewards per day, e.g. "$1,905".
    reward_pool: String,
    reward_min: String,
    reward_max_spread: String,
    volume_24hr: Option<String>,
    liquidity: Option<String>,
    resolves: Option<String>,
    countdown: Option<String>,
    farming: bool,
    /// The header's star: the market is on the watchlist.
    watched: bool,
    position_html: String,
    sides: Vec<SideView>,
    selected_idx: usize,
    selected_label: String,
    group_opts: Vec<GroupOpt>,
    sides_both: bool,
    zone_on: bool,
    zone_revision: u64,
    zone_both: bool,
    /// Start farming's Discord alerts section.
    alerts: AlertsSection,
    ladder: market_data::Ladder,
    default_size: String,
    /// The safeguards the form starts with (Settings → Defaults for new markets).
    d: super::defaults::FormDefaults,
    /// Suggested price (¢), the bid box's placeholder: the Balanced preset,
    /// else the first one.
    default_price_cents: String,
    /// Tick in cents (input step/min) and the highest valid price in cents.
    tick_cents: String,
    price_max_cents: String,
    /// Reward minimum in SHARES ("" if no rewards) and max spread in cents
    /// ("0" if none) — feed the instant client-side score calc.
    reward_min_shares: String,
    reward_max_spread_cents: String,
    /// The header copy button's "Copy for Discord" text when the position
    /// panel has none: the link only.
    copy_discord: String,
    /// A pasted setup's note box and form values (`/markets/paste`).
    paste: Option<PasteView>,
}

impl MarketViewTemplate {
    /// The zone checkbox: a pasted setup's choice, else the market's switch.
    fn zone_checked(&self) -> bool {
        self.paste.as_ref().map_or(self.zone_on, |p| p.zone_checked)
    }
}

/// What a pasted setup filled in (see [`setup_paste::prefill`]), as the
/// market view shows it.
struct PasteView {
    filled: Vec<String>,
    notes: Vec<String>,
    /// The bid box's value in cents, "" for none.
    bid_cents: String,
    bid_warning: Option<String>,
    zone_checked: bool,
}

/// Start farming's Discord alerts section.
#[derive(Debug, PartialEq)]
enum AlertsSection {
    /// No webhook saved: a link to set one up, and no alert fields.
    NoWebhook,
    /// notify.json can't be read: why, and no alert fields.
    Unreadable(String),
    Boxes(AlertBoxes),
}

#[derive(Debug, PartialEq)]
struct AlertBoxes {
    /// The market's saved alerts, sent back as `alerts_shown`; all off
    /// without an entry.
    shown: MarketToggles,
    /// The boxes ticked when the page opens.
    ticked: MarketToggles,
}

impl AlertsSection {
    /// The folded section's summary: the alerts ticked, or "off".
    fn summary(&self) -> String {
        match self {
            Self::Boxes(b) => alerts_summary(b.ticked),
            Self::NoWebhook | Self::Unreadable(_) => "off".into(),
        }
    }
}

impl AlertBoxes {
    fn shown_value(&self) -> String {
        alerts_value(self.shown)
    }
}

/// The alerts section of market `cid`'s Start form. A market with legs shows
/// its saved alerts; only one with none yet starts from `default`.
fn alerts_section(notify: &Notifications, cid: &str, farming: bool, default: MarketToggles) -> AlertsSection {
    if let Some(e) = notify.unreadable() {
        return AlertsSection::Unreadable(e);
    }
    let settings = notify.settings();
    if settings.webhook.is_none() {
        return AlertsSection::NoWebhook;
    }
    let shown = saved_alerts(&settings, cid);
    AlertsSection::Boxes(AlertBoxes { shown, ticked: if farming { shown } else { default } })
}

/// Market `cid`'s saved alerts: no entry means all off.
fn saved_alerts(settings: &NotifySettings, cid: &str) -> MarketToggles {
    settings.markets.get(&cid.to_lowercase()).copied().unwrap_or_default()
}

/// Each alert type: its name in `alerts_shown`, its label (on its box and in
/// the summary), and whether `t` has it on.
fn alert_types(t: MarketToggles) -> [(&'static str, &'static str, bool); 4] {
    [
        ("fills", "Fills", t.fills),
        ("pauses", "Pauses & expiry", t.pauses),
        ("orders", "Orders", t.orders),
        ("errors", "Errors", t.errors),
    ]
}

/// "Fills, Errors", or "off".
fn alerts_summary(t: MarketToggles) -> String {
    let on: Vec<&str> = alert_types(t).into_iter().filter(|a| a.2).map(|a| a.1).collect();
    if on.is_empty() {
        "off".into()
    } else {
        on.join(", ")
    }
}

/// `t` as `alerts_shown` carries it: "fills,errors", "" for all off.
fn alerts_value(t: MarketToggles) -> String {
    alert_types(t).into_iter().filter(|a| a.2).map(|a| a.0).collect::<Vec<_>>().join(",")
}

/// Reads [`alerts_value`] back.
fn parse_alerts(value: &str) -> Result<MarketToggles, String> {
    let mut t = MarketToggles::default();
    for name in value.split(',').filter(|n| !n.is_empty()) {
        match name {
            "fills" => t.fills = true,
            "pauses" => t.pauses = true,
            "orders" => t.orders = true,
            "errors" => t.errors = true,
            _ => return Err(ALERTS_UNREADABLE.into()),
        }
    }
    Ok(t)
}

#[derive(Template)]
#[template(path = "market_view_error.html")]
struct MarketViewErrorTemplate {
    shell: Shell,
    message: String,
}

async fn view_error(session: &Session, message: &str) -> Response {
    render(&MarketViewErrorTemplate { shell: shell(session, "markets").await, message: message.to_string() })
        .into_response()
}

fn market_view_zone(s: &AppState, mr: &MarketRef, side: usize, both: bool) -> (bool, bool, bool) {
    let mut legs = s.configs.iter().filter(|c| c.condition_id.eq_ignore_ascii_case(&mr.condition_id)).peekable();
    let farming = legs.peek().is_some();
    let on = farming && s.zone_fallback.contains(&mr.condition_id.to_ascii_lowercase());
    (farming, on, both || legs.any(|c| c.token_id == mr.token_ids[1 - side]))
}

/// GET /markets/view?slug=&side=&sides= — the trading-terminal-style view.
/// First paint needs only cached metadata + one book read. The chart loads
/// lazily, the position refreshes in place, and the book then streams live.
pub async fn market_view(State(state): State<WebState>, session: Session, Query(p): Query<ViewParams>) -> Response {
    // As a pasted key does: off this URL before anything reads or logs it.
    if looks_secret(&p.slug) {
        return Redirect::to(KEY_REFUSED_PAGE).into_response();
    }
    let Some(side) = requested_outcome(p.side.as_deref()) else {
        return view_error(&session, OUTCOME_UNREADABLE).await;
    };
    let mr = match load_market(&p.slug).await {
        Ok(m) => m,
        Err(e) => return view_error(&session, &e).await,
    };
    let both = p.sides.as_deref() == Some("both");
    let unapplied = p.notice.as_deref() == Some(SETUP_NOTICE);
    let fill = |_: &MarketRef, d: &super::defaults::FormDefaults| {
        unapplied.then(|| setup_paste::unapplied(d, vec![setup_paste::SETUP_UNAPPLIED.into()]))
    };
    view_page(&state, &session, mr, ViewChoice { slug: p.slug, side, both }, fill).await
}

/// What the view opens on: the slug its links use, the outcome and the mode.
struct ViewChoice {
    slug: String,
    side: usize,
    both: bool,
}

/// The market view of `mr`, its form filled by `fill` from the owner's defaults.
async fn view_page(
    state: &WebState,
    session: &Session,
    mr: MarketRef,
    choice: ViewChoice,
    fill: impl FnOnce(&MarketRef, &super::defaults::FormDefaults) -> Option<setup_paste::Prefill>,
) -> Response {
    let defaults = super::defaults::load(state.store.dir());
    let fill = fill(&mr, &defaults);
    let choice = pasted_choice(choice, fill.as_ref());
    let side = choice.side.min(mr.outcomes.len().saturating_sub(1));
    let book = current_book(state, &mr, side).await;
    let mid = midpoint_for(&mr, side, book.as_ref()).await;
    let inputs = ViewInputs { choice: ViewChoice { side, ..choice }, defaults, book, mid, fill };
    render(&view_template(state, session, &mr, inputs).await).into_response()
}

/// The outcome and mode a paste filled in, else the ones asked for.
fn pasted_choice(choice: ViewChoice, fill: Option<&setup_paste::Prefill>) -> ViewChoice {
    match fill {
        Some(f) => ViewChoice { side: f.side.unwrap_or(choice.side), both: f.both, ..choice },
        None => choice,
    }
}

/// Everything [`view_template`] needs besides the market: read from the
/// network or disk first, so the template itself is built without either.
struct ViewInputs {
    choice: ViewChoice,
    defaults: super::defaults::FormDefaults,
    book: Option<market_data::BookSnapshot>,
    mid: Decimal,
    fill: Option<setup_paste::Prefill>,
}

async fn view_template(state: &WebState, session: &Session, mr: &MarketRef, inputs: ViewInputs) -> MarketViewTemplate {
    let ViewInputs { choice, defaults, book, mid, fill } = inputs;
    let side = choice.side;
    let max_spread = mr.rewards_max_spread.unwrap_or(dec!(0));
    let (bb, ba) = book.as_ref().map(|b| (b.best_bid, b.best_ask)).unwrap_or((None, None));

    // Binary books mirror: the other outcome's bid = 1 − this ask, mid = 1 − mid.
    let side_data = |i: usize| -> (Decimal, Option<Decimal>) {
        if i == side {
            (mid, bb)
        } else {
            (dec!(1) - mid, ba.map(|a| dec!(1) - a))
        }
    };
    let sides: Vec<SideView> = mr
        .outcomes
        .iter()
        .enumerate()
        .map(|(i, label)| {
            let (m, b) = side_data(i);
            SideView {
                idx: i,
                label: label.clone(),
                price_cents: mr
                    .outcome_prices
                    .get(i)
                    .map(|p| market_data::exact_cents(*p, mr.tick_size))
                    .unwrap_or_else(|| "—".to_string()),
                default_price_cents: default_price_cents(m, max_spread, mr.tick_size, b),
                selected: i == side,
                token: mr.token_ids.get(i).cloned().unwrap_or_default(),
            }
        })
        .collect();
    let default_price_cents = sides[side].default_price_cents.clone();

    let ladder = match &book {
        Some(b) => market_data::build_ladder(
            b,
            mid,
            max_spread,
            LADDER_LEVELS,
            &your_orders_now(state, mr, side).await,
            mr.tick_size,
        ),
        None => empty_ladder(mid),
    };

    let now = Utc::now();
    let sides_both = choice.both;
    let ((farming, zone_on, zone_both), zone_revision) = {
        let s = state.engine.read().await;
        (market_view_zone(&s, mr, side, sides_both), state.zone_revision.load(Relaxed))
    };
    // Before a paste replaces the defaults: pasted text carries no alerts.
    let alerts = alerts_section(&state.notify, &mr.condition_id, farming, defaults.alerts);
    // A paste's values replace the owner's defaults; Start validates them again.
    let defaults = fill.as_ref().map_or(defaults, |f| f.form.clone());
    let paste = fill.map(|mut f| PasteView {
        zone_checked: f.zone_checked(farming, zone_on),
        bid_cents: f.bid.map(|b| market_data::exact_cents(b, mr.tick_size)).unwrap_or_default(),
        bid_warning: f.bid_warning(bb, mr.tick_size),
        filled: f.filled,
        notes: f.notes,
    });
    let url = poly_event_url(&mr.event_slug, &mr.market_slug);
    // The link only; while you farm it, the position panel's text (kept
    // current by its refresh) is copied instead.
    let copy_discord = super::dashboard::discord_text(&url, None, &[]);
    let csrf_token = csrf_token(session).await;
    let position_html = if farming {
        render(&position_view(state, &mr.condition_id, Some(mr), csrf_token.clone()).await).0
    } else {
        String::new()
    };
    // A watchlist that can't be used shows the star as not watched, and a
    // click on it is answered with why. The market is remembered as this
    // page shows it, so starring it here needs no second lookup.
    let watched = ConditionId::parse(&mr.condition_id).is_some_and(|id| state.watchlist.contains(&id).unwrap_or(false));
    remember_opened(mr);
    MarketViewTemplate {
        shell: shell(session, "markets").await,
        csrf_token,
        slug: choice.slug,
        url,
        condition_id: mr.condition_id.clone(),
        question: mr.question.clone(),
        image: mr.image.clone().filter(|s| !s.is_empty()),
        group_item_title: mr.group_item_title.clone().filter(|g| !g.is_empty()),
        has_rewards: mr.has_rewards(),
        reward_pool: pool_label(mr.reward_pool),
        reward_min: mr.rewards_min_size.map(|s| format!("{} shares", s.normalize())).unwrap_or_else(|| "—".to_string()),
        reward_max_spread: mr
            .rewards_max_spread
            .map(|s| format!("±{}¢", s.normalize()))
            .unwrap_or_else(|| "—".to_string()),
        volume_24hr: mr.volume_24hr.filter(|v| *v > dec!(0)).map(market_data::fmt_usd),
        liquidity: mr.liquidity.filter(|l| *l > dec!(0)).map(market_data::fmt_usd),
        resolves: mr.end_date.map(|d| d.format("%b %-d, %Y").to_string()),
        countdown: mr.end_date.map(|d| {
            let days = (d - now).num_days();
            if days > 1 {
                format!("{days}d left")
            } else if days == 1 {
                "1d left".into()
            } else if days == 0 {
                "ends today".into()
            } else {
                "ended".into()
            }
        }),
        farming,
        watched,
        position_html,
        selected_label: mr.outcomes.get(side).cloned().unwrap_or_default(),
        group_opts: group_options(mr.tick_size),
        sides_both,
        zone_on,
        zone_revision,
        zone_both,
        alerts,
        sides,
        selected_idx: side,
        ladder,
        default_size: defaults.size(),
        d: defaults,
        default_price_cents,
        tick_cents: (mr.tick_size * dec!(100)).normalize().to_string(),
        price_max_cents: ((dec!(1) - mr.tick_size) * dec!(100)).normalize().to_string(),
        reward_min_shares: mr.rewards_min_size.map(|s| s.normalize().to_string()).unwrap_or_default(),
        reward_max_spread_cents: mr
            .rewards_max_spread
            .map(|s| s.normalize().to_string())
            .unwrap_or_else(|| "0".to_string()),
        copy_discord,
        paste,
    }
}

fn empty_ladder(mid: Decimal) -> market_data::Ladder {
    market_data::Ladder {
        asks: vec![],
        bids: vec![],
        midpoint_cents: cents(mid),
        spread_cents: "—".to_string(),
        best_bid_cents: "—".to_string(),
        best_ask_cents: "—".to_string(),
        band_lo_cents: "—".to_string(),
        band_hi_cents: "—".to_string(),
        in_zone_usdc: "—".to_string(),
        in_zone_raw: "0".to_string(),
        best_bid_raw: String::new(),
        best_ask_raw: String::new(),
        midpoint_raw: mid.normalize().to_string(),
        has_book: false,
    }
}

// ── Price chart (lazy fragment) ──────────────────────────────────────────────

#[derive(Deserialize)]
pub struct ChartParams {
    pub slug: String,
    #[serde(default)]
    pub side: usize,
    /// "1d" | "1w" | "all"
    #[serde(default)]
    pub range: String,
}

#[derive(Template)]
#[template(path = "_chart.html")]
struct ChartTemplate {
    svg: String,
    caption: String,
    hi: String,
    lo: String,
}

/// GET /markets/view/chart?slug=&side=&range=
pub async fn view_chart(Query(p): Query<ChartParams>) -> Html<String> {
    let (interval, label) = match p.range.as_str() {
        "1d" => (Interval::OneDay, "24h"),
        "all" => (Interval::Max, "All-time"),
        _ => (Interval::OneWeek, "1W"),
    };
    let points = match load_market(&p.slug).await {
        Ok(mr) => {
            let token = mr.token_ids[p.side.min(1)].clone();
            let key = format!("{token}:{}", p.range);
            HISTORY
                .get_or_fetch(&key, || async {
                    tokio::time::timeout(NETWORK_TIMEOUT, market_data::fetch_history(&token, interval))
                        .await
                        .map_err(|_| eyre::eyre!("timeout"))?
                })
                .await
                .map_err(|e| e.to_string())
        }
        Err(e) => Err(e),
    };
    // A failed load is not a market without history: say so, and draw nothing.
    let points = match points {
        Ok(points) => points,
        Err(e) => {
            tracing::debug!("price history unavailable: {e}");
            return render(&ChartTemplate {
                svg: String::new(),
                caption: format!("{label} · price history couldn't be loaded. Click a range to try again."),
                hi: String::new(),
                lo: String::new(),
            });
        }
    };
    let (lo, hi) = match market_data::history_range(&points) {
        Some((lo, hi, _)) => (format!("{lo}¢"), format!("{hi}¢")),
        None => (String::new(), String::new()),
    };
    render(&ChartTemplate {
        svg: market_data::price_chart_svg(&points),
        caption: market_data::chart_caption(&points, label),
        hi,
        lo,
    })
}

// ── Top holders and recent trades (public Data API, read-only) ──────────────

/// Holders move slowly; trades are fetched when asked for, cached only long
/// enough to absorb double clicks.
static HOLDERS: LazyLock<Arc<TtlCache<Arc<Vec<market_flow::OutcomeHolders>>>>> =
    LazyLock::new(|| Arc::new(TtlCache::new(Duration::from_secs(30))));
static TRADES: LazyLock<TtlCache<Arc<market_flow::TradesPage>>> =
    LazyLock::new(|| TtlCache::new(Duration::from_secs(5)));

#[derive(Deserialize)]
pub struct FlowParams {
    pub slug: String,
    min: Option<u32>,
    side: Option<String>,
    outcome: Option<String>,
    #[serde(default)]
    sort: TradeSort,
    cursor: Option<String>,
}

pub struct HolderRow {
    pub rank: usize,
    pub name: String,
    /// Lower-case address, or empty (then the name isn't linked).
    pub wallet: String,
    pub shares: String,
    pub value: String,
}

pub struct HolderColumn {
    pub label: String,
    pub mid_cents: String,
    pub rows: Vec<HolderRow>,
}

#[derive(Template)]
#[template(path = "_market_holders.html")]
struct HoldersTemplate {
    error: Option<String>,
    columns: Vec<HolderColumn>,
}

pub struct TradeRow {
    pub timestamp: i64,
    pub usd_key: String,
    pub ts_iso: String,
    pub time: String,
    pub buy: bool,
    pub outcome: String,
    pub shares: String,
    pub price: String,
    pub usd: String,
    pub name: String,
    pub wallet: String,
}

#[derive(Default, Template)]
#[template(path = "_market_trades.html")]
struct TradesTemplate<'a> {
    error: Option<&'a str>,
    filter: String,
    rows: &'a [TradeRow],
    slug: &'a str,
    min: u32,
    side: &'a str,
    outcome: &'a str,
    outcomes: &'a [String],
    biggest: bool,
    cursor: Option<&'a str>,
    append: bool,
}

impl TradesTemplate<'_> {
    fn sizes(&self) -> impl Iterator<Item = (u32, String)> {
        market_flow::TRADE_FILTERS.into_iter().map(|min| (min, market_flow::filter_label(min)))
    }
}

/// The midpoint of each outcome: outcome 0 from its book, outcome 1 mirrors it.
async fn outcome_mids(state: &WebState, mr: &MarketRef) -> [Decimal; 2] {
    let book = current_book(state, mr, 0).await;
    let mid = midpoint_for(mr, 0, book.as_ref()).await.clamp(dec!(0), dec!(1));
    [mid, dec!(1) - mid]
}

fn holder_columns(mr: &MarketRef, mids: [Decimal; 2], data: &[market_flow::OutcomeHolders]) -> Vec<HolderColumn> {
    (0..2)
        .map(|i| HolderColumn {
            label: mr.outcomes.get(i).cloned().unwrap_or_default(),
            mid_cents: market_data::exact_cents(mids[i], mr.tick_size),
            rows: data
                .iter()
                .find(|o| o.outcome_index == i)
                .map(|o| {
                    o.holders
                        .iter()
                        .enumerate()
                        .map(|(n, h)| HolderRow {
                            rank: n + 1,
                            name: h.name.clone(),
                            wallet: h.wallet.clone(),
                            shares: market_flow::fmt_shares(h.shares),
                            value: market_data::fmt_usd(h.shares * mids[i]),
                        })
                        .collect()
                })
                .unwrap_or_default(),
        })
        .collect()
}

/// GET /markets/view/holders?slug= — the top holders of both outcomes, valued
/// at the current midpoint.
pub async fn view_holders(State(state): State<WebState>, Query(p): Query<FlowParams>) -> Html<String> {
    let fail = |e: &str| render(&HoldersTemplate { error: Some(e.to_string()), columns: Vec::new() });
    let mr = match load_market(&p.slug).await {
        Ok(m) => m,
        Err(e) => return fail(&e),
    };
    let cid = mr.condition_id.clone();
    let data = HOLDERS
        .get_or_fetch(&cid, || async {
            tokio::time::timeout(NETWORK_TIMEOUT, market_flow::top_holders(&cid))
                .await
                .map_err(|_| eyre::eyre!("timed out"))?
                .map(Arc::new)
        })
        .await;
    match data {
        Ok(d) => {
            let mids = outcome_mids(&state, &mr).await;
            render(&HoldersTemplate { error: None, columns: holder_columns(&mr, mids, &d) })
        }
        Err(e) => {
            tracing::debug!("holders unavailable: {e:#}");
            fail("Couldn't load holders from Polymarket. Try again in a moment.")
        }
    }
}

fn trade_rows(mr: &MarketRef, trades: &[market_flow::Trade]) -> Vec<TradeRow> {
    trades
        .iter()
        .map(|t| {
            let at = chrono::DateTime::from_timestamp(t.timestamp, 0).unwrap_or_default();
            let usd = t.usd().normalize();
            let value = usd.to_string();
            let (whole, fraction) = value.split_once('.').unwrap_or((&value, ""));
            TradeRow {
                timestamp: at.timestamp(),
                // Fixed-width digits preserve Decimal order in the browser.
                usd_key: format!("{whole:0>29}{fraction:0<28}"),
                ts_iso: at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
                time: at.format("%b %-d, %H:%M UTC").to_string(),
                buy: t.side == market_flow::Side::Buy,
                outcome: mr.outcomes.get(t.outcome_index).cloned().unwrap_or_default(),
                shares: market_flow::fmt_shares(t.shares),
                price: market_data::exact_cents(t.price, mr.tick_size),
                usd: super::dashboard::usd(usd),
                name: t.name.clone(),
                wallet: t.wallet.clone(),
            }
        })
        .collect()
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "lowercase")]
enum TradeSort {
    Biggest,
    #[default]
    #[serde(other)]
    Newest,
}

/// GET /markets/view/trades — a filtered first page or rows to append.
pub async fn view_trades(Query(p): Query<FlowParams>) -> Html<String> {
    trades_fragment(&p, load_market(&p.slug).await).await
}

async fn trades_fragment(p: &FlowParams, market: Result<MarketRef, String>) -> Html<String> {
    use market_flow::{Side, TradeOutcome};
    let min = market_flow::trade_filter(p.min);
    let side = match p.side.as_deref() {
        Some("BUY") => Some(Side::Buy),
        Some("SELL") => Some(Side::Sell),
        _ => None,
    };
    let (outcome, outcome_filter) = match p.outcome.as_deref() {
        Some("0") => ("0", Some(TradeOutcome::First)),
        Some("1") => ("1", Some(TradeOutcome::Second)),
        _ => ("all", None),
    };
    let cursor = p.cursor.as_deref().filter(|c| c.len() <= input::MAX_CURSOR_LEN && market_flow::valid_trade_cursor(c));
    let mut tpl = TradesTemplate {
        slug: &p.slug,
        filter: market_flow::filter_label(min),
        min,
        side: side.map_or("all", Side::as_str),
        outcome,
        biggest: matches!(p.sort, TradeSort::Biggest),
        cursor,
        append: cursor.is_some(),
        ..Default::default()
    };
    let mr = match market {
        Ok(mr) => mr,
        Err(e) => {
            tpl.error = Some(&e);
            return render(&tpl);
        }
    };
    tpl.outcomes = &mr.outcomes;
    let cid = &mr.condition_id;
    let key = format!("{cid}:{min}:{}:{outcome}:{}", tpl.side, cursor.unwrap_or(""));
    let data = TRADES
        .get_or_fetch(&key, || async {
            let fetch = market_flow::recent_trades(cid, min, side, outcome_filter, cursor, input::MAX_CURSOR_LEN);
            tokio::time::timeout(NETWORK_TIMEOUT, fetch).await.map_err(|_| eyre::eyre!("timed out"))?.map(Arc::new)
        })
        .await;
    let data = match data {
        Ok(data) => data,
        Err(e) => {
            tracing::debug!("trades unavailable: {e:#}");
            tpl.error = Some("Couldn't load trades from Polymarket. Try again in a moment.");
            return render(&tpl);
        }
    };
    let rows = trade_rows(&mr, &data.rows);
    render(&TradesTemplate { rows: &rows, cursor: data.next_cursor.as_deref(), ..tpl })
}

// ── Order book: REST fragment (fallback) + live SSE stream ──────────────────

#[derive(Deserialize)]
pub struct BookParams {
    pub slug: String,
    #[serde(default)]
    pub side: usize,
    /// Price-bucket size for the grouping control (defaults to the raw tick).
    pub group: Option<String>,
}

#[derive(Template)]
#[template(path = "_book_ladder.html")]
struct BookLadderTemplate {
    ladder: market_data::Ladder,
}

fn parse_group(raw: Option<&str>, tick: Decimal) -> Decimal {
    input::book_group(raw, tick)
}

/// The midpoint for a ladder of outcome `side`, the same on the stream and
/// the REST fallback so a switch's refresh never moves it, and never a network
/// call (the stream renders each outcome on every change of its book): the
/// book's own top; else, on a binary market, one minus the other outcome's
/// live midpoint in the book hub; else Gamma's outcome price.
fn live_midpoint(state: &WebState, mr: &MarketRef, side: usize, book: Option<&market_data::BookSnapshot>) -> Decimal {
    book.and_then(market_data::book_midpoint)
        .or_else(|| {
            let other = mr.token_ids.get(other_outcome(mr, side)?)?;
            let other_mid = market_data::book_midpoint(&state.book_hub.snapshot(other, mr.tick_size)?)?;
            Some(dec!(1) - other_mid)
        })
        .or_else(|| mr.outcome_prices.get(side).copied())
        .unwrap_or(dec!(0.5))
}

async fn ladder_html(
    state: &WebState,
    mr: &MarketRef,
    side: usize,
    group: Decimal,
    book: &market_data::BookSnapshot,
    mid: Decimal,
) -> String {
    let max_spread = mr.rewards_max_spread.unwrap_or(dec!(0));
    let yours = your_orders_now(state, mr, side).await;
    let ladder = market_data::build_ladder(book, mid, max_spread, LADDER_LEVELS, &yours, group);
    BookLadderTemplate { ladder }.render().unwrap_or_else(|e| super::shell::render_failed(&e))
}

/// GET /markets/view/book — one-shot ladder render (used when the live stream
/// is unavailable, and when switching grouping before the stream reconnects).
pub async fn view_book(State(state): State<WebState>, Query(p): Query<BookParams>) -> Html<String> {
    let Ok(mr) = load_market(&p.slug).await else {
        return render(&BookLadderTemplate { ladder: empty_ladder(dec!(0.5)) });
    };
    let side = p.side.min(mr.outcomes.len().saturating_sub(1));
    let group = parse_group(p.group.as_deref(), mr.tick_size);
    book_fragment(&state, &mr, side, group).await
}

/// [`view_book`]'s ladder for outcome `side` of the loaded market `mr`.
async fn book_fragment(state: &WebState, mr: &MarketRef, side: usize, group: Decimal) -> Html<String> {
    let book = current_book(state, mr, side).await;
    let mid = live_midpoint(state, mr, side, book.as_ref());
    match book {
        Some(book) => Html(ladder_html(state, mr, side, group, &book, mid).await),
        None => render(&BookLadderTemplate { ladder: empty_ladder(mid) }),
    }
}

/// GET /markets/view/book/stream — Server-Sent Events: a `ladder` event,
/// `{"side": n, "html": "…"}`, with a freshly rendered ladder whenever an
/// outcome's live book changes, each outcome coalesced to ≤4/s. Every outcome
/// of the market is streamed (the asked `side` first), so the page switches
/// Yes/No from ladders it already holds. Holding the stream holds every
/// outcome's token in the book hub.
pub async fn view_book_stream(
    State(state): State<WebState>,
    session: Session,
    Query(p): Query<BookParams>,
) -> Sse<impl Stream<Item = Result<Event, std::convert::Infallible>>> {
    let mr = load_market(&p.slug).await.ok().map(Arc::new);
    let side = mr.as_ref().map(|m| p.side.min(m.outcomes.len().saturating_sub(1))).unwrap_or(0);
    let group = mr.as_ref().map(|m| parse_group(p.group.as_deref(), m.tick_size)).unwrap_or(dec!(0.01));
    let stream = book_events(state.clone(), mr, side, group);
    Sse::new(super::events::while_signed_in(state, &session, stream)).keep_alive(KeepAlive::default())
}

/// One outcome's ladder on a book stream.
struct LadderFeed {
    side: usize,
    token: String,
    /// Its book changed (or nothing was sent yet) since its last ladder.
    dirty: bool,
    last_sent: Option<Instant>,
    _guard: super::book_hub::BookGuard,
}

/// The events of [`view_book_stream`] for market `mr`; an unknown market
/// (`None`) ends the stream. The book hub subscriptions are taken now and
/// held until the stream is dropped.
fn book_events(
    state: WebState,
    mr: Option<Arc<MarketRef>>,
    side: usize,
    group: Decimal,
) -> impl Stream<Item = Result<Event, std::convert::Infallible>> {
    struct Ctx {
        state: WebState,
        mr: Option<Arc<MarketRef>>,
        group: Decimal,
        rx: tokio::sync::broadcast::Receiver<String>,
        feeds: Vec<LadderFeed>,
    }
    let rx = state.book_hub.updates();
    // The asked outcome first: its ladder is the one on screen.
    let feeds = mr
        .as_ref()
        .map(|m| {
            std::iter::once(side)
                .chain((0..m.token_ids.len()).filter(|&s| s != side))
                .filter_map(|s| {
                    let token = m.token_ids.get(s)?;
                    let guard = state.book_hub.acquire(token);
                    Some(LadderFeed { side: s, token: token.clone(), dirty: true, last_sent: None, _guard: guard })
                })
                .collect()
        })
        .unwrap_or_default();
    let ctx = Ctx { state, mr, group, rx, feeds };

    futures_util::stream::unfold(ctx, |mut ctx| async move {
        let mr = ctx.mr.clone()?; // unknown market → end the stream
        loop {
            // Shortest wait until a changed outcome may be sent again.
            let mut wait: Option<Duration> = None;
            for feed in &mut ctx.feeds {
                if !feed.dirty {
                    continue;
                }
                let left =
                    feed.last_sent.map(|t| BOOK_PUSH_MIN_INTERVAL.saturating_sub(t.elapsed())).unwrap_or_default();
                if !left.is_zero() {
                    wait = Some(wait.map_or(left, |w| w.min(left)));
                    continue;
                }
                feed.dirty = false;
                // No snapshot yet: its first update marks it again.
                let Some(book) = ctx.state.book_hub.snapshot(&feed.token, mr.tick_size) else { continue };
                feed.last_sent = Some(Instant::now());
                let side = feed.side;
                let mid = live_midpoint(&ctx.state, &mr, side, Some(&book));
                let html = ladder_html(&ctx.state, &mr, side, ctx.group, &book, mid).await;
                let data = serde_json::json!({ "side": side, "html": html }).to_string();
                return Some((Ok(Event::default().event("ladder").data(data)), ctx));
            }
            let update = match wait {
                Some(wait) => tokio::select! {
                    r = ctx.rx.recv() => Some(r),
                    _ = tokio::time::sleep(wait) => None,
                },
                None => Some(ctx.rx.recv().await),
            };
            match update {
                Some(Ok(token)) => ctx.feeds.iter_mut().filter(|f| f.token == token).for_each(|f| f.dirty = true),
                Some(Err(RecvError::Lagged(_))) => ctx.feeds.iter_mut().for_each(|f| f.dirty = true),
                Some(Err(RecvError::Closed)) => return None,
                None => {}
            }
        }
    })
}

// ── Your position (authenticated; only when you're farming this market) ─────

#[derive(Deserialize)]
pub struct PositionParams {
    pub cid: String,
    /// The market page's slug, to find the resolved market for the Discord copy.
    #[serde(default)]
    pub slug: String,
    side: Option<usize>,
    sides: Option<String>,
}

/// The market page's "You're farming this" panel: the same legs, statuses and
/// actions as this market's row in the Markets table, so the two always agree.
#[derive(Template)]
#[template(path = "_your_position.html")]
struct YourPositionTemplate {
    /// The actions' form values ({"csrf", "slug", "view"}) as JSON, built with
    /// a JSON encoder so a stored condition id can never break out of it.
    vals: String,
    /// The header's "Copy for Discord" text: the resolved market's link
    /// with these legs as they are now. `None` without a resolved
    /// market (the header then copies the link only).
    discord: Option<String>,
    /// `None`: you don't farm this market (nothing is shown).
    row: Option<super::dashboard::MarketRow>,
    /// Token ids with a leg here, for the order form's "already farming" note.
    farmed_tokens: String,
    /// Polymarket's verdict over the live orders: Some(true) if any scores,
    /// Some(false) if none does, None when unknown (no live order / no engine).
    scoring: Option<bool>,
    reward_pct: Option<String>,
    earnings_today: Option<String>,
}

#[derive(Template)]
#[template(path = "market_view.html", block = "zone_warning")]
struct StartZoneWarning {
    zone_both: bool,
}

/// Render the panel for one market, with an error toast when `flash` is set.
/// Never waits on Polymarket: scoring and today's rewards come from caches
/// refreshed in the background, so the 5s refresh stays cheap.
pub(super) async fn render_position(
    state: &WebState,
    session: &Session,
    cid: &str,
    slug: &str,
    flash: Option<String>,
    selection: Option<(usize, bool)>,
) -> Response {
    let market = cached_market(slug);
    let tpl = position_view(state, cid, market.as_ref(), csrf_token(session).await).await;
    let mut html = render(&tpl);
    if let Some((side, both)) = selection {
        let zone_both = both
            || market.as_ref().zip(tpl.row.as_ref()).is_some_and(|(m, row)| {
                m.token_ids.get(1 - side.min(1)).is_some_and(|token| row.legs.iter().any(|l| l.token_id() == token))
            });
        html.0.push_str(&render(&StartZoneWarning { zone_both }).0);
    }
    super::dashboard::with_error_toast(html.into_response(), flash.as_deref())
}

/// The market page's market (by its `slug`) from the shared Gamma cache.
/// Never waits on Gamma.
fn cached_market(slug: &str) -> Option<MarketRef> {
    if slug.is_empty() || slug.len() > input::MAX_SLUG_LEN {
        return None;
    }
    gamma_resolve::market_by_slug_swr(slug)
}

/// The panel's view of the `cid` market; `market` is the page's resolved
/// market, used only when it is that same market.
async fn position_view(state: &WebState, cid: &str, market: Option<&MarketRef>, csrf: String) -> YourPositionTemplate {
    let market = market.filter(|m| m.condition_id.eq_ignore_ascii_case(cid));
    let row = super::dashboard::market_row(state, cid).await;
    let (farmed_tokens, scoring) = match &row {
        Some(r) => {
            let mut tokens: Vec<&str> = r.legs.iter().map(|l| l.token_id()).collect();
            tokens.sort_unstable();
            tokens.dedup();
            let verdicts: Vec<bool> = r.legs.iter().filter_map(|l| l.scoring).collect();
            let scoring = if verdicts.is_empty() { None } else { Some(verdicts.contains(&true)) };
            (tokens.join(","), scoring)
        }
        None => (String::new(), None),
    };
    let (reward_pct, earnings_today) = match (&row, rewards::today_entries_cached(state).await) {
        (Some(_), Some(entries)) => entries
            .iter()
            .find(|e| e.condition_id.to_string().eq_ignore_ascii_case(cid))
            .map(|e| {
                // A market Polymarket no longer lists: its share is as last listed, not now.
                let share = if state.caches.reward_unlisted.get().contains(&e.condition_id) {
                    "—".into()
                } else {
                    rewards::share_percent(e.earning_percentage)
                };
                (Some(share), Some(super::dashboard::earned_label(e)))
            })
            .unwrap_or((None, None)),
        _ => (None, None),
    };
    let discord = market.zip(row.as_ref()).map(|(m, r)| {
        let url = poly_event_url(&m.event_slug, &m.market_slug);
        super::dashboard::discord_text(&url, earnings_today.as_deref(), &r.legs)
    });
    let view = row.as_ref().map(|r| r.condition_id.as_str()).unwrap_or_default();
    let slug = market.map(|m| m.market_slug.as_str()).unwrap_or_default();
    let vals = serde_json::json!({ "csrf": csrf, "slug": slug, "view": view }).to_string();
    YourPositionTemplate { vals, discord, row, farmed_tokens, scoring, reward_pct, earnings_today }
}

/// GET /markets/view/position?cid=&slug= — refreshes the panel every 5s
/// and after every change.
pub async fn view_position(
    State(state): State<WebState>,
    session: Session,
    Query(p): Query<PositionParams>,
) -> Response {
    let selection = p.side.map(|side| (side, p.sides.as_deref() == Some("both")));
    render_position(&state, &session, &p.cid, &p.slug, None, selection).await
}

// ── Live placement preview ──────────────────────────────────────────────────

#[derive(Deserialize)]
pub struct PlacementPreviewForm {
    #[serde(default)]
    csrf: String,
    slug: String,
    #[serde(default)]
    side: usize,
    sides: Option<String>,
    price_cents: String,
    order_size: String,
}

/// In both-sides mode the other leg is DERIVED: it rests the same distance
/// below *its* best bid. Shown for transparency (you only set one price).
struct OtherLeg {
    label: String,
    price_cents: String,
    weight_pct: String,
    meets_min: bool,
    shares: String,
    /// Its best bid is too low to bid the same distance below it.
    no_room: bool,
}

/// Where the other leg of a both-sides farm would bid: the same distance below
/// its own best bid, on the tick. `None` when that isn't a real price.
fn other_side_price(best_bid: Decimal, distance: Decimal, tick: Decimal) -> Option<Decimal> {
    let p = crate::engine::orderbook::TokenBook::snap_to_tick(best_bid - distance, tick);
    (p > dec!(0)).then_some(p)
}

#[derive(Template)]
#[template(path = "_placement_preview.html")]
struct PlacementPreviewTemplate {
    has_rewards: bool,
    /// Midpoint − price in cents (shown), and how the price compares to the
    /// midpoint (decides the wording).
    cents_from_mid: String,
    price_vs_mid: Ordering,
    /// Best bid − price in cents (shown), and how the price compares to the
    /// best bid (at or above it is refused).
    below_bid: Option<(String, Ordering)>,
    weight_pct: String,
    effective_pct: String,
    /// "ok" | "warn" | "bad"
    effective_tone: &'static str,
    sided_note: String,
    per_side_size: String,
    per_side_shares: String,
    per_side_meets_min: bool,
    min_size: String,
    fill_risk: &'static str,
    other_leg: Option<OtherLeg>,
    error: Option<String>,
}

impl PlacementPreviewTemplate {
    fn message(has_rewards: bool, error: Option<String>) -> Self {
        Self {
            has_rewards,
            cents_from_mid: String::new(),
            price_vs_mid: Ordering::Equal,
            below_bid: None,
            weight_pct: String::new(),
            effective_pct: String::new(),
            effective_tone: "bad",
            sided_note: String::new(),
            per_side_size: String::new(),
            per_side_shares: String::new(),
            per_side_meets_min: true,
            min_size: String::new(),
            fill_risk: "high",
            other_leg: None,
            error,
        }
    }
}

fn pct(w: Decimal) -> String {
    super::dashboard::pct(w)
}

/// The preview while no bid is picked.
const PICK_A_BID: &str = "<p class=\"help\">Pick a bid: type a price or click a bid in the book.</p>";

/// POST /markets/view/preview — server-side placement feedback (fill risk,
/// both-sides derivation, true reward weight), debounced as you type. Reads
/// the hub's live book, so it costs no Polymarket calls once streaming.
pub async fn view_preview(
    State(state): State<WebState>,
    session: Session,
    Form(form): Form<PlacementPreviewForm>,
) -> Html<String> {
    if !verify_csrf(&session, &form.csrf).await {
        return render(&PlacementPreviewTemplate::message(true, Some("Session expired — reload the page.".into())));
    }
    // The bid box starts empty: nothing is wrong yet, there's just nothing to preview.
    if form.price_cents.trim().is_empty() {
        return Html(PICK_A_BID.to_string());
    }
    let price = match input::price_cents(&form.price_cents) {
        Ok(p) => p,
        Err(e) => return render(&PlacementPreviewTemplate::message(true, Some(e))),
    };
    let order_size = match input::order_size_usd(&form.order_size) {
        Ok(s) => s,
        Err(e) => return render(&PlacementPreviewTemplate::message(true, Some(e))),
    };
    let mr = match load_market(&form.slug).await {
        Ok(m) => m,
        Err(e) => return render(&PlacementPreviewTemplate::message(true, Some(e))),
    };
    if !mr.has_rewards() {
        return render(&PlacementPreviewTemplate::message(false, None));
    }
    let side = form.side.min(mr.outcomes.len().saturating_sub(1));
    let both_sides = form.sides.as_deref() == Some("both");

    let Some(book) = current_book(&state, &mr, side).await else {
        return render(&PlacementPreviewTemplate::message(
            true,
            Some("Order book unavailable right now — try again.".into()),
        ));
    };
    let mid = midpoint_for(&mr, side, Some(&book)).await;
    render(&placement_preview(&mr, side, &book, mid, price, order_size, both_sides))
}

/// The preview of a bid at `price` for `order_size` on outcome `side`, against
/// `book` and its midpoint `mid`.
fn placement_preview(
    mr: &MarketRef,
    side: usize,
    book: &market_data::BookSnapshot,
    mid: Decimal,
    price: Decimal,
    order_size: Decimal,
    both_sides: bool,
) -> PlacementPreviewTemplate {
    let max_spread = mr.rewards_max_spread.unwrap_or(dec!(0));
    let min_size = mr.rewards_min_size.unwrap_or(dec!(0));
    let eval = market_data::evaluate_placement(book, mid, max_spread, min_size, price, order_size, both_sides);
    // An order under the size minimum doesn't score at all.
    let this_w = if eval.per_side_meets_min { eval.score_weight } else { dec!(0) };

    let other_leg = if both_sides {
        // Binary books mirror: other bid = 1 − this best ask.
        match (book.best_bid, book.best_ask) {
            (Some(bb), Some(ba)) => {
                let distance = bb - price;
                let op = (dec!(1) - ba) - distance;
                let other_mid = dec!(1) - mid;
                // Same rounding as the engine (2 decimals) and this leg's preview.
                let shares = if op > dec!(0) { (eval.per_side_size / op).round_dp(2) } else { dec!(0) };
                let meets = shares >= min_size;
                let w =
                    if op > dec!(0) && meets { market_data::score_weight(other_mid, op, max_spread) } else { dec!(0) };
                Some((
                    OtherLeg {
                        label: mr.outcomes.get(1 - side).cloned().unwrap_or_default(),
                        price_cents: market_data::exact_cents(op, mr.tick_size),
                        weight_pct: pct(w),
                        meets_min: meets || op <= dec!(0),
                        shares: shares.normalize().to_string(),
                        no_room: op <= dec!(0),
                    },
                    w,
                ))
            }
            _ => None,
        }
    } else {
        None
    };

    let effective = market_data::effective_weight(mid, this_w, other_leg.as_ref().map(|(_, w)| *w));
    let sided_note = if !both_sides {
        if market_data::single_sided_allowed(mid) {
            "One-sided scores ÷3 — farm both sides for full weight".to_string()
        } else {
            "One-sided earns nothing while the midpoint is under 10¢ or over 90¢ — switch to Both sides".to_string()
        }
    } else if market_data::single_sided_allowed(mid) {
        "Two-sided — the weaker leg sets your score (or a third of the stronger)".to_string()
    } else {
        "Two-sided required here — the weaker leg sets your score".to_string()
    };
    let effective_tone = if effective >= dec!(0.4) {
        "ok"
    } else if effective > dec!(0) {
        "warn"
    } else {
        "bad"
    };

    PlacementPreviewTemplate {
        has_rewards: true,
        cents_from_mid: market_data::exact_cents(mid - price, mr.tick_size),
        price_vs_mid: price.cmp(&mid),
        below_bid: book.best_bid.map(|bb| (market_data::exact_cents(bb - price, mr.tick_size), price.cmp(&bb))),
        weight_pct: pct(this_w),
        effective_pct: pct(effective),
        effective_tone,
        sided_note,
        per_side_size: super::dashboard::usd(eval.per_side_size),
        // As the engine places it: 2 decimals, so a shortfall like 49.6 shares
        // under a 50 minimum shows.
        per_side_shares: eval.per_side_shares.normalize().to_string(),
        per_side_meets_min: eval.per_side_meets_min,
        min_size: min_size.normalize().to_string(),
        fill_risk: eval.fill_risk.label(),
        other_leg: other_leg.map(|(o, _)| o),
        error: None,
    }
}

// ── Start farming (creates 1 or 2 MarketConfigs from the visual placement) ──

#[derive(Deserialize)]
pub struct StartFarmingForm {
    csrf: String,
    slug: String,
    #[serde(default)]
    side: usize,
    sides: Option<String>,
    price_cents: String,
    order_size: String,
    #[serde(default)]
    min_depth_usd: String,
    #[serde(default)]
    expires_in: String,
    /// With `expires_in=custom`: a whole number of hours or days.
    #[serde(default)]
    expires_custom: String,
    #[serde(default)]
    expires_custom_unit: String,
    #[serde(default)]
    max_volatility_cents: String,
    zone_shown: Option<bool>,
    zone_revision: Option<u64>,
    #[serde(default)]
    zone_on: bool,
}

/// What a Start form's alert section held: the market's saved alerts as it
/// showed them (`alerts_shown`, see [`alerts_value`]), and the boxes ticked.
#[derive(Clone, Copy, Debug, PartialEq)]
struct AlertFields {
    shown: MarketToggles,
    ticked: MarketToggles,
}

/// A Start form's alert fields: `Ok(None)` when it had no alert section (no
/// webhook), an error when they can't be read.
type AlertsRead = Result<Option<AlertFields>, String>;

/// The alert fields' names, read apart from [`StartFarmingForm`].
const ALERT_FIELDS: [&str; 5] = ["alerts_shown", "alert_fills", "alert_pauses", "alert_orders", "alert_errors"];

const ALERTS_UNREADABLE: &str = "the form's alerts couldn't be read. Reload the market page";

/// `body` read as `T` by axum's own form reader, as the `Form` extractor does.
async fn read_form<T: DeserializeOwned>(body: &Bytes) -> Result<T, FormRejection> {
    let mut request = axum::extract::Request::new(axum::body::Body::from(body.clone()));
    *request.method_mut() = axum::http::Method::POST;
    request.headers_mut().insert(
        axum::http::header::CONTENT_TYPE,
        axum::http::HeaderValue::from_static("application/x-www-form-urlencoded"),
    );
    Form::<T>::from_request(request, &()).await.map(|Form(t)| t)
}

/// The alert fields of a Start form's `body`.
async fn read_alert_fields(body: &Bytes) -> AlertsRead {
    let pairs: Vec<(String, String)> = read_form(body).await.map_err(|_| ALERTS_UNREADABLE.to_string())?;
    alert_fields(&pairs)
}

/// The alert fields among a form's `pairs`. A box is on when sent as "true"
/// (ours) or "on" (a checkbox with no value), off when not sent. Any other
/// value, or a field sent twice, can't be read.
fn alert_fields(pairs: &[(String, String)]) -> AlertsRead {
    let mut seen = std::collections::HashSet::new();
    let mut shown = None;
    let mut ticked = MarketToggles::default();
    for (key, value) in pairs.iter().filter(|(key, _)| ALERT_FIELDS.contains(&key.as_str())) {
        if !seen.insert(key.as_str()) {
            return Err(ALERTS_UNREADABLE.into());
        }
        let on = || match value.as_str() {
            "true" | "on" => Ok(true),
            _ => Err(ALERTS_UNREADABLE.to_string()),
        };
        match key.as_str() {
            "alerts_shown" => shown = Some(parse_alerts(value)?),
            "alert_fills" => ticked.fills = on()?,
            "alert_pauses" => ticked.pauses = on()?,
            "alert_orders" => ticked.orders = on()?,
            _ => ticked.errors = on()?,
        }
    }
    Ok(shown.map(|shown| AlertFields { shown, ticked }))
}

#[derive(Template)]
#[template(path = "_start_farming_result.html")]
struct StartFarmingResultTemplate {
    error: Option<String>,
}

/// How far below the best bid a Start at `price` rests, or why it can't start.
/// Held to Edit's distance limit, so a started leg can always be saved in Edit.
fn start_distance(best_bid: Decimal, price: Decimal) -> Result<Decimal, String> {
    if price >= best_bid {
        return Err("Your price must be below the current best bid.".into());
    }
    input::distance(best_bid - price)
}

/// The settings every leg of one Start shares.
struct StartSettings {
    distance: Decimal,
    min_depth_between: Decimal,
    /// Per side: a both-sides Start splits the order size in half.
    order_size: Decimal,
    expires_at: chrono::DateTime<Utc>,
    max_volatility: Option<Decimal>,
}

const NO_LIVE_BIDS: &str = "No live bids on this market right now.";

/// The legs a Start creates from fresh books, or why it can't: `book` is the
/// chosen side's, `other_book` the other side's when farming both. Each leg's
/// best bid becomes its auto-pause benchmark.
fn start_configs(
    mr: &MarketRef,
    side: usize,
    book: &market_data::BookSnapshot,
    other_book: Option<&market_data::BookSnapshot>,
    settings: &StartSettings,
) -> Result<Vec<MarketConfig>, String> {
    let make = |token_idx: usize, benchmark: Decimal| MarketConfig {
        id: new_config_id(),
        url: poly_event_url(&mr.event_slug, &mr.market_slug),
        label: mr.question.clone(),
        condition_id: mr.condition_id.clone(),
        token_id: mr.token_ids[token_idx].clone(),
        token_label: mr.outcomes[token_idx].clone(),
        tick_size: mr.tick_size,
        distance: settings.distance,
        min_depth_between: settings.min_depth_between,
        order_size: settings.order_size,
        expires_at: settings.expires_at,
        paused: false,
        benchmark_bid: Some(benchmark),
        max_volatility: settings.max_volatility,
        expiry_told: None,
    };
    let best_bid = book.best_bid.ok_or(NO_LIVE_BIDS)?;
    let mut configs = vec![make(side, best_bid)];
    if let Some(other_book) = other_book {
        let other = 1 - side;
        let best_bid_b = other_book.best_bid.ok_or("No live bids on the other side right now.")?;
        // The other leg bids the same distance below its own best bid: that must
        // be a real price, or the leg would sit waiting forever.
        if other_side_price(best_bid_b, settings.distance, mr.tick_size).is_none() {
            let other_label = mr.outcomes.get(other).cloned().unwrap_or_default();
            return Err(format!(
                "{other_label}'s best bid is {}¢, so there's no room {}¢ below it. Farm one side, or bid closer to \
                 the best bid.",
                market_data::exact_cents(best_bid_b, mr.tick_size),
                market_data::exact_cents(settings.distance, mr.tick_size)
            ));
        }
        configs.push(make(other, best_bid_b));
    }
    for cfg in &configs {
        cfg.validate()?;
    }
    // Polymarket rejects an order under the book's minimum size. When several
    // legs fall short, name the one needing the most, so its fix covers both.
    let books = std::iter::once(book).chain(other_book);
    let shortfall = configs
        .iter()
        .zip(books)
        .filter_map(|(cfg, book)| min_order_shortfall(cfg, book.best_bid?, book.min_order_size))
        .max_by_key(|(needed_usd, _)| *needed_usd);
    // The form's size is the total, split across both sides.
    if let Some((needed_usd, reason)) = shortfall {
        return Err(match other_book {
            Some(_) => format!("{reason} Enter at least ${:.2} (split across both sides).", needed_usd * dec!(2)),
            None => format!("{reason} Enter at least ${needed_usd:.2}."),
        });
    }
    Ok(configs)
}

/// The per-side size `cfg` needs to meet the market's minimum order of
/// `min_shares`, and why its own is too small, when it is (the caller says what
/// to enter). Shares are counted as the engine sizes the order, at the price
/// the leg rests at below `best_bid`. A minimum of 0 means none is known (only
/// books built from the live feed lack one; the minimum comes from the REST book).
fn min_order_shortfall(cfg: &MarketConfig, best_bid: Decimal, min_shares: Decimal) -> Option<(Decimal, String)> {
    if min_shares <= dec!(0) {
        return None;
    }
    let rest = other_side_price(best_bid, cfg.distance, cfg.tick_size)?;
    // `shares_from_usd` refuses a price of 0 or less, or a size too large to
    // divide by it: `rest` is above 0, and the forms cap the size well below that.
    let shares = Executor::shares_from_usd(cfg.order_size, rest).ok()?;
    if shares >= min_shares {
        return None;
    }
    let needed_usd = (min_shares * rest).round_dp_with_strategy(2, RoundingStrategy::AwayFromZero);
    Some((
        needed_usd,
        format!(
            "Too small for this market: ${:.2} per side is {} shares of {} at {}¢; Polymarket's minimum order is {} \
             shares.",
            cfg.order_size,
            shares.round_dp_with_strategy(1, RoundingStrategy::ToZero),
            cfg.token_label,
            (rest * dec!(100)).normalize(),
            min_shares.normalize()
        ),
    ))
}

fn render_start_error(message: &str) -> Response {
    render(&StartFarmingResultTemplate { error: Some(message.to_string()) }).into_response()
}

/// The Polymarket reads behind a Start, each within [`NETWORK_TIMEOUT`]:
/// [`Polymarket`] makes them, tests stand in for them.
trait StartReads {
    /// The market by slug ([`load_market`]).
    fn market(&self, slug: &str) -> impl Future<Output = Result<MarketRef, String>> + Send;
    /// A fresh REST book for `token`; `None` if it failed or timed out.
    fn book(&self, token: &str) -> impl Future<Output = Option<market_data::BookSnapshot>> + Send;
}

/// Polymarket itself, for [`StartReads`].
struct Polymarket;

impl StartReads for Polymarket {
    async fn market(&self, slug: &str) -> Result<MarketRef, String> {
        load_market(slug).await
    }

    async fn book(&self, token: &str) -> Option<market_data::BookSnapshot> {
        tokio::time::timeout(NETWORK_TIMEOUT, market_data::fetch_book(token)).await.ok().and_then(Result::ok)
    }
}

/// POST /markets/start — turns the visual placement into 1 (one side) or 2
/// (both sides, sharing `condition_id`, size split in half) `MarketConfig`s.
pub async fn start_farming(State(state): State<WebState>, session: Session, RawForm(body): RawForm) -> Response {
    start_farming_via(&state, &Polymarket, &session, &body).await
}

/// [`start_farming`] with its Polymarket reads made through `up`.
async fn start_farming_via(state: &WebState, up: &impl StartReads, session: &Session, body: &Bytes) -> Response {
    // The trading fields are read strictly, as by `Form`; the alert fields
    // apart and leniently, so they can never fail a Start.
    let form = match read_form::<StartFarmingForm>(body).await {
        Ok(form) => form,
        Err(rejection) => return rejection.into_response(),
    };
    let alerts = read_alert_fields(body).await;
    if !verify_csrf(session, &form.csrf).await {
        return render_start_error("Invalid session — reload the page.");
    }
    let price = match input::price_cents(&form.price_cents) {
        Ok(p) => p,
        Err(e) => return render_start_error(&e),
    };
    let order_size = match input::order_size_usd(&form.order_size) {
        Ok(s) => s,
        Err(e) => return render_start_error(&e),
    };
    let min_depth_between = match input::depth_usd(&form.min_depth_usd) {
        Ok(d) => d,
        Err(e) => return render_start_error(&e),
    };
    let max_volatility = match input::volatility_cents(&form.max_volatility_cents) {
        Ok(v) => v,
        Err(e) => return render_start_error(&e),
    };
    let expires_at = match input::expiry_choice(&form.expires_in, &form.expires_custom, &form.expires_custom_unit) {
        Ok(e) => e,
        Err(e) => return render_start_error(&e),
    };
    // Each leg gets half, and Edit holds a leg to the same minimum as Start.
    let both_sides = form.sides.as_deref() == Some("both");
    let both_sides_min = input::MIN_ORDER_SIZE_USD * dec!(2);
    if both_sides && order_size < both_sides_min {
        return render_start_error(&format!(
            "Both sides needs at least ${both_sides_min} in all: ${} for each side.",
            input::MIN_ORDER_SIZE_USD
        ));
    }

    let mr = match up.market(&form.slug).await {
        Ok(m) => m,
        Err(e) => return render_start_error(&e),
    };
    // The best bid is on the tick, so an on-tick price gives an on-tick distance.
    if let Err(e) = input::on_tick(price, mr.tick_size, "Your price") {
        return render_start_error(&e);
    }
    let side = form.side.min(mr.outcomes.len().saturating_sub(1));

    // Money path: always read a fresh REST book for the benchmark. Both sides
    // read the other side's book while the chosen side's is read, so Start
    // waits for the slower read, not the sum. The chosen side is checked
    // first, and a refusal there drops the other read rather than wait for it.
    let mut read_b = std::pin::pin!(async {
        if both_sides {
            Some(up.book(&mr.token_ids[1 - side]).await)
        } else {
            None
        }
    });
    let mut read_a = std::pin::pin!(async {
        let book = up.book(&mr.token_ids[side]).await;
        // Kept the moment it's read: Edit checks against this cache, and the
        // other side's read may still be pending.
        if let Some(b) = &book {
            state.caches.min_order_size.put(&mr.token_ids[side], b.min_order_size);
        }
        book
    });
    let mut early_b = None;
    let book_a = loop {
        tokio::select! {
            a = &mut read_a => break a,
            b = &mut read_b, if early_b.is_none() => early_b = Some(b),
        }
    };
    let Some(book_a) = book_a else {
        return render_start_error("Could not load the order book — try again.");
    };
    let Some(best_bid_a) = book_a.best_bid else {
        return render_start_error(NO_LIVE_BIDS);
    };
    // Both sides share this distance — applied to the other leg's own best bid.
    let distance = match start_distance(best_bid_a, price) {
        Ok(d) => d,
        Err(e) => return render_start_error(&e),
    };
    let per_side_size = if both_sides { order_size / dec!(2) } else { order_size };
    let book_b = match early_b {
        Some(b) => b,
        None => read_b.await,
    };
    let book_b = match book_b {
        Some(Some(b)) => {
            state.caches.min_order_size.put(&mr.token_ids[1 - side], b.min_order_size);
            Some(b)
        }
        Some(None) => return render_start_error("Could not load the order book for the other side — try again."),
        None => None,
    };
    let settings = StartSettings { distance, min_depth_between, order_size: per_side_size, expires_at, max_volatility };
    let new_configs = match start_configs(&mr, side, &book_a, book_b.as_ref(), &settings) {
        Ok(c) => c,
        Err(e) => return render_start_error(&e),
    };

    let zone = zone_choice(form.zone_shown, form.zone_on, form.zone_revision);
    commit_start(state, &new_configs, zone, alerts).await
}

/// Save a Start's legs and subscribe to their books, then its zone switch
/// and Discord alerts: those two only warn when they fail, as the farm has
/// already started.
async fn commit_start(
    state: &WebState,
    new_configs: &[MarketConfig],
    zone: ZoneChoice,
    alerts: AlertsRead,
) -> Response {
    let (newly_subscribed, zone, first) = match save_start(&state.engine, new_configs, zone, &state.zone_revision).await
    {
        Ok(saved) => saved,
        Err(e) => return render_start_error(&e),
    };
    let zone = notify_zone_save(state, zone);
    // A leg on a token the feed already watches gets no new book frame, so
    // nothing else would decide it before the next frame, nudge or 30 s timer.
    // A spare poke on a new token costs one quote pass.
    state.quote_nudge.notify_one();

    if !newly_subscribed.is_empty() {
        if let Some((_, ws_cmd_tx)) = state.engine_handle.get().await {
            let _ = ws_cmd_tx.send(WsCommand::Subscribe(newly_subscribed)).await;
        }
        // Engine not running yet: ws_manager derives its subscriptions from
        // AppState.configs on its first connect.
    }
    let alerts = alerts.map(|fields| alerts_choice(fields, first));
    match save_alerts(&state.notify, &new_configs[0].condition_id, alerts).await {
        Ok(()) => start_saved_response(zone),
        Err(e) => {
            let alerts = format!(
                "Farm started, but its Discord alerts weren't saved: {}. Set them on the farm's alerts button.",
                e.trim_end_matches('.')
            );
            render(&StartSavedWarning { zone: zone.err(), alerts: Some(alerts) }).into_response()
        }
    }
}

fn start_saved_response(zone: Result<bool, String>) -> Response {
    if let Err(e) = zone {
        return render(&StartSavedWarning { zone: Some(e), alerts: None }).into_response();
    }

    let mut resp = Html(String::new()).into_response();
    resp.headers_mut().insert("HX-Redirect", axum::http::HeaderValue::from_static("/markets"));
    resp
}

#[derive(Template)]
#[template(
    source = r#"{% if let Some(e) = zone %}<div class="alert err">{{ e }} To retry the switch, use Edit in Farms.</div>{% endif %}{% if let Some(a) = alerts %}<div class="alert warn">{{ a }}</div>{% endif %}<a class="btn primary block" href="/markets">Go to Farms</a>"#,
    ext = "html"
)]
struct StartSavedWarning {
    zone: Option<String>,
    alerts: Option<String>,
}

/// The alerts a Start saves, if any; an error when it can't tell.
type AlertsChoice = Result<Option<MarketToggles>, String>;

/// The alerts a Start saves: the ticked ones, when they differ from the
/// saved ones the form showed. Nothing when they don't, or when the form had
/// no alert section (no webhook). A Start that farms the market anew (`first`)
/// saves what was ticked whatever the form showed: its last leg, and its
/// alerts with it, may have been removed since the page was loaded.
fn alerts_choice(fields: Option<AlertFields>, first: bool) -> Option<MarketToggles> {
    let f = fields?;
    (first || f.shown != f.ticked).then_some(f.ticked)
}

/// Save a started market's alerts to notify.json, by its lowercase id; all
/// off removes its entry. `cid` is the market Start loaded, not the browser's.
async fn save_alerts(notify: &Notifications, cid: &str, choice: AlertsChoice) -> Result<(), String> {
    let Some(t) = choice? else { return Ok(()) };
    let id = cid.to_owned();
    notify.update(move |s| s.put_market(&id, t)).await.map(|_| ())
}

type ZoneSave = Result<Option<Arc<Notify>>, String>;
type ZoneChoice = Option<(bool, Option<u64>)>;

fn zone_choice(shown: Option<bool>, on: bool, revision: Option<u64>) -> ZoneChoice {
    (shown == Some(!on)).then_some((on, revision))
}

fn save_zone_choice(s: &mut AppState, cid: &str, choice: ZoneChoice, revision: &AtomicU64) -> ZoneSave {
    let Some((on, submitted)) = choice else { return Ok(None) };
    if submitted != Some(revision.load(Relaxed)) {
        return Err("The reward-zone switch changed in another tab. Reload to change it.".into());
    }
    let changed = zone_data::set_zone(s, cid, on)
        .map_err(|e| format!("Leg settings saved, but saving the reward-zone switch to zone.json failed: {e}"))?;
    Ok(changed.then(|| {
        revision.fetch_add(1, Relaxed);
        Arc::clone(&s.zone_wake)
    }))
}

fn notify_zone_save(state: &WebState, zone: ZoneSave) -> Result<bool, String> {
    Ok(zone?.is_some_and(|wake| {
        wake.notify_one();
        state.quote_nudge.notify_one();
        true
    }))
}

/// Add a Start's legs, Idle, and save them; if the save fails nothing is
/// added, so disk and memory never diverge. A leg whose id another leg has
/// (a saved one, or one earlier in this Start) gets a fresh id. The nonempty
/// batch farms one market. Returns new subscriptions even if its zone save
/// fails, and whether no leg farmed the market before.
async fn save_start(
    engine: &RwLock<AppState>,
    new_configs: &[MarketConfig],
    choice: ZoneChoice,
    revision: &AtomicU64,
) -> Result<(Vec<String>, ZoneSave, bool), String> {
    let mut s = engine.write().await;
    let cid = &new_configs[0].condition_id;
    let first = !s.configs.iter().any(|c| c.condition_id.eq_ignore_ascii_case(cid));
    // Under the write lock, so two Starts at once can't both take one id.
    let mut legs: Vec<MarketConfig> = Vec::with_capacity(new_configs.len());
    for cfg in new_configs {
        let taken = |id: &str| s.configs.iter().chain(&legs).any(|c| c.id == id);
        let id = unique_id(&cfg.id, taken, new_config_id)
            .ok_or("Could not pick an unused id for the new market — try again.")?;
        legs.push(MarketConfig { id, ..cfg.clone() });
    }
    if first {
        // An orphan ignored at boot must not revive if we crash after saving the leg.
        let key = cid.to_ascii_lowercase();
        let error = |e| format!("Failed to clear the old reward-zone switch in zone.json: {e}");
        let mut saved = crate::storage::load_zone_markets(&s.zone_file).map_err(error)?;
        if saved.remove(&key) {
            crate::storage::save_zone_markets(&s.zone_file, &saved).map_err(error)?;
        }
        s.zone_fallback.remove(&key);
    }
    let newly_subscribed: Vec<String> =
        legs.iter().map(|c| &c.token_id).filter(|t| !s.configs.iter().any(|c| &c.token_id == *t)).cloned().collect();
    for cfg in &legs {
        s.order_status.insert(cfg.id.clone(), OrderStatus::Idle);
    }
    s.configs.extend(legs.iter().cloned());
    if let Err(e) = save_configs(&mut s) {
        let new_ids: Vec<&str> = legs.iter().map(|c| c.id.as_str()).collect();
        s.configs.retain(|c| !new_ids.contains(&c.id.as_str()));
        for cfg in &legs {
            s.order_status.remove(&cfg.id);
        }
        return Err(format!("Failed to save markets.json: {e}"));
    }
    Ok((newly_subscribed, save_zone_choice(&mut s, cid, choice, revision), first))
}

fn new_config_id() -> String {
    format!("mar_{}_{}", Utc::now().timestamp(), rand_alpha(6))
}

/// Fresh ids [`unique_id`] tries before giving up. A random id is all but
/// never taken, so running out means the generator is broken: no endless loop.
const FRESH_ID_ATTEMPTS: usize = 8;

/// `id`, or when `taken` says another leg has it, the first of up to
/// [`FRESH_ID_ATTEMPTS`] ids from `fresh` that isn't taken; `None` if all are.
fn unique_id(id: &str, taken: impl Fn(&str) -> bool, fresh: impl FnMut() -> String) -> Option<String> {
    std::iter::once(id.to_string()).chain(std::iter::repeat_with(fresh).take(FRESH_ID_ATTEMPTS)).find(|id| !taken(id))
}

/// The canonical Polymarket URL for a market. Grouped markets live at
/// `/event/{event_slug}/{market_slug}`; standalone binaries at
/// `/event/{market_slug}`. The market slug stays the final segment.
fn poly_event_url(event_slug: &str, market_slug: &str) -> String {
    if event_slug.is_empty() || event_slug == market_slug {
        format!("https://polymarket.com/event/{market_slug}")
    } else {
        format!("https://polymarket.com/event/{event_slug}/{market_slug}")
    }
}

fn rand_alpha(n: usize) -> String {
    use rand::RngExt;
    const CHARS: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789";
    let mut rng = rand::rng();
    (0..n).map(|_| CHARS[rng.random_range(0..CHARS.len())] as char).collect()
}

// ── Browse reward-eligible markets ──────────────────────────────────────────

/// Sort columns the browse form offers. Anything else (the value goes upstream and
/// into a cache key) falls back to the default.
pub(super) const BROWSE_SORTS: [&str; 5] = ["rate_per_day", "competitiveness", "spread", "volume_24hr", "end_date"];

/// Largest dollar amount a filter takes.
const MAX_FILTER_USD: Decimal = dec!(1_000_000_000);
/// Largest share count a filter takes.
const MAX_FILTER_SHARES: Decimal = dec!(10_000_000);
/// Longest number a filter box takes.
const MAX_FILTER_NUMBER_LEN: usize = 32;
/// Largest running count a Load more link may carry.
const MAX_TALLY: u32 = 10_000_000;

/// Find Markets' filters: the listing's own, which Polymarket applies, and the
/// ones checked on each row.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct BrowseFilters {
    /// In `Category::ALL` order, each once.
    categories: Vec<Category>,
    /// The first outcome's price, in whole cents.
    yes_cents: Option<Band>,
    min_volume_24hr: Option<Decimal>,
    rows: RowFilters,
}

impl BrowseFilters {
    /// The filters as URL query pairs, in a fixed order. A filter at its
    /// default adds nothing.
    fn pairs(&self) -> Vec<(&'static str, String)> {
        let rows = &self.rows;
        let mut pairs: Vec<(&'static str, String)> =
            self.categories.iter().map(|c| ("tag", c.slug().to_string())).collect();
        let values = [
            ("yes_min", self.yes_cents.and_then(|b| b.min())),
            ("yes_max", self.yes_cents.and_then(|b| b.max())),
            ("vol_min", self.min_volume_24hr),
            ("liq_min", rows.liquidity.and_then(|b| b.min())),
            ("liq_max", rows.liquidity.and_then(|b| b.max())),
            ("reward_min", rows.min_daily_reward),
            ("size_max", rows.max_min_size),
        ];
        pairs.extend(values.into_iter().filter_map(|(k, v)| v.map(|v| (k, v.normalize().to_string()))));
        if let Some(t) = rows.min_time_left {
            pairs.push(("left", time_left_param(t).to_string()));
        }
        if rows.farmed == Farmed::Hide {
            pairs.push(("hide_farmed", "1".to_string()));
        }
        if rows.zero_rewards == ZeroRewards::Show {
            pairs.push(("show_zero", "1".to_string()));
        }
        pairs
    }

    /// Filters set, not counting the $0 pools hidden by default.
    fn count(&self) -> usize {
        let rows = &self.rows;
        [
            !self.categories.is_empty(),
            self.yes_cents.is_some(),
            self.min_volume_24hr.is_some(),
            rows.liquidity.is_some(),
            rows.min_daily_reward.is_some(),
            rows.max_min_size.is_some(),
            rows.min_time_left.is_some(),
            rows.farmed == Farmed::Hide,
        ]
        .into_iter()
        .filter(|on| *on)
        .count()
    }

    /// One removable chip per filter in force: its label, and the filters
    /// without it.
    fn chips(&self) -> Vec<(String, BrowseFilters)> {
        let without = |edit: &dyn Fn(&mut BrowseFilters)| {
            let mut f = self.clone();
            edit(&mut f);
            f
        };
        let mut chips: Vec<(String, BrowseFilters)> = self
            .categories
            .iter()
            .map(|c| (c.label().to_string(), without(&|f| f.categories.retain(|o| o != c))))
            .collect();
        if let Some(b) = self.yes_cents {
            chips.push((format!("Yes {}", band_label(b, cents_label)), without(&|f| f.yes_cents = None)));
        }
        if let Some(v) = self.min_volume_24hr {
            chips.push((format!("24h volume ≥ {}", usd_exact(v)), without(&|f| f.min_volume_24hr = None)));
        }
        let rows = &self.rows;
        if let Some(b) = rows.liquidity {
            chips.push((format!("Liquidity {}", band_label(b, usd_exact)), without(&|f| f.rows.liquidity = None)));
        }
        if let Some(v) = rows.min_daily_reward {
            chips.push((format!("≥ {}/day", usd_exact(v)), without(&|f| f.rows.min_daily_reward = None)));
        }
        if let Some(v) = rows.max_min_size {
            chips.push((format!("Min size ≤ {} sh", v.normalize()), without(&|f| f.rows.max_min_size = None)));
        }
        if let Some(t) = rows.min_time_left {
            chips.push((time_left_label(t).to_string(), without(&|f| f.rows.min_time_left = None)));
        }
        if rows.farmed == Farmed::Hide {
            chips.push(("Not farming yet".to_string(), without(&|f| f.rows.farmed = Farmed::Show)));
        }
        if rows.zero_rewards == ZeroRewards::Hide {
            chips.push(("$0 rewards hidden".to_string(), without(&|f| f.rows.zero_rewards = ZeroRewards::Show)));
        }
        chips
    }
}

fn time_left_param(t: MinTimeLeft) -> &'static str {
    match t {
        MinTimeLeft::Day => "1d",
        MinTimeLeft::Week => "7d",
        MinTimeLeft::Month => "30d",
    }
}

fn time_left_label(t: MinTimeLeft) -> &'static str {
    match t {
        MinTimeLeft::Day => "≥ 1 day left",
        MinTimeLeft::Week => "≥ 7 days left",
        MinTimeLeft::Month => "≥ 30 days left",
    }
}

fn band_label(b: Band, show: fn(Decimal) -> String) -> String {
    match (b.min(), b.max()) {
        (Some(lo), Some(hi)) => format!("{}–{}", show(lo), show(hi)),
        (Some(lo), None) => format!("≥ {}", show(lo)),
        (None, Some(hi)) => format!("≤ {}", show(hi)),
        (None, None) => String::new(),
    }
}

fn cents_label(c: Decimal) -> String {
    format!("{}¢", c.normalize())
}

/// A filter box's number: plain decimal text (no exponent), bounded in length.
fn filter_number(s: &str) -> Option<Decimal> {
    let plain = s.bytes().all(|b| b.is_ascii_digit() || b == b'.' || b == b'-');
    if !plain || s.len() > MAX_FILTER_NUMBER_LEN {
        return None;
    }
    s.parse::<Decimal>().ok().map(|v| v.normalize())
}

/// A whole number of cents, 0 to 100.
fn whole_cents(s: &str) -> Option<Decimal> {
    filter_number(s).filter(|c| c.fract().is_zero() && *c >= Decimal::ZERO && *c <= dec!(100))
}

/// A Yes minimum, 0 to 99 cents: nothing can be priced above 100¢.
fn yes_min_cents(s: &str) -> Option<Decimal> {
    whole_cents(s).filter(|c| *c < dec!(100))
}

/// A Yes maximum, 1 to 100 cents: Polymarket ignores a 0 maximum.
fn yes_max_cents(s: &str) -> Option<Decimal> {
    whole_cents(s).filter(|c| *c > Decimal::ZERO)
}

/// Dollars to the cent, 0 up to [`MAX_FILTER_USD`]. A `$` and thousands
/// separators are fine where they belong ("$1,500,000.25"); a comma anywhere
/// else ("1,5") makes the amount unreadable, not another amount. Cents only,
/// so a chip shows the very bound the rows are checked against.
fn filter_usd(s: &str) -> Option<Decimal> {
    let s = s.strip_prefix('$').unwrap_or(s).trim();
    let (whole, fraction) = match s.split_once('.') {
        Some((whole, fraction)) => (whole, Some(fraction)),
        None => (s, None),
    };
    let whole = ungrouped(whole)?;
    let plain = fraction.map_or_else(|| whole.clone(), |f| format!("{whole}.{f}"));
    filter_number(&plain).filter(|v| *v >= Decimal::ZERO && *v <= MAX_FILTER_USD && v.scale() <= 2)
}

/// Whole digits without their thousands separators: as typed when there are
/// none, `None` unless they group the digits by threes ("1,500,000").
fn ungrouped(whole: &str) -> Option<String> {
    let digits = |g: &str| g.bytes().all(|b| b.is_ascii_digit());
    let mut groups = whole.split(',');
    let first = groups.next()?;
    let rest: Vec<&str> = groups.collect();
    if rest.is_empty() {
        return Some(whole.to_string());
    }
    let grouped = (1..=3).contains(&first.len()) && digits(first) && rest.iter().all(|g| g.len() == 3 && digits(g));
    grouped.then(|| whole.replace(',', ""))
}

/// Shares, 0 up to [`MAX_FILTER_SHARES`].
fn filter_shares(s: &str) -> Option<Decimal> {
    filter_number(s).filter(|v| *v >= Decimal::ZERO && *v <= MAX_FILTER_SHARES)
}

/// The first value of `key` in a query, trimmed; `None` when absent or blank.
fn first_value<'a>(pairs: &'a [(String, String)], key: &str) -> Option<&'a str> {
    pairs.iter().find(|(k, _)| *k == key).map(|(_, v)| v.trim()).filter(|v| !v.is_empty())
}

/// Reads filter values, noting each one dropped.
struct FilterReader<'a> {
    pairs: &'a [(String, String)],
    ignored: Vec<&'static str>,
}

impl FilterReader<'_> {
    /// Note `label` as dropped, once however many of its values were.
    fn ignore(&mut self, label: &'static str) {
        if !self.ignored.contains(&label) {
            self.ignored.push(label);
        }
    }

    /// `key`'s value through `parse`; text it refuses is dropped as `label`.
    fn value(&mut self, key: &str, parse: fn(&str) -> Option<Decimal>, label: &'static str) -> Option<Decimal> {
        let raw = first_value(self.pairs, key)?;
        let v = parse(raw);
        if v.is_none() {
            self.ignore(label);
        }
        v
    }

    /// A range from two values; one whose minimum is above its maximum is
    /// dropped as `label`.
    fn band(&mut self, min: Option<Decimal>, max: Option<Decimal>, label: &'static str) -> Option<Band> {
        Band::new(min, max).unwrap_or_else(|markets_browse::Inverted| {
            self.ignore(label);
            None
        })
    }

    /// A checkbox: on only as "1".
    fn checked(&mut self, key: &str, label: &'static str) -> bool {
        match first_value(self.pairs, key) {
            None => false,
            Some("1") => true,
            Some(_) => {
                self.ignore(label);
                false
            }
        }
    }

    fn filters(&mut self) -> BrowseFilters {
        let mut categories = Vec::new();
        for (_, v) in self.pairs.iter().filter(|(k, _)| k == "tag") {
            match Category::from_slug(v.trim()) {
                Some(c) if !categories.contains(&c) => categories.push(c),
                Some(_) => {}
                None if v.trim().is_empty() => {}
                None => self.ignore("Category"),
            }
        }
        categories.sort();
        // A 0¢ minimum, a 100¢ maximum and $0 minimums let everything
        // through: no filter.
        let yes_min = self.value("yes_min", yes_min_cents, "Yes min").filter(|c| *c > Decimal::ZERO);
        let yes_max = self.value("yes_max", yes_max_cents, "Yes max").filter(|c| *c < dec!(100));
        let yes_cents = self.band(yes_min, yes_max, "Yes price (min above max)");
        let min_volume_24hr = self.value("vol_min", filter_usd, "24h volume").filter(|v| *v > Decimal::ZERO);
        let liq_min = self.value("liq_min", filter_usd, "Liquidity min").filter(|v| *v > Decimal::ZERO);
        let liq_max = self.value("liq_max", filter_usd, "Liquidity max");
        let liquidity = self.band(liq_min, liq_max, "Liquidity (min above max)");
        let min_daily_reward = self.value("reward_min", filter_usd, "Daily reward").filter(|v| *v > Decimal::ZERO);
        let max_min_size = self.value("size_max", filter_shares, "Min size");
        let min_time_left = first_value(self.pairs, "left").and_then(|v| {
            let t = MinTimeLeft::ALL.into_iter().find(|t| time_left_param(*t) == v);
            if t.is_none() {
                self.ignore("Ends");
            }
            t
        });
        let farmed = if self.checked("hide_farmed", "Hide farmed") { Farmed::Hide } else { Farmed::Show };
        let zero_rewards = if self.checked("show_zero", "Show $0") { ZeroRewards::Show } else { ZeroRewards::Hide };
        BrowseFilters {
            categories,
            yes_cents,
            min_volume_24hr,
            rows: RowFilters { min_daily_reward, max_min_size, min_time_left, farmed, zero_rewards, liquidity },
        }
    }
}

/// Running counts of a page's rows across Load more.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Tally {
    shown: u32,
    checked: u32,
    no_data: u32,
}

impl Tally {
    /// The counts a Load more link carries; none at all for counts that can't be.
    fn read(pairs: &[(String, String)]) -> Self {
        let count =
            |key| first_value(pairs, key).map_or(Some(0), |v| v.parse::<u32>().ok().filter(|n| *n <= MAX_TALLY));
        match (count("shown"), count("checked"), count("nodata")) {
            (Some(shown), Some(checked), Some(no_data)) if shown.saturating_add(no_data) <= checked => {
                Self { shown, checked, no_data }
            }
            _ => Self::default(),
        }
    }

    fn plus(self, scan: &Scan) -> Self {
        Self {
            shown: self.shown.saturating_add(scan.shown),
            checked: self.checked.saturating_add(scan.checked),
            no_data: self.no_data.saturating_add(scan.no_liquidity_data),
        }
    }

    /// "30 shown · 34 checked · 4 hidden by filters".
    fn line(self) -> String {
        let n = |v: u32| super::rewards::thousands(u64::from(v));
        let hidden = self.checked.saturating_sub(self.shown).saturating_sub(self.no_data);
        let mut line =
            format!("{} shown · {} checked · {} hidden by filters", n(self.shown), n(self.checked), n(hidden));
        if self.no_data > 0 {
            line.push_str(&format!(" · {} without liquidity data", n(self.no_data)));
        }
        line
    }
}

/// Which list Find Markets shows.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum BrowseTab {
    /// Every reward-eligible market that passes the filters.
    #[default]
    All,
    /// Only the starred markets. Filters don't apply: one must never hide a
    /// watched market.
    Watchlist,
}

impl BrowseTab {
    /// The `tab` of a page link: `watchlist`, anything else being All markets.
    fn read(raw: Option<&str>) -> Self {
        match raw {
            Some("watchlist") => Self::Watchlist,
            _ => Self::All,
        }
    }
}

/// What the page shows: the tab, search, sort and filters, read from the URL.
/// A filter value that doesn't parse, is out of range or contradicts its
/// other end is dropped, so it never goes upstream, and named in `ignored`.
#[derive(Clone, Default)]
pub struct BrowseParams {
    tab: BrowseTab,
    q: String,
    sort: Option<String>,
    dir: Option<String>,
    cursor: Option<String>,
    filters: BrowseFilters,
    ignored: Vec<&'static str>,
    /// Rows already on the page, for a Load more request.
    so_far: Tally,
}

impl BrowseParams {
    /// The page's parameters from its URL query pairs.
    pub(super) fn read(pairs: &[(String, String)]) -> Self {
        let mut reader = FilterReader { pairs, ignored: Vec::new() };
        let filters = reader.filters();
        let text = |key| first_value(pairs, key).map(str::to_string);
        // Polymarket's first-page cursor asks for a first page, like none.
        let cursor = text("cursor").filter(|c| c != INITIAL_CURSOR);
        // Only a Load more has rows before it: a first page counts from zero.
        let so_far = if input::cursor(cursor.as_deref()).is_some() { Tally::read(pairs) } else { Tally::default() };
        Self {
            tab: BrowseTab::read(first_value(pairs, "tab")),
            q: text("q").unwrap_or_default(),
            sort: text("sort"),
            dir: text("dir"),
            cursor,
            filters,
            ignored: reader.ignored,
            so_far,
        }
    }

    /// The listing column to sort by: one of Polymarket's, the daily pool by default.
    pub(super) fn sort_or_default(&self) -> String {
        match self.sort.as_deref() {
            Some(s) if BROWSE_SORTS.contains(&s) => s.to_string(),
            _ => "rate_per_day".to_string(),
        }
    }
    /// `ASC` or `DESC` (the default).
    pub(super) fn dir_or_default(&self) -> String {
        match self.dir.as_deref() {
            Some("ASC") => "ASC".to_string(),
            _ => "DESC".to_string(),
        }
    }
    /// Search text, bounded.
    pub(super) fn q(&self) -> String {
        input::search_text(&self.q)
    }
    /// Pagination cursor, if plausible.
    fn cursor(&self) -> Option<String> {
        input::cursor(self.cursor.as_deref())
    }

    /// Search, sort and filters as URL query pairs: every results request and
    /// Load more link carries them all.
    fn pairs(&self) -> Vec<(&'static str, String)> {
        let mut pairs = vec![("q", self.q()), ("sort", self.sort_or_default()), ("dir", self.dir_or_default())];
        pairs.extend(self.filters.pairs());
        pairs
    }

    /// This page with `filters` instead, search and sort kept.
    fn page_url(&self, filters: &BrowseFilters) -> String {
        page_url(&self.q(), &self.sort_or_default(), &self.dir_or_default(), filters)
    }

    /// The listing request from here: search, sort, the filters Polymarket
    /// applies, and the cursor.
    fn listing_query(&self) -> BrowseQuery {
        let f = &self.filters;
        let price = |cents: Option<Decimal>| cents.map(|c| c / dec!(100));
        BrowseQuery {
            q: Some(self.q()).filter(|q| !q.is_empty()),
            order_by: Some(self.sort_or_default()),
            position: Some(self.dir_or_default()),
            page_size: None,
            next_cursor: self.cursor(),
            categories: f.categories.clone(),
            min_price: price(f.yes_cents.and_then(|b| b.min())),
            max_price: price(f.yes_cents.and_then(|b| b.max())),
            min_volume_24hr: f.min_volume_24hr,
        }
    }
}

/// `/markets/browse` with this search, sort and filters.
fn page_url(q: &str, sort: &str, dir: &str, filters: &BrowseFilters) -> String {
    let mut pairs = Vec::new();
    if !q.is_empty() {
        pairs.push(("q", q.to_string()));
    }
    pairs.extend([("sort", sort.to_string()), ("dir", dir.to_string())]);
    pairs.extend(filters.pairs());
    let query: Vec<String> = pairs.iter().map(|(k, v)| format!("{k}={}", url_component(v))).collect();
    format!("/markets/browse?{}", query.join("&"))
}

/// A link with a fixed label.
struct Link {
    label: &'static str,
    title: &'static str,
    href: String,
}

/// One-click starting points. Each sets only its own filters, and "My picks"
/// its sort too; the search stays.
fn presets(params: &BrowseParams) -> Vec<Link> {
    let band = |lo: Decimal, hi: Decimal| Band::new(Some(lo), Some(hi)).ok().flatten();
    let q = params.q();
    let (sort, dir) = (params.sort_or_default(), params.dir_or_default());
    let picks = BrowseFilters {
        yes_cents: band(dec!(30), dec!(75)),
        rows: RowFilters { liquidity: band(dec!(10000), dec!(100000)), ..RowFilters::default() },
        ..BrowseFilters::default()
    };
    let safe = BrowseFilters {
        yes_cents: band(dec!(10), dec!(90)),
        rows: RowFilters { min_time_left: Some(MinTimeLeft::Week), ..RowFilters::default() },
        ..BrowseFilters::default()
    };
    let high_reward = BrowseFilters {
        rows: RowFilters {
            min_daily_reward: Some(dec!(100)),
            min_time_left: Some(MinTimeLeft::Day),
            ..RowFilters::default()
        },
        ..BrowseFilters::default()
    };
    vec![
        Link {
            label: "My picks",
            title: "Liquidity $10k–$100k, Yes 30–75¢, highest daily rewards first",
            href: page_url(&q, "rate_per_day", "DESC", &picks),
        },
        Link { label: "Safe", title: "At least 7 days left, Yes 10–90¢", href: page_url(&q, &sort, &dir, &safe) },
        Link {
            label: "High reward",
            title: "At least $100 a day, at least 1 day left",
            href: page_url(&q, &sort, &dir, &high_reward),
        },
    ]
}

/// "Clear filters": every filter back to its default, search and sort kept.
fn clear_href(params: &BrowseParams) -> Option<String> {
    let default = BrowseFilters::default();
    (params.filters != default).then(|| params.page_url(&default))
}

struct CategoryBox {
    slug: &'static str,
    label: &'static str,
    checked: bool,
}

/// The filter panel's fields, as the page applied them: a dropped value shows
/// as empty.
struct FilterPanel {
    categories: Vec<CategoryBox>,
    yes_min: String,
    yes_max: String,
    vol_min: String,
    liq_min: String,
    liq_max: String,
    reward_min: String,
    size_max: String,
    /// "Ends" choices: value, label, selected.
    left_choices: Vec<(&'static str, &'static str, bool)>,
    hide_farmed: bool,
    show_zero: bool,
}

impl FilterPanel {
    fn new(f: &BrowseFilters) -> Self {
        let text = |v: Option<Decimal>| v.map(|v| v.normalize().to_string()).unwrap_or_default();
        Self {
            categories: Category::ALL
                .into_iter()
                .map(|c| CategoryBox { slug: c.slug(), label: c.label(), checked: f.categories.contains(&c) })
                .collect(),
            yes_min: text(f.yes_cents.and_then(|b| b.min())),
            yes_max: text(f.yes_cents.and_then(|b| b.max())),
            vol_min: text(f.min_volume_24hr),
            liq_min: text(f.rows.liquidity.and_then(|b| b.min())),
            liq_max: text(f.rows.liquidity.and_then(|b| b.max())),
            reward_min: text(f.rows.min_daily_reward),
            size_max: text(f.rows.max_min_size),
            left_choices: MinTimeLeft::ALL
                .into_iter()
                .map(|t| (time_left_param(t), time_left_label(t), f.rows.min_time_left == Some(t)))
                .collect(),
            hide_farmed: f.rows.farmed == Farmed::Hide,
            show_zero: f.rows.zero_rewards == ZeroRewards::Show,
        }
    }
}

#[derive(Template)]
#[template(path = "browse_markets.html")]
struct BrowsePageTemplate {
    shell: Shell,
    tab: BrowseTab,
    /// Markets on the watchlist, for the Watchlist tab's label, or why the
    /// watchlist can't be used.
    watch_count: Result<usize, String>,
    q: String,
    sort: String,
    dir: String,
    /// Why the last pasted setup couldn't open a market.
    paste_error: Option<String>,
    /// Search, sort and filters, for the first results request.
    pairs: Vec<(&'static str, String)>,
    panel: FilterPanel,
    filter_count: usize,
    presets: Vec<Link>,
    clear_href: Option<String>,
    /// Filters in the page link that were dropped as invalid, by label.
    ignored: String,
}

impl BrowsePageTemplate {
    /// The Watchlist tab is the one showing.
    fn on_watchlist(&self) -> bool {
        self.tab == BrowseTab::Watchlist
    }
}

pub async fn browse_page(
    State(state): State<WebState>,
    session: Session,
    Query(pairs): Query<Vec<(String, String)>>,
) -> Html<String> {
    browse_page_with(&state, &session, &BrowseParams::read(&pairs), None).await
}

async fn browse_page_with(
    state: &WebState,
    session: &Session,
    params: &BrowseParams,
    paste_error: Option<String>,
) -> Html<String> {
    render(&BrowsePageTemplate {
        shell: shell(session, "find").await,
        tab: params.tab,
        watch_count: state.watchlist.count().map_err(ToString::to_string),
        q: params.q(),
        sort: params.sort_or_default(),
        dir: params.dir_or_default(),
        paste_error,
        pairs: params.pairs(),
        panel: FilterPanel::new(&params.filters),
        filter_count: params.filters.count(),
        presets: presets(params),
        clear_href: clear_href(params),
        ignored: params.ignored.join(", "),
    })
}

/// One row of the Find Markets table (`templates/_browse_row.html`).
pub struct BrowseRow {
    /// The market's condition id, lowercase.
    pub condition_id: String,
    pub question: String,
    pub market_slug: String,
    pub image: Option<String>,
    pub daily_pool: String,
    pub min_size: String,
    pub max_spread: String,
    pub spread_now: String,
    pub qualifies_now: bool,
    pub volume_24hr: String,
    pub ends: String,
    pub outcomes: Vec<String>,
    pub prices_cents: Vec<String>,
    /// One-sided earns 0 here (midpoint outside 10–90¢).
    pub needs_two_sided: bool,
    pub farming: bool,
    /// Gamma's liquidity, "—" when unknown.
    pub liquidity: String,
    /// The market is on the watchlist.
    pub watched: bool,
    /// Polymarket no longer lists the market for rewards.
    pub rewards_ended: bool,
}

/// A request for more rows from `cursor`, carrying the counts so far.
struct More {
    label: &'static str,
    cursor: String,
    tally: Tally,
}

struct Chip {
    label: String,
    href: String,
}

#[derive(Template)]
#[template(path = "_browse_results.html")]
struct BrowseResultsTemplate {
    rows: Vec<BrowseRow>,
    /// Rows for a table already on the page (Load more).
    append: bool,
    /// Nothing could be read.
    error: Option<String>,
    /// Search, sort and filters, for Load more.
    pairs: Vec<(&'static str, String)>,
    /// Load more, or Retry after a failed Load more.
    more: Option<More>,
    /// "30 shown · 34 checked · …", across every Load more so far.
    tally: String,
    /// Why this request stopped where it did, when that is worth saying.
    note: Option<String>,
    /// The liquidity filter is set but couldn't be applied.
    liquidity_unapplied: Option<String>,
    /// The Liquidity column is blank because Gamma failed.
    liquidity_missing: Option<String>,
    /// What to say while no rows have come, across every Load more so far.
    empty: Option<String>,
    /// The same view with $0 pools shown, when hiding them left it short.
    show_zero_href: Option<String>,
    chips: Vec<Chip>,
    clear_href: Option<String>,
    /// Filter values dropped, by name.
    ignored: String,
    filter_count: usize,
    presets: Vec<Link>,
    /// This view's own URL, for the address bar.
    page_url: String,
}

/// htmx target for the browse page's search/sort/filters/pagination.
pub async fn browse_results(State(state): State<WebState>, Query(pairs): Query<Vec<(String, String)>>) -> Html<String> {
    let params = BrowseParams::read(&pairs);
    let farmed: Vec<String> = state.engine.read().await.configs.iter().map(|c| c.condition_id.to_lowercase()).collect();
    // A watchlist that can't be used stars no row here: the Watchlist tab
    // and a click on any star say why.
    let watched = state.watchlist.list();
    let watched = watched.as_deref().unwrap_or_default();
    browse_results_with(&params, &farmed, watched, cached_page, |ids: Vec<String>| async move {
        market_liquidity::lookup(&ids).await
    })
    .await
}

/// [`browse_results_with`] while nothing is on the watchlist.
#[cfg(test)]
async fn browse_results_from<P, PF, L, LF>(
    params: &BrowseParams,
    farmed: &[String],
    fetch_page: P,
    lookup_liquidity: L,
) -> Html<String>
where
    P: Fn(BrowseQuery) -> PF,
    PF: Future<Output = eyre::Result<Arc<markets_browse::RewardsMultiResponse>>>,
    L: Fn(Vec<String>) -> LF,
    LF: Future<Output = eyre::Result<HashMap<String, Liquidity>>>,
{
    browse_results_with(params, farmed, &[], fetch_page, lookup_liquidity).await
}

/// [`browse_results`] with the watchlist, and its listing and Gamma lookups,
/// passed in. The markets of the rows it answers with are remembered for
/// their stars ([`listed_market`]).
async fn browse_results_with<P, PF, L, LF>(
    params: &BrowseParams,
    farmed: &[String],
    watched: &[WatchedMarket],
    fetch_page: P,
    lookup_liquidity: L,
) -> Html<String>
where
    P: Fn(BrowseQuery) -> PF,
    PF: Future<Output = eyre::Result<Arc<markets_browse::RewardsMultiResponse>>>,
    L: Fn(Vec<String>) -> LF,
    LF: Future<Output = eyre::Result<HashMap<String, Liquidity>>>,
{
    let request = ScanRequest {
        query: params.listing_query(),
        filters: &params.filters.rows,
        farmed,
        now: Utc::now(),
        deadline: tokio::time::Instant::now() + BROWSE_TIMEOUT,
    };
    let outcome = markets_browse::scan(request, fetch_page, lookup_liquidity).await;
    let template = results_template(params, outcome, farmed, watched);
    remember_listed(&template.rows);
    render(&template)
}

fn results_template(
    params: &BrowseParams,
    outcome: Result<Scan, ScanError>,
    farmed: &[String],
    watched: &[WatchedMarket],
) -> BrowseResultsTemplate {
    let n = |v: u32| super::rewards::thousands(u64::from(v));
    let watched: HashSet<&str> = watched.iter().map(|m| m.condition_id().as_str()).collect();
    let template = BrowseResultsTemplate {
        rows: Vec::new(),
        append: params.cursor().is_some(),
        error: None,
        pairs: params.pairs(),
        more: None,
        tally: params.so_far.line(),
        note: None,
        liquidity_unapplied: None,
        liquidity_missing: None,
        empty: None,
        show_zero_href: None,
        chips: params
            .filters
            .chips()
            .into_iter()
            .map(|(label, without)| Chip { label, href: params.page_url(&without) })
            .collect(),
        clear_href: clear_href(params),
        ignored: params.ignored.join(", "),
        filter_count: params.filters.count(),
        presets: presets(params),
        page_url: params.page_url(&params.filters),
    };
    let scan = match outcome {
        Ok(scan) => scan,
        Err(e) => {
            // The upstream error goes to the log: it can quote a URL or a page.
            let error = match e {
                ScanError::Failed(e) => {
                    tracing::warn!("Find Markets: listing not loaded: {e:#}");
                    "Could not load markets from Polymarket. Try again.".to_string()
                }
                ScanError::TimedOut => "Polymarket took too long to answer. Try again.".to_string(),
            };
            // A failed Load more keeps the rows above it and retries the same page.
            let more = params.cursor().map(|cursor| More { label: "Retry", cursor, tally: params.so_far });
            return BrowseResultsTemplate { error: Some(error), more, ..template };
        }
    };
    let tally = params.so_far.plus(&scan);
    let note = match &scan.end {
        ScanEnd::Capped => {
            Some(format!("Checked {} markets, found {}. Load more to keep looking.", n(scan.checked), n(scan.shown)))
        }
        ScanEnd::Interrupted(why) => {
            tracing::warn!("Find Markets: listing stopped after {} markets: {why}", scan.checked);
            Some(format!(
                "Polymarket stopped answering after {} markets were checked. Load more to try again.",
                n(scan.checked)
            ))
        }
        ScanEnd::Filled | ScanEnd::Exhausted => None,
    };
    if let Some(why) = &scan.liquidity_error {
        tracing::warn!("Find Markets: liquidity not loaded: {why}");
    }
    let liquidity_unapplied = match &scan.liquidity_filter {
        LiquidityFilter::NotApplied(_) => Some(
            "Couldn't load liquidity from Polymarket, so the liquidity filter was not applied: these rows are not \
             filtered by liquidity."
                .to_string(),
        ),
        LiquidityFilter::Off | LiquidityFilter::Applied => None,
    };
    let liquidity_missing = match (&scan.liquidity_error, &liquidity_unapplied) {
        (Some(_), None) => Some("Couldn't load liquidity from Polymarket: the Liquidity column is blank.".to_string()),
        _ => None,
    };
    let empty = (tally.shown == 0).then(|| match tally.checked {
        0 => "No reward-eligible markets matched.".to_string(),
        checked => format!("None of the {} markets checked match the filters.", n(checked)),
    });
    // Under some sorts $0 pools come first, so hiding them can leave a scan
    // short: offer the same view with them, unless a daily-reward minimum
    // excludes them anyway.
    let rows = &params.filters.rows;
    let offer_zero =
        rows.zero_rewards == ZeroRewards::Hide && rows.min_daily_reward.is_none() && scan.shown < SCAN_TARGET;
    let show_zero_href = offer_zero.then(|| {
        let with_zero = RowFilters { zero_rewards: ZeroRewards::Show, ..rows.clone() };
        params.page_url(&BrowseFilters { rows: with_zero, ..params.filters.clone() })
    });
    BrowseResultsTemplate {
        rows: scan
            .rows
            .into_iter()
            .map(|r| {
                let row = to_browse_row(r.market, farmed);
                let watched = watched.contains(row.condition_id.as_str());
                BrowseRow { liquidity: liquidity_label(r.liquidity), watched, ..row }
            })
            .collect(),
        more: scan.next_cursor.map(|cursor| More { label: "Load more", cursor, tally }),
        tally: tally.line(),
        note,
        liquidity_unapplied,
        liquidity_missing,
        empty,
        show_zero_href,
        ..template
    }
}

/// The Liquidity cell: the amount, or "—" when unknown.
pub(super) fn liquidity_label(liquidity: Option<Liquidity>) -> String {
    match liquidity {
        Some(Liquidity::Known(v)) => market_data::fmt_usd(v),
        Some(Liquidity::Unknown) | None => "—".to_string(),
    }
}

/// Time left on a listed market; one past its end date (still listed while
/// its rewards run) reads "ended" rather than "expired", which on this app
/// means one of your legs stopped quoting.
fn browse_ends(t: chrono::DateTime<Utc>) -> String {
    match until(t) {
        s if s == "expired" => "ended".to_string(),
        s => s,
    }
}

/// The row of a listed market: `farming` when `tracked` (lowercase condition
/// ids) has it, liquidity unknown, not on the watchlist and in the rewards
/// program until the caller says otherwise.
pub(super) fn to_browse_row(m: markets_browse::RewardsMultiMarket, tracked: &[String]) -> BrowseRow {
    let daily_pool = m.daily_pool();
    let ends = m.ends_at();
    // The spread comes as a price (0.03), the reward zone in cents (2.5).
    let qualifies_now = m.spread * dec!(100) <= m.rewards_max_spread;
    let first_price = m.tokens.first().map(|t| t.price).unwrap_or(dec!(0.5));
    let condition_id = m.condition_id.to_lowercase();
    let farming = tracked.contains(&condition_id);
    let (outcomes, prices_cents) = m.tokens.into_iter().map(|t| (t.outcome, cents(t.price))).unzip();
    BrowseRow {
        condition_id,
        question: m.question,
        market_slug: m.market_slug,
        image: m.image.filter(|s| !s.is_empty()),
        daily_pool: super::dashboard::daily_rewards(daily_pool),
        min_size: format!("{}", m.rewards_min_size.normalize()),
        max_spread: format!("±{}¢", m.rewards_max_spread.normalize()),
        spread_now: format!("{}¢", cents(m.spread)),
        qualifies_now,
        volume_24hr: m.volume_24hr.map(market_data::fmt_usd).unwrap_or_else(|| "—".to_string()),
        ends: ends.map(browse_ends).unwrap_or_else(|| "—".to_string()),
        outcomes,
        prices_cents,
        needs_two_sided: !market_data::single_sided_allowed(first_price),
        farming,
        liquidity: "—".to_string(),
        watched: false,
        rewards_ended: false,
    }
}

// ── Resolve a pasted URL → straight to the view, or a picker ────────────────

#[derive(Deserialize)]
pub struct ResolveUrlParams {
    #[serde(default)]
    pub url: String,
    /// A fixed notice to show instead of resolving; see [`KEY_REFUSED_PAGE`].
    pub notice: Option<String>,
}

/// The market boxes' form (POST, so typed text never travels in a URL).
#[derive(Deserialize)]
pub struct ResolveForm {
    #[serde(default)]
    pub csrf: String,
    #[serde(default)]
    pub url: String,
}

/// Where a refused key is sent: a clean URL that names the notice by a code,
/// never the text, so the key stays out of the address bar and history.
const KEY_REFUSED_PAGE: &str = "/markets/resolve?notice=key";

pub struct PickerCandidate {
    pub market_slug: String,
    pub label: String,
    pub image: Option<String>,
    pub outcomes: Vec<String>,
    pub prices_cents: Vec<String>,
    pub has_rewards: bool,
    pub reward_pool: String,
}

#[derive(Template)]
#[template(path = "market_picker.html")]
struct MarketPickerTemplate {
    shell: Shell,
    candidates: Vec<PickerCandidate>,
    /// How many candidates pay rewards (they are listed first).
    rewarded: usize,
    /// Why a pasted setup's values weren't applied.
    notice: Option<&'static str>,
}

/// GET /markets/resolve?url= — the paste-a-URL entry point kept for old links
/// and bookmarks; the market boxes POST to [`resolve_post`]. `?notice=key` is
/// the clean page a refused key lands on.
pub async fn resolve_url(session: Session, Query(p): Query<ResolveUrlParams>) -> Response {
    if p.notice.as_deref() == Some("key") && p.url.is_empty() {
        return view_error(&session, SECRET_REFUSED).await;
    }
    resolve_text(&session, &p.url, false).await
}

/// POST /markets/resolve — what a market box sends. Answers with a 303 to the
/// clean destination (or the picker / error view), never echoing the text.
pub async fn resolve_post(session: Session, Form(form): Form<ResolveForm>) -> Response {
    if !verify_csrf(&session, &form.csrf).await {
        return view_error(&session, "Invalid session — reload the page.").await;
    }
    resolve_text(&session, &form.url, false).await
}

/// Open what a market box holds. A market URL (or an event with one tradeable
/// market) goes straight to the view; an event with several candidates shows a
/// picker instead of guessing. A dashboard market link (a friend's too) opens
/// that slug here; plain words search the markets; a key goes to a clean page.
/// `unapplied`: a pasted setup's market couldn't be opened, so the page opened
/// instead says the setup wasn't applied.
async fn resolve_text(session: &Session, text: &str, unapplied: bool) -> Response {
    if looks_secret(text) {
        return Redirect::to(KEY_REFUSED_PAGE).into_response();
    }
    let url = match read_pasted(text) {
        Ok(Pasted::PolymarketUrl(u)) => u,
        Ok(Pasted::DashboardSlug(slug)) => return Redirect::to(&format!("/markets/view?slug={slug}")).into_response(),
        Ok(Pasted::Search(words)) => return Redirect::to(&browse_search_path(&words)).into_response(),
        Err(msg) => return view_error(session, &msg).await,
    };
    let notice = unapplied.then_some(setup_paste::SETUP_UNAPPLIED);
    match tokio::time::timeout(NETWORK_TIMEOUT, gamma_resolve::resolve_url(&url)).await {
        Ok(Ok(gamma_resolve::Resolved::Single(mr))) => {
            let notice = if unapplied { format!("&notice={SETUP_NOTICE}") } else { String::new() };
            Redirect::to(&format!("/markets/view?slug={}{notice}", mr.market_slug)).into_response()
        }
        Ok(Ok(gamma_resolve::Resolved::Multiple(refs))) => {
            // A short group title ("Duration O/U 32:30") can repeat across a
            // game's markets; those rows show the full question instead.
            let mut titles: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
            for t in refs.iter().filter_map(|m| m.group_item_title.as_deref()).filter(|t| !t.is_empty()) {
                *titles.entry(t.to_string()).or_default() += 1;
            }
            let candidates: Vec<PickerCandidate> = refs
                .into_iter()
                .map(|mr| {
                    let unique = mr.group_item_title.as_deref().is_some_and(|t| titles.get(t) == Some(&1));
                    to_picker_candidate(mr, unique)
                })
                .collect();
            let rewarded = candidates.iter().filter(|c| c.has_rewards).count();
            render(&MarketPickerTemplate { shell: shell(session, "markets").await, candidates, rewarded, notice })
                .into_response()
        }
        Ok(Err(e)) => {
            tracing::warn!("Link not resolved: {e:#}");
            view_error(session, &format!("Could not resolve this URL: {}", readable_error(&e.to_string()))).await
        }
        Err(_) => view_error(session, "Request to Polymarket timed out — try again.").await,
    }
}

// ── Paste a farm setup → the market view with Start farming filled in ───────

/// The paste boxes' form (POST, so pasted text never travels in a URL).
#[derive(Deserialize)]
pub struct PasteForm {
    #[serde(default)]
    pub csrf: String,
    #[serde(default)]
    pub text: String,
}

/// POST /markets/paste — a farm's "Copy for Discord" text (or a link alone)
/// opens that market with Start farming filled in from it. It only renders a
/// page: nothing starts until the user presses Start, which validates the
/// form as it does a typed one. A link alone opens as a pasted link does;
/// text without a link shows why on Find Markets.
pub async fn paste_setup(State(state): State<WebState>, session: Session, Form(form): Form<PasteForm>) -> Response {
    if !verify_csrf(&session, &form.csrf).await {
        return view_error(&session, "Invalid session — reload the page.").await;
    }
    if looks_secret(&form.text) {
        return Redirect::to(KEY_REFUSED_PAGE).into_response();
    }
    let setup = match setup_paste::parse(&form.text) {
        Ok(s) => s,
        Err(e) => {
            return browse_page_with(&state, &session, &BrowseParams::default(), Some(e.to_string()))
                .await
                .into_response()
        }
    };
    match &setup.link {
        setup_paste::MarketLink::Market(slug) if setup.link_only() => {
            Redirect::to(&format!("/markets/view?slug={slug}")).into_response()
        }
        _ if setup.link_only() => resolve_text(&session, &setup.url, false).await,
        // Only the market the setup was copied from, by its own slug.
        link => match load_market(link.slug()).await {
            Ok(mr) => {
                let choice = ViewChoice { slug: mr.market_slug.clone(), side: 0, both: false };
                let fill = |mr: &MarketRef, d: &_| Some(setup_paste::prefill(&setup, mr, d, Utc::now()));
                view_page(&state, &session, mr, choice, fill).await
            }
            Err(_) => resolve_text(&session, &setup.url, true).await,
        },
    }
}

fn to_picker_candidate(mr: MarketRef, use_group_title: bool) -> PickerCandidate {
    let has_rewards = mr.has_rewards();
    let prices_cents = mr.outcome_prices.iter().map(|p| market_data::exact_cents(*p, mr.tick_size)).collect();
    let label = match mr.group_item_title {
        Some(t) if use_group_title => t,
        _ => mr.question,
    };
    PickerCandidate {
        market_slug: mr.market_slug,
        label,
        image: mr.image.filter(|s| !s.is_empty()),
        outcomes: mr.outcomes,
        prices_cents,
        has_rewards,
        reward_pool: pool_label(mr.reward_pool),
    }
}

/// A market's daily rewards for display: "$1,905", "<$1", or "" for none.
fn pool_label(pool: Decimal) -> String {
    super::dashboard::daily_rewards(pool)
}

// ── Edit a running leg in place ──────────────────────────────────────────────

#[derive(Template)]
#[template(path = "_edit_drawer.html")]
struct EditTemplate {
    csrf_token: String,
    id: String,
    label: String,
    side_label: String,
    slug: String,
    order_size: String,
    distance_cents: String,
    /// The market's tick in cents, the distance input's step. `None` for a
    /// leg saved off its tick: the browser must not block its other edits.
    distance_step: Option<String>,
    min_depth_usd: String,
    max_volatility_cents: String,
    zone_on: bool,
    zone_shown: Option<bool>,
    zone_revision: Option<u64>,
    zone_both: bool,
    expires: String,
    /// Selected "Expires" option and the custom amount/unit shown with it.
    expires_choice: String,
    expires_custom: String,
    expires_custom_unit: String,
    live: bool,
    error: Option<String>,
    /// Opened from an expired leg's Extend button: focus starts on Expires.
    focus_expires: bool,
}

/// Longest typed value echoed back into the drawer after a rejected save.
const MAX_ECHO_LEN: usize = 64;

/// What the user typed, shown again when a save is rejected so nothing has
/// to be re-entered. Values are only echoed (escaped by the template), never
/// parsed here; the select options are limited to the known ones.
struct TypedEdit {
    order_size: String,
    distance_cents: String,
    min_depth_usd: String,
    max_volatility_cents: String,
    expires_choice: String,
    expires_custom: String,
    expires_custom_unit: String,
}

impl TypedEdit {
    fn from_form(f: &EditForm) -> Self {
        let echo = |v: &str| v.trim().chars().take(MAX_ECHO_LEN).collect::<String>();
        let choice = f.expires_in.trim();
        Self {
            order_size: echo(&f.order_size),
            distance_cents: echo(&f.distance_cents),
            min_depth_usd: echo(&f.min_depth_usd),
            max_volatility_cents: echo(&f.max_volatility_cents),
            expires_choice: if EXPIRY_CHOICES.contains(&choice) { choice.to_string() } else { "keep".to_string() },
            expires_custom: echo(&f.expires_custom),
            expires_custom_unit: if f.expires_custom_unit.trim() == "d" { "d" } else { "h" }.to_string(),
        }
    }
}

/// The edit drawer's "Expires" options.
const EXPIRY_CHOICES: [&str; 7] = ["keep", "1d", "3d", "7d", "30d", "never", "custom"];

async fn edit_template(
    state: &WebState,
    session: &Session,
    id: &str,
    error: Option<String>,
    typed: Option<&EditForm>,
) -> Option<EditTemplate> {
    let csrf_token = csrf_token(session).await;
    let s = state.engine.read().await;
    let c = s.configs.iter().find(|c| c.id == id)?;
    let saved = TypedEdit {
        order_size: c.order_size.normalize().to_string(),
        // A hand-edited value too large to show in cents opens empty, to be
        // typed again, so the drawer still opens to repair the leg.
        distance_cents: c.distance.checked_mul(dec!(100)).map(|d| d.normalize().to_string()).unwrap_or_default(),
        min_depth_usd: c.min_depth_between.normalize().to_string(),
        max_volatility_cents: c
            .max_volatility
            .and_then(|v| v.checked_mul(dec!(100)))
            .map(|v| v.normalize().to_string())
            .unwrap_or_default(),
        expires_choice: "keep".to_string(),
        expires_custom: String::new(),
        expires_custom_unit: "h".to_string(),
    };
    let typed_values = typed.map(TypedEdit::from_form);
    let v = typed_values.as_ref().unwrap_or(&saved);
    let (zone_on, zone_shown, zone_revision) = typed.map_or_else(
        || {
            let on = s.zone_fallback.contains(&c.condition_id.to_ascii_lowercase());
            (on, Some(on), Some(state.zone_revision.load(Relaxed)))
        },
        |f| (f.zone_on, f.zone_shown, f.zone_revision),
    );
    Some(EditTemplate {
        csrf_token,
        id: c.id.clone(),
        label: c.label.clone(),
        side_label: c.token_label.clone(),
        slug: super::dashboard::slug_of(&c.url),
        order_size: v.order_size.clone(),
        distance_cents: v.distance_cents.clone(),
        distance_step: input::on_tick(c.distance, c.tick_size, "Distance")
            .ok()
            .map(|_| (c.tick_size * dec!(100)).normalize().to_string()),
        min_depth_usd: v.min_depth_usd.clone(),
        max_volatility_cents: v.max_volatility_cents.clone(),
        zone_on,
        zone_shown,
        zone_revision,
        zone_both: s
            .configs
            .iter()
            .any(|other| other.token_id != c.token_id && other.condition_id.eq_ignore_ascii_case(&c.condition_id)),
        expires: until(c.expires_at),
        expires_choice: v.expires_choice.clone(),
        expires_custom: v.expires_custom.clone(),
        expires_custom_unit: v.expires_custom_unit.clone(),
        live: matches!(s.order_status.get(&c.id), Some(OrderStatus::Live { .. })),
        error,
        focus_expires: false,
    })
}

#[derive(Deserialize)]
pub struct EditParams {
    /// `expires`: start on the Expires field (an expired leg's Extend button).
    #[serde(default)]
    focus: String,
}

/// The edit drawer for a leg that is gone: the alert, and a Close button that
/// takes focus so it stays inside the drawer.
const MISSING_LEG_DRAWER: &str = r##"<div class="drawer-head"><div><div class="muted drawer-kicker">Edit leg</div><h3>Leg not found</h3></div><button type="button" class="btn ghost icon" data-action="drawer-close" aria-label="Close" data-autofocus><svg class="i sm"><use href="#i-x"/></svg></button></div><div class="drawer-body"><div class="alert err" role="alert"><svg class="i"><use href="#i-warn"/></svg><span>This market leg no longer exists.</span></div></div>"##;

/// GET /markets/{id}/edit — the edit drawer for one leg.
pub async fn edit_form(
    State(state): State<WebState>,
    session: Session,
    Path(id): Path<String>,
    Query(p): Query<EditParams>,
) -> Html<String> {
    match edit_template(&state, &session, &id, None, None).await {
        Some(t) => render(&EditTemplate { focus_expires: p.focus == "expires", ..t }),
        None => Html(MISSING_LEG_DRAWER.to_string()),
    }
}

#[derive(Deserialize)]
pub struct EditForm {
    csrf: String,
    order_size: String,
    distance_cents: String,
    #[serde(default)]
    min_depth_usd: String,
    #[serde(default)]
    max_volatility_cents: String,
    #[serde(default)]
    expires_in: String,
    #[serde(default)]
    expires_custom: String,
    #[serde(default)]
    expires_custom_unit: String,
    zone_shown: Option<bool>,
    zone_revision: Option<u64>,
    #[serde(default)]
    zone_on: bool,
}

/// POST /markets/{id}/edit — write-through update of one leg. Size/distance
/// changes on a live order cancel it via the same path as pause (the cancel
/// sent before the save), then nudge the (unchanged) quoter, which re-places
/// with the new parameters.
pub async fn edit_submit(
    State(state): State<WebState>,
    session: Session,
    Path(id): Path<String>,
    Form(form): Form<EditForm>,
) -> Response {
    let fail = |msg: String| {
        let state = state.clone();
        let session = session.clone();
        let id = id.clone();
        let form = &form;
        async move {
            match edit_template(&state, &session, &id, Some(msg), Some(form)).await {
                Some(t) => render(&t).into_response(),
                None => Html(MISSING_LEG_DRAWER).into_response(),
            }
        }
    };
    if !verify_csrf(&session, &form.csrf).await {
        return fail("Invalid session — reload the page.".into()).await;
    }
    let order_size = match input::order_size_usd(&form.order_size) {
        Ok(v) => v,
        Err(e) => return fail(e).await,
    };
    let distance = match input::distance_cents(&form.distance_cents) {
        Ok(v) => v,
        Err(e) => return fail(e).await,
    };
    let min_depth = match input::depth_usd(&form.min_depth_usd) {
        Ok(v) => v,
        Err(e) => return fail(e).await,
    };
    let max_volatility = match input::volatility_cents(&form.max_volatility_cents) {
        Ok(v) => v,
        Err(e) => return fail(e).await,
    };
    let expires_at = match form.expires_in.trim() {
        "" | "keep" => None,
        other => match input::expiry_choice(other, &form.expires_custom, &form.expires_custom_unit) {
            Ok(t) => Some(t),
            Err(e) => return fail(e).await,
        },
    };

    let leg = {
        let s = state.engine.read().await;
        match s.configs.iter().find(|c| c.id == id) {
            Some(c) => match c.describe_problem() {
                // No token to look up a best bid for, and Edit can't set one.
                Some(problem) if c.token_id.is_empty() => {
                    drop(s);
                    return fail(problem).await;
                }
                _ => c.clone(),
            },
            None => return fail("This market leg no longer exists.".into()).await,
        }
    };
    // Only a changed distance: a leg saved off its tick (before this check, or
    // when the market's tick grew) still saves its other edits.
    if leg.distance != distance {
        if let Err(e) = input::on_tick(distance, leg.tick_size, "Distance") {
            return fail(e).await;
        }
    }
    // Only size and distance change the order's shares.
    if leg.order_size != order_size || leg.distance != distance {
        if let Err(e) = check_min_order(&state, &MarketConfig { order_size, distance, ..leg.clone() }).await {
            return fail(e).await;
        }
    }
    // A new auto-pause threshold is measured from today's best bid, as is one
    // that has no benchmark to measure from (a leg loaded paused for it).
    let needs_benchmark =
        max_volatility.is_some() && (max_volatility != leg.max_volatility || leg.benchmark_bid.is_none());
    let new_benchmark = if needs_benchmark {
        match best_bid_now(&state, &leg.token_id).await {
            Some(bb) => Some(bb),
            None => {
                return fail("Could not read the current best bid for the auto-pause benchmark — try again.".into())
                    .await
            }
        }
    } else {
        None
    };

    let values = EditValues { order_size, distance, min_depth, max_volatility, expires_at, new_benchmark };
    let choice = zone_choice(form.zone_shown, form.zone_on, form.zone_revision);
    if let Err(e) = edit_leg(&state, &state.engine_handle, &id, &leg, &values, choice).await {
        return fail(e).await;
    }

    let mut resp = Html(String::new()).into_response();
    resp.headers_mut().insert("HX-Trigger", axum::http::HeaderValue::from_static(r#"{"pf-saved":"Changes saved"}"#));
    resp
}

/// The commit of an Edit of leg `id`, read as `leg` ([`begin_edit`], then
/// its reward-zone `choice`), then the cancel of the order it claimed, with
/// the executor and alerter found through `engine`, so tests can stand in
/// for Polymarket. A live order's cancel goes out while markets.json is
/// written ([`spawn_save`]), under the lock its order was claimed under, so
/// the leg can't place on the new values until they are saved; a failed save
/// leaves it paused. `Err` is what to tell the owner.
async fn edit_leg<E: EngineApi>(
    state: &WebState,
    engine: &E,
    id: &str,
    leg: &MarketConfig,
    values: &EditValues,
    choice: ZoneChoice,
) -> Result<(), String> {
    let mut s = Arc::clone(&state.engine).write_owned().await;
    match begin_edit(&mut s, id, leg, values)? {
        EditCommit::Saved(claimed) => {
            let zone = save_zone_choice(&mut s, &leg.condition_id, choice, &state.zone_revision);
            drop(s);
            let zone = notify_zone_save(state, zone);
            if let Some(order_id) = &claimed {
                cancel_claimed(state, engine, id, order_id).await;
            }
            if claimed.is_some() || !matches!(zone, Ok(true)) {
                state.quote_nudge.notify_one();
            }
            zone.map(|_| ())
        }
        EditCommit::Unsaved(order_id) => {
            // Saved under the lock the order was claimed under, held until the
            // outcome is known: its cancel, once confirmed, frees the leg only
            // then, so it never places on values that weren't saved. The
            // switch only once markets.json is saved, as when an Edit saves
            // first: a failed save leaves it as it was. Woken by the save's
            // task, with the quoter (as `notify_zone_save` does), so a closed
            // tab doesn't keep it from taking effect.
            let (held, cid, revision) = (id.to_string(), leg.condition_id.clone(), Arc::clone(&state.zone_revision));
            let nudge = Arc::clone(&state.quote_nudge);
            let saved = spawn_save(std::future::ready(s), move |s, saved| {
                if let Err(e) = saved {
                    // No undo: the order was cancelled for the new values. They
                    // stay in memory with the leg paused, as a Pause whose save
                    // failed, and the next save of markets.json writes both.
                    if let Some(c) = s.configs.iter_mut().find(|c| c.id == held) {
                        c.paused = true;
                    }
                    return Err(e);
                }
                let zone = save_zone_choice(s, &cid, choice, &revision);
                if let Ok(Some(wake)) = &zone {
                    wake.notify_one();
                    nudge.notify_one();
                }
                Ok(zone)
            });
            let settled = cancel_claimed(state, engine, id, &order_id).await;
            match saved.await {
                Ok(zone) => {
                    // Re-quote with the new values, now that the old order is settled.
                    state.quote_nudge.notify_one();
                    zone.map(|_| ())
                }
                Err(e) => {
                    tracing::error!("Failed to save markets.json after an Edit of {id}: {e}");
                    let filled = usize::from(settled == Settled::Filled);
                    let ids = [id.to_string()];
                    let told = paused_unsaved(&*state.engine.read().await, &ids, std::iter::once(id), filled);
                    Err(format!("Failed to save markets.json: {e}. {told}"))
                }
            }
        }
    }
}

/// How an Edit's commit under the lock ([`begin_edit`]) left its leg.
#[derive(Debug)]
enum EditCommit {
    /// Saved, as [`commit_edit`] does; `Some` is a live order claimed once saved.
    Saved(Option<String>),
    /// A new size or distance applied, and the leg's live order claimed for
    /// cancelling, not saved yet: the caller sends the cancel, then saves.
    Unsaved(String),
}

/// [`commit_edit`], except for a new size or distance on a leg holding a live
/// order: that order is claimed for cancelling under the lock and nothing is
/// saved yet, so its cancel can go out before markets.json is written
/// ([`edit_leg`]). Any other Edit saves first and is undone if that fails.
fn begin_edit(s: &mut AppState, id: &str, snapshot: &MarketConfig, v: &EditValues) -> Result<EditCommit, String> {
    let live = matches!(s.order_status.get(id), Some(OrderStatus::Live { .. }));
    let requotes =
        s.configs.iter().find(|c| c.id == id).is_some_and(|c| c.order_size != v.order_size || c.distance != v.distance);
    if !(live && requotes) {
        return commit_edit(s, id, snapshot, v).map(EditCommit::Saved);
    }
    let old = apply_edit(s, id, snapshot, v)?;
    match crate::engine::placer::settle_unplaced(s, id) {
        Some(order_id) => Ok(EditCommit::Unsaved(order_id)),
        None => save_edit(s, id, old).map(EditCommit::Saved),
    }
}

/// What an Edit saves: the form's values, and the best bid it sampled for the
/// auto-pause benchmark, if any.
struct EditValues {
    order_size: Decimal,
    distance: Decimal,
    min_depth: Decimal,
    max_volatility: Option<Decimal>,
    expires_at: Option<chrono::DateTime<Utc>>,
    new_benchmark: Option<Decimal>,
}

const EDIT_STALE: &str = "This leg changed while you were editing — reload and try again.";

/// The commit of an Edit, under the engine's write lock: apply `v` to leg `id`,
/// validate and save, or change nothing and say why. `snapshot` is the leg as
/// the Edit read it before the lock. When the order's size or distance
/// changed, the leg's order is settled under the same lock
/// (`placer::settle_unplaced`), so no placement with the old values passes
/// its last check before sending once the new ones are saved; one already
/// past that check has its order cancelled when it lands. `Some` is a live
/// order it claimed for cancelling.
fn commit_edit(s: &mut AppState, id: &str, snapshot: &MarketConfig, v: &EditValues) -> Result<Option<String>, String> {
    let old = apply_edit(s, id, snapshot, v)?;
    save_edit(s, id, old)
}

/// Apply `v` to leg `id` as [`commit_edit`] does, unsaved, or change nothing
/// and say why. Returns the leg as it was.
fn apply_edit(s: &mut AppState, id: &str, snapshot: &MarketConfig, v: &EditValues) -> Result<MarketConfig, String> {
    let Some(cfg) = s.configs.iter_mut().find(|c| c.id == id) else {
        return Err("This market leg no longer exists.".into());
    };
    // A best bid sampled only because the kept limit had no benchmark (a
    // repair) belongs to the leg as it was read. If another tab has since
    // changed the limit or set a benchmark, saving would undo that change.
    let repair = v.new_benchmark.is_some() && v.max_volatility == snapshot.max_volatility;
    if repair && (cfg.max_volatility != snapshot.max_volatility || cfg.benchmark_bid != snapshot.benchmark_bid) {
        return Err(EDIT_STALE.into());
    }
    let old = cfg.clone();
    cfg.order_size = v.order_size;
    cfg.distance = v.distance;
    cfg.min_depth_between = v.min_depth;
    cfg.max_volatility = v.max_volatility;
    if let Some(bb) = v.new_benchmark {
        cfg.benchmark_bid = Some(bb);
    }
    if let Some(t) = v.expires_at {
        cfg.expires_at = t;
    }
    if let Err(e) = cfg.validate() {
        *cfg = old;
        return Err(e);
    }
    Ok(old)
}

/// Save the Edit [`apply_edit`] made to leg `id`, which was `old`; undone if
/// the save fails.
fn save_edit(s: &mut AppState, id: &str, old: MarketConfig) -> Result<Option<String>, String> {
    let quote_changed = s
        .configs
        .iter()
        .find(|c| c.id == id)
        .is_some_and(|c| c.order_size != old.order_size || c.distance != old.distance);
    if let Err(e) = save_configs(s) {
        if let Some(cfg) = s.configs.iter_mut().find(|c| c.id == id) {
            *cfg = old;
        }
        return Err(format!("Failed to save markets.json: {e}"));
    }
    // Size or distance changed: settle whatever the leg holds once saved — a
    // live order, or one still being placed with the old settings.
    Ok(if quote_changed { crate::engine::placer::settle_unplaced(s, id) } else { None })
}

// ── Remove / pause / resume ─────────────────────────────────────────────────

#[derive(Deserialize)]
pub struct MarketActionForm {
    csrf: String,
    /// Set by the market page's panel (its market's condition id): reply with
    /// that panel instead of the Markets table. Only picks what to render.
    #[serde(default)]
    view: String,
    /// The market page's slug, for the panel's Discord copy.
    #[serde(default)]
    slug: String,
}

/// The fragment a leg action answers with: the panel it was clicked in.
async fn reply(state: &WebState, session: &Session, form: &MarketActionForm, flash: Option<String>) -> Response {
    if form.view.is_empty() {
        render_markets_table(state, session, flash).await
    } else {
        render_position(state, session, &form.view, &form.slug, flash, None).await
    }
}

/// Cancel `order_id`, which leg `id` holds as `Cancelling` (claimed by
/// `placer::settle_unplaced`), with the running engine's executor and
/// alerter found through `engine` ([`settle_claimed`]), and what came of it.
/// Nothing is sent while the engine isn't running: unconfirmed.
async fn cancel_claimed<E: EngineApi>(state: &WebState, engine: &E, id: &str, order_id: &str) -> Settled {
    let Some((executor, alerter)) = engine.running().await else {
        return Settled::Unconfirmed;
    };
    settle_claimed(&state.engine, (&*executor, &*alerter), id, order_id).await
}

/// What came of a claimed order's cancel ([`settle_claimed`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Settled {
    /// Confirmed off the book.
    Gone,
    /// It had filled: the leg was stopped for the fill, and the owner told.
    Filled,
    /// Not confirmed (still open, no answer, or no engine to cancel with):
    /// the leg stays `Cancelling` for the engine's timer to retry.
    Unconfirmed,
}

/// The cancel of a claimed order (see [`cancel_claimed`]), against any
/// [`OrderApi`] so tests can stand in for Polymarket: the leg returns to Idle
/// once its order is confirmed off the book, if it still holds that cancel.
/// Unconfirmed cancels stay `Cancelling`; the engine's 30s timer retries them
/// (`placer::confirm_stuck_cancel`). An order found filled stops the leg
/// instead (`placer::pause_for_fill`): paused and saved, an Edit's new values
/// kept, and the owner told.
async fn settle_claimed<A: OrderApi>(
    engine: &RwLock<AppState>,
    (api, alerter): (&A, &Alerter),
    id: &str,
    order_id: &str,
) -> Settled {
    match api.cancel_verified(order_id).await {
        Ok(Fate::Gone) => {
            let mut s = engine.write().await;
            if matches!(s.order_status.get(id), Some(OrderStatus::Cancelling { order_id: oid, .. }) if *oid == order_id)
            {
                s.order_status.insert(id.to_string(), OrderStatus::Idle);
            }
            Settled::Gone
        }
        Ok(Fate::Filled) => {
            crate::engine::placer::pause_for_fill(engine, alerter, id, order_id).await;
            Settled::Filled
        }
        Ok(Fate::Open) | Err(_) => Settled::Unconfirmed,
    }
}

/// POST /markets/{id}/remove — cancels the leg's resting order, then removes it.
///
/// Order matters: the leg is paused first (the engine stops quoting it) and its
/// order claimed for cancelling, the order is cancelled and confirmed gone, and
/// only then is the leg removed, if it is still paused with no order. If the
/// cancel can't be confirmed the leg stays, paused and saved, so the order is
/// still tracked (the engine's timer retries the cancel, and the next start
/// cancels it) instead of being left on Polymarket with nothing watching it. A
/// leg resumed while its cancel ran is kept too, and so is the last leg on a
/// market waiting on an order check (`keep_for_order_check`).
pub async fn remove_market(
    State(state): State<WebState>,
    session: Session,
    Path(id): Path<String>,
    Form(form): Form<MarketActionForm>,
) -> Response {
    if !verify_csrf(&session, &form.csrf).await {
        return reply(&state, &session, &form, Some("Invalid session — reload the page.".into())).await;
    }
    if startup_check_pending(&state, &id).await {
        return reply(&state, &session, &form, Some(STARTUP_CHECK_PENDING.into())).await;
    }
    // Set once at boot and never cleared, so one read serves the whole remove.
    let (handle, alerter) = (state.engine_handle.get().await, state.engine_handle.alerter().await);
    let api = handle.as_ref().zip(alerter.as_deref()).map(|((executor, _), alerter)| (executor.as_ref(), alerter));
    let (unsubscribe, flash) = match remove_leg(&state.engine, api, &id, &state.zone_revision, &state.notify).await {
        Removal::Missing => return reply(&state, &session, &form, None).await,
        Removal::Kept(flash) => return reply(&state, &session, &form, Some(flash)).await,
        Removal::Removed { unsubscribe } => (unsubscribe, None),
        Removal::RemovedWithWarning { unsubscribe, flash } => (unsubscribe, Some(flash)),
    };
    if !unsubscribe.is_empty() {
        if let Some((_, ws_cmd_tx)) = &handle {
            let _ = ws_cmd_tx.send(WsCommand::Unsubscribe(unsubscribe)).await;
        }
    }
    reply(&state, &session, &form, flash).await
}

/// Why a remove waits ([`startup_check_pending`]).
const STARTUP_CHECK_PENDING: &str =
    "The engine is still checking for orders left from its last run — try again in a moment.";

/// Whether removing leg `id` must wait: a wallet is saved but this run's
/// startup check for orders left by the last run hasn't succeeded yet. Until
/// it has, a leg reads Idle only because nothing was checked, and the check
/// lists open orders only on the tokens the legs farm: removing one could hide
/// an order the last run left. Every such leg waits, not just the last on its
/// token: this check isn't atomic with the delete, so two removes at once
/// could each see the other's leg. It needn't be for the phase: Running is
/// never left once reached. A leg whose token the check can't list waits for
/// nothing: it can't hold an order, and an unparseable one makes every start
/// fail, so Remove is the way out. With no wallet saved there is no account to
/// check.
async fn startup_check_pending(state: &WebState, id: &str) -> bool {
    let (running, listed) = {
        let s = state.engine.read().await;
        let listed = s.configs.iter().any(|c| c.id == id && startup_check_lists(&c.token_id));
        (s.engine_phase == EnginePhase::Running, listed)
    };
    !running && listed && state.store.has_wallet()
}

/// Whether the startup check lists open orders on `token_id`: it leaves out
/// an empty id (`AppState::farmed_tokens`) and parses the rest as the order
/// library's token number (`Executor::fetch_open_order_ids`), failing on any
/// it can't.
fn startup_check_lists(token_id: &str) -> bool {
    !token_id.is_empty() && token_id.parse::<alloy::primitives::U256>().is_ok()
}

/// What a remove came to.
#[derive(Debug)]
enum Removal {
    /// No such leg: it was already gone.
    Missing,
    /// Removed. `unsubscribe` lists its tokens that no other leg farms.
    Removed { unsubscribe: Vec<String> },
    /// The leg is gone, but forgetting its reward-zone switch or Discord
    /// alerts failed.
    RemovedWithWarning { unsubscribe: Vec<String>, flash: String },
    /// Kept; the flash says why.
    Kept(String),
}

/// The remove itself (see [`remove_market`]), against any [`OrderApi`] so
/// tests can stand in for Polymarket. `api` is `None` while the engine isn't
/// running; with it comes the engine's alerter.
async fn remove_leg<A: OrderApi>(
    engine: &RwLock<AppState>,
    api: Option<(&A, &Alerter)>,
    id: &str,
    revision: &AtomicU64,
    notify: &Notifications,
) -> Removal {
    // 1. Pause in memory and take the leg's order, if any.
    let order_id = {
        let mut s = engine.write().await;
        if !s.configs.iter().any(|c| c.id == id) {
            return Removal::Missing;
        }
        for c in s.configs.iter_mut().filter(|c| c.id == id) {
            c.paused = true;
        }
        // A placement in flight is called off: not sent if that comes before
        // its last check before sending; past that check, its order is
        // cancelled when it comes back (see run_place). Its BUY may be on its
        // way, so deleted now, that order would have nothing tracking it: kept,
        // paused and saved here, under this lock, whatever happens to the
        // order next.
        if matches!(s.order_status.get(id), Some(OrderStatus::Placing { .. })) {
            crate::engine::placer::settle_unplaced(&mut s, id);
            let label = s.configs.iter().find(|c| c.id == id).map(|c| c.label.clone()).unwrap_or_default();
            return Removal::Kept(match save_configs(&mut s) {
                Ok(()) => format!(
                    "{label} had an order on its way to Polymarket, so it was kept, paused: that order is \
                     cancelled when it lands. Remove it again in a moment."
                ),
                Err(e) => {
                    format!("{label} had an order on its way to Polymarket, so it was kept, but saving failed: {e}")
                }
            });
        }
        match (s.order_status.get(id), api) {
            // Already being cancelled (say, by a pause whose cancel is unconfirmed).
            (Some(OrderStatus::Cancelling { order_id, .. }), _) => Some(order_id.clone()),
            // Nothing to cancel it with, and no engine to place beside it: left
            // Live for step 2 to report.
            (Some(OrderStatus::Live { order_id, .. }), None) => Some(order_id.clone()),
            // Claimed the way pause and edit do: a live order becomes Cancelling,
            // which stops the engine placing for this leg even if it is resumed
            // meanwhile.
            _ => crate::engine::placer::settle_unplaced(&mut s, id),
        }
    };

    // 2. Cancel it and confirm it is off the book.
    let mut filled = false;
    if let Some(order_id) = &order_id {
        let confirmed = match api {
            Some((api, _)) => api.cancel_verified(order_id).await,
            None => Err(eyre::eyre!("the engine is not running")),
        };
        filled = matches!(confirmed, Ok(Fate::Filled));
        let off_book = |fate| if fate == Fate::Open { Err(eyre::eyre!("it is still live")) } else { Ok(()) };
        if let Err(why) = confirmed.and_then(off_book) {
            tracing::warn!("Remove {id}: could not confirm cancel of {order_id}: {why}");
            let why = readable_error(&why.to_string());
            let flash = match persist_configs(engine).await {
                Ok(()) => format!(
                    "Couldn't cancel its order on Polymarket ({why}). The market is paused and kept so the order stays \
                     tracked — try removing it again."
                ),
                Err(e) => format!("Couldn't cancel its order on Polymarket ({why}), and saving failed: {e}"),
            };
            return Removal::Kept(flash);
        }
    }

    // 3. Remove the leg, if it is still paused with no order. A fill the
    //    cancel found changes nothing about that: a deleted leg can't buy, so
    //    the fill is only reported; a leg kept (resumed meanwhile, or held for
    //    an order check) is stopped for it like any fill.
    let removal = {
        let mut s = engine.write().await;
        // Taken before the leg goes: a fill found by the cancel is told with it.
        let leg = s.configs.iter().find(|c| c.id == id).map(crate::engine::alerts::LegAlert::from);
        let zones = s.zone_fallback.len();
        let removal = finish_remove(&mut s, id, order_id.as_deref());
        if zones != s.zone_fallback.len() {
            revision.fetch_add(1, Relaxed);
        }
        let market = leg.as_ref().and_then(|leg| leg.market.clone());
        let fill = match (order_id.as_deref().filter(|_| filled), &removal, leg) {
            (Some(order_id), Removal::Removed { .. } | Removal::RemovedWithWarning { .. }, Some(leg)) => {
                crate::engine::placer::removed_leg_fill(&mut s, leg, order_id)
            }
            (Some(order_id), ..) => crate::engine::placer::stop_for_fill(&mut s, id, order_id),
            (None, ..) => None,
        };
        match (fill, market) {
            // The fill is reported after the lock is released (it writes the
            // local alert log), and the market's alerts are forgotten only
            // after that, so its Fills alert still sends it to Discord.
            (Some(stop), market) => (removal, Some(stop), market),
            // Under the lock: a Start farming the market again can't save its
            // alerts until this is done.
            (None, Some(market)) => (forget_alerts(&s, notify, &market, removal).await, None, None),
            (None, None) => (removal, None, None),
        }
    };
    let (removal, fill, market) = removal;
    let Some(stop) = fill else { return removal };
    if let (Some((_, alerter)), Some(order_id)) = (api, order_id.as_deref()) {
        crate::engine::placer::report_fill(alerter, order_id, stop);
    }
    match market {
        // A short read lock: the market may have been farmed again meanwhile.
        Some(market) if !engine.read().await.configs.iter().any(|c| c.condition_id.eq_ignore_ascii_case(&market)) => {
            forget_entry(notify, &market, removal).await
        }
        _ => removal,
    }
}

/// The last step of a remove, under the engine's write lock, once the leg's
/// order (`order_id`, if it held one) is confirmed off the book: free the leg
/// of that order, then delete it if it is still paused with no order.
fn finish_remove(s: &mut AppState, id: &str, order_id: Option<&str>) -> Removal {
    if let Some(order_id) = order_id {
        // Only if the leg still holds that cancel: the state may have moved on
        // while it ran, and a newer order must not be overwritten.
        crate::engine::placer::free_if_cancelling(s, id, order_id);
    }
    let Some(leg) = s.configs.iter().find(|c| c.id == id) else {
        return Removal::Missing;
    };
    // Resumed in another tab while the cancel ran: the engine may be quoting
    // it again, and deleting it would leave that order on Polymarket untracked.
    if !leg.paused || !matches!(s.order_status.get(id), None | Some(OrderStatus::Idle)) {
        return Removal::Kept(format!(
            "{} was resumed while it was being removed, so it was kept. Remove it again.",
            leg.label
        ));
    }
    // Here, after the leg's own order is cancelled and under the lock that
    // deletes it: the market's other legs may have been removed while that
    // cancel ran.
    if let Some(kept) = keep_for_order_check(s, id) {
        return kept;
    }
    let removed: Vec<_> = s.configs.iter().filter(|c| c.id == id).cloned().collect();
    s.configs.retain(|c| c.id != id);
    s.order_status.remove(id);
    s.place_failures.remove(id);
    s.place_retry_at.remove(id);
    s.place_attempt.remove(id);
    s.cancel_failures.remove(id);
    let unsubscribe: Vec<String> = removed
        .iter()
        .map(|c| c.token_id.clone())
        .filter(|tid| !s.configs.iter().any(|c| &c.token_id == tid))
        .collect();
    if let Err(e) = save_configs(s) {
        // Keep it (paused, no order) rather than lose it from the file.
        for c in &removed {
            s.order_status.insert(c.id.clone(), OrderStatus::Idle);
        }
        s.configs.extend(removed);
        tracing::error!("Failed to save markets.json after remove: {}", e);
        return Removal::Kept(format!("Its order was cancelled, but saving failed: {e}"));
    }
    s.fill_pause_unsaved.remove(id);
    if let Some(e) = removed.iter().find_map(|c| zone_data::prune_zone_if_no_legs(s, &c.condition_id).err()) {
        let flash = format!("Leg removed, but forgetting its reward-zone switch in zone.json failed: {e}");
        return Removal::RemovedWithWarning { unsubscribe, flash };
    }
    Removal::Removed { unsubscribe }
}

/// Once a remove took the last leg on market `cid`, delete its Discord alerts
/// from notify.json, as its zone switch is forgotten. A failure only adds to
/// the flash.
async fn forget_alerts(s: &AppState, notify: &Notifications, cid: &str, removal: Removal) -> Removal {
    if s.configs.iter().any(|c| c.condition_id.eq_ignore_ascii_case(cid)) {
        return removal;
    }
    forget_entry(notify, cid, removal).await
}

/// Delete market `cid`'s alerts after its last leg went (`removal`), adding a
/// warning to it if notify.json can't be written.
async fn forget_entry(notify: &Notifications, cid: &str, removal: Removal) -> Removal {
    let removed = matches!(removal, Removal::Removed { .. } | Removal::RemovedWithWarning { .. });
    if !removed {
        return removal;
    }
    // Most markets have no alerts saved: nothing to write, and (when called
    // under the engine lock) no wait on another notify save.
    if notify.unreadable().is_none() && !notify.settings().markets.contains_key(&cid.to_lowercase()) {
        return removal;
    }
    let key = cid.to_owned();
    let Err(e) = notify.update(move |n| n.put_market(&key, MarketToggles::default())).await else { return removal };
    let warning = format!("Leg removed, but forgetting its Discord alerts in notify.json failed: {e}");
    match removal {
        Removal::Removed { unsubscribe } => Removal::RemovedWithWarning { unsubscribe, flash: warning },
        Removal::RemovedWithWarning { unsubscribe, flash } => {
            Removal::RemovedWithWarning { unsubscribe, flash: format!("{flash} {warning}") }
        }
        other => other,
    }
}

/// Keeps leg `id` (already paused in memory), saved, when it is the last leg
/// on a market waiting on an order check: a placement there came back
/// unclear, so an order nobody tracks may rest there until the check finds
/// and cancels it (`AppState::reconcile_tokens`). Deleted, the leg would take
/// the market out of every later check (timer, shutdown, next start), and
/// the mark with it. A leg with another on its market can go: the market
/// stays checked. `None` when the leg may be removed.
fn keep_for_order_check(s: &mut AppState, id: &str) -> Option<Removal> {
    let leg = s.configs.iter().find(|c| c.id == id)?;
    let token = &leg.token_id;
    if !s.reconcile_tokens.contains(token) || s.configs.iter().any(|c| c.id != id && &c.token_id == token) {
        return None;
    }
    let label = leg.label.clone();
    Some(Removal::Kept(match save_configs(s) {
        Ok(()) => format!(
            "{label}'s market is waiting on an order check (a placement's answer was unclear), so it was kept, \
             paused, until the check is done. Remove it again in a moment."
        ),
        Err(e) => format!("{label}'s market is waiting on an order check, so it was kept, but saving failed: {e}"),
    }))
}

/// Write the current market list to markets.json.
async fn persist_configs(engine: &RwLock<AppState>) -> Result<(), String> {
    save_configs(&mut *engine.write().await).map_err(|e| e.to_string())
}

/// Write the market list to markets.json, from the state itself: `&mut` means
/// the caller holds the engine's write lock, as the engine's own saves do. So
/// no change can land between taking this list and writing it, and an older
/// list is never written over a newer one. The file is small and rarely saved.
fn save_configs(s: &mut AppState) -> eyre::Result<()> {
    (s.markets_writer)(&s.markets_file, &s.configs)
}

/// Save markets.json ([`save_configs`]) in a task of its own, started now,
/// under the engine's write lock `lock` takes (or already holds), then run
/// `then` with the outcome under that same lock. For a change already in
/// effect (a Pause, or an Edit, whose order is claimed): the request may
/// wait for the result, but a request dropped meanwhile (the tab closed)
/// can't drop the save. The write runs on a blocking thread holding the
/// engine's write lock, as ever, so a cancel sent meanwhile goes out while
/// the disk is written, as for the engine's own pauses (`placer::auto_pause`).
fn spawn_save<T: Send + 'static>(
    lock: impl Future<Output = OwnedRwLockWriteGuard<AppState>> + Send + 'static,
    then: impl FnOnce(&mut AppState, eyre::Result<()>) -> eyre::Result<T> + Send + 'static,
) -> impl Future<Output = eyre::Result<T>> {
    let task = tokio::spawn(async move {
        let mut s = lock.await;
        tokio::task::spawn_blocking(move || {
            let saved = save_configs(&mut s);
            then(&mut s, saved)
        })
        .await
        .unwrap_or_else(|e| Err(eyre::eyre!("the save did not finish: {e}")))
    });
    async move { task.await.unwrap_or_else(|e| Err(eyre::eyre!("the save did not finish: {e}"))) }
}

/// The engine's (WS-fed) best bid for `token`, else a fresh REST read.
async fn best_bid_now(state: &WebState, token: &str) -> Option<Decimal> {
    let engine_bb = state.engine.read().await.books.get(token).and_then(|b| b.best_bid);
    if engine_bb.is_some() {
        return engine_bb;
    }
    match tokio::time::timeout(NETWORK_TIMEOUT, market_data::fetch_book(token)).await {
        Ok(Ok(b)) => b.best_bid,
        _ => None,
    }
}

/// Whether `cfg` (a leg with its edited size and distance) meets Polymarket's
/// minimum order where it would rest now, below the engine's live best bid.
/// Without a live book there is no price to check at, so the edit is refused.
/// A running (or starting) engine subscribes every configured leg, paused ones
/// too, so its missing book is still loading; with no engine, none will load.
async fn check_min_order(state: &WebState, cfg: &MarketConfig) -> Result<(), String> {
    let (phase, best_bid) = {
        let s = state.engine.read().await;
        (s.engine_phase.clone(), s.books.get(&cfg.token_id).and_then(|b| b.best_bid))
    };
    let Some(best_bid) = best_bid else {
        return Err(match phase {
            EnginePhase::Running | EnginePhase::Starting => {
                "The order book for this market isn't loaded yet — try again in a few seconds."
            }
            EnginePhase::AwaitingWallet | EnginePhase::Error => {
                "The engine isn't running, so there's no live order book to check the size against — start the \
                 engine (Settings), then edit."
            }
        }
        .into());
    };
    let min_shares = min_order_size(state, &cfg.token_id).await?;
    match min_order_shortfall(cfg, best_bid, min_shares) {
        Some((needed_usd, reason)) => Err(format!("{reason} Enter at least ${needed_usd:.2}.")),
        None => Ok(()),
    }
}

/// Polymarket's minimum order (shares) for `token`: cached (Start fills it from
/// its REST book), else read from the REST book. A failed read is an error, never
/// "no minimum".
async fn min_order_size(state: &WebState, token: &str) -> Result<Decimal, String> {
    state
        .caches
        .min_order_size
        .get_or_fetch(token, || async {
            match tokio::time::timeout(NETWORK_TIMEOUT, market_data::fetch_book(token)).await {
                Ok(Ok(book)) => Ok(book.min_order_size),
                _ => Err("Couldn't check Polymarket's minimum order size — try again.".to_string()),
            }
        })
        .await
}

/// The best bid a resumed leg's auto-pause limit restarts from: `None` when
/// the leg isn't paused or has no limit (nothing to restart).
async fn restart_price(state: &WebState, id: &str) -> Result<Option<Decimal>, String> {
    let leg = {
        let s = state.engine.read().await;
        s.configs.iter().find(|c| c.id == id).map(|c| (c.paused, c.max_volatility.is_some(), c.token_id.clone()))
    };
    match leg {
        Some((true, true, token)) => match best_bid_now(state, &token).await {
            Some(bb) => Ok(Some(bb)),
            None => Err("Couldn't read the current best bid, so auto-pause can't restart. Try again, or turn \
                         auto-pause off in Edit."
                .into()),
        },
        _ => Ok(None),
    }
}

/// Pause/resume legs as one step (`pausing` picks the direction): every leg
/// changes under one lock and one save, or none does. Each leg is an
/// `(id, restart_from)`: resuming a paused leg with an auto-pause limit
/// restarts that limit from `restart_from` (the current best bid; see
/// `restart_price`), whether it was auto-paused or paused by hand. Without
/// this, a leg auto-paused after a move would stay over its limit and never
/// quote again. Pausing claims every leg's order for cancelling under the same
/// lock, so no leg is still quoting while another's cancel waits on Polymarket.
async fn set_paused(state: &WebState, legs: &[(String, Option<Decimal>)], pausing: bool) -> Result<PausedLegs, String> {
    let toggle = if pausing { Toggle::Pause } else { Toggle::Resume };
    set_paused_with(state, &state.engine_handle, legs, toggle).await
}

/// Where a claimed order's cancel finds the running engine's executor and
/// alerter: the web's [`EngineHandle`], or a stand-in in tests. Read only
/// once the orders are claimed and the engine's lock is released: the
/// handle is set at startup, and an order the engine placed as it came up,
/// then claimed, must be cancelled with it, not left to the timer.
trait EngineApi {
    type Api: OrderApi;
    /// The executor and alerter, or `None` while the engine isn't running.
    fn running(&self) -> impl Future<Output = Option<(Arc<Self::Api>, Arc<Alerter>)>> + Send;
}

impl EngineApi for EngineHandle {
    type Api = Executor;
    async fn running(&self) -> Option<(Arc<Executor>, Arc<Alerter>)> {
        let (handle, alerter) = (self.get().await, self.alerter().await);
        handle.zip(alerter).map(|((executor, _), alerter)| (executor, alerter))
    }
}

/// Which way a [`set_paused_with`] turns the legs it is given.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Toggle {
    /// Pause each, claiming its order for cancelling.
    Pause,
    /// Resume each, as a fresh start (a row's or a market's Resume).
    Resume,
    /// Resume each still paused, and leave one found running alone, its
    /// back-off included (a bulk Resume: another tab may have resumed it).
    ResumePaused,
}

/// What a [`set_paused`] changed: its legs, by id (a leg gone meanwhile is
/// left out), and what came of each order a pause claimed.
#[derive(Debug, Default)]
struct PausedLegs {
    ids: Vec<String>,
    cancels: Vec<Settled>,
    /// A pause's save error ("Failed to save: …"): the legs are paused in
    /// memory only, their orders claimed all the same.
    unsaved: Option<String>,
}

/// [`set_paused`] with the engine's executor and alerter found through
/// `engine`, so tests can stand in for Polymarket. A claimed order stays
/// `Cancelling`, unconfirmed, while the engine isn't running.
async fn set_paused_with<E: EngineApi>(
    state: &WebState,
    engine: &E,
    legs: &[(String, Option<Decimal>)],
    toggle: Toggle,
) -> Result<PausedLegs, String> {
    let pausing = toggle == Toggle::Pause;
    let (ids, orders_to_cancel) = {
        let mut s = state.engine.write().await;
        // Per leg changed: its id, its old (paused, benchmark), and whether the benchmark was restarted.
        let mut changed = Vec::with_capacity(legs.len());
        for (id, restart_from) in legs {
            let Some(c) = s.configs.iter_mut().find(|c| c.id == *id) else {
                continue; // already gone
            };
            if toggle == Toggle::ResumePaused && !c.paused {
                continue;
            }
            let old = (c.paused, c.benchmark_bid);
            // Only a leg still paused with a limit now: a concurrent resume or edit may have got here first.
            let restarted = restart_from.filter(|_| !pausing && c.paused && c.max_volatility.is_some());
            if let Some(bb) = restarted {
                c.benchmark_bid = Some(bb);
            }
            c.paused = pausing;
            changed.push((id.as_str(), old, restarted.is_some()));
        }
        if changed.is_empty() {
            return Ok(PausedLegs::default());
        }
        // Pausing settles whatever each leg holds before it is saved (below),
        // so its cancels go out first: a live order is claimed for cancelling,
        // a placement still in flight is called off.
        let mut orders = Vec::new();
        if pausing {
            for (id, ..) in &changed {
                if let Some(order_id) = crate::engine::placer::settle_unplaced(&mut s, id) {
                    orders.push((id.to_string(), order_id));
                }
            }
        } else {
            if let Err(e) = save_configs(&mut s) {
                // Undo what this call changed to the legs (still under the lock, so
                // nothing else has changed them since). Newest first: an id listed
                // twice recorded this call's own change the second time, so only
                // undoing in reverse ends on the leg's original values.
                for (id, old, restarted) in changed.iter().rev() {
                    if let Some(c) = s.configs.iter_mut().find(|c| c.id == *id) {
                        c.paused = old.0;
                        if *restarted {
                            c.benchmark_bid = old.1;
                        }
                    }
                }
                return Err(format!("Failed to save: {e}"));
            }
            for (id, ..) in &changed {
                // Only once saved: a failed save leaves the leg as it was, guards included.
                // A manual resume replaces the "No balance" pause and its retry clock.
                s.low_balance_paused.remove(*id);
                s.low_balance_since.remove(*id);
                // Resuming is a fresh start: no leftover retry delay or failure count,
                // nor the two-sided rule's back-off (engine::pairing).
                s.place_retry_at.remove(*id);
                s.place_failures.remove(*id);
                s.place_outage.remove(*id);
                s.pair_retry_at.remove(*id);
                s.pair_pulls.remove(*id);
                s.pair_alone_since.remove(*id);
                // Saved unpaused just now: a fill's unsaved pause is not retried.
                s.fill_pause_unsaved.remove(*id);
            }
        }
        (changed.iter().map(|(id, ..)| id.to_string()).collect::<Vec<_>>(), orders)
    };

    // The pause's save, started before anything is awaited (see spawn_save):
    // the pause is in effect, so a closed tab must not drop its save.
    let save = pausing.then(|| {
        let paused = ids.clone();
        spawn_save(Arc::clone(&state.engine).write_owned(), move |s, saved| {
            saved?;
            // A manual pause replaces the "No balance" pause and its retry
            // clock, once saved, of a leg still paused (not resumed since).
            for id in &paused {
                if s.configs.iter().any(|c| c.id == *id && c.paused) {
                    s.low_balance_paused.remove(id);
                    s.low_balance_since.remove(id);
                }
            }
            Ok(())
        })
    });

    // Read only now, with the orders claimed and the lock released (see EngineApi).
    let running = if orders_to_cancel.is_empty() { None } else { engine.running().await };
    let api = running.as_ref().map(|(executor, alerter)| (&**executor, &**alerter));
    let cancels = futures_util::future::join_all(orders_to_cancel.iter().map(|(id, order_id)| async move {
        match api {
            Some(api) => settle_claimed(&state.engine, api, id, order_id).await,
            None => Settled::Unconfirmed,
        }
    }))
    .await;
    // On resume, poke the quote loop so it re-quotes right away.
    if !pausing {
        state.quote_nudge.notify_one();
    }
    let unsaved = match save {
        Some(save) => save.await.err().map(|e| {
            // No undo: the orders are already being cancelled, and a leg
            // unpaused again would place right after. It stays paused in
            // memory, guards included, and the next save of markets.json
            // (every save writes every leg) writes its pause.
            tracing::error!("Failed to save markets.json after a pause: {e}");
            format!("Failed to save: {e}")
        }),
        None => None,
    };
    Ok(PausedLegs { ids, cancels, unsaved })
}

/// What a Pause (or a live Edit) whose save failed ([`PausedLegs::unsaved`])
/// tells the owner after the save error, read from `s` once its cancels are
/// settled: how many of the legs it `paused` still are, unsaved, and how many
/// were resumed (say, in another tab) or removed since; how many of the
/// `selected` legs hold an order still being cancelled; and `filled`, the
/// orders its cancels found filled.
fn paused_unsaved<'a>(
    s: &AppState,
    paused: &[String],
    selected: impl Iterator<Item = &'a str>,
    filled: usize,
) -> String {
    let still = paused.iter().filter(|id| s.configs.iter().any(|c| c.id == **id && c.paused)).count();
    let mut told = Vec::new();
    if still > 0 {
        told.push(format!(
            "{} paused now, but this wasn't saved: a restart uses the last saved settings.",
            count(still, "leg is", "legs are")
        ));
    }
    let since = paused.len() - still;
    if since > 0 {
        told.push(format!("{} resumed or removed since.", count(since, "leg was", "legs were")));
    }
    let cancelling = cancelling_among(s, selected);
    if cancelling > 0 {
        let cancels = count(cancelling, "cancel", "cancels");
        told.push(format!("{cancels} still being confirmed (retried automatically)."));
    }
    if filled > 0 {
        told.push(format!("{} had already filled.", count(filled, "order", "orders")));
    }
    told.join(" ")
}

async fn pause_resume(
    state: WebState,
    session: Session,
    ids: Vec<String>,
    form: &MarketActionForm,
    pausing: bool,
) -> Response {
    if !verify_csrf(&session, &form.csrf).await {
        return reply(&state, &session, form, Some("Invalid session — reload the page.".into())).await;
    }
    let legs = if pausing {
        ids.into_iter().map(|id| (id, None)).collect()
    } else {
        match resume_preflight(&state, ids).await {
            Ok(legs) => legs,
            Err(Unresumable::Invalid(problem)) => {
                return reply(&state, &session, form, Some(format!("Can't resume {problem}"))).await
            }
            Err(Unresumable::NoPrice { why, .. }) => return reply(&state, &session, form, Some(why)).await,
        }
    };
    let flash = match set_paused(&state, &legs, pausing).await {
        Err(refused) => Some(refused),
        Ok(PausedLegs { ids, cancels, unsaved: Some(e) }) => {
            let filled = cancels.iter().filter(|c| **c == Settled::Filled).count();
            let told = paused_unsaved(&*state.engine.read().await, &ids, ids.iter().map(String::as_str), filled);
            Some(format!("{e}. {told}"))
        }
        Ok(PausedLegs { unsaved: None, .. }) => None,
    };
    reply(&state, &session, form, flash).await
}

/// Why legs can't be resumed, found before anything changes ([`resume_preflight`]).
#[derive(Debug)]
enum Unresumable {
    /// A leg loaded paused for an invalid value, as
    /// `MarketConfig::describe_problem` tells it: "<label> (<side>): …".
    Invalid(String),
    /// Leg `id`'s auto-pause can't restart: its restart price couldn't be read.
    NoPrice { id: String, why: String },
}

/// Legs `ids` as a resume restarts them, each with its restart price (see
/// [`restart_price`]), read before anything changes. A leg loaded paused for
/// an invalid value stays paused until Edit fixes it: checked first, so no
/// best bid is looked up for a leg without a token. Every restart price is
/// read before any leg resumes, so a failed lookup resumes none of them (a
/// lone leg of a pair would only wait on the two-sided rule).
async fn resume_preflight(state: &WebState, ids: Vec<String>) -> Result<Vec<(String, Option<Decimal>)>, Unresumable> {
    if let Some(problem) = invalid_leg(state, &ids).await {
        return Err(Unresumable::Invalid(problem));
    }
    let mut legs = Vec::with_capacity(ids.len());
    for id in ids {
        match restart_price(state, &id).await {
            Ok(p) => legs.push((id, p)),
            Err(why) => return Err(Unresumable::NoPrice { id, why }),
        }
    }
    Ok(legs)
}

/// The first of `ids` whose values are invalid, described for the user.
async fn invalid_leg(state: &WebState, ids: &[String]) -> Option<String> {
    let s = state.engine.read().await;
    s.configs.iter().filter(|c| ids.contains(&c.id)).find_map(|c| c.describe_problem())
}

pub async fn pause_market(
    State(state): State<WebState>,
    session: Session,
    Path(id): Path<String>,
    Form(form): Form<MarketActionForm>,
) -> Response {
    pause_resume(state, session, vec![id], &form, true).await
}

pub async fn resume_market(
    State(state): State<WebState>,
    session: Session,
    Path(id): Path<String>,
    Form(form): Form<MarketActionForm>,
) -> Response {
    pause_resume(state, session, vec![id], &form, false).await
}

async fn group_ids(state: &WebState, cid: &str) -> Vec<String> {
    state.engine.read().await.configs.iter().filter(|c| c.condition_id == cid).map(|c| c.id.clone()).collect()
}

/// POST /markets/group/{cid}/pause — every leg of one market.
pub async fn pause_group(
    State(state): State<WebState>,
    session: Session,
    Path(cid): Path<String>,
    Form(form): Form<MarketActionForm>,
) -> Response {
    let ids = group_ids(&state, &cid).await;
    pause_resume(state, session, ids, &form, true).await
}

/// POST /markets/group/{cid}/resume
pub async fn resume_group(
    State(state): State<WebState>,
    session: Session,
    Path(cid): Path<String>,
    Form(form): Form<MarketActionForm>,
) -> Response {
    let ids = group_ids(&state, &cid).await;
    pause_resume(state, session, ids, &form, false).await
}

// ── Renew a leg ─────────────────────────────────────────────────────────────

/// What a Renew did with one leg ([`renew_expired`]).
#[derive(Debug, Clone, PartialEq, Eq)]
enum Renewal {
    /// It was due, and now expires at the new time. `paused`: it stays
    /// paused, and farms again only once resumed.
    Renewed { paused: bool },
    /// It wasn't due yet (say, renewed in another tab), or already ends at or
    /// after the new time: left as it was.
    NotExpired,
    /// No such leg (removed meanwhile).
    Gone,
    /// Its saved values don't pass an Edit's checks: left as it was, with why.
    Refused(String),
}

/// The expiry a Renew gives: the default from Settings > Defaults ("New
/// markets expire") counted from now, read as the Edit drawer reads its
/// Expires choice; "never" is its far-future "no expiry".
async fn renew_until(state: &WebState) -> Result<chrono::DateTime<Utc>, String> {
    let d = super::dashboard::saved_defaults(state).await?;
    input::expiry_choice(&d.expires, &d.custom(), &d.expires_custom_unit)
        .map_err(|e| format!("Your default expiry in Settings can't be used: {e}"))
}

/// Renew those of legs `ids` that expire by `due` (now: the expired ones;
/// later: also those about to), under the engine's write lock: each expires
/// at `until`, applied as an Edit of its expiry alone ([`apply_edit`], with
/// its checks), then one save of markets.json for all, undone if it fails. A
/// leg that ends at or after `until` keeps its own time: a Renew never
/// shortens a farm. Nothing else changes, paused included, and a live order
/// stays as it is. The engine farms an expired leg again on its next pass, as
/// after an Edit that moves the expiry forward. Each id with what came of it,
/// in order.
fn renew_expired(
    s: &mut AppState,
    ids: &[String],
    until: chrono::DateTime<Utc>,
    due: chrono::DateTime<Utc>,
) -> Result<Vec<(String, Renewal)>, String> {
    let mut outcomes = Vec::with_capacity(ids.len());
    let mut renewed = Vec::new();
    for id in ids {
        let Some(leg) = s.configs.iter().find(|c| c.id == *id).cloned() else {
            outcomes.push((id.clone(), Renewal::Gone));
            continue;
        };
        if leg.expires_at > due || leg.expires_at >= until {
            outcomes.push((id.clone(), Renewal::NotExpired));
            continue;
        }
        let values = EditValues {
            order_size: leg.order_size,
            distance: leg.distance,
            min_depth: leg.min_depth_between,
            max_volatility: leg.max_volatility,
            expires_at: Some(until),
            new_benchmark: None,
        };
        match apply_edit(s, id, &leg, &values) {
            Ok(old) => {
                renewed.push(old);
                outcomes.push((id.clone(), Renewal::Renewed { paused: leg.paused }));
            }
            Err(why) => outcomes.push((id.clone(), Renewal::Refused(why))),
        }
    }
    if renewed.is_empty() {
        return Ok(outcomes);
    }
    if let Err(e) = save_configs(s) {
        for old in renewed.into_iter().rev() {
            if let Some(c) = s.configs.iter_mut().find(|c| c.id == old.id) {
                *c = old;
            }
        }
        return Err(format!("Failed to save markets.json: {e}"));
    }
    Ok(outcomes)
}

/// POST /markets/{id}/renew — an expired leg's Renew on Farms: it expires
/// the default from now ([`renew_until`]) and farms again. A leg that hasn't
/// expired is left as it is, and the toast says so.
pub async fn renew_market(
    State(state): State<WebState>,
    session: Session,
    Path(id): Path<String>,
    Form(form): Form<MarketActionForm>,
) -> Response {
    if !verify_csrf(&session, &form.csrf).await {
        return reply(&state, &session, &form, Some("Invalid session — reload the page.".into())).await;
    }
    let until = match renew_until(&state).await {
        Ok(until) => until,
        Err(e) => return reply(&state, &session, &form, Some(e)).await,
    };
    let outcome = renew_expired(&mut *state.engine.write().await, std::slice::from_ref(&id), until, Utc::now())
        .map(|mut outcomes| outcomes.pop().map(|(_, renewal)| renewal));
    match outcome {
        Ok(Some(Renewal::Renewed { .. })) => {
            state.quote_nudge.notify_one();
            reply(&state, &session, &form, None).await
        }
        Ok(Some(Renewal::NotExpired)) => {
            with_notice_toast(reply(&state, &session, &form, None).await, "Not expired; nothing changed.")
        }
        Ok(Some(Renewal::Refused(e))) | Err(e) => reply(&state, &session, &form, Some(e)).await,
        Ok(Some(Renewal::Gone) | None) => {
            reply(&state, &session, &form, Some("This market leg no longer exists.".into())).await
        }
    }
}

// ── Bulk pause / resume / delete / renew (Farms) ────────────────────────────

/// The most legs one bulk action takes. A bigger selection is refused before
/// anything changes.
const BULK_MAX_LEGS: usize = 100;

/// The most markets a bulk summary names; the rest are counted.
const BULK_NAMED: usize = 8;

/// Markets a bulk Resume checks at once, a batch at a time. Most restart
/// prices come from the engine's books; one not loaded yet is read from
/// Polymarket, within its time limit.
const BULK_READS_AT_ONCE: usize = 8;

const BULK_UNREADABLE: &str = "The selection couldn't be read — reload the page.";

/// What a bulk action does to every leg of each market picked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BulkAction {
    Pause,
    Resume,
    Delete,
    /// Renew the legs in their last call or expired ([`bulk_renew`]).
    Renew,
}

impl BulkAction {
    fn parse(action: &str) -> Option<Self> {
        match action {
            "pause" => Some(Self::Pause),
            "resume" => Some(Self::Resume),
            "delete" => Some(Self::Delete),
            "renew" => Some(Self::Renew),
            _ => None,
        }
    }
}

/// What the owner is told of a bulk action.
#[derive(Debug, PartialEq, Eq)]
enum Told {
    /// All went as asked: a toast that closes on its own (`pf-notice`).
    Done(String),
    /// Some of it was done, but something was skipped, kept, warned of or
    /// left unconfirmed: the table's banner and a "Partly done" toast that
    /// stays (`pf-warn`).
    Partly(String),
    /// Nothing was changed: refused, or every market skipped. The table's
    /// banner and a "Couldn't do that" toast that stays (`pf-error`).
    Refused(String),
    /// A Pause (or a Delete's) in effect, but markets.json couldn't be
    /// saved: the save error first, then what stands. Told as an error, as
    /// a refusal is, since a restart would undo it.
    Unsaved(String),
}

impl Told {
    fn summary_mut(&mut self) -> &mut String {
        match self {
            Self::Done(summary) | Self::Partly(summary) | Self::Refused(summary) | Self::Unsaved(summary) => summary,
        }
    }
}

/// A market a bulk action picked: its label, and its legs as they were when
/// picked.
struct Picked {
    label: String,
    legs: Vec<PickedLeg>,
}

/// A leg of a [`Picked`] market.
struct PickedLeg {
    id: String,
    side: String,
    /// Paused when picked: what a bulk Resume resumes.
    paused: bool,
}

/// A bulk action that ran: what to tell the owner, the tokens no leg farms
/// any more, and how many picked markets were removed (say, in another tab)
/// before it finished.
struct Ran {
    told: Told,
    unsubscribe: Vec<String>,
    gone: usize,
}

/// POST /markets/bulk — Farms' bulk bar: pause, resume or delete every leg
/// of the markets picked (`cid`, repeated, in any case), or renew those of
/// their legs in their last call or expired ([`bulk_renew`]), at most
/// [`BULK_MAX_LEGS`] legs. Answers with the Markets table and the summary as
/// a toast: `pf-notice` when all went as asked, `pf-warn` with the table's
/// banner when it was done in part, else `pf-error` with the banner.
pub async fn bulk_markets(
    State(state): State<WebState>,
    session: Session,
    headers: HeaderMap,
    RawForm(body): RawForm,
) -> Response {
    // Only the bulk bar sends this, with htmx: a plain post has no page to
    // answer with. Read as the login check reads it: only "true" is htmx.
    if !headers.get("HX-Request").is_some_and(|v| v == "true") {
        return Redirect::to("/markets").into_response();
    }
    let fields = read_form::<Vec<(String, String)>>(&body).await.ok().and_then(bulk_fields);
    let Some((csrf, action, cids)) = fields else {
        return render_markets_table(&state, &session, Some(BULK_UNREADABLE.into())).await;
    };
    if !verify_csrf(&session, &csrf).await {
        return render_markets_table(&state, &session, Some("Invalid session — reload the page.".into())).await;
    }
    let Some(action) = BulkAction::parse(&action) else {
        return render_markets_table(&state, &session, Some(BULK_UNREADABLE.into())).await;
    };
    if cids.is_empty() {
        return render_markets_table(&state, &session, Some("Select at least one market first.".into())).await;
    }
    // Its own task, so a tab closed while it runs can't stop it halfway, with
    // some markets changed, the rest not, and no Activity line.
    let task = tokio::spawn({
        let state = state.clone();
        async move { run_bulk(&state, action, &cids).await }
    });
    match task.await {
        Ok(Told::Done(summary)) => with_notice_toast(render_markets_table(&state, &session, None).await, &summary),
        Ok(Told::Partly(summary)) => render_markets_table_partly(&state, &session, summary).await,
        Ok(Told::Refused(summary) | Told::Unsaved(summary)) => {
            render_markets_table(&state, &session, Some(summary)).await
        }
        Err(e) => {
            tracing::error!("Bulk {action:?} stopped: {e}");
            let flash = "The bulk action stopped before it finished. The table shows where it got to.";
            render_markets_table(&state, &session, Some(flash.into())).await
        }
    }
}

/// A bulk form's `csrf`, `action` and condition ids (each `cid`, lowercased,
/// once each, in the order sent). `None` if `csrf` or `action` is sent twice.
fn bulk_fields(pairs: Vec<(String, String)>) -> Option<(String, String, Vec<String>)> {
    let (mut csrf, mut action) = (None, None);
    let (mut cids, mut seen) = (Vec::new(), HashSet::new());
    for (key, value) in pairs {
        let field = match key.as_str() {
            "csrf" => &mut csrf,
            "action" => &mut action,
            "cid" => {
                let cid = value.to_lowercase();
                if seen.insert(cid.clone()) {
                    cids.push(cid);
                }
                continue;
            }
            _ => continue,
        };
        if field.replace(value).is_some() {
            return None;
        }
    }
    Some((csrf.unwrap_or_default(), action.unwrap_or_default(), cids))
}

/// [`bulk_action`] with the running engine (none while it isn't running);
/// then the tokens no leg farms any more leave the market feed, as after
/// Remove.
async fn run_bulk(state: &WebState, action: BulkAction, cids: &[String]) -> Told {
    let (told, unsubscribe) = bulk_action(state, &state.engine_handle, action, cids).await;
    if !unsubscribe.is_empty() {
        if let Some((_, ws_cmd_tx)) = state.engine_handle.get().await {
            let _ = ws_cmd_tx.send(WsCommand::Unsubscribe(unsubscribe)).await;
        }
    }
    told
}

/// A bulk action on the markets `cids` (lowercase, each once), with the
/// engine's executor and alerter found through `engine`, so tests can stand
/// in for Polymarket. Returns what to tell the owner and the tokens no leg
/// farms any more. An action that ran is written to Activity once, about no
/// single market, which never goes to Discord (`notify::route::wants`): as
/// info when all went as asked, as an unsaved pause (`Paused`, an error) when
/// a Pause or Delete is in effect but couldn't be saved, and as a warning
/// otherwise. Fills and errors met on the way are told as always. One refused
/// before it ran (over the cap, a Resume's failed save, the startup order
/// check) is not written.
async fn bulk_action<E: EngineApi>(
    state: &WebState,
    engine: &E,
    action: BulkAction,
    cids: &[String],
) -> (Told, Vec<String>) {
    let (picked, gone) = pick_markets(&*state.engine.read().await, cids);
    if picked.is_empty() {
        return (Told::Done("The selected markets are already gone.".into()), Vec::new());
    }
    let legs: usize = picked.iter().map(|m| m.legs.len()).sum();
    if legs > BULK_MAX_LEGS {
        let refused = format!(
            "That's {legs} legs, and one action takes at most {BULK_MAX_LEGS}. Nothing was changed: select fewer \
             markets."
        );
        return (Told::Refused(refused), Vec::new());
    }
    let ran = match action {
        BulkAction::Pause => bulk_pause(state, engine, &picked).await,
        BulkAction::Resume => bulk_resume(state, engine, &picked).await,
        BulkAction::Delete => bulk_delete(state, engine, &picked, gone).await,
        BulkAction::Renew => bulk_renew(state, &picked).await,
    };
    let Ran { mut told, unsubscribe, gone: gone_meanwhile } = match ran {
        Ok(ran) => ran,
        Err(refused) => return (Told::Refused(refused), Vec::new()),
    };
    let gone = gone + gone_meanwhile;
    if gone > 0 {
        told.summary_mut().push_str(&format!(" {} already gone.", count(gone, "market was", "markets were")));
    }
    if let Some((_, alerter)) = engine.running().await {
        match &told {
            Told::Done(summary) => alerter.info(AlertKind::Other, None, summary.clone()),
            Told::Partly(summary) | Told::Refused(summary) => alerter.warn(AlertKind::Other, None, summary.clone()),
            // A pause that wasn't saved, like `LegAlert::unsaved_pause`: it
            // needs the owner. About no market, a Paused alert goes to no
            // Discord toggle, as an Other warning doesn't.
            Told::Unsaved(summary) => alerter.error(AlertKind::Paused, None, summary.clone()),
        }
    }
    (told, unsubscribe)
}

/// The markets farmed under `cids` (lowercase), each with its legs as they
/// are now: a condition id matches in any case. Also how many of `cids` no
/// leg farms.
fn pick_markets(s: &AppState, cids: &[String]) -> (Vec<Picked>, usize) {
    let mut picked = Vec::with_capacity(cids.len());
    for cid in cids {
        let legs: Vec<&MarketConfig> = s.configs.iter().filter(|c| c.condition_id.eq_ignore_ascii_case(cid)).collect();
        if let Some(first) = legs.first() {
            let legs = legs
                .iter()
                .map(|c| PickedLeg { id: c.id.clone(), side: c.token_label.clone(), paused: c.paused })
                .collect();
            picked.push(Picked { label: first.label.clone(), legs });
        }
    }
    let gone = cids.len() - picked.len();
    (picked, gone)
}

/// Every leg of `picked`, as [`set_paused`] takes them (no restart price).
fn picked_legs(picked: &[Picked]) -> Vec<(String, Option<Decimal>)> {
    picked.iter().flat_map(|m| m.legs.iter().map(|leg| (leg.id.clone(), None))).collect()
}

/// How many of `picked` have a leg among `ids`.
fn markets_with(picked: &[Picked], ids: &[String]) -> usize {
    let ids: HashSet<&str> = ids.iter().map(String::as_str).collect();
    picked.iter().filter(|m| m.legs.iter().any(|leg| ids.contains(leg.id.as_str()))).count()
}

/// Pause every leg picked in one step ([`set_paused`]): one lock and one
/// save, every order claimed before any cancel goes out. A picked leg whose
/// order is still being cancelled afterwards is counted, whether this Pause
/// claimed it or an earlier action did (a Pause whose cancel wasn't
/// confirmed, an Edit): that order may still rest. It isn't cancelled twice;
/// the engine's timer retries it.
async fn bulk_pause<E: EngineApi>(state: &WebState, engine: &E, picked: &[Picked]) -> Result<Ran, String> {
    let paused = set_paused_with(state, engine, &picked_legs(picked), Toggle::Pause).await?;
    let filled = paused.cancels.iter().filter(|c| **c == Settled::Filled).count();
    if let Some(e) = &paused.unsaved {
        let told = paused_unsaved(&*state.engine.read().await, &paused.ids, picked_ids(picked), filled);
        return Ok(Ran { told: Told::Unsaved(format!("{e}. {told}")), unsubscribe: Vec::new(), gone: 0 });
    }
    let cancelling = still_cancelling(state, picked).await;
    let markets = markets_with(picked, &paused.ids);
    let mut summary =
        format!("Paused {} in {}", count(paused.ids.len(), "leg", "legs"), count(markets, "market", "markets"));
    if cancelling > 0 {
        let cancels = count(cancelling, "cancel", "cancels");
        summary.push_str(&format!("; {cancels} still being confirmed (retried automatically)"));
    }
    if filled > 0 {
        summary.push_str(&format!("; {} had already filled", count(filled, "order", "orders")));
    }
    summary.push('.');
    let told = if cancelling > 0 { Told::Partly(summary) } else { Told::Done(summary) };
    Ok(Ran { told, unsubscribe: Vec::new(), gone: 0 })
}

/// How many legs of `picked` hold an order still being cancelled.
async fn still_cancelling(state: &WebState, picked: &[Picked]) -> usize {
    cancelling_among(&*state.engine.read().await, picked_ids(picked))
}

/// The ids of every leg of `picked`.
fn picked_ids(picked: &[Picked]) -> impl Iterator<Item = &str> {
    picked.iter().flat_map(|m| &m.legs).map(|leg| leg.id.as_str())
}

/// How many of legs `ids` hold an order still being cancelled, whichever
/// action claimed it.
fn cancelling_among<'a>(s: &AppState, ids: impl Iterator<Item = &'a str>) -> usize {
    ids.filter(|id| matches!(s.order_status.get(*id), Some(OrderStatus::Cancelling { .. }))).count()
}

/// Resume the legs of each market picked that were paused when it was
/// picked, once they pass a Resume's checks ([`resume_preflight`]); a market
/// that fails is skipped, left as it was and named with why. The rest resume
/// in one step ([`set_paused`]), each leg only if it is still paused. A leg
/// running when picked is left alone, its back-off included, and so is one
/// stopped (say, for a fill) while the restart prices were read. A market
/// with nothing to resume is counted as already running.
async fn bulk_resume<E: EngineApi>(state: &WebState, engine: &E, picked: &[Picked]) -> Result<Ran, String> {
    let mut checked = Vec::with_capacity(picked.len());
    for batch in picked.chunks(BULK_READS_AT_ONCE) {
        checked.extend(futures_util::future::join_all(batch.iter().map(|m| market_preflight(state, m))).await);
    }
    let (mut legs, mut skipped, mut passed) = (Vec::new(), Vec::new(), Vec::new());
    for (m, checked) in checked {
        match checked {
            Ok(resumable) => {
                legs.extend(resumable);
                passed.push(m);
            }
            Err(Unresumable::Invalid(problem)) => skipped.push(problem),
            Err(Unresumable::NoPrice { id, why }) => {
                let side = m.legs.iter().find(|leg| leg.id == id).map_or("?", |leg| leg.side.as_str());
                skipped.push(format!("{} ({side}): {why}", m.label));
            }
        }
    }
    let resumed = if legs.is_empty() {
        PausedLegs::default()
    } else {
        set_paused_with(state, engine, &legs, Toggle::ResumePaused).await?
    };
    let markets = markets_with(picked, &resumed.ids);
    // A market that passed its checks but resumed nothing was running, unless
    // none of its legs is left: then it was removed meanwhile.
    let (gone, running) = {
        let s = state.engine.read().await;
        let exists = |id: &str| s.configs.iter().any(|c| c.id == id);
        let resumed: HashSet<&str> = resumed.ids.iter().map(String::as_str).collect();
        let idle = passed.iter().filter(|m| !m.legs.iter().any(|leg| resumed.contains(leg.id.as_str())));
        let (gone, running): (Vec<&&Picked>, Vec<&&Picked>) =
            idle.partition(|m| !m.legs.iter().any(|leg| exists(&leg.id)));
        (gone.len(), running.len())
    };
    let mut summary = format!("Resumed {}.", count(markets, "market", "markets"));
    if running > 0 {
        summary.push_str(&format!(" {} already running.", count(running, "was", "were")));
    }
    if !skipped.is_empty() {
        summary.push_str(&format!(" Skipped {}, not resumed: {}.", skipped.len(), named(&skipped)));
    }
    let told = match (skipped.is_empty(), markets) {
        (true, _) => Told::Done(summary),
        (false, 0) => Told::Refused(summary),
        (false, _) => Told::Partly(summary),
    };
    Ok(Ran { told, unsubscribe: Vec::new(), gone })
}

/// Market `m` with the outcome of a Resume's checks ([`resume_preflight`])
/// of its legs paused when picked: none, and nothing to resume, if it had
/// none.
async fn market_preflight<'m>(
    state: &WebState,
    m: &'m Picked,
) -> (&'m Picked, Result<Vec<(String, Option<Decimal>)>, Unresumable>) {
    let paused = m.legs.iter().filter(|leg| leg.paused).map(|leg| leg.id.clone()).collect();
    (m, resume_preflight(state, paused).await)
}

/// Delete every leg picked, each as Remove does ([`remove_leg`]), one after
/// another, once all are paused in one step ([`set_paused`]) so none quotes
/// while another's order is cancelled. Refused whole, before any change,
/// while the startup order check is pending (see [`startup_check_pending`]).
/// A market with a leg kept is named with why. One market removed, when
/// that is all there is to say (none of the `gone` markets already removed
/// when picked), is named instead of counted.
async fn bulk_delete<E: EngineApi>(
    state: &WebState,
    engine: &E,
    picked: &[Picked],
    gone: usize,
) -> Result<Ran, String> {
    for leg in picked.iter().flat_map(|m| &m.legs) {
        if startup_check_pending(state, &leg.id).await {
            return Err(STARTUP_CHECK_PENDING.into());
        }
    }
    let paused = set_paused_with(state, engine, &picked_legs(picked), Toggle::Pause).await?;
    // Each remove saves markets.json too, which just failed: none is tried.
    if let Some(e) = &paused.unsaved {
        let filled = paused.cancels.iter().filter(|c| **c == Settled::Filled).count();
        let told = paused_unsaved(&*state.engine.read().await, &paused.ids, picked_ids(picked), filled);
        let told = Told::Unsaved(format!("{e}. No legs were removed. {told}"));
        return Ok(Ran { told, unsubscribe: Vec::new(), gone: 0 });
    }
    // Read once the pause has claimed the orders, as its cancels read it.
    let running = engine.running().await;
    let api = running.as_ref().map(|(executor, alerter)| (&**executor, &**alerter));
    let (mut deleted, mut kept, mut warnings, mut unsubscribe) = (0, Vec::new(), Vec::<String>::new(), Vec::new());
    for m in picked {
        let mut why_kept = None;
        for leg in &m.legs {
            match remove_leg(&state.engine, api, &leg.id, &state.zone_revision, &state.notify).await {
                Removal::Missing => {}
                Removal::Removed { unsubscribe: tokens } => unsubscribe.extend(tokens),
                Removal::RemovedWithWarning { unsubscribe: tokens, flash } => {
                    unsubscribe.extend(tokens);
                    if !warnings.contains(&flash) {
                        warnings.push(flash);
                    }
                }
                Removal::Kept(flash) => {
                    if why_kept.is_none() {
                        why_kept = Some(format!("{} ({}): {flash}", m.label, leg.side));
                    }
                }
            }
        }
        match why_kept {
            Some(why) => kept.push(why),
            None => deleted += 1,
        }
    }
    let summary = match picked {
        [m] if deleted == 1 && kept.is_empty() && warnings.is_empty() && gone == 0 => {
            format!("Removed 1 market · {}", m.label)
        }
        _ => {
            let mut summary = format!("Removed {}.", count(deleted, "market", "markets"));
            if !kept.is_empty() {
                summary.push_str(&format!(" Kept {}: {}.", kept.len(), named(&kept)));
            }
            if !warnings.is_empty() {
                summary.push_str(&format!(" {}.", named(&warnings)));
            }
            summary
        }
    };
    let told = if kept.is_empty() && warnings.is_empty() { Told::Done(summary) } else { Told::Partly(summary) };
    Ok(Ran { told, unsubscribe, gone: 0 })
}

/// Renew the legs picked that have expired or are in their last call
/// ([`last_call_until`]), in one step ([`renew_expired`]): one lock and one
/// save. The others are left as they are and counted; a leg whose saved
/// values an Edit would refuse is named with why.
async fn bulk_renew(state: &WebState, picked: &[Picked]) -> Result<Ran, String> {
    let until = renew_until(state).await?;
    let ids: Vec<String> = picked_ids(picked).map(str::to_string).collect();
    let outcomes = renew_expired(&mut *state.engine.write().await, &ids, until, last_call_until(Utc::now()))?;
    let picked_legs = picked.iter().flat_map(|m| m.legs.iter().map(move |leg| (m, leg)));
    let (mut renewed, mut stays_paused, mut not_due, mut refused) = (0, 0, 0, Vec::new());
    let mut gone_legs = HashSet::new();
    for ((m, leg), (_, renewal)) in picked_legs.zip(outcomes) {
        match renewal {
            Renewal::Renewed { paused } => {
                renewed += 1;
                stays_paused += usize::from(paused);
            }
            Renewal::NotExpired => not_due += 1,
            Renewal::Gone => {
                gone_legs.insert(leg.id.as_str());
            }
            Renewal::Refused(why) => refused.push(format!("{} ({}): {why}", m.label, leg.side)),
        }
    }
    if renewed > 0 {
        state.quote_nudge.notify_one();
    }
    // Removed meanwhile, every leg of it.
    let gone = picked.iter().filter(|m| m.legs.iter().all(|leg| gone_legs.contains(leg.id.as_str()))).count();
    let mut summary = if renewed == 0 && refused.is_empty() {
        "None of the selected legs needs renewing yet.".to_string()
    } else {
        let mut summary = format!("Renewed {}", count(renewed, "leg", "legs"));
        if stays_paused > 0 {
            summary.push_str(&format!(
                " ({stays_paused} {})",
                if stays_paused == 1 { "stays paused" } else { "stay paused" }
            ));
        }
        match not_due {
            0 => {}
            1 => summary.push_str("; 1 didn't need it yet and was left as it is"),
            n => summary.push_str(&format!("; {n} didn't need it yet and were left as they are")),
        }
        summary.push('.');
        summary
    };
    if !refused.is_empty() {
        summary.push_str(&format!(" Skipped {}, not renewed: {}.", refused.len(), named(&refused)));
    }
    let told = match (refused.is_empty(), renewed) {
        (true, _) => Told::Done(summary),
        (false, 0) => Told::Refused(summary),
        (false, _) => Told::Partly(summary),
    };
    Ok(Ran { told, unsubscribe: Vec::new(), gone })
}

/// `entries` as a bulk summary lists them: the first [`BULK_NAMED`], then
/// how many more. The summary's sentence ends each list.
fn named(entries: &[String]) -> String {
    let shown: Vec<&str> = entries.iter().take(BULK_NAMED).map(|e| e.trim_end_matches('.')).collect();
    let mut list = shown.join("; ");
    if entries.len() > BULK_NAMED {
        list.push_str(&format!("; +{} more", entries.len() - BULK_NAMED));
    }
    list
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A running engine with this executor (here a stand-in for Polymarket)
    /// and alerter, or none.
    impl<A: OrderApi> EngineApi for Option<(Arc<A>, Arc<Alerter>)> {
        type Api = A;
        async fn running(&self) -> Option<(Arc<A>, Arc<Alerter>)> {
            self.clone()
        }
    }

    async fn save_start(
        engine: &RwLock<AppState>,
        legs: &[MarketConfig],
        choice: Option<bool>,
    ) -> Result<(Vec<String>, ZoneSave), String> {
        super::save_start(engine, legs, choice.map(|on| (on, Some(0))), &AtomicU64::new(0))
            .await
            .map(|(tokens, zone, _)| (tokens, zone))
    }

    async fn remove_leg<A: OrderApi>(engine: &RwLock<AppState>, api: Option<(&A, &Alerter)>, id: &str) -> Removal {
        // A folder that doesn't exist: no alerts saved, and none to forget.
        let notify = Notifications::load(std::env::temp_dir().join(uuid::Uuid::new_v4().to_string()), None);
        super::remove_leg(engine, api, id, &AtomicU64::new(0), &notify).await
    }

    async fn add_legs(engine: &RwLock<AppState>, configs: &[MarketConfig]) -> Result<Vec<String>, String> {
        let (tokens, zone) = save_start(engine, configs, None).await?;
        zone.unwrap();
        Ok(tokens)
    }

    fn zone_leg() -> MarketConfig {
        MarketConfig {
            condition_id: format!("0x{}", "ab".repeat(32)),
            ..crate::engine::test_support::leg("zone", dec!(0.01))
        }
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn r2_zone_readd_clear_failure_leaves_markets_and_switch_untouched() {
        let e = crate::engine::test_support::env(vec![]);
        let leg = zone_leg();
        // The atomic-write temp suffix makes this readable name exceed NAME_MAX.
        let file = e.dir.join(format!("zone.json{}", "x".repeat(220)));
        let orphan = serde_json::to_vec(&[&leg.condition_id]).unwrap();
        std::fs::write(&file, &orphan).unwrap();
        e.state.write().await.zone_file = file.clone();
        e.state.write().await.zone_fallback.insert(leg.condition_id.clone());
        for choice in [None, Some(true)] {
            assert!(save_start(&e.state, std::slice::from_ref(&leg), choice).await.is_err(), "Start must abort");
            let s = e.state.read().await;
            assert!(s.configs.is_empty() && s.order_status.is_empty());
            assert!(crate::storage::load_markets(&s.markets_file).unwrap().is_empty());
            assert!(s.zone_fallback.contains(&leg.condition_id));
            assert_eq!(std::fs::read(&file).unwrap(), orphan);
        }
    }

    #[tokio::test]
    async fn r2_zone_readd_on_clears_the_orphan_before_saving_legs() {
        let e = crate::engine::test_support::env(vec![]);
        let leg = [zone_leg()];
        let file = e.dir.join("zone.json");
        crate::storage::save_zone_markets(&file, &[leg[0].condition_id.clone()].into()).unwrap();
        e.state.write().await.markets_file = e.dir.join("missing/markets.json");
        assert!(save_start(&e.state, &leg, Some(true)).await.is_err());
        assert!(crate::storage::load_zone_markets(&file).unwrap().is_empty(), "orphan must already be cleared");
        e.state.write().await.markets_file = e.dir.join("markets.json");
        save_start(&e.state, &leg, Some(true)).await.unwrap().1.unwrap();
        assert!(e.state.read().await.zone_fallback.contains(&leg[0].condition_id));
        assert!(crate::storage::load_zone_markets(&file).unwrap().contains(&leg[0].condition_id));
    }

    #[tokio::test]
    async fn r2_zone_start_after_save_error_has_no_second_start_button() {
        let resp = start_saved_response(Err("Saving the reward-zone switch to zone.json failed.".into()));
        let bytes = axum::body::to_bytes(resp.into_body(), 8192).await.unwrap();
        let html = std::str::from_utf8(&bytes).unwrap();
        assert!(html.contains("zone.json"));
        assert!(!html.contains(r#"type="submit""#), "{html}");
        assert!(html.contains(r#"href="/markets""#), "{html}");
    }

    #[tokio::test]
    async fn zone_start_defaults_off_after_readd_and_applies_only_an_explicit_change() {
        let leg = zone_leg();
        let e = crate::engine::test_support::env(vec![]);
        let file = e.dir.join("zone.json");
        crate::storage::save_zone_markets(&file, &[leg.condition_id.clone()].into()).unwrap();
        for (choice, on) in [(None, false), (Some(true), true), (None, true), (Some(false), false)] {
            save_start(&e.state, std::slice::from_ref(&leg), choice).await.unwrap().1.unwrap();
            let s = e.state.read().await;
            assert_eq!(s.zone_fallback.contains(&leg.condition_id), on, "Start choice {choice:?}");
            assert_eq!(crate::storage::load_zone_markets(&s.zone_file).unwrap().contains(&leg.condition_id), on);
        }
    }

    #[tokio::test]
    async fn zone_start_reports_a_failed_zone_write_without_losing_the_leg() {
        let e = crate::engine::test_support::env(vec![]);
        e.state.write().await.zone_file = e.dir.join("missing/zone.json");
        let (tokens, zone) = save_start(&e.state, &[zone_leg()], Some(true)).await.unwrap();
        assert!(zone.unwrap_err().to_string().contains("zone.json"));
        let s = e.state.read().await;
        assert!(s.zone_fallback.is_empty());
        assert_eq!(tokens, [s.configs[0].token_id.clone()]);
        assert_eq!(crate::storage::load_markets(&s.markets_file).unwrap()[0].id, s.configs[0].id);
    }

    #[tokio::test]
    async fn trades_paging_fragment_keeps_filters_and_next_cursor() {
        let mut mr = two_outcome_market();
        mr.condition_id = format!("0x{}", "df".repeat(32));
        mr.outcomes = vec!["Team A".into(), "Team B".into()];
        let cid = &mr.condition_id;
        let query = |params: &str| {
            Query::<FlowParams>::try_from_uri(&format!("/?slug=fixture&{params}").parse().unwrap()).unwrap().0
        };
        let filters = "min=1000&side=SELL&outcome=1&sort=biggest";
        for (cursor, next_cursor, shares) in [("", Some("page-2="), dec!(1080)), ("page-2=", None, dec!(1090))] {
            TRADES.put(
                &format!("{cid}:1000:SELL:1:{cursor}"),
                Arc::new(market_flow::TradesPage {
                    rows: vec![market_flow::Trade {
                        wallet: String::new(),
                        name: "Trader".into(),
                        side: market_flow::Side::Sell,
                        outcome_index: 1,
                        shares,
                        price: Decimal::ONE,
                        timestamp: if cursor.is_empty() { 2 } else { 1 },
                    }],
                    next_cursor: next_cursor.map(str::to_owned),
                }),
            );
        }
        let html = trades_fragment(&query(filters), Ok(mr.clone())).await.0;
        assert!(html.contains(">Load more</button>"), "{html}");
        assert!(html.contains("cursor=page-2%3D") && html.contains("hx-include="), "{html}");
        for (name, value) in [("min", "1000"), ("side", "SELL"), ("outcome", "1"), ("sort", "biggest")] {
            assert!(html.contains(&format!(r#"name="{name}" value="{value}" checked"#)), "{html}");
        }
        assert!(html.contains("Team A") && html.contains("Team B"), "{html}");
        let more = query(&format!("{filters}&cursor=page-2%3D"));
        let appended = trades_fragment(&more, Ok(mr.clone())).await.0;
        assert!(!appended.contains("Load more") && !appended.contains("<table"), "{appended}");
        let value_key = |html: &str| html.split(r#"data-usd=""#).nth(1).unwrap().split('"').next().unwrap().to_string();
        assert!(value_key(&appended) > value_key(&html), "older, larger trade sorts ahead of the first page");
        let retry = trades_fragment(&more, Err("offline".into())).await.0;
        assert!(retry.contains(">Retry</button>") && !retry.contains("<table"), "{retry}");

        TRADES
            .put(&format!("{cid}:100:all:all:"), Arc::new(market_flow::TradesPage { rows: vec![], next_cursor: None }));
        let html = trades_fragment(&query("min=7&side=no&outcome=no&sort=no&cursor=x%26y"), Ok(mr)).await.0;
        for (name, value) in [("min", "100"), ("side", "all"), ("outcome", "all"), ("sort", "newest")] {
            assert!(html.contains(&format!(r#"name="{name}" value="{value}" checked"#)), "{html}");
        }
    }

    fn trades_fixture_market(slug: &str) -> MarketRef {
        // A cache miss with this condition ID fails validation before any network call.
        MarketRef { condition_id: slug.into(), market_slug: slug.into(), ..two_outcome_market() }
    }

    fn seed_trades_fixture(
        mr: &MarketRef,
        key: &str,
        trade: (market_flow::Side, usize, &str),
        next_cursor: Option<&str>,
    ) {
        let (side, outcome_index, name) = trade;
        TRADES.put(
            &format!("{}:{key}", mr.condition_id),
            Arc::new(market_flow::TradesPage {
                rows: vec![market_flow::Trade {
                    wallet: String::new(),
                    name: name.into(),
                    side,
                    outcome_index,
                    shares: dec!(2400),
                    price: dec!(0.5),
                    timestamp: 1,
                }],
                next_cursor: next_cursor.map(str::to_owned),
            }),
        );
    }

    async fn trades_fixture_html(mr: &MarketRef, query: &str) -> String {
        let uri = format!("/markets/view/trades?slug={}&{query}", mr.market_slug).parse().unwrap();
        let Query(params) = Query::<FlowParams>::try_from_uri(&uri).unwrap();
        trades_fragment(&params, Ok(mr.clone())).await.0
    }

    fn assert_checked_trade_choices(html: &str, expected: &[(&str, &str)]) {
        let checked: Vec<_> =
            html.split('<').filter(|tag| tag.starts_with("input ") && tag.ends_with(" checked>")).collect();
        assert_eq!(checked.len(), expected.len(), "{html}");
        for (name, value) in expected {
            assert!(checked.iter().any(|tag| tag.contains(&format!(r#"name="{name}" value="{value}""#))), "{html}");
        }
    }

    #[tokio::test]
    async fn trades_web_activates_selected_filters_and_loads_the_next_page() {
        use market_flow::Side::{Buy, Sell};
        let mr = trades_fixture_market("trades-filter-fixture");
        seed_trades_fixture(&mr, "1000:BUY:0:", (Buy, 0, "Opening Buy"), Some("second-page="));
        seed_trades_fixture(&mr, "1000:BUY:0:second-page=", (Buy, 0, "Later Buy"), None);
        seed_trades_fixture(&mr, "100:SELL:1:", (Sell, 1, "Opening Sell"), None);

        let filters = "min=1000&side=BUY&outcome=0&sort=biggest";
        let html = trades_fixture_html(&mr, filters).await;
        assert_checked_trade_choices(&html, &[("min", "1000"), ("side", "BUY"), ("outcome", "0"), ("sort", "biggest")]);
        assert!(html.contains(">Opening Buy</span>"), "{html}");
        let button = html.split_once(r#"id="trades-more-button""#).unwrap().1.split_once("</button>").unwrap().0;
        assert!(button.contains(r#"hx-get="/markets/view/trades?cursor=second-page%3D""#), "{button}");
        assert!(button.contains(r##"hx-include="#trade-filters""##), "{button}");
        assert!(button.contains(r##"hx-target="#trades-more" hx-swap="outerHTML""##), "{button}");
        assert!(html.contains(r#"name="slug" value="trades-filter-fixture""#), "{html}");

        let appended = trades_fixture_html(&mr, &format!("{filters}&cursor=second-page%3D")).await;
        assert!(appended.trim_start().starts_with("<tr ") && appended.contains(">Later Buy</span>"), "{appended}");
        assert!(!appended.contains("Load more"), "{appended}");

        let terminal = trades_fixture_html(&mr, "side=SELL&outcome=1&sort=newest").await;
        assert_checked_trade_choices(
            &terminal,
            &[("min", "100"), ("side", "SELL"), ("outcome", "1"), ("sort", "newest")],
        );
        assert!(terminal.contains(">Opening Sell</span>") && !terminal.contains("Load more"), "{terminal}");
    }

    #[tokio::test]
    async fn trades_review_load_more_carries_applied_filters() {
        let mr = trades_fixture_market("trades-applied-fixture");
        seed_trades_fixture(&mr, "1000:BUY:0:", (market_flow::Side::Buy, 0, "Opening Buy"), Some("after-buy="));
        let html = trades_fixture_html(&mr, "min=1000&side=BUY&outcome=0&sort=biggest").await;
        assert!(html.contains(">Opening Buy</span>"), "{html}");
        let button = html.split_once(r#"id="trades-more-button""#).unwrap().1.split_once("</button>").unwrap().0;
        let (values, _) = button
            .split_once("hx-vals='")
            .and_then(|(_, tail)| tail.split_once('\''))
            .unwrap_or_else(|| panic!("Load more depends on the live form for its filters: {button}"));
        let values: serde_json::Value = serde_json::from_str(values).unwrap();
        assert_eq!(values, serde_json::json!({"min": 1000, "side": "BUY", "outcome": "0"}));
    }

    #[tokio::test]
    async fn trades_review_sort_uses_the_same_fetched_page() {
        let mr = trades_fixture_market("trades-sort-fixture");
        seed_trades_fixture(&mr, "100:all:all:", (market_flow::Side::Buy, 0, "Cached Row"), None);
        let newest = trades_fixture_html(&mr, "sort=newest").await;
        assert!(newest.contains(">Cached Row</span>"), "{newest}");
        let biggest = trades_fixture_html(&mr, "sort=biggest").await;
        assert!(biggest.contains(">Cached Row</span>"), "sort missed the already-fetched page");
        assert_checked_trade_choices(
            &biggest,
            &[("min", "100"), ("side", "all"), ("outcome", "all"), ("sort", "biggest")],
        );
    }

    #[tokio::test]
    async fn trades_review_first_page_error_asks_user_to_try_again() {
        let mr = trades_fixture_market("invalid-condition-fixture");
        let html = trades_fixture_html(&mr, "min=1000").await;
        assert!(
            html.contains("load trades from Polymarket. Try again in a moment."),
            "first-page failure omitted the retry guidance: {html}"
        );
    }

    /// A failed first page keeps the filters and offers a Retry of the same
    /// selection, as a failed Load more does.
    #[tokio::test]
    async fn a_failed_first_trades_page_offers_a_retry_with_the_same_filters() {
        let mr = trades_fixture_market("invalid-condition-fixture");
        let html = trades_fixture_html(&mr, "min=1000&side=SELL&outcome=1").await;
        let (_, retry) = html.split_once(r#"id="trades-retry""#).expect("a Retry button");
        let retry = retry.split_once("</button>").map_or(retry, |(b, _)| b);
        assert!(retry.ends_with(">Retry"), "{html}");
        assert!(retry.contains(r##"hx-get="/markets/view/trades" hx-include="#trade-filters""##), "{html}");
        assert!(retry.contains(r##"hx-target="#mv-trades""##), "{html}");
        assert_checked_trade_choices(&html, &[("min", "1000"), ("side", "SELL"), ("outcome", "1"), ("sort", "newest")]);
    }

    /// When the market itself can't be loaded there are no outcome labels to
    /// draw, so no outcome radio: Retry still asks for the outcome picked.
    #[tokio::test]
    async fn a_trades_retry_keeps_the_outcome_when_the_market_did_not_load() {
        let uri = "/?slug=fixture&min=1000&side=SELL&outcome=1".parse().unwrap();
        let Query(p) = Query::<FlowParams>::try_from_uri(&uri).unwrap();
        let Html(html) = trades_fragment(&p, Err("Couldn't load this market.".into())).await;
        let (_, retry) = html.split_once(r#"id="trades-retry""#).expect("a Retry button");
        let retry = retry.split_once("</button>").map_or(retry, |(b, _)| b);
        assert!(retry.contains(r#"hx-vals='{"min":1000,"side":"SELL","outcome":"1"}'"#), "{html}");
    }

    /// The 25k and 50k sizes render, stay selected and travel with Retry and
    /// Load more like the other sizes.
    #[tokio::test]
    async fn trades_web_offers_the_25k_and_50k_sizes() {
        let sizes = ["100", "1000", "10000", "25000", "50000", "100000"];
        for (min, label) in [("25000", "$25k+"), ("50000", "$50k+")] {
            let empty = trades_fixture_market(&format!("trades-empty-{min}"));
            TRADES.put(
                &format!("{}:{min}:all:all:", empty.condition_id),
                Arc::new(market_flow::TradesPage { rows: vec![], next_cursor: None }),
            );
            let html = trades_fixture_html(&empty, &format!("min={min}")).await;
            let radios: Vec<_> = html.split(r#"id="trades-min-"#).skip(1).filter_map(|t| t.split('"').next()).collect();
            assert_eq!(radios, sizes, "{html}");
            assert!(
                html.contains(&format!(
                    r#"id="trades-min-{min}" type="radio" class="trade-filter" name="min" value="{min}" checked>"#
                )),
                "{html}"
            );
            assert_checked_trade_choices(
                &html,
                &[("min", min), ("side", "all"), ("outcome", "all"), ("sort", "newest")],
            );
            assert!(html.contains(&format!("No {label} trades in this market recently.")), "{html}");

            let paged = trades_fixture_market(&format!("trades-paged-{min}"));
            seed_trades_fixture(
                &paged,
                &format!("{min}:SELL:1:"),
                (market_flow::Side::Sell, 1, "Big Sell"),
                Some("p2="),
            );
            let html = trades_fixture_html(&paged, &format!("min={min}&side=SELL&outcome=1")).await;
            let more = html.split_once(r#"id="trades-more-button""#).unwrap().1.split_once("</button>").unwrap().0;
            assert!(more.contains(&format!(r#"hx-vals='{{"min":{min},"side":"SELL","outcome":"1"}}'"#)), "{more}");

            let failed = trades_fixture_market("invalid-condition-fixture");
            let html = trades_fixture_html(&failed, &format!("min={min}&side=BUY&outcome=0")).await;
            let retry = html.split_once(r#"id="trades-retry""#).expect("a Retry button").1;
            assert!(retry.contains(&format!(r#"hx-vals='{{"min":{min},"side":"BUY","outcome":"0"}}'"#)), "{html}");
        }
    }

    /// A key-shaped slug is refused before any lookup, as a pasted one is.
    #[tokio::test]
    async fn a_key_shaped_slug_is_refused_before_any_lookup() {
        let key = "ab".repeat(32);
        for slug in [key.clone(), format!("0x{key}")] {
            let refused = load_market(&slug).await.err().unwrap_or_default();
            assert!(refused.contains("looks like a key"), "{refused}");
            let p = ChartParams { slug, side: 0, range: "1d".into() };
            let Html(html) = view_chart(Query(p)).await;
            assert!(html.contains("price history couldn"), "{html}");
        }
    }

    /// A market or price history that can't be loaded says so, not "not
    /// enough history yet".
    #[tokio::test]
    async fn a_chart_that_cannot_load_says_so() {
        let p = ChartParams { slug: String::new(), side: 0, range: "1d".into() };
        let Html(html) = view_chart(Query(p)).await;
        assert!(html.contains("24h · price history couldn"), "{html}");
        assert!(!html.contains("not enough history") && !html.contains("Not enough price history"), "{html}");
    }

    #[tokio::test]
    async fn trades_web_defaults_invalid_filters_and_drops_bad_cursors() {
        let mr = trades_fixture_market("trades-default-fixture");
        seed_trades_fixture(&mr, "100:all:all:", (market_flow::Side::Buy, 0, "Default Row"), None);
        for cursor in ["bad%26cursor".into(), "x".repeat(input::MAX_CURSOR_LEN + 1)] {
            let html = trades_fixture_html(&mr, &format!("min=7&side=bad&outcome=2&sort=bad&cursor={cursor}")).await;
            assert!(html.contains(">Default Row</span>"), "{html}");
            assert_checked_trade_choices(
                &html,
                &[("min", "100"), ("side", "all"), ("outcome", "all"), ("sort", "newest")],
            );
            assert!(!html.contains(&cursor), "{html}");
        }
    }

    #[tokio::test]
    async fn trades_web_failed_append_retries_the_same_cursor_without_replacing_rows() {
        let mr = trades_fixture_market("trades-retry-fixture");
        let trade = (market_flow::Side::Sell, 1, "Retained Row");
        seed_trades_fixture(&mr, "100:SELL:1:", trade, Some("retry-page_2"));
        let html = trades_fixture_html(&mr, "side=SELL&outcome=1").await;
        assert!(html.contains(">Retained Row</span>"), "{html}");

        let query = "side=SELL&outcome=1&cursor=retry-page_2";
        let failure = trades_fixture_html(&mr, query).await;
        assert!(failure.trim_start().starts_with(r#"<tr id="trades-more">"#), "{failure}");
        assert!(failure.contains(">Retry</button>") && failure.contains("Couldn't load more trades"), "{failure}");
        assert!(failure.contains("cursor=retry-page_2"), "{failure}");
        assert!(failure.contains(r##"hx-target="#trades-more" hx-swap="outerHTML""##), "{failure}");
        assert!(!failure.contains("Retained Row") && !failure.contains("<table"), "{failure}");

        seed_trades_fixture(&mr, "100:SELL:1:retry-page_2", (trade.0, trade.1, "Recovered Row"), None);
        let retry = trades_fixture_html(&mr, query).await;
        assert!(retry.contains(">Recovered Row</span>") && !retry.contains("Retry"), "{retry}");
    }

    #[tokio::test]
    async fn browse_market_links_open_in_new_tabs_without_changing_pagination() {
        use axum::{
            body::Body,
            http::{header, Request, StatusCode},
        };
        use tower::ServiceExt;

        let env = crate::engine::test_support::env(Vec::new());
        let store = crate::creds::CredentialStore::open(env.dir.join("data")).unwrap();
        store.set_password("test-password-123").unwrap();
        let state = WebState::new(Arc::new(store), Arc::clone(&env.state));
        let session = Session::new(None, Arc::new(state.sessions.clone()), None);
        crate::web::auth::begin_session(&session, &state).await;
        session.save().await.unwrap();

        // A paying market (the default view hides $0 pools) and 29 more, so the
        // first page fills and nothing is read past it.
        let mut data = vec![serde_json::json!({
            "condition_id": "0x123",
            "event_slug": "new-tab-fixture",
            "market_slug": "new-tab-fixture",
            "question": "Will the fixture market open?",
            "rewards_max_spread": "3",
            "rewards_min_size": "50",
            "spread": "0.02",
            "rewards_config": [{ "rate_per_day": "5" }]
        })];
        data.extend((1..30).map(|i| {
            serde_json::json!({
                "condition_id": format!("0xf{i}"),
                "event_slug": format!("new-tab-filler-{i}"),
                "market_slug": format!("new-tab-filler-{i}"),
                "question": format!("Filler {i}?"),
                "rewards_max_spread": "3",
                "rewards_min_size": "50",
                "spread": "0.02",
                "rewards_config": [{ "rate_per_day": "5" }]
            })
        }));
        let page: markets_browse::RewardsMultiResponse =
            serde_json::from_value(serde_json::json!({ "count": 30, "next_cursor": "page-2", "data": data })).unwrap();
        BROWSE.put(&browse_key("new-tab-fixture", "rate_per_day", "DESC", ""), Arc::new(page));

        let response = crate::web::router(state)
            .oneshot(
                Request::builder()
                    .uri("/markets/browse/results?q=new-tab-fixture")
                    .header(header::COOKIE, format!("polyfarmer_session={}", session.id().unwrap()))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 20).await.unwrap();
        let html = std::str::from_utf8(&bytes).unwrap();
        let (button, _) = html.split_once(">Load more</button>").expect("Load more button");
        let (_, button) = button.rsplit_once("<button ").expect("Load more opening tag");
        for attr in [
            r#"hx-get="/markets/browse/results?q=new-tab-fixture&sort=rate_per_day&dir=DESC&cursor=page-2&shown=30&checked=30""#,
            r##"hx-target="#browse-more""##,
            r#"hx-swap="outerHTML""#,
        ] {
            assert!(button.contains(attr), "Load more missing {attr}: {button}");
        }

        let mut links = html
            .split("<a ")
            .skip(1)
            .filter_map(|link| link.split_once('>'))
            .filter(|(tag, _)| tag.contains(r#"href="/markets/view?slug=new-tab-fixture""#));
        for label in ["Will the fixture market open?", "Open"] {
            let (tag, text) = links.next().unwrap_or_else(|| panic!("missing {label} link"));
            assert!(text.starts_with(label), "expected {label}: {text}");
            assert!(tag.contains(r#"target="_blank""#), "{label} link does not open a new tab: {tag}");
            assert!(tag.contains(r#"rel="noopener""#), "{label} link does not protect the opener: {tag}");
        }
        assert!(links.next().is_none(), "expected two links to the market");
    }

    /// Start refuses a distance Edit would refuse, with Edit's own message, so
    /// a leg can't be started at a distance it could then never be saved with.
    #[test]
    fn start_refuses_a_distance_over_the_edit_limit() {
        let edit_refusal = input::distance_cents("50.01").unwrap_err();
        // Le Pen NO: price 1¢ under a 55.7¢ best bid.
        assert_eq!(start_distance(dec!(0.557), dec!(0.01)), Err(edit_refusal.clone()));
        assert_eq!(start_distance(dec!(0.551), dec!(0.05)), Err(edit_refusal.clone()), "50.1¢");
        assert_eq!(start_distance(dec!(0.99), dec!(0.01)), Err(edit_refusal));
    }

    #[test]
    fn start_accepts_a_distance_up_to_the_edit_limit() {
        assert_eq!(start_distance(dec!(0.55), dec!(0.05)), Ok(dec!(0.50)), "exactly 50¢");
        assert_eq!(start_distance(dec!(0.557), dec!(0.507)), Ok(dec!(0.05)));
        assert_eq!(start_distance(dec!(0.0002), dec!(0.0001)), Ok(dec!(0.0001)), "the finest tick");
    }

    #[test]
    fn start_refuses_a_price_at_or_above_the_best_bid() {
        let refusal = Err("Your price must be below the current best bid.".to_string());
        assert_eq!(start_distance(dec!(0.40), dec!(0.40)), refusal);
        assert_eq!(start_distance(dec!(0.40), dec!(0.41)), refusal);
    }

    #[test]
    fn the_other_side_needs_room_below_its_best_bid() {
        assert_eq!(other_side_price(dec!(0.40), dec!(0.02), dec!(0.01)), Some(dec!(0.38)));
        assert_eq!(other_side_price(dec!(0.03), dec!(0.02), dec!(0.01)), Some(dec!(0.01)));
        assert_eq!(other_side_price(dec!(0.02), dec!(0.02), dec!(0.01)), None, "0¢ isn't a price");
        assert_eq!(other_side_price(dec!(0.01), dec!(0.03), dec!(0.01)), None, "below zero");
        assert_eq!(other_side_price(dec!(0.004), dec!(0.002), dec!(0.001)), Some(dec!(0.002)));
    }

    /// Shares are shown as the engine places them (2 decimals, not cut to whole
    /// shares), and an other leg with no room says so instead of a negative price.
    #[test]
    fn the_preview_shows_real_share_counts_and_no_room() {
        let mut t = PlacementPreviewTemplate::message(true, None);
        t.per_side_shares = dec!(49.6).normalize().to_string();
        t.per_side_size = super::super::dashboard::usd(dec!(19.84));
        t.min_size = "50".into();
        t.per_side_meets_min = false; // 49.6 < 50
        t.fill_risk = "low";
        t.other_leg = Some(OtherLeg {
            label: "No".into(),
            price_cents: "-1.0".into(),
            weight_pct: "0%".into(),
            meets_min: true,
            shares: "0".into(),
            no_room: true,
        });
        let html = t.render().unwrap();
        assert!(html.contains("49.6 sh · $19.84") && html.contains("under 50 min"), "{html}");
        assert!(html.contains("no room below its best bid") && !html.contains("-1.0¢"), "{html}");
    }

    fn market_view_page(default_price_cents: &str) -> String {
        market_view_fixture(default_price_cents).render().unwrap()
    }

    fn market_view_fixture(default_price_cents: &str) -> MarketViewTemplate {
        let sides = ["Yes", "No"]
            .iter()
            .enumerate()
            .map(|(i, label)| SideView {
                idx: i,
                label: (*label).into(),
                price_cents: "50".into(),
                default_price_cents: default_price_cents.into(),
                selected: i == 0,
                token: i.to_string(),
            })
            .collect();
        MarketViewTemplate {
            shell: Shell { active: "markets", csrf: "t".into() },
            csrf_token: "t".into(),
            slug: "q".into(),
            url: String::new(),
            condition_id: "0xabc".into(),
            question: "Q?".into(),
            image: None,
            group_item_title: None,
            has_rewards: true,
            reward_pool: "$100".into(),
            reward_min: "50 shares".into(),
            reward_max_spread: "±3¢".into(),
            volume_24hr: None,
            liquidity: None,
            resolves: None,
            countdown: None,
            farming: true,
            watched: false,
            position_html: String::new(),
            sides,
            selected_idx: 0,
            selected_label: "Yes".into(),
            group_opts: group_options(dec!(0.001)),
            sides_both: false,
            zone_on: false,
            zone_both: false,
            zone_revision: 0,
            alerts: AlertsSection::NoWebhook,
            ladder: empty_ladder(dec!(0.9)),
            default_size: "100".into(),
            d: super::super::defaults::FormDefaults::default(),
            default_price_cents: default_price_cents.into(),
            tick_cents: "0.1".into(),
            price_max_cents: "99.9".into(),
            reward_min_shares: "50".into(),
            reward_max_spread_cents: "3".into(),
            copy_discord: "Q <b>&\"?\n```https://polymarket.com/event/e/m```".into(),
            paste: None,
        }
    }

    #[test]
    fn market_view_copy_menu_uses_a_chevron_icon() {
        let html = market_view_page("89.9");
        let (_, button) = html.split_once(r#"class="btn copy-more""#).unwrap();
        let (_, button) = button.split_once('>').unwrap();
        let (contents, _) = button.split_once("</button>").unwrap();
        assert!(
            contents.contains("<svg") && contents.contains(r##"href="#i-chev-down""##),
            "expected a down-chevron SVG in the copy menu button, got {contents:?}"
        );
        assert!(!contents.contains("&#9662;") && !contents.contains('▾'));
    }

    #[test]
    fn zone_start_form_explains_the_switch_and_warns_for_both_sides() {
        let mut t = market_view_fixture("89.9");
        let html = t.render().unwrap();
        assert!(html.contains(r#"type="checkbox" name="zone_on""#));
        assert!(html.contains("rest at a farther tick that still earns rewards"));
        assert!(!html.contains("This switch applies to both sides."));
        t.zone_both = true;
        assert!(t.render().unwrap().contains("This switch applies to both sides."));
    }

    #[test]
    fn r2_zone_market_view_warns_for_both_selected_or_an_existing_other_side() {
        let mr = two_outcome_market();
        let leg =
            MarketConfig { condition_id: mr.condition_id.to_ascii_uppercase(), token_id: "2".into(), ..zone_leg() };
        let e = crate::engine::test_support::env(vec![leg]);
        let s = e.state.try_read().unwrap();
        for (side, both, warning) in [(1, false, false), (1, true, true), (0, false, true)] {
            let mut t = market_view_fixture("89.9");
            (_, _, t.zone_both) = market_view_zone(&s, &mr, side, both);
            assert_eq!(t.render().unwrap().contains("This switch applies to both sides."), warning);
        }
    }

    /// The header's copy button carries the link for Web and the server-built
    /// text for Discord (escaped, newlines kept), with a menu to pick either.
    #[test]
    fn the_market_view_copy_button_offers_web_and_discord() {
        let html = market_view_page("89.9");
        assert!(
            html.contains("data-copy-discord=\"Q &#60;b&#62;&#38;&#34;?\n```https://polymarket.com/event/e/m```\""),
            "{html}"
        );
        assert!(html.contains(r#"data-copy="" title="Copy Polymarket link""#), "{html}");
        // When you farm it, the text comes from the refreshed position panel.
        assert!(html.contains(r##"data-copy-discord-from="#position-panel""##), "{html}");
        assert!(html.contains(r#"hx-get="/markets/view/position?cid=0xabc&amp;slug=q""#), "{html}");
        for (as_, label) in [("web", "Copy for Web"), ("discord", "Copy for Discord")] {
            let item = format!(r#"data-copy-as="{as_}" title="{label}" aria-label="{label}"><svg"#);
            assert!(html.contains(&item), "{item}: {html}");
            assert!(!html.contains(&format!(">{label}<")), "icons only: {html}");
        }
        assert!(!html.contains("<b>&"), "{html}");
    }

    /// The market page's position panel carries the Discord text for the
    /// resolved market (its link, never the saved leg's label or
    /// URL) with the legs as they are now, so it follows a pause at once.
    #[tokio::test]
    async fn the_position_panel_copies_the_resolved_market_with_its_current_legs() {
        use crate::creds::CredentialStore;
        use crate::engine::test_support::{env, leg};
        let e = env(vec![leg("a", dec!(0.01))]);
        e.state
            .write()
            .await
            .order_status
            .insert("a".into(), OrderStatus::Live { order_id: "o".into(), price: dec!(0.3) });
        let state = WebState::new(Arc::new(CredentialStore::open(e.dir.join("data")).unwrap()), Arc::clone(&e.state));
        let mr = MarketRef {
            condition_id: "0xABC".into(),
            question: "Will it rain?".into(),
            event_slug: "rain".into(),
            market_slug: "will-it-rain".into(),
            ..two_outcome_market()
        };
        let panel = |market: Option<MarketRef>| {
            let state = state.clone();
            async move { position_view(&state, "0xabc", market.as_ref(), "t".into()).await.render().unwrap() }
        };
        let text =
            |legs: &str| format!("data-copy-discord=\"```https://polymarket.com/event/rain/will-it-rain```\n{legs}\"");
        let exp = e.state.read().await.configs[0].expires_at.timestamp();

        let html = panel(Some(mr.clone())).await;
        let live = format!(
            "**`$150.00` ~ `500` Yes** @`30¢`\n&#62; Depth **`$500.00`** · **`vol off`** · expires &#60;t:{exp}:R&#62;\n&#62; Zone: **no**"
        );
        assert!(html.contains(&text(&live)), "{html}");
        // The panel itself shows the saved label; the copied text never does.
        let copied = html.split("data-copy-discord=\"").nth(1).and_then(|s| s.split('"').next()).unwrap_or("");
        assert!(!copied.contains("leg a") && !copied.contains("/event/x"), "{copied}");

        e.state.write().await.configs[0].paused = true;
        e.state.write().await.order_status.insert("a".into(), OrderStatus::Idle);
        let html = panel(Some(mr.clone())).await;
        let paused = format!(
            "**`$150.00` Yes** _paused_\n&#62; Depth **`$500.00`** · **`vol off`** · expires &#60;t:{exp}:R&#62;\n&#62; Zone: **no**"
        );
        assert!(html.contains(&text(&paused)), "{html}");

        // Another market's page, or none resolved: no text from this panel.
        let other = MarketRef { condition_id: "0xother".into(), ..mr };
        assert!(!panel(Some(other)).await.contains("data-copy-discord"));
        assert!(!panel(None).await.contains("data-copy-discord"));
    }

    /// The `<input ...>` tag with this id.
    fn input_tag<'a>(html: &'a str, id: &str) -> &'a str {
        let at = html.find(&format!("id=\"{id}\"")).unwrap();
        let start = html[..at].rfind("<input").unwrap();
        let end = at + html[at..].find('>').unwrap();
        &html[start..=end]
    }

    /// No bid is picked when a market opens: "Your bid" is empty (so the book
    /// shows no "YOUR BID"), with the suggested price as its placeholder.
    #[test]
    fn the_market_view_opens_with_no_bid_picked() {
        let html = market_view_page("89.9");
        let price = input_tag(&html, "price");
        assert!(!price.contains("value="), "{price}");
        assert!(price.contains("placeholder=\"89.9\""), "{price}");
        assert!(price.contains("required"), "{price}");
        // Each outcome still carries its own suggestion for the Yes/No switch.
        assert_eq!(html.matches("data-default-price=\"89.9\"").count(), 2, "{html}");
    }

    /// The rest of the form keeps its prefilled values.
    #[test]
    fn the_market_view_still_prefills_the_size() {
        let html = market_view_page("89.9");
        assert!(input_tag(&html, "order_size").contains("value=\"100\""));
    }

    /// The market page `text` opens when pasted, today's best bid on Yes
    /// at `best_bid`: the page's own steps after the market and book are
    /// loaded (here a fixture market on a 0.1¢ tick and a fixture book).
    async fn pasted_view(text: &str, best_bid: Decimal) -> String {
        let env = crate::engine::test_support::env(Vec::new());
        let store = crate::creds::CredentialStore::open(env.dir.join("data")).unwrap();
        let state = WebState::new(Arc::new(store), Arc::clone(&env.state));
        let session = Session::new(None, Arc::new(state.sessions.clone()), None);
        let mr = MarketRef { tick_size: dec!(0.001), ..two_outcome_market() };
        let defaults = super::super::defaults::FormDefaults::default();
        let setup = setup_paste::parse(text).unwrap();
        // As the paste route: a link alone opens the page without a note.
        let fill = (!setup.link_only()).then(|| setup_paste::prefill(&setup, &mr, &defaults, Utc::now()));
        let choice = pasted_choice(ViewChoice { slug: "q".into(), side: 0, both: false }, fill.as_ref());
        let ask = best_bid + dec!(0.02);
        let book = market_data::BookSnapshot {
            bids: vec![(best_bid, dec!(100))],
            asks: vec![(ask, dec!(100))],
            best_bid: Some(best_bid),
            best_ask: Some(ask),
            tick_size: dec!(0.001),
            min_order_size: dec!(5),
        };
        let inputs = ViewInputs { choice, defaults, book: Some(book), mid: best_bid + dec!(0.01), fill };
        view_template(&state, &session, &mr, inputs).await.render().unwrap()
    }

    const PASTED_BOTH: &str = "```https://polymarket.com/event/q/q```\n\
        **`$150.00` ~ `330` YES** @`45.4¢`\n\
        > Depth **`$250.00`** · **`±5.0¢`** · no expiry\n\n\
        **`$150.00` ~ `300` No** _2.0¢ below bid_\n\
        > Depth **`$250.00`** · **`±5.0¢`** · no expiry\n\
        > Rewards: **`$1.14`** · Zone: **yes**";

    /// A pasted setup fills Start farming: outcome, Both sides with the summed
    /// size, the bid, the safeguards and the zone switch, with a note saying
    /// so. It only fills the form: Start is still the user's to press.
    #[tokio::test]
    async fn a_pasted_setup_fills_the_start_form() {
        let html = pasted_view(PASTED_BOTH, dec!(0.46)).await;
        assert!(input_tag(&html, "price").contains(r#"value="45.4""#), "{html}");
        assert!(input_tag(&html, "order_size").contains(r#"value="300""#), "{html}");
        assert!(input_tag(&html, "min_depth_usd").contains(r#"value="250""#), "{html}");
        assert!(input_tag(&html, "max_volatility_cents").contains(r#"value="5""#), "{html}");
        assert!(html.contains(r#"id="f-sides" value="both""#) && html.contains(r#"id="f-side" value="0""#), "{html}");
        assert!(html.contains(r#"<option value="never" selected>"#), "{html}");
        assert!(html.contains(r#"name="zone_on" value="true" checked"#), "{html}");
        assert!(html.contains(r#"name="zone_shown" value="false""#), "the switch is still sent as a change: {html}");
        let note = html.split_once(r#"id="paste-note""#).unwrap().1.split_once("</div>").unwrap().0;
        for part in ["Both sides", "Size $300", "Bid 45.4¢", "Never expires", "Reward-zone fallback on"] {
            assert!(note.contains(part), "{part}: {note}");
        }
        assert!(!html.contains("paste-bid-warning"), "below the best bid: {html}");
        assert!(html.contains(r#"<button class="btn primary block" type="submit">Start farming</button>"#));
    }

    /// At or above today's best bid, the pasted bid is warned about next to
    /// Your bid; the form is otherwise the same.
    #[tokio::test]
    async fn a_pasted_bid_at_the_best_bid_is_warned_about() {
        for best_bid in [dec!(0.454), dec!(0.45)] {
            let html = pasted_view(PASTED_BOTH, best_bid).await;
            let best = market_data::exact_cents(best_bid, dec!(0.001));
            let warning = format!("Best bid is now {best}¢; your friend&#39;s 45.4¢ would be at the top of the book.");
            assert!(html.contains(&warning), "{html}");
            assert!(input_tag(&html, "price").contains(r#"value="45.4""#), "{html}");
        }
    }

    /// A link with only unreadable lines after it says so: nothing applied.
    #[tokio::test]
    async fn a_link_with_only_unreadable_lines_says_nothing_was_applied() {
        let html = pasted_view("https://polymarket.com/event/q/q\nnonsense here", dec!(0.454)).await;
        let note = html.split_once(r#"id="paste-note""#).map(|(_, n)| n).unwrap_or_default();
        assert!(
            note.contains("No setup values were applied.") && note.contains("Line 2 couldn&#39;t be read."),
            "{html}"
        );
        assert!(!note.contains("nonsense"), "{note}");
        assert!(!input_tag(&html, "price").contains("value="), "{html}");
    }

    /// Legs copied from another market are not applied here.
    #[tokio::test]
    async fn a_setup_from_another_market_is_not_applied() {
        let other = PASTED_BOTH.replace("/event/q/q", "/event/q/other");
        let html = pasted_view(&other, dec!(0.46)).await;
        assert!(html.contains("No setup values were applied.") && html.contains("wasn&#39;t applied"), "{html}");
        assert!(!input_tag(&html, "price").contains("value="), "{html}");
        assert!(input_tag(&html, "order_size").contains(r#"value="100""#), "{html}");
    }

    /// A pasted link alone opens the page as a typed link does.
    #[tokio::test]
    async fn a_pasted_link_alone_fills_nothing() {
        let html = pasted_view("https://polymarket.com/event/q/q", dec!(0.454)).await;
        assert!(!html.contains("paste-note") && !html.contains("paste-bid-warning"), "{html}");
        assert!(!input_tag(&html, "price").contains("value="), "{html}");
        assert!(input_tag(&html, "order_size").contains(r#"value="100""#), "{html}");
    }

    fn two_outcome_market() -> MarketRef {
        MarketRef {
            condition_id: format!("0x{}", "ab".repeat(32)),
            question: "Q?".into(),
            group_item_title: None,
            market_slug: "q".into(),
            event_slug: "q".into(),
            image: None,
            outcomes: vec!["Yes".into(), "No".into()],
            token_ids: vec!["1".into(), "2".into()],
            outcome_prices: vec![dec!(0.4), dec!(0.6)],
            tick_size: dec!(0.01),
            rewards_min_size: None,
            rewards_max_spread: None,
            reward_pool: dec!(0),
            volume_24hr: None,
            liquidity: None,
            last_trade_price: None,
            one_day_price_change: None,
            end_date: None,
        }
    }

    /// A web state whose book hub never connects (books come from `feed`).
    fn offline_book_state() -> (WebState, crate::engine::test_support::Env) {
        let env = crate::engine::test_support::env(Vec::new());
        let store = crate::creds::CredentialStore::open(env.dir.join("data")).unwrap();
        let mut state = WebState::new(Arc::new(store), Arc::clone(&env.state));
        state.book_hub = super::super::book_hub::BookHub::offline();
        (state, env)
    }

    /// Polymarket's `book` message for `token`: one bid and one ask.
    fn ws_book(token: &str, bid: &str, ask: &str) -> String {
        format!(
            r#"{{"event_type":"book","asset_id":"{token}","bids":[{{"price":"{bid}","size":"100"}}],"asks":[{{"price":"{ask}","size":"100"}}]}}"#
        )
    }

    /// The book stream as the browser reads it: the SSE body, event by event.
    struct SseReader {
        body: axum::body::BodyDataStream,
        buf: String,
    }

    impl SseReader {
        fn new(events: impl Stream<Item = Result<Event, std::convert::Infallible>> + Send + 'static) -> Self {
            Self { body: Sse::new(events).into_response().into_body().into_data_stream(), buf: String::new() }
        }

        /// Every event (name, data) sent until `quiet` passes without one.
        async fn events(&mut self, quiet: Duration) -> Vec<(String, String)> {
            let mut out = Vec::new();
            loop {
                while let Some(end) = self.buf.find("\n\n") {
                    let raw: String = self.buf.drain(..end + 2).collect();
                    let (mut name, mut data) = (String::from("message"), String::new());
                    for line in raw.lines() {
                        if let Some(v) = line.strip_prefix("event:") {
                            name = v.trim_start().to_string();
                        } else if let Some(v) = line.strip_prefix("data:") {
                            data.push_str(v.strip_prefix(' ').unwrap_or(v));
                        }
                    }
                    out.push((name, data));
                }
                match tokio::time::timeout(quiet, futures_util::StreamExt::next(&mut self.body)).await {
                    Ok(Some(Ok(chunk))) => self.buf.push_str(std::str::from_utf8(&chunk).unwrap()),
                    _ => return out,
                }
            }
        }
    }

    /// Each `ladder` event's outcome and ladder html; other events by name only.
    fn ladders(events: &[(String, String)]) -> Vec<Result<(usize, String), String>> {
        events
            .iter()
            .map(|(name, data)| {
                let v: Option<serde_json::Value> =
                    (name == "ladder").then(|| serde_json::from_str(data).ok()).flatten();
                match v.as_ref().and_then(|v| Some((v["side"].as_u64()?, v["html"].as_str()?))) {
                    Some((side, html)) => Ok((usize::try_from(side).unwrap(), html.to_string())),
                    None => Err(name.clone()),
                }
            })
            .collect()
    }

    /// One stream on a binary market holds both outcomes' tokens in the book
    /// hub and sends each outcome's ladder, the asked one first, so the page
    /// can switch Yes/No from what it already holds. Dropping the stream
    /// releases both.
    #[tokio::test]
    async fn book_stream_sends_both_outcomes_and_holds_both_tokens() {
        for (asked, order) in [(0, [0, 1]), (1, [1, 0])] {
            let (state, _env) = offline_book_state();
            let hub = state.book_hub.clone();
            hub.feed(&ws_book("1", "0.4", "0.42"));
            hub.feed(&ws_book("2", "0.58", "0.6"));
            let mut sse = SseReader::new(book_events(state, Some(Arc::new(two_outcome_market())), asked, dec!(0.01)));

            let got = ladders(&sse.events(Duration::from_millis(800)).await);
            let sides: Vec<Result<usize, String>> =
                got.iter().map(|l| l.as_ref().map(|l| l.0).map_err(Clone::clone)).collect();
            let held = (hub.watchers("1"), hub.watchers("2"));
            assert_eq!((sides, held), (order.map(Ok).to_vec(), (1, 1)), "asked side {asked}: (events, watchers)");
            for (side, html) in got.into_iter().flatten() {
                let bid = if side == 0 { "0.4" } else { "0.58" };
                assert!(html.contains(&format!(r#"data-bb="{bid}""#)), "side {side}: {html}");
            }

            drop(sse);
            assert_eq!((hub.watchers("1"), hub.watchers("2")), (0, 0), "closing the stream releases both tokens");
        }
    }

    /// After the first ladders, a change on one outcome's book re-renders
    /// only that outcome.
    #[tokio::test]
    async fn book_stream_renders_only_the_outcome_that_changed() {
        let (state, _env) = offline_book_state();
        let hub = state.book_hub.clone();
        hub.feed(&ws_book("1", "0.4", "0.42"));
        hub.feed(&ws_book("2", "0.58", "0.6"));
        let mut sse = SseReader::new(book_events(state, Some(Arc::new(two_outcome_market())), 0, dec!(0.01)));
        assert_eq!(ladders(&sse.events(Duration::from_millis(800)).await).len(), 2);

        hub.feed(
            r#"{"event_type":"price_change","price_changes":[
            {"asset_id":"2","price":"0.59","size":"5","side":"BUY","best_bid":"0.59","best_ask":"0.6"}]}"#,
        );
        let got = ladders(&sse.events(Duration::from_millis(800)).await);
        assert_eq!(got.len(), 1, "one ladder: {got:?}");
        let (side, html) = got.into_iter().next().unwrap().unwrap();
        assert_eq!(side, 1);
        assert!(html.contains(r#"data-bb="0.59""#), "{html}");
    }

    /// A market with one token streams that outcome only.
    #[tokio::test]
    async fn book_stream_on_one_token_sends_that_outcome_only() {
        let (state, _env) = offline_book_state();
        let hub = state.book_hub.clone();
        hub.feed(&ws_book("1", "0.4", "0.42"));
        let mr = MarketRef { outcomes: vec!["Yes".into()], token_ids: vec!["1".into()], ..two_outcome_market() };
        let mut sse = SseReader::new(book_events(state, Some(Arc::new(mr)), 0, dec!(0.01)));
        let got = ladders(&sse.events(Duration::from_millis(800)).await);
        assert_eq!(got.into_iter().map(|l| l.map(|l| l.0)).collect::<Vec<_>>(), [Ok(0)]);
        assert_eq!(hub.watchers("1"), 1);
    }

    /// A one-sided book on the stream is priced from what the hub holds, never
    /// a network midpoint: one minus the other outcome's live midpoint, else
    /// Gamma's outcome price. The token ids can't be sent to the CLOB, so a
    /// network midpoint would fail at once and land on Gamma's price (0.4).
    #[tokio::test]
    async fn book_stream_prices_a_one_sided_book_from_the_other_outcome() {
        let mr = Arc::new(MarketRef { token_ids: vec!["yes-token".into(), "no-token".into()], ..two_outcome_market() });
        let only_bids =
            r#"{"event_type":"book","asset_id":"yes-token","bids":[{"price":"0.66","size":"100"}],"asks":[]}"#;

        let (state, _env) = offline_book_state();
        state.book_hub.feed(only_bids);
        state.book_hub.feed(&ws_book("no-token", "0.3", "0.32"));
        let mut sse = SseReader::new(book_events(state, Some(Arc::clone(&mr)), 0, dec!(0.01)));
        let got = ladders(&sse.events(Duration::from_millis(800)).await);
        let (side, html) = got[0].clone().unwrap();
        assert_eq!(side, 0);
        assert!(html.contains(r#"data-mid="0.69""#), "1 - No's 0.31 midpoint: {html}");

        // The other outcome one-sided too: Gamma's price for this outcome.
        let (state, _env) = offline_book_state();
        state.book_hub.feed(only_bids);
        state
            .book_hub
            .feed(r#"{"event_type":"book","asset_id":"no-token","bids":[],"asks":[{"price":"0.32","size":"100"}]}"#);
        let mut sse = SseReader::new(book_events(state, Some(mr), 0, dec!(0.01)));
        let got = ladders(&sse.events(Duration::from_millis(800)).await);
        let (side, html) = got[0].clone().unwrap();
        assert_eq!(side, 0);
        assert!(html.contains(r#"data-mid="0.4""#), "Gamma's price: {html}");
    }

    /// The REST ladder prices a one-sided book as the stream does, so a
    /// switch's refresh never moves the midpoint: one minus the other
    /// outcome's live midpoint. (As above, these token ids make any network
    /// midpoint fail at once and land on Gamma's 0.4.)
    #[tokio::test]
    async fn rest_book_prices_a_one_sided_book_as_the_stream_does() {
        let mr = MarketRef { token_ids: vec!["yes-token".into(), "no-token".into()], ..two_outcome_market() };
        let (state, _env) = offline_book_state();
        state
            .book_hub
            .feed(r#"{"event_type":"book","asset_id":"yes-token","bids":[{"price":"0.66","size":"100"}],"asks":[]}"#);
        state.book_hub.feed(&ws_book("no-token", "0.3", "0.32"));
        let one_sided = book_fragment(&state, &mr, 0, dec!(0.01)).await.0;
        assert!(one_sided.contains(r#"data-bb="0.66""#), "{one_sided}");
        assert!(one_sided.contains(r#"data-mid="0.69""#), "1 - No's 0.31 midpoint: {one_sided}");
    }

    /// Each outcome's ladder gets your live orders on it, every order of
    /// yours resting on its book (as the engine counts them, never depth
    /// ahead), and your live orders on the other outcome with its label (they
    /// rest on this book's asks).
    #[test]
    fn each_outcomes_ladder_gets_your_orders_on_both_outcomes() {
        use crate::engine::test_support::leg;
        use crate::engine::ws_manager::PlacedOrder;
        let mr = two_outcome_market(); // Yes = token "1", No = token "2"
        let mut s = AppState::new(std::env::temp_dir().join("polyfarmer-unused-markets.json"));
        let on = |id: &str, token: &str| MarketConfig { token_id: token.into(), ..leg(id, dec!(0.01)) };
        s.configs = vec![on("y", "1"), on("y2", "1"), on("n", "2")];
        let live = |order_id: &str, price| OrderStatus::Live { order_id: order_id.into(), price };
        s.order_status.insert("y".into(), live("oy", dec!(0.38)));
        s.order_status.insert("y2".into(), OrderStatus::Placing { price: dec!(0.39) });
        s.order_status.insert("n".into(), live("on", dec!(0.55)));
        let placed = |token: &str, price, usd| PlacedOrder { token_id: token.into(), price, usd, released_at: None };
        s.placed_orders.insert("oy".into(), placed("1", dec!(0.38), dec!(150)));
        s.placed_orders.insert("on".into(), placed("2", dec!(0.55), dec!(150)));

        let yes = your_orders(&s, &mr, 0);
        assert_eq!(yes.live, vec![dec!(0.38)]);
        assert_eq!(yes.resting, crate::engine::pairing::own_orders(&s, "1"));
        assert_eq!(yes.resting.len(), 2, "the order being placed rests too");
        assert_eq!((yes.other_label.as_str(), yes.other_live.as_slice()), ("No", &[dec!(0.55)][..]));

        let no = your_orders(&s, &mr, 1);
        assert_eq!(no.live, vec![dec!(0.55)]);
        assert_eq!(no.resting, vec![(dec!(0.55), dec!(150))]);
        assert_eq!((no.other_label.as_str(), no.other_live.as_slice()), ("Yes", &[dec!(0.38)][..]));
    }

    fn book_at(best_bid: Decimal, min_order_size: Decimal) -> market_data::BookSnapshot {
        market_data::BookSnapshot {
            bids: vec![(best_bid, dec!(100))],
            asks: vec![],
            best_bid: Some(best_bid),
            best_ask: None,
            tick_size: dec!(0.01),
            min_order_size,
        }
    }

    fn start_settings(distance: Decimal, per_side: Decimal) -> StartSettings {
        StartSettings {
            distance,
            min_depth_between: dec!(0),
            order_size: per_side,
            expires_at: Utc::now() + chrono::Duration::days(7),
            max_volatility: None,
        }
    }

    /// Polymarket rejects an order under the market's minimum size (5 shares
    /// here), so Start refuses one before saving, checking each side at the
    /// price it would rest at and naming the per-side size that would do.
    #[test]
    fn start_refuses_a_per_side_size_below_the_minimum_order() {
        let mr = two_outcome_market();
        // Both sides at $2 ($1 per side), 2¢ below 40¢ and 62¢ best bids: 38¢ and 60¢.
        let (yes, no) = (book_at(dec!(0.40), dec!(5)), book_at(dec!(0.62), dec!(5)));
        let refusal = start_configs(&mr, 0, &yes, Some(&no), &start_settings(dec!(0.02), dec!(1))).unwrap_err();
        assert_eq!(
            refusal,
            "Too small for this market: $1.00 per side is 1.6 shares of No at 60¢; Polymarket's minimum order is 5 \
             shares. Enter at least $6.00 (split across both sides)."
        );

        // One side is big enough, the other isn't: $2.50 is 6.5 Yes shares but 4.1 No shares.
        let refusal = start_configs(&mr, 0, &yes, Some(&no), &start_settings(dec!(0.02), dec!(2.5))).unwrap_err();
        assert!(refusal.contains("$2.50 per side is 4.1 shares of No at 60¢"), "{refusal}");
        assert!(refusal.ends_with("Enter at least $6.00 (split across both sides)."), "{refusal}");

        // One side only.
        let refusal = start_configs(&mr, 0, &yes, None, &start_settings(dec!(0.02), dec!(1))).unwrap_err();
        assert!(refusal.contains("$1.00 per side is 2.6 shares of Yes at 38¢"), "{refusal}");
        assert!(refusal.ends_with("Enter at least $1.90."), "{refusal}");

        // A decimal price: 38.25¢ on a 0.1¢ tick rests at 38.2¢.
        let fine_tick = MarketRef { tick_size: dec!(0.001), ..two_outcome_market() };
        let refusal =
            start_configs(&fine_tick, 0, &book_at(dec!(0.402), dec!(5)), None, &start_settings(dec!(0.0195), dec!(1)))
                .unwrap_err();
        assert_eq!(
            refusal,
            "Too small for this market: $1.00 per side is 2.6 shares of Yes at 38.2¢; Polymarket's minimum order is 5 \
             shares. Enter at least $1.91."
        );
    }

    /// The amount a refusal says to enter, as typed in the form's size box.
    fn amount_to_enter(refusal: &str) -> Decimal {
        let after = refusal.split("Enter at least $").nth(1).unwrap();
        // "$1.90." or "$3.82 (split…": the amount, without the sentence's full stop.
        after.split_whitespace().next().unwrap().trim_end_matches('.').parse().unwrap()
    }

    /// Entering the amount a refusal names starts the farm: for both sides the
    /// form's size is the total, so it covers each side's minimum once split.
    #[test]
    fn the_amount_a_too_small_refusal_names_is_enough() {
        let fine_tick = MarketRef { tick_size: dec!(0.001), ..two_outcome_market() };
        let mr = two_outcome_market();
        let cases = [
            // (market, chosen side's book, other side's book, distance, total typed)
            (&fine_tick, book_at(dec!(0.402), dec!(5)), Some(book_at(dec!(0.402), dec!(5))), dec!(0.0195), dec!(2)),
            (&fine_tick, book_at(dec!(0.402), dec!(5)), None, dec!(0.0195), dec!(1)),
            (&mr, book_at(dec!(0.40), dec!(5)), Some(book_at(dec!(0.62), dec!(5))), dec!(0.02), dec!(5)),
            (&mr, book_at(dec!(0.40), dec!(5)), None, dec!(0.02), dec!(1)),
        ];
        for (market, book, other, distance, typed) in cases {
            let per_side = |total: Decimal| if other.is_some() { total / dec!(2) } else { total };
            let refusal = start_configs(market, 0, &book, other.as_ref(), &start_settings(distance, per_side(typed)))
                .unwrap_err();
            let enter = amount_to_enter(&refusal);
            if other.is_some() {
                assert!(refusal.ends_with("(split across both sides)."), "{refusal}");
            }
            let started = start_configs(market, 0, &book, other.as_ref(), &start_settings(distance, per_side(enter)));
            assert!(started.is_ok(), "entering ${enter} after {refusal:?} must start: {started:?}");
        }
        // The decimal-price example, both sides: $1.91 per side.
        let both = start_configs(
            &fine_tick,
            0,
            &book_at(dec!(0.402), dec!(5)),
            Some(&book_at(dec!(0.402), dec!(5))),
            &start_settings(dec!(0.0195), dec!(1)),
        )
        .unwrap_err();
        assert!(both.ends_with("Enter at least $3.82 (split across both sides)."), "{both}");
    }

    #[test]
    fn start_accepts_a_per_side_size_at_the_minimum_order() {
        let mr = two_outcome_market();
        let (yes, no) = (book_at(dec!(0.40), dec!(5)), book_at(dec!(0.62), dec!(5)));
        // Exactly 5 shares at 38¢ and at 60¢.
        let one = start_configs(&mr, 0, &yes, None, &start_settings(dec!(0.02), dec!(1.90))).unwrap();
        assert_eq!(one.len(), 1);
        let both = start_configs(&mr, 0, &yes, Some(&no), &start_settings(dec!(0.02), dec!(3))).unwrap();
        assert_eq!(both.len(), 2);
        // The decimal-price suggestion is enough: $1.91 at 38.2¢ is 5 shares.
        let fine_tick = MarketRef { tick_size: dec!(0.001), ..two_outcome_market() };
        let at_min = start_configs(
            &fine_tick,
            0,
            &book_at(dec!(0.402), dec!(5)),
            None,
            &start_settings(dec!(0.0195), dec!(1.91)),
        );
        assert!(at_min.is_ok(), "{at_min:?}");
        // No minimum in the book (0): nothing to check.
        let no_min = start_configs(&mr, 0, &book_at(dec!(0.40), dec!(0)), None, &start_settings(dec!(0.02), dec!(1)));
        assert!(no_min.is_ok(), "{no_min:?}");
    }

    /// A bid at the best bid is refused and a bid at the midpoint says so, on
    /// any tick (the shown distances have the tick's decimals: "0", "0.00").
    #[test]
    fn the_preview_flags_a_bid_at_the_best_bid_and_at_the_midpoint() {
        for (tick, bb, ba) in [(dec!(0.01), dec!(0.40), dec!(0.42)), (dec!(0.0001), dec!(0.4), dec!(0.4002))] {
            let mr = MarketRef { tick_size: tick, ..two_outcome_market() };
            let book = market_data::BookSnapshot {
                bids: vec![(bb, dec!(1000))],
                asks: vec![(ba, dec!(1000))],
                best_bid: Some(bb),
                best_ask: Some(ba),
                tick_size: tick,
                min_order_size: dec!(5),
            };
            let mid = (bb + ba) / dec!(2);
            let html = |price| placement_preview(&mr, 0, &book, mid, price, dec!(100), false).render().unwrap();
            let at_bid = html(bb);
            assert!(at_bid.contains("at or above it: must be below"), "{tick}: {at_bid}");
            assert!(!at_bid.contains("Pegged below best bid"), "{tick}: {at_bid}");
            let at_mid = html(mid);
            assert!(at_mid.contains("at the midpoint") && !at_mid.contains("under mid"), "{tick}: {at_mid}");
            // Below the best bid: pegged, and under the mid by the real distance.
            let below = html(bb - tick);
            assert!(below.contains("Pegged below best bid") && below.contains("under mid"), "{tick}: {below}");
        }
    }

    /// A trade's price keeps every digit to 0.001¢, with no padded digit.
    #[test]
    fn a_trade_price_keeps_its_real_digits() {
        let mr = MarketRef { tick_size: dec!(0.0001), ..two_outcome_market() };
        let trade = market_flow::Trade {
            wallet: String::new(),
            name: "a".into(),
            side: market_flow::Side::Buy,
            outcome_index: 0,
            shares: dec!(10),
            price: dec!(0.9637),
            timestamp: 1_795_170_038,
        };
        assert_eq!(trade_rows(&mr, &[trade])[0].price, "96.37");
    }

    /// Holders are valued at their own outcome's mid; names from Polymarket are
    /// escaped, and only a well-formed wallet becomes a profile link.
    #[test]
    fn holders_and_trades_render_safely() {
        let mr = two_outcome_market();
        let wallet = "0x25ff40795e25bb5f2a8dcc26f134ea81e224e0cf".to_string();
        let data = vec![
            market_flow::OutcomeHolders {
                outcome_index: 1,
                holders: vec![market_flow::Holder {
                    wallet: String::new(),
                    name: "<img src=x>".into(),
                    shares: dec!(1000),
                }],
            },
            market_flow::OutcomeHolders {
                outcome_index: 0,
                holders: vec![market_flow::Holder { wallet: wallet.clone(), name: "bob".into(), shares: dec!(2500) }],
            },
        ];
        let cols = holder_columns(&mr, [dec!(0.4), dec!(0.6)], &data);
        assert_eq!((cols[0].label.as_str(), cols[1].label.as_str()), ("Yes", "No"));
        assert_eq!((cols[0].rows[0].value.as_str(), cols[1].rows[0].value.as_str()), ("$1.0k", "$600"));
        assert_eq!(cols[0].mid_cents, "40");
        let html = HoldersTemplate { error: None, columns: cols }.render().unwrap();
        assert!(!html.contains("<img"), "{html}");
        assert!(html.contains("&#60;img src=x&#62;") || html.contains("&lt;img src=x&gt;"), "{html}");
        assert_eq!(html.matches("https://polymarket.com/profile/").count(), 1);
        assert!(html.contains(&format!("https://polymarket.com/profile/{wallet}")));

        let trades = vec![market_flow::Trade {
            wallet: String::new(),
            name: "\"><script>".into(),
            side: market_flow::Side::Sell,
            outcome_index: 1,
            shares: dec!(7197.01),
            price: dec!(0.96374),
            timestamp: 1_795_170_038,
        }];
        let rows = trade_rows(&mr, &trades);
        assert_eq!((rows[0].outcome.as_str(), rows[0].price.as_str(), rows[0].usd.as_str()), ("No", "96.374", "$6.9k"));
        assert!(!rows[0].buy && rows[0].ts_iso.starts_with("2026-11-"));
        let html = TradesTemplate { filter: "$1k+".into(), rows: &rows, ..Default::default() }.render().unwrap();
        assert!(!html.contains("<script>") && html.contains("SELL"), "{html}");
        let empty = TradesTemplate { filter: "$100k+".into(), ..Default::default() }.render().unwrap();
        assert!(empty.contains("No $100k+ trades"), "{empty}");
    }

    #[test]
    fn min_depth_is_parsed_as_usd_not_cents() {
        // The quoter compares min_depth_between to USDC notional — "500" must mean
        // $500. The full bounds tests live in web/input.rs.
        assert_eq!(input::depth_usd("500"), Ok(dec!(500)));
        assert_eq!(input::depth_usd("$1,250.50"), Ok(dec!(1250.50)));
    }

    #[test]
    fn end_dates_in_both_formats() {
        assert!(parse_end_date("2029-01-01 04:59:00+00").is_some());
        assert!(parse_end_date("2029-01-01T04:59:00Z").is_some());
        assert!(parse_end_date("soon").is_none());
    }

    #[test]
    fn event_urls() {
        assert_eq!(poly_event_url("ev", "mk"), "https://polymarket.com/event/ev/mk");
        assert_eq!(poly_event_url("mk", "mk"), "https://polymarket.com/event/mk");
    }

    /// Only a slug Polymarket could have is looked up: a `<script>` or a path
    /// would get Cloudflare's HTML error page back, so it is refused here.
    #[test]
    fn only_a_slug_polymarket_could_have_is_looked_up() {
        for slug in ["will-x-happen", "a_b-2", &"x".repeat(200)] {
            assert!(usable_slug(slug), "{slug}");
        }
        for slug in ["", "<script>", "a/b", "../../logout", "a b", "a?b=1", &"x".repeat(201)] {
            assert!(!usable_slug(slug), "{slug}");
        }
    }

    /// A market Polymarket doesn't have is named as the paste box does; any
    /// other failure says what Polymarket answered, never its body.
    #[test]
    fn a_market_that_cannot_load_says_why_in_plain_words() {
        let not_found = r#"Status: error(404 Not Found) making GET call to /markets/slug/no-such with {"type":"not found error","error":"id not found"}"#;
        assert_eq!(market_load_error("no-such", not_found), "Polymarket has no market called \"no-such\".");
        let blocked =
            "Status: error(403 Forbidden) making GET call to /markets/slug/x with <html><body>blocked</body></html>";
        assert_eq!(
            market_load_error("x", blocked),
            "Could not load this market: Polymarket returned an error (403 Forbidden)"
        );
        let ours = "market is not a tradeable binary market (outcomes/tokens != 2)";
        assert_eq!(market_load_error("x", ours), format!("Could not load this market: {ours}"));
    }

    #[test]
    fn sanitize_market_url_strips_control_chars_and_validates_scheme() {
        // Happy path: a plain https URL survives unchanged (apart from surrounding whitespace).
        let clean = sanitize_market_url("  https://polymarket.com/event/2024-elections/donald-trump  ").unwrap();
        assert_eq!(clean, "https://polymarket.com/event/2024-elections/donald-trump");

        // Control characters (NUL, BEL, ESC, newline) embedded by a paste are removed.
        let with_ctrl = sanitize_market_url("https://polymarket.com/event/\u{0007}trump\u{001b}").unwrap();
        assert_eq!(with_ctrl, "https://polymarket.com/event/trump");

        // Tab is a control char and gets stripped too — the slug extractor relies
        // on `/event/<slug>` splitting on `/`, so a stray tab mid-slug would
        // otherwise produce a phantom slug.
        let with_tab = sanitize_market_url("https://polymarket.com/event/tru\tmp").unwrap();
        assert_eq!(with_tab, "https://polymarket.com/event/trump");

        // `\trump`: the tab precedes "rump", so the cleaned slug is "rump",
        // not "rtrump".
        let leading_tab = sanitize_market_url("https://polymarket.com/event/\trump").unwrap();
        assert_eq!(leading_tab, "https://polymarket.com/event/rump");

        // Share links: query strings and fragments are stripped before the
        // slug extractor sees them (e.g. Polymarket ?tid= tracking params).
        let with_query = sanitize_market_url("https://polymarket.com/event/some-market?tid=123").unwrap();
        assert_eq!(with_query, "https://polymarket.com/event/some-market");
        let with_frag = sanitize_market_url("https://polymarket.com/event/some-market#top").unwrap();
        assert_eq!(with_frag, "https://polymarket.com/event/some-market");
        // Everything from the first '?' or '#' goes, whatever order they appear in.
        let with_both = sanitize_market_url("https://polymarket.com/event/x?a=1#b").unwrap();
        assert_eq!(with_both, "https://polymarket.com/event/x");
        // Control characters and query strings combined.
        let mixed = sanitize_market_url("https://polymarket.com/event/\trump?src=share\n").unwrap();
        assert_eq!(mixed, "https://polymarket.com/event/rump");

        // A bare slug is read as an event page link.
        assert_eq!(
            sanitize_market_url(" lol-blg-gen-2026-11-14 ").unwrap(),
            "https://polymarket.com/event/lol-blg-gen-2026-11-14"
        );
        // A share link: query and fragment dropped, path kept.
        assert_eq!(
            sanitize_market_url(
                "https://polymarket.com/esports/league-of-legends/worlds/lol-blg-gen-2026-11-14?r=earnfees#L97Nndk"
            )
            .unwrap(),
            "https://polymarket.com/esports/league-of-legends/worlds/lol-blg-gen-2026-11-14"
        );

        // Empty / whitespace-only input is rejected before the network call.
        assert!(sanitize_market_url("").is_err());
        assert!(sanitize_market_url("   \n\t  ").is_err());

        // Only http(s) schemes are accepted.
        assert!(sanitize_market_url("javascript:alert(1)").is_err());
        assert!(sanitize_market_url("file:///etc/passwd").is_err());
        assert!(sanitize_market_url("data:text/html,<script>").is_err());

        // http (not just https) is accepted — only the extracted slug, not the
        // pasted URL, is ever sent to Gamma.
        assert!(sanitize_market_url("http:polymarket.com/event/x").is_ok());

        // A dotted head is a host:port, not a scheme — accepted and normalised.
        let host_port = sanitize_market_url("polymarket.com:443").unwrap();
        assert_eq!(host_port, "https://polymarket.com:443");
        assert!(sanitize_market_url("http://polymarket.com/event/x").is_ok());
        // Scheme matching is case-insensitive.
        assert!(sanitize_market_url("HTTPS://polymarket.com/event/x").is_ok());

        // Scheme-less URLs are accepted and prepended with https://.
        let schemeless = sanitize_market_url("polymarket.com/event/some-market").unwrap();
        assert_eq!(schemeless, "https://polymarket.com/event/some-market");

        // Scheme-less with trailing slash is normalised.
        let with_slash = sanitize_market_url("polymarket.com/event/x/").unwrap();
        assert_eq!(with_slash, "https://polymarket.com/event/x/");
    }

    #[test]
    fn pasted_text_is_read_as_a_dashboard_market_a_polymarket_link_or_words() {
        let dash = |s: &str| Ok(Pasted::DashboardSlug(s.to_string()));
        assert_eq!(read_pasted("http://friends-box:8080/markets/view?slug=will-x"), dash("will-x"));
        assert_eq!(read_pasted("HTTPS://FRIEND.example:1/markets/view/?a=1&slug=will-x#b"), dash("will-x"));
        assert!(read_pasted("http://friends-box/markets/view?slug=%3Cb%3E").is_err());
        assert!(read_pasted("http://friends-box/markets/view").is_err());

        // Polymarket links and bare slugs read exactly as the sanitizer reads them.
        for link in [
            "https://polymarket.com/event/2024-elections/donald-trump",
            "polymarket.com/event/some-market?tid=1",
            " lol-blg-gen-2026-11-14 ",
            "//evil.com/markets/view?slug=x",
            "https://polymarket.com/sports/nba/nba-chi-min-2026-11-14",
        ] {
            assert_eq!(read_pasted(link), sanitize_market_url(link).map(Pasted::PolymarketUrl), "{link}");
        }
        assert!(read_pasted("javascript:alert(1)").is_err());

        assert_eq!(read_pasted(" fed  rates\u{7} "), Ok(Pasted::Search("fed  rates".into())));
        assert_eq!(read_pasted("bitcoin?"), Ok(Pasted::Search("bitcoin?".into())));
        assert!(read_pasted(" \n ").is_err());
    }

    #[test]
    fn a_single_word_without_a_hyphen_searches_and_a_hyphenated_one_is_a_slug() {
        assert_eq!(read_pasted("bitcoin"), Ok(Pasted::Search("bitcoin".into())));
        assert_eq!(read_pasted(" Trump "), Ok(Pasted::Search("Trump".into())));
        assert_eq!(read_pasted("le_pen"), Ok(Pasted::Search("le_pen".into())));
        assert_eq!(
            read_pasted("will-x-happen"),
            Ok(Pasted::PolymarketUrl("https://polymarket.com/event/will-x-happen".into()))
        );
        assert_eq!(
            read_pasted("http://friends-box:8080/markets/view?slug=bitcoin"),
            Ok(Pasted::DashboardSlug("bitcoin".into()))
        );
    }

    #[test]
    fn a_polymarket_link_with_spaces_after_its_path_still_resolves() {
        let url = |s: &str| Ok(Pasted::PolymarketUrl(s.to_string()));
        assert_eq!(
            read_pasted("https://polymarket.com/event/will-x?ref=a b"),
            url("https://polymarket.com/event/will-x")
        );
        assert_eq!(read_pasted("polymarket.com/event/will-x#a b"), url("https://polymarket.com/event/will-x"));
        assert_eq!(read_pasted("WWW.Polymarket.com/event/will-x?a b"), url("https://WWW.Polymarket.com/event/will-x"));
        // Words that only look like they start with a scheme stay words.
        assert_eq!(read_pasted("trump: will he win"), Ok(Pasted::Search("trump: will he win".into())));
        assert_eq!(read_pasted("fed rates"), Ok(Pasted::Search("fed rates".into())));
    }

    #[test]
    fn secret_shaped_text_is_refused_and_ordinary_text_is_not() {
        let refused = Err("That looks like a key or secret, so it wasn't pasted.".to_string());
        let hex64 = "9f".repeat(32);
        for secret in [
            format!("0x{hex64}"),
            hex64.clone(),
            format!("key: 0X{} done", hex64.to_uppercase()),
            format!("https://polymarket.com/event/{hex64}"),
            format!("http://friends-box/markets/view?slug={hex64}"),
            format!("-----BEGIN {} KEY-----", "PRIVATE"),
            // A key split by a tab or a newline is still one key.
            format!("0x{}\t{}", &hex64[..32], &hex64[32..]),
            format!("{}\n{}", &hex64[..40], &hex64[40..]),
        ] {
            assert_eq!(read_pasted(&secret), refused, "{secret}");
        }
        let not_secret = [
            "will-x-happen",
            "will-the-fed-cut-rates-at-the-december-2026-meeting",
            "https://polymarket.com/event/bitcoinabovehundredthousandbyjune2027",
            "http://100.64.1.2:18080/markets/view?slug=will-x-happen",
            &"9f".repeat(19),
            "what will the fed do next year in rates",
            "Will the fed cut rates in december after the jobs report data",
            &["apple"; 13].join(" "),
        ];
        for text in not_secret {
            assert_ne!(read_pasted(text), refused, "{text}");
        }
        // Only keys are refused: seed-like words, long tokens and addresses search.
        let address = format!("0x{}", "9f".repeat(20));
        for words in [["apple"; 12].join(" "), ["zebra"; 24].join(" "), "Zq7".repeat(14), address] {
            assert_eq!(read_pasted(&words), Ok(Pasted::Search(words.clone())), "{words}");
        }
    }

    #[test]
    fn search_redirect_escapes_the_query() {
        assert_eq!(browse_search_path("a b&c=d/é"), "/markets/browse?q=a%20b%26c%3Dd%2F%C3%A9");
        assert_eq!(browse_search_path("x".repeat(500).as_str()).len(), "/markets/browse?q=".len() + 200);
    }

    #[test]
    fn browse_says_ended_for_listed_markets_past_their_end_date() {
        assert_eq!(browse_ends(Utc::now() - chrono::Duration::hours(1)), "ended");
        assert_eq!(browse_ends(Utc::now() + chrono::Duration::days(3) + chrono::Duration::minutes(5)), "3d 0h");
    }

    /// Polymarket sends the book spread as a price (0.03) and the reward
    /// zone in cents (2.5): "Spread now" is marked inside the zone only when
    /// the spread in cents is at most the zone.
    #[test]
    fn browse_marks_the_spread_inside_the_zone_in_the_same_units() {
        let row = |spread: &str, zone: &str| {
            let m: markets_browse::RewardsMultiMarket = serde_json::from_value(serde_json::json!({
                "condition_id": "0x1",
                "event_slug": "e",
                "market_slug": "m",
                "question": "Q?",
                "rewards_max_spread": zone,
                "rewards_min_size": "50",
                "spread": spread
            }))
            .unwrap();
            to_browse_row(m, &[])
        };
        assert!(row("0.02", "2.5").qualifies_now, "2¢ inside ±2.5¢");
        assert!(row("0.025", "2.5").qualifies_now, "2.5¢ on the edge counts");
        assert!(!row("0.03", "2.5").qualifies_now, "3¢ is wider than ±2.5¢");
        assert!(!row("0.10", "4.5").qualifies_now, "10¢ is wider than ±4.5¢");
        assert_eq!(row("0.03", "2.5").spread_now, "3¢");
    }

    /// A listed market's row names the market by its condition id, lowercase
    /// as the watchlist keeps ids, and is neither starred nor out of the
    /// rewards program until the page that shows it says so.
    #[test]
    fn a_browse_row_carries_the_market_id_and_starts_unwatched() {
        let id = format!("0x{}", "AB".repeat(32));
        let m: markets_browse::RewardsMultiMarket = serde_json::from_value(serde_json::json!({
            "condition_id": id,
            "event_slug": "e",
            "market_slug": "m",
            "question": "Q?",
            "rewards_max_spread": "3",
            "rewards_min_size": "50",
            "spread": "0.02"
        }))
        .unwrap();
        let row = to_browse_row(m, &[id.to_lowercase()]);
        assert_eq!(row.condition_id, id.to_lowercase());
        assert!(row.farming, "still matched to a farmed leg whatever the case");
        assert!(!row.watched && !row.rewards_ended);
    }

    /// Find Markets' filters, from the URL to the rendered results. The
    /// listing and Gamma are stand-ins: nothing here touches the network.
    mod browse_filters {
        use std::collections::HashMap;
        use std::future::{ready, Ready};
        use std::sync::{Arc, Mutex};

        use axum::response::Html;
        use rust_decimal_macros::dec;

        use super::super::{browse_key, browse_results_from, cached_page, url_component, BrowseParams, Tally, BROWSE};
        use crate::rewards::market_liquidity::Liquidity;
        use crate::rewards::markets_browse::{
            BrowseQuery, Category, Farmed, MinTimeLeft, RewardsMultiMarket, RewardsMultiResponse, ZeroRewards,
        };

        type Page = Arc<RewardsMultiResponse>;
        type Found = eyre::Result<HashMap<String, Liquidity>>;

        /// Listing row `i`, paying `pool` dollars a day (0: nothing).
        fn row(i: usize, pool: &str) -> RewardsMultiMarket {
            serde_json::from_value(serde_json::json!({
                "condition_id": format!("0x{i:064X}"),
                "event_slug": format!("filter-fixture-{i}"),
                "market_slug": format!("filter-fixture-{i}"),
                "question": format!("Filter fixture {i}?"),
                "rewards_max_spread": "4.5",
                "rewards_min_size": "20",
                "spread": "0.01",
                "rewards_config": [{ "rate_per_day": pool }]
            }))
            .unwrap()
        }

        fn rows(n: usize, pool: &str) -> Vec<RewardsMultiMarket> {
            (0..n).map(|i| row(i, pool)).collect()
        }

        fn page(data: Vec<RewardsMultiMarket>, next: &str) -> Page {
            Arc::new(RewardsMultiResponse { count: 0, next_cursor: Some(next.to_string()), data })
        }

        /// A listing serving `pages` by cursor ("" first), recording each
        /// request's cache key.
        struct Listing {
            pages: HashMap<String, Page>,
            asked: Mutex<Vec<String>>,
        }

        impl Listing {
            fn new<const N: usize>(pages: [(&str, Page); N]) -> Self {
                let pages = pages.into_iter().map(|(cursor, p)| (cursor.to_string(), p)).collect();
                Self { pages, asked: Mutex::new(Vec::new()) }
            }

            fn fetch(&self, q: BrowseQuery) -> Ready<eyre::Result<Page>> {
                self.asked.lock().unwrap().push(q.cache_key());
                let cursor = q.next_cursor.unwrap_or_default();
                ready(self.pages.get(&cursor).cloned().ok_or_else(|| eyre::eyre!("no page at {cursor}")))
            }

            fn asked(&self) -> Vec<String> {
                self.asked.lock().unwrap().clone()
            }
        }

        fn no_gamma(_: Vec<String>) -> Ready<Found> {
            ready(Ok(HashMap::new()))
        }

        fn gamma_down(_: Vec<String>) -> Ready<Found> {
            ready(Err(eyre::eyre!("gamma down")))
        }

        /// The page's query string as the browser sends it.
        fn params(query: &str) -> BrowseParams {
            let url = reqwest::Url::parse(&format!("http://dashboard/markets/browse/results?{query}")).unwrap();
            BrowseParams::read(&url.query_pairs().map(|(k, v)| (k.into_owned(), v.into_owned())).collect::<Vec<_>>())
        }

        async fn html(query: &str, listing: &Listing, gamma: impl Fn(Vec<String>) -> Ready<Found>) -> String {
            let Html(html) = browse_results_from(&params(query), &[], |q| listing.fetch(q), gamma).await;
            html
        }

        /// The Load more (or Retry) button's request, as the browser reads it.
        fn more_url(html: &str) -> String {
            let (_, button) = html.split_once(r#"<tr id="browse-more">"#).expect("footer row");
            let (_, url) = button.split_once(r#"hx-get=""#).expect("a Load more button");
            url.split_once('"').unwrap().0.replace("&#38;", "&")
        }

        /// A URL as askama writes it in an attribute.
        fn esc(url: &str) -> String {
            url.replace('&', "&#38;")
        }

        fn href(url: &str) -> String {
            format!(r#"href="{}""#, esc(url))
        }

        #[test]
        fn every_filter_reads_from_the_url() {
            let p = params(
                "q=btc&sort=spread&dir=ASC&tag=politics&tag=crypto&tag=politics&yes_min=30&yes_max=75&vol_min=%241%2C000\
                 &liq_min=10000&liq_max=100000&reward_min=5.5&size_max=50&left=7d&hide_farmed=1&show_zero=1",
            );
            assert!(p.ignored.is_empty(), "{:?}", p.ignored);
            let f = &p.filters;
            assert_eq!(f.categories, vec![Category::Crypto, Category::Politics], "each once, in a fixed order");
            let yes = f.yes_cents.unwrap();
            assert_eq!((yes.min(), yes.max()), (Some(dec!(30)), Some(dec!(75))));
            assert_eq!(f.min_volume_24hr, Some(dec!(1000)), "a $ and separators are fine");
            let liq = f.rows.liquidity.unwrap();
            assert_eq!((liq.min(), liq.max()), (Some(dec!(10000)), Some(dec!(100000))));
            assert_eq!(f.rows.min_daily_reward, Some(dec!(5.5)));
            assert_eq!(f.rows.max_min_size, Some(dec!(50)));
            assert_eq!(f.rows.min_time_left, Some(MinTimeLeft::Week));
            assert_eq!(f.rows.farmed, Farmed::Hide);
            assert_eq!(f.rows.zero_rewards, ZeroRewards::Show);
            assert_eq!(f.count(), 8);

            // Written back to a URL and read again, nothing changes.
            let again = params(&p.pairs().iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join("&"));
            assert_eq!(again.filters, p.filters);

            // Nothing set: $0 pools hidden, nothing else, and nothing counted.
            let none = params("q=&yes_min=&tag=&left=");
            assert!(none.filters == Default::default() && none.ignored.is_empty());
            assert_eq!((none.filters.count(), none.filters.rows.zero_rewards), (0, ZeroRewards::Hide));
            // Bounds that let everything through are no filter at all.
            let open = params("yes_min=0&yes_max=100&vol_min=0&liq_min=0&reward_min=0");
            assert!(open.filters == Default::default() && open.ignored.is_empty());
        }

        #[test]
        fn bad_filter_values_are_dropped_and_named() {
            let cases: &[(&str, &[&str])] = &[
                ("yes_min=abc", &["Yes min"]),
                ("yes_max=101", &["Yes max"]),
                ("yes_min=-1", &["Yes min"]),
                ("yes_min=30.5", &["Yes min"]),
                ("yes_min=80&yes_max=20", &["Yes price (min above max)"]),
                ("tag=culture&tag=crypto", &["Category"]),
                ("tag=Crypto", &["Category"]),
                ("vol_min=1e9", &["24h volume"]),
                ("vol_min=1000000001", &["24h volume"]),
                ("liq_min=500&liq_max=100", &["Liquidity (min above max)"]),
                ("liq_max=-5", &["Liquidity max"]),
                ("reward_min=NaN", &["Daily reward"]),
                ("size_max=99999999999", &["Min size"]),
                ("left=2d", &["Ends"]),
                ("hide_farmed=yes&show_zero=on", &["Hide farmed", "Show $0"]),
            ];
            for (query, ignored) in cases {
                let p = params(query);
                assert_eq!(p.ignored, *ignored, "{query}");
                // Nothing dropped reaches the listing request.
                let sent = p.listing_query().pairs();
                assert!(
                    !sent.iter().any(|(k, _)| matches!(*k, "min_price" | "max_price" | "min_volume_24hr")),
                    "{query}: {sent:?}"
                );
            }
            assert_eq!(
                params("tag=culture&tag=crypto").filters.categories,
                vec![Category::Crypto],
                "the good one stays"
            );
            assert_eq!(params(&format!("vol_min={}", "1".repeat(40))).ignored, ["24h volume"], "too long to read");
        }

        #[test]
        fn the_listing_gets_categories_prices_as_decimals_and_volume_only() {
            let p = params("q=btc&tag=crypto&tag=weather&yes_min=30&yes_max=75&vol_min=10000&reward_min=5&size_max=50");
            let q = p.listing_query();
            assert_eq!(q.categories, vec![Category::Crypto, Category::Weather]);
            assert_eq!((q.min_price, q.max_price), (Some(dec!(0.3)), Some(dec!(0.75))));
            assert_eq!(q.min_volume_24hr, Some(dec!(10000)));
            let sent: Vec<String> = q.pairs().iter().map(|(k, v)| format!("{k}={v}")).collect();
            assert_eq!(
                sent,
                [
                    "q=btc",
                    "order_by=rate_per_day",
                    "position=DESC",
                    "tag_slug=crypto",
                    "tag_slug=weather",
                    "min_price=0.3",
                    "max_price=0.75",
                    "min_volume_24hr=10000",
                ]
            );
        }

        #[tokio::test]
        async fn markets_paying_nothing_are_hidden_unless_asked_for() {
            let listing = Listing::new([("", page(vec![row(0, "10"), row(1, "0")], "LTE="))]);
            let hidden = html("sort=spread", &listing, no_gamma).await;
            assert!(hidden.contains("Filter fixture 0?") && !hidden.contains("Filter fixture 1?"), "{hidden}");
            assert!(hidden.contains("$0 rewards hidden"), "the hiding is shown, and can be removed");
            assert!(hidden.contains("1 shown · 2 checked · 1 hidden by filters"), "{hidden}");

            let shown = html("sort=spread&show_zero=1", &listing, no_gamma).await;
            assert!(shown.contains("Filter fixture 0?") && shown.contains("Filter fixture 1?"), "{shown}");
            assert!(!shown.contains("$0 rewards hidden"));
        }

        #[tokio::test]
        async fn load_more_carries_every_filter_and_the_counts_so_far() {
            let query = "q=btc&sort=spread&dir=ASC&tag=politics&tag=crypto&yes_min=30&yes_max=75&vol_min=1000\
                         &liq_min=10000&liq_max=100000&reward_min=5&size_max=50&left=7d&hide_farmed=1&show_zero=1";
            let listing = Listing::new([("", page(rows(30, "10"), "c2"))]);
            let all_liquid = |ids: Vec<String>| {
                ready(Ok(ids.into_iter().map(|id| (id.to_lowercase(), Liquidity::Known(dec!(50000)))).collect()))
            };
            let more = more_url(&html(query, &listing, all_liquid).await);
            assert_eq!(
                more,
                "/markets/browse/results?q=btc&sort=spread&dir=ASC&tag=crypto&tag=politics&yes_min=30&yes_max=75\
                 &vol_min=1000&liq_min=10000&liq_max=100000&reward_min=5&size_max=50&left=7d&hide_farmed=1\
                 &show_zero=1&cursor=c2&shown=30&checked=30"
            );
            let next = params(more.split_once('?').unwrap().1);
            assert_eq!(next.filters, params(query).filters, "the next page is filtered the same way");
            assert_eq!(next.cursor().as_deref(), Some("c2"));
            assert_eq!(next.so_far, Tally { shown: 30, checked: 30, no_data: 0 });
        }

        #[tokio::test]
        async fn counts_add_up_across_load_more() {
            let listing = Listing::new([("c2", page(vec![row(0, "10"), row(1, "0")], "c3"))]);
            let html = html("sort=spread&cursor=c2&shown=30&checked=34&nodata=1", &listing, no_gamma).await;
            assert!(html.contains("31 shown · 36 checked · 4 hidden by filters · 1 without liquidity data"), "{html}");
            assert!(!html.contains("<table"), "Load more adds rows to the table on the page");
            assert!(more_url(&html).ends_with("&cursor=c3&shown=31&checked=36&nodata=1"), "{html}");
            // Counts that can't be are dropped, not trusted.
            assert_eq!(params("shown=40&checked=30").so_far, Tally::default());
            assert_eq!(params("shown=1&checked=x").so_far, Tally::default());
        }

        #[tokio::test]
        async fn a_scan_that_hits_the_cap_says_so_and_offers_load_more() {
            let none = |from: usize, n: usize| (from..from + n).map(|i| row(i, "0")).collect::<Vec<_>>();
            let listing = Listing::new([
                ("", page(none(0, 30), "c1")),
                ("c1", page(none(30, 500), "c2")),
                ("c2", page(none(530, 500), "c3")),
                ("c3", page(none(1030, 470), "c4")),
            ]);
            let html = html("sort=spread&reward_min=5", &listing, no_gamma).await;
            assert!(html.contains("Checked 1,500 markets, found 0. Load more to keep looking."), "{html}");
            assert!(html.contains("None of the 1,500 markets checked match the filters."), "{html}");
            assert!(html.contains(">Clear filters</a>"), "{html}");
            assert!(more_url(&html).contains("&cursor=c4&shown=0&checked=1500"), "{html}");
            assert_eq!(listing.asked().len(), 4);
        }

        #[tokio::test]
        async fn a_later_page_that_fails_keeps_the_rows_and_retries_from_it() {
            let mut first = rows(30, "0");
            first[0] = row(0, "10");
            let listing = Listing::new([("", page(first, "c1"))]);
            let html = html("sort=spread", &listing, no_gamma).await;
            assert!(html.contains("Filter fixture 0?"), "{html}");
            assert!(html.contains("Polymarket stopped answering after 30 markets were checked"), "{html}");
            assert!(more_url(&html).contains("&cursor=c1&shown=1&checked=30"), "{html}");
        }

        #[tokio::test]
        async fn a_failed_load_more_offers_to_retry_the_same_page() {
            let listing = Listing::new([]);
            let html = html("sort=spread&cursor=c9&shown=30&checked=30", &listing, no_gamma).await;
            assert!(html.trim_start().starts_with(r#"<tr id="browse-more">"#), "{html}");
            assert!(html.contains("Could not load markets") && html.contains(">Retry</button>"), "{html}");
            assert!(more_url(&html).ends_with("&cursor=c9&shown=30&checked=30"), "{html}");
            assert!(html.contains(r##"hx-target="#browse-more" hx-swap="outerHTML""##), "{html}");
        }

        /// A failed first page says so in the dashboard's words and offers a
        /// Retry of the same view, as a failed Load more does.
        #[tokio::test]
        async fn a_failed_first_page_offers_a_retry_without_the_raw_error() {
            let listing = Listing::new([]);
            let html = html("q=btc&sort=spread&reward_min=5", &listing, no_gamma).await;
            assert!(html.contains("Could not load markets from Polymarket"), "{html}");
            assert!(!html.contains("no page at"), "the upstream error stays in the log: {html}");
            let (_, button) = html.split_once("<button").expect("a Retry button");
            assert!(button.contains(">Retry</button>"), "{html}");
            assert!(button.contains(r##"hx-target="#browse-results""##), "{html}");
            assert!(
                button.contains(r#"hx-get="/markets/browse/results?q=btc&sort=spread&dir=DESC&reward_min=5""#),
                "the same view again: {html}"
            );
        }

        /// A later page or the liquidity lookup failing says what happened,
        /// not the upstream error text.
        #[tokio::test]
        async fn later_page_and_liquidity_failures_leave_the_upstream_error_out() {
            let mut first = rows(30, "0");
            first[0] = row(0, "10");
            let listing = Listing::new([("", page(first, "c1"))]);
            let html = html("sort=spread", &listing, gamma_down).await;
            assert!(html.contains("Polymarket stopped answering after 30 markets were checked"), "{html}");
            assert!(html.contains("the Liquidity column is blank"), "{html}");
            assert!(!html.contains("no page at") && !html.contains("gamma down"), "{html}");
        }

        #[tokio::test]
        async fn liquidity_shows_and_filters_and_unknown_markets_are_counted() {
            let listing = Listing::new([("", page(rows(30, "10"), "LTE="))]);
            let gamma = |ids: Vec<String>| {
                let found = ids
                    .into_iter()
                    .enumerate()
                    .filter_map(|(i, id)| match i % 3 {
                        0 => Some((id.to_lowercase(), Liquidity::Known(dec!(50000)))),
                        1 => Some((id.to_lowercase(), Liquidity::Known(dec!(5000)))),
                        _ => None,
                    })
                    .collect();
                ready(Ok(found))
            };
            let html = html("sort=spread&liq_min=10000&liq_max=100000", &listing, gamma).await;
            assert!(
                html.contains("10 shown · 30 checked · 10 hidden by filters · 10 without liquidity data"),
                "{html}"
            );
            assert!(html.contains(r#"<td class="num">$50.0k</td>"#), "the Liquidity column: {html}");
            assert!(html.contains("Liquidity $10,000–$100,000"), "its chip: {html}");
        }

        #[tokio::test]
        async fn when_gamma_fails_the_page_says_the_liquidity_filter_was_not_applied() {
            let listing = Listing::new([("", page(rows(30, "10"), "LTE="))]);
            let html = html("sort=spread&liq_min=10000", &listing, gamma_down).await;
            assert!(
                html.contains("so the liquidity filter was not applied: these rows are not filtered by liquidity"),
                "{html}"
            );
            assert!(html.contains("30 shown · 30 checked · 0 hidden by filters"), "{html}");

            // Without the filter, only the column is blank, and the page says so.
            let column_only = self::html("sort=spread", &listing, gamma_down).await;
            assert!(!column_only.contains("liquidity filter was not applied"), "{column_only}");
            assert!(column_only.contains("the Liquidity column is blank"), "{column_only}");
        }

        #[tokio::test]
        async fn chips_presets_and_clear_keep_the_search_and_sort() {
            let listing = Listing::new([("", page(rows(30, "10"), "LTE="))]);
            let html = html("q=btc&sort=spread&dir=ASC&tag=crypto&yes_min=30&reward_min=5", &listing, no_gamma).await;
            let base = "/markets/browse?q=btc&sort=spread&dir=ASC";
            for (label, without) in [
                ("Crypto", format!("{base}&yes_min=30&reward_min=5")),
                ("Yes ≥ 30¢", format!("{base}&tag=crypto&reward_min=5")),
                ("≥ $5/day", format!("{base}&tag=crypto&yes_min=30")),
                ("$0 rewards hidden", format!("{base}&tag=crypto&yes_min=30&reward_min=5&show_zero=1")),
            ] {
                let chip =
                    format!(r#"{} title="Remove this filter" aria-label="Remove filter: {label}">"#, href(&without));
                assert!(html.contains(&chip), "chip {label}: {html}");
            }
            assert!(html.contains(&format!(r#"{}>Clear filters</a>"#, href(base))), "{html}");
            // Presets keep the search; My picks sets its own sort.
            let picks =
                "/markets/browse?q=btc&sort=rate_per_day&dir=DESC&yes_min=30&yes_max=75&liq_min=10000&liq_max=100000";
            let safe = format!("{base}&yes_min=10&yes_max=90&left=7d");
            let high = format!("{base}&reward_min=100&left=1d");
            for preset in [picks.to_string(), safe, high] {
                assert!(html.contains(&href(&preset)), "{preset}: {html}");
            }
            assert!(html.contains(r#"id="browse-filter-count" class="filter-count" hx-swap-oob="true">3</span>"#));
            let own = esc(&format!("{base}&tag=crypto&yes_min=30&reward_min=5"));
            assert!(html.contains(&format!(r#"data-url="{own}""#)), "the address bar follows: {html}");
        }

        #[tokio::test]
        async fn ignored_values_are_named_on_the_page() {
            let listing = Listing::new([("", page(rows(30, "10"), "LTE="))]);
            let html = html("sort=spread&yes_min=abc&tag=culture", &listing, no_gamma).await;
            assert!(html.contains("Ignored: Category, Yes min"), "{html}");
        }

        /// Polymarket ignores `max_price=0`, and a 100¢ minimum is no better:
        /// such a bound is dropped and named, never shown as a chip it doesn't
        /// apply.
        #[tokio::test]
        async fn a_price_bound_polymarket_would_ignore_is_dropped_and_named() {
            for (query, ignored) in
                [("yes_max=0", "Yes max"), ("yes_min=100", "Yes min"), ("yes_min=0&yes_max=0", "Yes max")]
            {
                let p = params(query);
                assert_eq!(p.ignored, [ignored], "{query}");
                assert_eq!(p.filters.yes_cents, None, "{query}");
                let sent = p.listing_query().pairs();
                assert!(!sent.iter().any(|(k, _)| matches!(*k, "min_price" | "max_price")), "{query}: {sent:?}");
            }
            let listing = Listing::new([("", page(rows(30, "10"), "LTE="))]);
            let html = html("sort=spread&yes_max=0", &listing, no_gamma).await;
            assert!(!html.contains("Yes ≤ 0¢"), "{html}");
            assert!(html.contains("Ignored: Yes max"), "{html}");
            // The tightest bounds that mean something still go through.
            assert_eq!(params("yes_max=1").listing_query().max_price, Some(dec!(0.01)));
            assert_eq!(params("yes_min=99").listing_query().min_price, Some(dec!(0.99)));
        }

        /// Only a Load more carries counts: a first page starts from zero,
        /// whatever its URL says.
        #[tokio::test]
        async fn a_first_page_starts_its_counts_at_zero() {
            let listing = Listing::new([("", page(rows(30, "10"), "c2"))]);
            let html = html("sort=spread&shown=100&checked=100", &listing, no_gamma).await;
            assert!(html.contains("30 shown · 30 checked · 0 hidden by filters"), "{html}");
            assert!(more_url(&html).ends_with("&cursor=c2&shown=30&checked=30"), "{html}");
            assert_eq!(params("shown=10&checked=12&nodata=1").so_far, Tally::default());
            assert_eq!(
                params("cursor=c2&shown=10&checked=12&nodata=1").so_far,
                Tally { shown: 10, checked: 12, no_data: 1 }
            );
        }

        /// `MA==` is Polymarket's first-page cursor: a request carrying it is
        /// a first page, so it starts its counts at zero and doesn't append.
        #[tokio::test]
        async fn the_first_page_cursor_is_a_first_page() {
            let listing = Listing::new([("", page(rows(30, "10"), "c2"))]);
            let html = html("sort=spread&cursor=MA%3D%3D&shown=100&checked=100", &listing, no_gamma).await;
            assert!(html.contains("30 shown · 30 checked · 0 hidden by filters"), "{html}");
            assert!(more_url(&html).ends_with("&cursor=c2&shown=30&checked=30"), "{html}");
            let p = params("cursor=MA%3D%3D&shown=10&checked=12&nodata=1");
            assert_eq!((p.cursor(), p.so_far), (None, Tally::default()));
        }

        #[test]
        fn dollar_amounts_take_thousands_separators_only_where_they_belong() {
            for (typed, value) in [
                ("1,500", dec!(1500)),
                ("1,500,000", dec!(1500000)),
                ("1500.5", dec!(1500.5)),
                ("$12,345.67", dec!(12345.67)),
                ("999", dec!(999)),
            ] {
                let p = params(&format!("reward_min={}", url_component(typed)));
                assert!(p.ignored.is_empty(), "{typed}: {:?}", p.ignored);
                assert_eq!(p.filters.rows.min_daily_reward, Some(value), "{typed}");
            }
            for typed in ["1,5", "1,50", "15,00", ",500", "1,500,00", "1.500,5", "1,,500", "1,500,"] {
                let p = params(&format!("reward_min={}", url_component(typed)));
                assert_eq!(p.ignored, ["Daily reward"], "{typed}");
                assert_eq!(p.filters.rows.min_daily_reward, None, "{typed}");
            }
        }

        /// Dollar bounds are whole cents, so a chip shows the very bound the
        /// rows are checked against.
        #[tokio::test]
        async fn a_dollar_bound_is_whole_cents_and_its_chip_is_exact() {
            assert_eq!(params("reward_min=5.004").ignored, ["Daily reward"]);
            assert_eq!(params("liq_min=10000.001").ignored, ["Liquidity min"]);
            assert_eq!(params("vol_min=0.001").ignored, ["24h volume"]);
            assert_eq!(params("reward_min=5.010").filters.rows.min_daily_reward, Some(dec!(5.01)));
            let listing = Listing::new([("", page(vec![row(0, "5"), row(1, "5.01")], "LTE="))]);
            let html = html("sort=spread&reward_min=5.01", &listing, no_gamma).await;
            assert!(html.contains("≥ $5.01/day"), "{html}");
            assert!(!html.contains("Filter fixture 0?") && html.contains("Filter fixture 1?"), "{html}");
        }

        /// The "none match" message sits in the footer a Load more replaces:
        /// it stays, with the counts so far, while no rows have come, and goes
        /// once they do.
        #[tokio::test]
        async fn the_none_match_message_lives_in_the_footer_until_rows_come() {
            let footer = |html: &str| {
                let (rows, footer) = html.split_once(r#"<tr id="browse-more">"#).expect("footer row");
                assert!(!rows.contains("match the filters"), "only the footer says so: {html}");
                footer.to_string()
            };
            let first = Listing::new([("", page(rows(30, "0"), "c1"))]);
            let html = html("sort=spread&reward_min=5", &first, no_gamma).await;
            let foot = footer(&html);
            assert!(foot.contains("None of the 30 markets checked match the filters."), "{html}");
            assert!(foot.contains(">Clear filters</a>"), "{html}");

            let still_none = Listing::new([("c1", page(rows(30, "0"), "c2"))]);
            let html = self::html("sort=spread&reward_min=5&cursor=c1&shown=0&checked=30", &still_none, no_gamma).await;
            assert!(footer(&html).contains("None of the 60 markets checked match the filters."), "{html}");

            let found = Listing::new([("c1", page(vec![row(0, "10")], "LTE="))]);
            let html = self::html("sort=spread&reward_min=5&cursor=c1&shown=0&checked=30", &found, no_gamma).await;
            assert!(html.contains("Filter fixture 0?"), "{html}");
            assert!(!footer(&html).contains("match the filters"), "{html}");
        }

        /// With $0 pools hidden (the default), a scan that comes up short
        /// offers to show them: under some sorts they come first.
        #[tokio::test]
        async fn a_short_scan_with_zero_reward_markets_hidden_offers_to_show_them() {
            let show =
                format!("{}>Show markets paying $0</a>", href("/markets/browse?sort=spread&dir=ASC&show_zero=1"));
            let few = Listing::new([("", page(vec![row(0, "10"), row(1, "0")], "LTE="))]);
            let html = html("sort=spread&dir=ASC", &few, no_gamma).await;
            assert!(html.contains(&show), "{html}");
            let none = Listing::new([("", page(rows(30, "0"), "c1"))]);
            let html = self::html("sort=spread&dir=ASC", &none, no_gamma).await;
            assert!(html.contains(&show), "{html}");
            // Not when they are shown already, nor when a page's worth matched.
            let shown = self::html("sort=spread&dir=ASC&show_zero=1", &few, no_gamma).await;
            assert!(!shown.contains("Show markets paying $0"), "{shown}");
            let full = Listing::new([("", page(rows(30, "10"), "c2"))]);
            let filled = self::html("sort=spread&dir=ASC", &full, no_gamma).await;
            assert!(!filled.contains("Show markets paying $0"), "{filled}");
        }

        /// A daily-reward minimum excludes $0 pools on its own: showing them
        /// would change nothing, so the link isn't offered.
        #[tokio::test]
        async fn a_reward_minimum_means_no_offer_to_show_zero_reward_markets() {
            let few = Listing::new([("", page(vec![row(0, "10"), row(1, "0")], "LTE="))]);
            let html = html("sort=spread&dir=ASC&reward_min=5", &few, no_gamma).await;
            assert!(html.contains("Filter fixture 0?"), "{html}");
            assert!(!html.contains("Show markets paying $0"), "{html}");
        }

        #[test]
        fn bad_categories_are_named_once() {
            assert_eq!(params("tag=a&tag=b&tag=c&yes_min=x").ignored, ["Category", "Yes min"]);
        }

        /// The listing is cached by what Polymarket gets, not by the filters
        /// checked on the rows: one fetched page serves every such filter.
        #[tokio::test]
        async fn one_cached_page_serves_every_row_filter() {
            let listing = Listing::new([("", page(rows(30, "10"), "LTE="))]);
            for query in ["q=x", "q=x&reward_min=5", "q=x&size_max=50&hide_farmed=1&left=1d", "q=x&show_zero=1"] {
                html(query, &listing, no_gamma).await;
            }
            let asked = listing.asked();
            assert_eq!(asked.len(), 4);
            assert!(asked.iter().all(|key| *key == browse_key("x", "rate_per_day", "DESC", "")), "{asked:?}");
            html("q=x&yes_min=30", &listing, no_gamma).await;
            assert_ne!(listing.asked().last(), asked.first(), "a listing filter is a different request");

            // Through the real cache: one seeded page, two row filters, no fetch.
            BROWSE.put(&browse_key("cache-key-fixture", "rate_per_day", "DESC", ""), page(rows(30, "10"), "LTE="));
            for query in ["q=cache-key-fixture&reward_min=5", "q=cache-key-fixture&size_max=50"] {
                let Html(html) = browse_results_from(&params(query), &[], cached_page, no_gamma).await;
                assert!(html.contains("Filter fixture 29?") && html.contains("30 shown"), "{query}: {html}");
            }
        }

        /// The watchlist star on the same rows, and the tab the page link
        /// names, with the same stand-ins.
        mod stars {
            use askama::Template;
            use axum::response::Html;
            use chrono::Utc;

            use super::super::super::{browse_results_with, listed_market, to_browse_row, BrowseRow, BrowseTab};
            use super::{more_url, no_gamma, page, params, row, Listing};
            use crate::rewards::markets_browse::RewardsMultiMarket;
            use crate::web::watchlist::{ConditionId, WatchedMarket};

            /// The condition id of listing row `i`, as the watchlist keeps it.
            fn id(i: usize) -> ConditionId {
                ConditionId::parse(&format!("0x{i:064x}")).unwrap()
            }

            /// Listing row `i` as the watchlist saved it.
            fn watched(i: usize) -> WatchedMarket {
                WatchedMarket::new(id(i), "as-saved", "As saved?", None, &[], Utc::now()).unwrap()
            }

            /// The results for `query` with `watched` on the watchlist.
            async fn html(query: &str, listing: &Listing, watched: &[WatchedMarket]) -> String {
                let Html(html) =
                    browse_results_with(&params(query), &[], watched, |q| listing.fetch(q), no_gamma).await;
                html
            }

            /// The table row of listing row `i`: its opening tag and its cells.
            fn tr(html: &str, i: usize) -> (&str, &str) {
                let marker = format!(r#"<tr data-condition-id="{}""#, id(i));
                let start = html.find(&marker).unwrap_or_else(|| panic!("no row {i} in {html}"));
                let row = &html[start..start + html[start..].find("</tr>").unwrap()];
                row.split_once('>').unwrap()
            }

            /// The star's opening tag in a row's cells.
            fn star(cells: &str) -> &str {
                let (_, rest) = cells.split_once("<button ").expect("a star button");
                rest.split_once('>').unwrap().0
            }

            #[derive(Template)]
            #[template(
                source = r#"{% for row in rows %}
{% include "_browse_row.html" %}
{% endfor %}"#,
                ext = "html"
            )]
            struct Rows {
                rows: Vec<BrowseRow>,
            }

            /// Every row has one star, in the last cell before Open: filled
            /// and "Remove" for a market on the watchlist, outline and "Add"
            /// for any other. It names the market and carries its slug.
            #[tokio::test]
            async fn each_row_has_a_star_that_is_filled_only_for_a_watched_market() {
                let listing = Listing::new([("", page((0..3).map(|i| row(i, "10")).collect(), "LTE="))]);
                let html = html("q=stars", &listing, &[watched(7), watched(1)]).await;
                for (i, on) in [(0, false), (1, true), (2, false)] {
                    let (open, cells) = tr(&html, i);
                    assert_eq!(open.contains(" data-watched"), on, "{open}");
                    assert_eq!(cells.matches("<td").count(), 9, "no new column: {cells}");
                    assert_eq!(cells.matches("<button ").count(), 1, "{cells}");
                    let (_, last_cell) = cells.rsplit_once("<td").unwrap();
                    assert!(last_cell.find("<button ").unwrap() < last_cell.find(">Open<").unwrap(), "{last_cell}");

                    let star = star(cells);
                    for attr in [
                        r#"type="button""#.to_string(),
                        r#"class="btn ghost icon star""#.to_string(),
                        r#"data-action="watch-star""#.to_string(),
                        format!(r#"id="star-{}""#, id(i)),
                        format!(r#"data-slug="filter-fixture-{i}""#),
                        format!(r#"aria-label="Watchlist: Filter fixture {i}?""#),
                        format!(r#"aria-pressed="{on}""#),
                        format!(r#"data-tip="{}""#, if on { "Remove from watchlist" } else { "Add to watchlist" }),
                    ] {
                        assert!(star.contains(&attr), "row {i}: no {attr} in {star}");
                    }
                    assert!(!star.contains("title="), "one tooltip, the app's: {star}");
                    assert!(cells.contains(r##"<use href="#i-star"/>"##), "{cells}");
                }
            }

            /// Rows added by Load more show their own watched state.
            #[tokio::test]
            async fn load_more_rows_carry_their_star() {
                let listing = Listing::new([
                    ("", page((0..30).map(|i| row(i, "10")).collect(), "MzA=")),
                    ("MzA=", page((30..33).map(|i| row(i, "10")).collect(), "LTE=")),
                ]);
                let on_list = [watched(31)];
                let first = html("q=more-stars", &listing, &on_list).await;
                let more = more_url(&first);
                let more = html(more.split_once('?').unwrap().1, &listing, &on_list).await;
                assert!(!more.contains("<thead>"), "rows for the table already there: {more}");
                for (i, on) in [(30, false), (31, true), (32, false)] {
                    let (open, cells) = tr(&more, i);
                    assert_eq!(open.contains(" data-watched"), on, "{open}");
                    assert!(star(cells).contains(&format!(r#"aria-pressed="{on}""#)), "{cells}");
                }
            }

            /// A market's own words can't break out of the star's name.
            #[tokio::test]
            async fn a_question_is_escaped_in_the_stars_name() {
                let market = RewardsMultiMarket { question: r#"Will "A" <b>beat</b> B?"#.to_string(), ..row(0, "10") };
                let listing = Listing::new([("", page(vec![market], "LTE="))]);
                let html = html("q=escaped-star", &listing, &[]).await;
                let star = star(tr(&html, 0).1);
                assert!(
                    star.contains(r#"aria-label="Watchlist: Will &#34;A&#34; &#60;b&#62;beat&#60;/b&#62; B?""#),
                    "{star}"
                );
            }

            /// The markets of the rows served are kept for their stars: a
            /// click on one needs no second lookup.
            #[tokio::test]
            async fn the_rows_served_are_remembered_for_their_stars() {
                let market: RewardsMultiMarket = serde_json::from_value(serde_json::json!({
                    "condition_id": format!("0x{:064X}", 9_001),
                    "event_slug": "remembered-event",
                    "market_slug": "remembered-market",
                    "image": "https://polymarket.example/remembered.png",
                    "question": "Remembered?",
                    "rewards_max_spread": "4.5",
                    "rewards_min_size": "20",
                    "spread": "0.01",
                    "tokens": [
                        { "token_id": "1", "outcome": "Up", "price": "0.4" },
                        { "token_id": "2", "outcome": "Down", "price": "0.6" }
                    ],
                    "rewards_config": [{ "rate_per_day": "10" }]
                }))
                .unwrap();
                assert!(listed_market(&id(9_001)).is_none(), "not before it is listed");
                let listing = Listing::new([("", page(vec![market], "LTE="))]);
                html("q=remembered", &listing, &[]).await;
                let listed = listed_market(&id(9_001)).expect("remembered");
                assert_eq!((listed.slug.as_str(), listed.question.as_str()), ("remembered-market", "Remembered?"));
                assert_eq!(listed.image.as_deref(), Some("https://polymarket.example/remembered.png"));
                assert_eq!(listed.outcomes, ["Up", "Down"]);
                assert!(listed_market(&id(9_002)).is_none());
            }

            /// A market Polymarket no longer pays on keeps its row: dimmed,
            /// "Rewards ended" where its end date was, and nothing said
            /// about a reward zone it no longer has. Its star stays.
            #[test]
            fn an_ended_row_is_dimmed_and_reads_rewards_ended() {
                let dash = || "—".to_string();
                let listed = to_browse_row(row(1, "10"), &[]);
                let ended = BrowseRow {
                    daily_pool: dash(),
                    max_spread: dash(),
                    min_size: dash(),
                    ends: "3d 0h".to_string(),
                    watched: true,
                    rewards_ended: true,
                    ..to_browse_row(row(2, "10"), &[])
                };
                let html = Rows { rows: vec![listed, ended] }.render().unwrap();

                let (open, cells) = tr(&html, 1);
                assert!(!open.contains("class="), "{open}");
                assert!(cells.contains(r#"<td class="num">20 sh</td>"#), "{cells}");
                assert!(cells.contains("Current spread is inside the reward zone"), "{cells}");
                assert!(!cells.contains("Rewards ended"), "{cells}");

                let (open, cells) = tr(&html, 2);
                assert!(open.contains(r#" class="dim""#), "{open}");
                assert!(
                    cells.contains(r#"<td class="nowrap muted"><span class="ended">Rewards ended</span></td>"#),
                    "{cells}"
                );
                assert!(!cells.contains("3d 0h"), "not its end date: {cells}");
                assert!(cells.contains(r#"<td class="num">—</td>"#) && !cells.contains("— sh"), "{cells}");
                assert!(!cells.contains("reward zone"), "no zone to be inside or outside of: {cells}");
                assert!(cells.contains(r#"<span class="faint">1¢</span>"#), "the spread is still shown: {cells}");
                assert!(star(cells).contains(r#"aria-pressed="true""#), "{cells}");
            }

            /// Only `tab=watchlist` opens the Watchlist tab, and the tab is
            /// the page's alone: no results request carries it.
            #[test]
            fn the_tab_is_read_from_the_page_link() {
                assert_eq!(params("tab=watchlist&q=fed").tab, BrowseTab::Watchlist);
                for other in ["", "tab=", "tab=all", "tab=Watchlist", "tab=watchlists", "q=watchlist"] {
                    assert_eq!(params(other).tab, BrowseTab::All, "{other}");
                }
                let p = params("tab=watchlist&q=fed&yes_min=30");
                assert!(p.pairs().iter().all(|(k, _)| *k != "tab"), "{:?}", p.pairs());
                assert!(!p.page_url(&p.filters).contains("tab="));
            }
        }
    }

    mod commit_edit {
        use rust_decimal::Decimal;
        use rust_decimal_macros::dec;

        use super::super::{commit_edit, EditValues, EDIT_STALE};
        use crate::engine::test_support::leg;
        use crate::engine::ws_manager::AppState;
        use crate::types::MarketConfig;

        fn with(limit: Option<Decimal>, benchmark: Option<Decimal>) -> MarketConfig {
            MarketConfig { max_volatility: limit, benchmark_bid: benchmark, ..leg("a", dec!(0.01)) }
        }

        /// The engine with `live` as its only leg, saving to a fresh file.
        fn engine_with(live: MarketConfig) -> AppState {
            let file = std::env::temp_dir().join(format!("pf-edit-{}.json", uuid::Uuid::new_v4()));
            let mut s = AppState::new(file);
            s.configs.push(live);
            s
        }

        /// An Edit of `snapshot` that keeps its values, with limit `limit` and
        /// the best bid `sampled` for its benchmark.
        fn edit(snapshot: &MarketConfig, limit: Option<Decimal>, sampled: Option<Decimal>) -> EditValues {
            EditValues {
                order_size: snapshot.order_size,
                distance: snapshot.distance,
                min_depth: snapshot.min_depth_between,
                max_volatility: limit,
                expires_at: None,
                new_benchmark: sampled,
            }
        }

        /// A repair Edit read a 5¢ limit with no benchmark and sampled 32¢.
        /// Before its commit another tab tightened the limit to 3¢ from 40¢,
        /// turned it off, or started it from 40¢: the repair would undo that,
        /// so it changes nothing and says why.
        #[test]
        fn a_repair_of_a_leg_changed_meanwhile_is_refused() {
            let snapshot = with(Some(dec!(0.05)), None);
            for live in
                [with(Some(dec!(0.03)), Some(dec!(0.40))), with(None, None), with(Some(dec!(0.05)), Some(dec!(0.40)))]
            {
                let mut s = engine_with(live.clone());
                let got = commit_edit(&mut s, "a", &snapshot, &edit(&snapshot, Some(dec!(0.05)), Some(dec!(0.32))));
                assert_eq!(got, Err(EDIT_STALE.to_string()), "{live:?}");
                let unchanged = serde_json::to_string(&s.configs).unwrap() == serde_json::to_string(&[live]).unwrap();
                assert!(unchanged && !s.markets_file.exists(), "nothing changed or saved");
            }
        }

        /// The leg is as the repair read it: the sampled bid becomes its benchmark.
        #[test]
        fn a_repair_of_an_unchanged_leg_is_saved() {
            let snapshot = with(Some(dec!(0.05)), None);
            let mut s = engine_with(snapshot.clone());
            let got = commit_edit(&mut s, "a", &snapshot, &edit(&snapshot, Some(dec!(0.05)), Some(dec!(0.32))));
            assert_eq!(got, Ok(None));
            assert_eq!((s.configs[0].max_volatility, s.configs[0].benchmark_bid), (Some(dec!(0.05)), Some(dec!(0.32))));
            let saved = crate::storage::load_markets(&s.markets_file).unwrap();
            let _ = std::fs::remove_file(&s.markets_file);
            assert_eq!(saved[0].benchmark_bid, Some(dec!(0.32)), "saved");
        }

        /// A changed limit saves with its sample, whatever changed meanwhile, as before.
        #[test]
        fn a_changed_limit_is_saved_as_before() {
            let snapshot = with(None, Some(dec!(0.20)));
            let mut s = engine_with(with(Some(dec!(0.03)), Some(dec!(0.40))));
            let got = commit_edit(&mut s, "a", &snapshot, &edit(&snapshot, Some(dec!(0.05)), Some(dec!(0.32))));
            let _ = std::fs::remove_file(&s.markets_file);
            assert_eq!(got, Ok(None));
            assert_eq!((s.configs[0].max_volatility, s.configs[0].benchmark_bid), (Some(dec!(0.05)), Some(dec!(0.32))));
        }
    }

    mod renew {
        use std::sync::Arc;

        use chrono::{Duration, Utc};
        use rust_decimal_macros::dec;

        use super::super::{commit_edit, last_call_until, renew_expired, EditValues, Renewal};
        use crate::engine::orderbook::TokenBook;
        use crate::engine::quoter::QuoteAction;
        use crate::engine::test_support::{leg, TOKEN};
        use crate::engine::ws_manager::AppState;
        use crate::types::MarketConfig;

        /// The engine with `legs`, saving to a fresh file, on a 30¢ best bid
        /// with $500 ahead: leg a (2¢ below, $400 needed) quotes at 28¢.
        fn engine_with(legs: Vec<MarketConfig>) -> AppState {
            let file = std::env::temp_dir().join(format!("pf-renew-{}.json", uuid::Uuid::new_v4()));
            let mut s = AppState::new(file);
            s.configs = legs;
            let mut book = TokenBook { best_bid: Some(dec!(0.30)), best_ask: Some(dec!(0.31)), ..Default::default() };
            book.bids.insert(dec!(0.30), dec!(500) / dec!(0.30));
            s.books.insert(TOKEN.into(), book);
            s
        }

        fn expired(id: &str) -> MarketConfig {
            let mut c = leg(id, dec!(0.01));
            (c.distance, c.min_depth_between) = (dec!(0.02), dec!(400));
            c.expires_at = Utc::now() - Duration::hours(1);
            c
        }

        fn decide(s: &mut AppState) -> Vec<QuoteAction> {
            let decided = crate::engine::pairing::decide(s, |_| true, tokio::time::Instant::now());
            decided.into_iter().map(|d| d.action).collect()
        }

        /// Through the real decision step: an expired leg holds; renewed, it
        /// is the leg an Edit moving its expiry to the same time leaves, and
        /// the engine places it exactly as after that Edit.
        #[tokio::test]
        async fn the_engine_places_after_a_renew_as_after_an_edit_that_extends_the_leg() {
            let a = expired("a");
            let until = Utc::now() + Duration::days(3);
            let mut renewed = engine_with(vec![a.clone()]);
            assert_eq!(decide(&mut renewed), [QuoteAction::Hold], "expired: holds");
            let got = renew_expired(&mut renewed, &["a".into()], until, Utc::now());
            assert_eq!(got, Ok(vec![("a".to_string(), Renewal::Renewed { paused: false })]));

            let mut edited = engine_with(vec![a.clone()]);
            let values = EditValues {
                order_size: a.order_size,
                distance: a.distance,
                min_depth: a.min_depth_between,
                max_volatility: a.max_volatility,
                expires_at: Some(until),
                new_benchmark: None,
            };
            assert_eq!(commit_edit(&mut edited, "a", &a, &values), Ok(None));
            for s in [&renewed, &edited] {
                let _ = std::fs::remove_file(&s.markets_file);
            }
            let as_json = |s: &AppState| serde_json::to_value(&s.configs).unwrap();
            assert_eq!(as_json(&renewed), as_json(&edited), "the same leg as after the Edit");
            let (after_renew, after_edit) = (decide(&mut renewed), decide(&mut edited));
            assert_eq!(after_renew, [QuoteAction::Place { price: dec!(0.28) }]);
            assert_eq!(after_renew, after_edit);
        }

        /// Only the legs expired now are renewed, in one save; one not expired
        /// or gone is left alone and said so, in the order asked.
        #[test]
        fn only_expired_legs_are_renewed_and_each_is_accounted_for() {
            let running = leg("b", dec!(0.01));
            let mut s = engine_with(vec![expired("a"), running.clone()]);
            let until = Utc::now() + Duration::days(3);
            let ids = ["b".to_string(), "gone".to_string(), "a".to_string()];
            let got = renew_expired(&mut s, &ids, until, Utc::now());
            let saved = crate::storage::load_markets(&s.markets_file).unwrap();
            let _ = std::fs::remove_file(&s.markets_file);
            let expected =
                [("b", Renewal::NotExpired), ("gone", Renewal::Gone), ("a", Renewal::Renewed { paused: false })];
            assert_eq!(got, Ok(expected.map(|(id, r)| (id.to_string(), r)).to_vec()));
            assert_eq!((s.configs[0].expires_at, s.configs[1].expires_at), (until, running.expires_at));
            assert_eq!(saved[0].expires_at, until, "saved");
        }

        /// Nothing expired: nothing is saved.
        #[test]
        fn nothing_expired_saves_nothing() {
            let mut s = engine_with(vec![leg("a", dec!(0.01))]);
            let got = renew_expired(&mut s, &["a".into()], Utc::now() + Duration::days(3), Utc::now());
            assert_eq!(got, Ok(vec![("a".to_string(), Renewal::NotExpired)]));
            assert!(!s.markets_file.exists());
        }

        /// A leg that already ends at or after the new time keeps its own.
        #[test]
        fn a_leg_that_ends_at_or_after_the_new_time_is_left_as_it_is() {
            let now = Utc::now();
            let until = now + Duration::hours(12);
            let ends = [until - Duration::seconds(1), until, until + Duration::seconds(1)];
            let legs = ["a", "b", "c"].iter().zip(ends).map(|(id, t)| MarketConfig { expires_at: t, ..expired(id) });
            let mut s = engine_with(legs.collect());
            let ids = ["a", "b", "c"].map(String::from);
            let got = renew_expired(&mut s, &ids, until, now + Duration::hours(24));
            let _ = std::fs::remove_file(&s.markets_file);
            let expected =
                [("a", Renewal::Renewed { paused: false }), ("b", Renewal::NotExpired), ("c", Renewal::NotExpired)];
            assert_eq!(got, Ok(expected.map(|(id, r)| (id.to_string(), r)).to_vec()));
            assert_eq!([0, 1, 2].map(|i| s.configs[i].expires_at), [until, until, ends[2]]);
        }

        /// The bulk Renew's limit to the second: exactly 24 hours left is
        /// due, a second more is not.
        #[test]
        fn a_leg_with_exactly_24_hours_left_is_due_and_a_second_more_is_not() {
            let now = Utc::now();
            let ends = [now + Duration::hours(24), now + Duration::hours(24) + Duration::seconds(1)];
            let legs = ["a", "b"].iter().zip(ends).map(|(id, t)| MarketConfig { expires_at: t, ..expired(id) });
            let mut s = engine_with(legs.collect());
            let until = now + Duration::days(3);
            let got = renew_expired(&mut s, &["a".into(), "b".into()], until, last_call_until(now));
            let _ = std::fs::remove_file(&s.markets_file);
            let expected = [("a", Renewal::Renewed { paused: false }), ("b", Renewal::NotExpired)];
            assert_eq!(got, Ok(expected.map(|(id, r)| (id.to_string(), r)).to_vec()));
            assert_eq!([0, 1].map(|i| s.configs[i].expires_at), [until, ends[1]]);
        }

        /// A failed save undoes every renewal: the legs stay expired.
        #[test]
        fn a_failed_save_undoes_every_renewal() {
            let (a, b) = (expired("a"), expired("b"));
            let mut s = engine_with(vec![a.clone(), b.clone()]);
            s.markets_writer = Arc::new(|_, _| Err(eyre::eyre!("disk full")));
            let got = renew_expired(&mut s, &["a".into(), "b".into()], Utc::now() + Duration::days(3), Utc::now());
            assert_eq!(got, Err("Failed to save markets.json: disk full".to_string()));
            let as_json = |c: &[MarketConfig]| serde_json::to_value(c).unwrap();
            assert_eq!(as_json(&s.configs), as_json(&[a, b]));
        }
    }

    /// What an Edit, a Pause or a group Pause does with a leg's order: claim
    /// it under the lock that saves the change, then cancel it
    /// (`cancel_claimed`, here against the fake exchange).
    mod settle {
        use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
        use std::sync::Arc;

        use rust_decimal_macros::dec;

        use tokio::sync::RwLock;

        use super::super::{
            commit_edit, edit_leg, save_configs, set_paused_with, settle_claimed, EditValues, EngineApi, Settled,
            Toggle,
        };
        use crate::creds::CredentialStore;
        use crate::engine::alerts::Alerter;
        use crate::engine::placer::settle_unplaced;
        use crate::engine::test_support::{alerts, assert_paused_for_fill, env, leg, Env, Fake, TOKEN};
        use crate::engine::ws_manager::{AppState, PlacedOrder};
        use crate::types::{MarketConfig, OrderStatus};
        use crate::web::WebState;

        /// Legs `ids`, each holding a live order "o-{id}" at 40¢ that the engine placed.
        async fn live(ids: &[&str]) -> Env {
            let e = env(ids.iter().map(|id| leg(id, dec!(0.01))).collect());
            let mut s = e.state.write().await;
            for id in ids {
                let order = format!("o-{id}");
                s.order_status.insert(id.to_string(), OrderStatus::Live { order_id: order.clone(), price: dec!(0.4) });
                let placed =
                    PlacedOrder { token_id: TOKEN.into(), price: dec!(0.4), usd: dec!(150), released_at: None };
                s.placed_orders.insert(order, placed);
            }
            drop(s);
            e
        }

        /// An Edit of leg a's size to $100, committed as `edit_submit` does:
        /// saved, and its order claimed.
        async fn edit_size(e: &Env) -> String {
            let mut s = e.state.write().await;
            let was = s.configs[0].clone();
            let values = EditValues {
                order_size: dec!(100),
                distance: was.distance,
                min_depth: was.min_depth_between,
                max_volatility: was.max_volatility,
                expires_at: None,
                new_benchmark: None,
            };
            commit_edit(&mut s, "a", &was, &values).unwrap().unwrap()
        }

        /// A Pause of legs `ids`, as `set_paused` does: paused and saved, then
        /// each leg's order claimed.
        async fn pause(e: &Env, ids: &[&str]) -> Vec<(String, String)> {
            let mut s = e.state.write().await;
            for c in s.configs.iter_mut().filter(|c| ids.contains(&c.id.as_str())) {
                c.paused = true;
            }
            save_configs(&mut s).unwrap();
            ids.iter().filter_map(|id| settle_unplaced(&mut s, id).map(|o| (id.to_string(), o))).collect()
        }

        async fn settle(e: &Env, api: &Fake, id: &str, order_id: &str) {
            settle_claimed(&e.state, (api, &*e.alerter), id, order_id).await;
        }

        fn saved(e: &Env) -> Vec<MarketConfig> {
            serde_json::from_str(&std::fs::read_to_string(e.dir.join("markets.json")).unwrap()).unwrap()
        }

        /// Unchanged: an Edit's or a group Pause's claimed order confirmed
        /// cancelled frees each leg; the Edit's values and the pause are kept,
        /// and nothing is said about a fill.
        #[tokio::test]
        async fn a_claimed_order_cancelled_plainly_frees_the_leg() {
            let api = Fake::new(dec!(0.01), dec!(0.01));
            let e = live(&["a"]).await;
            let order = edit_size(&e).await;
            settle(&e, &api, "a", &order).await;
            let s = e.state.read().await;
            assert_eq!((s.order_status.get("a"), s.configs[0].paused), (Some(&OrderStatus::Idle), false));
            drop(s);
            assert_eq!((saved(&e)[0].order_size, saved(&e)[0].paused), (dec!(100), false));
            assert!(!alerts(&e).contains("Order filled"));

            let e = live(&["a", "b"]).await;
            for (id, order) in pause(&e, &["a", "b"]).await {
                settle(&e, &api, &id, &order).await;
            }
            let s = e.state.read().await;
            for (i, id) in ["a", "b"].into_iter().enumerate() {
                assert_eq!((s.order_status.get(id), s.configs[i].paused), (Some(&OrderStatus::Idle), true), "{id}");
            }
            drop(s);
            assert!(saved(&e).iter().all(|c| c.paused));
            assert!(!alerts(&e).contains("Order filled"));
        }

        /// Unchanged: a claimed cancel not confirmed (still open, or the call
        /// failed) keeps the leg cancelling for the engine's timer to retry,
        /// and a confirmation for an order the leg no longer holds changes
        /// nothing.
        #[tokio::test]
        async fn an_unconfirmed_or_stale_settle_leaves_the_leg_as_it_is() {
            let api = Fake::new(dec!(0.01), dec!(0.01));
            let e = live(&["a"]).await;
            assert_eq!(pause(&e, &["a"]).await, vec![("a".to_string(), "o-a".to_string())]);
            api.verify.lock().unwrap().push_back(Ok(false));
            api.verify.lock().unwrap().push_back(Err("Internal: error sending request".into()));
            for _ in 0..2 {
                settle(&e, &api, "a", "o-a").await;
                let held = e.state.read().await.order_status.get("a").cloned();
                assert!(
                    matches!(&held, Some(OrderStatus::Cancelling { order_id, .. }) if order_id == "o-a"),
                    "{held:?}"
                );
            }
            let newer = OrderStatus::Cancelling { order_id: "o-new".into(), since: std::time::Instant::now() };
            e.state.write().await.order_status.insert("a".into(), newer.clone());
            settle(&e, &api, "a", "o-a").await;
            assert_eq!(e.state.read().await.order_status.get("a"), Some(&newer));
            assert!(!alerts(&e).contains("Order filled"));
        }

        /// An Edit's claimed order turns out filled: its cancel is answered
        /// "order already matched". The leg is paused (saved) with the Edit's
        /// values kept and one "Order filled" alert, so it doesn't quote again.
        #[tokio::test]
        async fn an_edit_whose_order_filled_pauses_the_leg_and_keeps_the_edit() {
            let api = Fake::new(dec!(0.01), dec!(0.01));
            let e = live(&["a"]).await;
            let order = edit_size(&e).await;
            api.fill(&order);
            settle(&e, &api, "a", &order).await;
            assert_paused_for_fill(&e, "a", OrderStatus::Idle, Some("40")).await;
            assert_eq!((e.state.read().await.configs[0].order_size, saved(&e)[0].order_size), (dec!(100), dec!(100)));
        }

        /// A group Pause where one leg's claimed order turns out filled: that
        /// leg is already paused, and the owner is told of the fill, once. The
        /// other leg's plain cancel says nothing of a fill. (A Pause of one
        /// leg runs the same steps.)
        #[tokio::test]
        async fn a_pause_whose_order_filled_reports_the_fill_once() {
            let api = Fake::new(dec!(0.01), dec!(0.01));
            let e = live(&["a", "b"]).await;
            api.fill("o-a");
            for (id, order) in pause(&e, &["a", "b"]).await {
                settle(&e, &api, &id, &order).await;
            }
            assert_paused_for_fill(&e, "a", OrderStatus::Idle, Some("40")).await;
            assert!(!alerts(&e).contains("Order filled · leg b"), "{}", alerts(&e));
            let s = e.state.read().await;
            assert_eq!((s.order_status.get("b"), s.configs[1].paused), (Some(&OrderStatus::Idle), true));
        }

        /// A claimed cancel says what came of it: confirmed gone, filled, or
        /// not confirmed (still open, or no answer), with the leg as before.
        #[tokio::test]
        async fn a_settle_says_what_came_of_the_cancel() {
            let api = Fake::new(dec!(0.01), dec!(0.01));
            let e = live(&["a", "b", "c", "d"]).await;
            assert_eq!(pause(&e, &["a", "b", "c", "d"]).await.len(), 4);
            let (state, fake, alerter) = (&e.state, &*api, &*e.alerter);
            let came =
                |id: &'static str| async move { settle_claimed(state, (fake, alerter), id, &format!("o-{id}")).await };
            assert_eq!(came("a").await, Settled::Gone);
            api.fill("o-b");
            assert_eq!(came("b").await, Settled::Filled);
            api.verify.lock().unwrap().push_back(Ok(false));
            assert_eq!(came("c").await, Settled::Unconfirmed);
            api.verify.lock().unwrap().push_back(Err("Internal: error sending request".into()));
            assert_eq!(came("d").await, Settled::Unconfirmed);
            let s = e.state.read().await;
            assert_eq!(s.order_status.get("a"), Some(&OrderStatus::Idle));
            assert_eq!(s.order_status.get("b"), Some(&OrderStatus::Idle), "stopped for the fill");
            for id in ["c", "d"] {
                assert!(matches!(s.order_status.get(id), Some(OrderStatus::Cancelling { .. })), "{id}: retried later");
            }
        }

        /// A pause says which legs it changed (one gone meanwhile left out)
        /// and what came of each order it claimed; a resume claims none.
        #[tokio::test]
        async fn a_pause_says_which_legs_it_changed_and_what_came_of_their_cancels() {
            let api = Fake::new(dec!(0.01), dec!(0.01));
            let e = live(&["a", "b"]).await;
            let web = WebState::new(Arc::new(CredentialStore::open(e.dir.join("data")).unwrap()), Arc::clone(&e.state));
            api.verify.lock().unwrap().push_back(Ok(false));
            let legs = [("a".to_string(), None), ("b".to_string(), None), ("gone".to_string(), None)];
            let running = Some((Arc::clone(&api), Arc::clone(&e.alerter)));
            let paused = set_paused_with(&web, &running, &legs, Toggle::Pause).await.unwrap();
            assert_eq!(paused.ids, ["a", "b"]);
            let mut cancels = paused.cancels.clone();
            cancels.sort_by_key(|c| *c == Settled::Gone);
            assert_eq!(cancels, [Settled::Unconfirmed, Settled::Gone], "one confirmed, one not");
            assert!(saved(&e).iter().all(|c| c.paused));

            let stopped = None::<(Arc<Fake>, Arc<Alerter>)>;
            let resumed = set_paused_with(&web, &stopped, &legs, Toggle::Resume).await.unwrap();
            assert_eq!((resumed.ids, resumed.cancels), (vec!["a".to_string(), "b".to_string()], vec![]));
        }

        /// The engine as startup brings it up while a Pause runs: read
        /// before leg a's order is claimed, there is no engine yet; read
        /// after, it is running.
        struct StartsDuringThePause {
            engine: Arc<RwLock<AppState>>,
            api: Arc<Fake>,
            alerter: Arc<Alerter>,
        }

        impl EngineApi for StartsDuringThePause {
            type Api = Fake;
            async fn running(&self) -> Option<(Arc<Fake>, Arc<Alerter>)> {
                let claimed =
                    matches!(self.engine.read().await.order_status.get("a"), Some(OrderStatus::Cancelling { .. }));
                claimed.then(|| (Arc::clone(&self.api), Arc::clone(&self.alerter)))
            }
        }

        /// A Pause finds the engine's executor once it has claimed the
        /// orders and let go of the engine's lock, as a row's Pause always
        /// did: an engine that came up meanwhile, and may have placed the
        /// order just claimed, cancels it now rather than leaving it to the
        /// timer.
        #[tokio::test]
        async fn a_pause_finds_the_engine_after_claiming_the_orders() {
            let api = Fake::new(dec!(0.01), dec!(0.01));
            let e = live(&["a"]).await;
            let web = WebState::new(Arc::new(CredentialStore::open(e.dir.join("data")).unwrap()), Arc::clone(&e.state));
            let engine = StartsDuringThePause {
                engine: Arc::clone(&e.state),
                api: Arc::clone(&api),
                alerter: Arc::clone(&e.alerter),
            };
            let paused = set_paused_with(&web, &engine, &[("a".to_string(), None)], Toggle::Pause).await.unwrap();
            assert_eq!(*api.cancelled.lock().unwrap(), ["o-a"], "cancelled at once");
            assert_eq!(paused.cancels, [Settled::Gone]);
            assert_eq!(e.state.read().await.order_status.get("a"), Some(&OrderStatus::Idle));
        }

        /// The web state over `e`'s engine.
        fn web_of(e: &Env) -> WebState {
            WebState::new(Arc::new(CredentialStore::open(e.dir.join("data")).unwrap()), Arc::clone(&e.state))
        }

        /// An Edit of `was` to $100, all else kept.
        fn to_100(was: &MarketConfig) -> EditValues {
            EditValues {
                order_size: dec!(100),
                distance: was.distance,
                min_depth: was.min_depth_between,
                max_volatility: was.max_volatility,
                expires_at: None,
                new_benchmark: None,
            }
        }

        /// Make markets.json's writes wait (up to 2 s) for `api` to be asked
        /// to cancel, then save. The slot says, once a save ran, whether the
        /// cancel went out first.
        async fn save_after_a_cancel(e: &Env, api: &Arc<Fake>) -> Arc<std::sync::Mutex<Option<bool>>> {
            let cancel_first = Arc::new(std::sync::Mutex::new(None));
            let (exchange, seen) = (Arc::clone(api), Arc::clone(&cancel_first));
            e.state.write().await.markets_writer = Arc::new(move |path, configs| {
                let until = std::time::Instant::now() + std::time::Duration::from_secs(2);
                while exchange.cancelled.lock().unwrap().is_empty() && std::time::Instant::now() < until {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                *seen.lock().unwrap() = Some(!exchange.cancelled.lock().unwrap().is_empty());
                crate::storage::save_markets(path, configs)
            });
            cancel_first
        }

        /// Every write of markets.json fails.
        async fn saves_fail(e: &Env) {
            e.state.write().await.markets_writer = Arc::new(|_, _| Err(eyre::eyre!("disk full")));
        }

        /// A Pause sends its cancel before markets.json is written, so a slow
        /// disk never holds up pulling the order. The pause is still saved.
        #[tokio::test]
        async fn a_pause_cancels_before_it_saves() {
            let api = Fake::new(dec!(0.01), dec!(0.01));
            let e = live(&["a"]).await;
            let cancel_first = save_after_a_cancel(&e, &api).await;
            let running = Some((Arc::clone(&api), Arc::clone(&e.alerter)));
            let paused =
                set_paused_with(&web_of(&e), &running, &[("a".to_string(), None)], Toggle::Pause).await.unwrap();
            assert_eq!(*cancel_first.lock().unwrap(), Some(true), "the pause was saved before the cancel went out");
            assert_eq!(paused.cancels, [Settled::Gone]);
            assert!(saved(&e)[0].paused, "saved");
            assert_eq!(e.state.read().await.order_status.get("a"), Some(&OrderStatus::Idle));
        }

        /// An Edit of a live order's size sends its cancel before markets.json
        /// is written. The new size is still saved.
        #[tokio::test]
        async fn an_edit_of_a_live_order_cancels_before_it_saves() {
            let api = Fake::new(dec!(0.01), dec!(0.01));
            let e = live(&["a"]).await;
            let cancel_first = save_after_a_cancel(&e, &api).await;
            let running = Some((Arc::clone(&api), Arc::clone(&e.alerter)));
            let was = e.state.read().await.configs[0].clone();
            edit_leg(&web_of(&e), &running, "a", &was, &to_100(&was), None).await.unwrap();
            assert_eq!(*cancel_first.lock().unwrap(), Some(true), "the Edit was saved before the cancel went out");
            assert_eq!(*api.cancelled.lock().unwrap(), ["o-a"]);
            assert_eq!(saved(&e)[0].order_size, dec!(100), "saved");
            assert_eq!(e.state.read().await.order_status.get("a"), Some(&OrderStatus::Idle));
        }

        /// A Pause whose save fails once its cancel went out keeps the leg
        /// paused, so it can't place again; the pause stands, its failed save
        /// told apart from a refusal. The next save of markets.json writes it.
        #[tokio::test]
        async fn a_pause_whose_save_fails_stays_paused_and_the_next_save_keeps_it() {
            let api = Fake::new(dec!(0.01), dec!(0.01));
            let e = live(&["a"]).await;
            saves_fail(&e).await;
            let running = Some((Arc::clone(&api), Arc::clone(&e.alerter)));
            let paused = set_paused_with(&web_of(&e), &running, &[("a".to_string(), None)], Toggle::Pause).await;
            assert!(paused.is_ok(), "refused though the pause stands: {paused:?}");
            assert_eq!(*api.cancelled.lock().unwrap(), ["o-a"]);
            let mut s = e.state.write().await;
            assert!(s.configs[0].paused, "rolled back to running after its order was cancelled");
            assert_eq!(s.order_status.get("a"), Some(&OrderStatus::Idle));
            let placed = crate::engine::placer::begin_place(&mut s, "a", dec!(0.4), tokio::time::Instant::now());
            assert!(placed.is_none(), "placed again: {placed:?}");
            assert!(!saved(&e)[0].paused, "not on disk yet");
            s.markets_writer = Arc::new(crate::storage::save_markets);
            save_configs(&mut s).unwrap();
            assert!(saved(&e)[0].paused, "the next save wrote the pause");
        }

        /// What a live Edit whose save failed says: the save error, then that
        /// its leg is paused now, unsaved, as a failed Pause does.
        const EDIT_UNSAVED: &str = "Failed to save markets.json: disk full. 1 leg is paused now, but this wasn't \
                                    saved: a restart uses the last saved settings.";

        /// An Edit of a live order whose save fails once its cancel went out
        /// keeps its new values (the order was pulled for them) and pauses
        /// the leg, so it can't place with values that weren't saved, and
        /// says so. The next save of markets.json writes both.
        #[tokio::test]
        async fn an_edit_whose_save_fails_after_its_cancel_keeps_its_values_for_the_next_save() {
            let api = Fake::new(dec!(0.01), dec!(0.01));
            let e = live(&["a"]).await;
            saves_fail(&e).await;
            let running = Some((Arc::clone(&api), Arc::clone(&e.alerter)));
            let was = e.state.read().await.configs[0].clone();
            let failed = edit_leg(&web_of(&e), &running, "a", &was, &to_100(&was), None).await;
            assert_eq!(failed.unwrap_err(), EDIT_UNSAVED);
            assert_eq!(*api.cancelled.lock().unwrap(), ["o-a"]);
            let mut s = e.state.write().await;
            assert_eq!(s.configs[0].order_size, dec!(100), "the Edit its order was cancelled for was undone");
            assert!(s.configs[0].paused, "left running on values that weren't saved");
            assert_eq!(s.order_status.get("a"), Some(&OrderStatus::Idle));
            let placed = crate::engine::placer::begin_place(&mut s, "a", dec!(0.4), tokio::time::Instant::now());
            assert!(placed.is_none(), "placed on values that weren't saved: {placed:?}");
            assert_eq!(saved(&e)[0].order_size, was.order_size, "not on disk yet");
            s.markets_writer = Arc::new(crate::storage::save_markets);
            save_configs(&mut s).unwrap();
            assert_eq!((saved(&e)[0].order_size, saved(&e)[0].paused), (dec!(100), true), "the next save wrote both");
        }

        /// Whether the quote loop was poked: a poke not yet taken is kept.
        async fn poked(web: &WebState) -> bool {
            tokio::time::timeout(std::time::Duration::from_millis(200), web.quote_nudge.notified()).await.is_ok()
        }

        /// From the claim of its order until its save's outcome is known, a
        /// live Edit's leg can't place, even once the cancel is confirmed;
        /// after a failed save it still can't, and the quoter isn't poked.
        #[tokio::test]
        async fn an_edit_whose_save_fails_never_lets_its_leg_place() {
            let api = Fake::new(dec!(0.01), dec!(0.01));
            let e = live(&["a"]).await;
            let web = web_of(&e);
            // The save fails once the cancel went out and had time to be confirmed.
            let exchange = Arc::clone(&api);
            e.state.write().await.markets_writer = Arc::new(move |_, _| {
                let until = std::time::Instant::now() + std::time::Duration::from_secs(2);
                while exchange.cancelled.lock().unwrap().is_empty() && std::time::Instant::now() < until {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
                Err(eyre::eyre!("disk full"))
            });
            let (placed, stop) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicBool::new(false)));
            let quoter = tokio::spawn({
                let (engine, placed, stop) = (Arc::clone(&e.state), Arc::clone(&placed), Arc::clone(&stop));
                async move {
                    while !stop.load(SeqCst) {
                        let mut s = engine.write().await;
                        let now = tokio::time::Instant::now();
                        if crate::engine::placer::begin_place(&mut s, "a", dec!(0.4), now).is_some() {
                            placed.store(true, SeqCst);
                            return;
                        }
                        drop(s);
                        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
                    }
                }
            });
            let running = Some((Arc::clone(&api), Arc::clone(&e.alerter)));
            let was = e.state.read().await.configs[0].clone();
            let failed = edit_leg(&web, &running, "a", &was, &to_100(&was), None).await;
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            stop.store(true, SeqCst);
            quoter.await.unwrap();
            assert!(!placed.load(SeqCst), "placed on values that weren't saved");
            assert!(!poked(&web).await, "the quoter was poked to place");
            assert_eq!(failed.unwrap_err(), EDIT_UNSAVED);
        }

        /// Leg a's market under a real condition id (a reward-zone switch
        /// needs one), and the Edit form's choice to turn its switch on.
        async fn zone_on_choice(e: &Env, web: &WebState) -> (String, Option<(bool, Option<u64>)>) {
            let cid = format!("0x{:064x}", 7);
            e.state.write().await.configs[0].condition_id = cid.clone();
            (cid, Some((true, Some(web.zone_revision.load(std::sync::atomic::Ordering::Relaxed)))))
        }

        /// An Edit of a live order's size that also turns the market's
        /// reward-zone switch on, whose markets.json save fails once the
        /// cancel went out: the switch is left as it was, in memory and on
        /// disk, as when a save failed before the cancel was sent first.
        #[tokio::test]
        async fn an_edit_whose_save_fails_leaves_the_zone_switch_as_it_was() {
            let api = Fake::new(dec!(0.01), dec!(0.01));
            let e = live(&["a"]).await;
            let web = web_of(&e);
            let (cid, choice) = zone_on_choice(&e, &web).await;
            saves_fail(&e).await;
            let running = Some((Arc::clone(&api), Arc::clone(&e.alerter)));
            let was = e.state.read().await.configs[0].clone();
            let failed = edit_leg(&web, &running, "a", &was, &to_100(&was), choice).await;
            assert_eq!(failed.unwrap_err(), EDIT_UNSAVED);
            let s = e.state.read().await;
            assert!(!s.zone_fallback.contains(&cid), "the switch took effect though the Edit wasn't saved");
            assert!(!s.zone_file.exists(), "zone.json written");
        }

        /// The same Edit, saved: its order is cancelled, then markets.json
        /// and the switch are saved.
        #[tokio::test]
        async fn an_edit_of_a_live_order_with_a_zone_switch_saves_both() {
            let api = Fake::new(dec!(0.01), dec!(0.01));
            let e = live(&["a"]).await;
            let web = web_of(&e);
            let (cid, choice) = zone_on_choice(&e, &web).await;
            let running = Some((Arc::clone(&api), Arc::clone(&e.alerter)));
            let was = e.state.read().await.configs[0].clone();
            edit_leg(&web, &running, "a", &was, &to_100(&was), choice).await.unwrap();
            assert_eq!(*api.cancelled.lock().unwrap(), ["o-a"]);
            assert_eq!(saved(&e)[0].order_size, dec!(100));
            let s = e.state.read().await;
            assert!(s.zone_fallback.contains(&cid), "switch on");
            assert!(crate::storage::load_zone_markets(&s.zone_file).unwrap().contains(&cid), "switch saved");
        }

        /// The engine as found while another engine step holds its write
        /// lock: the lookup takes the lock, keeps it in a task of its own
        /// until `release` is notified, and finds no engine running.
        struct HoldsTheLock {
            engine: Arc<RwLock<AppState>>,
            release: Arc<tokio::sync::Notify>,
        }

        impl EngineApi for HoldsTheLock {
            type Api = Fake;
            async fn running(&self) -> Option<(Arc<Fake>, Arc<Alerter>)> {
                let held = Arc::clone(&self.engine).write_owned().await;
                let release = Arc::clone(&self.release);
                tokio::spawn(async move {
                    release.notified().await;
                    drop(held);
                });
                None
            }
        }

        /// Run `request` until it waits on the engine's lock, then drop it, as
        /// when the owner closes the tab; then free the lock.
        async fn drop_while_the_lock_is_held(request: impl std::future::Future, engine: &HoldsTheLock) {
            let dropped = tokio::time::timeout(std::time::Duration::from_millis(100), request).await;
            assert!(dropped.is_err(), "it finished while the engine held the lock");
            engine.release.notify_one();
        }

        /// Wait (up to 5 s) until `done`.
        async fn eventually(what: &str, done: impl Fn() -> bool) {
            let waited = tokio::time::timeout(std::time::Duration::from_secs(5), async {
                while !done() {
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            });
            assert!(waited.await.is_ok(), "{what}");
        }

        /// A Pause whose request is dropped (the tab closed) while its save
        /// waits for the engine's lock is still saved once the lock is free:
        /// the leg is paused in memory and its order claimed by then.
        #[tokio::test]
        async fn a_pause_dropped_while_its_save_waits_for_the_lock_is_still_saved() {
            let e = live(&["a"]).await;
            let web = web_of(&e);
            let engine = HoldsTheLock { engine: Arc::clone(&e.state), release: Arc::new(tokio::sync::Notify::new()) };
            let legs = [("a".to_string(), None)];
            drop_while_the_lock_is_held(set_paused_with(&web, &engine, &legs, Toggle::Pause), &engine).await;
            eventually("the pause was never saved", || saved(&e)[0].paused).await;
            assert!(e.state.read().await.configs[0].paused);
        }

        /// The engine as found when its lookup never answers: a request
        /// waits there until it is dropped.
        struct NeverAnswers;

        impl EngineApi for NeverAnswers {
            type Api = Fake;
            async fn running(&self) -> Option<(Arc<Fake>, Arc<Alerter>)> {
                std::future::pending().await
            }
        }

        /// An Edit of a live order whose request is dropped (the tab closed)
        /// before its cancel is settled is still saved: its new size is
        /// written all the same. (Its save holds the lock its order was
        /// claimed under, so it never waits for another engine step.)
        #[tokio::test]
        async fn an_edit_dropped_before_its_cancel_is_settled_is_still_saved() {
            let e = live(&["a"]).await;
            let web = web_of(&e);
            let was = e.state.read().await.configs[0].clone();
            let values = to_100(&was);
            let request = edit_leg(&web, &NeverAnswers, "a", &was, &values, None);
            let dropped = tokio::time::timeout(std::time::Duration::from_millis(100), request).await;
            assert!(dropped.is_err(), "it finished without settling its cancel");
            eventually("the Edit was never saved", || saved(&e)[0].order_size == dec!(100)).await;
        }
    }

    /// A fill's pause that couldn't be saved must not be lost when the fill
    /// is learned again: a restart would read the leg unpaused and buy.
    mod unsaved_fill_pause {
        use std::sync::Arc;
        use std::time::Duration;

        use rust_decimal_macros::dec;
        use tokio::sync::Notify;
        use tokio::task::JoinHandle;

        use super::{remove_leg, set_paused, Removal};
        use crate::creds::CredentialStore;
        use crate::engine::placer::reconcile;
        use crate::engine::test_support::{alerts, env, leg, Env, Fake, TOKEN};
        use crate::types::{MarketConfig, OrderStatus};
        use crate::web::WebState;

        fn saved(e: &Env) -> Vec<MarketConfig> {
            serde_json::from_str(&std::fs::read_to_string(e.dir.join("markets.json")).unwrap()).unwrap()
        }

        /// Leg a's order "old" filled. The order check's lookup of it is out
        /// (its reply held) when a Remove's cancel finds the fill while
        /// markets.json can't be written (the disk is full): the remove can't
        /// save, so the leg is kept, paused in memory, and its pause isn't
        /// saved either. Then the file can be written again, as it was.
        /// Returns the env, the held reply and the order check.
        async fn fill_pause_not_saved() -> (Env, Arc<Notify>, JoinHandle<usize>) {
            let e = env(vec![leg("a", dec!(0.01))]);
            let live = OrderStatus::Live { order_id: "old".into(), price: dec!(0.4) };
            e.state.write().await.order_status.insert("a".into(), live);
            let api = Fake::new(dec!(0.01), dec!(0.01));
            api.fill("old");
            let reply = Arc::new(Notify::new());
            *api.lookup_gate.lock().unwrap() = Some(Arc::clone(&reply));
            let check = tokio::spawn({
                let (api, state, alerter) = (Arc::clone(&api), Arc::clone(&e.state), Arc::clone(&e.alerter));
                async move { reconcile(&*api, &state, &alerter, TOKEN).await }
            });
            tokio::time::timeout(Duration::from_secs(5), async {
                while api.looked_up.lock().unwrap().is_empty() {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            })
            .await
            .unwrap();
            let file = e.dir.join("markets.json");
            let before = std::fs::read_to_string(&file).unwrap();
            std::fs::remove_file(&file).unwrap();
            std::fs::create_dir(&file).unwrap();
            let outcome = remove_leg(&e.state, Some((api.as_ref(), &*e.alerter)), "a").await;
            assert!(matches!(&outcome, Removal::Kept(f) if f.contains("saving failed")), "{outcome:?}");
            assert!(alerts(&e).contains("'leg a' is paused but the pause could not be saved"), "{}", alerts(&e));
            std::fs::remove_dir(&file).unwrap();
            std::fs::write(&file, before).unwrap();
            (e, reply, check)
        }

        /// Once the file can be written again, the order check's late answer
        /// (MATCHED) saves the pause. The owner was told of the fill once.
        #[tokio::test]
        async fn a_fill_pause_that_could_not_be_saved_is_saved_when_the_fill_is_seen_again() {
            let (e, reply, check) = fill_pause_not_saved().await;
            reply.notify_one();
            check.await.unwrap();
            assert!(saved(&e).iter().any(|c| c.id == "a" && c.paused), "the pause is saved now");
            assert_eq!(alerts(&e).matches("Order filled · leg a").count(), 1, "{}", alerts(&e));
        }

        /// The same, but the owner resumes the leg before the fill is seen
        /// again: the Resume stands, in memory and in markets.json.
        #[tokio::test]
        async fn a_resume_before_the_fill_is_seen_again_stands() {
            let (e, reply, check) = fill_pause_not_saved().await;
            let store = CredentialStore::open(e.dir.join("data")).unwrap();
            let web = WebState::new(Arc::new(store), Arc::clone(&e.state));
            set_paused(&web, &[("a".into(), None)], false).await.unwrap();
            reply.notify_one();
            check.await.unwrap();
            assert!(!e.state.read().await.configs[0].paused, "paused again after the Resume");
            assert!(saved(&e).iter().any(|c| c.id == "a" && !c.paused), "saved unpaused");
            assert_eq!(alerts(&e).matches("Order filled · leg a").count(), 1, "{}", alerts(&e));
        }
    }

    #[cfg(unix)]
    mod startup_check {
        use std::sync::Arc;

        use rust_decimal_macros::dec;

        use super::super::startup_check_pending;
        use crate::creds::CredentialStore;
        use crate::engine::test_support::{env, leg};
        use crate::web::WebState;

        /// Before the startup check (AwaitingWallet), Remove waits whenever a
        /// wallet may be saved, including one whose file can't be checked, and
        /// goes ahead only when there is surely none.
        #[tokio::test]
        async fn remove_waits_when_the_wallet_cannot_be_checked() {
            use std::os::unix::fs::PermissionsExt;
            let e = env(vec![leg("a", dec!(0.01))]);
            let data = e.dir.join("data");
            let state = WebState::new(Arc::new(CredentialStore::open(&data).unwrap()), Arc::clone(&e.state));
            assert!(!startup_check_pending(&state, "a").await, "no wallet saved");

            state.store.set_wallet("0xprivkey", "0xWalletAddr").unwrap();
            assert!(startup_check_pending(&state, "a").await, "a wallet saved");

            std::fs::set_permissions(&data, std::fs::Permissions::from_mode(0o600)).unwrap();
            let checkable = data.join("wallet.enc").try_exists().is_ok();
            let pending = startup_check_pending(&state, "a").await;
            std::fs::set_permissions(&data, std::fs::Permissions::from_mode(0o700)).unwrap();
            let _ = std::fs::remove_dir_all(&e.dir);
            if checkable {
                eprintln!("skipped: permissions aren't enforced for this user (root?)");
                return;
            }
            assert!(pending, "a wallet that can't be checked may be saved");
        }
    }

    mod remove {
        use std::sync::Arc;
        use std::time::Duration;

        use rust_decimal_macros::dec;
        use tokio::sync::Notify;

        use super::{remove_leg, Removal};
        use crate::engine::test_support::{alerts, assert_paused_for_fill, env, leg, Env, Fake, TOKEN};
        use crate::types::OrderStatus;

        fn live(order_id: &str) -> OrderStatus {
            OrderStatus::Live { order_id: order_id.into(), price: dec!(0.4) }
        }

        /// One leg "a" holding `status`.
        async fn leg_with(status: OrderStatus) -> Env {
            let e = env(vec![leg("a", dec!(0.01))]);
            e.state.write().await.order_status.insert("a".into(), status);
            e
        }

        /// A Polymarket whose cancel replies only once the gate is notified.
        fn slow_cancel() -> (Arc<Fake>, Arc<Notify>) {
            let fake = Fake::new(dec!(0.01), dec!(0.01));
            let gate = Arc::new(Notify::new());
            *fake.verify_gate.lock().unwrap() = Some(Arc::clone(&gate));
            (fake, gate)
        }

        /// Waits until the remove has sent its cancel of `order_id`.
        async fn cancel_sent(fake: &Fake, order_id: &str) {
            tokio::time::timeout(Duration::from_secs(5), async {
                while !fake.cancelled.lock().unwrap().iter().any(|o| o == order_id) {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            })
            .await
            .unwrap();
        }

        fn saved(e: &Env) -> String {
            std::fs::read_to_string(e.dir.join("markets.json")).unwrap()
        }

        /// Resume in another tab while Remove waits on a slow cancel; the engine
        /// quotes the resumed leg again (a new order). When the cancel returns,
        /// the leg must be kept with that order tracked: deleting it would leave
        /// the order resting on Polymarket with nothing tracking it.
        #[tokio::test]
        async fn a_leg_resumed_during_its_remove_keeps_its_new_order_tracked() {
            let e = leg_with(live("old")).await;
            let (fake, gate) = slow_cancel();
            let remove = tokio::spawn({
                let state = Arc::clone(&e.state);
                let (fake, alerter) = (Arc::clone(&fake), Arc::clone(&e.alerter));
                async move { remove_leg(&state, Some((fake.as_ref(), &*alerter)), "a").await }
            });
            cancel_sent(&fake, "old").await;
            {
                let mut s = e.state.write().await;
                // Resume, as set_paused(false) does...
                s.configs[0].paused = false;
                // ...and the engine, once the old order is off the book, places a new one.
                s.order_status.insert("a".into(), OrderStatus::Idle);
                s.order_status.insert("a".into(), live("new"));
            }
            gate.notify_one();
            let outcome = remove.await.unwrap();

            let s = e.state.read().await;
            assert!(s.configs.iter().any(|c| c.id == "a"), "the leg holding the new order is kept: {outcome:?}");
            assert_eq!(s.order_status.get("a"), Some(&live("new")), "the new order is still tracked");
            assert!(
                matches!(&outcome, Removal::Kept(flash) if flash.contains("was resumed while it was being removed")),
                "{outcome:?}"
            );
            assert!(saved(&e).contains("\"id\": \"a\""), "kept in markets.json too");
        }

        /// While the remove's cancel runs the leg is Cancelling, so resuming it
        /// can't get a second order placed beside the old one. Once the cancel
        /// confirms, the resumed leg is freed and kept.
        #[tokio::test]
        async fn a_leg_resumed_during_its_remove_is_not_placed_until_the_cancel_confirms() {
            let e = leg_with(live("old")).await;
            let (fake, gate) = slow_cancel();
            let remove = tokio::spawn({
                let state = Arc::clone(&e.state);
                let (fake, alerter) = (Arc::clone(&fake), Arc::clone(&e.alerter));
                async move { remove_leg(&state, Some((fake.as_ref(), &*alerter)), "a").await }
            });
            cancel_sent(&fake, "old").await;
            {
                let mut s = e.state.write().await;
                s.configs[0].paused = false;
                assert!(
                    matches!(s.order_status.get("a"), Some(OrderStatus::Cancelling { order_id, .. }) if order_id == "old")
                );
                let placed = crate::engine::placer::begin_place(&mut s, "a", dec!(0.39), tokio::time::Instant::now());
                assert_eq!(placed, None, "nothing placed beside the order being cancelled");
            }
            gate.notify_one();
            let outcome = remove.await.unwrap();

            let mut s = e.state.write().await;
            assert!(matches!(&outcome, Removal::Kept(flash) if flash.contains("leg a was resumed")), "{outcome:?}");
            assert!(s.configs.iter().any(|c| c.id == "a" && !c.paused), "kept, resumed");
            assert_eq!(s.order_status.get("a"), Some(&OrderStatus::Idle));
            let placed = crate::engine::placer::begin_place(&mut s, "a", dec!(0.39), tokio::time::Instant::now());
            assert!(placed.is_some(), "free to quote again");
        }

        #[tokio::test]
        async fn removing_a_leg_cancels_its_order_then_deletes_it() {
            let e = leg_with(live("old")).await;
            let fake = Fake::new(dec!(0.01), dec!(0.01));
            let outcome = remove_leg(&e.state, Some((fake.as_ref(), &*e.alerter)), "a").await;

            assert!(
                matches!(&outcome, Removal::Removed { unsubscribe } if unsubscribe == &[crate::engine::test_support::TOKEN]),
                "{outcome:?}"
            );
            assert_eq!(*fake.cancelled.lock().unwrap(), vec!["old".to_string()]);
            let s = e.state.read().await;
            assert!(s.configs.is_empty() && !s.order_status.contains_key("a"));
            assert!(!saved(&e).contains("\"id\": \"a\""), "{}", saved(&e));
        }

        /// The leg's order filled before Remove's cancel reached it: answered
        /// "order already matched". Nothing is left to cancel and a deleted leg
        /// can't buy, so it is deleted as before, and the owner is told of the
        /// fill once (no pause to speak of).
        #[tokio::test]
        async fn a_remove_whose_order_filled_deletes_the_leg_and_reports_the_fill() {
            let e = leg_with(live("old")).await;
            let fake = Fake::new(dec!(0.01), dec!(0.01));
            fake.fill("old");
            let outcome = remove_leg(&e.state, Some((fake.as_ref(), &*e.alerter)), "a").await;
            assert!(matches!(outcome, Removal::Removed { .. }), "{outcome:?}");
            assert!(e.state.read().await.configs.is_empty());
            assert!(!saved(&e).contains("\"id\": \"a\""), "{}", saved(&e));
            let said = alerts(&e);
            assert_eq!(said.matches("Order filled · leg a: BUY filled.").count(), 1, "{said}");
            assert!(!said.contains("The leg is paused"), "{said}");
        }

        /// A removed leg's fill is real money: its alert names the leg's
        /// market, so a Discord notification for that market's fills sends it.
        #[tokio::test]
        async fn a_removed_legs_fill_alert_names_its_market() {
            let e = leg_with(live("old")).await;
            let fake = Fake::new(dec!(0.01), dec!(0.01));
            fake.fill("old");
            let outcome = remove_leg(&e.state, Some((fake.as_ref(), &*e.alerter)), "a").await;
            assert!(matches!(outcome, Removal::Removed { .. }), "{outcome:?}");
            let (kind, market) = crate::engine::test_support::kind_of(&e, "Order filled · leg a");
            assert_eq!((kind, market.as_deref()), (crate::types::AlertKind::Fill, Some("0xabc")));
        }

        /// The removed leg's side and market link are taken before it is
        /// deleted, so its fill's Discord embed shows them. The Activity
        /// text is unchanged.
        #[tokio::test(start_paused = true)]
        async fn a_removed_legs_fill_embed_shows_its_side_and_link() {
            use crate::engine::test_support::{discord_alerter, next_embed};
            let e = env(vec![crate::types::MarketConfig { token_label: "No".into(), ..leg("a", dec!(0.01)) }]);
            e.state.write().await.order_status.insert("a".into(), live("old"));
            let (alerter, mut posted) = discord_alerter(&e);
            let fake = Fake::new(dec!(0.01), dec!(0.01));
            fake.fill("old");
            let outcome = remove_leg(&e.state, Some((fake.as_ref(), &alerter)), "a").await;
            assert!(matches!(outcome, Removal::Removed { .. }), "{outcome:?}");
            let said = alerts(&e);
            assert_eq!(said.matches("\"message\":\"Order filled · leg a: BUY filled.\"").count(), 1, "{said}");

            let embed = next_embed(&mut posted).await;
            assert_eq!(embed["title"], "Order filled");
            assert_eq!(embed["description"], "[leg a](https://bot.example.com/markets/view?slug=x)\nBUY filled.");
            assert_eq!(embed["footer"]["text"], "No · Polyfarmer");
        }

        /// Resumed in another tab while Remove's cancel ran, and the order
        /// turns out filled. The guard wins as before: the resumed leg is kept.
        /// The fill then pauses it (saved) with one "Order filled" alert, so it
        /// doesn't quote again until it is resumed once more.
        #[tokio::test]
        async fn a_leg_resumed_during_its_remove_whose_order_filled_is_kept_and_paused() {
            let e = leg_with(live("old")).await;
            let (fake, gate) = slow_cancel();
            let remove = tokio::spawn({
                let state = Arc::clone(&e.state);
                let (fake, alerter) = (Arc::clone(&fake), Arc::clone(&e.alerter));
                async move { remove_leg(&state, Some((fake.as_ref(), &*alerter)), "a").await }
            });
            cancel_sent(&fake, "old").await;
            e.state.write().await.configs[0].paused = false; // Resume, as set_paused(false) does
            fake.fill("old");
            gate.notify_one();
            let outcome = remove.await.unwrap();
            assert!(
                matches!(&outcome, Removal::Kept(flash) if flash.contains("was resumed while it was being removed")),
                "{outcome:?}"
            );
            assert_paused_for_fill(&e, "a", OrderStatus::Idle, None).await;
        }

        /// Unchanged: a remove whose cancel is confirmed plainly says nothing
        /// about a fill.
        #[tokio::test]
        async fn a_plain_remove_reports_no_fill() {
            let e = leg_with(live("old")).await;
            let fake = Fake::new(dec!(0.01), dec!(0.01));
            let outcome = remove_leg(&e.state, Some((fake.as_ref(), &*e.alerter)), "a").await;
            assert!(matches!(outcome, Removal::Removed { .. }), "{outcome:?}");
            assert!(!alerts(&e).contains("Order filled"), "{}", alerts(&e));
        }

        /// A pause whose cancel is still unconfirmed left the leg Cancelling:
        /// removing it cancels that order and deletes the leg.
        #[tokio::test]
        async fn removing_a_leg_still_cancelling_cancels_that_order() {
            let e =
                leg_with(OrderStatus::Cancelling { order_id: "old".into(), since: std::time::Instant::now() }).await;
            e.state.write().await.configs[0].paused = true;
            let fake = Fake::new(dec!(0.01), dec!(0.01));
            let outcome = remove_leg(&e.state, Some((fake.as_ref(), &*e.alerter)), "a").await;

            assert!(matches!(outcome, Removal::Removed { .. }), "{outcome:?}");
            assert_eq!(*fake.cancelled.lock().unwrap(), vec!["old".to_string()]);
            assert!(e.state.read().await.configs.is_empty());
        }

        /// An unconfirmed cancel keeps the leg, paused and saved, still holding
        /// its order as Cancelling: the engine's timer retries that cancel and
        /// places nothing for the leg meanwhile.
        #[tokio::test]
        async fn an_unconfirmed_cancel_keeps_the_leg_paused_and_its_order_tracked() {
            let e = leg_with(live("old")).await;
            let fake = Fake::new(dec!(0.01), dec!(0.01));
            fake.verify.lock().unwrap().push_back(Err("checking order old timed out after 10s".into()));
            let outcome = remove_leg(&e.state, Some((fake.as_ref(), &*e.alerter)), "a").await;

            assert!(
                matches!(&outcome, Removal::Kept(flash) if flash.contains("Couldn't cancel its order on Polymarket")),
                "{outcome:?}"
            );
            let s = e.state.read().await;
            assert!(s.configs.iter().any(|c| c.id == "a" && c.paused), "kept, paused");
            assert!(
                matches!(s.order_status.get("a"), Some(OrderStatus::Cancelling { order_id, .. }) if order_id == "old"),
                "still tracked"
            );
            assert!(saved(&e).contains("\"paused\": true"), "{}", saved(&e));
        }

        /// A placement on a's market came back unclear, so an order nobody
        /// tracks may rest there until the order check finds and cancels it.
        /// Removing a, the market's last leg, before that check would drop the
        /// market from every later check (timer, shutdown, next start). a is
        /// kept, paused and saved, until the check is done; then it can go.
        #[tokio::test]
        async fn the_last_leg_of_a_market_waiting_on_an_order_check_is_kept_until_the_check() {
            let e = leg_with(OrderStatus::Idle).await;
            {
                let mut s = e.state.write().await;
                s.configs[0].paused = true;
                s.reconcile_tokens.insert(TOKEN.into());
            }
            let fake = Fake::new(dec!(0.01), dec!(0.01));
            fake.open.lock().unwrap().insert(TOKEN.into(), vec!["0xstray".into()]);
            let outcome = remove_leg(&e.state, Some((fake.as_ref(), &*e.alerter)), "a").await;

            let flash = "leg a's market is waiting on an order check (a placement's answer was unclear), so it was \
                         kept, paused, until the check is done. Remove it again in a moment.";
            assert!(matches!(&outcome, Removal::Kept(f) if f == flash), "{outcome:?}");
            {
                let s = e.state.read().await;
                assert!(s.configs.iter().any(|c| c.id == "a" && c.paused), "kept, paused");
                assert_eq!(s.farmed_tokens(), vec![TOKEN.to_string()], "its market is still checked");
                assert_eq!(s.order_status.get("a"), Some(&OrderStatus::Idle));
            }
            assert!(saved(&e).contains("\"paused\": true"), "{}", saved(&e));
            assert!(fake.cancelled.lock().unwrap().is_empty(), "nothing of its own to cancel");

            crate::engine::placer::reconcile(fake.as_ref(), &e.state, &e.alerter, TOKEN).await;
            assert_eq!(*fake.bulk_cancelled.lock().unwrap(), vec!["0xstray".to_string()], "the check cancels it");
            assert!(e.state.read().await.reconcile_tokens.is_empty());
            let outcome = remove_leg(&e.state, Some((fake.as_ref(), &*e.alerter)), "a").await;
            assert!(matches!(outcome, Removal::Removed { .. }), "{outcome:?}");
            assert!(e.state.read().await.configs.is_empty());
        }

        /// The same mark with another leg on a's market: the market stays
        /// checked through b, so a is removed as before.
        #[tokio::test]
        async fn a_leg_with_another_on_its_market_waiting_on_an_order_check_is_removed() {
            let e = env(vec![leg("a", dec!(0.01)), leg("b", dec!(0.01))]);
            {
                let mut s = e.state.write().await;
                s.configs[0].paused = true;
                s.order_status.insert("a".into(), OrderStatus::Idle);
                s.reconcile_tokens.insert(TOKEN.into());
            }
            let fake = Fake::new(dec!(0.01), dec!(0.01));
            let outcome = remove_leg(&e.state, Some((fake.as_ref(), &*e.alerter)), "a").await;

            assert!(matches!(&outcome, Removal::Removed { unsubscribe } if unsubscribe.is_empty()), "{outcome:?}");
            let s = e.state.read().await;
            assert_eq!(s.configs.iter().map(|c| c.id.as_str()).collect::<Vec<_>>(), vec!["b"]);
            assert!(s.reconcile_tokens.contains(TOKEN), "still to be checked, through b");
            assert!(!saved(&e).contains("\"id\": \"a\""), "{}", saved(&e));
        }

        /// a's order is being cancelled by its Remove, and b, the other leg
        /// on the market, is removed meanwhile: a is now the market's last
        /// leg, and the market waits on an order check. When a's cancel
        /// confirms, a is kept, paused and saved, as if it had been the last
        /// leg from the start.
        #[tokio::test]
        async fn a_leg_left_last_on_a_market_waiting_on_an_order_check_during_its_remove_is_kept() {
            let e = env(vec![leg("a", dec!(0.01)), leg("b", dec!(0.01))]);
            {
                let mut s = e.state.write().await;
                s.order_status.insert("a".into(), live("old"));
                s.order_status.insert("b".into(), OrderStatus::Idle);
                s.reconcile_tokens.insert(TOKEN.into()); // b's placement came back unclear
            }
            let (fake, gate) = slow_cancel();
            let remove = tokio::spawn({
                let state = Arc::clone(&e.state);
                let (fake, alerter) = (Arc::clone(&fake), Arc::clone(&e.alerter));
                async move { remove_leg(&state, Some((fake.as_ref(), &*alerter)), "a").await }
            });
            cancel_sent(&fake, "old").await;
            let other = remove_leg(&e.state, Some((fake.as_ref(), &*e.alerter)), "b").await;
            assert!(matches!(other, Removal::Removed { .. }), "a is still on the market: {other:?}");
            gate.notify_one();
            let outcome = remove.await.unwrap();

            assert!(matches!(&outcome, Removal::Kept(f) if f.contains("waiting on an order check")), "{outcome:?}");
            let s = e.state.read().await;
            assert!(s.configs.iter().any(|c| c.id == "a" && c.paused), "kept, paused");
            assert_eq!(s.order_status.get("a"), Some(&OrderStatus::Idle), "its own order is cancelled");
            assert_eq!(s.farmed_tokens(), vec![TOKEN.to_string()], "its market is still checked");
            assert!(saved(&e).contains("\"id\": \"a\"") && saved(&e).contains("\"paused\": true"), "{}", saved(&e));
        }

        /// a is the last leg on a market waiting on an order check, and holds
        /// an order of its own (live, or a cancel still unconfirmed). Remove
        /// cancels that order at once, as it always has, and only then keeps
        /// a, paused and saved, for the check.
        #[tokio::test]
        async fn the_last_leg_of_a_market_waiting_on_an_order_check_has_its_own_order_cancelled_at_once() {
            let cancelling = OrderStatus::Cancelling { order_id: "old".into(), since: std::time::Instant::now() };
            for status in [live("old"), cancelling] {
                let e = leg_with(status.clone()).await;
                e.state.write().await.reconcile_tokens.insert(TOKEN.into());
                let outcome = remove_marked_last_leg_with_its_order(&e).await;
                assert_kept_with_its_order_cancelled(&e, &outcome, &format!("{status:?}"));
            }
        }

        /// The same, reached the other way round: b, the other leg on the
        /// market, is removed first (a is still there, so b goes), then a.
        #[tokio::test]
        async fn a_leg_left_last_on_a_market_waiting_on_an_order_check_has_its_own_order_cancelled_at_once() {
            let e = env(vec![leg("a", dec!(0.01)), leg("b", dec!(0.01))]);
            {
                let mut s = e.state.write().await;
                s.order_status.insert("a".into(), live("old"));
                s.order_status.insert("b".into(), OrderStatus::Idle);
                s.reconcile_tokens.insert(TOKEN.into()); // b's placement came back unclear
            }
            let other =
                remove_leg(&e.state, Some((Fake::new(dec!(0.01), dec!(0.01)).as_ref(), &*e.alerter)), "b").await;
            assert!(matches!(other, Removal::Removed { .. }), "a is still on the market: {other:?}");
            let outcome = remove_marked_last_leg_with_its_order(&e).await;
            assert_kept_with_its_order_cancelled(&e, &outcome, "after b");
        }

        /// Removes a, whose order "old" rests on a Polymarket that keeps its
        /// book; returns the outcome once the cancel has been checked.
        async fn remove_marked_last_leg_with_its_order(e: &Env) -> Removal {
            let fake = Fake::new(dec!(0.01), dec!(0.01));
            *fake.keeps_book.lock().unwrap() = true;
            fake.open.lock().unwrap().insert(TOKEN.into(), vec!["old".into()]);
            let outcome = remove_leg(&e.state, Some((fake.as_ref(), &*e.alerter)), "a").await;
            assert_eq!(*fake.cancelled.lock().unwrap(), vec!["old".to_string()], "cancelled at once: {outcome:?}");
            assert!(fake.open.lock().unwrap()[TOKEN].is_empty(), "off the book");
            outcome
        }

        fn assert_kept_with_its_order_cancelled(e: &Env, outcome: &Removal, case: &str) {
            assert!(
                matches!(outcome, Removal::Kept(f) if f.contains("waiting on an order check")),
                "{case}: {outcome:?}"
            );
            let s = e.state.try_read().unwrap();
            assert!(s.configs.iter().any(|c| c.id == "a" && c.paused), "{case}: kept, paused");
            assert_eq!(s.order_status.get("a"), Some(&OrderStatus::Idle), "{case}: its order is gone");
            assert_eq!(s.farmed_tokens(), vec![TOKEN.to_string()], "{case}: its market is still checked");
            assert!(saved(e).contains("\"id\": \"a\"") && saved(e).contains("\"paused\": true"), "{case}");
        }
    }

    /// A placement whose BUY may be on its way to Polymarket keeps its leg
    /// until Polymarket answers: an Edit, Pause or Remove meanwhile must not
    /// let the engine send a second BUY beside it, nor lose the first.
    mod placement_fence {
        use std::sync::Arc;
        use std::time::Duration;

        use axum::extract::{Form, Path, State};
        use rust_decimal::Decimal;
        use rust_decimal_macros::dec;
        use tokio::sync::Notify;
        use tower_sessions::Session;

        use super::{csrf_token, edit_submit, remove_leg, set_paused, EditForm, Removal};
        use crate::creds::CredentialStore;
        use crate::engine::orderbook::TokenBook;
        use crate::engine::test_support::{alerts, env, leg, Env, Fake, TOKEN};
        use crate::engine::{pairing, placer, runner};
        use crate::types::OrderStatus;
        use crate::web::WebState;

        /// Leg a ($150, 2.3¢ under the best bid, $500 ahead needed) on a 30¢
        /// book with $600 of other bids: it quotes 27¢. The fake exchange
        /// gives each order its own id.
        fn farming_a() -> (Env, WebState, Arc<Fake>) {
            let e = env(vec![leg("a", dec!(0.01))]);
            let mut book = TokenBook { best_bid: Some(dec!(0.30)), best_ask: Some(dec!(0.31)), ..Default::default() };
            book.bids.insert(dec!(0.30), dec!(2000));
            e.state.try_write().unwrap().books.insert(TOKEN.into(), book);
            let store = CredentialStore::open(e.dir.join("data")).unwrap();
            let state = WebState::new(Arc::new(store), Arc::clone(&e.state));
            state.caches.min_order_size.put(TOKEN, dec!(5));
            let api = Fake::new(dec!(0.01), dec!(0.01));
            *api.keeps_book.lock().unwrap() = true;
            (e, state, api)
        }

        /// A quote pass, as the engine runs one on a nudge or the 30 s timer.
        async fn quote_pass(e: &Env, api: &Arc<Fake>) {
            let decided = pairing::decide(&mut *e.state.write().await, |_| true, tokio::time::Instant::now());
            runner::execute(decided, api, &e.state, &e.alerter, &Arc::new(Notify::new())).await;
            tokio::time::sleep(Duration::from_millis(60)).await;
        }

        /// a's BUY at 27¢ reaches Polymarket and its reply is held. Returns
        /// what lets it land.
        async fn placed_with_the_reply_held(e: &Env, api: &Arc<Fake>) -> Arc<Notify> {
            let reply = Arc::new(Notify::new());
            *api.place_gate.lock().unwrap() = Some(Arc::clone(&reply));
            quote_pass(e, api).await;
            assert_eq!(*api.placed.lock().unwrap(), vec![dec!(0.27)], "taken by Polymarket, the reply held");
            *api.place_gate.lock().unwrap() = None;
            reply
        }

        /// The Edit form taking a from $150 to $100, all else kept.
        async fn edit_to_100(state: &WebState) {
            let session = Session::new(None, Arc::new(state.sessions.clone()), None);
            let form = EditForm {
                csrf: csrf_token(&session).await,
                order_size: "100".into(),
                distance_cents: "2.3".into(),
                min_depth_usd: "500".into(),
                max_volatility_cents: String::new(),
                expires_in: "keep".into(),
                expires_custom: String::new(),
                expires_custom_unit: String::new(),
                zone_shown: None,
                zone_revision: None,
                zone_on: false,
            };
            edit_submit(State(state.clone()), session, Path("a".into()), Form(form)).await;
            assert_eq!(state.engine.read().await.configs[0].order_size, dec!(100), "the Edit saved");
        }

        /// The first BUY lands: it is cancelled, the leg freed, and the next
        /// quote pass places again, with `shares` (the leg's size as saved).
        async fn the_first_lands_and_is_cancelled_then_a_quotes_again(
            e: &Env,
            api: &Arc<Fake>,
            reply: &Notify,
            shares: Decimal,
        ) {
            reply.notify_one();
            tokio::time::sleep(Duration::from_millis(60)).await;
            assert_eq!(*api.cancelled.lock().unwrap(), vec!["0xorder-1".to_string()], "cancelled once it landed");
            assert_eq!(e.state.read().await.order_status.get("a"), Some(&OrderStatus::Idle));
            quote_pass(e, api).await;
            assert_eq!(*api.placed.lock().unwrap(), vec![dec!(0.27), dec!(0.27)]);
            assert_eq!(api.placed_shares.lock().unwrap()[1], shares);
        }

        /// a is edited to $100 while its BUY is out, and the engine runs the
        /// quote pass the Edit nudges. No second BUY may go out before
        /// Polymarket answers the first.
        #[tokio::test]
        async fn an_edit_while_a_post_is_out_sends_no_second_buy() {
            let (e, state, api) = farming_a();
            let reply = placed_with_the_reply_held(&e, &api).await;
            edit_to_100(&state).await;
            quote_pass(&e, &api).await;
            assert_eq!(*api.placed.lock().unwrap(), vec![dec!(0.27)], "a second BUY went out beside the first");
            the_first_lands_and_is_cancelled_then_a_quotes_again(&e, &api, &reply, dec!(370.37)).await;
        }

        /// a is paused while its BUY is out (the engine takes the pause in),
        /// then resumed, which nudges a quote pass. No second BUY may go out
        /// before Polymarket answers the first.
        #[tokio::test]
        async fn a_pause_and_resume_while_a_post_is_out_send_no_second_buy() {
            let (e, state, api) = farming_a();
            let reply = placed_with_the_reply_held(&e, &api).await;
            set_paused(&state, &[("a".into(), None)], true).await.unwrap();
            quote_pass(&e, &api).await;
            set_paused(&state, &[("a".into(), None)], false).await.unwrap();
            quote_pass(&e, &api).await;
            assert_eq!(*api.placed.lock().unwrap(), vec![dec!(0.27)], "a second BUY went out beside the first");
            assert!(!alerts(&e).contains("Paused · leg a"), "the dashboard's own pause alerts nothing");
            the_first_lands_and_is_cancelled_then_a_quotes_again(&e, &api, &reply, dec!(555.56)).await;
        }

        /// a is removed while its BUY is out. Its order may still land, so a
        /// is kept (paused) rather than deleted with nothing left to track
        /// that order: once it lands it is held as being cancelled, and the
        /// 30 s timer retries its cancel until Polymarket confirms it. Then a
        /// can be removed.
        #[tokio::test]
        async fn a_leg_removed_while_its_post_is_out_keeps_its_order_tracked() {
            let (e, _state, api) = farming_a();
            let reply = placed_with_the_reply_held(&e, &api).await;
            let outcome = remove_leg(&e.state, Some((api.as_ref(), &*e.alerter)), "a").await;
            assert!(matches!(&outcome, Removal::Kept(flash) if flash.contains("on its way")), "{outcome:?}");
            assert!(crate::storage::load_markets(&e.dir.join("markets.json")).unwrap()[0].paused, "saved paused");
            api.verify.lock().unwrap().push_back(Ok(false)); // the first cancel isn't confirmed
            reply.notify_one();
            tokio::time::sleep(Duration::from_millis(60)).await;
            let held = e.state.read().await.order_status.get("a").cloned();
            assert!(
                matches!(&held, Some(OrderStatus::Cancelling { order_id, .. }) if order_id == "0xorder-1"),
                "{held:?}"
            );
            assert!(placer::confirm_stuck_cancel(&*api, &e.state, &e.alerter, "a", "0xorder-1").await);
            let outcome = remove_leg(&e.state, Some((api.as_ref(), &*e.alerter)), "a").await;
            assert!(matches!(outcome, Removal::Removed { .. }), "{outcome:?}");
        }

        /// The same Remove, with a's BUY answered just after the Remove has
        /// paused a and called its placement off: the order that lands is
        /// being cancelled when the Remove looks again. a is kept all the
        /// same, and its pause is saved, so a restart doesn't bring it back
        /// active.
        #[tokio::test(start_paused = true)]
        async fn a_leg_removed_while_its_post_is_answered_is_kept_paused_and_saved() {
            let (e, _state, api) = farming_a();
            let reply = placed_with_the_reply_held(&e, &api).await;
            api.verify.lock().unwrap().push_back(Ok(false)); // its cancel isn't confirmed yet
            let held = e.state.write().await;
            let remove = tokio::spawn({
                let (state, api, alerter) = (Arc::clone(&e.state), Arc::clone(&api), Arc::clone(&e.alerter));
                async move { remove_leg(&state, Some((api.as_ref(), &*alerter)), "a").await }
            });
            tokio::time::sleep(Duration::from_millis(10)).await; // the Remove waits for the lock first
            reply.notify_one(); // then the answer, which lands right after the Remove's first step
            tokio::time::sleep(Duration::from_millis(10)).await;
            drop(held);
            let outcome = remove.await.unwrap();
            let saved = crate::storage::load_markets(&e.dir.join("markets.json")).unwrap();
            assert!(saved[0].paused, "kept, but saved active: {outcome:?}");
            assert!(matches!(&outcome, Removal::Kept(flash) if flash.contains("on its way")), "{outcome:?}");
            let s = e.state.read().await;
            assert!(s.configs[0].paused);
            assert!(
                matches!(s.order_status.get("a"), Some(OrderStatus::Cancelling { order_id, .. }) if order_id == "0xorder-1")
            );
        }

        /// a's placement has claimed the leg and Polymarket answers its tick
        /// read slowly. The read ends while an Edit to $100 is saving (under
        /// the engine's lock), so the placement's last check before sending
        /// waits for that lock. The new size is saved by the time it runs:
        /// the old $150 order must not be sent.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn an_edit_saved_during_a_tick_read_sends_no_old_order() {
            let (e, state, api) = farming_a();
            let tick = Arc::new(Notify::new());
            *api.tick_gate.lock().unwrap() = Some(Arc::clone(&tick));
            quote_pass(&e, &api).await;
            let started = tokio::time::timeout(Duration::from_secs(5), api.tick_entered.notified()).await;
            assert!(started.is_ok(), "no tick read reached the gate within 5 s: the placement never started");
            *api.tick_gate.lock().unwrap() = None;
            let writer: crate::storage::MarketsWriter = Arc::new(move |path, configs| {
                tick.notify_one();
                // Blocks the test's thread, not the runtime's workers: the
                // placement's check reaches the lock while the save holds it.
                std::thread::sleep(Duration::from_millis(200));
                crate::storage::save_markets(path, configs)
            });
            e.state.write().await.markets_writer = writer;
            edit_to_100(&state).await;
            tokio::time::sleep(Duration::from_millis(60)).await;
            let shares = api.placed_shares.lock().unwrap().clone();
            assert!(shares.is_empty(), "the old order went out after the Edit saved its new size: {shares:?} shares");
            assert_eq!(e.state.read().await.order_status.get("a"), Some(&OrderStatus::Idle));
            quote_pass(&e, &api).await;
            assert_eq!(*api.placed_shares.lock().unwrap(), vec![dec!(370.37)], "the new size");
        }
    }

    /// The feed's subscriptions follow the legs as Remove and Start change
    /// them, in whatever order their commands reach the feed.
    mod subscription {
        use std::collections::HashSet;

        use rust_decimal_macros::dec;
        use tokio_tungstenite::tungstenite::Message;

        use super::{add_legs, remove_leg, Removal};
        use crate::engine::orderbook::TokenBook;
        use crate::engine::test_support::{env, leg, Env, Fake, TOKEN};
        use crate::engine::ws_manager::apply_command;
        use crate::types::WsCommand;

        /// Leg "a" on TOKEN with its book in, and the feed subscribed to its
        /// token as on connect.
        async fn farming_a() -> (Env, HashSet<String>) {
            let e = env(vec![leg("a", dec!(0.01))]);
            {
                let mut s = e.state.write().await;
                s.books.insert(TOKEN.into(), TokenBook::default());
                s.snapshotted.insert(TOKEN.into());
            }
            let subscribed = e.state.read().await.farmed_tokens().into_iter().collect();
            (e, subscribed)
        }

        /// The tokens a Remove of leg `id` (no order) asks the feed to drop.
        async fn remove(e: &Env, id: &str) -> Vec<String> {
            let fake = Fake::new(dec!(0.01), dec!(0.01));
            match remove_leg(&e.state, Some((fake.as_ref(), &*e.alerter)), id).await {
                Removal::Removed { unsubscribe } => unsubscribe,
                other => panic!("{other:?}"),
            }
        }

        /// Delivers `cmds` to the feed in this order; returns what it sent to
        /// Polymarket, as (operation, tokens).
        async fn deliver(
            e: &Env,
            subscribed: &mut HashSet<String>,
            cmds: Vec<WsCommand>,
        ) -> Vec<(String, Vec<String>)> {
            let mut feed: Vec<Message> = Vec::new();
            for cmd in cmds {
                apply_command(cmd, subscribed, &mut feed, &e.state).await.unwrap();
            }
            feed.iter()
                .map(|m| {
                    let v: serde_json::Value = serde_json::from_str(m.to_text().unwrap()).unwrap();
                    (
                        v["operation"].as_str().unwrap().to_string(),
                        serde_json::from_value(v["assets_ids"].clone()).unwrap(),
                    )
                })
                .collect()
        }

        /// Remove of the last leg on a token works out its Unsubscribe, then a
        /// Start on that token gets its Subscribe to the feed first (a no-op:
        /// the token is still subscribed). The late Unsubscribe must not drop
        /// the token the new leg farms, or that leg never gets a book again.
        #[tokio::test]
        async fn a_start_on_a_token_being_removed_keeps_it_subscribed() {
            let (e, mut subscribed) = farming_a().await;
            let unsubscribe = remove(&e, "a").await;
            assert_eq!(unsubscribe, vec![TOKEN.to_string()]);
            let subscribe = add_legs(&e.state, &[leg("b", dec!(0.01))]).await.unwrap();
            assert_eq!(subscribe, vec![TOKEN.to_string()], "no leg farmed it: Start subscribes");

            let cmds = vec![WsCommand::Subscribe(subscribe), WsCommand::Unsubscribe(unsubscribe)];
            let sent = deliver(&e, &mut subscribed, cmds).await;

            assert_eq!(sent, vec![], "the token stays subscribed throughout");
            assert!(subscribed.contains(TOKEN), "still subscribed");
            let s = e.state.read().await;
            assert!(s.books.contains_key(TOKEN) && s.snapshotted.contains(TOKEN), "leg b keeps its book");
        }

        /// The same Remove and Start, with the Unsubscribe reaching the feed
        /// after the Start saved its leg but before its Subscribe: nothing is
        /// dropped, and the Subscribe finds the token still subscribed.
        #[tokio::test]
        async fn an_unsubscribe_after_the_start_saved_its_leg_drops_nothing() {
            let (e, mut subscribed) = farming_a().await;
            let unsubscribe = remove(&e, "a").await;
            let subscribe = add_legs(&e.state, &[leg("b", dec!(0.01))]).await.unwrap();

            let cmds = vec![WsCommand::Unsubscribe(unsubscribe), WsCommand::Subscribe(subscribe)];
            assert_eq!(deliver(&e, &mut subscribed, cmds).await, vec![]);
            assert!(subscribed.contains(TOKEN));
            assert!(e.state.read().await.books.contains_key(TOKEN), "leg b keeps its book");
        }

        /// Unchanged: removing the last leg on a token unsubscribes it and frees
        /// its book; a Start on it afterwards subscribes it again.
        #[tokio::test]
        async fn removing_the_last_leg_on_a_token_unsubscribes_it_and_a_later_start_resubscribes() {
            let (e, mut subscribed) = farming_a().await;
            let unsubscribe = remove(&e, "a").await;
            let sent = deliver(&e, &mut subscribed, vec![WsCommand::Unsubscribe(unsubscribe)]).await;
            assert_eq!(sent, vec![("unsubscribe".to_string(), vec![TOKEN.to_string()])]);
            assert!(!subscribed.contains(TOKEN));
            {
                let s = e.state.read().await;
                assert!(!s.books.contains_key(TOKEN) && !s.snapshotted.contains(TOKEN), "book freed");
            }

            let subscribe = add_legs(&e.state, &[leg("b", dec!(0.01))]).await.unwrap();
            let sent = deliver(&e, &mut subscribed, vec![WsCommand::Subscribe(subscribe)]).await;
            assert_eq!(sent, vec![("subscribe".to_string(), vec![TOKEN.to_string()])]);
            assert!(subscribed.contains(TOKEN));
        }

        /// Unchanged: a Start on a new token subscribes it; one on a token a
        /// leg already farms asks for nothing.
        #[tokio::test]
        async fn a_start_subscribes_only_a_token_no_leg_farms() {
            let (e, mut subscribed) = farming_a().await;
            let other = crate::types::MarketConfig { token_id: "999".into(), ..leg("c", dec!(0.01)) };
            let subscribe = add_legs(&e.state, &[leg("b", dec!(0.01)), other]).await.unwrap();
            assert_eq!(subscribe, vec!["999".to_string()]);
            let sent = deliver(&e, &mut subscribed, vec![WsCommand::Subscribe(subscribe)]).await;
            assert_eq!(sent, vec![("subscribe".to_string(), vec!["999".to_string()])]);
            assert!(subscribed.contains("999") && subscribed.contains(TOKEN));
        }

        /// Unchanged: removing a leg whose token another leg still farms asks
        /// the feed for nothing.
        #[tokio::test]
        async fn removing_a_leg_another_leg_shares_a_token_with_asks_for_nothing() {
            let e = env(vec![leg("a", dec!(0.01)), leg("b", dec!(0.01))]);
            assert_eq!(remove(&e, "a").await, Vec::<String>::new());
        }
    }

    /// Every leg a Start adds gets an id no other leg has: an id is what its
    /// order status, Remove, Pause and Resume go by.
    mod start_ids {
        use rust_decimal_macros::dec;

        use super::{add_legs, new_config_id, unique_id, FRESH_ID_ATTEMPTS};
        use crate::engine::test_support::{env, leg, Env};
        use crate::types::{MarketConfig, OrderStatus};

        async fn ids(e: &Env) -> Vec<String> {
            e.state.read().await.configs.iter().map(|c| c.id.clone()).collect()
        }

        fn saved_ids(e: &Env) -> Vec<String> {
            let saved = crate::storage::load_markets(&e.dir.join("markets.json")).unwrap();
            saved.into_iter().map(|c| c.id).collect()
        }

        /// `cfg` as JSON without its id, to compare everything else.
        fn without_id(cfg: &MarketConfig) -> serde_json::Value {
            let mut v = serde_json::to_value(cfg).unwrap();
            v.as_object_mut().unwrap().remove("id");
            v
        }

        fn assert_unique(ids: &[String]) {
            let mut sorted = ids.to_vec();
            sorted.sort();
            sorted.dedup();
            assert_eq!(sorted.len(), ids.len(), "ids must be unique: {ids:?}");
        }

        /// A new leg whose id a saved leg already has gets a fresh one; the
        /// saved leg keeps its id and its order status.
        #[tokio::test]
        async fn a_new_leg_with_a_saved_legs_id_gets_a_fresh_one() {
            let e = env(vec![leg("a", dec!(0.01))]);
            let live = OrderStatus::Live { order_id: "o1".into(), price: dec!(0.4) };
            e.state.write().await.order_status.insert("a".into(), live);
            let new = MarketConfig { token_id: "999".into(), ..leg("a", dec!(0.01)) };

            add_legs(&e.state, std::slice::from_ref(&new)).await.unwrap();

            let ids = ids(&e).await;
            let s = e.state.read().await;
            assert_unique(&ids);
            assert_eq!(ids[0], "a", "the saved leg keeps its id");
            assert!(matches!(s.order_status.get("a"), Some(OrderStatus::Live { .. })), "its order stays tracked");
            assert!(matches!(s.order_status.get(&ids[1]), Some(OrderStatus::Idle)));
            assert_eq!(without_id(&s.configs[1]), without_id(&new), "only the id changes");
            drop(s);
            assert_unique(&saved_ids(&e));
        }

        /// Two legs of one Start (both sides) with the same id get two ids.
        #[tokio::test]
        async fn two_legs_of_one_start_with_one_id_get_two() {
            let e = env(vec![]);
            let other = MarketConfig { token_id: "999".into(), ..leg("b", dec!(0.01)) };
            add_legs(&e.state, &[leg("b", dec!(0.01)), other]).await.unwrap();

            let ids = ids(&e).await;
            let s = e.state.read().await;
            assert_eq!(ids.len(), 2);
            assert_unique(&ids);
            assert_eq!(ids[0], "b", "the first keeps its id");
            assert_eq!(s.order_status.len(), 2, "each leg has its own order status");
            drop(s);
            assert_unique(&saved_ids(&e));
        }

        /// Unchanged: legs whose ids are unused keep them, in memory and on disk.
        #[tokio::test]
        async fn legs_with_unused_ids_keep_them() {
            let e = env(vec![leg("a", dec!(0.01))]);
            let other = MarketConfig { token_id: "999".into(), ..leg("c", dec!(0.01)) };
            add_legs(&e.state, &[leg("b", dec!(0.01)), other]).await.unwrap();
            let want = vec!["a".to_string(), "b".into(), "c".into()];
            assert_eq!(ids(&e).await, want);
            assert_eq!(saved_ids(&e), want);
        }

        /// An unused id is kept without drawing a fresh one; a taken one is
        /// replaced by the first fresh id that is free.
        #[test]
        fn a_taken_id_is_replaced_by_the_first_free_fresh_one() {
            let mut drawn = 0;
            let kept = unique_id(
                "a",
                |id| id == "x",
                || {
                    drawn += 1;
                    "f".to_string()
                },
            );
            assert_eq!((kept.as_deref(), drawn), (Some("a"), 0));

            let mut fresh = ["a", "b", "c"].into_iter().map(String::from);
            let picked = unique_id("a", |id| id == "a" || id == "b", || fresh.next().unwrap());
            assert_eq!(picked.as_deref(), Some("c"));
        }

        /// A generator that only gives taken ids is tried a bounded number of
        /// times, then the Start gets an error instead of a loop or a duplicate.
        #[test]
        fn a_generator_giving_only_taken_ids_gives_up() {
            let mut drawn = 0;
            let picked = unique_id(
                "a",
                |_| true,
                || {
                    drawn += 1;
                    "a".to_string()
                },
            );
            assert_eq!(picked, None);
            assert_eq!(drawn, FRESH_ID_ATTEMPTS);
        }

        /// Unchanged: a fresh id keeps the format a Start's ids have always had.
        #[test]
        fn a_fresh_id_has_the_start_format() {
            let id = new_config_id();
            let parts: Vec<&str> = id.split('_').collect();
            assert_eq!(parts.len(), 3, "{id}");
            assert_eq!(parts[0], "mar");
            assert!(parts[1].parse::<i64>().is_ok(), "{id}");
            assert_eq!(parts[2].len(), 6, "{id}");
            assert!(parts[2].bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit()), "{id}");
        }
    }

    mod edit_drawer {
        use std::sync::Arc;

        use axum::extract::{Path, Query, State};
        use rust_decimal::Decimal;
        use rust_decimal_macros::dec;
        use tower_sessions::Session;

        use super::super::{edit_form, EditParams};
        use crate::creds::CredentialStore;
        use crate::engine::test_support::{env, leg};
        use crate::types::MarketConfig;
        use crate::web::WebState;

        /// The Edit drawer's HTML for `cfg`, through the real handler.
        async fn drawer(cfg: MarketConfig) -> String {
            let e = env(vec![cfg]);
            let store = CredentialStore::open(e.dir.join("data")).unwrap();
            let state = WebState::new(Arc::new(store), Arc::clone(&e.state));
            let session = Session::new(None, Arc::new(state.sessions.clone()), None);
            let id = e.state.read().await.configs[0].id.clone();
            edit_form(State(state), session, Path(id), Query(EditParams { focus: String::new() })).await.0
        }

        /// The `value` of the drawer's input `id`.
        fn value(html: &str, id: &str) -> String {
            let input = &html[html.find(&format!("id=\"{id}\"")).unwrap()..];
            let start = input.find("value=\"").unwrap() + "value=\"".len();
            input[start..start + input[start..].find('"').unwrap()].to_string()
        }

        fn big(exp: u32) -> Decimal {
            Decimal::from_i128_with_scale(10_i128.pow(exp), 0)
        }

        #[tokio::test]
        async fn a_leg_with_sensible_values_opens_with_them_in_cents() {
            let html = drawer(MarketConfig { max_volatility: Some(dec!(0.05)), ..leg("a", dec!(0.001)) }).await;
            assert_eq!(value(&html, "e-dist"), "2.3");
            assert_eq!(value(&html, "e-vol"), "5");
            let html = drawer(leg("a", dec!(0.001))).await;
            assert_eq!(value(&html, "e-vol"), "", "no auto-pause");
        }

        /// A hand-edited distance too large to show in cents opens the drawer
        /// (the way to repair the leg) with that field empty.
        #[tokio::test]
        async fn a_leg_with_a_distance_too_large_to_show_opens_with_it_empty() {
            let html = drawer(MarketConfig { distance: big(27), paused: true, ..leg("a", dec!(0.01)) }).await;
            assert_eq!(value(&html, "e-dist"), "");
        }

        #[tokio::test]
        async fn a_leg_with_an_auto_pause_limit_too_large_to_show_opens_with_it_empty() {
            let html = drawer(MarketConfig { max_volatility: Some(big(27)), ..leg("a", dec!(0.001)) }).await;
            assert_eq!((value(&html, "e-dist").as_str(), value(&html, "e-vol").as_str()), ("2.3", ""));
        }
    }

    /// Discord alerts: Start farming's section, saving it after Start, and
    /// forgetting it with the market's last leg.
    mod alerts {
        use std::path::Path;
        use std::sync::Arc;

        use rust_decimal_macros::dec;
        use tower_sessions::Session;

        use super::super::{
            alert_fields, alerts_choice, alerts_section, alerts_summary, alerts_value, commit_start, parse_alerts,
            pasted_choice, read_alert_fields, remove_leg, setup_paste, view_template, AlertBoxes, AlertFields,
            AlertsRead, AlertsSection, Removal, ViewChoice, ViewInputs, ALERTS_UNREADABLE,
        };
        use super::{two_outcome_market, PASTED_BOTH};
        use crate::creds::CredentialStore;
        use crate::engine::alerts::Alerter;
        use crate::engine::test_support::{env, leg, Env, Fake};
        use crate::notify::{MarketToggles, Notifications, NotifySettings};
        use crate::types::MarketConfig;
        use crate::web::defaults::FormDefaults;
        use crate::web::WebState;

        const WEBHOOK: &str = "https://discord.com/api/webhooks/123456789/stub";
        const OFF: MarketToggles = MarketToggles { fills: false, pauses: false, orders: false, errors: false };
        const FILLS: MarketToggles = MarketToggles { fills: true, ..OFF };
        const ERRORS: MarketToggles = MarketToggles { errors: true, ..OFF };

        /// The fixture market's condition id (lowercase).
        fn cid() -> String {
            two_outcome_market().condition_id
        }

        /// Writes notify.json in `dir`: a webhook if `webhook`, and `entries`.
        fn write_notify(dir: &Path, webhook: bool, entries: &[(&str, MarketToggles)]) {
            let mut s = NotifySettings { webhook: webhook.then(|| WEBHOOK.parse().unwrap()), ..Default::default() };
            for (id, t) in entries {
                s.set_market(id, *t);
            }
            s.save(dir).unwrap();
        }

        /// What `dir`'s notify.json holds.
        fn saved(dir: &Path) -> NotifySettings {
            NotifySettings::load(dir).unwrap()
        }

        /// A web state over `e` that can't send, its notify.json first set
        /// up by `setup`.
        fn web(e: &Env, setup: impl FnOnce(&Path)) -> WebState {
            let store = CredentialStore::open(e.dir.join("data")).unwrap();
            setup(store.dir());
            WebState::new(Arc::new(store), Arc::clone(&e.state))
        }

        /// A leg on the fixture market, its id in upper case as a hand-edited
        /// file may have it.
        fn market_leg(id: &str) -> MarketConfig {
            MarketConfig { condition_id: format!("0x{}", "AB".repeat(32)), ..leg(id, dec!(0.01)) }
        }

        /// The fixture market's page: `legs` farmed, notify.json set up by
        /// `setup`, `default` the saved default alerts, `paste` pasted.
        async fn page(
            legs: Vec<MarketConfig>,
            setup: impl FnOnce(&Path),
            default: MarketToggles,
            paste: Option<&str>,
        ) -> String {
            let e = env(legs);
            let state = web(&e, setup);
            let session = Session::new(None, Arc::new(state.sessions.clone()), None);
            let mr = two_outcome_market();
            let defaults = FormDefaults { alerts: default, ..FormDefaults::default() };
            let fill = paste.map(|text| {
                setup_paste::prefill(&setup_paste::parse(text).unwrap(), &mr, &defaults, chrono::Utc::now())
            });
            let choice = pasted_choice(ViewChoice { slug: "q".into(), side: 0, both: false }, fill.as_ref());
            let inputs = ViewInputs { choice, defaults, book: None, mid: dec!(0.5), fill };
            askama::Template::render(&view_template(&state, &session, &mr, inputs).await).unwrap()
        }

        /// The `<input>` tag named `name`, or "" when there is none.
        fn input<'a>(html: &'a str, name: &str) -> &'a str {
            let Some(at) = html.find(&format!("name=\"{name}\"")) else { return "" };
            let start = html[..at].rfind('<').unwrap();
            &html[start..at + html[at..].find('>').unwrap()]
        }

        #[test]
        fn shown_alerts_read_back_and_summarise() {
            for bits in 0..16u8 {
                let t = MarketToggles {
                    fills: bits & 1 != 0,
                    pauses: bits & 2 != 0,
                    orders: bits & 4 != 0,
                    errors: bits & 8 != 0,
                };
                assert_eq!(parse_alerts(&alerts_value(t)), Ok(t), "{t:?}");
            }
            assert_eq!(alerts_value(OFF), "");
            assert_eq!(alerts_value(MarketToggles { errors: true, ..FILLS }), "fills,errors");
            assert_eq!(alerts_summary(OFF), "off");
            assert_eq!(alerts_summary(MarketToggles { errors: true, ..FILLS }), "Fills, Errors");
            assert!(parse_alerts("fills,trades").is_err());
        }

        /// Like the zone switch, only a change from what the form showed is
        /// saved: an untouched section writes nothing.
        #[test]
        fn alerts_choice_saves_only_a_change_from_what_was_shown() {
            assert_eq!(alerts_choice(None, false), None, "no boxes on the form (no webhook)");
            assert_eq!(alerts_choice(fields(OFF, OFF), false), None);
            assert_eq!(alerts_choice(fields(FILLS, FILLS), false), None);
            assert_eq!(alerts_choice(fields(OFF, FILLS), false), Some(FILLS));
            assert_eq!(alerts_choice(fields(FILLS, ERRORS), false), Some(ERRORS));
            assert_eq!(alerts_choice(fields(FILLS, OFF), false), Some(OFF), "turned off is a change");
            assert!(alert_fields(&[("alerts_shown".into(), "bogus".into())]).is_err());
        }

        /// A form's alert section: `shown` as the page sent it, `ticked`.
        fn fields(shown: MarketToggles, ticked: MarketToggles) -> Option<AlertFields> {
            Some(AlertFields { shown, ticked })
        }

        /// The alert fields of a form `body`.
        async fn read(body: &'static str) -> AlertsRead {
            read_alert_fields(&axum::body::Bytes::from_static(body.as_bytes())).await
        }

        /// A box is on when sent as "true" (ours) or "on" (a checkbox with no
        /// value), off when not sent; anything else, or a field sent twice,
        /// can't be read (Start then warns, see below). Other fields are
        /// never looked at.
        #[tokio::test]
        async fn alert_fields_read_true_and_on_and_refuse_anything_else() {
            let base = "csrf=t&slug=q&price_cents=40&order_size=100&zone_on=true";
            assert_eq!(read(base).await, Ok(None), "no section");
            let both = read("alerts_shown=fills&alert_fills=true&alert_errors=on&csrf=t").await;
            assert_eq!(both, Ok(fields(FILLS, MarketToggles { errors: true, ..FILLS })));
            assert_eq!(read("alerts_shown=").await, Ok(fields(OFF, OFF)), "all unticked");
            assert_eq!(read("alert_fills=true").await, Ok(None), "a box without its section");
            for odd in [
                "alerts_shown=&alert_fills=yes",
                "alerts_shown=&alert_fills=",
                "alerts_shown=&alert_fills=true&alert_fills=true",
                "alerts_shown=&alerts_shown=fills",
                "alerts_shown=trades",
                "alerts_shown=%FF",
            ] {
                assert_eq!(read(odd).await, Err(ALERTS_UNREADABLE.into()), "{odd}");
            }
        }

        /// One alert field Start can't read: the farm starts all the same
        /// (its legs are saved) and the alerts warning says why.
        #[tokio::test]
        async fn a_start_with_an_unreadable_alert_field_starts_and_warns() {
            let e = env(vec![]);
            let state = web(&e, |d| write_notify(d, true, &[]));
            let alerts = read("alerts_shown=&alert_fills=on&alert_fills=on").await;
            let (redirect, html) = outcome(commit_start(&state, &[market_leg("a")], None, alerts).await).await;
            assert!(!redirect, "{html}");
            assert_eq!(e.state.read().await.configs.len(), 1, "started");
            assert!(html.contains("Discord alerts weren&#39;t saved: the form&#39;s alerts couldn&#39;t"), "{html}");
            assert!(saved(state.store.dir()).markets.is_empty(), "nothing saved");
        }

        /// The page was loaded while the market was farmed with Fills on;
        /// its last leg was then removed (and its alerts with it). A Start
        /// from that page farms it anew: what is ticked is saved, though it
        /// matches what the page showed.
        #[tokio::test]
        async fn a_start_that_farms_the_market_anew_saves_what_is_ticked() {
            let e = env(vec![]);
            let state = web(&e, |d| write_notify(d, true, &[]));
            let start = commit_start(&state, &[market_leg("a")], None, Ok(fields(FILLS, FILLS))).await;
            assert!(outcome(start).await.0);
            assert_eq!(saved(state.store.dir()).markets.get(&cid()), Some(&FILLS));

            // All off on a Start that farms it anew removes an entry left behind.
            let e = env(vec![]);
            let state = web(&e, |d| write_notify(d, true, &[(&cid(), ERRORS)]));
            let start = commit_start(&state, &[market_leg("a")], None, Ok(fields(OFF, OFF))).await;
            assert!(outcome(start).await.0);
            assert!(saved(state.store.dir()).markets.is_empty());
        }

        /// On a market already farmed, only a change from what the page
        /// showed is saved.
        #[tokio::test]
        async fn a_start_on_a_farmed_market_saves_only_a_change() {
            let e = env(vec![market_leg("a")]);
            let state = web(&e, |d| write_notify(d, true, &[]));
            let start = commit_start(&state, &[market_leg("b")], None, Ok(fields(FILLS, FILLS))).await;
            assert!(outcome(start).await.0);
            assert!(saved(state.store.dir()).markets.is_empty(), "unchanged: not written");
            let start = commit_start(&state, &[market_leg("c")], None, Ok(fields(FILLS, ERRORS))).await;
            assert!(outcome(start).await.0);
            assert_eq!(saved(state.store.dir()).markets.get(&cid()), Some(&ERRORS));
        }

        #[tokio::test]
        async fn the_section_shows_saved_alerts_and_the_default_only_for_a_market_with_no_legs() {
            let e = env(vec![]);
            let dir = e.dir.join("n");
            std::fs::create_dir_all(&dir).unwrap();
            let section =
                |farming: bool| alerts_section(&Notifications::load(dir.clone(), None), &cid(), farming, FILLS);
            let boxes = |shown, ticked| AlertsSection::Boxes(AlertBoxes { shown, ticked });

            write_notify(&dir, true, &[]);
            assert_eq!(section(false), boxes(OFF, FILLS), "a new market starts from the default");
            assert_eq!(section(true), boxes(OFF, OFF), "an already farmed market with no entry is all off");

            write_notify(&dir, true, &[(&cid().to_uppercase(), ERRORS)]);
            assert_eq!(section(true), boxes(ERRORS, ERRORS));
            assert_eq!(section(false), boxes(ERRORS, FILLS), "shown is still the saved entry");

            write_notify(&dir, false, &[(&cid(), ERRORS)]);
            assert_eq!(section(false), AlertsSection::NoWebhook);

            std::fs::remove_file(dir.join("notify.json")).unwrap();
            std::fs::create_dir(dir.join("notify.json")).unwrap();
            assert!(matches!(section(false), AlertsSection::Unreadable(m) if m.contains("notify.json")));
        }

        #[tokio::test]
        async fn a_new_market_opens_with_the_default_alerts_ticked_and_folded() {
            let html =
                page(vec![], |d| write_notify(d, true, &[]), MarketToggles { errors: true, ..FILLS }, None).await;
            assert!(html.contains("Discord alerts · Fills, Errors"), "{html}");
            assert!(input(&html, "alert_fills").contains("checked"), "{html}");
            assert!(input(&html, "alert_errors").contains("checked"), "{html}");
            assert!(!input(&html, "alert_pauses").contains("checked"), "{html}");
            assert!(input(&html, "alerts_shown").contains(r#"value="""#), "the saved value, not the default: {html}");
            let head = html.split_once(r#" id="alerts-section""#).unwrap().0;
            assert!(head.ends_with(r#"<details class="adv""#), "folded: {head}");
        }

        /// The page's script keeps the summary current as boxes are ticked:
        /// it reads each box's label, and writes the summary by its id. The
        /// page's own summary uses the same labels.
        #[tokio::test]
        async fn the_section_has_the_hooks_the_summary_script_reads() {
            let ticked = MarketToggles { pauses: true, ..FILLS };
            let html = page(vec![], |d| write_notify(d, true, &[]), ticked, None).await;
            for (name, label) in [
                ("alert_fills", "Fills"),
                ("alert_pauses", "Pauses &amp; expiry"),
                ("alert_orders", "Orders"),
                ("alert_errors", "Errors"),
            ] {
                assert!(input(&html, name).contains(&format!(r#"data-alert-label="{label}""#)), "{name}: {html}");
            }
            assert!(
                html.contains(r#"<span id="alerts-summary">Discord alerts · Fills, Pauses &#38; expiry</span>"#),
                "{html}"
            );
        }

        #[tokio::test]
        async fn an_already_farmed_market_with_no_entry_opens_all_off() {
            let html = page(vec![market_leg("a")], |d| write_notify(d, true, &[]), FILLS, None).await;
            assert!(html.contains("Discord alerts · off"), "{html}");
            for name in ["alert_fills", "alert_pauses", "alert_orders", "alert_errors"] {
                let tag = input(&html, name);
                assert!(!tag.is_empty() && !tag.contains("checked"), "{name}: {html}");
            }
        }

        #[tokio::test]
        async fn without_a_webhook_the_section_links_to_setup_and_sends_no_alert_fields() {
            let html = page(vec![], |d| write_notify(d, false, &[]), FILLS, None).await;
            assert!(html.contains("Set up Discord first:"), "{html}");
            assert!(html.contains(r#"href="/setup#notify-panel""#), "{html}");
            assert!(html.contains("Discord alerts · off"), "{html}");
            assert!(!html.contains("name=\"alert_") && !html.contains("name=\"alerts_shown\""), "{html}");
        }

        /// What Start reads from the form: without the alert fields (no
        /// webhook), nothing to save.
        #[tokio::test]
        async fn a_start_form_without_alert_fields_saves_no_alerts() {
            let f = read("csrf=t&slug=q&price_cents=40&order_size=100").await;
            assert_eq!(f.map(|f| alerts_choice(f, true)), Ok(None));
            let f = read("csrf=t&slug=q&price_cents=40&order_size=100&alerts_shown=&alert_fills=true").await;
            assert_eq!(f.map(|f| alerts_choice(f, false)), Ok(Some(FILLS)));
        }

        /// A paste fills the order but carries no alerts: the section keeps
        /// the saved or default values.
        #[tokio::test]
        async fn a_pasted_setup_leaves_the_alerts_at_saved_or_default_values() {
            let html = page(vec![], |d| write_notify(d, true, &[]), ERRORS, Some(PASTED_BOTH)).await;
            assert!(html.contains("paste-note"), "the paste applied: {html}");
            assert!(input(&html, "alert_errors").contains("checked"), "{html}");
            assert!(!input(&html, "alert_fills").contains("checked"), "{html}");

            let saved_fills = |d: &Path| write_notify(d, true, &[(&cid(), FILLS)]);
            let html = page(vec![market_leg("a")], saved_fills, ERRORS, Some(PASTED_BOTH)).await;
            assert!(input(&html, "alert_fills").contains("checked"), "{html}");
            assert!(!input(&html, "alert_errors").contains("checked"), "{html}");
        }

        /// Whether `resp` sends the page to Farms, and its body.
        async fn outcome(resp: axum::response::Response) -> (bool, String) {
            let redirect = resp.headers().contains_key("HX-Redirect");
            let bytes = axum::body::to_bytes(resp.into_body(), 8192).await.unwrap();
            (redirect, String::from_utf8(bytes.to_vec()).unwrap())
        }

        #[tokio::test]
        async fn start_saves_changed_alerts_after_the_legs() {
            let e = env(vec![]);
            let state = web(&e, |d| write_notify(d, true, &[]));
            let (redirect, html) =
                outcome(commit_start(&state, &[market_leg("a")], None, Ok(fields(OFF, FILLS))).await).await;
            assert!(redirect, "{html}");
            assert_eq!(e.state.read().await.configs.len(), 1);
            assert_eq!(saved(state.store.dir()).markets.get(&cid()), Some(&FILLS), "by its lowercase id");
            assert_eq!(state.notify.settings().markets.get(&cid()), Some(&FILLS), "in effect at once");

            // Turned all off on a later Start: the entry goes.
            let (redirect, _) =
                outcome(commit_start(&state, &[market_leg("b")], None, Ok(fields(FILLS, OFF))).await).await;
            assert!(redirect);
            assert!(saved(state.store.dir()).markets.is_empty());
        }

        #[tokio::test]
        async fn start_without_an_alerts_section_writes_nothing() {
            let e = env(vec![]);
            let state = web(&e, |_| ());
            let (redirect, _) = outcome(commit_start(&state, &[market_leg("a")], None, Ok(None)).await).await;
            assert!(redirect);
            assert_eq!(e.state.read().await.configs.len(), 1);
            assert!(!state.store.dir().join("notify.json").exists(), "no write");
        }

        /// The alerts are saved after the legs, and a failure there only
        /// warns: the farm has started.
        #[tokio::test]
        async fn an_alerts_save_failure_still_starts_and_warns() {
            let e = env(vec![]);
            let state = web(&e, |d| std::fs::create_dir(d.join("notify.json")).unwrap());
            let (redirect, html) =
                outcome(commit_start(&state, &[market_leg("a")], None, Ok(fields(OFF, FILLS))).await).await;
            assert!(!redirect, "{html}");
            assert_eq!(e.state.read().await.configs.len(), 1, "started");
            assert!(html.contains("Farm started, but its Discord alerts weren&#39;t saved: "), "{html}");
            assert!(html.contains("Set them on the farm&#39;s alerts button."), "{html}");
            assert!(html.contains(r#"href="/markets""#) && !html.contains(r#"type="submit""#), "{html}");

            let unread = Err("the form's alerts couldn't be read".to_string());
            let (redirect, html) = outcome(commit_start(&state, &[market_leg("b")], None, unread).await).await;
            assert!(!redirect && html.contains("Discord alerts weren&#39;t saved: the form"), "{html}");
            assert_eq!(e.state.read().await.configs.len(), 2);
        }

        async fn remove(e: &Env, notify: &Notifications, id: &str) -> Removal {
            let revision = std::sync::atomic::AtomicU64::new(0);
            remove_leg(&e.state, None::<(&Fake, &Alerter)>, id, &revision, notify).await
        }

        #[tokio::test]
        async fn removing_the_last_leg_forgets_its_alerts_and_one_of_two_keeps_them() {
            let e = env(vec![market_leg("a"), market_leg("b")]);
            let dir = e.dir.join("n");
            std::fs::create_dir_all(&dir).unwrap();
            write_notify(&dir, true, &[(&cid(), FILLS), ("0xother", ERRORS)]);
            let notify = Notifications::load(dir.clone(), None);

            let removed = remove(&e, &notify, "a").await;
            assert!(matches!(removed, Removal::Removed { .. }), "{removed:?}");
            assert_eq!(saved(&dir).markets.get(&cid()), Some(&FILLS), "leg b still farms it");

            let removed = remove(&e, &notify, "b").await;
            assert!(matches!(removed, Removal::Removed { .. }), "{removed:?}");
            assert!(!saved(&dir).markets.contains_key(&cid()));
            assert!(!notify.settings().markets.contains_key(&cid()));
            assert_eq!(saved(&dir).markets.get("0xother"), Some(&ERRORS), "other markets keep theirs");
        }

        #[tokio::test]
        async fn a_failure_to_forget_the_alerts_still_removes_the_leg_and_warns() {
            let e = env(vec![market_leg("a")]);
            let dir = e.dir.join("n");
            std::fs::create_dir_all(dir.join("notify.json")).unwrap();
            let notify = Notifications::load(dir, None);
            match remove(&e, &notify, "a").await {
                Removal::RemovedWithWarning { flash, .. } => {
                    assert!(flash.contains("forgetting its Discord alerts in notify.json failed"), "{flash}")
                }
                other => panic!("{other:?}"),
            }
            assert!(e.state.read().await.configs.is_empty());
        }

        /// Alert fields a page or script may send ("on" from a checkbox with
        /// no value, a repeat, a value we don't know) never make the Start
        /// form unreadable: the request reaches Start's own checks (here, a
        /// price it refuses before anything goes to Polymarket).
        #[tokio::test]
        async fn odd_alert_fields_never_fail_the_start_form() {
            use axum::body::Body;
            use axum::http::{header, Request, StatusCode};
            use tower::ServiceExt;

            let e = env(vec![]);
            let state = web(&e, |_| ());
            state.store.set_password("test-password-123").unwrap();
            let session = Session::new(None, Arc::new(state.sessions.clone()), None);
            crate::web::auth::begin_session(&session, &state).await;
            let csrf = crate::web::auth::csrf_token(&session).await;
            session.save().await.unwrap();
            let cookie = format!("polyfarmer_session={}", session.id().unwrap());
            for alerts in [
                "alerts_shown=&alert_fills=on",
                "alerts_shown=&alert_fills=true&alert_fills=true",
                "alerts_shown=&alerts_shown=fills",
                "alerts_shown=&alert_errors=yes",
            ] {
                let body = format!("csrf={csrf}&slug=q&price_cents=abc&order_size=100&{alerts}");
                let request = Request::post("/markets/start")
                    .header(header::COOKIE, &cookie)
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(Body::from(body))
                    .unwrap();
                let response = crate::web::router(state.clone()).oneshot(request).await.unwrap();
                let status = response.status();
                let html = String::from_utf8(axum::body::to_bytes(response.into_body(), 65536).await.unwrap().to_vec())
                    .unwrap();
                assert_eq!(status, StatusCode::OK, "{alerts}: {html}");
                assert!(html.contains("Enter a price between"), "{alerts}: {html}");
            }
        }

        /// The common last-leg remove, a market with no alerts saved, doesn't
        /// touch notify.json: it never waits on another notify save while it
        /// holds the engine lock.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn removing_a_market_with_no_alerts_skips_notify_json() {
            let e = env(vec![market_leg("a")]);
            let dir = e.dir.join("n");
            std::fs::create_dir_all(&dir).unwrap();
            write_notify(&dir, true, &[("0xother", ERRORS)]);
            let notify = Notifications::load(dir.clone(), None);
            // Another save holds notify.json until released.
            let (started, started_rx) = std::sync::mpsc::channel();
            let (release, release_rx) = std::sync::mpsc::channel::<()>();
            let held = tokio::spawn({
                let notify = notify.clone();
                async move {
                    notify
                        .update(move |_| {
                            let _ = started.send(());
                            let _ = release_rx.recv();
                            false
                        })
                        .await
                }
            });
            tokio::task::spawn_blocking(move || started_rx.recv()).await.unwrap().unwrap();
            let removed = tokio::time::timeout(std::time::Duration::from_secs(5), remove(&e, &notify, "a")).await;
            release.send(()).unwrap();
            held.await.unwrap().unwrap();
            let removed = removed.expect("the remove waited on notify.json");
            assert!(matches!(removed, Removal::Removed { .. }), "{removed:?}");
            assert_eq!(saved(&dir).markets.get("0xother"), Some(&ERRORS));
        }

        /// The last leg's order filled before Remove's cancel reached it. The
        /// fill is real money: it reaches Discord under the market's Fills
        /// alert, which is forgotten only after that.
        #[tokio::test]
        async fn a_fill_found_by_the_last_legs_remove_reaches_discord_before_its_alerts_go() {
            let e = env(vec![market_leg("a")]);
            let live = crate::types::OrderStatus::Live { order_id: "old".into(), price: dec!(0.4) };
            e.state.write().await.order_status.insert("a".into(), live);
            let dir = e.dir.join("n");
            std::fs::create_dir_all(&dir).unwrap();
            write_notify(&dir, true, &[(&cid(), FILLS)]);
            let (transport, mut posted) = crate::notify::fake_transport();
            let notify = Notifications::load(dir.clone(), Some(transport));
            let (tx, _rx) = tokio::sync::broadcast::channel(8);
            let alerter = Alerter::new(&e.dir.join("alerts-n.json"), tx).with_notifications(notify.clone());
            let fake = Fake::new(dec!(0.01), dec!(0.01));
            fake.fill("old");
            let revision = std::sync::atomic::AtomicU64::new(0);

            let removed = remove_leg(&e.state, Some((fake.as_ref(), &alerter)), "a", &revision, &notify).await;
            assert!(matches!(removed, Removal::Removed { .. }), "{removed:?}");
            assert!(!saved(&dir).markets.contains_key(&cid()), "then forgotten");
            assert!(notify.flush(std::time::Duration::from_secs(5)).await);
            let body = posted.try_recv().expect("the fill was offered to Discord");
            let embed = serde_json::from_str::<serde_json::Value>(&body).unwrap()["embeds"][0].clone();
            assert_eq!(embed["title"], "Order filled", "{body}");
            assert!(embed["description"].as_str().unwrap().starts_with("leg a"), "{body}");
        }
    }

    /// Farms' bulk actions against the fake exchange, up to the 100-leg cap.
    mod bulk {
        use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
        use std::sync::Arc;
        use std::time::{Duration, Instant};

        use rust_decimal_macros::dec;

        use tokio::sync::Notify;

        use super::super::{bulk_action, bulk_resume, pick_markets, set_paused_with, BulkAction, Toggle, Told};
        use crate::creds::CredentialStore;
        use crate::engine::alerts::Alerter;
        use crate::engine::orderbook::TokenBook;
        use crate::engine::quoter::QuoteAction;
        use crate::engine::runner;
        use crate::engine::test_support::{alerts, assert_paused_for_fill, env, leg, Env, Fake};
        use crate::engine::ws_manager::{AppState, PlacedOrder};
        use crate::notify::{GlobalToggles, MarketToggles, Notifications, NotifySettings};
        use crate::types::{Alert, AlertKind, AlertLevel, Attention, MarketConfig, OrderStatus};
        use crate::web::WebState;

        /// Never contacted: the transport is a fake.
        const WEBHOOK: &str = "https://discord.com/api/webhooks/123456789/stub";

        fn cid(i: usize) -> String {
            format!("0x{i:064x}")
        }

        /// Market `i`: one leg "m{i}", "Market {i}", on its own token.
        fn market(i: usize) -> MarketConfig {
            MarketConfig {
                condition_id: cid(i),
                token_id: (1000 + i).to_string(),
                label: format!("Market {i}"),
                ..leg(&format!("m{i}"), dec!(0.01))
            }
        }

        /// Markets 0..n, running, each leg holding a live order "o-{i}" at
        /// 40¢ that the engine placed, over a web state; the last value
        /// counts markets.json's writes.
        async fn farming(n: usize) -> (Env, WebState, Arc<AtomicUsize>) {
            let e = env((0..n).map(market).collect());
            let saves = Arc::new(AtomicUsize::new(0));
            {
                let mut s = e.state.write().await;
                for i in 0..n {
                    let order = format!("o-{i}");
                    let live = OrderStatus::Live { order_id: order.clone(), price: dec!(0.4) };
                    s.order_status.insert(format!("m{i}"), live);
                    let token_id = (1000 + i).to_string();
                    s.placed_orders
                        .insert(order, PlacedOrder { token_id, price: dec!(0.4), usd: dec!(150), released_at: None });
                }
                let count = Arc::clone(&saves);
                s.markets_writer = Arc::new(move |path, configs| {
                    count.fetch_add(1, SeqCst);
                    crate::storage::save_markets(path, configs)
                });
            }
            let web = WebState::new(Arc::new(CredentialStore::open(e.dir.join("data")).unwrap()), Arc::clone(&e.state));
            (e, web, saves)
        }

        /// `action` on markets 0..n against `api`, timed (well under 10 s
        /// against the fake): what the owner is told, and the tokens to drop
        /// from the feed.
        async fn run(e: &Env, web: &WebState, api: &Arc<Fake>, action: BulkAction, n: usize) -> (Told, Vec<String>) {
            let cids: Vec<String> = (0..n).map(cid).collect();
            let started = Instant::now();
            let out = bulk_action(web, &running(e, api), action, &cids).await;
            let took = started.elapsed();
            eprintln!("bulk {action:?} of {n} markets against the fake exchange: {took:?}");
            assert!(took < Duration::from_secs(10), "{action:?} took {took:?}");
            out
        }

        /// The engine running with `api` and `e`'s alerter.
        fn running(e: &Env, api: &Arc<Fake>) -> Option<(Arc<Fake>, Arc<Alerter>)> {
            Some((Arc::clone(api), Arc::clone(&e.alerter)))
        }

        /// How many legs are (Idle, Cancelling, Live), and none in another state.
        async fn held(e: &Env) -> (usize, usize, usize) {
            let s = e.state.read().await;
            let is = |f: fn(&OrderStatus) -> bool| s.order_status.values().filter(|st| f(st)).count();
            let counts = (
                is(|st| matches!(st, OrderStatus::Idle)),
                is(|st| matches!(st, OrderStatus::Cancelling { .. })),
                is(|st| matches!(st, OrderStatus::Live { .. })),
            );
            assert_eq!(counts.0 + counts.1 + counts.2, s.order_status.len(), "{:?}", s.order_status);
            counts
        }

        fn saved(e: &Env) -> Vec<MarketConfig> {
            crate::storage::load_markets(&e.dir.join("markets.json")).unwrap()
        }

        /// The Activity lines `alerter` wrote to `path`.
        fn activity(path: &std::path::Path) -> Vec<Alert> {
            let text = std::fs::read_to_string(path).unwrap_or_default();
            text.lines().map(|line| serde_json::from_str(line).unwrap()).collect()
        }

        /// 100 markets paused in one action: one lock and one save, every
        /// order claimed, each cancelled once. Three Polymarket doesn't
        /// confirm stay tracked as being cancelled, for the engine's timer;
        /// no leg is left Live. One Activity line says so, as a warning.
        #[tokio::test]
        async fn a_bulk_pause_of_100_markets_cancels_every_order_with_one_save() {
            let (e, web, saves) = farming(100).await;
            let api = Fake::new(dec!(0.01), dec!(0.01));
            api.verify.lock().unwrap().extend([Ok(false), Ok(false), Err("Internal: error sending request".into())]);
            let (told, unsubscribe) = run(&e, &web, &api, BulkAction::Pause, 100).await;
            let said = "Paused 100 legs in 100 markets; 3 cancels still being confirmed (retried automatically).";
            assert_eq!(told, Told::Partly(said.into()));
            assert!(unsubscribe.is_empty());
            assert_eq!(saves.load(SeqCst), 1, "one save");
            let mut cancelled = api.cancelled.lock().unwrap().clone();
            assert_eq!(cancelled.len(), 100);
            cancelled.sort();
            cancelled.dedup();
            assert_eq!(cancelled.len(), 100, "each order cancelled once");
            assert_eq!(held(&e).await, (97, 3, 0));
            assert!(e.state.read().await.configs.iter().all(|c| c.paused));
            assert!(saved(&e).iter().all(|c| c.paused), "saved paused");
            let lines = activity(&e.dir.join("alerts.json"));
            let line: Vec<_> =
                lines.iter().map(|a| (a.level, a.kind, a.market.as_deref(), a.message.as_str())).collect();
            assert_eq!(line, [(AlertLevel::Warn, AlertKind::Other, None, said)]);
        }

        /// Renew on a farming leg in its last 24 hours moves its expiry and
        /// leaves its order alone: nothing is cancelled or placed, and the
        /// engine's next decision holds the same order.
        #[tokio::test]
        async fn a_bulk_renew_keeps_a_live_order() {
            let (e, web, saves) = farming(1).await;
            {
                let mut s = e.state.write().await;
                let leg = &mut s.configs[0];
                (leg.distance, leg.min_depth_between) = (dec!(0.02), dec!(400));
                leg.expires_at = chrono::Utc::now() + chrono::Duration::hours(5);
                let mut book =
                    TokenBook { best_bid: Some(dec!(0.42)), best_ask: Some(dec!(0.43)), ..TokenBook::default() };
                book.bids.insert(dec!(0.42), dec!(2000));
                s.books.insert("1000".into(), book);
            }
            let api = Fake::new(dec!(0.01), dec!(0.01));
            let before = chrono::Utc::now();
            let (told, _) = run(&e, &web, &api, BulkAction::Renew, 1).await;
            assert_eq!(told, Told::Done("Renewed 1 leg.".into()));
            assert_eq!(saves.load(SeqCst), 1, "one save");

            let mut s = e.state.write().await;
            assert!(s.configs[0].expires_at >= before + chrono::Duration::days(7), "renewed");
            let decided = crate::engine::pairing::decide(&mut s, |_| true, tokio::time::Instant::now());
            let actions: Vec<QuoteAction> = decided.into_iter().map(|d| d.action).collect();
            assert_eq!(actions, [QuoteAction::Hold]);
            let held = &s.order_status["m0"];
            let same =
                matches!(held, OrderStatus::Live { order_id, price } if order_id == "o-0" && *price == dec!(0.4));
            assert!(same, "the same order: {held:?}");
            assert!(api.cancelled.lock().unwrap().is_empty() && api.placed.lock().unwrap().is_empty());
        }

        /// Legs renewed before they expired are each told of their next
        /// expiry exactly once by the engine's own passes: one farming (told
        /// as its order is taken down), one waiting with no order.
        #[tokio::test]
        async fn a_leg_renewed_before_it_expired_is_told_of_its_next_expiry_once() {
            let (e, web, _) = farming(2).await;
            {
                let mut s = e.state.write().await;
                s.order_status.insert("m1".into(), OrderStatus::Idle);
                for i in 0..2 {
                    s.configs[i].expires_at = chrono::Utc::now() + chrono::Duration::hours(5);
                    let mut book = TokenBook { best_bid: Some(dec!(0.42)), ..TokenBook::default() };
                    book.bids.insert(dec!(0.42), dec!(2000));
                    s.books.insert((1000 + i).to_string(), book);
                }
            }
            let api = Fake::new(dec!(0.01), dec!(0.01));
            let (told, _) = run(&e, &web, &api, BulkAction::Renew, 2).await;
            assert_eq!(told, Told::Done("Renewed 2 legs.".into()));

            // Eight days go by: every time on the legs is eight days older.
            for c in &mut e.state.write().await.configs {
                let gone_by = chrono::Duration::days(8);
                c.expires_at -= gone_by;
                c.expiry_told = c.expiry_told.map(|t| t - gone_by);
            }
            for _ in 0..3 {
                let decided = {
                    let mut s = e.state.write().await;
                    crate::engine::pairing::decide(&mut s, |_| true, tokio::time::Instant::now())
                };
                runner::execute(decided, &api, &e.state, &e.alerter, &Arc::new(Notify::new())).await;
                let idle = async {
                    while held(&e).await != (2, 0, 0) {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                };
                tokio::time::timeout(Duration::from_secs(5), idle).await.expect("the expired leg's order is cancelled");
                runner::tell_waiting_expiries(&e.state, &e.alerter).await;
            }
            assert_eq!(*api.cancelled.lock().unwrap(), ["o-0"], "the farming leg's order");
            let lines = activity(&e.dir.join("alerts.json"));
            let mut expiries: Vec<_> =
                lines.iter().filter(|a| a.kind == AlertKind::Expired).filter_map(|a| a.market.as_deref()).collect();
            expiries.sort_unstable();
            assert_eq!(expiries, [cid(0), cid(1)], "one each: {lines:?}");
        }

        /// A bulk Pause or Delete whose save fails once its cancels went out
        /// leaves every leg paused (unpaused again, it would place right after
        /// its order was pulled). The owner is told so after the save error,
        /// with the cancel not confirmed yet and, for a Delete, that nothing
        /// was removed. Activity gets the same line, as an unsaved pause (an
        /// error).
        #[tokio::test]
        async fn a_bulk_pause_or_delete_whose_save_fails_says_the_legs_stay_paused() {
            let paused = "2 legs are paused now, but this wasn't saved: a restart uses the last saved settings. 1 \
                          cancel still being confirmed (retried automatically).";
            for (action, said) in [
                (BulkAction::Pause, format!("Failed to save: disk full. {paused}")),
                (BulkAction::Delete, format!("Failed to save: disk full. No legs were removed. {paused}")),
            ] {
                let (e, web, _) = farming(2).await;
                e.state.write().await.markets_writer = Arc::new(|_, _| Err(eyre::eyre!("disk full")));
                let api = Fake::new(dec!(0.01), dec!(0.01));
                api.verify.lock().unwrap().push_back(Ok(false));
                let (mut told, unsubscribe) = run(&e, &web, &api, action, 2).await;
                assert_eq!(told.summary_mut().as_str(), said, "{action:?}");
                assert!(unsubscribe.is_empty(), "{action:?}");
                let s = e.state.read().await;
                assert!(s.configs.len() == 2 && s.configs.iter().all(|c| c.paused), "{action:?}: {:?}", s.configs);
                drop(s);
                assert_eq!(held(&e).await, (1, 1, 0), "{action:?}");
                let lines = activity(&e.dir.join("alerts.json"));
                let line: Vec<_> =
                    lines.iter().map(|a| (a.level, a.kind, a.market.as_deref(), a.message.as_str())).collect();
                assert_eq!(line, [(AlertLevel::Error, AlertKind::Paused, None, said.as_str())], "{action:?}");
            }
        }

        /// A Pause whose save failed is told from its legs as they are once
        /// its cancels are settled: one resumed meanwhile (in another tab) is
        /// not said to be paused.
        #[tokio::test]
        async fn a_failed_pause_save_does_not_call_a_leg_resumed_since_paused() {
            let (e, web, _) = farming(1).await;
            // The Pause's save fails; later ones are written.
            let writes = Arc::new(AtomicUsize::new(0));
            let count = Arc::clone(&writes);
            e.state.write().await.markets_writer = Arc::new(move |path, configs| {
                if count.fetch_add(1, SeqCst) == 0 {
                    return Err(eyre::eyre!("disk full"));
                }
                crate::storage::save_markets(path, configs)
            });
            let api = Fake::new(dec!(0.01), dec!(0.01));
            let gate = Arc::new(Notify::new());
            *api.verify_gate.lock().unwrap() = Some(Arc::clone(&gate));
            let resume_meanwhile = async {
                let waited = tokio::time::timeout(Duration::from_secs(5), async {
                    while writes.load(SeqCst) == 0 {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                });
                assert!(waited.await.is_ok(), "the Pause never saved");
                let stopped = None::<(Arc<Fake>, Arc<Alerter>)>;
                set_paused_with(&web, &stopped, &[("m0".to_string(), None)], Toggle::Resume).await.unwrap();
                gate.notify_one();
            };
            let ((mut told, _), ()) = tokio::join!(run(&e, &web, &api, BulkAction::Pause, 1), resume_meanwhile);
            assert_eq!(told.summary_mut().as_str(), "Failed to save: disk full. 1 leg was resumed or removed since.");
            assert!(!e.state.read().await.configs[0].paused, "resumed");
        }

        /// A bulk Pause whose save failed still says which orders had
        /// already filled, as one that saved does.
        #[tokio::test]
        async fn a_failed_bulk_pause_save_still_tells_of_a_fill() {
            let (e, web, _) = farming(1).await;
            e.state.write().await.markets_writer = Arc::new(|_, _| Err(eyre::eyre!("disk full")));
            let api = Fake::new(dec!(0.01), dec!(0.01));
            api.fill("o-0");
            let (mut told, _) = run(&e, &web, &api, BulkAction::Pause, 1).await;
            let said =
                "Failed to save: disk full. 1 leg is paused now, but this wasn't saved: a restart uses the last \
                        saved settings. 1 order had already filled.";
            assert_eq!(told.summary_mut().as_str(), said);
        }

        /// 100 auto-paused markets resumed in one action: every limit
        /// restarts from its book's best bid, with one save and a poke to
        /// the quoter. Nothing is cancelled.
        #[tokio::test]
        async fn a_bulk_resume_of_100_markets_restarts_each_limit_with_one_save() {
            let (e, web, saves) = farming(100).await;
            {
                let mut s = e.state.write().await;
                for status in s.order_status.values_mut() {
                    *status = OrderStatus::Idle;
                }
                for c in &mut s.configs {
                    c.paused = true;
                    c.max_volatility = Some(dec!(0.05));
                    c.benchmark_bid = Some(dec!(0.20));
                }
                for i in 0..100 {
                    let book = TokenBook { best_bid: Some(dec!(0.40)), ..Default::default() };
                    s.books.insert((1000 + i).to_string(), book);
                }
            }
            let api = Fake::new(dec!(0.01), dec!(0.01));
            let (told, _) = run(&e, &web, &api, BulkAction::Resume, 100).await;
            assert_eq!(told, Told::Done("Resumed 100 markets.".into()));
            assert_eq!(saves.load(SeqCst), 1, "one save");
            assert!(tokio::time::timeout(Duration::from_secs(1), web.quote_nudge.notified()).await.is_ok(), "poked");
            assert!(api.cancelled.lock().unwrap().is_empty());
            let s = e.state.read().await;
            assert!(s.configs.iter().all(|c| !c.paused && c.benchmark_bid == Some(dec!(0.40))));
            drop(s);
            assert!(saved(&e).iter().all(|c| !c.paused), "saved");
            assert!(alerts(&e).contains("Resumed 100 markets."));
        }

        /// 100 markets deleted in one action: all paused in one step, then
        /// removed one by one as Remove does. Two legs whose orders
        /// Polymarket doesn't confirm cancelled, at the pause and again at
        /// the remove, are kept, paused and tracked, and named; the 98 others
        /// go, and their tokens are dropped from the feed.
        #[tokio::test]
        async fn a_bulk_delete_of_100_markets_removes_all_but_the_unconfirmed() {
            let (e, web, saves) = farming(100).await;
            let api = Fake::new(dec!(0.01), dec!(0.01));
            // Answered in call order: the pause's 100 cancels (two still
            // open), then Remove's retry of those two (still open).
            let unconfirmed = || std::iter::repeat_n(Ok(false), 2);
            let replies = unconfirmed().chain(std::iter::repeat_n(Ok(true), 98)).chain(unconfirmed());
            api.verify.lock().unwrap().extend(replies);
            let (told, unsubscribe) = run(&e, &web, &api, BulkAction::Delete, 100).await;
            let Told::Partly(said) = told else { panic!("{told:?}") };
            let why = "(Yes): Couldn't cancel its order on Polymarket (it is still live). The market is paused and \
                       kept so the order stays tracked — try removing it again";
            assert!(said.starts_with("Removed 98 markets. Kept 2: Market "), "{said}");
            assert_eq!(said.matches(why).count(), 2, "{said}");
            let mut tokens = unsubscribe.clone();
            tokens.sort();
            tokens.dedup();
            assert_eq!((unsubscribe.len(), tokens.len()), (98, 98));
            assert_eq!(held(&e).await, (0, 2, 0), "only the unconfirmed are left, still being cancelled");
            let s = e.state.read().await;
            assert!(s.configs.len() == 2 && s.configs.iter().all(|c| c.paused), "{:?}", s.configs);
            drop(s);
            let kept = saved(&e);
            assert!(kept.len() == 2 && kept.iter().all(|c| c.paused), "{kept:?}");
            // The pause, each leg deleted, and each leg kept.
            assert_eq!(saves.load(SeqCst), 1 + 98 + 2);
            assert!(alerts(&e).contains("Removed 98 markets. Kept 2:"), "{}", alerts(&e));
        }

        /// One market removed, with nothing else to say, is named as Farms
        /// shows it, one string for the toast and the Activity line; the same
        /// removal with a market already gone is counted.
        #[tokio::test]
        async fn a_bulk_delete_of_one_market_names_it() {
            let (e, web, _) = farming(1).await;
            let api = Fake::new(dec!(0.01), dec!(0.01));
            let (told, _) = run(&e, &web, &api, BulkAction::Delete, 1).await;
            let said = "Removed 1 market · Market 0";
            assert_eq!(told, Told::Done(said.into()));
            let written: Vec<Alert> = alerts(&e).lines().map(|line| serde_json::from_str(line).unwrap()).collect();
            let summaries: Vec<(AlertKind, &str)> = written
                .iter()
                .filter(|a| a.message.starts_with("Removed"))
                .map(|a| (a.kind, a.message.as_str()))
                .collect();
            assert_eq!(summaries, [(AlertKind::Other, said)]);

            let (e, web, _) = farming(1).await;
            let cids = [cid(0), cid(7)];
            let (told, _) = bulk_action(&web, &running(&e, &api), BulkAction::Delete, &cids).await;
            assert_eq!(told, Told::Done("Removed 1 market. 1 market was already gone.".into()));
        }

        /// One leg over the cap and nothing happens: no cancel, no save, no
        /// Activity line, every leg running with its order.
        #[tokio::test]
        async fn a_bulk_action_over_100_legs_changes_nothing() {
            let (e, web, saves) = farming(101).await;
            let api = Fake::new(dec!(0.01), dec!(0.01));
            for action in [BulkAction::Pause, BulkAction::Resume, BulkAction::Delete] {
                let (told, unsubscribe) = run(&e, &web, &api, action, 101).await;
                let said =
                    "That's 101 legs, and one action takes at most 100. Nothing was changed: select fewer markets.";
                assert_eq!((told, unsubscribe), (Told::Refused(said.into()), vec![]), "{action:?}");
            }
            assert!(api.cancelled.lock().unwrap().is_empty());
            assert_eq!(saves.load(SeqCst), 0);
            assert_eq!(held(&e).await, (0, 0, 101));
            assert!(e.state.read().await.configs.iter().all(|c| !c.paused));
            assert_eq!(alerts(&e), "");
        }

        /// A pause whose cancel finds the order filled says so, and the fill
        /// is told once, as any pause's is.
        #[tokio::test]
        async fn a_bulk_pause_that_finds_a_fill_says_so_and_tells_it_once() {
            let (e, web, _) = farming(2).await;
            let api = Fake::new(dec!(0.01), dec!(0.01));
            api.fill("o-1");
            let (told, _) = run(&e, &web, &api, BulkAction::Pause, 2).await;
            assert_eq!(told, Told::Done("Paused 2 legs in 2 markets; 1 order had already filled.".into()));
            assert_paused_for_fill(&e, "m1", OrderStatus::Idle, Some("40")).await;
            assert_eq!(held(&e).await, (2, 0, 0));
        }

        /// Each bulk action writes one Activity line about no single market:
        /// Info when all went as asked, Warn when not. Neither goes to
        /// Discord, even with every whole-bot alert on; an alert the owner
        /// asked for still does.
        #[tokio::test]
        async fn a_bulk_action_writes_one_activity_line_and_nothing_to_discord() {
            let (e, web, _) = farming(2).await;
            let dir = e.dir.join("n");
            std::fs::create_dir_all(&dir).unwrap();
            let global = GlobalToggles { connection: true, engine: true, daily_summary: true };
            let settings = NotifySettings { webhook: Some(WEBHOOK.parse().unwrap()), global, ..Default::default() };
            settings.save(&dir).unwrap();
            let (transport, mut posted) = crate::notify::fake_transport();
            let notify = Notifications::load(dir, Some(transport));
            let (tx, _rx) = tokio::sync::broadcast::channel(8);
            let log = e.dir.join("alerts-n.json");
            let alerter = Arc::new(Alerter::new(&log, tx).with_notifications(notify.clone()));
            let api = Fake::new(dec!(0.01), dec!(0.01));
            api.verify.lock().unwrap().push_back(Ok(false));
            let cids = [cid(0), cid(1)];
            let running = Some((Arc::clone(&api), Arc::clone(&alerter)));
            bulk_action(&web, &running, BulkAction::Pause, &cids).await;
            bulk_action(&web, &running, BulkAction::Resume, &cids).await;
            let lines = activity(&log);
            let lines: Vec<_> =
                lines.iter().map(|a| (a.level, a.kind, a.market.as_deref(), a.message.as_str())).collect();
            let paused = "Paused 2 legs in 2 markets; 1 cancel still being confirmed (retried automatically).";
            assert_eq!(
                lines,
                [
                    (AlertLevel::Warn, AlertKind::Other, None, paused),
                    (AlertLevel::Info, AlertKind::Other, None, "Resumed 2 markets."),
                ]
            );
            assert!(notify.flush(Duration::from_secs(5)).await);
            assert!(posted.try_recv().is_err(), "a bulk action went to Discord");

            alerter.error(AlertKind::Engine, None, "Engine stopped");
            assert!(notify.flush(Duration::from_secs(5)).await);
            assert!(posted.try_recv().is_ok(), "the fake Discord gets what the owner asked for");
        }

        /// A bulk Pause or Delete whose save fails needs the owner (a restart
        /// would undo it), as a pause that couldn't be saved does. Like every
        /// bulk action, it still goes to no Discord toggle, even with every
        /// alert on for its markets.
        #[tokio::test]
        async fn an_unsaved_bulk_action_needs_the_owner_and_still_skips_discord() {
            for action in [BulkAction::Pause, BulkAction::Delete] {
                let (e, web, _) = farming(2).await;
                e.state.write().await.markets_writer = Arc::new(|_, _| Err(eyre::eyre!("disk full")));
                let dir = e.dir.join("n");
                std::fs::create_dir_all(&dir).unwrap();
                let global = GlobalToggles { connection: true, engine: true, daily_summary: true };
                let mut settings =
                    NotifySettings { webhook: Some(WEBHOOK.parse().unwrap()), global, ..Default::default() };
                for i in 0..2 {
                    let all = MarketToggles { fills: true, pauses: true, orders: true, errors: true };
                    settings.set_market(&cid(i), all);
                }
                settings.save(&dir).unwrap();
                let (transport, mut posted) = crate::notify::fake_transport();
                let notify = Notifications::load(dir, Some(transport));
                let (tx, _rx) = tokio::sync::broadcast::channel(8);
                let log = e.dir.join("alerts-n.json");
                let alerter = Arc::new(Alerter::new(&log, tx).with_notifications(notify.clone()));
                let api = Fake::new(dec!(0.01), dec!(0.01));
                let running = Some((Arc::clone(&api), Arc::clone(&alerter)));
                let (told, _) = bulk_action(&web, &running, action, &[cid(0), cid(1)]).await;
                assert!(matches!(told, Told::Unsaved(_)), "{action:?}: {told:?}");
                let lines = activity(&log);
                assert_eq!(lines.len(), 1, "{action:?}: {lines:?}");
                assert_eq!((lines[0].attention(), lines[0].market.as_deref()), (Attention::Action, None), "{action:?}");
                assert!(notify.flush(Duration::from_secs(5)).await);
                assert!(posted.try_recv().is_err(), "{action:?}: an unsaved bulk action went to Discord");
            }
        }

        /// Leg `id`'s placement back-off: (retry at, failures in a row, of
        /// which outages).
        fn back_off(s: &AppState, id: &str) -> (Option<tokio::time::Instant>, Option<u32>, Option<u32>) {
            (s.place_retry_at.get(id).copied(), s.place_failures.get(id).copied(), s.place_outage.get(id).copied())
        }

        /// Leg `id` backs off after three outages in a row, as `placer::outage` leaves it.
        fn backing_off(s: &mut AppState, id: &str) -> (Option<tokio::time::Instant>, Option<u32>, Option<u32>) {
            s.place_retry_at.insert(id.into(), tokio::time::Instant::now() + Duration::from_secs(60));
            s.place_failures.insert(id.into(), 3);
            s.place_outage.insert(id.into(), 3);
            back_off(s, id)
        }

        /// A bulk Resume resumes only legs paused when the markets were
        /// picked. A running leg is left alone, its back-off after an outage
        /// included, so resuming many markets during an outage sends no
        /// burst of retries. A market with nothing paused is counted as
        /// already running.
        #[tokio::test]
        async fn a_bulk_resume_leaves_running_legs_and_their_back_off_alone() {
            let (e, web, saves) = farming(2).await;
            let api = Fake::new(dec!(0.01), dec!(0.01));
            let (m0, m1) = {
                let mut s = e.state.write().await;
                // Market 0's other leg, paused: the one leg to resume.
                let no = MarketConfig {
                    id: "m0-no".into(),
                    token_id: "5000".into(),
                    token_label: "No".into(),
                    paused: true,
                    ..market(0)
                };
                s.configs.push(no);
                s.order_status.insert("m0-no".into(), OrderStatus::Idle);
                (backing_off(&mut s, "m0"), backing_off(&mut s, "m1"))
            };
            let (told, _) = run(&e, &web, &api, BulkAction::Resume, 2).await;
            let s = e.state.read().await;
            assert_eq!((back_off(&s, "m0"), back_off(&s, "m1")), (m0, m1), "running legs keep their back-off");
            assert!(s.configs.iter().all(|c| !c.paused));
            drop(s);
            assert_eq!(held(&e).await, (1, 0, 2), "their orders untouched");
            assert_eq!(saves.load(SeqCst), 1);
            assert_eq!(told, Told::Done("Resumed 1 market. 1 was already running.".into()));
        }

        /// A leg running when the markets were picked, then stopped for a
        /// fill before the Resume commits (while other markets' restart
        /// prices are still being read), stays paused: the Resume never
        /// covered it.
        #[tokio::test]
        async fn a_bulk_resume_leaves_a_leg_stopped_for_a_fill_after_the_pick_paused() {
            let (e, web, _) = farming(2).await;
            let api = Fake::new(dec!(0.01), dec!(0.01));
            {
                let mut s = e.state.write().await;
                s.configs[0].paused = true;
                s.order_status.insert("m0".into(), OrderStatus::Idle);
            }
            let (picked, _) = pick_markets(&*e.state.read().await, &[cid(0), cid(1)]);
            crate::engine::placer::pause_for_fill(&e.state, &e.alerter, "m1", "o-1").await;
            let ran = bulk_resume(&web, &running(&e, &api), &picked).await.unwrap();
            assert_paused_for_fill(&e, "m1", OrderStatus::Idle, Some("40")).await;
            assert!(!e.state.read().await.configs[0].paused, "m0 resumed");
            assert_eq!(ran.told, Told::Done("Resumed 1 market. 1 was already running.".into()));
        }

        /// A leg paused when picked, but resumed in another tab before the
        /// Resume commits and backing off since, is found running: left
        /// alone, its back-off kept.
        #[tokio::test]
        async fn a_bulk_resume_leaves_a_leg_resumed_meanwhile_alone() {
            let (e, web, saves) = farming(1).await;
            let api = Fake::new(dec!(0.01), dec!(0.01));
            e.state.write().await.configs[0].paused = true;
            let (picked, _) = pick_markets(&*e.state.read().await, &[cid(0)]);
            let was = {
                let mut s = e.state.write().await;
                s.configs[0].paused = false;
                backing_off(&mut s, "m0")
            };
            let ran = bulk_resume(&web, &running(&e, &api), &picked).await.unwrap();
            assert_eq!(back_off(&*e.state.read().await, "m0"), was);
            assert_eq!(saves.load(SeqCst), 0, "nothing to save");
            assert_eq!(ran.told, Told::Done("Resumed 0 markets. 1 was already running.".into()));
        }

        /// A market removed in another tab while the restart prices were
        /// read is counted as gone, not as running.
        #[tokio::test]
        async fn a_bulk_resume_counts_a_market_removed_meanwhile_as_gone() {
            let (e, web, saves) = farming(2).await;
            let api = Fake::new(dec!(0.01), dec!(0.01));
            {
                let mut s = e.state.write().await;
                s.configs[0].paused = true;
                s.configs[1].paused = true;
            }
            let (picked, _) = pick_markets(&*e.state.read().await, &[cid(0), cid(1)]);
            e.state.write().await.configs.retain(|c| c.id != "m0");
            let ran = bulk_resume(&web, &running(&e, &api), &picked).await.unwrap();
            assert!(!e.state.read().await.configs[0].paused, "m1 resumed");
            assert_eq!(saves.load(SeqCst), 1);
            assert_eq!(ran.told, Told::Done("Resumed 1 market.".into()));
            assert_eq!(ran.gone, 1, "told as already gone by bulk_action");
        }

        /// A second Pause while the first one's cancel is still unconfirmed
        /// says so again (the order may still rest), without cancelling it
        /// twice.
        #[tokio::test]
        async fn a_second_bulk_pause_reports_the_cancel_still_being_confirmed() {
            let (e, web, _) = farming(1).await;
            let api = Fake::new(dec!(0.01), dec!(0.01));
            api.verify.lock().unwrap().push_back(Ok(false));
            let said = "Paused 1 leg in 1 market; 1 cancel still being confirmed (retried automatically).";
            for pause in ["first", "second"] {
                let (told, _) = run(&e, &web, &api, BulkAction::Pause, 1).await;
                assert_eq!(told, Told::Partly(said.into()), "{pause}");
            }
            assert_eq!(*api.cancelled.lock().unwrap(), ["o-0"], "cancelled once");
            assert_eq!(held(&e).await, (0, 1, 0));
        }
    }

    /// Start's own waits before a new leg's first decision.
    mod start_waits {
        use std::sync::Arc;
        use std::time::Duration;

        use axum::body::Bytes;
        use axum::response::Response;
        use rust_decimal_macros::dec;
        use tokio::sync::Notify;
        use tower_sessions::Session;

        use super::super::{commit_start, start_farming_via, StartReads};
        use super::{book_at, two_outcome_market};
        use crate::creds::CredentialStore;
        use crate::engine::test_support::{env, leg, Env};
        use crate::rewards::gamma_resolve::MarketRef;
        use crate::rewards::market_data;
        use crate::web::auth::csrf_token;
        use crate::web::WebState;

        /// The web state over `e`'s engine.
        fn web_of(e: &Env) -> WebState {
            WebState::new(Arc::new(CredentialStore::open(e.dir.join("data")).unwrap()), Arc::clone(&e.state))
        }

        /// Whether the quote loop was poked: a poke not yet taken is kept.
        async fn poked(state: &WebState) -> bool {
            tokio::time::timeout(Duration::from_millis(200), state.quote_nudge.notified()).await.is_ok()
        }

        /// The response as the page sees it: whether it goes to Farms, and its HTML.
        async fn outcome(resp: Response) -> (bool, String) {
            let redirect = resp.headers().contains_key("HX-Redirect");
            let bytes = axum::body::to_bytes(resp.into_body(), 8192).await.unwrap();
            (redirect, String::from_utf8(bytes.to_vec()).unwrap())
        }

        /// A Start on a token the feed already watches sends no Subscribe, so
        /// it pokes the quote loop itself: the new leg is decided at once, not
        /// at the next book frame, nudge or 30 s timer. A refused Start (its
        /// save failed, nothing added) pokes nothing.
        #[tokio::test]
        async fn a_start_on_a_watched_token_pokes_the_quote_loop() {
            let e = env(vec![leg("a", dec!(0.01))]);
            let state = web_of(&e);
            let new_leg = [leg("b", dec!(0.01))];

            e.state.write().await.markets_file = e.dir.join("missing/markets.json");
            let (redirect, html) = outcome(commit_start(&state, &new_leg, None, Ok(None)).await).await;
            assert!(!redirect && html.contains("markets.json"), "{html}");
            assert_eq!(e.state.read().await.configs.len(), 1, "nothing added");
            assert!(!poked(&state).await, "a refused Start pokes nothing");

            e.state.write().await.markets_file = e.dir.join("markets.json");
            let (redirect, html) = outcome(commit_start(&state, &new_leg, None, Ok(None)).await).await;
            assert!(redirect, "{html}");
            assert_eq!(e.state.read().await.configs.len(), 2);
            assert!(poked(&state).await, "poked");
        }

        /// One fresh REST book read, as long as Start's books take here.
        const BOOK_READ: Duration = Duration::from_secs(2);

        /// The book every [`SlowBooks`] read returns: best bid 40¢.
        fn book() -> market_data::BookSnapshot {
            book_at(dec!(0.40), dec!(5))
        }

        /// Polymarket as Start sees it: the fixture market on `tokens`, each
        /// book read taking [`BOOK_READ`]; the tokens in `failing` can't be
        /// read, and the read of `held`'s token stays pending until its gate opens.
        struct SlowBooks {
            mr: MarketRef,
            failing: Vec<String>,
            held: Option<(String, Arc<Notify>)>,
        }

        impl SlowBooks {
            fn new(tokens: [&str; 2], failing: &[&str]) -> Self {
                let mr = MarketRef { token_ids: tokens.map(String::from).to_vec(), ..two_outcome_market() };
                Self { mr, failing: failing.iter().map(|t| t.to_string()).collect(), held: None }
            }

            /// `tokens` read fine, but `tokens[1]`'s read waits for the gate returned.
            fn holding_other(tokens: [&str; 2]) -> (Self, Arc<Notify>) {
                let gate = Arc::new(Notify::new());
                let up = Self { held: Some((tokens[1].to_string(), Arc::clone(&gate))), ..Self::new(tokens, &[]) };
                (up, gate)
            }
        }

        impl StartReads for SlowBooks {
            async fn market(&self, _slug: &str) -> Result<MarketRef, String> {
                Ok(self.mr.clone())
            }

            async fn book(&self, token: &str) -> Option<market_data::BookSnapshot> {
                tokio::time::sleep(BOOK_READ).await;
                if let Some((_, gate)) = self.held.as_ref().filter(|(held, _)| held == token) {
                    gate.notified().await;
                }
                (!self.failing.iter().any(|t| t == token)).then(book)
            }
        }

        /// A $100 Start of the first outcome with `fields`, as the page sends it.
        async fn start(state: &WebState, up: &SlowBooks, fields: &str) -> (bool, String) {
            let session = Session::new(None, Arc::new(state.sessions.clone()), None);
            let body = format!(
                "csrf={}&slug=q&side=0&order_size=100&min_depth_usd=0&expires_in=7d&{fields}",
                csrf_token(&session).await
            );
            outcome(start_farming_via(state, up, &session, &Bytes::from(body)).await).await
        }

        /// A both-sides Start reads its two fresh books at once: it waits for
        /// one read, not two. A one-sided Start reads its one book.
        #[tokio::test(start_paused = true)]
        async fn a_both_sides_start_waits_for_one_book_read_not_two() {
            for (sides, legs) in [("one", 1), ("both", 2)] {
                let e = env(vec![]);
                let state = web_of(&e);
                let up = SlowBooks::new(["wm-wait-1", "wm-wait-2"], &[]);
                let began = tokio::time::Instant::now();
                let (redirect, html) = start(&state, &up, &format!("price_cents=39&sides={sides}")).await;
                let took = began.elapsed();
                assert!(redirect, "{sides}: {html}");
                assert_eq!(e.state.read().await.configs.len(), legs, "{sides}");
                assert!(took >= BOOK_READ && took < BOOK_READ * 2, "{sides} took {took:?}");
            }
        }

        /// A both-sides Start that can't read a book refuses as before, in
        /// the same order: the chosen side's book, then the price against
        /// its best bid, and only then the other side's book. Nothing is
        /// saved, and a book's minimum is kept only once Start got to it.
        #[tokio::test(start_paused = true)]
        async fn a_both_sides_start_that_cannot_read_a_book_says_which_as_before() {
            let chosen = "Could not load the order book — try again.";
            let other = "Could not load the order book for the other side — try again.";
            let at_bid = "Your price must be below the current best bid.";
            for (n, price, fail_a, fail_b, says, cached_a) in [
                (1, "39", true, true, chosen, false),
                (2, "39", true, false, chosen, false),
                (3, "39", false, true, other, true),
                (4, "40", false, true, at_bid, true),
                (5, "40", false, false, at_bid, true),
            ] {
                let e = env(vec![]);
                let state = web_of(&e);
                let (a, b) = (format!("wm-fail-{n}-a"), format!("wm-fail-{n}-b"));
                let failing: Vec<&str> = [(fail_a, a.as_str()), (fail_b, b.as_str())]
                    .into_iter()
                    .filter_map(|(fails, token)| fails.then_some(token))
                    .collect();
                let up = SlowBooks::new([&a, &b], &failing);
                let (redirect, html) = start(&state, &up, &format!("price_cents={price}&sides=both")).await;
                assert!(!redirect && html.contains(says), "case {n}: {html}");
                assert!(e.state.read().await.configs.is_empty(), "case {n}");
                assert_eq!(state.caches.min_order_size.peek(&a).is_some(), cached_a, "case {n}");
                assert!(state.caches.min_order_size.peek(&b).is_none(), "case {n}");
            }
        }

        /// The chosen side's minimum is kept as soon as its book is read, as
        /// when the reads ran one after the other: Edit checks against it, so
        /// a stalled other-side read must not leave an older one in its place.
        #[tokio::test(start_paused = true)]
        async fn a_both_sides_start_keeps_the_chosen_minimum_while_the_other_book_is_pending() {
            let e = env(vec![]);
            let state = web_of(&e);
            let (up, gate) = SlowBooks::holding_other(["wm-held-1", "wm-held-2"]);
            let watch = async {
                tokio::time::sleep(BOOK_READ * 3).await;
                let cached = state.caches.min_order_size.peek("wm-held-1").map(|(min, _)| min);
                gate.notify_one();
                cached
            };
            let ((redirect, html), cached) = tokio::join!(start(&state, &up, "price_cents=39&sides=both"), watch);
            assert_eq!(cached, Some(book().min_order_size), "kept while the other read waits");
            assert!(redirect, "{html}");
            assert_eq!(e.state.read().await.configs.len(), 2);
        }

        /// A refusal on the chosen side's book doesn't wait for the other
        /// side's read, which it never needs.
        #[tokio::test(start_paused = true)]
        async fn a_chosen_side_refusal_does_not_wait_for_the_other_book() {
            let e = env(vec![]);
            let state = web_of(&e);
            let (up, _gate) = SlowBooks::holding_other(["wm-refuse-1", "wm-refuse-2"]);
            let refused = tokio::time::timeout(BOOK_READ * 3, start(&state, &up, "price_cents=40&sides=both")).await;
            let (redirect, html) = refused.expect("answered without the other book");
            assert!(!redirect && html.contains("Your price must be below the current best bid."), "{html}");
            assert!(e.state.read().await.configs.is_empty());
        }
    }

    /// The position panel shows "—" for your share of a market Polymarket no
    /// longer lists (its share is as last listed, not now), and still its
    /// amount earned today.
    #[tokio::test]
    async fn the_position_panel_shows_no_share_for_a_market_no_longer_listed() {
        use crate::creds::CredentialStore;
        use crate::engine::test_support::{env, leg};
        use alloy::primitives::B256;
        let e = env(vec![leg("a", dec!(0.01))]);
        let cid = B256::repeat_byte(0xF8);
        e.state.write().await.configs[0].condition_id = cid.to_string();
        let state = WebState::new(Arc::new(CredentialStore::open(e.dir.join("data")).unwrap()), Arc::clone(&e.state));
        let zero = format!("0x{}", "0".repeat(40));
        let row: polymarket_client_sdk_v2::clob::types::response::UserRewardsEarningResponse =
            serde_json::from_value(serde_json::json!({
                "condition_id": cid.to_string(), "question": "Q", "market_slug": "m", "event_slug": "e", "image": "",
                "rewards_max_spread": "3", "rewards_min_size": "50", "market_competitiveness": "1",
                "maker_address": zero, "earning_percentage": "2.5",
                "earnings": [{ "asset_address": zero, "earnings": "3.71", "asset_rate": "1" }],
            }))
            .unwrap();
        state.caches.reward_markets.put(&rewards::today_key(), Arc::new(vec![row]));
        let panel = || async { position_view(&state, &cid.to_string(), None, "t".into()).await.render().unwrap() };
        let share = |html: &str| {
            html.split("Your share of today's rewards</span><span class=\"v\">")
                .nth(1)
                .and_then(|s| s.split('<').next())
                .map(str::to_string)
        };
        assert_eq!(share(&panel().await).as_deref(), Some("2.50%"));
        state.caches.reward_unlisted.set(Arc::new(std::collections::BTreeSet::from([cid])));
        let html = panel().await;
        assert_eq!(share(&html).as_deref(), Some("—"), "{html}");
        assert!(html.contains("$3.71"), "{html}");
    }

    /// The watchlist star in the market page's header.
    mod market_page_star {
        use std::sync::Arc;

        use axum::body::Body;
        use axum::http::{header, Request, StatusCode};
        use axum::response::Response;
        use rust_decimal_macros::dec;
        use tower::ServiceExt;
        use tower_sessions::Session;

        use super::super::{listed_market, view_template, ViewChoice, ViewInputs};
        use super::two_outcome_market;
        use crate::creds::CredentialStore;
        use crate::engine::test_support::{env, Env};
        use crate::rewards::gamma_resolve::MarketRef;
        use crate::web::auth::{begin_session, csrf_token};
        use crate::web::defaults::FormDefaults;
        use crate::web::router::router;
        use crate::web::watchlist::{AddOutcome, ConditionId, WatchedMarket, Watchlist};
        use crate::web::WebState;

        /// Market `n`, as Polymarket has it: every test names its own, as
        /// the index of markets just shown is shared by all of them. Its
        /// condition id is in upper case, as nothing says Polymarket's is not.
        fn market(n: u8) -> MarketRef {
            MarketRef {
                condition_id: format!("0x{n:02X}{}", "CD".repeat(31)),
                question: format!("Will \"{n}\" <win>?"),
                market_slug: format!("opened-{n}"),
                event_slug: format!("event-{n}"),
                image: Some(format!("https://polymarket.example/opened-{n}.png")),
                outcomes: vec!["Up".into(), "Down".into()],
                ..two_outcome_market()
            }
        }

        /// Market `n` with a reward program.
        fn paying(n: u8) -> MarketRef {
            MarketRef {
                rewards_min_size: Some(dec!(50)),
                rewards_max_spread: Some(dec!(3)),
                reward_pool: dec!(100),
                ..market(n)
            }
        }

        fn id(mr: &MarketRef) -> ConditionId {
            ConditionId::parse(&mr.condition_id).unwrap()
        }

        /// A signed-in dashboard: its state, the session, its cookie and its
        /// CSRF token. The folder goes when the test ends.
        struct Dashboard {
            state: WebState,
            session: Session,
            cookie: String,
            csrf: String,
            _env: Env,
        }

        async fn dashboard() -> Dashboard {
            let env = env(Vec::new());
            let store = CredentialStore::open(env.dir.join("data")).unwrap();
            store.set_password("test-password-123").unwrap();
            let state = WebState::new(Arc::new(store), Arc::clone(&env.state));
            let session = Session::new(None, Arc::new(state.sessions.clone()), None);
            begin_session(&session, &state).await;
            let csrf = csrf_token(&session).await;
            session.save().await.unwrap();
            let cookie = format!("polyfarmer_session={}", session.id().unwrap());
            Dashboard { state, session, cookie, csrf, _env: env }
        }

        impl Dashboard {
            /// The market page of `mr`, opened at `slug`: the page's own
            /// steps once the market and its book are loaded.
            async fn page(&self, mr: &MarketRef, slug: &str) -> String {
                let choice = ViewChoice { slug: slug.into(), side: 0, both: false };
                let inputs =
                    ViewInputs { choice, defaults: FormDefaults::default(), book: None, mid: dec!(0.5), fill: None };
                askama::Template::render(&view_template(&self.state, &self.session, mr, inputs).await).unwrap()
            }

            /// Click the star of `page` as app.js does: post what the star
            /// carries to `path`.
            async fn click(&self, page: &str, path: &str) -> Response {
                let star = star(page);
                self.post(path, attr(star, "data-condition-id"), attr(star, "data-slug")).await
            }

            /// A star's request for market `condition_id` at `slug`.
            async fn post(&self, path: &str, condition_id: &str, slug: &str) -> Response {
                let body = format!("csrf={}&condition_id={condition_id}&slug={slug}", self.csrf);
                let request = Request::builder()
                    .method("POST")
                    .uri(path)
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .header("HX-Request", "true")
                    .header(header::COOKIE, &self.cookie)
                    .body(Body::from(body))
                    .unwrap();
                router(self.state.clone()).oneshot(request).await.unwrap()
            }
        }

        /// The star's opening tag: the page has exactly one.
        fn star(page: &str) -> &str {
            let marker = r#"data-action="watch-star""#;
            assert_eq!(page.matches(marker).count(), 1, "the page has one star");
            let at = page.find(marker).unwrap();
            let start = page[..at].rfind('<').unwrap();
            &page[start..=at + page[at..].find('>').unwrap()]
        }

        /// The value of `name` in `tag`, as written (still escaped).
        fn attr<'a>(tag: &'a str, name: &str) -> &'a str {
            let (_, rest) = tag.split_once(&format!(" {name}=\"")).unwrap_or_else(|| panic!("no {name} in {tag}"));
            rest.split_once('"').unwrap().0
        }

        /// The one event an answer triggers, as JSON.
        fn event(response: &Response) -> serde_json::Value {
            assert_eq!(response.status(), StatusCode::OK);
            serde_json::from_str(response.headers().get("HX-Trigger").expect("an HX-Trigger").to_str().unwrap())
                .unwrap()
        }

        /// The header has one star, before the Polymarket button: a button
        /// with the market's name, not pressed for a market that isn't
        /// watched. It names the market by its condition id as the watchlist
        /// keeps it (lower case) and by the slug the page was opened at, and
        /// the page has the star's icon and the place a change is announced.
        #[tokio::test]
        async fn the_header_has_a_star_that_is_not_pressed_for_a_market_not_watched() {
            let d = dashboard().await;
            let mr = paying(0xA1);
            let page = d.page(&mr, "the-slug-opened").await;
            assert!(page.contains("Rewards on"), "{page}");

            let tag = star(&page);
            assert!(tag.starts_with("<button ") && attr(tag, "type") == "button", "{tag}");
            assert_eq!(attr(tag, "class"), "btn square star", "sized as the header's copy button: {tag}");
            assert_eq!(attr(tag, "aria-pressed"), "false", "{tag}");
            assert_eq!(attr(tag, "data-tip"), "Add to watchlist", "{tag}");
            assert_eq!(attr(tag, "data-condition-id"), id(&mr).as_str(), "{tag}");
            assert_eq!(attr(tag, "data-slug"), "the-slug-opened", "{tag}");
            assert_eq!(attr(tag, "aria-label"), "Watchlist: Will &#34;161&#34; &#60;win&#62;?", "{tag}");
            assert!(!tag.contains(" title=") && !tag.contains("disabled"), "{tag}");

            let at = |text: &str| page.find(text).unwrap_or_else(|| panic!("no {text} in {page}"));
            assert!(at(r#"<header class="mv-head">"#) < at(r#"<div class="btn-row">"#), "{page}");
            assert!(at(r#"<div class="btn-row">"#) < at(tag), "in the header's button row: {page}");
            assert!(at(tag) < at(r##"<use href="#i-ext"/>"##), "before the Polymarket button: {page}");
            let icon = &page[at(tag) + tag.len()..];
            let icon = icon.split_once("</button>").unwrap().0;
            assert_eq!(icon, r##"<svg class="i" aria-hidden="true"><use href="#i-star"/></svg>"##);

            assert_eq!(page.matches(r#"<symbol id="i-star""#).count(), 1, "{page}");
            assert_eq!(page.matches(r#"id="watch-live""#).count(), 1, "{page}");
            let live = &page[..at(r#"id="watch-live""#)];
            let live = &page[live.rfind('<').unwrap()..];
            assert!(live.starts_with(r#"<div class="sr-only" role="status" id="watch-live"></div>"#), "{live}");
        }

        /// A watched market's star is pressed and offers to take it off.
        #[tokio::test]
        async fn the_star_is_pressed_for_a_watched_market() {
            let d = dashboard().await;
            let (mr, other) = (paying(0xA2), market(0xA3));
            let saved = |mr: &MarketRef| {
                WatchedMarket::new(id(mr), &mr.market_slug, &mr.question, None, &mr.outcomes, chrono::Utc::now())
                    .unwrap()
            };
            assert_eq!(d.state.watchlist.add(saved(&mr)).await.unwrap(), AddOutcome::Added);

            let page = d.page(&mr, &mr.market_slug).await;
            let tag = star(&page);
            assert_eq!(attr(tag, "aria-pressed"), "true", "{tag}");
            assert_eq!(attr(tag, "data-tip"), "Remove from watchlist", "{tag}");
            assert_eq!(attr(tag, "aria-label"), "Watchlist: Will &#34;162&#34; &#60;win&#62;?", "{tag}");

            // Another market's page, with that one on the list: not pressed.
            let page = d.page(&other, &other.market_slug).await;
            assert_eq!(attr(star(&page), "aria-pressed"), "false");
        }

        /// A watchlist that didn't load still gets the star, not pressed: a
        /// click is answered with why nothing was changed.
        #[tokio::test]
        async fn a_watchlist_that_did_not_load_still_gets_a_star_whose_click_says_why() {
            let mut d = dashboard().await;
            d.state = d.state.with_watchlist(Watchlist::unavailable("watchlist.json is not a watchlist".to_string()));
            let mr = paying(0xA4);
            let page = d.page(&mr, &mr.market_slug).await;
            let tag = star(&page);
            assert_eq!(attr(tag, "aria-pressed"), "false", "{tag}");
            assert_eq!(attr(tag, "data-tip"), "Add to watchlist", "{tag}");
            assert!(!tag.contains("disabled"), "{tag}");

            let expected = "The watchlist can't be used until Polyfarmer is restarted, so nothing was changed: \
                            watchlist.json is not a watchlist";
            for path in ["/markets/watch", "/markets/unwatch"] {
                let answer = event(&d.click(&page, path).await);
                assert_eq!(answer, serde_json::json!({ "pf-error": expected }), "{path}");
            }
        }

        /// The page was built from the market as Polymarket has it, and a
        /// click on its star saves that with no second lookup. Here the page
        /// is opened at a slug no lookup takes, so one would be refused
        /// before anything is sent to Polymarket. The page opened again
        /// shows the star pressed, and a click there takes the market off.
        #[tokio::test]
        async fn starring_on_the_page_saves_the_market_the_page_was_built_from_without_a_lookup() {
            let d = dashboard().await;
            let mr = paying(0xA5);
            let no_lookup_takes = "x".repeat(300);
            assert!(listed_market(&id(&mr)).is_none(), "not before its page is opened");
            let page = d.page(&mr, &no_lookup_takes).await;
            assert_eq!(attr(star(&page), "data-slug"), no_lookup_takes);

            let starred = event(&d.click(&page, "/markets/watch").await);
            let standing = |watched: bool, count: usize| {
                let standing =
                    serde_json::json!({ "condition_id": id(&mr).as_str(), "watched": watched, "count": count });
                serde_json::json!({ "pf-watch": standing })
            };
            assert_eq!(starred, standing(true, 1));
            let saved = d.state.watchlist.list().unwrap();
            assert_eq!(saved.len(), 1);
            assert_eq!(saved[0].condition_id(), &id(&mr));
            assert_eq!((saved[0].slug(), saved[0].question()), ("opened-165", "Will \"165\" <win>?"));
            assert_eq!(saved[0].image(), Some("https://polymarket.example/opened-165.png"));
            assert_eq!(saved[0].outcomes(), ["Up", "Down"]);

            // The page opened again shows it, and its star takes it off.
            let page = d.page(&mr, &no_lookup_takes).await;
            assert_eq!(attr(star(&page), "aria-pressed"), "true");
            assert_eq!(event(&d.click(&page, "/markets/unwatch").await), standing(false, 0));
            assert_eq!(d.state.watchlist.count(), Ok(0));
            assert_eq!(attr(star(&d.page(&mr, &no_lookup_takes).await), "aria-pressed"), "false");
        }

        /// A market no page showed is still looked up by the slug its star
        /// sends, whatever other market's page was opened: here a slug no
        /// lookup takes, so the star hears why.
        #[tokio::test]
        async fn a_star_for_a_market_no_page_showed_is_still_looked_up_by_its_slug() {
            let d = dashboard().await;
            let (shown, never_shown) = (market(0xA6), market(0xA7));
            d.page(&shown, &shown.market_slug).await;
            let refused = event(&d.post("/markets/watch", id(&never_shown).as_str(), &"x".repeat(300)).await);
            assert_eq!(refused, serde_json::json!({ "pf-error": "That doesn't look like a Polymarket market link." }));
            assert_eq!(d.state.watchlist.count(), Ok(0));
        }

        /// A market with no reward program has the star too, and it works.
        #[tokio::test]
        async fn a_market_with_no_reward_program_can_be_starred() {
            let d = dashboard().await;
            let mr = market(0xA8);
            assert!(!mr.has_rewards());
            let page = d.page(&mr, &"x".repeat(300)).await;
            assert!(page.contains("No reward program"), "{page}");
            assert_eq!(attr(star(&page), "aria-pressed"), "false");

            let starred = event(&d.click(&page, "/markets/watch").await);
            assert_eq!(starred["pf-watch"]["watched"], serde_json::json!(true), "{starred}");
            assert_eq!(d.state.watchlist.contains(&id(&mr)), Ok(true));
            assert_eq!(attr(star(&d.page(&mr, &mr.market_slug).await), "aria-pressed"), "true");
        }

        /// Without the session's token a click changes nothing, as on Find
        /// Markets.
        #[tokio::test]
        async fn a_click_without_the_sessions_token_is_refused() {
            let mut d = dashboard().await;
            let mr = market(0xA9);
            let page = d.page(&mr, &mr.market_slug).await;
            d.csrf = "not-the-token".into();
            for path in ["/markets/watch", "/markets/unwatch"] {
                let refused = d.click(&page, path).await;
                assert_eq!(refused.status(), StatusCode::FORBIDDEN, "{path}");
                let event = refused.headers().get("HX-Trigger").unwrap().to_str().unwrap();
                assert_eq!(event, r#"{"pf-error":"Invalid session. Reload the page."}"#, "{path}");
            }
            assert_eq!(d.state.watchlist.count(), Ok(0));
        }
    }
}

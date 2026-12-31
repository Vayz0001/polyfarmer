//! Who holds a market and who is trading it, from Polymarket's public Data API
//! (v2): the top holders of each outcome (`/holders`) and the latest trades
//! above a dollar size (`/trades`). Read-only and unauthenticated, shown on the
//! market page; nothing here feeds the trading engine.
//!
//! Everything from the API is untrusted: bodies are size-capped, only the
//! fields below are kept, display names are cleaned and shortened (the page
//! escapes them too), and a wallet is only linked when it is a well-formed
//! address.

use std::collections::HashMap;
use std::sync::LazyLock;
use std::time::Duration;

use eyre::{eyre, Result};
use rust_decimal::{Decimal, RoundingStrategy};
use rust_decimal_macros::dec;
use serde::de::DeserializeOwned;
use serde::Deserialize;

const DATA_API: &str = "https://data-api.polymarket.com/v2";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(8);
/// A page of a few dozen rows is a few KB, and a full price-history page (10,000
/// points) about 650 KB; anything far bigger is not what we asked for.
const MAX_BODY_BYTES: usize = 1 << 20;
/// Longest display name we show, in characters.
const NAME_MAX_CHARS: usize = 24;
/// The NegRiskAdapter sends converted-away No shares here; it is a burn address, not a holder.
const NO_TOKEN_BURN_ADDRESS: &str = "0xa5ef39c3d3e10d0b270233af41cac69796b12966";

/// Holders shown per outcome.
pub const HOLDERS_PER_OUTCOME: u32 = 10;
/// Markets [`holders_by_token`] asks about in one request: the API's limit.
pub const HOLDER_MARKETS_PER_REQUEST: usize = 20;
/// Rows it asks for per outcome: the biggest one is wanted, and the burn
/// wallet and the owner's own may stand above it.
const BIGGEST_PER_OUTCOME: u32 = 5;
/// Trades shown per filter.
pub const TRADES_SHOWN: u32 = 10;
/// The trade-size filters offered on the market page, in dollars.
pub const TRADE_FILTERS: [u32; 6] = [100, 1_000, 10_000, 25_000, 50_000, 100_000];
pub const DEFAULT_TRADE_FILTER: u32 = 100;

/// Holds the build error text instead of panicking; each request reports it.
static HTTP: LazyLock<Result<reqwest::Client, String>> = LazyLock::new(|| {
    reqwest::Client::builder()
        .timeout(REQUEST_TIMEOUT)
        // Stay on Polymarket's API host.
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| e.to_string())
});

/// One holder of one outcome.
#[derive(Debug, Clone, PartialEq)]
pub struct Holder {
    /// Lower-case `0x…` address, or empty when the API sent something else.
    pub wallet: String,
    pub name: String,
    pub shares: Decimal,
}

/// The top holders of one outcome (`outcome_index` 0 or 1).
#[derive(Debug, Clone, PartialEq)]
pub struct OutcomeHolders {
    pub outcome_index: usize,
    pub holders: Vec<Holder>,
}

/// Who holds how much of a token.
#[derive(Clone, PartialEq)]
pub struct Holding {
    /// Lower-case `0x…` address.
    pub wallet: String,
    pub shares: Decimal,
}

/// The biggest holders of each token of some markets, by token id. A token
/// nobody holds is not in it.
pub type TokenHoldings = HashMap<String, Vec<Holding>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    Buy,
    Sell,
}

impl Side {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Buy => "BUY",
            Self::Sell => "SELL",
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) enum TradeOutcome {
    First,
    Second,
}

pub(crate) struct TradesPage {
    pub rows: Vec<Trade>,
    pub next_cursor: Option<String>,
}

/// One trade (taker side), newest first.
#[derive(Debug, Clone, PartialEq)]
pub struct Trade {
    pub wallet: String,
    pub name: String,
    pub side: Side,
    pub outcome_index: usize,
    pub shares: Decimal,
    /// Price per share in dollars (0–1).
    pub price: Decimal,
    /// Unix seconds.
    pub timestamp: i64,
}

impl Trade {
    /// Dollars that changed hands (shares × price).
    pub fn usd(&self) -> Decimal {
        self.shares * self.price
    }
}

// ── Wire format (only the fields we use) ─────────────────────────────────────

#[derive(Deserialize)]
struct Page<T, P = serde::de::IgnoredAny> {
    #[serde(default = "Vec::new")]
    data: Vec<T>,
    pagination: Option<P>,
}

#[derive(Deserialize)]
struct TradePagination {
    has_more: bool,
    next_cursor: Option<String>,
}

#[derive(Deserialize)]
struct RawTokenHolders {
    #[serde(default = "Vec::new")]
    holders: Vec<RawHolder>,
}

/// A reply about several markets. Nothing here has a default: a reply without
/// its lists is an error, not "nobody holds these".
#[derive(Deserialize)]
struct RawHoldings {
    data: Vec<RawTokenHoldings>,
}

#[derive(Deserialize)]
struct RawTokenHoldings {
    token_id: String,
    holders: Vec<RawHolder>,
}

#[derive(Deserialize)]
struct RawHolder {
    #[serde(default)]
    proxy_wallet: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    pseudonym: String,
    #[serde(default)]
    display_username_public: bool,
    #[serde(default)]
    amount: Decimal,
    #[serde(default)]
    outcome_index: u32,
}

#[derive(Deserialize)]
struct RawTrade {
    #[serde(default)]
    proxy_wallet: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    pseudonym: String,
    #[serde(default)]
    side: String,
    #[serde(default)]
    outcome_index: u32,
    #[serde(default)]
    size: Decimal,
    #[serde(default)]
    price: Decimal,
    #[serde(default)]
    timestamp: i64,
}

// ── Requests ─────────────────────────────────────────────────────────────────

/// `0x` + 64 hex digits.
pub fn valid_condition_id(c: &str) -> bool {
    c.len() == 66 && c.starts_with("0x") && c[2..].bytes().all(|b| b.is_ascii_hexdigit())
}

/// The closest offered filter at or below `usd` (unknown values fall back to
/// the default), so the query string can't ask the API for anything else.
pub fn trade_filter(usd: Option<u32>) -> u32 {
    match usd {
        Some(v) if TRADE_FILTERS.contains(&v) => v,
        _ => DEFAULT_TRADE_FILTER,
    }
}

/// GETs `path` on the Data API and parses the reply: a non-2xx status, a body
/// over [`MAX_BODY_BYTES`] or a body that doesn't parse is an error.
pub(crate) async fn get_json<T: DeserializeOwned>(path: &str, query: &[(&str, String)]) -> Result<T> {
    let http = HTTP.as_ref().map_err(|e| eyre!("HTTP client unavailable: {e}"))?;
    let mut resp = http.get(format!("{DATA_API}/{path}")).query(query).send().await?;
    if !resp.status().is_success() {
        return Err(eyre!("Polymarket answered HTTP {}", resp.status().as_u16()));
    }
    let mut body = Vec::new();
    while let Some(chunk) = resp.chunk().await? {
        if body.len() + chunk.len() > MAX_BODY_BYTES {
            return Err(eyre!("Polymarket sent an unexpectedly large reply"));
        }
        body.extend_from_slice(&chunk);
    }
    // serde's message would quote the offending value; keep only where it was.
    serde_json::from_slice(&body)
        .map_err(|e| eyre!("unexpected reply from Polymarket (line {}, column {})", e.line(), e.column()))
}

/// The top holders of both outcomes of `condition_id`, in one request.
pub async fn top_holders(condition_id: &str) -> Result<Vec<OutcomeHolders>> {
    if !valid_condition_id(condition_id) {
        return Err(eyre!("not a market id"));
    }
    // Leave room for the burn wallet without reducing the displayed count.
    let page: Page<RawTokenHolders> = get_json(
        "holders",
        &[("condition", condition_id.to_string()), ("limit", (HOLDERS_PER_OUTCOME + 1).to_string())],
    )
    .await?;
    Ok(holders_from(page))
}

fn holders_from(page: Page<RawTokenHolders>) -> Vec<OutcomeHolders> {
    let mut out: Vec<OutcomeHolders> = Vec::new();
    for token in page.data {
        let Some(index) = token.holders.first().map(|h| h.outcome_index as usize) else { continue };
        if index > 1 || out.iter().any(|o| o.outcome_index == index) {
            continue;
        }
        let mut holders: Vec<Holder> = token
            .holders
            .into_iter()
            .filter(|h| h.outcome_index as usize == index && h.amount > Decimal::ZERO)
            .filter_map(|h| {
                let wallet = clean_wallet(&h.proxy_wallet);
                if wallet == NO_TOKEN_BURN_ADDRESS {
                    return None;
                }
                Some(Holder {
                    name: display_name(&h.name, &h.pseudonym, h.display_username_public, &h.proxy_wallet),
                    wallet,
                    shares: h.amount,
                })
            })
            .collect();
        holders.sort_by_key(|h| std::cmp::Reverse(h.shares));
        holders.truncate(HOLDERS_PER_OUTCOME as usize);
        out.push(OutcomeHolders { outcome_index: index, holders });
    }
    out.sort_by_key(|o| o.outcome_index);
    out
}

/// The biggest holders of both outcomes of each of `condition_ids` (at most
/// [`HOLDER_MARKETS_PER_REQUEST`]), in one request.
pub async fn holders_by_token(condition_ids: &[String]) -> Result<TokenHoldings> {
    if condition_ids.is_empty() || condition_ids.len() > HOLDER_MARKETS_PER_REQUEST {
        return Err(eyre!("can't ask about {} markets at once", condition_ids.len()));
    }
    if !condition_ids.iter().all(|c| valid_condition_id(c)) {
        return Err(eyre!("not a market id"));
    }
    let query = [("condition", condition_ids.join(",")), ("limit", BIGGEST_PER_OUTCOME.to_string())];
    Ok(holdings_from(get_json("holders", &query).await?))
}

fn holdings_from(reply: RawHoldings) -> TokenHoldings {
    let mut out = TokenHoldings::new();
    for token in reply.data {
        let holdings = token.holders.into_iter().filter(|h| h.amount > Decimal::ZERO).filter_map(|h| {
            let wallet = clean_wallet(&h.proxy_wallet);
            (!wallet.is_empty() && wallet != NO_TOKEN_BURN_ADDRESS).then_some(Holding { wallet, shares: h.amount })
        });
        out.entry(token.token_id).or_default().extend(holdings);
    }
    out
}

/// An opaque Data API cursor's syntax, excluding key-shaped values.
pub(crate) fn valid_trade_cursor(c: &str) -> bool {
    let hex = c.strip_prefix("0x").or_else(|| c.strip_prefix("0X")).unwrap_or(c);
    !c.is_empty()
        && c.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'=' | b'-'))
        && !(hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// Up to ten newest matching trades, scanning at most three upstream pages.
pub(crate) async fn recent_trades(
    condition_id: &str,
    min_usd: u32,
    side: Option<Side>,
    outcome: Option<TradeOutcome>,
    cursor: Option<&str>,
    max_cursor_len: usize,
) -> Result<TradesPage> {
    trade_pages(condition_id, min_usd, side, outcome, cursor, max_cursor_len, async |query| {
        get_json("trades", query).await
    })
    .await
}

async fn trade_pages(
    condition_id: &str,
    min_usd: u32,
    side: Option<Side>,
    outcome: Option<TradeOutcome>,
    cursor: Option<&str>,
    max_cursor_len: usize,
    mut fetch: impl AsyncFnMut(&[(&str, String)]) -> Result<Page<RawTrade, TradePagination>>,
) -> Result<TradesPage> {
    if !valid_condition_id(condition_id) {
        return Err(eyre!("not a market id"));
    }
    let min_usd = trade_filter(Some(min_usd));
    let mut query = vec![
        ("condition", condition_id.to_string()),
        ("filter_type", "CASH".to_string()),
        ("filter_amount", min_usd.to_string()),
    ];
    if let Some(side) = side {
        query.push(("side", side.as_str().to_string()));
    }
    let filters = query.len();
    let mut rows = Vec::new();
    let valid_cursor = |c: &str| c.len() <= max_cursor_len && valid_trade_cursor(c);
    let mut next_cursor = cursor.filter(|c| valid_cursor(c)).map(str::to_owned);
    for _ in 0..3 {
        let remaining = TRADES_SHOWN as usize - rows.len();
        query.truncate(filters);
        query.push(("limit", remaining.to_string()));
        if let Some(c) = &next_cursor {
            query.push(("cursor", c.clone()));
        }
        let mut page = fetch(&query).await?;
        if page.data.len() > TRADES_SHOWN as usize {
            return Err(eyre!("Polymarket exceeded the trade page limit"));
        }
        let following_cursor = page
            .pagination
            .take()
            .filter(|p| p.has_more)
            .and_then(|p| p.next_cursor)
            .filter(|c| valid_cursor(c) && Some(c) != next_cursor.as_ref());
        let mut matched = trades_from(page, min_usd);
        matched.retain(|t| side.is_none_or(|s| t.side == s) && outcome.is_none_or(|o| t.outcome_index == o as usize));
        // The API can return ten rows even when asked for fewer. Leave the
        // cursor at this page if consuming it would skip any matching trades.
        if matched.len() > remaining {
            break;
        }
        rows.append(&mut matched);
        next_cursor = following_cursor;
        if next_cursor.is_none() || rows.len() == TRADES_SHOWN as usize {
            break;
        }
    }
    Ok(TradesPage { rows, next_cursor })
}

fn trades_from(page: Page<RawTrade, TradePagination>, min_usd: u32) -> Vec<Trade> {
    let mut trades: Vec<Trade> = page
        .data
        .into_iter()
        .filter_map(|t| {
            let side = match t.side.to_ascii_uppercase().as_str() {
                "BUY" => Side::Buy,
                "SELL" => Side::Sell,
                _ => return None,
            };
            if t.outcome_index > 1 || t.size <= Decimal::ZERO || t.price <= Decimal::ZERO || t.price > Decimal::ONE {
                return None;
            }
            Some(Trade {
                name: display_name(&t.name, &t.pseudonym, true, &t.proxy_wallet),
                wallet: clean_wallet(&t.proxy_wallet),
                side,
                outcome_index: t.outcome_index as usize,
                shares: t.size,
                price: t.price,
                timestamp: t.timestamp,
            })
        })
        // The API filters by size already; re-check so a misbehaving reply
        // can't put small trades under a "$10k+" heading.
        .filter(|t| t.usd() >= Decimal::from(min_usd))
        .collect();
    trades.sort_by_key(|t| std::cmp::Reverse(t.timestamp));
    trades
}

// ── Display helpers ──────────────────────────────────────────────────────────

/// Lower-case address when it is `0x` + 40 hex digits, else empty.
fn clean_wallet(w: &str) -> String {
    let ok = w.len() == 42 && w.starts_with("0x") && w[2..].bytes().all(|b| b.is_ascii_hexdigit());
    if ok {
        w.to_ascii_lowercase()
    } else {
        String::new()
    }
}

/// What Polymarket shows for a trader: their username when public, else the
/// generated pseudonym, else a shortened address. Accounts without a username
/// get an auto name like `0xAbC…-1768216498538`, which is skipped too.
fn display_name(name: &str, pseudonym: &str, public: bool, wallet: &str) -> String {
    let name = clean_text(name);
    let auto = name.to_ascii_lowercase().starts_with("0x");
    if public && !name.is_empty() && !auto {
        return name;
    }
    let pseudonym = clean_text(pseudonym);
    if !pseudonym.is_empty() {
        return pseudonym;
    }
    let w = clean_wallet(wallet);
    if w.is_empty() {
        "anonymous".to_string()
    } else {
        format!("{}…{}", &w[..6], &w[38..])
    }
}

/// Printable characters only, trimmed, at most `NAME_MAX_CHARS` (with "…").
fn clean_text(s: &str) -> String {
    let s: String = s.chars().filter(|c| !c.is_control() && !is_invisible(*c)).collect();
    let s = s.trim();
    if s.chars().count() > NAME_MAX_CHARS {
        let cut: String = s.chars().take(NAME_MAX_CHARS - 1).collect();
        format!("{}…", cut.trim_end())
    } else {
        s.to_string()
    }
}

/// Zero-width and direction-override characters, which can make a name
/// render as something else.
fn is_invisible(c: char) -> bool {
    matches!(c, '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2060}'..='\u{2069}' | '\u{FEFF}')
}

/// Share counts: "940", "12.3k", "3.11M" (rounded, not truncated).
pub fn fmt_shares(s: Decimal) -> String {
    let r = |x: Decimal, dp: u32| x.round_dp_with_strategy(dp, RoundingStrategy::MidpointAwayFromZero);
    // 999,950 and up would round to "1000k".
    if s >= dec!(999_950) {
        format!("{}M", r(s / dec!(1_000_000), 2).normalize())
    } else if s >= dec!(999.95) {
        format!("{}k", r(s / dec!(1_000), 1).normalize())
    } else {
        r(s, 0).normalize().to_string()
    }
}

/// Filter label: "$100+", "$1k+", "$10k+", "$25k+", "$50k+", "$100k+".
pub fn filter_label(usd: u32) -> String {
    if usd >= 1_000 {
        format!("${}k+", usd / 1_000)
    } else {
        format!("${usd}+")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ME: &str = "0x25ff40795e25bb5f2a8dcc26f134ea81e224e0cf";
    const FIXTURE_CURSOR_LIMIT: usize = 96;

    #[tokio::test]
    async fn trades_paging_fills_from_matching_outcomes_without_skipping() {
        let mut calls = Vec::new();
        let result = trade_pages(&format!("0x{}", "ab".repeat(32)), 100, Some(Side::Buy), Some(TradeOutcome::Second),
            Some("wrong&limit=2"), FIXTURE_CURSOR_LIMIT, async |query| {
                let param = |name| query.iter().find(|(k, _)| *k == name).map(|(_, v)| v.as_str());
                assert_eq!(param("side"), Some("BUY"));
                let (timestamp, outcome_index, cursor) = [(4, 0, "page-2"), (3, 1, "page-3"), (1, 1, "page-4")][calls.len()];
                calls.push((param("cursor").unwrap_or("").to_string(), param("limit").unwrap().to_string()));
                Ok(serde_json::from_value(serde_json::json!({
                    "data": [{"side": "BUY", "outcome_index": outcome_index, "size": 400, "price": 0.5, "timestamp": timestamp}],
                    "pagination": {"has_more": true, "next_cursor": cursor}
                })).unwrap())
            }).await.unwrap();
        assert_eq!(calls, [("".into(), "10".into()), ("page-2".into(), "10".into()), ("page-3".into(), "9".into())]);
        assert_eq!(result.next_cursor.as_deref(), Some("page-4"));
        let rows = result.rows;
        assert_eq!(rows.iter().map(|t| t.timestamp).collect::<Vec<_>>(), [3, 1]);
    }

    #[tokio::test]
    async fn trades_paging_defers_a_full_upstream_page_that_wont_fit() {
        let cid = format!("0x{}", "ab".repeat(32));
        let fetch = async |query: &[(&str, String)]| {
            let later = query.iter().any(|(key, value)| *key == "cursor" && value == "page-2");
            let (newest, matching) = if later { (10, 6) } else { (20, 7) };
            // Polymarket returns ten rows even when asked for fewer.
            let data: Vec<_> = (0..10)
                .map(|i| {
                    serde_json::json!({
                        "side": "BUY", "outcome_index": u8::from(i < matching),
                        "size": 400, "price": 0.5, "timestamp": newest - i
                    })
                })
                .collect();
            Ok(serde_json::from_value(serde_json::json!({
                "data": data,
                "pagination": {"has_more": !later, "next_cursor": (!later).then_some("page-2")}
            }))
            .unwrap())
        };
        let outcome = Some(TradeOutcome::Second);
        let first = trade_pages(&cid, 100, None, outcome, None, FIXTURE_CURSOR_LIMIT, fetch).await.unwrap();
        assert_eq!(first.rows.iter().map(|t| t.timestamp).collect::<Vec<_>>(), [20, 19, 18, 17, 16, 15, 14]);
        assert_eq!(first.next_cursor.as_deref(), Some("page-2"));
        let next = trade_pages(&cid, 100, None, outcome, first.next_cursor.as_deref(), FIXTURE_CURSOR_LIMIT, fetch)
            .await
            .unwrap();
        assert_eq!(next.rows.iter().map(|t| t.timestamp).collect::<Vec<_>>(), [10, 9, 8, 7, 6, 5]);
        assert!(next.next_cursor.is_none());
    }

    #[tokio::test]
    async fn trades_paging_stops_on_terminal_or_invalid_cursor() {
        let cid = format!("0x{}", "ab".repeat(32));
        let oversized = "x".repeat(FIXTURE_CURSOR_LIMIT + 1);
        for (more, cursor) in [(false, "page-2"), (true, "x&y"), (true, ""), (true, &oversized)] {
            let body = format!(r#"{{"pagination":{{"has_more":{more},"next_cursor":"{cursor}"}}}}"#);
            let page = trade_pages(&cid, 100, None, None, None, FIXTURE_CURSOR_LIMIT, async |_| {
                Ok(serde_json::from_str(&body).unwrap())
            })
            .await
            .unwrap();
            assert!(page.next_cursor.is_none());
        }
        assert!(valid_trade_cursor(&format!("{}-_=", "a".repeat(509))));
        assert!(!valid_trade_cursor(&"a".repeat(64)));
    }

    #[test]
    fn holders_parse_both_outcomes_from_one_reply() {
        // Shape as returned by GET /v2/holders (trimmed), Nov 2026.
        let body = format!(
            r#"{{"data":[
              {{"token":"1","holders":[
                {{"proxy_wallet":"{ME}","pseudonym":"Hot-Candle","amount":852432.394775,"display_username_public":true,"outcome_index":0,"name":"0x25fF40795E25bB5F2a8DCC26F134EA81E224e0cf-1768216498538"}},
                {{"proxy_wallet":"0x1111111111111111111111111111111111111111","pseudonym":"Similar-Format","amount":454149.1,"display_username_public":true,"outcome_index":0,"name":"truthteller"}}
              ]}},
              {{"token":"2","holders":[
                {{"proxy_wallet":"0x2222222222222222222222222222222222222222","pseudonym":"Rapid","amount":3108608,"display_username_public":false,"outcome_index":1,"name":"hidden-name"}}
              ]}}
            ],"pagination":{{"has_more":true}}}}"#
        );
        let out = holders_from(serde_json::from_str(&body).unwrap());
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].outcome_index, 0);
        // Auto-generated "0x…-timestamp" name → pseudonym; a real name is kept.
        assert_eq!(out[0].holders[0].name, "Hot-Candle");
        assert_eq!(out[0].holders[0].wallet, ME);
        assert_eq!(out[0].holders[1].name, "truthteller");
        // A name the holder keeps private is not shown.
        assert_eq!(out[1].holders[0].name, "Rapid");
        assert_eq!(out[1].holders[0].shares, dec!(3108608));
    }

    #[test]
    fn holders_ignore_junk_rows() {
        let body = r#"{"data":[
            {"holders":[]},
            {"holders":[{"proxy_wallet":"not-an-address","pseudonym":"","name":"","amount":5,"outcome_index":0},
                        {"proxy_wallet":"0x1","amount":0,"outcome_index":0},
                        {"proxy_wallet":"0x1","amount":7,"outcome_index":1}]},
            {"holders":[{"amount":9,"outcome_index":7}]}
        ]}"#;
        let out = holders_from(serde_json::from_str(body).unwrap());
        assert_eq!(out.len(), 1, "empty token and out-of-range outcome dropped");
        assert_eq!(out[0].holders.len(), 1, "zero balance and the other outcome's row dropped");
        assert_eq!(out[0].holders[0].wallet, "", "bad address is never linked");
        assert_eq!(out[0].holders[0].name, "anonymous");
    }

    #[test]
    fn holders_exclude_the_mixed_case_burn_wallet_without_reordering() {
        let body = r#"{"data":[{"holders":[
            {"pseudonym":"First","amount":30,"outcome_index":1},
            {"proxy_wallet":"0xa5Ef39C3d3E10D0b270233aF41cAc69796B12966","amount":2180000,"outcome_index":1},
            {"pseudonym":"Second","amount":10,"outcome_index":1}
        ]}]}"#;
        let out = holders_from(serde_json::from_str(body).unwrap());
        assert_eq!(out[0].outcome_index, 1);
        let names: Vec<_> = out[0].holders.iter().map(|h| h.name.as_str()).collect();
        assert_eq!(names, ["First", "Second"]);
    }

    #[test]
    fn holdings_of_several_markets_stay_apart_by_token() {
        // Shape as returned by GET /v2/holders for two markets (trimmed), Dec 2026.
        let body = r#"{"data":[
            {"token_id":"11","holders":[
                {"proxy_wallet":"0xa5Ef39C3d3E10D0b270233aF41cAc69796B12966","amount":9000000,"outcome_index":0},
                {"proxy_wallet":"0x1111111111111111111111111111111111111111","amount":465922.5,"outcome_index":0},
                {"proxy_wallet":"not-an-address","amount":7000000,"outcome_index":0}]},
            {"token_id":"21","holders":[
                {"proxy_wallet":"0x25fF40795E25bB5F2a8DCC26F134EA81E224e0cF","amount":42,"outcome_index":0},
                {"proxy_wallet":"0x2222222222222222222222222222222222222222","amount":0,"outcome_index":0}]},
            {"token_id":"12","holders":[
                {"proxy_wallet":"0x3333333333333333333333333333333333333333","amount":7,"outcome_index":1}]}
        ],"pagination":{"has_more":true}}"#;
        let held = holdings_from(serde_json::from_str(body).unwrap());
        let of = |token: &str| -> Vec<(&str, Decimal)> {
            held.get(token).unwrap().iter().map(|h| (h.wallet.as_str(), h.shares)).collect()
        };
        assert_eq!(
            of("11"),
            [("0x1111111111111111111111111111111111111111", dec!(465922.5))],
            "no burn wallet, no junk"
        );
        assert_eq!(of("21"), [(ME, dec!(42))], "the second market keeps its own list; a zero balance is no holder");
        assert_eq!(of("12"), [("0x3333333333333333333333333333333333333333", dec!(7))]);
        assert!(!held.contains_key("22"), "a token that isn't listed has no holder");
    }

    #[test]
    fn a_reply_without_its_lists_is_an_error_not_no_holders() {
        for body in [r#"{}"#, r#"{"error":"busy"}"#, r#"{"data":null}"#, r#"{"data":[{"token_id":"11"}]}"#] {
            assert!(serde_json::from_str::<RawHoldings>(body).is_err(), "{body}");
        }
        assert!(holdings_from(serde_json::from_str(r#"{"data":[]}"#).unwrap()).is_empty());
    }

    #[tokio::test]
    async fn holders_are_never_asked_for_too_many_markets_or_a_bad_id() {
        let id = |n: usize| format!("0x{n:064x}");
        for ids in [Vec::new(), (0..21).map(id).collect(), vec![id(1), "0xb001".to_string()]] {
            assert!(holders_by_token(&ids).await.is_err(), "{}", ids.len());
        }
    }

    #[test]
    fn holders_show_the_ten_largest_real_balances_from_eleven_rows() {
        for with_burn in [false, true] {
            let rows: Vec<_> = (1..=11)
                .rev()
                .map(|amount| {
                    let wallet = if with_burn && amount == 11 {
                        "0xa5ef39c3d3e10d0b270233af41cac69796b12966".to_string()
                    } else {
                        format!("0x{amount:040x}")
                    };
                    serde_json::json!({"proxy_wallet": wallet, "amount": amount, "outcome_index": 1})
                })
                .collect();
            let page = serde_json::from_value(serde_json::json!({"data": [{"holders": rows}]})).unwrap();
            let out = holders_from(page);
            let balances: Vec<_> = out[0].holders.iter().map(|h| h.shares).collect();
            let largest = if with_burn { 10 } else { 11 };
            let expected: Vec<_> = ((largest - 9)..=largest).rev().map(Decimal::from).collect();
            assert_eq!(balances, expected, "with burn wallet: {with_burn}");
        }
    }

    #[test]
    fn trades_parse_filter_and_sort() {
        let body = format!(
            r#"{{"data":[
              {{"proxy_wallet":"{ME}","side":"SELL","outcome_index":1,"size":7197.01,"price":0.9637,"timestamp":100,"name":"prophetless","pseudonym":"Shimmering"}},
              {{"proxy_wallet":"{ME}","side":"BUY","outcome_index":0,"size":2000,"price":0.6,"timestamp":200,"name":"","pseudonym":"Quiet-Fox"}},
              {{"proxy_wallet":"{ME}","side":"BUY","outcome_index":0,"size":10,"price":0.5,"timestamp":300}},
              {{"proxy_wallet":"{ME}","side":"MERGE","outcome_index":0,"size":9000,"price":0.5,"timestamp":400}},
              {{"proxy_wallet":"{ME}","side":"BUY","outcome_index":0,"size":9000,"price":1.5,"timestamp":500}}
            ]}}"#
        );
        let out = trades_from(serde_json::from_str(&body).unwrap(), 1_000);
        assert_eq!(out.len(), 2, "under $1k, unknown side and impossible price dropped");
        assert_eq!(out[0].timestamp, 200, "newest first");
        assert_eq!(out[0].side, Side::Buy);
        assert_eq!(out[0].name, "Quiet-Fox");
        assert_eq!(out[1].side, Side::Sell);
        assert_eq!(out[1].usd().round_dp(2), dec!(6935.76));
    }

    #[test]
    fn names_are_cleaned_and_shortened() {
        assert_eq!(display_name("  bob\u{202E}\u{200B}\n ", "", true, ME), "bob");
        assert_eq!(display_name("", "", true, ME), "0x25ff…e0cf");
        assert_eq!(display_name("", "", true, "javascript:alert(1)"), "anonymous");
        let long = display_name("a-very-long-trader-name-that-goes-on", "", true, ME);
        assert_eq!(long.chars().count(), NAME_MAX_CHARS);
        assert!(long.ends_with('…'));
        // Hostile text survives only as text (the template escapes it).
        assert_eq!(display_name("<script>x</script>", "", true, ME), "<script>x</script>");
    }

    #[test]
    fn ids_and_filters_are_validated() {
        assert!(valid_condition_id(&format!("0x{}", "ab".repeat(32))));
        assert!(!valid_condition_id("0x12"));
        assert!(!valid_condition_id(&format!("0x{}&limit=999", "ab".repeat(28))));
        assert_eq!(trade_filter(Some(10_000)), 10_000);
        assert_eq!(trade_filter(Some(5)), DEFAULT_TRADE_FILTER);
        assert_eq!(trade_filter(None), DEFAULT_TRADE_FILTER);
        assert_eq!(TRADE_FILTERS.map(filter_label), ["$100+", "$1k+", "$10k+", "$25k+", "$50k+", "$100k+"]);
    }

    #[test]
    fn the_25k_and_50k_filters_are_offered() {
        assert_eq!(trade_filter(Some(25_000)), 25_000);
        assert_eq!(trade_filter(Some(50_000)), 50_000);
        assert_eq!((filter_label(25_000), filter_label(50_000)), ("$25k+".to_owned(), "$50k+".to_owned()));
        for off_list in [24_999, 25_001, 49_999, 50_001] {
            assert_eq!(trade_filter(Some(off_list)), DEFAULT_TRADE_FILTER, "{off_list}");
        }
    }

    #[test]
    fn share_counts_round() {
        assert_eq!(fmt_shares(dec!(940.4)), "940");
        assert_eq!(fmt_shares(dec!(999.96)), "1k");
        assert_eq!(fmt_shares(dec!(12_349.9)), "12.3k");
        assert_eq!(fmt_shares(dec!(852_432.39)), "852.4k");
        assert_eq!(fmt_shares(dec!(3_108_608)), "3.11M");
    }

    #[test]
    fn share_counts_that_round_to_a_million_show_in_millions() {
        assert_eq!(fmt_shares(dec!(999_949)), "999.9k");
        assert_eq!(fmt_shares(dec!(999_950)), "1M", "not 1000k");
        assert_eq!(fmt_shares(dec!(999_994)), "1M", "not 1000k");
        assert_eq!(fmt_shares(dec!(999_995)), "1M");
        assert_eq!(fmt_shares(dec!(1_000_000)), "1M");
    }
}

/// Against the live API (`cargo test -- --ignored`): a busy market has holders
/// on both sides and trades over $100.
#[cfg(test)]
mod live {
    #[tokio::test]
    #[ignore = "network"]
    async fn a_busy_market_has_holders_and_trades() {
        #[derive(serde::Deserialize)]
        struct M {
            #[serde(rename = "conditionId")]
            condition_id: String,
        }
        let url = "https://gamma-api.polymarket.com/markets?active=true&closed=false&order=volume24hr&ascending=false&limit=1";
        let m: Vec<M> = reqwest::get(url).await.unwrap().json().await.unwrap();
        let cid = &m[0].condition_id;
        let holders = super::top_holders(cid).await.unwrap();
        assert_eq!(holders.len(), 2, "{holders:?}");
        assert!(holders.iter().all(|o| !o.holders.is_empty() && o.holders.len() <= 10));
        let trades = super::recent_trades(cid, 100, None, None, None, 1024).await.unwrap().rows;
        assert!(!trades.is_empty() && trades.len() <= 10);
        assert!(trades.iter().all(|t| t.usd() >= rust_decimal::Decimal::from(100)));
    }
}

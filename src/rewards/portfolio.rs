//! Read-only portfolio data from Polymarket's public Data API (v2): open
//! positions, marked portfolio value, and wallet activity (fills, rewards…).
//!
//! Public + unauthenticated, keyed by the Polymarket (proxy/deposit) wallet
//! address — so it needs nothing from the trading engine and changes nothing
//! about how it trades. A plain `reqwest` client, like `markets_browse`.

use std::collections::HashSet;
use std::sync::LazyLock;
use std::time::Duration;

use chrono::{DateTime, NaiveDate, Utc};
use eyre::Result;
use rust_decimal::Decimal;
use serde::Deserialize;

const DATA_API: &str = "https://data-api.polymarket.com/v2";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// Holds the build error text instead of panicking; each request reports it.
static HTTP: LazyLock<Result<reqwest::Client, String>> =
    LazyLock::new(|| reqwest::Client::builder().timeout(REQUEST_TIMEOUT).build().map_err(|e| e.to_string()));

fn http() -> Result<&'static reqwest::Client> {
    HTTP.as_ref().map_err(|e| eyre::eyre!("HTTP client unavailable: {e}"))
}

#[derive(Debug, Deserialize)]
struct Page<T> {
    #[serde(default = "Vec::new")]
    data: Vec<T>,
}

/// One open position (`GET /v2/positions?user=`).
#[derive(Debug, Clone, Deserialize)]
pub struct Position {
    #[serde(default)]
    pub condition_id: String,
    #[serde(default)]
    pub token_id: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub slug: String,
    #[serde(default)]
    pub event_slug: String,
    #[serde(default)]
    pub outcome: String,
    #[serde(default)]
    pub current_size: Decimal,
    #[serde(default)]
    pub avg_price: Decimal,
    #[serde(default)]
    pub current_price: Decimal,
    #[serde(default)]
    pub current_value: Decimal,
    #[serde(default)]
    pub unrealized_pnl: Decimal,
    #[serde(default)]
    pub total_pnl: Decimal,
    #[serde(default)]
    pub percent_pnl: Decimal,
    #[serde(default)]
    pub redeemable: bool,
    /// The row's own status: `OPEN`, `REDEEMABLE`…
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub event_title: String,
    /// What the wallet paid for the shares it holds; 0 when Polymarket
    /// doesn't know (shares from a split).
    #[serde(default)]
    pub total_cost_usdc: Decimal,
    #[serde(default)]
    pub end_date: Option<String>,
    /// 0 Yes, 1 No; 999 when Polymarket has no label for it.
    #[serde(default)]
    pub outcome_index: Option<u32>,
    /// The bucket within a multi-market event ("<20", "20-39"…); empty for a single market.
    #[serde(default)]
    pub group_item_title: String,
    #[serde(default)]
    pub negative_risk: bool,
    #[serde(default)]
    pub metadata: PositionMetadata,
}

/// Which V2 module a position belongs to (`metadata` on a position row).
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct PositionMetadata {
    /// "ctf", "binary", "neg_risk", "combo", "directional"…
    #[serde(default)]
    pub module: String,
    /// 0 legacy CTF, 1 binary, 2 neg_risk, 3 combo, 4 directional.
    #[serde(default)]
    pub module_id: Option<u8>,
}

/// One wallet activity entry (`GET /v2/activity?user=`): TRADE, REWARD,
/// REDEEM, MERGE, SPLIT, DEPOSIT…
#[derive(Debug, Clone, Deserialize)]
pub struct Activity {
    #[serde(default)]
    pub timestamp: i64,
    #[serde(default)]
    pub condition_id: String,
    #[serde(default, rename = "type")]
    pub kind: String,
    #[serde(default)]
    pub size: Decimal,
    #[serde(default)]
    pub usdc_size: Decimal,
    #[serde(default)]
    pub price: Decimal,
    #[serde(default)]
    pub side: String,
    #[serde(default)]
    pub outcome: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub slug: String,
    #[serde(default)]
    pub event_slug: String,
    #[serde(default)]
    pub transaction_hash: String,
}

/// A page with its pagination block (activity is cursor-paged).
#[derive(Debug, Deserialize)]
struct CursorPage<T> {
    #[serde(default = "Vec::new")]
    data: Vec<T>,
    #[serde(default)]
    pagination: Pagination,
}

#[derive(Debug, Default, Deserialize)]
struct Pagination {
    #[serde(default)]
    has_more: bool,
    #[serde(default)]
    next_cursor: Option<String>,
}

/// Rewards are one payout per day, so even years of history is a few hundred
/// rows — but never loop unboundedly on an upstream that misbehaves.
const REWARD_PAGE_LIMIT: u32 = 500;
const REWARD_MAX_PAGES: usize = 20;

/// Every liquidity-reward payout ever paid to `user` (newest first), from the
/// activity feed's `REWARD` entries. NB: the cursor query parameter is
/// `cursor` — the response field is `next_cursor`, but sending that name back
/// is silently ignored and returns page 1 again.
pub async fn reward_payouts(user: &str) -> Result<Vec<Activity>> {
    let mut all: Vec<Activity> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut cursor: Option<String> = None;
    let http = http()?;
    for _ in 0..REWARD_MAX_PAGES {
        let mut req = http.get(format!("{DATA_API}/activity")).query(&[
            ("user", user),
            ("type", "REWARD"),
            ("limit", &REWARD_PAGE_LIMIT.to_string()),
        ]);
        if let Some(c) = &cursor {
            req = req.query(&[("cursor", c)]);
        }
        let page = req.send().await?.error_for_status()?.json::<CursorPage<Activity>>().await?;
        // Stop if a page adds nothing new (cursor ignored / upstream looping).
        let mut fresh = 0;
        for a in page.data {
            if a.kind == "REWARD" && seen.insert(format!("{}:{}", a.transaction_hash, a.timestamp)) {
                all.push(a);
                fresh += 1;
            }
        }
        match page.pagination.next_cursor {
            Some(c) if page.pagination.has_more && fresh > 0 => cursor = Some(c),
            _ => break,
        }
    }
    Ok(all)
}

/// One day's liquidity rewards as paid out.
#[derive(Debug, Clone, PartialEq)]
pub struct DailyPayout {
    /// The UTC day the rewards were earned.
    pub earned_day: NaiveDate,
    /// When the (first) payout for that day landed.
    pub paid_at: DateTime<Utc>,
    pub amount: Decimal,
}

/// Group payouts by day, newest first. Polymarket pays each UTC day's rewards
/// shortly after the following midnight UTC, so a payout dated D is for D − 1.
pub fn daily_payouts(payouts: &[Activity]) -> Vec<DailyPayout> {
    let mut days: Vec<DailyPayout> = Vec::new();
    for a in payouts {
        let Some(paid_at) = DateTime::<Utc>::from_timestamp(a.timestamp, 0) else { continue };
        let Some(earned_day) = paid_at.date_naive().pred_opt() else { continue };
        match days.iter_mut().find(|d| d.earned_day == earned_day) {
            Some(d) => {
                d.amount += a.usdc_size;
                d.paid_at = d.paid_at.min(paid_at);
            }
            None => days.push(DailyPayout { earned_day, paid_at, amount: a.usdc_size }),
        }
    }
    days.sort_by_key(|d| std::cmp::Reverse(d.earned_day));
    days
}

#[derive(Debug, Deserialize)]
struct ValueResp {
    data: ValueData,
}
#[derive(Debug, Deserialize)]
struct ValueData {
    #[serde(default)]
    value: Decimal,
}

/// Open positions for `user`, largest current value first (up to `limit`).
pub async fn positions(user: &str, limit: u32) -> Result<Vec<Position>> {
    let resp = http()?
        .get(format!("{DATA_API}/positions"))
        .query(&[("user", user), ("limit", &limit.to_string())])
        .send()
        .await?
        .error_for_status()?;
    let mut rows = resp.json::<Page<Position>>().await?.data;
    rows.retain(|p| p.current_size > Decimal::ZERO);
    rows.sort_by_key(|p| std::cmp::Reverse(p.current_value));
    Ok(rows)
}

/// Resolved positions are one row per outcome token held, so even a busy wallet has a few hundred. Bounded so an
/// upstream that keeps saying `has_more` can't loop forever.
const REDEEMABLE_PAGE_LIMIT: u32 = 100;
const REDEEMABLE_MAX_PAGES: usize = 20;

/// Every position of `user` the Data API lists as `REDEEMABLE` (resolved, not yet closed out), all pages, rows of any
/// size. The cursor goes back with the same `user` and `status`: a bare `?cursor=` is refused.
pub async fn redeemable_positions(user: &str) -> Result<Vec<Position>> {
    let http = http()?;
    collect_redeemable_pages(|cursor| async move {
        let mut req = http.get(format!("{DATA_API}/positions")).query(&[
            ("user", user),
            ("status", "REDEEMABLE"),
            ("limit", &REDEEMABLE_PAGE_LIMIT.to_string()),
        ]);
        if let Some(c) = &cursor {
            req = req.query(&[("cursor", c)]);
        }
        let body = req.send().await?.error_for_status()?.bytes().await?;
        parse_redeemable_page(&body)
    })
    .await
}

/// Follows the pages `fetch` returns (it gets the cursor, `None` for the first page) until the last one. A listing
/// that stops advancing or runs past the page cap is an error, never a partial list.
async fn collect_redeemable_pages<F, Fut>(mut fetch: F) -> Result<Vec<Position>>
where
    F: FnMut(Option<String>) -> Fut,
    Fut: std::future::Future<Output = Result<CursorPage<Position>>>,
{
    let mut all: Vec<Position> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut cursor: Option<String> = None;
    for _ in 0..REDEEMABLE_MAX_PAGES {
        let page = fetch(cursor.take()).await?;
        let has_more = page.pagination.has_more;
        match absorb_positions_page(&mut all, &mut seen, page) {
            Some(next) => cursor = Some(next),
            // More pages promised, but this one added nothing (cursor ignored, or upstream looping).
            None if has_more => {
                return Err(eyre::eyre!("Polymarket's position listing stopped advancing; try again in a minute."))
            }
            None => return Ok(all),
        }
    }
    // A partial list would refuse the rest of the selection as already closed.
    Err(eyre::eyre!(
        "Too many resolved positions to list (more than {} pages of {REDEEMABLE_PAGE_LIMIT}). Close some out on \
         polymarket.com, then try again.",
        REDEEMABLE_MAX_PAGES
    ))
}

/// One `/positions` page with its paging block required, unlike [`CursorPage`]'s defaults.
#[derive(Debug, Deserialize)]
struct StrictPositionsPage {
    data: Vec<Position>,
    pagination: StrictPagination,
}

#[derive(Debug, Deserialize)]
struct StrictPagination {
    has_more: bool,
    next_cursor: Option<String>,
}

/// A redeemable listing must be complete, so a body without the page envelope is an error, not an empty page.
fn parse_redeemable_page(body: &[u8]) -> Result<CursorPage<Position>> {
    let StrictPositionsPage { data, pagination: StrictPagination { has_more, next_cursor } } =
        serde_json::from_slice(body)?;
    if has_more && next_cursor.is_none() {
        return Err(eyre::eyre!("the Data API says there are more resolved positions but gives no cursor"));
    }
    Ok(CursorPage { data, pagination: Pagination { has_more, next_cursor } })
}

/// Adds the rows of `page` not seen before (by token id). Returns the cursor of the next page, or `None` when paging
/// should stop: no more pages, no cursor, or a page that added nothing new (cursor ignored, or upstream looping).
fn absorb_positions_page(
    all: &mut Vec<Position>,
    seen: &mut HashSet<String>,
    page: CursorPage<Position>,
) -> Option<String> {
    let before = all.len();
    for p in page.data {
        if seen.insert(p.token_id.clone()) {
            all.push(p);
        }
    }
    match page.pagination.next_cursor {
        Some(next) if page.pagination.has_more && all.len() > before => Some(next),
        _ => None,
    }
}

/// Marked value of all open positions, in USDC.
pub async fn value(user: &str) -> Result<Decimal> {
    let resp = http()?.get(format!("{DATA_API}/value")).query(&[("user", user)]).send().await?.error_for_status()?;
    Ok(resp.json::<ValueResp>().await?.data.value)
}

/// Most recent wallet activity (newest first), up to `limit` entries.
pub async fn activity(user: &str, limit: u32) -> Result<Vec<Activity>> {
    let resp = http()?
        .get(format!("{DATA_API}/activity"))
        .query(&[("user", user), ("limit", &limit.to_string())])
        .send()
        .await?
        .error_for_status()?;
    Ok(resp.json::<Page<Activity>>().await?.data)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_live_v2_shapes() {
        // Trimmed from real responses (Oct 2026).
        let pos = r#"{"data":[{"proxy_wallet":"0x1","token_id":"333","condition_id":"0xb1",
            "current_size":2808.09,"avg_price":0.43,"current_price":0.435,"current_value":1221.5191,
            "unrealized_pnl":14.0404,"total_pnl":14.0404,"percent_pnl":1.1627,"status":"OPEN",
            "redeemable":false,"title":"Penn State vs. Northwestern","slug":"cfb","outcome":"Northwestern",
            "end_date":"2026-10-03"}],"pagination":{"limit":1,"has_more":false,"next_cursor":null}}"#;
        let p: Page<Position> = serde_json::from_str(pos).unwrap();
        assert_eq!(p.data[0].current_value.to_string(), "1221.5191");
        assert_eq!(p.data[0].outcome, "Northwestern");

        let act = r#"{"data":[{"timestamp":1790919881,"condition_id":"0x45","type":"TRADE",
            "size":10.5,"usdc_size":4.2,"price":0.4,"side":"BUY","outcome":"Yes","title":"T",
            "slug":"s","transaction_hash":"0xab"}],"pagination":{}}"#;
        let a: Page<Activity> = serde_json::from_str(act).unwrap();
        assert_eq!(a.data[0].kind, "TRADE");
        assert_eq!(a.data[0].side, "BUY");

        let page: CursorPage<Activity> = serde_json::from_str(
            r#"{"data":[{"timestamp":10,"type":"REWARD","usdc_size":1.5,"transaction_hash":"0xa"},
                        {"timestamp":20,"type":"REWARD","usdc_size":2.25,"transaction_hash":"0xb"}],
                "pagination":{"has_more":true,"next_cursor":"abc"}}"#,
        )
        .unwrap();
        assert!(page.pagination.has_more);
        assert_eq!(page.pagination.next_cursor.as_deref(), Some("abc"));
        let total: Decimal = page.data.iter().map(|a| a.usdc_size).sum();
        assert_eq!(total.to_string(), "3.75");

        let v: ValueResp = serde_json::from_str(r#"{"data":{"proxy_wallet":"0x1","value":2481.2971}}"#).unwrap();
        assert_eq!(v.data.value.to_string(), "2481.2971");
    }

    fn payout(ts: i64, usd: &str) -> Activity {
        serde_json::from_value(serde_json::json!({ "timestamp": ts, "type": "REWARD", "usdc_size": usd })).unwrap()
    }

    #[test]
    fn parses_a_resolved_v2_position() {
        // Trimmed from a real `/v2/positions` row (Dec 2026): a lost leg from a split.
        let pos = r#"{"data":[{"token_id":"135","condition_id":"0x02","current_size":10.0,"avg_price":0.0,
            "total_cost_usdc":0.0,"current_value":0.0,"status":"REDEEMABLE","redeemable":true,
            "title":"Will Elon Musk post 0-19 tweets from December 8 to December 15, 2026?",
            "event_slug":"elon-musk-of-tweets-december-8-december-15-2026",
            "event_title":"Elon Musk # tweets December 8 - December 15, 2026?","outcome":"Yes"}]}"#;
        let p: Page<Position> = serde_json::from_str(pos).unwrap();
        assert_eq!(p.data[0].status, "REDEEMABLE");
        assert_eq!(p.data[0].event_title, "Elon Musk # tweets December 8 - December 15, 2026?");
        assert_eq!(p.data[0].total_cost_usdc, Decimal::ZERO);
        let cost: Page<Position> = serde_json::from_str(r#"{"data":[{"total_cost_usdc":12.345}]}"#).unwrap();
        assert_eq!(cost.data[0].total_cost_usdc.to_string(), "12.345");
    }

    /// The "<20" row of the test wallet's resolved Elon Musk event (Dec 2026), trimmed.
    const REDEEMABLE_ROW: &str = r#"{"proxy_wallet":"0x3393b07edc7ba5180db56eb0c64f8eb3ed018537",
        "token_id":"1354238843633885667946301270183060488702138738987191808289943543684087676928",
        "condition_id":"0x02fe78d67baa3ba0288f333ab8e0efaba6001e00000000000000000000000000",
        "current_size":10.0,"avg_price":0.0,"total_cost_usdc":0.0,"current_price":0.0,"current_value":0.0,
        "status":"REDEEMABLE","redeemable":true,"mergeable":false,"negative_risk":true,
        "metadata":{"module":"neg_risk","module_id":2},"archived":false,
        "title":"Will Elon Musk post 0-19 tweets from December 8 to December 15, 2026?",
        "slug":"elon-musk-of-tweets-december-8-december-15-2026-0-19",
        "event_slug":"elon-musk-of-tweets-december-8-december-15-2026",
        "event_title":"Elon Musk # tweets December 8 - December 15, 2026?","group_item_title":"<20",
        "outcome":"Yes","outcome_index":0,"opposite_outcome":"No",
        "opposite_token_id":"1354238843633885667946301270183060488702138738987191808289943543684087676929",
        "end_date":"2026-12-15"}"#;

    #[test]
    fn parses_a_redeemable_v2_row_with_its_module() {
        let p: Position = serde_json::from_str(REDEEMABLE_ROW).unwrap();
        assert_eq!(p.token_id, "1354238843633885667946301270183060488702138738987191808289943543684087676928");
        assert_eq!(p.outcome_index, Some(0));
        assert_eq!(p.group_item_title, "<20");
        assert!(p.negative_risk);
        assert_eq!(p.metadata, PositionMetadata { module: "neg_risk".into(), module_id: Some(2) });

        // An older row without the new fields still parses, with nothing made up.
        let bare: Position = serde_json::from_str(r#"{"token_id":"1"}"#).unwrap();
        assert_eq!(bare.outcome_index, None);
        assert_eq!(bare.metadata, PositionMetadata::default());
        assert!(!bare.negative_risk);
        let unlabeled: Position = serde_json::from_str(r#"{"outcome_index":999}"#).unwrap();
        assert_eq!(unlabeled.outcome_index, Some(999));
    }

    fn positions_page(tokens: &[&str], has_more: bool, next: Option<&str>) -> CursorPage<Position> {
        let data: Vec<_> = tokens.iter().map(|t| serde_json::json!({ "token_id": t })).collect();
        serde_json::from_value(serde_json::json!({
            "data": data, "pagination": { "has_more": has_more, "next_cursor": next }
        }))
        .unwrap()
    }

    #[test]
    fn redeemable_paging_follows_the_cursor_and_stops() {
        let mut all = Vec::new();
        let mut seen = HashSet::new();
        let real: CursorPage<Position> = serde_json::from_str(&format!(
            r#"{{"data":[{REDEEMABLE_ROW}],"pagination":{{"limit":1,"has_more":true,"next_cursor":"Mg=="}}}}"#
        ))
        .unwrap();
        assert_eq!(absorb_positions_page(&mut all, &mut seen, real).as_deref(), Some("Mg=="));
        assert_eq!(
            absorb_positions_page(&mut all, &mut seen, positions_page(&["2", "3"], true, Some("Mw=="))).as_deref(),
            Some("Mw==")
        );
        // A page that repeats what we have (cursor ignored) stops, even though it says there is more.
        assert_eq!(absorb_positions_page(&mut all, &mut seen, positions_page(&["2", "3"], true, Some("Mw=="))), None);
        assert_eq!(all.len(), 3);

        // The last page: rows kept, no further request.
        assert_eq!(absorb_positions_page(&mut all, &mut seen, positions_page(&["4"], false, Some("NA=="))), None);
        // has_more without a cursor: nothing to follow.
        assert_eq!(absorb_positions_page(&mut all, &mut seen, positions_page(&["5"], true, None)), None);
        let tokens: Vec<&str> = all.iter().map(|p| p.token_id.as_str()).collect();
        assert_eq!(tokens[1..], ["2", "3", "4", "5"]);

        // An empty first page.
        let mut none = Vec::new();
        assert_eq!(absorb_positions_page(&mut none, &mut HashSet::new(), positions_page(&[], false, None)), None);
        assert!(none.is_empty());
    }

    #[test]
    fn a_redeemable_page_without_its_envelope_is_an_error() {
        for body in [
            "{}",
            r#"{"error":"internal error"}"#,
            r#"{"data":[]}"#,
            r#"{"data":null,"pagination":{"has_more":false}}"#,
            r#"{"data":[],"pagination":{}}"#,
            r#"{"pagination":{"has_more":false}}"#,
            // More pages, but no way to ask for them.
            r#"{"data":[],"pagination":{"has_more":true}}"#,
            r#"{"data":[],"pagination":{"has_more":true,"next_cursor":null}}"#,
            "not json",
        ] {
            assert!(parse_redeemable_page(body.as_bytes()).is_err(), "{body}");
        }

        let last = parse_redeemable_page(br#"{"data":[],"pagination":{"has_more":false}}"#).unwrap();
        assert!(last.data.is_empty());
        assert!(!last.pagination.has_more);
        let real =
            format!(r#"{{"data":[{REDEEMABLE_ROW}],"pagination":{{"limit":1,"has_more":true,"next_cursor":"Mg=="}}}}"#);
        let page = parse_redeemable_page(real.as_bytes()).unwrap();
        assert_eq!(page.data.len(), 1);
        assert_eq!(page.pagination.next_cursor.as_deref(), Some("Mg=="));
    }

    #[tokio::test]
    async fn redeemable_listing_is_complete_or_an_error() {
        // Two pages, the cursor sent back.
        let mut asked: Vec<Option<String>> = Vec::new();
        let rows = collect_redeemable_pages(|cursor| {
            asked.push(cursor.clone());
            let page = match cursor.as_deref() {
                None => positions_page(&["1", "2"], true, Some("c1")),
                _ => positions_page(&["3"], false, None),
            };
            async move { Ok(page) }
        })
        .await
        .unwrap();
        assert_eq!(rows.iter().map(|p| p.token_id.as_str()).collect::<Vec<_>>(), ["1", "2", "3"]);
        assert_eq!(asked, [None, Some("c1".to_string())]);

        // A failing second page fails the listing: no partial list.
        let failed = collect_redeemable_pages(|cursor| async move {
            match cursor {
                None => Ok(positions_page(&["1"], true, Some("c1"))),
                Some(_) => Err(eyre::eyre!("502 Bad Gateway")),
            }
        })
        .await;
        assert!(failed.is_err());

        // Still more pages after the cap: an error the owner sees, not the first 2000 rows.
        let mut pages = 0u32;
        let endless = collect_redeemable_pages(|_| {
            pages += 1;
            let token = pages.to_string();
            async move { Ok(positions_page(&[token.as_str()], true, Some("next"))) }
        })
        .await;
        assert_eq!(pages, 20);
        let err = endless.unwrap_err().to_string();
        assert!(err.contains("Too many resolved positions"), "{err}");
    }

    #[tokio::test]
    async fn a_listing_that_stops_advancing_is_an_error() {
        // The second page repeats the first (cursor ignored) but still says there is more.
        let repeated = collect_redeemable_pages(|cursor| async move {
            Ok(match cursor {
                None => positions_page(&["1", "2"], true, Some("c1")),
                Some(_) => positions_page(&["1", "2"], true, Some("c2")),
            })
        })
        .await;
        let err = repeated.unwrap_err().to_string();
        assert!(err.contains("stopped advancing"), "{err}");

        // An empty page that says there is more.
        let empty = collect_redeemable_pages(|_| async { Ok(positions_page(&[], true, Some("c1"))) }).await;
        assert!(empty.is_err());

        // A repeated row on the last page is fine: the listing ended.
        let done = collect_redeemable_pages(|cursor| async move {
            Ok(match cursor {
                None => positions_page(&["1"], true, Some("c1")),
                Some(_) => positions_page(&["1"], false, None),
            })
        })
        .await
        .unwrap();
        assert_eq!(done.len(), 1);
    }

    #[test]
    fn payouts_group_by_the_day_they_were_earned() {
        // 2026-10-29 00:00:10 UTC, 2026-10-28 00:05:14 and 03:00:00 UTC (two payouts, one day).
        let days =
            daily_payouts(&[payout(1793232010, "39.2737"), payout(1793145914, "1.5"), payout(1793156400, "0.5")]);
        let d = |s: &str| NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap();
        assert_eq!(days.len(), 2);
        assert_eq!((days[0].earned_day, days[0].amount.to_string()), (d("2026-10-28"), "39.2737".into()));
        assert_eq!((days[1].earned_day, days[1].amount.to_string()), (d("2026-10-27"), "2.0".into()));
        assert_eq!(days[1].paid_at.timestamp(), 1793145914);
        assert!(daily_payouts(&[]).is_empty());
    }
}

#[cfg(test)]
mod live {
    /// Against the live Data API (`cargo test -- --ignored`): an active LP
    /// wallet has one payout per earned day, paid just after midnight UTC.
    #[tokio::test]
    #[ignore = "network"]
    async fn real_payouts_are_one_per_day() {
        let raw = super::reward_payouts("0x9d84ce0306f8551e02efef1680475fc0f1dc1344").await.unwrap();
        let days = super::daily_payouts(&raw);
        assert!(days.len() > 30, "{} days", days.len());
        for d in days.iter().take(30) {
            assert_eq!(d.paid_at.date_naive().pred_opt(), Some(d.earned_day));
        }
        println!("raw {} -> {} days; newest {:?}", raw.len(), days.len(), days.first());
    }
}

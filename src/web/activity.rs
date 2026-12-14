//! Activity feed: the dashboard's event log. Reads history from `alerts.json`;
//! new events arrive live over `/events` (see `events.rs`).

use std::collections::HashMap;

use askama::Template;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{Html, IntoResponse, Response};
use axum::Form;
use chrono::{DateTime, Utc};
use rust_decimal::Decimal;
use serde::Deserialize;
use tower_sessions::Session;

use crate::engine::placer::readable_error;
use crate::rewards::gamma_resolve;
use crate::storage::{read_recent_alerts, read_recent_alerts_with_rotated};
use crate::types::{Alert, AlertKind, AlertLevel, Attention, MarketConfig};

use super::auth::verify_csrf;
use super::dashboard::cents;
use super::shell::{render, shell, Shell};
use super::state::{BellView, WebState};

/// How many alerts the Activity page loads at a time: on open, and on each
/// Load older.
const FEED_LIMIT: usize = 300;
/// How many rows each list in the bell's popover shows; the bell keeps as
/// many alerts that need the owner.
pub(super) const WINDOW_LIMIT: usize = 100;

pub(super) fn level_str(level: &AlertLevel) -> &'static str {
    match level {
        AlertLevel::Info => "info",
        AlertLevel::Warn => "warn",
        AlertLevel::Error => "error",
    }
}

/// A coarse category from the message's first line (its title), for a
/// scannable tag + filtering. Only the text before the first " · " is read:
/// that part is ours and stable, and what follows is a market's name, which
/// may hold any word.
pub(super) fn category_for(msg: &str) -> &'static str {
    let first = msg.lines().next().unwrap_or("");
    let m = first.split_once(" · ").map_or(first, |(title, _)| title).to_lowercase();
    // Connection first: "WS disconnected — cancelling 3 open orders" is about
    // the connection, not an individual order.
    if m.starts_with("ws ") || m.contains("disconnect") || m.contains("price feed") || m.contains("heartbeat") {
        "connection"
    } else if m.starts_with("hourly summary") {
        "engine"
    } else if m.contains("order") || m.contains("fill") {
        "order"
    } else if m.contains("wallet") || m.contains("auth") {
        "wallet"
    } else if m.contains("pause") || m.contains("expire") || m.contains("market") || m.contains("volatil") {
        "market"
    } else if m.contains("bot ")
        || m.contains("started")
        || m.contains("shutting")
        || m.contains("engine")
        || m.contains("summary")
    {
        "engine"
    } else {
        "event"
    }
}

/// The category of `alert`: from its kind, or, for a line written before
/// alerts had one (`Other`), from its text ([`category_for`]).
pub(super) fn category(alert: &Alert) -> &'static str {
    match alert.kind {
        AlertKind::Fill | AlertKind::OrderPlaced | AlertKind::OrderCancelled | AlertKind::Rejected => "order",
        AlertKind::Paused | AlertKind::Expired => "market",
        AlertKind::Connection => "connection",
        AlertKind::Engine | AlertKind::Summary => "engine",
        AlertKind::Other => category_for(&alert.message),
    }
}

/// JSON payload for one live alert (`/events` → `alert`).
/// An alert about no market has no "market" key, as on disk; likewise
/// "outcome", and "price" (in cents, as a row's `data-price`).
pub(super) fn alert_payload(alert: &Alert) -> serde_json::Value {
    let mut payload = serde_json::json!({
        "level": level_str(&alert.level),
        "attention": alert.attention(),
        "category": category(alert),
        "message": alert.message,
        "ts": alert.ts.to_rfc3339(),
        "kind": alert.kind,
    });
    if let Some(market) = &alert.market {
        payload["market"] = serde_json::Value::String(market.clone());
    }
    if let Some(outcome) = &alert.outcome {
        payload["outcome"] = serde_json::Value::String(outcome.clone());
    }
    if let Some(price) = price_cents(alert) {
        payload["price"] = serde_json::Value::String(price);
    }
    payload
}

/// The alert's price in cents, as a row's `data-price` and the live payload
/// carry it. `None` without one, or for one too large to show (a hand-edited
/// line): the fold then shows the count without it.
fn price_cents(alert: &Alert) -> Option<String> {
    alert.price.filter(|p| p.checked_mul(Decimal::ONE_HUNDRED).is_some()).map(cents)
}

/// [`alert_payload`] with the link to its market's page ("href") when it
/// has one, as its row has. Read now, so a market tracked since the page
/// loaded links too; an alert about no market reads nothing.
pub(super) async fn live_payload(alert: &Alert, state: &WebState) -> serde_json::Value {
    let mut payload = alert_payload(alert);
    let href = match alert.market.as_deref() {
        Some(market) => {
            let s = state.engine.read().await;
            s.configs.iter().filter(|c| c.condition_id.eq_ignore_ascii_case(market)).find_map(linkable_slug)
        }
        None => None,
    };
    if let Some(slug) = href {
        payload["href"] = serde_json::Value::String(market_view(&slug));
    }
    payload
}

/// The slug of a leg's stored link, when the market view would open it: no
/// link beats a dead one.
fn linkable_slug(leg: &MarketConfig) -> Option<String> {
    let slug = leg.slug();
    gamma_resolve::valid_slug(&slug).then_some(slug)
}

/// The market view of a slug [`linkable_slug`] passed.
fn market_view(slug: &str) -> String {
    // A valid slug is only letters, digits, '-' and '_': nothing to escape.
    format!("/markets/view?slug={slug}")
}

/// Where alert rows link: each market the bot tracks, by condition id
/// (lowercase, as alerts store it), to its slug, read from its legs' stored
/// links as the Farms table reads them ([`linkable_slug`]). A market it no
/// longer tracks has no slug (an alert stores only the condition id). Built
/// once per page render.
struct MarketLinks(HashMap<String, String>);

impl MarketLinks {
    async fn of(state: &WebState) -> Self {
        let s = state.engine.read().await;
        let mut slugs = HashMap::new();
        for leg in &s.configs {
            if let Some(slug) = linkable_slug(leg) {
                // The first leg's, as `live_payload` finds it.
                slugs.entry(leg.condition_id.to_ascii_lowercase()).or_insert(slug);
            }
        }
        Self(slugs)
    }

    /// The market view of `market`, when the bot tracks it.
    fn href(&self, market: Option<&str>) -> Option<String> {
        market.and_then(|m| self.0.get(m)).map(|slug| market_view(slug))
    }

    /// Link every row in `groups` that is about a market the bot tracks.
    fn apply(&self, groups: &mut [DayGroup]) {
        for view in groups.iter_mut().flat_map(|g| g.items.iter_mut()) {
            view.href = self.href(view.market.as_deref());
        }
    }
}

/// Whether `alert` asks something of the owner (action or heads_up): what the
/// bell counts and its Needs you list shows.
pub(super) fn needs_owner(alert: &Alert) -> bool {
    matches!(alert.attention(), Attention::Action | Attention::HeadsUp)
}

/// JSON payload for the bell's state (`/events` → `bell`).
pub(super) fn bell_payload(view: &BellView) -> serde_json::Value {
    serde_json::json!({ "seen": view.seen.map(|s| s.to_rfc3339()), "count": view.count })
}

/// Day bucket label for a timestamp, relative to now (UTC).
fn day_label(ts: &chrono::DateTime<chrono::Utc>) -> String {
    let today = chrono::Utc::now().date_naive();
    let d = ts.date_naive();
    if d == today {
        "Today".to_string()
    } else if d == today.pred_opt().unwrap_or(today) {
        "Yesterday".to_string()
    } else {
        d.format("%b %-d, %Y").to_string()
    }
}

pub struct AlertView {
    pub time_hms: String, // "14:32:05" UTC, if JS is off
    pub ts_iso: String,   // rfc3339 for the client's local or relative time + hover title
    pub level: &'static str,
    /// Drives the row's colour and icon ([`Attention`]).
    pub attention: Attention,
    pub category: &'static str,
    pub title: String,
    pub body: String,
    /// The fold reads these from the row (`data-kind`, `data-market`,
    /// `data-outcome`, `data-price`); the price is in cents.
    pub kind: AlertKind,
    pub market: Option<String>,
    pub outcome: Option<String>,
    pub price: Option<String>,
    /// The market's page, when the market view can open it ([`MarketLinks`]).
    pub href: Option<String>,
}

pub struct DayGroup {
    pub label: String,
    pub items: Vec<AlertView>,
}

/// What comes right before Polymarket's error in a placement alert, as the
/// engine wrote it before it said that error plainly.
const RAW_ERROR_TAILS: [&str; 3] = ["Order placement failed: ", "Polymarket said: ", "Last reason: "];
/// The guidance a pause reason ends with, after its error.
const FIX_LEG: &str = "\nFix the leg (Edit) and Resume.";

/// A saved alert with a raw placement error (after one of
/// [`RAW_ERROR_TAILS`], up to the end or to [`FIX_LEG`]) shows what
/// Polymarket said instead: the whole error, however many lines it spans.
/// Any other alert is shown as written.
fn readable_message(message: &str) -> String {
    RAW_ERROR_TAILS
        .iter()
        .find_map(|tail| {
            message.split_once(tail).map(|(before, rest)| {
                let (error, after) = rest.strip_suffix(FIX_LEG).map_or((rest, ""), |error| (error, FIX_LEG));
                format!("{before}{tail}{}{after}", readable_error(error))
            })
        })
        .unwrap_or_else(|| message.to_string())
}

pub(super) fn alert_view(a: Alert) -> AlertView {
    let message = readable_message(&a.message);
    let mut lines = message.splitn(2, '\n');
    let title = lines.next().unwrap_or("").to_string();
    let body = lines.next().unwrap_or("").to_string();
    AlertView {
        time_hms: a.ts.format("%H:%M:%S").to_string(),
        ts_iso: a.ts.to_rfc3339(),
        level: level_str(&a.level),
        attention: a.attention(),
        category: category(&a),
        title,
        body,
        kind: a.kind,
        price: price_cents(&a),
        market: a.market,
        outcome: a.outcome,
        href: None,
    }
}

fn group_by_day(alerts: Vec<Alert>) -> Vec<DayGroup> {
    let mut groups: Vec<DayGroup> = Vec::new();
    for a in alerts {
        let label = day_label(&a.ts);
        let view = alert_view(a);
        match groups.last_mut() {
            Some(g) if g.label == label => g.items.push(view),
            _ => groups.push(DayGroup { label, items: vec![view] }),
        }
    }
    groups
}

/// The `n` most recent alerts as flat views (Overview's "recent alerts").
pub(super) async fn recent_views(state: &WebState, n: usize) -> Vec<AlertView> {
    let links = MarketLinks::of(state).await;
    let mut views: Vec<AlertView> = read_recent_alerts(&state.alerts_file, n).into_iter().map(alert_view).collect();
    for view in &mut views {
        view.href = links.href(view.market.as_deref());
    }
    views
}

/// Rows grouped by day, each linked to its market where it can be.
async fn linked_groups(state: &WebState, alerts: Vec<Alert>) -> Vec<DayGroup> {
    let mut groups = group_by_day(alerts);
    MarketLinks::of(state).await.apply(&mut groups);
    groups
}

/// The line under the Activity page's last row: how much it shows, and the
/// cursor of the next page when the log holds older alerts.
pub struct MoreView {
    /// The oldest shown alert's time (rfc3339): Load older asks for alerts
    /// before it. `None` when there is nothing older.
    pub before: Option<String>,
    pub note: String,
    /// An empty first page: the line waits for the first row (app.js).
    pub hidden: bool,
}

/// How many alerts past a page's first [`FEED_LIMIT`] are read to find the
/// ones as new as its oldest ([`cut_page`]).
const EDGE_LOOKAHEAD: usize = 32;
/// How many alerts [`read_page`] reads by position for one page.
const PAGE_READ: usize = FEED_LIMIT + EDGE_LOOKAHEAD + 1;

/// One page of the Activity log, newest first, and whether older alerts
/// remain: from the log and then the rotated log, those strictly before
/// `before` (all, when `None`), cut by [`cut_page`].
async fn read_page(
    state: &WebState,
    before: Option<DateTime<Utc>>,
) -> Result<(Vec<Alert>, bool), tokio::task::JoinError> {
    let file = state.alerts_file.clone();
    let read = move || read_recent_alerts_with_rotated(&file, PAGE_READ, |a| before.is_none_or(|b| a.ts < b));
    Ok(cut_page(tokio::task::spawn_blocking(read).await?))
}

/// A page from `read` (alerts by position in the log, newest first, up to
/// [`PAGE_READ`]): its first [`FEED_LIMIT`], plus every later one not older
/// than the oldest of those, sorted newest first by time; and whether older
/// alerts remain. Every alert left for a later page is then strictly older
/// than every alert shown, so the next page (strictly before the oldest
/// shown) neither repeats nor skips one: alerts stamped alike, or written in
/// the other order than stamped (`Alert::new` stamps before the alerter's
/// write lock), stay whole. The bound: an alert written more than
/// [`EDGE_LOOKAHEAD`] places after its time is skipped when its time is not
/// older than a page's oldest (equal or newer). Nor is it only that one: a
/// page's edge is the oldest time among its first [`FEED_LIMIT`], so alerts
/// stamped out of step with the file over a longer stretch (the clock set
/// back while the bot ran) leave every alert further down the file whose
/// time is at or above that edge out of Load older's reach. They stay in
/// the log.
fn cut_page(mut read: Vec<Alert>) -> (Vec<Alert>, bool) {
    let full = read.len() >= PAGE_READ;
    let Some(edge) = read.iter().take(FEED_LIMIT).map(|a| a.ts).min() else {
        return (read, false);
    };
    let rest = read.split_off(read.len().min(FEED_LIMIT));
    let (late, older): (Vec<Alert>, Vec<Alert>) = rest.into_iter().partition(|a| a.ts >= edge);
    read.extend(late);
    read.sort_by_key(|a| std::cmp::Reverse(a.ts));
    (read, full || !older.is_empty())
}

/// The answer when the log's reader died ([`read_page`]).
fn log_unreadable(e: &tokio::task::JoinError) -> Response {
    tracing::warn!("activity: couldn't read the alert log: {e}");
    (StatusCode::INTERNAL_SERVER_ERROR, "Couldn't read the alert log.").into_response()
}

/// What the line under a page of `alerts` says (`first`: the page's own
/// rows; else an older page appended to them). The browser rewrites the
/// count to cover every row it shows.
fn more_view(alerts: &[Alert], more: bool, first: bool) -> MoreView {
    let before = alerts.iter().map(|a| a.ts).min().filter(|_| more).map(|ts| ts.to_rfc3339());
    let note = match (more, first) {
        (true, true) => format!("Showing the newest {}.", alerts.len()),
        (true, false) => format!("Loaded {} older.", alerts.len()),
        (false, true) => format!("Showing all {}. Nothing older in the log.", alerts.len()),
        (false, false) => "Nothing older in the log.".to_string(),
    };
    MoreView { before, note, hidden: first && alerts.is_empty() }
}

#[derive(Template)]
#[template(path = "activity.html")]
struct ActivityTemplate {
    shell: Shell,
    groups: Vec<DayGroup>,
    has_any: bool,
    /// Rows that need the owner only (the bell's Needs you list): its own
    /// empty text. Never on the Activity page.
    needs_only: bool,
    more: MoreView,
}

/// Just the feed rows — for the bell's popover.
#[derive(Template)]
#[template(path = "_activity_feed.html")]
struct ActivityFeedTemplate {
    groups: Vec<DayGroup>,
    has_any: bool,
    needs_only: bool,
}

/// A page of older rows for the Activity page, and its new last line.
#[derive(Template)]
#[template(path = "_activity_older.html")]
struct ActivityOlderTemplate {
    groups: Vec<DayGroup>,
    has_any: bool,
    needs_only: bool,
    more: MoreView,
}

/// Which rows `/activity/recent` lists.
#[derive(Deserialize, Default, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum RecentList {
    /// The newest alerts, whatever they are.
    #[default]
    All,
    /// The alerts that need the owner (action and heads_up) the bell keeps
    /// and counts.
    Needs,
}

#[derive(Deserialize)]
pub struct RecentQuery {
    #[serde(default)]
    only: RecentList,
}

/// GET /activity/recent — rows for the bell's popover (`?only=needs` for its
/// Needs you list), and the log a tab reads back on its return. Live events
/// are then pushed over `/events`.
pub async fn recent(State(state): State<WebState>, Query(q): Query<RecentQuery>) -> Html<String> {
    let alerts = match q.only {
        RecentList::All => read_recent_alerts(&state.alerts_file, WINDOW_LIMIT),
        RecentList::Needs => state.bell.needs(),
    };
    let groups = linked_groups(&state, alerts).await;
    render(&ActivityFeedTemplate { has_any: !groups.is_empty(), groups, needs_only: q.only == RecentList::Needs })
}

/// GET /activity — the event-log timeline: its newest [`FEED_LIMIT`] alerts,
/// and Load older for the rest.
pub async fn page(State(state): State<WebState>, session: Session) -> Response {
    let (alerts, more) = match read_page(&state, None).await {
        Ok(page) => page,
        Err(e) => return log_unreadable(&e),
    };
    let more = more_view(&alerts, more, true);
    let groups = linked_groups(&state, alerts).await;
    render(&ActivityTemplate {
        shell: shell(&session, "activity").await,
        has_any: !groups.is_empty(),
        groups,
        needs_only: false,
        more,
    })
    .into_response()
}

#[derive(Deserialize)]
pub struct OlderQuery {
    /// Missing reads as empty, so it is refused like a bad one.
    #[serde(default)]
    before: String,
}

/// GET /activity/older?before=<rfc3339> — the next [`FEED_LIMIT`] alerts
/// older than `before`, for the Activity page's Load older, with the line to
/// show under them.
pub async fn older(State(state): State<WebState>, Query(q): Query<OlderQuery>) -> Response {
    let Ok(before) = DateTime::parse_from_rfc3339(&q.before) else {
        return (StatusCode::BAD_REQUEST, "Not a time.").into_response();
    };
    let (alerts, more) = match read_page(&state, Some(before.to_utc())).await {
        Ok(page) => page,
        Err(e) => return log_unreadable(&e),
    };
    let more = more_view(&alerts, more, false);
    let groups = linked_groups(&state, alerts).await;
    render(&ActivityOlderTemplate { has_any: !groups.is_empty(), groups, needs_only: false, more }).into_response()
}

#[derive(Deserialize)]
pub struct SeenForm {
    /// Missing reads as empty, so it is refused like a wrong one.
    #[serde(default)]
    csrf: String,
    /// The newest alert the popover showed (rfc3339): the server's time, not
    /// the device's clock.
    ts: String,
}

/// POST /alerts/seen — the popover loaded: the owner has seen the alerts up
/// to `ts`. The marker only moves forward; when it moves, every open stream
/// hears the bell's new state (`bell`). 204 whether it moved or not.
pub async fn mark_seen(State(state): State<WebState>, session: Session, Form(form): Form<SeenForm>) -> Response {
    if !verify_csrf(&session, &form.csrf).await {
        return (StatusCode::FORBIDDEN, "Invalid session. Reload the page.").into_response();
    }
    let Ok(ts) = DateTime::parse_from_rfc3339(&form.ts) else {
        return (StatusCode::BAD_REQUEST, "Not a time.").into_response();
    };
    match state.bell.mark_seen(ts.to_utc(), Utc::now()).await {
        Ok(_) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => {
            tracing::warn!("bell: couldn't save the seen marker: {e:#}");
            (StatusCode::INTERNAL_SERVER_ERROR, "Couldn't save that the alerts were seen.").into_response()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Alerts named by their index, at the given seconds, in read order.
    fn read_at(secs: &[i64]) -> Vec<Alert> {
        let start = DateTime::<Utc>::UNIX_EPOCH;
        let alert = |(i, s): (usize, &i64)| Alert {
            ts: start + chrono::Duration::seconds(*s),
            ..Alert::new(AlertLevel::Info, AlertKind::Other, None, i.to_string())
        };
        secs.iter().enumerate().map(alert).collect()
    }
    fn names(alerts: &[Alert]) -> Vec<&str> {
        alerts.iter().map(|a| a.message.as_str()).collect()
    }

    #[test]
    fn a_short_or_empty_read_is_the_whole_page_with_nothing_older() {
        assert!(matches!(cut_page(Vec::new()), (page, false) if page.is_empty()));
        let (page, more) = cut_page(read_at(&[30, 40, 20]));
        assert_eq!((names(&page), more), (vec!["1", "0", "2"], false));
    }

    #[test]
    fn a_page_takes_every_alert_read_as_new_as_its_oldest_and_sorts_by_time() {
        // Newest first by position: 0..300 at 1000 - i, then a tie with the
        // edge, one written late (newer than the edge), and older ones.
        let mut secs: Vec<i64> = (0..300).map(|i| 1000 - i).collect();
        secs.extend([701, 705, 650, 600]);
        let (page, more) = cut_page(read_at(&secs));
        assert_eq!(page.len(), 302);
        assert!(page.windows(2).all(|w| w[0].ts >= w[1].ts));
        assert!(names(&page).contains(&"300") && names(&page).contains(&"301"));
        assert!(more, "older alerts were read");
    }

    #[test]
    fn a_full_read_of_alerts_as_new_as_the_edge_says_more_may_remain() {
        let (page, more) = cut_page(read_at(&[5; PAGE_READ]));
        assert_eq!((page.len(), more), (PAGE_READ, true));
        let (page, more) = cut_page(read_at(&[5; PAGE_READ - 1]));
        assert_eq!((page.len(), more), (PAGE_READ - 1, false));
    }

    #[test]
    fn categories_follow_the_title_line() {
        assert_eq!(category_for("Order placed · Will X?\nBUY 100 Yes shares @ 45¢ ($45)"), "order");
        assert_eq!(
            category_for("Order cancelled · Will X?\n$45 of Yes — depth ahead fell below your minimum"),
            "order"
        );
        assert_eq!(category_for("Auto-paused · Will X?\nBest bid moved"), "market");
        assert_eq!(category_for("Expired · Will X?\nOrder cancelled — edit the leg to extend it"), "market");
        assert_eq!(category_for("WS connected"), "connection");
        assert_eq!(category_for("Heartbeat failed 3 consecutive times — cancelling orders and pausing"), "connection");
        assert_eq!(category_for("WS disconnected (stream ended) — cancelling 3 open orders"), "connection");
        assert_eq!(category_for("Bot started"), "engine");
        assert_eq!(category_for("Hourly summary: 3 active markets, 3 live orders"), "engine");
    }

    /// Only our words before the first " · " are read: what follows is a
    /// market's name, and a name holding "order" is no order event.
    #[test]
    fn categories_ignore_the_market_name_after_the_dot() {
        assert_eq!(category_for("Removed 1 market · Will the Fed order a cut?"), "market");
        assert_eq!(category_for("Removed 1 market · Will the exchange disconnect again?"), "market");
        assert_eq!(category_for("Paused · Will the heartbeat of the market slow?\nOrder cancelled"), "market");
    }

    /// Lines read by their text (no kind: bulk summaries, and the no-market
    /// lines written before kinds) keep their category in the new words.
    #[test]
    fn reworded_lines_read_by_their_text_keep_their_category() {
        let pairs = [
            ("Deleted 2 markets.", "Removed 2 markets.", "market"),
            ("Deleted 1 market.", "Removed 1 market · Will X?", "market"),
            ("Deleted 1 market. Kept 1: X (Yes): live.", "Removed 1 market. Kept 1: X (Yes): live.", "market"),
            ("WS connected", "Price feed back", "connection"),
            (
                "WS disconnected (stream ended) — cancelling 3 open orders",
                "Price feed lost\nCancelling 3 open orders. Reason: stream ended",
                "connection",
            ),
            (
                "1 order(s) could not be confirmed cancelled after the disconnect. They are kept.",
                "1 order(s) could not be confirmed cancelled after the price feed was lost. They are kept.",
                "connection",
            ),
            (
                "Could not cancel orders after the disconnect (3 attempts failed).",
                "Could not cancel orders after the price feed was lost (3 attempts failed).",
                "connection",
            ),
            ("Bot started", "Engine started", "engine"),
            (
                "Hourly summary: 3 active markets, 1 live orders",
                "Hourly summary: 3 active legs, 1 live order",
                "engine",
            ),
            (
                "Shutting down with 1 order placement(s) still in progress — an order may land on Polymarket after \
                 the bot stops.",
                "Shutting down with 1 order placement(s) still in progress — an order may land on Polymarket after \
                 the engine stops.",
                "order",
            ),
        ];
        for (old, new, expected) in pairs {
            assert_eq!((category_for(old), category_for(new)), (expected, expected), "{old} / {new}");
        }
    }

    /// Every reworded leg alert keeps its category: it is written with a
    /// kind, which decides it, old words or new.
    #[test]
    fn reworded_leg_alerts_keep_their_category() {
        use AlertKind::*;
        let pairs = [
            (
                OrderPlaced,
                "Order replaced · X\nBUY 10 Yes shares @ 4.00¢ ($0.40)",
                "Order moved · X\nBuy 10 Yes @ 4¢ · $0.40",
            ),
            (OrderPlaced, "Order pulled · X", "Cancelling order · X"),
            (Paused, "Order gone · X", "Order missing: leg paused · X"),
            (Paused, "Paused · X\nNot enough balance", "Auto-paused: low balance · X\nNot enough balance"),
            (
                Paused,
                "Paused · X\n3 placements in a row were rejected.",
                "Auto-paused: orders rejected · X\n3 placements",
            ),
            (Paused, "Auto-paused · X\nBest bid moved", "Auto-paused: price moved · X\nBest bid moved"),
            (Rejected, "Can't confirm a cancel · X", "Cancel not confirmed · X"),
            (
                Rejected,
                "Order o1 cancel unconfirmed (still live) — will retry via 30s timer",
                "Cancel not confirmed · X",
            ),
            (
                Rejected,
                "An order placed while the market was being changed (o1) could not be confirmed cancelled.",
                "Cancel not confirmed",
            ),
            (Engine, "Bot shutting down — cancelling open orders", "Engine stopping\nCancelling open orders."),
        ];
        for (kind, old, new) in pairs {
            let of = |msg: &str| category(&Alert::new(AlertLevel::Info, kind, None, msg));
            assert_eq!(of(old), of(new), "{kind:?}: {old} / {new}");
        }
    }

    /// Alerts that are all `Info` still read differently: an expiry is worth
    /// knowing, a placement is routine.
    #[test]
    fn an_expiry_is_a_heads_up_and_a_placement_is_routine() {
        assert_eq!(Attention::of(AlertKind::Expired, AlertLevel::Info), Attention::HeadsUp);
        assert_eq!(Attention::of(AlertKind::Paused, AlertLevel::Warn), Attention::HeadsUp);
        assert_eq!(Attention::of(AlertKind::OrderPlaced, AlertLevel::Info), Attention::Routine);
    }

    /// The kind decides the category, whatever the text says; a line with no
    /// kind (`Other`, as every line written before kinds) is read by its text.
    #[test]
    fn the_kind_decides_the_category_and_old_lines_fall_back_to_the_text() {
        let alert = |kind, msg: &str| Alert::new(AlertLevel::Info, kind, None, msg);
        let cases = [
            (AlertKind::Fill, "Trade failed · X", "order"),
            (AlertKind::OrderPlaced, "Order placed · X", "order"),
            (AlertKind::OrderCancelled, "Cancel confirmed · X", "order"),
            (AlertKind::Rejected, "Can't confirm a cancel · X", "order"),
            (AlertKind::Paused, "Paused on load: X", "market"),
            (AlertKind::Expired, "Expired · X", "market"),
            (AlertKind::Connection, "Can't place · X", "connection"),
            (AlertKind::Engine, "Bot shutting down — cancelling open orders", "engine"),
            (AlertKind::Summary, "Hourly summary: 3 active markets", "engine"),
            (AlertKind::Other, "WS connected", "connection"),
            (AlertKind::Other, "Order placed · X", "order"),
        ];
        for (kind, msg, expected) in cases {
            assert_eq!(category(&alert(kind, msg)), expected, "{kind:?}: {msg}");
        }
        let old: Alert =
            serde_json::from_str(r#"{"ts":"2026-11-30T10:00:00Z","level":"info","message":"Bot started"}"#).unwrap();
        assert_eq!(category(&old), "engine");
    }

    /// The live payload carries the kind and market beside its existing fields.
    #[test]
    fn the_live_payload_carries_kind_and_market() {
        let a = Alert::new(AlertLevel::Warn, AlertKind::Paused, Some("0xAB"), "Auto-paused · X\nBest bid moved");
        let p = alert_payload(&a);
        assert_eq!(p["kind"], "paused");
        assert_eq!(p["market"], "0xab");
        assert_eq!((p["level"].as_str(), p["category"].as_str()), (Some("warn"), Some("market")));
        assert_eq!(p["message"], "Auto-paused · X\nBest bid moved");
        let none = alert_payload(&Alert::new(AlertLevel::Info, AlertKind::Engine, None, "Bot started"));
        assert!(none["market"].is_null());
    }

    /// Placement errors saved before alerts said them plainly show what
    /// Polymarket said, in the title and in a paused leg's reason alike.
    #[test]
    fn saved_raw_placement_errors_show_what_polymarket_said() {
        let hash = format!("0x{}", "5c0e".repeat(16));
        let raw = format!(
            r#"Status: error(400 Bad Request) making POST call to /order with {{"error":"order {hash} is invalid. Size (2.5) lower than the minimum: 5"}}"#
        );
        let said = "order is invalid. Size (2.5) lower than the minimum: 5";
        let failed = alert_view(Alert::new(
            AlertLevel::Error,
            AlertKind::Rejected,
            None,
            format!("Order placement failed: {raw}"),
        ));
        assert_eq!(failed.title, format!("Order placement failed: {said}"));
        let paused = alert_view(Alert::new(
            AlertLevel::Error,
            AlertKind::Paused,
            None,
            format!("Paused · X\nOrder too small: 2.5 shares, below Polymarket's minimum.\nPolymarket said: {raw}"),
        ));
        assert_eq!(
            paused.body,
            format!("Order too small: 2.5 shares, below Polymarket's minimum.\nPolymarket said: {said}")
        );
        let rejected = alert_view(Alert::new(
            AlertLevel::Error,
            AlertKind::Paused,
            None,
            format!(
                "Paused · X\n3 placements in a row were rejected. Last reason: {raw}\nFix the leg (Edit) and Resume."
            ),
        ));
        assert_eq!(
            rejected.body,
            format!("3 placements in a row were rejected. Last reason: {said}\nFix the leg (Edit) and Resume.")
        );
        // A web page saved as the reason, over several lines, is cleaned whole:
        // none of its lines is left in the body.
        let page = "Status: error(403 Forbidden) making POST call to /order with <html>\n<head><title>403</title></head>\n<body>cloudflare</body>\n</html>";
        let blocked = alert_view(Alert::new(
            AlertLevel::Error,
            AlertKind::Paused,
            None,
            format!(
                "Paused · X\n3 placements in a row were rejected. Last reason: {page}\nFix the leg (Edit) and Resume."
            ),
        ));
        assert_eq!(
            blocked.body,
            "3 placements in a row were rejected. Last reason: Polymarket returned an error (403 Forbidden)\nFix the \
             leg (Edit) and Resume."
        );
        let failed = alert_view(Alert::new(
            AlertLevel::Error,
            AlertKind::Rejected,
            None,
            format!("Order placement failed: {page}"),
        ));
        assert_eq!(
            (failed.title.as_str(), failed.body.as_str()),
            ("Order placement failed: Polymarket returned an error (403 Forbidden)", "")
        );
        // Anything else is shown as it was written.
        let other =
            alert_view(Alert::new(AlertLevel::Info, AlertKind::Engine, None, "Bot started\nerror(5) making it"));
        assert_eq!((other.title.as_str(), other.body.as_str()), ("Bot started", "error(5) making it"));
    }

    /// An old line with a raw error is cleaned; a line the engine writes now
    /// (its error already readable, under the new title) reads as written.
    #[test]
    fn old_and_new_rejection_pauses_read_the_same_way() {
        let raw = r#"Status: error(400 Bad Request) making POST call to /order with {"error":"invalid amount"}"#;
        let said = readable_error(raw);
        let old = format!(
            "Paused · X\n3 placements in a row were rejected. Last reason: {raw}\nFix the leg (Edit) and Resume."
        );
        let new = format!(
            "Auto-paused: orders rejected · X\n3 placements in a row were rejected. Last reason: {said}\nFix the leg \
             (Edit) and Resume."
        );
        let body = format!("3 placements in a row were rejected. Last reason: {said}\nFix the leg (Edit) and Resume.");
        assert_eq!(readable_message(&old), format!("Paused · X\n{body}"));
        assert_eq!(readable_message(&new), new);
        let view = alert_view(Alert::new(AlertLevel::Error, AlertKind::Paused, None, new));
        assert_eq!((view.title.as_str(), view.body), ("Auto-paused: orders rejected · X", body));
        let feed = "Price feed lost\nCancelling 3 open orders. Reason: stream ended";
        assert_eq!(readable_message(feed), feed);
    }

    /// The attention level an alert reaches the browser with.
    fn attention_of(level: AlertLevel, kind: AlertKind, msg: &str) -> serde_json::Value {
        alert_payload(&Alert::new(level, kind, Some("0xab"), msg))["attention"].clone()
    }

    /// The kind and level decide how much an alert asks of the owner, never
    /// its words: a routine cancel is not a warning because it says "cancel",
    /// and a manual pause is routine while an auto-pause is worth knowing.
    #[test]
    fn attention_follows_kind_and_level_not_the_text() {
        use AlertKind::*;
        use AlertLevel::{Error, Info, Warn};
        let cases = [
            (Info, OrderCancelled, "Order cancelled · X\n$75 of Yes — depth ahead fell below your minimum", "routine"),
            (Info, OrderPlaced, "Order placed · X\nBUY 100 Yes shares @ 45¢ ($45)", "routine"),
            (Warn, Fill, "Order filled · X: BUY @ 45¢ filled. The leg is paused: resume it when ready.", "heads_up"),
            (Info, Paused, "Paused · X\nOrder cancelled — resume from Markets", "routine"),
            (Warn, Paused, "Auto-paused · X\nBest bid moved past your auto-pause limit", "heads_up"),
            (Info, Expired, "Expired · X\nOrder cancelled — edit the leg to extend it", "heads_up"),
            (Info, Connection, "WS connected", "resolved"),
            (Info, Connection, "Heartbeat recovered — resuming order placement", "resolved"),
            (Warn, Connection, "WS disconnected (stream ended) — cancelling 3 open orders", "heads_up"),
            (Error, Engine, "Engine start aborted: could not clear existing orders.", "action"),
            (Error, Paused, "'X' is paused but the pause could not be saved: disk full", "action"),
            (Info, Other, "Deleted 1 market.", "routine"),
        ];
        for (level, kind, msg, expected) in cases {
            assert_eq!(attention_of(level, kind, msg), expected, "{kind:?} {level:?}: {msg}");
        }
    }

    /// A line written before alerts had a kind, or with kind "other", gets its
    /// attention from its level alone.
    #[test]
    fn an_old_line_gets_its_attention_from_its_level() {
        let cases = [
            (r#"{"ts":"2026-11-30T10:00:00Z","level":"info","message":"Paused · X\nOrder cancelled"}"#, "routine"),
            (r#"{"ts":"2026-11-30T10:00:00Z","level":"warn","message":"WS disconnected"}"#, "heads_up"),
            (r#"{"ts":"2026-11-30T10:00:00Z","level":"error","message":"Bot started"}"#, "action"),
            (r#"{"ts":"2026-11-30T10:00:00Z","level":"info","message":"Order filled","kind":"other"}"#, "routine"),
            (r#"{"ts":"2026-11-30T10:00:00Z","level":"warn","message":"Cancelled","kind":"other"}"#, "heads_up"),
        ];
        for (line, expected) in cases {
            let alert: Alert = serde_json::from_str(line).unwrap();
            assert_eq!(alert_payload(&alert)["attention"], expected, "{line}");
        }
    }

    /// Server-rendered rows carry the attention level as a class and as
    /// `data-att`, as the browser reads it on rows it builds from `/events`.
    #[test]
    fn rendered_rows_carry_the_attention_level() {
        let groups = group_by_day(vec![
            Alert::new(AlertLevel::Info, AlertKind::OrderCancelled, Some("0xab"), "Order cancelled · X\ndepth"),
            Alert::new(AlertLevel::Warn, AlertKind::Fill, Some("0xab"), "Order filled · X: BUY filled."),
        ]);
        let html = ActivityFeedTemplate { has_any: true, groups, needs_only: false }.render().unwrap();
        let rows: Vec<&str> = html.lines().filter(|l| l.contains("feed-row")).collect();
        assert_eq!(rows.len(), 2, "{html}");
        assert!(rows[0].contains("att-routine") && rows[0].contains(r#"data-att="routine""#), "{}", rows[0]);
        assert!(rows[1].contains("att-heads_up") && rows[1].contains(r#"data-att="heads_up""#), "{}", rows[1]);
    }

    /// As on disk: an alert about no market has no market key at all.
    #[test]
    fn a_live_alert_about_no_market_has_no_market_key() {
        let none = alert_payload(&Alert::new(AlertLevel::Info, AlertKind::Engine, None, "Bot started"));
        assert!(none.get("market").is_none(), "{none}");
        let some = alert_payload(&Alert::new(AlertLevel::Info, AlertKind::Fill, Some("0xab"), "Order filled"));
        assert_eq!(some.get("market").and_then(|m| m.as_str()), Some("0xab"));
    }
}

//! Activity feed: the dashboard's event log. Reads history from `alerts.json`;
//! new events arrive live over `/events` (see `events.rs`).

use askama::Template;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{Html, IntoResponse, Response};
use axum::Form;
use chrono::{DateTime, Utc};
use serde::Deserialize;
use tower_sessions::Session;

use crate::engine::placer::readable_error;
use crate::storage::read_recent_alerts;
use crate::types::{Alert, AlertKind, AlertLevel, Attention};

use super::auth::verify_csrf;
use super::shell::{render, shell, Shell};
use super::state::{BellView, WebState};

/// How many recent events the feed loads on page open.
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
/// scannable tag + filtering. Messages are all ours and stable.
pub(super) fn category_for(msg: &str) -> &'static str {
    let m = msg.lines().next().unwrap_or("").to_lowercase();
    // Connection first: "WS disconnected — cancelling 3 open orders" is about
    // the connection, not an individual order.
    if m.starts_with("ws ") || m.contains("disconnect") || m.contains("heartbeat") {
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
/// An alert about no market has no "market" key, as on disk.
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
    payload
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
    pub time_hm: String, // "14:32" fallback if JS is off
    pub ts_iso: String,  // rfc3339 for client relative-time + hover title
    pub level: &'static str,
    /// Drives the row's colour and icon ([`Attention`]).
    pub attention: Attention,
    pub category: &'static str,
    pub title: String,
    pub body: String,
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
        time_hm: a.ts.format("%H:%M").to_string(),
        ts_iso: a.ts.to_rfc3339(),
        level: level_str(&a.level),
        attention: a.attention(),
        category: category(&a),
        title,
        body,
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
pub(super) fn recent_views(state: &WebState, n: usize) -> Vec<AlertView> {
    read_recent_alerts(&state.alerts_file, n).into_iter().map(alert_view).collect()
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
}

/// Just the feed rows — for the bell's popover.
#[derive(Template)]
#[template(path = "_activity_feed.html")]
struct ActivityFeedTemplate {
    groups: Vec<DayGroup>,
    has_any: bool,
    needs_only: bool,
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
    let groups = group_by_day(alerts);
    render(&ActivityFeedTemplate { has_any: !groups.is_empty(), groups, needs_only: q.only == RecentList::Needs })
}

/// GET /activity — the full event-log timeline.
pub async fn page(State(state): State<WebState>, session: Session) -> Html<String> {
    let groups = group_by_day(read_recent_alerts(&state.alerts_file, FEED_LIMIT));
    render(&ActivityTemplate {
        shell: shell(&session, "activity").await,
        has_any: !groups.is_empty(),
        groups,
        needs_only: false,
    })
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

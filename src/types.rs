use chrono::{DateTime, Utc};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use serde::{Deserialize, Serialize};

/// Hard cap on one order's USD size. Far above any sensible farming order; its
/// job is keeping downstream `size / price` (≤ 1e6 / 0.0001 = 1e10 shares) far
/// from `Decimal` overflow. The dashboard's forms refuse a larger size, and a
/// loaded leg above it fails validation and is loaded paused.
pub const MAX_ORDER_SIZE_USD: Decimal = dec!(1000000);
/// Polymarket's finest tick size. A leg that passes validation has a tick of at
/// least this, so its resting price is too: the 0.0001 in the bound above. A
/// loaded leg with a finer tick fails validation and is loaded paused.
const MIN_TICK_SIZE: Decimal = dec!(0.0001);
/// Polymarket's coarsest tick size. A loaded leg with a coarser tick fails
/// validation and is loaded paused.
const MAX_TICK_SIZE: Decimal = dec!(0.1);
/// The dashboard forms' bounds, which a loaded leg must also meet or be
/// loaded paused. Cap on "depth ahead of me" (USD).
pub const MAX_MIN_DEPTH_USD: Decimal = dec!(100000000);
/// Largest distance below the best bid, in cents.
pub const MAX_DISTANCE_CENTS: Decimal = dec!(50);
/// Largest auto-pause threshold, in cents.
pub const MAX_VOLATILITY_CENTS: Decimal = dec!(100);
/// Valid bid prices, in cents (Polymarket's finest tick is 0.01¢ = 0.0001).
pub const MIN_PRICE_CENTS: Decimal = dec!(0.01);
pub const MAX_PRICE_CENTS: Decimal = dec!(99.99);

// ── Market config ─────────────────────────────────────────────────────────────
// Written by the dashboard, read by the LP engine.
// All fields are fully resolved before writing (token_id, condition_id, tick_size).

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MarketConfig {
    /// Stable internal ID — format: mar_<unix_secs>_<6 alpha chars>
    pub id: String,

    /// Original polymarket URL (display only)
    pub url: String,

    /// Human-readable label e.g. "US Iran — YES BUY"
    pub label: String,

    /// Resolved condition ID: groups a market's legs (two-sided rule, dashboard)
    pub condition_id: String,

    /// Token ID to quote on (YES or NO)
    pub token_id: String,

    /// "YES" or "NO" (display only)
    pub token_label: String,

    /// Minimum price increment for this market (e.g. 0.01)
    /// Fetched at resolution time via the Gamma API.
    pub tick_size: Decimal,

    /// How far below best_bid to place our resting order.
    /// target_price = floor((best_bid - distance) / tick_size) * tick_size
    pub distance: Decimal,

    /// Minimum USDC depth strictly between our order price and best_bid.
    /// Order is only placed / kept alive while this condition is met.
    pub min_depth_between: Decimal,

    /// USDC size of our resting GTC order
    pub order_size: Decimal,

    /// "Expires": after this time the order is cancelled and the leg stops quoting (it stays listed; editing extends it)
    pub expires_at: DateTime<Utc>,

    /// Manually paused from the dashboard — order cancelled, no new quotes until resumed
    #[serde(default)]
    pub paused: bool,

    /// Best bid at the time /add-market was run — used as volatility reference
    #[serde(default)]
    pub benchmark_bid: Option<Decimal>,

    /// Max allowed drift from benchmark_bid before auto-pausing (e.g. 0.03 = 3¢)
    #[serde(default)]
    pub max_volatility: Option<Decimal>,

    /// The `expires_at` whose "Expired" alert went out: the expiry is told
    /// only while this differs from `expires_at`, so once per expiry time,
    /// across restarts. Extending the leg changes `expires_at`, so its next
    /// expiry is told again. Absent until a first expiry is told.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expiry_told: Option<DateTime<Utc>>,
}

impl MarketConfig {
    /// The market's dashboard slug, from the last segment of its stored URL.
    pub fn slug(&self) -> String {
        market_slug(&self.url)
    }

    /// Validate that numeric fields are in sensible ranges.
    /// Called after deserializing from markets.json.
    pub fn validate(&self) -> Result<(), String> {
        match self.problem() {
            Some(p) => Err(format!("[{}] {p}", self.label)),
            None => Ok(()),
        }
    }

    /// For the dashboard: "<label> (<side>): <what's wrong>. <how to fix it>",
    /// or `None` when the leg is valid.
    pub fn describe_problem(&self) -> Option<String> {
        let problem = self.problem()?;
        // Edit sets size, distance and depth ahead, but not the token id or the
        // tick size: a leg with either wrong can only be added again. Checked
        // on the fields, not the first problem, so Edit is never offered for a
        // leg it can't make valid.
        let fix = if self.token_id.is_empty() || self.tick_size < MIN_TICK_SIZE || self.tick_size > MAX_TICK_SIZE {
            "Remove it and add the market again."
        } else if self.bad_benchmark().is_some() {
            // Edit samples a new starting bid only for a changed limit; one
            // turned off no longer reads it.
            "Change or turn off its auto-pause limit in Edit, or remove it."
        } else {
            "Fix it in Edit, or remove it."
        };
        Some(format!("{} ({}): {problem}. {fix}", self.label, self.token_label))
    }

    /// The first value out of range, if any.
    fn problem(&self) -> Option<String> {
        use rust_decimal::Decimal;
        if self.token_id.is_empty() {
            return Some("token_id is empty".into());
        }
        if self.distance <= Decimal::ZERO {
            return Some(format!("distance must be > 0, got {}", self.distance));
        }
        if self.order_size <= Decimal::ZERO {
            return Some(format!("order_size must be > 0, got {}", self.order_size));
        }
        if self.order_size > MAX_ORDER_SIZE_USD {
            return Some(format!("order_size must be at most {MAX_ORDER_SIZE_USD}, got {}", self.order_size));
        }
        if self.tick_size <= Decimal::ZERO {
            return Some(format!("tick_size must be > 0, got {}", self.tick_size));
        }
        if self.tick_size < MIN_TICK_SIZE {
            return Some(format!("tick_size must be at least {MIN_TICK_SIZE}, got {}", self.tick_size));
        }
        if self.min_depth_between < Decimal::ZERO {
            return Some(format!("min_depth_between must be >= 0, got {}", self.min_depth_between));
        }
        // Auto-pause measures the best bid's move from the benchmark: without
        // one the limit never trips, and the leg would trade unguarded.
        if self.max_volatility.is_some() && self.benchmark_bid.is_none() {
            return Some("auto-pause is set but has no starting best bid to measure from".into());
        }
        let max_distance = (MAX_DISTANCE_CENTS / dec!(100)).normalize();
        if self.distance > max_distance {
            return Some(format!("distance must be at most {max_distance}, got {}", self.distance));
        }
        if self.min_depth_between > MAX_MIN_DEPTH_USD {
            return Some(format!(
                "min_depth_between must be at most {MAX_MIN_DEPTH_USD}, got {}",
                self.min_depth_between
            ));
        }
        if let Some(limit) = self.max_volatility {
            let max_limit = (MAX_VOLATILITY_CENTS / dec!(100)).normalize();
            if limit <= Decimal::ZERO {
                return Some(format!("max_volatility must be > 0, got {limit}"));
            }
            if limit > max_limit {
                return Some(format!("max_volatility must be at most {max_limit}, got {limit}"));
            }
            if let Some(bid) = self.bad_benchmark() {
                let (lo, hi) = benchmark_bounds();
                return Some(format!("benchmark_bid must be between {lo} and {hi}, got {bid}"));
            }
        }
        if self.tick_size > MAX_TICK_SIZE {
            return Some(format!("tick_size must be at most {MAX_TICK_SIZE}, got {}", self.tick_size));
        }
        None
    }

    /// The starting best bid, if auto-pause is set and it is not a valid
    /// price. Only read with a limit set: one left over with the limit off is
    /// never used, and Edit could not clear it.
    fn bad_benchmark(&self) -> Option<Decimal> {
        let (lo, hi) = benchmark_bounds();
        self.max_volatility.and(self.benchmark_bid).filter(|bid| !(lo..=hi).contains(bid))
    }
}

/// Market slug = last path segment of the stored event URL.
pub(crate) fn market_slug(url: &str) -> String {
    url.trim_end_matches('/').rsplit('/').next().unwrap_or_default().to_string()
}

/// The valid range of an auto-pause starting bid, in price units: the forms' bid prices.
fn benchmark_bounds() -> (Decimal, Decimal) {
    ((MIN_PRICE_CENTS / dec!(100)).normalize(), (MAX_PRICE_CENTS / dec!(100)).normalize())
}

// ── Runtime order status (in-memory only) ─────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Default)]
pub enum OrderStatus {
    /// No order on book — conditions not met or not yet evaluated
    #[default]
    Idle,
    /// HTTP place call is in-flight; real order_id not yet known.
    /// Quoter returns Hold — do not cancel or replace until resolved.
    Placing { price: Decimal },
    /// Resting GTC order is live on the book
    Live { order_id: String, price: Decimal },
    /// Cancel has been dispatched; waiting for confirmation before re-evaluating.
    /// `since` is used by the 30s timer to detect and recover from hung cancels.
    Cancelling { order_id: String, since: std::time::Instant },
}

// ── Engine lifecycle phase (in-memory only) ───────────────────────────────────
// Surfaced to the dashboard so the UI can show the truth during first-run
// auto-start (no manual restart). Set by the boot task in `app.rs`.

#[derive(Debug, Clone, PartialEq, Default)]
pub enum EnginePhase {
    /// No wallet configured yet — boot task is parked waiting for one.
    #[default]
    AwaitingWallet,
    /// Wallet found; authenticating with Polymarket / cancelling stale orders.
    Starting,
    /// Engine tasks spawned and trading.
    Running,
    /// Auto-start failed (auth/network/startup-cancel). Boot task is back to
    /// waiting, so re-saving the wallet retries. Detail is logged, not shown.
    Error,
}

// ── Alert (appended to alerts.json by the engine, shown in the Activity feed) ─

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AlertLevel {
    Info,
    Warn,
    Error,
}

/// What an alert is about, so it can be filtered (Activity, notifications)
/// without reading its text. Lines written before alerts had a kind read as
/// `Other`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum AlertKind {
    /// One of our orders filled (or a fill told was taken back).
    Fill,
    /// An order was placed or replaced.
    OrderPlaced,
    /// An order's cancel was confirmed.
    OrderCancelled,
    /// A leg was paused, by hand, by its auto-pause limit or by the engine.
    Paused,
    /// A leg reached its expiry.
    Expired,
    /// Polymarket refused an order, or an order's cancel can't be confirmed.
    Rejected,
    /// The market feed, the heartbeat or the network.
    Connection,
    /// Bot start and stop, and problems that concern the whole engine.
    Engine,
    /// The hourly summary.
    Summary,
    #[default]
    Other,
}

impl AlertKind {
    /// Its name as the log and the live payload write it, and a row's `data-kind`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Fill => "fill",
            Self::OrderPlaced => "order_placed",
            Self::OrderCancelled => "order_cancelled",
            Self::Paused => "paused",
            Self::Expired => "expired",
            Self::Rejected => "rejected",
            Self::Connection => "connection",
            Self::Engine => "engine",
            Self::Summary => "summary",
            Self::Other => "other",
        }
    }
}

impl std::fmt::Display for AlertKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// How much an alert asks of the owner. It alone decides an alert's colour
/// and icon, whether it toasts and whether it counts on the bell, in the app
/// and on Discord alike. Derived from the alert's kind and level, and whether
/// it resolves a problem told before ([`Alert::resolves`]), never from its
/// text, and never stored: a line with no kind (`Other`) gets it from its
/// level.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Attention {
    /// The owner must act or check: an error, a cancel that can't be confirmed.
    Action,
    /// Worth knowing now: a fill, an auto-pause, an expiry, a lost connection.
    HeadsUp,
    /// A problem cleared: the feed or the heartbeat is back, a cancel is confirmed.
    Resolved,
    /// Normal churn: placed, replaced, routine cancels, manual pauses.
    Routine,
}

impl Attention {
    pub fn of(kind: AlertKind, level: AlertLevel) -> Self {
        use AlertKind::{
            Connection, Engine, Expired, Fill, OrderCancelled, OrderPlaced, Other, Paused, Rejected, Summary,
        };
        use AlertLevel::{Error, Info, Warn};
        // Every kind is named, so a new one can't be left unclassified.
        match (kind, level) {
            (_, Error) | (Rejected, _) => Self::Action,
            (Fill | Expired, _) => Self::HeadsUp,
            (Summary, _) => Self::Routine,
            // Only sent after a loss was told: "WS connected", "Heartbeat recovered".
            (Connection, Info) => Self::Resolved,
            (OrderPlaced | OrderCancelled | Paused | Connection | Engine | Other, Warn) => Self::HeadsUp,
            (OrderPlaced | OrderCancelled | Paused | Engine | Other, Info) => Self::Routine,
        }
    }

    /// [`Self::of`] for an alert that may resolve a problem told before
    /// ([`Alert::resolves`]): `Resolved`, unless it is an error itself.
    pub fn of_resolving(kind: AlertKind, level: AlertLevel, resolves: bool) -> Self {
        match (level, resolves) {
            (AlertLevel::Error, _) | (_, false) => Self::of(kind, level),
            (_, true) => Self::Resolved,
        }
    }

    /// As the browser reads it: the `/events` field, the `att-` row class and `data-att`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Action => "action",
            Self::HeadsUp => "heads_up",
            Self::Resolved => "resolved",
            Self::Routine => "routine",
        }
    }

    /// The words for the row's icon, so its colour isn't the only signal.
    pub fn label(self) -> &'static str {
        match self {
            Self::Action => "Needs you",
            Self::HeadsUp => "Heads-up",
            Self::Resolved => "Resolved",
            Self::Routine => "Routine",
        }
    }
}

impl std::fmt::Display for Attention {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Alert {
    pub ts: DateTime<Utc>,
    pub level: AlertLevel,
    pub message: String,
    #[serde(default)]
    pub kind: AlertKind,
    /// Condition id (lowercase) of the one market the alert is about; `None`
    /// when it concerns no single market.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub market: Option<String>,
    /// A problem told before has cleared: a cancel that couldn't be confirmed
    /// now is ([`Attention::Resolved`]). Written only when true, so a line
    /// without it reads as false and an older binary ignores the key.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub resolves: bool,
    /// The outcome of the leg a per-leg alert is about ("Yes"), as the leg
    /// names it. Written only when known, so an older binary ignores the key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<String>,
    /// The order's price, in price units, on a placed, replaced or routine
    /// cancelled order's alert: the Activity page shows a folded run of them
    /// by its range.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub price: Option<Decimal>,
    /// Live notification metadata; not part of the Activity record.
    #[serde(skip)]
    pub leg: Option<LegInfo>,
}

/// The market, outcome and embed text for a per-leg alert.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LegInfo {
    pub label: String,
    pub side: String,
    pub slug: String,
    pub title: String,
    pub detail: String,
}

impl Alert {
    /// An alert stamped now. `market` is the condition id of the one market it
    /// concerns, if any, in any case: it is stored lowercased.
    pub fn new(level: AlertLevel, kind: AlertKind, market: Option<&str>, msg: impl Into<String>) -> Self {
        Self {
            ts: Utc::now(),
            level,
            message: msg.into(),
            kind,
            market: market.map(str::to_lowercase),
            resolves: false,
            outcome: None,
            price: None,
            leg: None,
        }
    }

    pub fn attention(&self) -> Attention {
        Attention::of_resolving(self.kind, self.level, self.resolves)
    }
}

// ── WS message types (mirror exact API shape) ─────────────────────────────────

/// One price level from the API — price and size are strings
#[derive(Debug, Clone, Deserialize)]
pub struct WsLevel {
    pub price: String,
    pub size: String,
}

/// Initial book snapshot element.
/// Arrives as a JSON array (one entry per subscribed token), no event_type wrapper.
/// Bids: ascending (worst→best). Asks: descending (worst→best).
#[derive(Debug, Clone, Deserialize)]
pub struct WsBookSnapshot {
    pub asset_id: String,
    pub bids: Vec<WsLevel>,
    pub asks: Vec<WsLevel>,
}

/// One entry in a price_change event
#[derive(Debug, Clone, Deserialize)]
pub struct WsPriceChangeEntry {
    pub asset_id: String,
    pub price: String,
    pub size: String,     // "0" = level removed
    pub side: String,     // "BUY" or "SELL"
    pub best_bid: String, // authoritative top-of-book after this change
    pub best_ask: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct WsPriceChangeEvent {
    pub price_changes: Vec<WsPriceChangeEntry>,
}

// ── Internal WS command (sent to ws_manager write task via mpsc) ──────────────

#[derive(Debug)]
pub enum WsCommand {
    Subscribe(Vec<String>),
    Unsubscribe(Vec<String>),
}

#[cfg(test)]
mod alert_tests {
    use super::*;

    /// A line written before alerts had a kind or a market still reads, as
    /// `Other` about no market.
    #[test]
    fn an_old_alert_line_reads_as_other_about_no_market() {
        let line = r#"{"ts":"2026-11-30T10:00:00Z","level":"warn","message":"WS disconnected"}"#;
        let a: Alert = serde_json::from_str(line).unwrap();
        assert_eq!((a.kind, a.market), (AlertKind::Other, None));
        assert_eq!(a.message, "WS disconnected");
    }

    /// Every kind at every level, as the owner's table has it. An error is
    /// always `Action`.
    #[test]
    fn attention_covers_every_kind_and_level() {
        use AlertKind::*;
        use AlertLevel::{Error, Info, Warn};
        use Attention::{Action, HeadsUp, Resolved, Routine};
        let table = [
            (Fill, [HeadsUp, HeadsUp]),
            (OrderPlaced, [Routine, HeadsUp]),
            (OrderCancelled, [Routine, HeadsUp]),
            (Paused, [Routine, HeadsUp]),
            (Expired, [HeadsUp, HeadsUp]),
            (Rejected, [Action, Action]),
            (Connection, [Resolved, HeadsUp]),
            (Engine, [Routine, HeadsUp]),
            (Summary, [Routine, Routine]),
            (Other, [Routine, HeadsUp]),
        ];
        for (kind, [info, warn]) in table {
            assert_eq!(Attention::of(kind, Info), info, "{kind:?} info");
            assert_eq!(Attention::of(kind, Warn), warn, "{kind:?} warn");
            assert_eq!(Attention::of(kind, Error), Action, "{kind:?} error");
        }
        let json: Vec<String> =
            [Action, HeadsUp, Resolved, Routine].iter().map(|a| serde_json::to_string(a).unwrap()).collect();
        assert_eq!(json, [r#""action""#, r#""heads_up""#, r#""resolved""#, r#""routine""#]);
        assert!([Action, HeadsUp, Resolved, Routine]
            .iter()
            .all(|a| format!("\"{a}\"") == serde_json::to_string(a).unwrap()));
    }

    /// A line written before alerts could say they resolve something reads
    /// as not resolving anything.
    #[test]
    fn an_old_line_resolves_nothing() {
        let line = r#"{"ts":"2026-11-30T10:00:00Z","level":"info","message":"Cancel confirmed · X","kind":"order_cancelled","market":"0xabc"}"#;
        let a: Alert = serde_json::from_str(line).unwrap();
        assert!(!a.resolves);
        assert_eq!(a.attention(), Attention::Routine);
    }

    /// Written only when true, and read back as written.
    #[test]
    fn resolves_survives_a_round_trip_and_is_left_out_when_false() {
        let mut a = Alert::new(AlertLevel::Info, AlertKind::OrderCancelled, Some("0xabc"), "Cancel confirmed · X");
        assert!(!serde_json::to_string(&a).unwrap().contains("resolves"));
        a.resolves = true;
        let line = serde_json::to_string(&a).unwrap();
        assert!(line.contains(r#""resolves":true"#), "{line}");
        let back: Alert = serde_json::from_str(&line).unwrap();
        assert!(back.resolves);
        assert_eq!((back.kind, back.level), (AlertKind::OrderCancelled, AlertLevel::Info));
    }

    /// A confirmed cancel the owner was warned about is resolved; a routine
    /// cancel with the same kind and level stays routine. An error is always
    /// an error.
    #[test]
    fn a_resolving_alert_is_resolved_and_a_routine_cancel_stays_routine() {
        let mut confirmed =
            Alert::new(AlertLevel::Info, AlertKind::OrderCancelled, Some("0xabc"), "Cancel confirmed · X");
        confirmed.resolves = true;
        assert_eq!(confirmed.attention(), Attention::Resolved);
        let routine = Alert::new(AlertLevel::Info, AlertKind::OrderCancelled, Some("0xabc"), "Order cancelled · X");
        assert_eq!(routine.attention(), Attention::Routine);
        let mut error = Alert::new(AlertLevel::Error, AlertKind::OrderCancelled, None, "x");
        error.resolves = true;
        assert_eq!(error.attention(), Attention::Action);
    }

    #[test]
    fn kind_and_market_survive_a_round_trip() {
        let a = Alert::new(AlertLevel::Info, AlertKind::OrderPlaced, Some("0xABCdef"), "Order placed · X");
        let line = serde_json::to_string(&a).unwrap();
        assert!(line.contains(r#""kind":"order_placed""#), "{line}");
        assert!(line.contains(r#""market":"0xabcdef""#), "lowercased: {line}");
        let back: Alert = serde_json::from_str(&line).unwrap();
        assert_eq!((back.kind, back.market.as_deref()), (AlertKind::OrderPlaced, Some("0xabcdef")));
        assert_eq!(back.message, "Order placed · X");
    }

    /// No market: the field is left out of the line, not written as null.
    #[test]
    fn an_alert_about_no_market_writes_no_market_field() {
        let line = serde_json::to_string(&Alert::new(AlertLevel::Warn, AlertKind::Connection, None, "WS")).unwrap();
        assert!(!line.contains("market"), "{line}");
        let back: Alert = serde_json::from_str(&line).unwrap();
        assert_eq!((back.kind, back.market), (AlertKind::Connection, None));
    }

    #[test]
    fn a_leg_alert_keeps_the_legacy_json_line() {
        let line = r#"{"ts":"2026-11-30T10:00:00Z","level":"warn","message":"Paused · Rain\nResume from Markets","kind":"paused","market":"0xabc"}"#;
        let mut alert: Alert = serde_json::from_str(line).unwrap();
        alert.leg = Some(LegInfo {
            label: "Rain".into(),
            side: "Yes".into(),
            slug: "rain".into(),
            title: "Paused".into(),
            detail: "Resume from Markets".into(),
        });
        assert_eq!(serde_json::to_string(&alert).unwrap(), line);
        assert!(serde_json::from_str::<Alert>(line).unwrap().leg.is_none());
    }

    /// An order alert's outcome and price survive the log, the price written
    /// as every price in this repo's files is (a string, never a float).
    #[test]
    fn an_order_alerts_outcome_and_price_round_trip() {
        let line = r#"{"ts":"2026-11-30T10:00:00Z","level":"info","message":"Order placed · Rain","kind":"order_placed","market":"0xabc","outcome":"Yes","price":"0.41"}"#;
        let alert: Alert = serde_json::from_str(line).unwrap();
        assert_eq!(serde_json::to_string(&alert).unwrap(), line);
        assert_eq!((alert.outcome.as_deref(), alert.price), (Some("Yes"), Some(dec!(0.41))));
    }

    /// A line without them (every line written before them) still loads, and
    /// an alert without them writes neither key.
    #[test]
    fn an_alert_without_an_outcome_or_price_writes_neither() {
        let line = r#"{"ts":"2026-11-30T10:00:00Z","level":"info","message":"Order placed · Rain","kind":"order_placed","market":"0xabc"}"#;
        let alert: Alert = serde_json::from_str(line).unwrap();
        assert_eq!(serde_json::to_string(&alert).unwrap(), line);
        let fresh = serde_json::to_string(&Alert::new(AlertLevel::Info, AlertKind::OrderPlaced, None, "x")).unwrap();
        assert!(!fresh.contains("outcome") && !fresh.contains("price"), "{fresh}");
        assert_eq!((alert.outcome, alert.price), (None, None));
    }

    /// The name a row's `data-kind` uses is the one the log and the live
    /// payload use.
    #[test]
    fn a_kinds_name_is_its_serialised_name() {
        use AlertKind::*;
        for kind in [Fill, OrderPlaced, OrderCancelled, Paused, Expired, Rejected, Connection, Engine, Summary, Other] {
            assert_eq!(serde_json::to_value(kind).unwrap(), kind.as_str(), "{kind:?}");
        }
    }

    #[test]
    fn a_market_config_uses_the_last_non_trailing_segment_as_its_slug() {
        let mut cfg = crate::engine::test_support::leg("rain", dec!(0.01));
        for (url, slug) in [
            ("https://polymarket.com/event/weather/rain", "rain"),
            ("https://polymarket.com/event/rain///", "rain"),
            ("rain", "rain"),
            ("", ""),
        ] {
            cfg.url = url.into();
            assert_eq!(cfg.slug(), slug, "{url:?}");
        }
    }
}

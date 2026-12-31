//! Overview + Markets pages — views over the engine's live [`AppState`].
//! View-models are built here (not in templates) so Askama stays simple:
//! plain strings, no Decimal/enum formatting in markup.
//!
//! Nothing here blocks on Polymarket: per-market reward params come from the
//! Gamma cache (stale-while-revalidate), reward scoring from a 15s cache, and
//! the slow account reads (balance, portfolio value, rewards today, fills)
//! load as lazy fragments.

use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, Instant};

use askama::Template;
use axum::extract::{Query, State};
use axum::http::{HeaderValue, StatusCode};
use axum::response::{Html, IntoResponse, Response};
use chrono::{DateTime, NaiveDate, Utc};
use polymarket_client_sdk_v2::clob::types::response::UserRewardsEarningResponse;
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use serde::Deserialize;
use tower_sessions::Session;

use crate::cache::{Capped, TtlCache};
use crate::engine::orderbook::TokenBook;
use crate::engine::pairing::{own_orders, PairWait};
use crate::engine::placer::readable_error;
use crate::engine::ws_manager::AppState;
use crate::notify::MarketToggles;
use crate::rewards::{gamma_resolve, market_data, portfolio};
use crate::types::{MarketConfig, OrderStatus};

use super::activity::{recent_views, AlertView};
use super::auth::csrf_token;
use super::defaults::FormDefaults;
use super::rewards::{
    earned, fetch_entries_on, fetch_payouts, fetch_today_entries, payouts_read, today_entries_cached, today_key,
    total_earned, yesterday_payout_swr, NO_WALLET_PAYOUTS,
};
use super::rewards_chart::{self, Chart};
use super::shell::{balance_read, engine_status, render, shell, EngineStatus, Shell};
use super::state::WebState;
use super::whales::{with_whales, Missing, WhaleCheck};

const ACCOUNT_TIMEOUT: Duration = Duration::from_secs(8);

// ── Formatting helpers (shared with other web modules) ─────────────────────

/// Price units → cents where the market's tick isn't known: exact, trailing
/// zeros trimmed (0.455 → "45.5", 0.61 → "61").
pub(super) fn cents(p: Decimal) -> String {
    market_data::exact_cents(p, Decimal::ZERO)
}

/// [`market_data::exact_cents`] on a `tick` for a saved value that may be out
/// of range (a hand-edited markets.json): `None` when it is too large to show.
fn checked_cents(p: Decimal, tick: Decimal) -> Option<String> {
    p.checked_mul(dec!(100)).map(|_| market_data::exact_cents(p, tick))
}

/// "Auto-pauses if the best bid reaches 26¢ or 36¢": the limit either way
/// from the reference it is measured from (if known), in the leg's `tick`.
/// Names no price when a saved value is too large to show.
fn auto_pause_title(limit: Decimal, reference: Option<Decimal>, tick: Decimal) -> String {
    let cents = |p| checked_cents(p, tick);
    let title = match reference {
        Some(r) => r.checked_sub(limit).zip(r.checked_add(limit)).and_then(|(lo, hi)| {
            if lo > dec!(0) {
                Some(format!("Auto-pauses if the best bid reaches {}¢ or {}¢", cents(lo)?, cents(hi)?))
            } else {
                Some(format!("Auto-pauses if the best bid reaches {}¢", cents(hi)?))
            }
        }),
        None => cents(limit).map(|l| format!("Auto-pauses if the best bid moves {l}¢ either way")),
    };
    title.unwrap_or_else(|| "Auto-pause is on, but its saved limit is too large to show.".to_string())
}

/// Weight in [0, 1] → rounded whole percent ("53%"). Decimal's `{:.0}`
/// truncates, so round explicitly.
pub(super) fn pct(w: Decimal) -> String {
    format!("{}%", (w * dec!(100)).round_dp(0))
}

/// "$1,234.56"-ish without thousands separators (tabular, compact), rounded
/// half away from zero (`{:.2}` on a Decimal truncates).
pub(super) fn usd(v: Decimal) -> String {
    if v.abs() >= dec!(1000) {
        market_data::fmt_usd(v)
    } else {
        money(v)
    }
}

/// USD rounded to cents, half away from zero (`{:.2}` on a Decimal
/// truncates), without compacting large amounts: "$1234.57".
pub(super) fn money(v: Decimal) -> String {
    format!("${:.2}", v.round_dp_with_strategy(2, rust_decimal::RoundingStrategy::MidpointAwayFromZero))
}

/// USD with thousands separators, rounded half away from zero to the cent and
/// never compacted, with cents only when there are some: "$4,512.37",
/// "$1,000". For the wallet balance, where "$4.5k" would hide what is
/// actually spendable.
pub(super) fn usd_exact(v: Decimal) -> String {
    let cents = market_data::fmt_shares(v);
    let amount = cents.strip_suffix(".00").unwrap_or(&cents);
    match amount.strip_prefix('-') {
        Some(abs) => format!("-${abs}"),
        None => format!("${amount}"),
    }
}

/// A market's daily liquidity rewards for display: "$1,905", "<$1", or "" when
/// there are none. Whole dollars, rounded half away from zero.
pub(super) fn daily_rewards(v: Decimal) -> String {
    if v <= Decimal::ZERO {
        return String::new();
    }
    if v < Decimal::ONE {
        return "<$1".to_string();
    }
    let whole = v.round_dp_with_strategy(0, rust_decimal::RoundingStrategy::MidpointAwayFromZero).to_string();
    let mut out = String::with_capacity(whole.len() + whole.len() / 3 + 1);
    for (i, c) in whole.chars().enumerate() {
        if i > 0 && (whole.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    format!("${out}")
}

/// Time until `t`: "6d 4h", "3h 12m", "45m", "expired", or "never" for the
/// far-future sentinel used by "Never" expiry.
pub(super) fn until(t: DateTime<Utc>) -> String {
    until_from(t, Utc::now())
}

fn until_from(t: DateTime<Utc>, now: DateTime<Utc>) -> String {
    let secs = (t - now).num_seconds();
    if secs <= 0 {
        return "expired".to_string();
    }
    let (d, h, m) = (secs / 86_400, (secs % 86_400) / 3600, (secs % 3600) / 60);
    if d > 3650 {
        "never".to_string()
    } else if d > 0 {
        format!("{d}d {h}h")
    } else if h > 0 {
        format!("{h}h {m}m")
    } else {
        format!("{}m", m.max(1))
    }
}

/// The latest expiry that is in its last call at `now`: 24 hours or less
/// left, or already expired. Farms' "Last call" shows these legs and its bulk
/// Renew takes them (`markets::bulk_renew`).
pub(super) fn last_call_until(now: DateTime<Utc>) -> DateTime<Utc> {
    now + chrono::Duration::hours(24)
}

/// Whether a leg that expires at `t` is in its last 24 hours or already
/// expired: the mark behind the Farms page's "Last call".
fn last_call(t: DateTime<Utc>, now: DateTime<Utc>) -> bool {
    t <= last_call_until(now)
}

/// Market slug = last path segment of the stored event URL.
pub(super) fn slug_of(url: &str) -> String {
    crate::types::market_slug(url)
}

// ── Leg / market rows ────────────────────────────────────────────────────────

/// One outcome leg — one side of a one- or both-sides farming config.
pub struct LegRow {
    /// Config id for this leg — pause/resume/edit/remove act on this leg.
    pub id: String,
    pub paused: bool,
    pub side_label: String,
    /// "a" | "b" — outcome slot (first/second token), for a stable,
    /// outcome-agnostic colour split. Never matches on "yes"/"no" text.
    pub side_class: &'static str,
    pub status_label: &'static str,
    /// "live" | "busy" | "idle" | "paused" | "expired"
    pub status_class: &'static str,
    /// What the status means (hover text).
    pub status_title: &'static str,
    /// Why an idle leg is waiting, or how a resting bid differs from its target.
    pub quote_detail: Option<String>,
    /// Resting price (¢) when live.
    pub price: Option<String>,
    /// Current midpoint (¢) from the engine's live book.
    pub mid: Option<String>,
    /// Distance of the live order below the midpoint (¢).
    pub dmid: Option<String>,
    /// Reward-zone fit of the live order: Some(true) in zone, Some(false)
    /// drifted out, None unknown (not live / no reward params yet).
    pub in_zone: Option<bool>,
    /// Scoring weight of the live order after Polymarket's two-sided rule, "19%".
    pub weight: Option<String>,
    /// Hover text explaining `weight` (two-sided, one-sided ÷3, or nothing).
    pub weight_note: String,
    /// Polymarket's own verdict on whether the live order is scoring.
    pub scoring: Option<bool>,
    /// How the engine places this leg: "2¢ below best bid".
    pub peg: String,
    pub size: String,
    /// Shares resting for this leg: exact for a live order ("556"), an
    /// estimate otherwise ("~556", from the current best bid and distance).
    pub shares: Option<String>,
    pub min_depth: String,
    pub expires: String,
    pub expires_title: String,
    /// 24 hours or less left, or already expired ([`last_call`]).
    pub last_call: bool,
    /// Whether one other holder is worth more than its Min depth (set by
    /// `with_whales` for the Farms table; "asking" anywhere else).
    pub whale: WhaleCheck,
    /// An Expired leg's Renew button, in place of its "expired" text (set by
    /// `with_renew` for the Farms table). `None` for any other leg.
    pub renew: Option<Renew>,
    /// Auto-pause limit ("5¢") and a tooltip naming the prices that trip it.
    pub auto_pause: Option<(String, String)>,
    /// The market's reward-zone fallback switch. It is per market, so every
    /// leg of a market carries the same value (set by `build_rows`).
    zone_on: bool,
    /// `size`, `min_depth` and the auto-pause limit (price units)
    /// unrounded, for Copy for Discord.
    size_usd: Decimal,
    pub(super) min_depth_usd: Decimal,
    auto_pause_limit: Option<Decimal>,
    expires_at: DateTime<Utc>,
    pub(super) token_id: String,
    pub(super) tick_size: Decimal,
    /// Best bid and ask of its book. `None`: no book yet, not an empty one.
    pub(super) top: Option<(Option<Decimal>, Option<Decimal>)>,
    mid_value: Option<Decimal>,
    /// This order's own weight, before the two-sided rule (live legs only).
    raw_weight: Option<Decimal>,
    /// Whether the live order scores above 0 after the two-sided rule; until
    /// `apply_two_sided` runs, on its own. `None` unknown, as `in_zone`.
    earns: Option<bool>,
}

/// Why a live order outside the reward zone earns nothing.
const OUT_OF_ZONE: &str = "Outside the reward zone, so it earns nothing right now.";

impl LegRow {
    /// The status pill's hover text: the book detail (why the leg waits, or how
    /// its bid differs from its target) first, then what the status means.
    pub(super) fn quote_tooltip(&self) -> String {
        match &self.quote_detail {
            Some(detail) => format!("{detail}\n{}", self.status_title),
            None => self.status_title.to_string(),
        }
    }

    /// Why this live order earns nothing right now, for its warning pill:
    /// outside the reward zone, or in it but scored 0 by the two-sided rule.
    /// `None` when it earns, isn't live, or that isn't known.
    pub(super) fn not_earning(&self) -> Option<&str> {
        if self.status_class != "live" {
            return None;
        }
        match (self.in_zone, self.earns) {
            (Some(false), _) => Some(OUT_OF_ZONE),
            (Some(true), Some(false)) => Some(&self.weight_note),
            _ => None,
        }
    }

    /// An Expired leg that is also paused: its status pill carries a paused
    /// tag, since Renew moves only the expiry and it stays paused.
    pub(super) fn expired_paused(&self) -> bool {
        self.paused && self.status_class == "expired"
    }

    /// The outcome token this leg bids on.
    pub fn token_id(&self) -> &str {
        &self.token_id
    }
}

/// One market (grouped by `condition_id`) with its 1–2 legs.
pub struct MarketRow {
    pub condition_id: String,
    pub label: String,
    /// Polymarket URL (external link).
    pub url: String,
    /// Slug for the internal market view (`/markets/view?slug=`).
    pub slug: String,
    pub max_spread: Option<String>,
    pub legs: Vec<LegRow>,
    pub all_paused: bool,
    pub zone_on: bool,
    pub alerts: MarketToggles,
    /// The "Copy for Discord" text (see [`discord_text`]).
    pub discord: String,
}

impl MarketRow {
    /// Whether this market has any Discord alerts turned on.
    pub fn alerts_on(&self) -> bool {
        self.alerts != MarketToggles::default()
    }

    /// Accessible name and hover title for the market's alerts button.
    pub fn alerts_title(&self) -> String {
        let t = self.alerts;
        let mut names = [(t.fills, "Fills"), (t.pauses, "Pauses"), (t.orders, "Orders"), (t.errors, "Errors")]
            .into_iter()
            .filter_map(|(on, name)| on.then_some(name));
        let mut title = String::from("Discord alerts: ");
        title.push_str(names.next().unwrap_or("off"));
        for name in names {
            title.push_str(", ");
            title.push_str(name);
        }
        title
    }
}

/// An expired leg's Renew button: a short label for the default expiry
/// ("3d", "12h", "∞") and its hover text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Renew {
    pub label: String,
    pub title: String,
}

/// The Renew button for the default expiry in `d` (Settings > Defaults,
/// "New markets expire"), on a `paused` leg or not: Renew changes only the
/// expiry, so a paused leg stays paused. `None` if that default names no
/// span, which a loaded default always does ([`super::defaults::load`]
/// checks it).
pub(super) fn renew_button(d: &FormDefaults, paused: bool) -> Option<Renew> {
    let then = if paused { "; it stays paused until you Resume" } else { ", then farms again" };
    let (n, unit) = match d.expires.as_str() {
        "never" => {
            return Some(Renew { label: "∞".into(), title: format!("Renew: remove the expiry{then}") });
        }
        "custom" => (d.expires_custom?, if d.expires_custom_unit == "d" { 'd' } else { 'h' }),
        preset => (preset.strip_suffix('d')?.parse().ok()?, 'd'),
    };
    let span = match (unit, n) {
        ('d', 1) => "1 day".to_string(),
        ('d', n) => format!("{n} days"),
        (_, 1) => "1 hour".to_string(),
        (_, n) => format!("{n} hours"),
    };
    Some(Renew {
        label: format!("{n}{unit}"),
        title: format!("Renew: expires {span} from now (your default in Settings){then}"),
    })
}

/// The saved defaults ([`super::defaults::load`]), read off the async runtime.
pub(super) async fn saved_defaults(state: &WebState) -> Result<FormDefaults, String> {
    let dir = state.store.dir().to_path_buf();
    tokio::task::spawn_blocking(move || super::defaults::load(&dir))
        .await
        .map_err(|e| format!("Couldn't read your defaults: {e}"))
}

/// Give every Expired leg of `rows` its Renew button, read from the saved
/// defaults only when there is one. Unreadable defaults leave the "expired"
/// text in place.
async fn with_renew(state: &WebState, mut rows: Vec<MarketRow>) -> Vec<MarketRow> {
    let expired = |leg: &LegRow| leg.status_class == "expired";
    if !rows.iter().flat_map(|r| &r.legs).any(expired) {
        return rows;
    }
    let defaults = match saved_defaults(state).await {
        Ok(d) => Some(d),
        Err(e) => {
            tracing::warn!("{e}");
            None
        }
    };
    for leg in rows.iter_mut().flat_map(|r| &mut r.legs).filter(|leg| expired(leg)) {
        leg.renew = defaults.as_ref().and_then(|d| renew_button(d, leg.paused));
    }
    rows
}

/// Scoring verdicts for every live order, from a 15s cache — never blocks.
async fn scoring_swr(state: &WebState, live_ids: Vec<String>) -> HashMap<String, bool> {
    let executor = state.engine_handle.get().await.map(|(e, _)| e);
    scoring_verdicts(&state.caches.scoring, live_ids, move |ids| async move {
        let executor = executor.ok_or_else(|| eyre::eyre!("the engine isn't running"))?;
        let refs: Vec<&str> = ids.iter().map(String::as_str).collect();
        tokio::time::timeout(ACCOUNT_TIMEOUT, executor.are_orders_scoring(&refs))
            .await
            .map_err(|_| eyre::eyre!("timeout"))
            .and_then(|r| r)
    })
}

/// One order's entry in the scoring cache.
#[derive(Clone)]
pub struct Verdict {
    /// Polymarket's verdict: is the order scoring. `None` when its last
    /// answer left the order out: unknown, and not asked again before the
    /// next recheck.
    scoring: Option<bool>,
    /// When a lookup last answered for the order.
    checked: Instant,
}

/// The scoring cache's values: order id → [`Verdict`].
pub type Verdicts = HashMap<String, Verdict>;

/// How long a verdict still shows while lookups fail: four rechecks.
const VERDICT_MAX_AGE: Duration = Duration::from_secs(60);

/// Scoring cache key of the known verdicts by order id. One entry for all
/// orders, so a replaced order doesn't hide the others' marks while it is
/// looked up.
const VERDICTS: &str = "verdicts";
/// Scoring cache key whose freshness says when every live order was last
/// looked up; once stale, they all are again.
const RECHECK: &str = "recheck";
/// Scoring cache key of the one background job that looks verdicts up and
/// writes [`VERDICTS`]. Never stored (the job always ends in `Err`), so
/// `get_swr` starts a job whenever none is running and never two at once:
/// [`VERDICTS`] has a single writer, and a later answer can't be overwritten
/// by an earlier one.
const LOOKUP: &str = "lookup";

/// [`scoring_swr`] over any `lookup` of order ids → verdicts, run in the
/// background. Returns the known verdicts of `live_ids` at once; a new order
/// is looked up on its own, and all of them once the last full check is stale.
fn scoring_verdicts<F, Fut>(cache: &Arc<TtlCache<Verdicts>>, live_ids: Vec<String>, lookup: F) -> HashMap<String, bool>
where
    F: FnOnce(Vec<String>) -> Fut + Send + 'static,
    Fut: Future<Output = eyre::Result<HashMap<String, bool>>> + Send + 'static,
{
    let known = cache.peek(VERDICTS).map(|(v, _)| v).unwrap_or_default();
    let verdicts: HashMap<String, bool> =
        live_ids.iter().filter_map(|id| Some((id.clone(), known.get(id)?.scoring?))).collect();
    let recheck = !live_ids.is_empty() && !matches!(cache.peek(RECHECK), Some((_, true)));
    let ask: Vec<String> = if recheck {
        live_ids.clone()
    } else {
        live_ids.iter().filter(|id| !known.contains_key(*id)).cloned().collect()
    };
    // Nothing to look up and no verdict of a gone order to drop.
    if ask.is_empty() && live_ids.iter().filter(|id| known.contains_key(*id)).count() == known.len() {
        return verdicts;
    }
    let store = Arc::clone(cache);
    cache.get_swr(LOOKUP, move || async move {
        let found = if ask.is_empty() { Ok(HashMap::new()) } else { lookup(ask.clone()).await };
        // Only this job writes VERDICTS, so nothing changed it since this read.
        let known = store.peek(VERDICTS).map(|(v, _)| v).unwrap_or_default();
        let now = Instant::now();
        // Live orders that weren't asked about keep their verdict; the others
        // take the answer, and one it leaves out is unknown at once.
        let mut next: Verdicts = live_ids
            .iter()
            .filter(|id| !ask.contains(id))
            .filter_map(|id| Some((id.clone(), known.get(id)?.clone())))
            .collect();
        match &found {
            Ok(found) => {
                let answered = |id: &String| (id.clone(), Verdict { scoring: found.get(id).copied(), checked: now });
                next.extend(ask.iter().map(answered));
                if recheck {
                    store.put(RECHECK, Verdicts::new());
                }
            }
            // A failed lookup says nothing new: a verdict stays until it is too
            // old to stand for the order now.
            Err(_) => next.extend(ask.iter().filter_map(|id| {
                let last = known.get(id)?;
                (now.saturating_duration_since(last.checked) < VERDICT_MAX_AGE).then(|| (id.clone(), last.clone()))
            })),
        }
        store.put(VERDICTS, next);
        Err::<Verdicts, ()>(())
    });
    verdicts
}

pub(super) async fn build_rows(state: &WebState) -> Vec<MarketRow> {
    let (configs, order_status, tops, pair_wait, low_balance, zone_on) = {
        let s = state.engine.read().await;
        // Top of book per token, from the engine's live WS-fed books.
        let tops: HashMap<String, (Option<Decimal>, Option<Decimal>)> =
            s.books.iter().map(|(t, b)| (t.clone(), (b.best_bid, b.best_ask))).collect();
        (
            s.configs.iter().map(|c| (c.clone(), QuoteDetail::sample(&s, c))).collect::<Vec<_>>(),
            s.order_status.clone(),
            tops,
            s.pair_wait.clone(),
            s.low_balance_paused.clone(),
            s.zone_fallback.clone(),
        )
    };

    let live_ids: Vec<String> = order_status
        .values()
        .filter_map(|st| match st {
            OrderStatus::Live { order_id, .. } => Some(order_id.clone()),
            _ => None,
        })
        .collect();
    let scoring = scoring_swr(state, live_ids).await;
    let earned_by_market: HashMap<String, String> = today_entries_cached(state)
        .await
        .map(|entries| entries.iter().map(|e| (e.condition_id.to_string().to_lowercase(), earned_label(e))).collect())
        .unwrap_or_default();

    // Group configs by condition_id, preserving first-seen order, so a
    // both-sides farm (2 configs, 1 condition_id) renders as one market.
    let mut order: Vec<String> = Vec::new();
    let mut groups = HashMap::<_, Vec<_>>::new();
    for (c, detail) in &configs {
        let entry = groups.entry(c.condition_id.clone()).or_default();
        if entry.is_empty() {
            order.push(c.condition_id.clone());
        }
        entry.push((c, detail));
    }

    let alerts = state.notify.settings().markets;
    order
        .into_iter()
        .map(|cid| {
            let legs_cfg = groups.remove(&cid).unwrap_or_default();
            let first = legs_cfg[0].0;
            let slug = slug_of(&first.url);
            let max_spread = gamma_resolve::market_by_slug_swr(&slug).and_then(|m| m.rewards_max_spread);
            let key = cid.to_ascii_lowercase();
            let zone_on = zone_on.contains(&key);
            let mut legs: Vec<LegRow> = legs_cfg
                .iter()
                .enumerate()
                .map(|(i, (c, detail))| {
                    let row = leg_row(c, i, order_status.get(&c.id), tops.get(&c.token_id), max_spread, &scoring);
                    let row = with_pair_wait(row, pair_wait.get(&c.id).copied());
                    let mut row = with_low_balance(row, low_balance.contains(&c.id));
                    row.quote_detail = detail.as_ref().and_then(|d| d.label(c, row.status_label));
                    row.zone_on = zone_on;
                    row
                })
                .collect();
            apply_two_sided(&mut legs);
            let earned_today = earned_by_market.get(&key).map(String::as_str);
            MarketRow {
                discord: discord_text(&first.url, earned_today, &legs),
                zone_on,
                alerts: alerts.get(&key).copied().unwrap_or_default(),
                condition_id: cid,
                label: first.label.clone(),
                url: first.url.clone(),
                slug,
                max_spread: max_spread.map(|v| format!("{}¢", v.normalize())),
                all_paused: legs.iter().all(|l| l.paused),
                legs,
            }
        })
        .collect()
}

/// What one market has paid so far today, as the market page shows it: "$1.83".
pub(super) fn earned_label(e: &UserRewardsEarningResponse) -> String {
    money(earned(e))
}

/// Markdown for Discord: a link without a preview, two lines per farmed leg,
/// then a last line with today's rewards (when known) and the market's
/// reward-zone switch. An unfarmed market copies only the link. The text is
/// also what a friend pastes into their own dashboard (`setup_paste`).
pub(super) fn discord_text(url: &str, earned_today: Option<&str>, legs: &[LegRow]) -> String {
    let mut text = format!("```{url}```");
    for (i, leg) in legs.iter().enumerate() {
        text.push_str(if i == 0 { "\n" } else { "\n\n" });
        text.push_str(&discord_leg(leg));
    }
    let Some(first) = legs.first() else { return text };
    text.push_str("\n> ");
    if let Some(earned) = earned_today {
        text.push_str("Rewards: **`");
        text.push_str(earned);
        text.push_str("`** · ");
    }
    text.push_str(if first.zone_on { "Zone: **yes**" } else { "Zone: **no**" });
    text
}

/// Copy the table's price or status, shares and risk settings without
/// recalculating any of them from the market config or book. Size and depth
/// are exact, not the table's short form: a paste reads them back.
fn discord_leg(leg: &LegRow) -> String {
    let shares = leg
        .shares
        .as_deref()
        .map_or_else(String::new, |s| format!(" ~ `{}`", s.trim_start_matches('~').trim_end_matches(" shares")));
    let state = match (leg.status_label, &leg.price) {
        ("Live", Some(p)) => format!("@`{p}¢`"),
        _ if leg.expired_paused() => "_expired, paused_".to_string(),
        ("Waiting", _) => format!("_{}_", leg.peg.replace('\u{a0}', " ")),
        (label, _) => format!("_{}_", label.to_lowercase()),
    };
    let depth = if leg.min_depth_usd > dec!(0) { usd_full(leg.min_depth_usd) } else { "off".to_string() };
    let vol = match leg.auto_pause_limit.map(|v| v.checked_mul(dec!(100))) {
        None => "vol off".to_string(),
        Some(None) => "—".to_string(),
        Some(Some(cents)) => {
            // The table's label in the leg's tick ("5.0¢") when it is exact.
            let shown = leg.auto_pause.as_ref().map(|(label, _)| label.trim_end_matches('¢'));
            let exact = shown.filter(|s| s.parse::<Decimal>().is_ok_and(|s| s == cents));
            format!("±{}¢", exact.map_or_else(|| cents.normalize().to_string(), str::to_string))
        }
    };
    let expiry = match leg.expires.as_str() {
        "never" => "no expiry".to_string(),
        "expired" => format!("expired <t:{}:R>", leg.expires_at.timestamp()),
        _ => format!("expires <t:{}:R>", leg.expires_at.timestamp()),
    };
    format!(
        "**`{}`{shares} {}** {state}\n> Depth **`{depth}`** · **`{vol}`** · {expiry}",
        usd_full(leg.size_usd),
        discord_escape(&leg.side_label)
    )
}

/// USD with every stored digit and at least the cents, thousands grouped:
/// "$1,050.00", "$5.005", "$0.004". Never rounded.
fn usd_full(v: Decimal) -> String {
    usd_unrounded(v, true)
}

/// USD with every stored digit, thousands grouped, never rounded. A
/// fraction shows at least the cents ("$0.50", "$0.004"); a whole amount
/// shows ".00" only with `cents` ("$1,050" or "$1,050.00").
pub(super) fn usd_unrounded(v: Decimal, cents: bool) -> String {
    let v = v.normalize();
    let int = market_data::fmt_shares(v.trunc());
    let int = int.strip_suffix(".00").unwrap_or(&int);
    let frac = v.fract().abs().to_string();
    match frac.strip_prefix("0.") {
        Some(f) => format!("${int}.{f:0<2}"),
        None if cents => format!("${int}.00"),
        None => format!("${int}"),
    }
}

/// Saved text as literal Discord text: markdown and mention characters get a
/// backslash (so it can't break the bold around it or ping anyone), and line
/// breaks become spaces (so it stays on its line).
fn discord_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\r' | '\n' => out.push(' '),
            '\\' | '*' | '_' | '~' | '|' | '`' | '>' | '<' | '@' => {
                out.push('\\');
                out.push(c);
            }
            _ => out.push(c),
        }
    }
    out
}

/// Polymarket scores a market's two sides together: the weaker side's weight,
/// or a third of the stronger side's if that is more (midpoint 10–90¢ only);
/// so one side alone scores a third (10–90¢) or nothing (outside). Each leg's
/// raw weight becomes that market score.
fn apply_two_sided(legs: &mut [LegRow]) {
    let live: Vec<(String, Decimal)> = legs.iter().filter_map(|l| Some((l.token_id.clone(), l.raw_weight?))).collect();
    for leg in legs.iter_mut() {
        let (Some(w), Some(mid)) = (leg.raw_weight, leg.mid_value) else { continue };
        let other = live.iter().filter(|(t, _)| *t != leg.token_id).map(|(_, w)| *w).max();
        let effective = market_data::effective_weight(mid, w, other);
        leg.weight = Some(pct(effective));
        leg.earns = Some(effective > dec!(0));
        leg.weight_note = match other {
            Some(o) if o > dec!(0) => {
                format!("Two-sided: the weaker side sets the score. This order alone: {}.", pct(w))
            }
            _ if market_data::single_sided_allowed(mid) => format!(
                "One-sided: Polymarket divides the score by 3. This order alone: {}. Farm both sides for full weight.",
                pct(w)
            ),
            _ => "One-sided orders earn nothing while the midpoint is under 10¢ or over 90¢. Farm both sides."
                .to_string(),
        };
    }
}

/// A leg the engine paused because Polymarket said there wasn't enough balance
/// for its order (`engine::placer::low_balance`) says so instead of "Paused",
/// but never while an order may still be on the book ("Pausing").
fn with_low_balance(mut row: LegRow, low: bool) -> LegRow {
    if low && row.status_label == "Paused" {
        row.status_label = "No balance";
        row.status_class = "warn";
        row.status_title = "Paused: Polymarket said there isn't enough balance for this order. Add funds or lower \
                            the size, then Resume.";
    }
    row
}

/// A leg the engine is holding off the book under Polymarket's two-sided rule
/// (`engine::pairing`) says so instead of the generic "Waiting".
fn with_pair_wait(mut row: LegRow, wait: Option<PairWait>) -> LegRow {
    if row.status_label != "Waiting" {
        return row;
    }
    match wait {
        Some(PairWait::OtherSide) => {
            row.status_title = "Waiting for the other side: below 10¢ or above 90¢ Polymarket only rewards both \
                                sides together, so both orders go up at once.";
        }
        Some(PairWait::NoOtherSide) => {
            row.status_label = "Needs both sides";
            row.status_class = "warn";
            row.status_title = "Not quoting: below 10¢ or above 90¢ Polymarket only rewards both sides together, \
                                and only this side is farmed. Farm the other side too to earn here.";
        }
        None => {}
    }
    row
}

enum QuoteDetail {
    NoBid,
    Target { target: Decimal, depth: Decimal, resting: Option<Decimal> },
}

impl QuoteDetail {
    fn sample(s: &AppState, c: &MarketConfig) -> Option<Self> {
        if c.paused {
            return None;
        }
        let resting = match s.order_status.get(&c.id) {
            Some(OrderStatus::Live { price, .. }) => Some(*price),
            None | Some(OrderStatus::Idle) if !s.pair_wait.contains_key(&c.id) => None,
            _ => return None,
        };
        let Some((book, bid)) = s.books.get(&c.token_id).and_then(|b| b.best_bid.map(|bid| (b, bid))) else {
            return resting.is_none().then_some(Self::NoBid);
        };
        let target = snapped_target(c, bid).filter(|p| *p > Decimal::ZERO)?;
        let min_depth = c.min_depth_between;
        if resting.is_some_and(|price| price >= target) || (resting.is_none() && min_depth <= Decimal::ZERO) {
            return None;
        }
        let depth = if min_depth > Decimal::ZERO {
            let own = own_orders(s, &c.token_id);
            let depth = book.others_depth_between(target, bid, &own);
            // A lower bid has at least the target's depth; check it only if the target is short.
            if depth < min_depth && resting.is_some_and(|p| book.others_depth_between(p, bid, &own) < min_depth) {
                return None;
            }
            depth
        } else {
            Decimal::ZERO
        };
        (resting.is_some() || depth < min_depth).then_some(Self::Target { target, depth, resting })
    }

    fn label(&self, c: &MarketConfig, status: &str) -> Option<String> {
        let cents = |p| market_data::exact_cents(p, c.tick_size);
        match (self, status) {
            (Self::NoBid, "Waiting") => Some("Waiting for the order book".into()),
            (Self::Target { target, depth, resting: None }, "Waiting") => {
                let (ahead, needs) = depth_amounts(*depth, c.min_depth_between);
                Some(format!("Only {ahead} ahead at {}¢, needs {needs}", cents(*target)))
            }
            (Self::Target { target, depth, resting: Some(price) }, "Live") => {
                let (price, target) = (cents(*price), cents(*target));
                if *depth >= c.min_depth_between {
                    return Some(format!("Resting at {price}¢ — your price is {target}¢"));
                }
                let (ahead, needs) = depth_amounts(*depth, c.min_depth_between);
                Some(format!("Resting at {price}¢ — your price {target}¢ has {ahead} ahead, needs {needs}"))
            }
            _ => None,
        }
    }
}

/// The depth ahead and the depth needed, in the page's money format. Two
/// different amounts that compact to the same text ("$225.0k" for $224,960
/// and $225,000) are shown exactly, so the pair never reads as met.
pub(super) fn depth_amounts(depth: Decimal, needs: Decimal) -> (String, String) {
    let (ahead, needed) = (usd(depth), usd(needs));
    // Only compact amounts ($1,000 and up) can collide; below that `usd` already shows cents.
    if ahead == needed && depth != needs && depth.min(needs) >= Decimal::ONE_THOUSAND {
        (usd_exact(depth), usd_exact(needs))
    } else {
        (ahead, needed)
    }
}

fn snapped_target(c: &MarketConfig, best_bid: Decimal) -> Option<Decimal> {
    let raw = best_bid.checked_sub(c.distance)?;
    // `snap_to_tick` divides by the tick unchecked; a zero tick it returns as is.
    if c.tick_size != Decimal::ZERO {
        raw.checked_div(c.tick_size)?;
    }
    Some(TokenBook::snap_to_tick(raw, c.tick_size))
}

/// Shares behind a leg's USD size, as the engine would compute them
/// (`Executor::shares_from_usd`: size / price, 2dp). Uses the live order's
/// price when there is one; otherwise estimates the next bid from the book
/// (best bid − distance, snapped down to a tick) and prefixes "~". `None`
/// (no count shown) without a usable price or when the saved values are too
/// large to compute it.
fn shares_label(c: &MarketConfig, live_price: Option<Decimal>, best_bid: Option<Decimal>) -> Option<String> {
    let (price, estimated) = match (live_price, best_bid) {
        (Some(p), _) => (p, false),
        (None, Some(bb)) => (snapped_target(c, bb)?, true),
        _ => return None,
    };
    if price <= dec!(0) {
        return None;
    }
    let shares = c.order_size.checked_div(price)?.round_dp(0);
    Some(format!("{}{shares} shares", if estimated { "~" } else { "" }))
}

pub(super) fn leg_row(
    c: &MarketConfig,
    slot: usize,
    status: Option<&OrderStatus>,
    top: Option<&(Option<Decimal>, Option<Decimal>)>,
    max_spread: Option<Decimal>,
    scoring: &HashMap<String, bool>,
) -> LegRow {
    let mid = match top {
        Some((Some(b), Some(a))) => Some((*b + *a) / dec!(2)),
        _ => None,
    };
    let now = Utc::now();
    let expired = c.expires_at <= now;
    let expires = until_from(c.expires_at, now);
    let (status_label, status_class, live) = if c.paused {
        match status {
            // Paused, but an order is still (or may soon be) on the book until
            // Polymarket confirms the cancel.
            Some(OrderStatus::Live { .. } | OrderStatus::Placing { .. } | OrderStatus::Cancelling { .. }) => {
                ("Pausing", "busy", None)
            }
            // Expired wins over Paused: Renew is offered only on an Expired leg.
            _ if expired => ("Expired", "expired", None),
            _ => ("Paused", "paused", None),
        }
    } else {
        match status {
            Some(OrderStatus::Live { order_id, price }) => ("Live", "live", Some((order_id.clone(), *price))),
            Some(OrderStatus::Placing { .. }) => ("Placing", "busy", None),
            Some(OrderStatus::Cancelling { .. }) => ("Cancelling", "busy", None),
            _ if expired => ("Expired", "expired", None),
            _ => ("Waiting", "idle", None),
        }
    };
    let status_title = match status_label {
        "Paused" => "Paused: no order. Resume to place orders again. If the engine paused it, Activity says why.",
        "Pausing" => "Paused: cancelling the order, waiting for Polymarket to confirm the cancel.",
        "Live" => "Your order is resting on the book.",
        "Placing" => "Placing the order on Polymarket…",
        "Cancelling" => "Cancelling the order: waiting for Polymarket to confirm the cancel.",
        "Expired" if c.paused => {
            "Expired and paused: no order. Renew moves the expiry; it stays paused until you Resume."
        }
        "Expired" => {
            "Expired: no order. Renew it from the Expires column, or set a new expiry in Edit, to place orders again."
        }
        _ => "No order right now: waiting until your depth and price conditions are met.",
    };
    // Prices in the leg's tick decimals, never cut short.
    let leg_cents = |p: Decimal| market_data::exact_cents(p, c.tick_size);
    let (price, dmid, in_zone, raw_weight, is_scoring) = match (&live, mid) {
        (Some((oid, p)), Some(m)) => {
            let w = max_spread.map(|v| market_data::score_weight(m, *p, v));
            (Some(leg_cents(*p)), Some(leg_cents(m - *p)), w.map(|w| w > dec!(0)), w, scoring.get(oid).copied())
        }
        (Some((oid, p)), None) => (Some(leg_cents(*p)), None, None, None, scoring.get(oid).copied()),
        _ => (None, None, None, None, None),
    };
    LegRow {
        id: c.id.clone(),
        paused: c.paused,
        side_label: c.token_label.clone(),
        side_class: if slot == 0 { "a" } else { "b" },
        status_label,
        status_class,
        status_title,
        quote_detail: None,
        price,
        mid: mid.map(leg_cents),
        dmid,
        in_zone,
        // Set by `apply_two_sided` once the market's other leg is known.
        weight: raw_weight.map(pct),
        weight_note: String::new(),
        scoring: is_scoring,
        // A no-break space keeps "below bid" together, so a narrow column
        // wraps as "1¢ / below bid" rather than three lines.
        peg: checked_cents(c.distance, c.tick_size).map_or_else(|| "—".to_string(), |d| format!("{d}¢ below\u{a0}bid")),
        size: usd(c.order_size),
        shares: shares_label(c, live.as_ref().map(|(_, p)| *p), top.and_then(|(b, _)| *b)),
        min_depth: if c.min_depth_between > dec!(0) { usd(c.min_depth_between) } else { "—".to_string() },
        expires,
        expires_title: c.expires_at.format("%b %-d, %Y %H:%M UTC").to_string(),
        last_call: last_call(c.expires_at, now),
        whale: WhaleCheck::Unknown(Missing::Asking),
        renew: None,
        auto_pause: c.max_volatility.map(|v| {
            let limit = checked_cents(v, c.tick_size).map_or_else(|| "—".to_string(), |l| format!("{l}¢"));
            (limit, auto_pause_title(v, c.benchmark_bid, c.tick_size))
        }),
        zone_on: false,
        size_usd: c.order_size,
        min_depth_usd: c.min_depth_between,
        auto_pause_limit: c.max_volatility,
        expires_at: c.expires_at,
        token_id: c.token_id.clone(),
        tick_size: c.tick_size,
        top: top.copied(),
        mid_value: mid,
        raw_weight,
        earns: in_zone,
    }
}

// ── Overview ─────────────────────────────────────────────────────────────────

#[derive(Template)]
#[template(path = "index.html")]
struct OverviewTemplate {
    shell: Shell,
    st: EngineStatus,
    has_wallet: bool,
    rows: Vec<MarketRow>,
    alerts: Vec<AlertView>,
}

pub async fn overview(State(state): State<WebState>, session: Session) -> Html<String> {
    let st = engine_status(&state).await;
    let rows = build_rows(&state).await;
    render(&OverviewTemplate {
        shell: shell(&session, "overview").await,
        st,
        has_wallet: state.store.has_wallet(),
        rows,
        alerts: recent_views(&state, 6).await,
    })
}

#[derive(Template)]
#[template(path = "_overview_rewards.html")]
struct OverviewRewardsTemplate {
    error: Option<String>,
    /// The 7D / 30D / All chart once the payouts are in.
    chart: Option<Chart>,
    /// While the payouts are on their way: "—" for each figure.
    rewards_yesterday: String,
    rewards_7d: String,
    rewards_30d: String,
    /// The payouts show "—" while new ones are on their way: look again soon
    /// rather than at the next 30 s poll.
    repoll: bool,
}

/// GET /overview/rewards — the payouts chart (7D, 30D, All) with yesterday and
/// the last 7 / 30 days.
/// Polled every 30 s, as the Yesterday tile is (it costs no extra request:
/// both read the same cache, which asks Polymarket at most once a TTL), so a
/// stale value it showed is replaced once its refresh lands, and the poll
/// (re-fired on return to a hidden tab) recovers a missed quick re-look.
pub async fn overview_rewards(State(state): State<WebState>, Query(q): Query<CardQuery>) -> Response {
    let payouts = state.wallet_address().map(|user| {
        let owner = user.clone();
        (user, move || fetch_payouts(owner))
    });
    // One read of the clock, so today's figure and the last paid day stay a
    // day apart across midnight UTC. The card polls every 30 s, which keeps
    // its Now point as fresh as the figure.
    let today = Utc::now().date_naive();
    // The card names only the day before in its readout (no days-back lines).
    let (executor, readings) = tokio::join!(state.engine_handle.get(), super::rewards::today_read(&state, today, 1));
    let executor = executor.map(|(e, _)| e);
    let so_far =
        rewards_read_on(&state, &today.to_string(), executor.map(|e| move || fetch_entries_on(e, today))).value();
    let card = overview_rewards_read(
        &state.caches.reward_payouts,
        payouts,
        today,
        so_far,
        readings.as_ref(),
        q.have.as_deref(),
    );
    match card.await {
        Some(html) => html.into_response(),
        // htmx swaps nothing on a 204: the card stays as it is.
        None => StatusCode::NO_CONTENT.into_response(),
    }
}

/// The Overview card's poll names the chart it shows (its `data-key`).
#[derive(Default, Deserialize)]
pub struct CardQuery {
    have: Option<String>,
}

/// [`overview_rewards_read`] without the Today range.
#[cfg(test)]
async fn overview_rewards_from<F, Fut>(
    cache: &Arc<TtlCache<Vec<portfolio::Activity>>>,
    payouts: Option<(String, F)>,
    today: NaiveDate,
    so_far: Option<Decimal>,
    have: Option<&str>,
) -> Option<Html<String>>
where
    F: FnOnce() -> Fut + Send + 'static,
    Fut: Future<Output = eyre::Result<Vec<portfolio::Activity>>> + Send + 'static,
{
    overview_rewards_read(cache, payouts, today, so_far, None, have).await
}

/// [`overview_rewards`] from `cache`, reading the payouts of the wallet
/// `payouts` names with its fetch (`None` without a wallet), on the UTC day
/// `today` with today's figure so far and its readings (the Today range,
/// when given). `None` when the card already shows that chart (`have` is its
/// key), so a 30 s poll sends nothing new.
async fn overview_rewards_read<F, Fut>(
    cache: &Arc<TtlCache<Vec<portfolio::Activity>>>,
    payouts: Option<(String, F)>,
    today: NaiveDate,
    so_far: Option<Decimal>,
    readings: Option<&rewards_chart::TodayRead>,
    have: Option<&str>,
) -> Option<Html<String>>
where
    F: FnOnce() -> Fut + Send + 'static,
    Fut: Future<Output = eyre::Result<Vec<portfolio::Activity>>> + Send + 'static,
{
    // As the Yesterday tile reads them, so the two never disagree: never
    // payouts too old to show, even when their refresh fails, and never
    // waiting for them.
    let read = match payouts {
        Some((user, fetch)) => payouts_read(cache, &user, fetch),
        None => return Some(render(&OverviewRewardsTemplate::failed(NO_WALLET_PAYOUTS.to_string()))),
    };
    let dash = || "—".to_string();
    Some(render(&match read {
        Capped::Value(days) => {
            let chart = rewards_chart::chart_with_readings(
                &days,
                today - chrono::Duration::days(1),
                rewards_chart::Surface::Overview,
                so_far,
                readings,
            );
            if have == Some(chart.key.as_str()) {
                return None;
            }
            OverviewRewardsTemplate {
                error: None,
                chart: Some(chart),
                rewards_yesterday: String::new(),
                rewards_7d: String::new(),
                rewards_30d: String::new(),
                repoll: false,
            }
        }
        Capped::Pending => OverviewRewardsTemplate {
            error: None,
            chart: None,
            rewards_yesterday: dash(),
            rewards_7d: dash(),
            rewards_30d: dash(),
            repoll: true,
        },
        Capped::Unavailable => {
            OverviewRewardsTemplate::failed("Couldn't load payouts: Polymarket didn't answer.".to_string())
        }
    }))
}

impl OverviewRewardsTemplate {
    fn failed(error: String) -> Self {
        OverviewRewardsTemplate {
            error: Some(error),
            chart: None,
            rewards_yesterday: String::new(),
            rewards_7d: String::new(),
            rewards_30d: String::new(),
            repoll: false,
        }
    }
}

#[derive(Template)]
#[template(path = "_overview_book.html")]
struct OverviewBookTemplate {
    rows: Vec<MarketRow>,
}

/// GET /overview/book — "Your book" panel, refreshed on state events.
pub async fn overview_book(State(state): State<WebState>) -> Html<String> {
    render(&OverviewBookTemplate { rows: build_rows(&state).await })
}

#[derive(Template)]
#[template(path = "_overview_kpis.html")]
struct KpisTemplate {
    running: bool,
    balance: Option<String>,
    in_orders: String,
    /// Our bids that may be on the book: live, or being cancelled.
    bids: usize,
    /// Of `bids`, those whose cancel Polymarket hasn't confirmed yet.
    cancelling: usize,
    portfolio_value: Option<String>,
    rewards_today: Option<String>,
    rewards_yesterday: Option<String>,
    markets: usize,
    paused_legs: usize,
    /// A tile shows "—" while its new value is on its way: look again soon
    /// rather than at the next 30 s poll.
    repoll: bool,
}

/// What our bids may have resting on the book: the live ones, plus those whose
/// cancel Polymarket hasn't confirmed yet.
pub(super) struct RestingBids {
    pub usd: Decimal,
    /// Live bids and bids being cancelled.
    pub bids: usize,
    /// Of `bids`, those whose cancel Polymarket hasn't confirmed yet.
    pub cancelling: usize,
}

/// The Overview's "Resting in orders": live bids at the leg's size, plus bids
/// being cancelled.
pub(super) fn resting_bids(s: &AppState) -> RestingBids {
    let (usd, bids, cancelling) =
        s.configs.iter().fold((dec!(0), 0, 0), |(sum, n, k), c| match s.order_status.get(&c.id) {
            Some(OrderStatus::Live { .. }) => (sum + c.order_size, n + 1, k),
            // Only a confirmed cancel counts as cancelled: until then the order
            // may still rest, at what it was sent for (an Edit may have changed
            // the leg's size since), or at the leg's size with no such record.
            Some(OrderStatus::Cancelling { order_id, .. }) => {
                (sum + s.placed_orders.get(order_id).map_or(c.order_size, |o| o.usd), n + 1, k + 1)
            }
            _ => (sum, n, k),
        });
    RestingBids { usd, bids, cancelling }
}

/// GET /overview/kpis — account numbers (lazy: balance / value / today's
/// rewards are network reads, each cached).
pub async fn overview_kpis(State(state): State<WebState>) -> Html<String> {
    let executor = state.engine_handle.get().await.map(|(e, _)| e);
    kpis(&state, executor.map(|e| move || fetch_today_entries(e))).await
}

/// The wallet's positions value from the Data API, within the account time limit.
async fn positions_value(owner: String) -> eyre::Result<Decimal> {
    tokio::time::timeout(ACCOUNT_TIMEOUT, portfolio::value(&owner)).await.map_err(|_| eyre::eyre!("timeout"))?
}

/// The Overview's positions value from its cache without waiting (the status
/// strip never waits for the network): see [`Capped`].
pub(super) fn positions_value_read(state: &WebState) -> Capped<Decimal> {
    let Some(user) = state.wallet_address() else {
        return Capped::Unavailable;
    };
    let owner = user.clone();
    state.caches.value.get_swr_capped(&user, move || positions_value(owner))
}

/// Today's rewards total, reading today's entries with `fetch_today`: `None`
/// when the engine isn't running. They come from a slow call: this gives the
/// cached total and refreshes it in the background, so nothing waits for it.
/// A total too old to show (after hours away, nothing refreshed it) is none
/// until the new one lands.
pub(super) fn rewards_today_read<F, Fut>(state: &WebState, fetch_today: Option<F>) -> Capped<Decimal>
where
    F: FnOnce() -> Fut + Send + 'static,
    Fut: Future<Output = eyre::Result<Arc<Vec<UserRewardsEarningResponse>>>> + Send + 'static,
{
    rewards_read_on(state, &today_key(), fetch_today)
}

/// [`rewards_today_read`] for the UTC day whose cache key is `key` (the
/// date), reading its entries with `fetch`, unless the today sampler fetches
/// them (`Caches::fed_entries`).
pub(super) fn rewards_read_on<F, Fut>(state: &WebState, key: &str, fetch: Option<F>) -> Capped<Decimal>
where
    F: FnOnce() -> Fut + Send + 'static,
    Fut: Future<Output = eyre::Result<Arc<Vec<UserRewardsEarningResponse>>>> + Send + 'static,
{
    let cache = &state.caches.reward_markets;
    match fetch {
        Some(fetch) => state.caches.fed_entries(key).unwrap_or_else(|| cache.get_swr_capped(key, fetch)),
        // The engine has never run in this process, so nothing old is cached.
        None => cache.peek(key).map_or(Capped::Unavailable, |(v, _)| Capped::Value(v)),
    }
    .map(|entries| total_earned(&entries))
}

/// The Overview's KPI tiles, reading today's rewards with `fetch_today`:
/// `None` when the engine isn't running.
async fn kpis<F, Fut>(state: &WebState, fetch_today: Option<F>) -> Html<String>
where
    F: FnOnce() -> Fut + Send + 'static,
    Fut: Future<Output = eyre::Result<Arc<Vec<UserRewardsEarningResponse>>>> + Send + 'static,
{
    let value = state.wallet_address().map(|user| {
        let owner = user.clone();
        (user, move || positions_value(owner))
    });
    kpis_with(state, fetch_today, value).await
}

/// [`kpis`], reading the positions value of the wallet `value` names with its
/// fetch: `None` without a wallet.
async fn kpis_with<F, Fut, V, VFut>(
    state: &WebState,
    fetch_today: Option<F>,
    value: Option<(String, V)>,
) -> Html<String>
where
    F: FnOnce() -> Fut + Send + 'static,
    Fut: Future<Output = eyre::Result<Arc<Vec<UserRewardsEarningResponse>>>> + Send + 'static,
    V: FnOnce() -> VFut + Send + 'static,
    VFut: Future<Output = eyre::Result<Decimal>> + Send + 'static,
{
    let resting = resting_bids(&*state.engine.read().await);
    let running = fetch_today.is_some();
    let balance = balance_read(state).await;

    // As the status strip reads it: never a value too old to show, even when
    // its refresh fails, and never waiting for one.
    let value = value.map_or(Capped::Unavailable, |(user, fetch)| state.caches.value.get_swr_capped(&user, fetch));
    let today = rewards_today_read(state, fetch_today);
    let yesterday = yesterday_payout_swr(state);
    let repoll = balance.is_pending() || today.is_pending() || yesterday.is_pending() || value.is_pending();
    let st = engine_status(state).await;

    render(&KpisTemplate {
        running,
        balance: balance.value().map(usd_exact),
        in_orders: usd(resting.usd),
        bids: resting.bids,
        cancelling: resting.cancelling,
        portfolio_value: value.value().map(usd),
        rewards_today: today.value().map(money),
        rewards_yesterday: yesterday.value().map(money),
        markets: st.markets,
        paused_legs: st.paused_legs,
        repoll,
    })
}

pub struct FillRow {
    pub ts_iso: String,
    pub time: String,
    pub title: String,
    pub slug: String,
    pub side: String,
    pub outcome: String,
    pub size: String,
    pub price: String,
    pub usdc: String,
    /// On a market this bot is farming — i.e. one of OUR resting bids got hit.
    pub tracked: bool,
}

pub(super) fn fill_rows(acts: &[portfolio::Activity], tracked: &[String], limit: usize) -> Vec<FillRow> {
    acts.iter()
        .filter(|a| a.kind == "TRADE")
        .take(limit)
        .map(|a| {
            let ts = DateTime::<Utc>::from_timestamp(a.timestamp, 0).unwrap_or_else(Utc::now);
            FillRow {
                ts_iso: ts.to_rfc3339(),
                time: ts.format("%b %-d %H:%M").to_string(),
                title: a.title.clone(),
                slug: a.slug.clone(),
                side: a.side.clone(),
                outcome: a.outcome.clone(),
                size: market_data::fmt_shares(a.size),
                price: cents(a.price),
                usdc: money(a.usdc_size),
                tracked: tracked.iter().any(|c| c.eq_ignore_ascii_case(&a.condition_id)),
            }
        })
        .collect()
}

/// Recent wallet activity via the Data API, cached: a stale list is shown at
/// once and refreshed in the background.
pub(super) async fn recent_activity(state: &WebState) -> Result<Vec<portfolio::Activity>, String> {
    let user = state.wallet_address().ok_or_else(|| "No wallet configured yet.".to_string())?;
    let owner = user.clone();
    state
        .caches
        .activity
        .get_swr_or_fetch(&user, move || async move {
            tokio::time::timeout(ACCOUNT_TIMEOUT, portfolio::activity(&owner, 100))
                .await
                .map_err(|_| eyre::eyre!("timeout"))?
        })
        .await
        .map_err(|e| load_failed("Could not load activity", &e))
}

/// What the owner reads when `what` ("Could not load positions") failed:
/// the error by [`readable_error`]'s policy. The raw error goes to the log.
pub(super) fn load_failed(what: &str, error: &impl std::fmt::Display) -> String {
    let raw = error.to_string();
    tracing::warn!("{what}: {raw}");
    format!("{what}: {}", readable_error(&raw))
}

#[derive(Template)]
#[template(path = "_fills_table.html")]
struct FillsTemplate {
    rows: Vec<FillRow>,
    error: Option<String>,
    compact: bool,
}

/// GET /overview/fills — recent fills (Data API TRADE activity).
pub async fn overview_fills(State(state): State<WebState>) -> Html<String> {
    let tracked: Vec<String> = state.engine.read().await.configs.iter().map(|c| c.condition_id.clone()).collect();
    match recent_activity(&state).await {
        Ok(acts) => render(&FillsTemplate { rows: fill_rows(&acts, &tracked, 8), error: None, compact: true }),
        Err(e) => render(&FillsTemplate { rows: Vec::new(), error: Some(e), compact: true }),
    }
}

// ── Markets ──────────────────────────────────────────────────────────────────

#[derive(Template)]
#[template(path = "markets.html")]
struct MarketsTemplate {
    shell: Shell,
    has_wallet: bool,
    csrf_token: String,
    rows: Vec<MarketRow>,
    flash: Option<String>,
}

impl MarketsTemplate {
    /// How many farms have a leg in its last call, for the filter's button.
    fn last_call(&self) -> usize {
        self.rows.iter().filter(|r| r.legs.iter().any(|leg| leg.last_call)).count()
    }
}

/// The farms as the Farms table shows them.
async fn farm_rows(state: &WebState) -> Vec<MarketRow> {
    with_renew(state, with_whales(state, build_rows(state).await)).await
}

pub async fn markets(State(state): State<WebState>, session: Session) -> Html<String> {
    let rows = farm_rows(&state).await;
    render(&MarketsTemplate {
        shell: shell(&session, "markets").await,
        has_wallet: state.store.has_wallet(),
        csrf_token: csrf_token(&session).await,
        rows,
        flash: None,
    })
}

#[derive(Template)]
#[template(path = "_markets_table.html")]
struct MarketsTableTemplate {
    csrf_token: String,
    rows: Vec<MarketRow>,
    flash: Option<String>,
}

/// The markets table fragment — target of state-event refreshes and of every
/// row action (which return it re-rendered, with an error banner on failure).
/// An error also goes out as a `pf-error` event (a toast that stays until
/// dismissed): the banner alone is wiped by the next refresh, which a row
/// action usually triggers within a second.
pub(super) async fn render_markets_table(state: &WebState, session: &Session, flash: Option<String>) -> Response {
    let toast = flash.clone();
    with_error_toast(markets_fragment(state, session, flash).await, toast.as_deref())
}

/// The markets table after a bulk action done only in part: `summary` is
/// its banner and goes out as a `pf-warn` event, a "Partly done" toast that
/// stays until dismissed, where [`render_markets_table`]'s error says
/// nothing was done.
pub(super) async fn render_markets_table_partly(state: &WebState, session: &Session, summary: String) -> Response {
    let resp = markets_fragment(state, session, Some(summary.clone())).await;
    with_toast(resp, "pf-warn", &summary)
}

async fn markets_fragment(state: &WebState, session: &Session, flash: Option<String>) -> Response {
    let rows = farm_rows(state).await;
    render(&MarketsTableTemplate { csrf_token: csrf_token(session).await, rows, flash }).into_response()
}

/// Show `msg` as an error toast (HX-Trigger: {"pf-error": …}): a row action's
/// panel is replaced by the next refresh, so a banner alone would vanish.
pub(super) fn with_error_toast(resp: Response, msg: Option<&str>) -> Response {
    match msg {
        Some(msg) => with_toast(resp, "pf-error", msg),
        None => resp,
    }
}

/// Show `msg` as a notice toast (HX-Trigger: {"pf-notice": …}), one that
/// closes on its own: what a bulk action did, when nothing went wrong.
pub(super) fn with_notice_toast(resp: Response, msg: &str) -> Response {
    with_toast(resp, "pf-notice", msg)
}

/// `msg` as the client-side `event` (HX-Trigger: {event: msg}).
fn with_toast(mut resp: Response, event: &str, msg: &str) -> Response {
    let toast = format!(r#"{{"{event}":{}}}"#, ascii_json_string(msg));
    if let Ok(value) = HeaderValue::from_str(&toast) {
        resp.headers_mut().insert("HX-Trigger", value);
    }
    resp
}

/// How a result toast looks: `Pos` closes on its own, `Caution` stays until dismissed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ResultTone {
    Pos,
    Caution,
}

/// A titled result toast (HX-Trigger: {"pf-result": {"title", "body", "tone"}}).
pub(super) fn with_result_toast(mut resp: Response, title: &str, body: &str, tone: ResultTone) -> Response {
    let tone = match tone {
        ResultTone::Pos => "pos",
        ResultTone::Caution => "caution",
    };
    let toast = format!(
        r#"{{"pf-result":{{"title":{},"body":{},"tone":"{tone}"}}}}"#,
        ascii_json_string(title),
        ascii_json_string(body)
    );
    if let Ok(value) = HeaderValue::from_str(&toast) {
        resp.headers_mut().insert("HX-Trigger", value);
    }
    resp
}

/// One market's row as the Markets table shows it (the market page's panel).
pub(super) async fn market_row(state: &WebState, condition_id: &str) -> Option<MarketRow> {
    build_rows(state).await.into_iter().find(|r| r.condition_id == condition_id)
}

/// A JSON string literal using only ASCII (anything else as `\uXXXX`), since an
/// HTTP header can only carry visible ASCII.
fn ascii_json_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            ' '..='~' => out.push(c),
            _ => {
                let mut units = [0u16; 2];
                for u in c.encode_utf16(&mut units) {
                    out.push_str(&format!("\\u{u:04x}"));
                }
            }
        }
    }
    out.push('"');
    out
}

pub async fn markets_table(State(state): State<WebState>, session: Session) -> Response {
    render_markets_table(&state, &session, None).await
}

#[cfg(test)]
mod tests {
    use super::super::whales::Whale;
    use super::*;

    fn fill_html(size: Decimal, usdc_size: Decimal, compact: bool) -> String {
        let activity = serde_json::from_value(serde_json::json!({
            "type": "TRADE", "side": "BUY", "outcome": "Yes", "price": "0.25",
            "size": size, "usdc_size": usdc_size,
        }))
        .unwrap();
        FillsTemplate { rows: fill_rows(&[activity], &[], 1), error: None, compact }.render().unwrap()
    }

    #[test]
    fn fill_sizes_show_full_share_counts() {
        for (size, expected) in [
            (dec!(12.99), "12.99"),
            (dec!(16013.5), "16,013.50"),
            (dec!(12.995), "13.00"),
            (dec!(0), "0.00"),
            (dec!(-12.995), "-13.00"),
        ] {
            let activity = fill_html(size, dec!(1), false);
            assert!(activity.contains(&format!("<td class=\"num\">{expected}</td>")), "{size}: {activity}");
            let recent = fill_html(size, dec!(1), true);
            assert!(recent.contains(&format!(">BUY</span> {expected} Yes")), "{size}: {recent}");
        }
    }

    #[test]
    fn fill_amounts_round_to_cents() {
        for (usdc, expected) in [
            (dec!(3.249), "$3.25"),
            (dec!(3.245), "$3.25"),
            (dec!(999.995), "$1000.00"),
            (dec!(0), "$0.00"),
            (dec!(-3.245), "$-3.25"),
        ] {
            for compact in [false, true] {
                let html = fill_html(dec!(1), usdc, compact);
                assert!(html.contains(&format!("<td class=\"num\">{expected}</td>")), "{usdc}: {html}");
            }
        }
    }

    #[tokio::test]
    async fn quote_details_render_on_farms_and_in_position() {
        use crate::engine::orderbook::TokenBook;
        use crate::engine::test_support::{env, leg};
        use std::sync::Arc;

        let mut c = leg("quote", dec!(0.01));
        c.distance = dec!(0.007); // 16¢ less 0.7¢ snaps down to 15¢.
        c.min_depth_between = dec!(250);
        let e = env(vec![c.clone()]);
        let store = crate::creds::CredentialStore::open(e.dir.join("data")).unwrap();
        let state = WebState::new(Arc::new(store), Arc::clone(&e.state));
        let session = Session::new(None, Arc::new(state.sessions.clone()), None);
        let live = |price| OrderStatus::Live { order_id: "live".into(), price };
        let thin = "Only $73.00 ahead at 15¢, needs $250.00";
        let resting = "Resting at 14¢ — your price 15¢ has $73.00 ahead, needs $250.00";
        let cases = [
            ("thin", Some(dec!(0.16)), dec!(2000), false, OrderStatus::Idle, Some(thin)),
            ("zone waiting", Some(dec!(0.16)), dec!(2000), true, OrderStatus::Idle, Some(thin)),
            ("pair waiting", Some(dec!(0.16)), dec!(2000), true, OrderStatus::Idle, None),
            ("pair missing", Some(dec!(0.16)), dec!(2000), true, OrderStatus::Idle, None),
            (
                "fractional",
                Some(dec!(0.16)),
                dec!(3103.75),
                false,
                OrderStatus::Idle,
                Some("Only $249.60 ahead at 15¢, needs $250.00"),
            ),
            ("no book", None, dec!(0), false, OrderStatus::Idle, Some("Waiting for the order book")),
            ("no best bid", None, dec!(1), false, OrderStatus::Idle, Some("Waiting for the order book")),
            ("zone on", Some(dec!(0.16)), dec!(2000), true, live(dec!(0.14)), Some(resting)),
            ("zone off", Some(dec!(0.16)), dec!(2000), false, live(dec!(0.14)), Some(resting)),
            ("unsafe resting", Some(dec!(0.16)), dec!(2000), true, live(dec!(0.14)), None),
            ("at target", Some(dec!(0.16)), dec!(2000), true, live(dec!(0.15)), None),
            (
                "below target with enough depth",
                Some(dec!(0.16)),
                dec!(4000),
                true,
                live(dec!(0.14)),
                Some("Resting at 14¢ — your price is 15¢"),
            ),
            ("safe waiting", Some(dec!(0.16)), dec!(4000), true, OrderStatus::Idle, None),
            ("paused", Some(dec!(0.16)), dec!(2000), true, OrderStatus::Idle, None),
            ("low balance", Some(dec!(0.16)), dec!(2000), true, OrderStatus::Idle, None),
            ("expired", None, dec!(0), false, OrderStatus::Idle, None),
        ];
        let mut mismatches = Vec::new();
        // Keep the current-thread test from yielding to the existing Gamma cache refresh.
        tokio::task::unconstrained(async {
            for (case, best_bid, shares, zone_on, status, expected) in cases {
                let reason = match case {
                    "pair waiting" => Some("Waiting for the other side:"),
                    "pair missing" => Some("Not quoting: below 10¢ or above 90¢"),
                    "low balance" => Some("Paused: Polymarket said there isn"),
                    _ => expected,
                };
                {
                    let mut s = e.state.write().await;
                    s.configs[0].paused = matches!(case, "paused" | "low balance");
                    s.low_balance_paused.clear();
                    if case == "low balance" {
                        s.low_balance_paused.insert(c.id.clone());
                    }
                    s.pair_wait.clear();
                    match case {
                        "pair waiting" => s.pair_wait.insert(c.id.clone(), PairWait::OtherSide),
                        "pair missing" => s.pair_wait.insert(c.id.clone(), PairWait::NoOtherSide),
                        _ => None,
                    };
                    s.configs[0].expires_at =
                        if case == "expired" { c.expires_at - chrono::Duration::days(2) } else { c.expires_at };
                    s.order_status.insert(c.id.clone(), status);
                    s.zone_fallback.clear();
                    if zone_on {
                        s.zone_fallback.insert(c.condition_id.clone());
                    }
                    s.books.clear();
                    if shares > dec!(0) {
                        let mut bids: HashMap<_, _> = best_bid.into_iter().map(|bid| (bid, shares)).collect();
                        // $73 at the best bid, plus $177 (or $176.85) one tick lower.
                        match case {
                            "zone on" | "zone off" => bids.insert(dec!(0.15), dec!(1180)),
                            "unsafe resting" => bids.insert(dec!(0.15), dec!(1179)),
                            _ => None,
                        };
                        s.books.insert(c.token_id.clone(), TokenBook { best_bid, bids, ..TokenBook::default() });
                    }
                    // This confirmed cancel is still visible in the feed at the best bid.
                    s.placed_orders.insert("cancelled".into(), placed(dec!(0.16), dec!(247)));
                }
                let farms = render_markets_table(&state, &session, None).await;
                let position =
                    super::super::markets::render_position(&state, &session, &c.condition_id, "", None, None).await;
                for (surface, response) in [("Farms", farms), ("position", position)] {
                    let bytes = axum::body::to_bytes(response.into_body(), 1 << 20).await.unwrap();
                    let html = std::str::from_utf8(&bytes).unwrap();
                    let actual = html
                        .split_once("class=\"quote-detail\">")
                        .and_then(|(_, rest)| rest.split_once('<'))
                        .map(|(detail, _)| detail);
                    if let Some(reason) = reason {
                        if !html.contains(&format!("title=\"{reason}")) {
                            mismatches.push((case, surface, "tooltip", Some(reason), actual.map(str::to_owned)));
                        }
                    }
                    // Farms gives the reason only in the status pill's title.
                    let visible = if surface == "Farms" { None } else { expected };
                    if actual != visible {
                        mismatches.push((case, surface, "detail", visible, actual.map(str::to_owned)));
                    }
                }
            }
        })
        .await;
        assert!(mismatches.is_empty(), "wrong visible quote details: {mismatches:#?}");
    }

    #[test]
    fn zone_tag_shows_on_every_leg_only_when_the_market_switch_is_on() {
        let c = crate::engine::test_support::leg("a", dec!(0.01));
        for on in [false, true] {
            let rows = vec![MarketRow {
                condition_id: c.condition_id.clone(),
                label: c.label.clone(),
                url: c.url.clone(),
                slug: "x".into(),
                max_spread: None,
                all_paused: false,
                zone_on: on,
                alerts: MarketToggles::default(),
                discord: String::new(),
                legs: (0..2).map(|i| leg_row(&c, i, None, None, None, &HashMap::new())).collect(),
            }];
            let html = MarketsTableTemplate { csrf_token: "test".into(), rows, flash: None }.render().unwrap();
            assert_eq!(html.matches(">zone</span>").count(), if on { 2 } else { 0 });
        }
    }

    #[test]
    fn auto_pause_tag_names_the_trigger_prices() {
        assert_eq!(
            auto_pause_title(dec!(0.05), Some(dec!(0.31)), dec!(0.01)),
            "Auto-pauses if the best bid reaches 26¢ or 36¢"
        );
        assert_eq!(
            auto_pause_title(dec!(0.05), Some(dec!(0.03)), dec!(0.01)),
            "Auto-pauses if the best bid reaches 8¢"
        );
        assert_eq!(auto_pause_title(dec!(0.05), None, dec!(0.01)), "Auto-pauses if the best bid moves 5¢ either way");
    }

    #[test]
    fn last_call_is_24_hours_or_less_and_expired() {
        let now = Utc::now();
        for (left, expected) in [
            (chrono::Duration::hours(24), true),
            (chrono::Duration::hours(24) + chrono::Duration::seconds(1), false),
            (chrono::Duration::minutes(1), true),
            (chrono::Duration::zero(), true),
            (chrono::Duration::days(-30), true),
            (chrono::Duration::days(36500), false),
        ] {
            assert_eq!(last_call(now + left, now), expected, "{left}");
        }
    }

    #[test]
    fn until_formats_ranges() {
        assert_eq!(until(Utc::now() - chrono::Duration::minutes(1)), "expired");
        assert_eq!(until(Utc::now() + chrono::Duration::days(36500)), "never");
        assert!(until(Utc::now() + chrono::Duration::hours(50)).starts_with("2d"));
        assert!(until(Utc::now() + chrono::Duration::minutes(90)).starts_with("1h"));
    }

    #[test]
    fn shares_follow_the_live_price_or_estimate_from_the_book() {
        let c = MarketConfig {
            id: "x".into(),
            url: String::new(),
            label: String::new(),
            condition_id: String::new(),
            token_id: String::new(),
            token_label: String::new(),
            tick_size: dec!(0.01),
            distance: dec!(0.02),
            min_depth_between: dec!(0),
            order_size: dec!(100),
            expires_at: Utc::now(),
            paused: false,
            benchmark_bid: None,
            max_volatility: None,
            expiry_told: None,
        };
        // Live at 18c → 100 / 0.18 = 556 shares, exact.
        assert_eq!(shares_label(&c, Some(dec!(0.18)), Some(dec!(0.20))).as_deref(), Some("556 shares"));
        // Not live: best bid 20c − 2c = 18c → same, marked as an estimate.
        assert_eq!(shares_label(&c, None, Some(dec!(0.20))).as_deref(), Some("~556 shares"));
        // Nothing to go on.
        assert_eq!(shares_label(&c, None, None), None);
        // Degenerate price.
        assert_eq!(shares_label(&c, None, Some(dec!(0.02))), None);
    }

    fn leg(id: &str, token: &str, slot: usize, live_price: Option<Decimal>, mid: Decimal) -> LegRow {
        let c = MarketConfig {
            id: id.into(),
            url: String::new(),
            label: String::new(),
            condition_id: "0xabc".into(),
            token_id: token.into(),
            token_label: String::new(),
            tick_size: dec!(0.01),
            distance: dec!(0.01),
            min_depth_between: dec!(0),
            order_size: dec!(100),
            expires_at: Utc::now() + chrono::Duration::days(1),
            paused: live_price.is_none(),
            benchmark_bid: None,
            max_volatility: None,
            expiry_told: None,
        };
        let status = live_price.map(|price| OrderStatus::Live { order_id: format!("o{id}"), price });
        // A 2¢-wide book around `mid`.
        let top = (Some(mid - dec!(0.01)), Some(mid + dec!(0.01)));
        leg_row(&c, slot, status.as_ref(), Some(&top), Some(dec!(4)), &HashMap::new())
    }

    #[test]
    fn a_leg_held_by_the_two_sided_rule_says_why() {
        let idle = |paused: bool| {
            let mut row = leg("y", "yes", 0, None, dec!(0.95));
            if !paused {
                // `leg` pauses a leg without a price; rebuild it unpaused and idle.
                let c = MarketConfig {
                    id: "y".into(),
                    url: String::new(),
                    label: String::new(),
                    condition_id: "0xabc".into(),
                    token_id: "yes".into(),
                    token_label: String::new(),
                    tick_size: dec!(0.01),
                    distance: dec!(0.01),
                    min_depth_between: dec!(0),
                    order_size: dec!(100),
                    expires_at: Utc::now() + chrono::Duration::days(1),
                    paused: false,
                    benchmark_bid: None,
                    max_volatility: None,
                    expiry_told: None,
                };
                row = leg_row(&c, 0, Some(&OrderStatus::Idle), None, None, &HashMap::new());
            }
            row
        };
        assert_eq!(idle(false).status_label, "Waiting");
        let other = with_pair_wait(idle(false), Some(PairWait::OtherSide));
        assert_eq!((other.status_label, other.status_class), ("Waiting", "idle"));
        assert!(other.status_title.starts_with("Waiting for the other side"));
        let lone = with_pair_wait(idle(false), Some(PairWait::NoOtherSide));
        assert_eq!((lone.status_label, lone.status_class), ("Needs both sides", "warn"));
        assert!(lone.status_title.contains("only this side is farmed"));
        // Any other status wins: a paused or live leg keeps its own label.
        let paused = with_pair_wait(idle(true), Some(PairWait::NoOtherSide));
        assert_eq!(paused.status_label, "Paused");
        let live = with_pair_wait(leg("y", "yes", 0, Some(dec!(0.94)), dec!(0.95)), Some(PairWait::OtherSide));
        assert_eq!(live.status_label, "Live");
        assert_eq!(with_pair_wait(idle(false), None).status_title, idle(false).status_title);
        // Paused for lack of funds: says so; only while actually paused.
        let broke = with_low_balance(idle(true), true);
        assert_eq!((broke.status_label, broke.status_class), ("No balance", "warn"));
        assert!(broke.status_title.contains("enough balance") && broke.paused);
        assert_eq!(with_low_balance(idle(false), true).status_label, "Waiting");
        assert_eq!(with_low_balance(idle(true), false).status_label, "Paused");
    }

    #[test]
    fn a_paused_leg_with_an_order_on_the_book_says_pausing() {
        let paused_with = |status: Option<OrderStatus>| {
            let c = MarketConfig {
                id: "y".into(),
                url: String::new(),
                label: String::new(),
                condition_id: "0xabc".into(),
                token_id: "yes".into(),
                token_label: String::new(),
                tick_size: dec!(0.01),
                distance: dec!(0.01),
                min_depth_between: dec!(0),
                order_size: dec!(100),
                expires_at: Utc::now() + chrono::Duration::days(1),
                paused: true,
                benchmark_bid: None,
                max_volatility: None,
                expiry_told: None,
            };
            leg_row(&c, 0, status.as_ref(), None, None, &HashMap::new())
        };
        let cancelling = OrderStatus::Cancelling { order_id: "o1".into(), since: std::time::Instant::now() };
        let live = OrderStatus::Live { order_id: "o1".into(), price: dec!(0.49) };
        let placing = OrderStatus::Placing { price: dec!(0.49) };
        for status in [cancelling, live, placing] {
            let row = paused_with(Some(status.clone()));
            assert_eq!((row.status_label, row.status_class), ("Pausing", "busy"), "{status:?}");
            assert_eq!(
                row.status_title, "Paused: cancelling the order, waiting for Polymarket to confirm the cancel.",
                "{status:?}"
            );
            assert!(row.paused, "the Resume button still shows");
            // Low balance never hides an order that is still on the book.
            assert_eq!(with_low_balance(row, true).status_label, "Pausing", "{status:?}");
        }
        // Only with no order does a paused leg say so.
        for status in [Some(OrderStatus::Idle), None] {
            let row = paused_with(status.clone());
            assert_eq!((row.status_label, row.status_class), ("Paused", "paused"), "{status:?}");
            assert!(row.status_title.starts_with("Paused: no order. Resume to place orders again."), "{status:?}");
        }
    }

    /// A leg paused before it expired, with no order, shows Expired (so it
    /// gets its Renew button) and a paused tag; an order still on the book
    /// keeps it Pausing, and low balance never hides the expiry.
    #[test]
    fn a_paused_leg_past_its_expiry_shows_expired_and_paused() {
        let row = |paused: bool, expired: bool, status: Option<&OrderStatus>| {
            let expires_at =
                if expired { Utc::now() - chrono::Duration::hours(1) } else { Utc::now() + chrono::Duration::days(1) };
            let c = MarketConfig { paused, expires_at, ..absurd_base() };
            leg_row(&c, 0, status, None, None, &HashMap::new())
        };
        for status in [Some(OrderStatus::Idle), None] {
            let leg = row(true, true, status.as_ref());
            assert_eq!((leg.status_label, leg.status_class), ("Expired", "expired"), "{status:?}");
            assert_eq!(
                leg.status_title,
                "Expired and paused: no order. Renew moves the expiry; it stays paused until you Resume.",
                "{status:?}"
            );
            assert!(leg.paused && leg.expired_paused(), "{status:?}: the Resume button and the paused tag show");
            let broke = with_low_balance(leg, true);
            assert_eq!((broke.status_label, broke.status_class), ("Expired", "expired"), "{status:?}: renew first");
        }
        let cancelling = OrderStatus::Cancelling { order_id: "o1".into(), since: std::time::Instant::now() };
        let live = OrderStatus::Live { order_id: "o1".into(), price: dec!(0.49) };
        let placing = OrderStatus::Placing { price: dec!(0.49) };
        for status in [cancelling, live, placing] {
            let leg = row(true, true, Some(&status));
            assert_eq!((leg.status_label, leg.status_class), ("Pausing", "busy"), "{status:?}");
            assert!(!leg.expired_paused(), "{status:?}");
        }
        let paused = row(true, false, None);
        assert_eq!((paused.status_label, paused.status_class), ("Paused", "paused"));
        assert!(!paused.expired_paused());
        assert_eq!(with_low_balance(row(true, false, None), true).status_label, "No balance");
        let expired = row(false, true, None);
        assert_eq!((expired.status_label, expired.status_class), ("Expired", "expired"));
        assert!(expired.status_title.starts_with("Expired: no order. Renew it") && !expired.expired_paused());
    }

    /// A paused, expired leg copies for Discord as both, and a paste reads
    /// that back as a leg with no bid.
    #[test]
    fn a_paused_expired_leg_copies_as_expired_and_paused() {
        use super::super::setup_paste::parse;
        let expired = |paused: bool| MarketConfig {
            paused,
            token_label: "Yes".into(),
            expires_at: DateTime::UNIX_EPOCH,
            ..absurd_base()
        };
        let row = |c: &MarketConfig| leg_row(c, 0, None, None, None, &HashMap::new());
        let leg = row(&expired(true));
        assert_eq!(
            discord_leg(&leg),
            "**`$100.00` Yes** _expired, paused_\n> Depth **`off`** · **`±5¢`** · expired <t:0:R>"
        );
        assert!(discord_leg(&row(&expired(false))).contains("** _expired_\n"));
        let pasted = parse(&discord_text(DISCORD_URL, None, &[leg])).unwrap();
        assert_eq!((pasted.legs[0].bid_cents, pasted.notes.len()), (None, 0), "{:?}", pasted.notes);
    }

    /// The paused tag next to an Expired pill shows on Overview's book and
    /// the market page's position card as on Farms; a paused leg that has
    /// not expired has none.
    #[test]
    fn overview_and_market_page_tag_a_paused_expired_leg() {
        let tag = r#"<span class="tag" title="Paused: it stays paused after Renew until you Resume">paused</span>"#;
        let row = |expires_at| {
            let mut row = status_row(None);
            let c = MarketConfig { paused: true, expires_at, ..crate::engine::test_support::leg("a", dec!(0.01)) };
            row.legs = vec![leg_row(&c, 0, None, None, None, &HashMap::new())];
            row
        };
        for (expires_at, tagged) in [(DateTime::UNIX_EPOCH, true), (Utc::now() + chrono::Duration::days(1), false)] {
            let book = OverviewBookTemplate { rows: vec![row(expires_at)] }.render().unwrap();
            let position = PositionCard {
                vals: "{}".into(),
                discord: None,
                row: Some(row(expires_at)),
                farmed_tokens: String::new(),
                scoring: None,
                reward_pct: None,
                earnings_today: None,
            }
            .render()
            .unwrap();
            for html in [&book, &position] {
                assert_eq!(html.contains(tag), tagged, "{html}");
                assert_eq!(html.contains(r#"<span class="pill expired""#), tagged, "{html}");
            }
        }
    }

    /// A paused leg's Renew says it stays paused; any other promises it farms again.
    #[test]
    fn renew_on_a_paused_leg_says_it_stays_paused() {
        for (expires, label, what) in
            [("7d", "7d", "expires 7 days from now (your default in Settings)"), ("never", "∞", "remove the expiry")]
        {
            let d = FormDefaults { expires: expires.into(), ..FormDefaults::default() };
            let farms = Renew { label: label.into(), title: format!("Renew: {what}, then farms again") };
            assert_eq!(renew_button(&d, false), Some(farms), "{expires}");
            let stays =
                Renew { label: label.into(), title: format!("Renew: {what}; it stays paused until you Resume") };
            assert_eq!(renew_button(&d, true), Some(stays), "{expires}");
        }
    }

    /// A hand-edited size too large to divide by the price loads paused but
    /// still listed: its row renders with no share count, as for an unknown price.
    #[test]
    fn a_paused_leg_with_a_size_too_large_to_size_shows_no_share_count() {
        let c = MarketConfig {
            id: "y".into(),
            url: String::new(),
            label: String::new(),
            condition_id: "0xabc".into(),
            token_id: "yes".into(),
            token_label: String::new(),
            tick_size: dec!(0.01),
            distance: dec!(0.02),
            min_depth_between: dec!(0),
            order_size: Decimal::from_i128_with_scale(10_i128.pow(28), 0),
            expires_at: Utc::now() + chrono::Duration::days(1),
            paused: true,
            benchmark_bid: None,
            max_volatility: None,
            expiry_told: None,
        };
        // Best bid 12c - 2c = 10c: 1e28 / 0.10 is past Decimal::MAX.
        let top = (Some(dec!(0.12)), Some(dec!(0.14)));
        let row = leg_row(&c, 0, None, Some(&top), Some(dec!(4)), &HashMap::new());
        assert_eq!((row.status_label, row.shares), ("Paused", None));
        assert_eq!(shares_label(&c, Some(dec!(0.10)), None), None);
        // A size that still divides keeps its count.
        let fits = MarketConfig { order_size: Decimal::from_i128_with_scale(10_i128.pow(27), 0), ..c };
        let row = leg_row(&fits, 0, None, Some(&top), Some(dec!(4)), &HashMap::new());
        assert_eq!(row.shares.as_deref(), Some("~10000000000000000000000000000 shares"));
    }

    /// A paused leg with sensible values, a book (best bid 12c) and an
    /// auto-pause limit, for the absurd-value tests to vary.
    fn absurd_base() -> MarketConfig {
        MarketConfig {
            id: "y".into(),
            url: String::new(),
            label: String::new(),
            condition_id: "0xabc".into(),
            token_id: "yes".into(),
            token_label: String::new(),
            tick_size: dec!(0.01),
            distance: dec!(0.02),
            min_depth_between: dec!(0),
            order_size: dec!(100),
            expires_at: Utc::now() + chrono::Duration::days(1),
            paused: true,
            benchmark_bid: Some(dec!(0.5)),
            max_volatility: Some(dec!(0.05)),
            expiry_told: None,
        }
    }

    fn absurd_row(c: &MarketConfig) -> LegRow {
        let top = (Some(dec!(0.12)), Some(dec!(0.14)));
        leg_row(c, 0, None, Some(&top), Some(dec!(4)), &HashMap::new())
    }

    fn big(exp: u32) -> Decimal {
        Decimal::from_i128_with_scale(10_i128.pow(exp), 0)
    }

    #[test]
    fn a_leg_with_sensible_values_renders_peg_shares_and_auto_pause_as_before() {
        let row = absurd_row(&absurd_base());
        assert_eq!(row.peg, "2¢ below\u{a0}bid");
        assert_eq!(row.shares.as_deref(), Some("~1000 shares"));
        assert_eq!(
            row.auto_pause,
            Some(("5¢".to_string(), "Auto-pauses if the best bid reaches 45¢ or 55¢".to_string()))
        );
    }

    /// Where the tick isn't known (fills, positions, browse) a price is exact,
    /// trailing zeros trimmed, never cut short.
    #[test]
    fn a_price_without_a_tick_keeps_its_digits() {
        let shown: Vec<String> =
            [dec!(0.0459), dec!(0.61), dec!(0.894), dec!(0), dec!(1), dec!(0.452380952)].map(cents).into();
        assert_eq!(shown, ["4.59", "61", "89.4", "0", "100", "45.238"]);
    }

    /// A live leg's price, midpoint and distance from it show the leg's tick
    /// decimals, and a midpoint between ticks keeps the digits it needs.
    #[test]
    fn a_live_legs_prices_carry_its_ticks_decimals() {
        let live = |price| OrderStatus::Live { order_id: "o".into(), price };
        let row = |tick_size, price, top: (Decimal, Decimal)| {
            let c = MarketConfig { tick_size, paused: false, max_volatility: None, ..absurd_base() };
            let top = (Some(top.0), Some(top.1));
            let r = leg_row(&c, 0, Some(&live(price)), Some(&top), Some(dec!(4)), &HashMap::new());
            (r.price.unwrap_or_default(), r.mid.unwrap_or_default(), r.dmid.unwrap_or_default(), r.peg)
        };
        let peg = |s: &str| format!("{s}¢ below\u{a0}bid");
        assert_eq!(
            row(dec!(0.01), dec!(0.61), (dec!(0.64), dec!(0.65))),
            ("61".into(), "64.5".into(), "3.5".into(), peg("2"))
        );
        assert_eq!(
            row(dec!(0.001), dec!(0.45), (dec!(0.454), dec!(0.456))),
            ("45.0".into(), "45.5".into(), "0.5".into(), peg("2.0"))
        );
        assert_eq!(
            row(dec!(0.0001), dec!(0.0455), (dec!(0.0459), dec!(0.0462))),
            ("4.55".into(), "4.605".into(), "0.055".into(), peg("2.00"))
        );
    }

    /// Hand-edited values the forms never produce still render a row: what
    /// can't be shown is a dash or left out, never a panic or a wrong number.
    #[test]
    fn a_leg_with_a_distance_too_large_to_show_renders_a_dash() {
        for distance in [big(27), -big(27)] {
            let row = absurd_row(&MarketConfig { distance, ..absurd_base() });
            assert_eq!((row.status_label, row.peg.as_str()), ("Paused", "—"), "{distance}");
        }
    }

    #[test]
    fn a_leg_whose_next_bid_is_too_large_to_snap_shows_no_share_count() {
        // (best bid - distance) / tick is past Decimal::MAX.
        for (distance, tick_size) in [(-big(25), dec!(0.0001)), (dec!(-10), Decimal::new(1, 28))] {
            let row = absurd_row(&MarketConfig { distance, tick_size, ..absurd_base() });
            assert_eq!((row.status_label, row.shares), ("Paused", None), "{distance} / {tick_size}");
        }
    }

    #[test]
    fn an_auto_pause_limit_too_large_to_show_renders_a_dash_and_no_prices() {
        let row = absurd_row(&MarketConfig { max_volatility: Some(big(27)), ..absurd_base() });
        let (v, title) = row.auto_pause.unwrap_or_default();
        assert_eq!(v, "—");
        assert!(title.starts_with("Auto-pause") && !title.chars().any(|ch| ch.is_ascii_digit()), "{title}");
        // A benchmark too large to show names no trigger prices either.
        let row = absurd_row(&MarketConfig { benchmark_bid: Some(big(27)), ..absurd_base() });
        let (v, title) = row.auto_pause.unwrap_or_default();
        assert_eq!(v, "5¢");
        assert!(title.starts_with("Auto-pause") && !title.chars().any(|ch| ch.is_ascii_digit()), "{title}");
    }

    #[test]
    fn score_follows_the_two_sided_rule() {
        // Yes at mid 50¢, bid 49¢ (1¢ off, zone 4¢): alone ((4−1)/4)² = 56%.
        // No at mid 50¢, bid 48¢ (2¢ off): alone 25%.
        let both =
            || vec![leg("y", "yes", 0, Some(dec!(0.49)), dec!(0.50)), leg("n", "no", 1, Some(dec!(0.48)), dec!(0.50))];

        // Both sides live: the weaker side (25%) sets the score for both.
        let mut legs = both();
        apply_two_sided(&mut legs);
        assert_eq!(legs[0].weight.as_deref(), Some("25%"));
        assert_eq!(legs[1].weight.as_deref(), Some("25%"));
        assert!(legs[0].weight_note.starts_with("Two-sided"));

        // The No leg paused (or deleted): Yes alone scores 56% ÷ 3 = 19%.
        let mut legs = vec![leg("y", "yes", 0, Some(dec!(0.49)), dec!(0.50)), leg("n", "no", 1, None, dec!(0.50))];
        apply_two_sided(&mut legs);
        assert_eq!(legs[0].weight.as_deref(), Some("19%"));
        assert!(legs[0].weight_note.contains("divides the score by 3") && legs[0].weight_note.contains("56%"));
        assert_eq!(legs[1].weight, None, "a paused leg has no score");
        let mut alone = vec![leg("y", "yes", 0, Some(dec!(0.49)), dec!(0.50))];
        apply_two_sided(&mut alone);
        assert_eq!(alone[0].weight.as_deref(), Some("19%"));

        // One-sided with the midpoint under 10¢: nothing.
        let mut low = vec![leg("y", "yes", 0, Some(dec!(0.05)), dec!(0.06))];
        apply_two_sided(&mut low);
        assert_eq!(low[0].weight.as_deref(), Some("0%"));
        assert!(low[0].weight_note.contains("earn nothing"));
    }

    #[test]
    fn toast_messages_are_ascii_json() {
        let s = ascii_json_string("Couldn't cancel — \"quoted\" 5¢ \\ \n");
        assert!(s.is_ascii());
        let back: String = serde_json::from_str(&s).unwrap();
        assert_eq!(back, "Couldn't cancel — \"quoted\" 5¢ \\ \n");
        assert!(HeaderValue::from_str(&format!(r#"{{"pf-error":{s}}}"#)).is_ok());
    }

    #[test]
    fn slug_is_last_segment() {
        assert_eq!(slug_of("https://polymarket.com/event/ev/mk"), "mk");
        assert_eq!(slug_of("https://polymarket.com/event/mk/"), "mk");
    }

    #[test]
    fn daily_rewards_are_whole_dollars_with_separators() {
        assert_eq!(daily_rewards(dec!(0)), "");
        assert_eq!(daily_rewards(dec!(-5)), "");
        assert_eq!(daily_rewards(dec!(0.4)), "<$1");
        assert_eq!(daily_rewards(dec!(313.5)), "$314");
        assert_eq!(daily_rewards(dec!(1904.6)), "$1,905");
        assert_eq!(daily_rewards(dec!(60000)), "$60,000");
        assert_eq!(daily_rewards(dec!(1234567)), "$1,234,567");
    }

    #[test]
    fn usd_exact_has_separators_and_cents_only_when_there_are_some() {
        assert_eq!(usd_exact(dec!(4512.37)), "$4,512.37");
        assert_eq!(usd_exact(dec!(2.675)), "$2.68", "half away from zero, not truncated");
        assert_eq!(usd_exact(dec!(1000)), "$1,000");
        assert_eq!(usd_exact(dec!(1230)), "$1,230");
        assert_eq!(usd_exact(dec!(1325.348)), "$1,325.35");
        assert_eq!(usd_exact(dec!(1000.5)), "$1,000.50");
        assert_eq!(usd_exact(dec!(999.995)), "$1,000");
        assert_eq!(usd_exact(dec!(1234567.891)), "$1,234,567.89");
        assert_eq!(usd_exact(dec!(0)), "$0");
        assert_eq!(usd_exact(dec!(0.004)), "$0");
        assert_eq!(usd_exact(dec!(-1234.5)), "-$1,234.50");
        assert_eq!(usd_exact(dec!(-0.004)), "$0", "no negative zero");
    }

    #[test]
    fn usd_rounds_to_cents_and_compacts_thousands() {
        assert_eq!(usd(dec!(150)), "$150.00", "Size and Depth ahead share one style");
        assert_eq!(usd(dec!(2.675)), "$2.68", "half away from zero, not truncated");
        assert_eq!(usd(dec!(0.004)), "$0.00");
        assert_eq!(usd(dec!(1500)), "$1.5k");
    }

    /// The Overview's "Resting in orders" card, rendered by its handler for
    /// these legs in these states with these orders on record: (amount, the
    /// line under it).
    async fn resting_card(
        legs: Vec<MarketConfig>,
        statuses: Vec<(&str, OrderStatus)>,
        placed: Vec<(&str, crate::engine::ws_manager::PlacedOrder)>,
    ) -> (String, String) {
        use std::sync::Arc;
        let e = crate::engine::test_support::env(legs);
        {
            let mut s = e.state.write().await;
            for (id, st) in statuses {
                s.order_status.insert(id.into(), st);
            }
            for (id, o) in placed {
                s.placed_orders.insert(id.into(), o);
            }
        }
        let store = crate::creds::CredentialStore::open(e.dir.join("data")).unwrap();
        let Html(html) = overview_kpis(State(WebState::new(Arc::new(store), Arc::clone(&e.state)))).await;
        let card = html.split("Resting in orders</div>").nth(1).unwrap();
        let field = |class: &str| {
            let after = card.split(&format!("<div class=\"{class}\">")).nth(1).unwrap();
            after.split("</div>").next().unwrap().trim().to_string()
        };
        (field("v"), field("s"))
    }

    fn placed(price: Decimal, usd: Decimal) -> crate::engine::ws_manager::PlacedOrder {
        crate::engine::ws_manager::PlacedOrder {
            token_id: crate::engine::test_support::TOKEN.into(),
            price,
            usd,
            released_at: None,
        }
    }

    fn cancelling(order_id: &str) -> OrderStatus {
        OrderStatus::Cancelling { order_id: order_id.into(), since: std::time::Instant::now() }
    }

    /// Only a confirmed cancel counts as cancelled: a paused leg whose cancel
    /// Polymarket hasn't confirmed may still have its order on the book, at
    /// what it was sent for (here less than the leg's size, which an Edit
    /// changed since).
    #[tokio::test]
    async fn a_bid_being_cancelled_still_counts_as_resting_in_orders() {
        let mut a = crate::engine::test_support::leg("a", dec!(0.01));
        a.paused = true;
        let card =
            resting_card(vec![a], vec![("a", cancelling("o1"))], vec![("o1", placed(dec!(0.40), dec!(99.99)))]).await;
        assert_eq!(card, ("$99.99".to_string(), "1 bid, 1 being cancelled".to_string()));
    }

    /// A cancel with no record of what its order was sent for still counts,
    /// at the leg's size, as a live bid does.
    #[tokio::test]
    async fn a_bid_being_cancelled_with_no_record_counts_at_the_leg_size() {
        let a = crate::engine::test_support::leg("a", dec!(0.01));
        let card = resting_card(vec![a], vec![("a", cancelling("o1"))], vec![]).await;
        assert_eq!(card, ("$150.00".to_string(), "1 bid, 1 being cancelled".to_string()));
    }

    /// Live bids beside one being cancelled: all are summed and counted.
    #[tokio::test]
    async fn live_bids_and_one_being_cancelled_add_up() {
        let legs = vec![
            crate::engine::test_support::leg("a", dec!(0.01)),
            crate::engine::test_support::leg("b", dec!(0.01)),
            crate::engine::test_support::leg("c", dec!(0.01)),
        ];
        let live = |id: &str| OrderStatus::Live { order_id: id.into(), price: dec!(0.49) };
        let statuses = vec![("a", live("o1")), ("b", live("o2")), ("c", cancelling("o3"))];
        let card = resting_card(legs, statuses, vec![("o3", placed(dec!(0.40), dec!(99.99)))]).await;
        assert_eq!(card, ("$399.99".to_string(), "3 bids, 1 being cancelled".to_string()));
    }

    /// Unchanged: live bids count at the leg's size with the old wording, and
    /// nothing else counts: a placement in flight, no order, or an order whose
    /// cancel was confirmed (no leg holds it) that is still on record.
    #[tokio::test]
    async fn resting_in_orders_without_a_cancel_reads_as_before() {
        let leg = |id: &str| crate::engine::test_support::leg(id, dec!(0.01));
        let live = |id: &str| OrderStatus::Live { order_id: id.into(), price: dec!(0.49) };
        let card = resting_card(vec![leg("a"), leg("b")], vec![("a", live("o1")), ("b", live("o2"))], vec![]).await;
        assert_eq!(card, ("$300.00".to_string(), "2 live bids".to_string()));
        let card = resting_card(vec![leg("a")], vec![("a", live("o1"))], vec![]).await;
        assert_eq!(card, ("$150.00".to_string(), "1 live bid".to_string()));
        let mut released = placed(dec!(0.40), dec!(99.99));
        released.released_at = Some(tokio::time::Instant::now());
        let card = resting_card(
            vec![leg("a"), leg("b"), leg("c")],
            vec![("a", OrderStatus::Placing { price: dec!(0.49) }), ("b", OrderStatus::Idle)],
            vec![("gone", released)],
        )
        .await;
        assert_eq!(card, ("$0.00".to_string(), "0 live bids".to_string()));
    }

    /// Two legs: one live with depth and auto-pause, one paused or waiting
    /// with both protections off.
    fn discord_legs(tick_size: Decimal, live_price: Decimal, paused: bool, expires_at: DateTime<Utc>) -> Vec<LegRow> {
        let yes = MarketConfig {
            token_label: "Yes".into(),
            tick_size,
            min_depth_between: dec!(250),
            order_size: dec!(150),
            expires_at,
            paused: false,
            max_volatility: Some(dec!(0.05)),
            ..absurd_base()
        };
        let no = MarketConfig {
            id: "n".into(),
            token_id: "no".into(),
            token_label: "No".into(),
            tick_size,
            order_size: dec!(150),
            expires_at,
            paused,
            max_volatility: None,
            ..absurd_base()
        };
        let live = OrderStatus::Live { order_id: "o".into(), price: live_price };
        let top = (Some(live_price + dec!(0.02)), Some(live_price + dec!(0.04)));
        let no_top = (!paused).then_some((Some(dec!(0.52)), Some(dec!(0.54))));
        vec![
            leg_row(&yes, 0, Some(&live), Some(&top), Some(dec!(4)), &HashMap::new()),
            leg_row(&no, 1, None, no_top.as_ref(), Some(dec!(4)), &HashMap::new()),
        ]
    }

    const DISCORD_URL: &str = "https://polymarket.com/event/e/m";

    /// The link comes first, then both legs in table order, then rewards.
    #[test]
    fn discord_text_lists_each_leg_on_a_1c_tick() {
        let expires_at = Utc::now() + chrono::Duration::days(6);
        let legs = discord_legs(dec!(0.01), dec!(0.45), true, expires_at);
        let ts = expires_at.timestamp();
        assert_eq!(
            discord_text(DISCORD_URL, Some("$1.83"), &legs),
            format!(
                "```https://polymarket.com/event/e/m```\n\
                 **`$150.00` ~ `333` Yes** @`45¢`\n\
                 > Depth **`$250.00`** · **`±5¢`** · expires <t:{ts}:R>\n\n\
                 **`$150.00` No** _paused_\n\
                 > Depth **`off`** · **`vol off`** · expires <t:{ts}:R>\n\
                 > Rewards: **`$1.83`** · Zone: **no**"
            )
        );
    }

    /// On a 0.1¢ tick prices keep the tick's decimals; a leg waiting for its
    /// conditions shows where it will bid; unknown rewards leave the line out.
    #[test]
    fn discord_text_lists_each_leg_on_a_tenth_cent_tick() {
        let expires_at = Utc::now() + chrono::Duration::days(36500);
        let legs = discord_legs(dec!(0.001), dec!(0.454), false, expires_at);
        assert_eq!(
            discord_text(DISCORD_URL, None, &legs),
            "```https://polymarket.com/event/e/m```\n\
             **`$150.00` ~ `330` Yes** @`45.4¢`\n\
             > Depth **`$250.00`** · **`±5.0¢`** · no expiry\n\n\
             **`$150.00` ~ `300` No** _2.0¢ below bid_\n\
             > Depth **`off`** · **`vol off`** · no expiry\n\
             > Zone: **no**"
        );
    }

    /// Non-live legs use the table's status or peg instead of a price.
    #[test]
    fn a_leg_not_quoting_says_so_on_its_discord_line() {
        let live = OrderStatus::Live { order_id: "o".into(), price: dec!(0.45) };
        let placing = OrderStatus::Placing { price: dec!(0.45) };
        let cancelling = OrderStatus::Cancelling { order_id: "o".into(), since: std::time::Instant::now() };
        let expired = MarketConfig {
            paused: false,
            token_label: "Yes".into(),
            expires_at: DateTime::UNIX_EPOCH,
            ..absurd_base()
        };
        let quoting = MarketConfig { paused: false, token_label: "Yes".into(), ..absurd_base() };
        let paused = MarketConfig { paused: true, ..quoting.clone() };
        let row = |c: &MarketConfig, st: Option<&OrderStatus>| leg_row(c, 0, st, None, None, &HashMap::new());
        let cases = [
            (row(&paused, Some(&live)), "pausing"),
            (row(&paused, None), "paused"),
            (row(&quoting, Some(&placing)), "placing"),
            (row(&quoting, Some(&cancelling)), "cancelling"),
            (with_pair_wait(row(&quoting, None), Some(PairWait::NoOtherSide)), "needs both sides"),
            (with_pair_wait(row(&quoting, None), Some(PairWait::OtherSide)), "2¢ below bid"),
            (with_low_balance(row(&paused, None), true), "no balance"),
        ];
        let ts = quoting.expires_at.timestamp();
        for (leg, status) in cases {
            assert_eq!(
                discord_leg(&leg),
                format!("**`$100.00` Yes** _{status}_\n> Depth **`off`** · **`±5¢`** · expires <t:{ts}:R>")
            );
        }
        assert_eq!(
            discord_leg(&row(&expired, None)),
            "**`$100.00` Yes** _expired_\n> Depth **`off`** · **`±5¢`** · expired <t:0:R>"
        );
    }

    /// A market you don't farm copies only its link, even if it has past earnings.
    #[test]
    fn discord_text_for_a_market_not_farmed_is_link_only() {
        assert_eq!(discord_text(DISCORD_URL, Some("$1.83"), &[]), "```https://polymarket.com/event/e/m```");
    }

    /// The zone switch is the market's, on its last line, after the rewards
    /// when they are known and on its own otherwise.
    #[test]
    fn discord_text_ends_with_the_markets_zone_switch() {
        let expires_at = Utc::now() + chrono::Duration::days(6);
        let mut legs = discord_legs(dec!(0.01), dec!(0.45), true, expires_at);
        for leg in &mut legs {
            leg.zone_on = true;
        }
        let text = discord_text(DISCORD_URL, Some("$1.83"), &legs);
        assert!(text.ends_with("\n> Rewards: **`$1.83`** · Zone: **yes**"), "{text}");
        let text = discord_text(DISCORD_URL, None, &legs[..1]);
        let ts = expires_at.timestamp();
        assert!(text.ends_with(&format!("expires <t:{ts}:R>\n> Zone: **yes**")), "{text}");
    }

    /// Sizes and depth are copied exact, not in the table's short form
    /// ($1,050 as "$1.1k"), so a paste reads back the amounts set.
    #[test]
    fn discord_text_copies_exact_size_and_depth() {
        use super::super::setup_paste::{parse, Depth};
        let c = MarketConfig {
            token_label: "Yes".into(),
            order_size: dec!(1050),
            min_depth_between: dec!(175049.5),
            ..absurd_base()
        };
        let row = leg_row(&c, 0, None, None, None, &HashMap::new());
        assert_eq!((row.size.as_str(), row.min_depth.as_str()), ("$1.1k", "$175.0k"), "the table stays short");
        let ts = c.expires_at.timestamp();
        assert_eq!(
            discord_leg(&row),
            format!("**`$1,050.00` Yes** _paused_\n> Depth **`$175,049.50`** · **`±5¢`** · expires <t:{ts}:R>")
        );
        let pasted = parse(&discord_text(DISCORD_URL, None, &[row])).unwrap();
        assert_eq!(pasted.legs[0].size_usd, Some(dec!(1050)));
        assert_eq!(pasted.legs[0].depth, Some(Depth::Usd(dec!(175049.50))));
        let small = leg_row(&MarketConfig { order_size: dec!(0.05), ..c }, 0, None, None, None, &HashMap::new());
        assert!(discord_leg(&small).starts_with("**`$0.05` Yes**"), "{}", discord_leg(&small));
    }

    /// Size, depth and auto-pause are copied with every stored digit, so a
    /// $10.01 Both sides farm ($5.005 a leg) pastes back as the same ticket.
    #[test]
    fn discord_copy_pastes_back_the_exact_setup() {
        use super::super::setup_paste::{parse, prefill};
        use crate::rewards::gamma_resolve::MarketRef;
        let yes = MarketConfig {
            token_label: "Yes".into(),
            order_size: dec!(5.005),
            min_depth_between: dec!(0.004),
            max_volatility: Some(dec!(0.010004)),
            ..absurd_base()
        };
        let no = MarketConfig { id: "n".into(), token_id: "no".into(), token_label: "No".into(), ..yes.clone() };
        let legs: Vec<LegRow> = [(&yes, 0), (&no, 1)]
            .iter()
            .map(|(c, slot)| leg_row(c, *slot, None, None, None, &HashMap::new()))
            .collect();
        assert_eq!(legs[0].auto_pause.as_ref().map(|(l, _)| l.as_str()), Some("1¢"), "the table stays short");
        let text = discord_text(DISCORD_URL, None, &legs);
        let ts = yes.expires_at.timestamp();
        assert!(
            text.contains(&format!(
                "**`$5.005` Yes** _paused_\n> Depth **`$0.004`** · **`±1.0004¢`** · expires <t:{ts}:R>"
            )),
            "{text}"
        );
        let mr = MarketRef {
            condition_id: "0xabc".into(),
            question: "Q?".into(),
            group_item_title: None,
            market_slug: "m".into(),
            event_slug: "e".into(),
            image: None,
            outcomes: vec!["Yes".into(), "No".into()],
            token_ids: vec!["yes".into(), "no".into()],
            outcome_prices: vec![dec!(0.45), dec!(0.55)],
            tick_size: dec!(0.01),
            rewards_min_size: None,
            rewards_max_spread: None,
            reward_pool: dec!(0),
            volume_24hr: None,
            liquidity: None,
            last_trade_price: None,
            one_day_price_change: None,
            end_date: None,
        };
        let f = prefill(&parse(&text).unwrap(), &mr, &super::super::defaults::FormDefaults::default(), Utc::now());
        assert!(f.both, "{:?}", f.notes);
        assert_eq!(
            (f.form.size(), f.form.depth(), f.form.auto_pause()),
            ("10.01".into(), "0.004".into(), "1.0004".into())
        );
        // The list of what was filled in says the same exact values.
        for shown in ["Size $10.01", "Depth ahead $0.004", "Auto-pause 1.0004¢"] {
            assert!(f.filled.contains(&shown.to_string()), "{shown}: {:?}", f.filled);
        }
        // Older short copies still read.
        let old = parse("```https://polymarket.com/event/e/m```\n**`$4.3k` Yes** _paused_").unwrap();
        assert_eq!(old.legs[0].size_usd, Some(dec!(4300)));
    }

    /// What a friend pastes reads back as the legs it was copied from.
    #[test]
    fn discord_text_round_trips_through_the_paste_reader() {
        use super::super::setup_paste::{parse, AutoPause, Depth, Expiry, MarketLink, PastedLeg};
        let expires_at = Utc::now() + chrono::Duration::days(6);
        let at = DateTime::from_timestamp(expires_at.timestamp(), 0).map(Expiry::At);
        for (tick, live, bid, paused) in
            [(dec!(0.01), dec!(0.45), dec!(45), true), (dec!(0.001), dec!(0.454), dec!(45.4), false)]
        {
            let mut legs = discord_legs(tick, live, paused, expires_at);
            legs[1].zone_on = true;
            legs[0].zone_on = true;
            let yes = PastedLeg {
                side_label: "Yes".into(),
                size_usd: Some(dec!(150)),
                size_rounded: false,
                bid_cents: Some(bid),
                depth: Some(Depth::Usd(dec!(250))),
                auto_pause: Some(AutoPause::Cents(dec!(5))),
                expiry: at,
            };
            let no = PastedLeg {
                side_label: "No".into(),
                bid_cents: None,
                depth: Some(Depth::Off),
                auto_pause: Some(AutoPause::Off),
                ..yes.clone()
            };
            let both = parse(&discord_text(DISCORD_URL, Some("$1.83"), &legs)).unwrap();
            assert_eq!(both.link, MarketLink::Market("m".into()));
            assert_eq!(both.legs, vec![yes.clone(), no], "{tick}");
            assert!(both.zone_on && both.notes.is_empty(), "{:?}", both.notes);
            let one = parse(&discord_text(DISCORD_URL, None, &legs[..1])).unwrap();
            assert_eq!(one.legs, vec![yes], "{tick}");
            assert!(one.zone_on && one.notes.is_empty(), "{:?}", one.notes);
        }
        // An escaped label and a never-expiring leg come back as saved.
        let c = MarketConfig {
            token_label: "North** (home)_x".into(),
            expires_at: Utc::now() + chrono::Duration::days(36500),
            ..absurd_base()
        };
        let leg = leg_row(&c, 0, None, None, None, &HashMap::new());
        let pasted = parse(&discord_text(DISCORD_URL, None, &[leg])).unwrap();
        assert_eq!(pasted.legs[0].side_label, "North** (home)_x");
        assert_eq!(pasted.legs[0].expiry, Some(Expiry::Never));
        assert!(!pasted.zone_on && pasted.notes.is_empty(), "{:?}", pasted.notes);
    }

    /// The side label is saved text: Discord markdown in it is escaped, so
    /// the bold around size and side stays intact.
    #[test]
    fn a_side_label_with_markdown_keeps_the_discord_bold_intact() {
        // One config for every row, so each row's expiry is the `ts` below.
        let base = absurd_base();
        let row = |label: &str| {
            leg_row(&MarketConfig { token_label: label.into(), ..base.clone() }, 0, None, None, None, &HashMap::new())
        };
        let ts = base.expires_at.timestamp();
        let second_line = format!("\n> Depth **`off`** · **`±5¢`** · expires <t:{ts}:R>");
        assert_eq!(
            discord_leg(&row("North** (home)_x")),
            format!(r"**`$100.00` North\*\* (home)\_x** _paused_{second_line}")
        );
        assert_eq!(
            discord_leg(&row(r"a*b_c~d|e`f\g>h")),
            format!(r"**`$100.00` a\*b\_c\~d\|e\`f\\g\>h** _paused_{second_line}")
        );
        // Mentions don't ping, and a line break can't split the bold.
        assert_eq!(
            discord_leg(&row("@everyone <@123> <@&9>")),
            format!(r"**`$100.00` \@everyone \<\@123\> \<\@&9\>** _paused_{second_line}")
        );
        assert_eq!(discord_leg(&row("North\r\nSouth\n")), format!("**`$100.00` North  South ** _paused_{second_line}"));
        assert_eq!(discord_leg(&row("Yes")), format!("**`$100.00` Yes** _paused_{second_line}"));
    }

    /// Under a second left counts as expired, as the table always said.
    #[test]
    fn until_counts_whole_seconds_left() {
        let now = Utc::now();
        assert_eq!(until_from(now + chrono::Duration::milliseconds(500), now), "expired");
        assert_eq!(until_from(now, now), "expired");
        assert_eq!(until_from(now - chrono::Duration::seconds(1), now), "expired");
        assert_eq!(until_from(now + chrono::Duration::seconds(1), now), "1m");
    }

    /// The Expired status is the expiry time passing, not the countdown
    /// text: with under a second left the leg still waits.
    #[test]
    fn a_leg_with_under_a_second_left_is_waiting_with_an_expired_countdown() {
        let c = MarketConfig {
            paused: false,
            expires_at: Utc::now() + chrono::Duration::milliseconds(900),
            ..absurd_base()
        };
        let row = leg_row(&c, 0, None, None, None, &HashMap::new());
        assert_eq!((row.status_label, row.expires.as_str()), ("Waiting", "expired"));
    }

    fn status_row(detail: Option<&str>) -> MarketRow {
        let c = crate::engine::test_support::leg("a", dec!(0.01));
        let mut leg = leg_row(&c, 0, None, None, None, &HashMap::new());
        leg.quote_detail = detail.map(str::to_owned);
        MarketRow {
            condition_id: c.condition_id.clone(),
            label: c.label.clone(),
            url: c.url.clone(),
            slug: "x".into(),
            max_spread: None,
            all_paused: false,
            zone_on: false,
            alerts: MarketToggles::default(),
            discord: String::new(),
            legs: vec![leg],
        }
    }

    #[test]
    fn the_status_pill_title_gives_the_reason_and_what_the_status_means() {
        let reason = "Only $73.00 ahead at 15¢, needs $250.00";
        let meaning = "No order right now: waiting until your depth and price conditions are met.";
        let farms = MarketsTableTemplate { csrf_token: "t".into(), rows: vec![status_row(Some(reason))], flash: None }
            .render()
            .unwrap();
        let book = OverviewBookTemplate { rows: vec![status_row(Some(reason))] }.render().unwrap();
        for html in [&farms, &book] {
            assert!(html.contains(&format!("class=\"pill idle\" title=\"{reason}\n{meaning}\">Waiting<")), "{html}");
        }
        let plain = OverviewBookTemplate { rows: vec![status_row(None)] }.render().unwrap();
        assert!(plain.contains(&format!("class=\"pill idle\" title=\"{meaning}\">Waiting<")), "{plain}");
    }

    /// A leg with a whale has the filter's mark beside its own others, and the
    /// figure under Min depth (with the comparison on hover), on a phone after
    /// the distance. Any other leg has none of it.
    #[test]
    fn a_whale_is_marked_and_priced_only_on_its_own_leg() {
        let render = |whale: WhaleCheck, last_call: bool| {
            let mut row = status_row(None);
            row.legs[0].whale = whale;
            row.legs[0].last_call = last_call;
            MarketsTableTemplate { csrf_token: "t".into(), rows: vec![row], flash: None }.render().unwrap()
        };
        let whale = Whale { worth: "$122.5k".into(), title: "Biggest \"Yes\" holder".into() };
        let html = render(WhaleCheck::Yes(whale), true);
        assert!(html.contains(r#"data-marks="last-call whales">"#), "both marks on one leg: {html}");
        let cell = |label: &str| {
            let (_, cell) = html.split_once(&format!("<td data-label=\"{label}\"")).unwrap();
            cell.split_once("</td>").unwrap().0
        };
        let sign = r##"<use href="#i-warn"/></svg><span class="sr-only">Biggest holder: </span>$122.5k</"##;
        assert!(cell("Min depth").contains(r#"<small class="whale" title="Biggest &#34;Yes&#34; holder">"#), "{html}");
        assert!(cell("Min depth").contains(sign) && cell("Distance").contains(sign), "{html}");
        assert!(cell("Distance").contains(r#"<span class="whale phone-only">"#), "{html}");
        assert!(!cell("Status").contains("whale"), "it would make the row taller: {html}");
        assert!(!html.contains("<dt>Biggest holder"), "no line in the opened leg that comes and goes: {html}");

        let none = render(WhaleCheck::No, true);
        assert!(!none.contains("whale"), "{none}");
        let unknown = render(WhaleCheck::Unknown(Missing::Asking), false);
        assert!(unknown.contains(r#"data-marks="" data-unsure="whales">"#), "{unknown}");
        assert!(unknown.contains(r#"<div class="tbl-wrap" data-note="Checking holders…">"#), "{unknown}");
        assert_eq!(unknown.matches("whale").count(), 1, "only that it isn't known: {unknown}");
    }

    #[test]
    fn farms_and_book_tables_have_a_fixed_width_for_every_column() {
        let farms = MarketsTableTemplate { csrf_token: "t".into(), rows: vec![status_row(None)], flash: None }
            .render()
            .unwrap();
        let book = OverviewBookTemplate { rows: vec![status_row(None)] }.render().unwrap();
        for (html, columns) in [(&farms, 11), (&book, 6)] {
            assert!(html.contains("<table class=\"tbl fixed\">"));
            let head = html.split_once("<thead>").unwrap().1.split_once("</thead>").unwrap().0;
            assert_eq!(head.matches("<th").count(), columns);
            assert_eq!(html.matches("<col class=\"c-").count(), columns);
        }
    }

    /// The tags in `html` that post an action.
    fn action_tags(html: &str) -> Vec<&str> {
        html.split('<').filter(|tag| tag.contains("hx-post=")).collect()
    }

    /// The market page's position card, rendered from local values (the
    /// handler's own template struct is private to `markets`).
    #[derive(Template)]
    #[template(path = "_your_position.html")]
    struct PositionCard {
        vals: String,
        discord: Option<String>,
        row: Option<MarketRow>,
        farmed_tokens: String,
        scoring: Option<bool>,
        reward_pct: Option<String>,
        earnings_today: Option<String>,
    }

    #[test]
    fn row_actions_answer_into_their_panel_on_their_own() {
        let two_legs = || {
            let mut row = status_row(None);
            let c = crate::engine::test_support::leg("b", dec!(0.01));
            row.legs.push(leg_row(&c, 1, None, None, None, &HashMap::new()));
            row
        };
        let farms =
            MarketsTableTemplate { csrf_token: "t".into(), rows: vec![two_legs()], flash: None }.render().unwrap();
        let position = PositionCard {
            vals: "{}".into(),
            discord: None,
            row: Some(two_legs()),
            farmed_tokens: String::new(),
            scoring: None,
            reward_pct: None,
            earnings_today: None,
        }
        .render()
        .unwrap();
        for (html, panel) in [(&farms, "#markets-panel"), (&position, "#your-position")] {
            let actions = action_tags(html);
            // Pause and Remove for each leg, and the group pause.
            assert_eq!(actions.len(), 5, "{html}");
            for tag in actions {
                // Each action is its own request: none aborts or waits for another (app.js
                // only holds the panel's background refresh back).
                assert!(tag.contains(&format!("hx-target=\"{panel}\"")) && !tag.contains("hx-sync"), "{tag}");
            }
        }
    }

    /// A live order in the zone whose score after the two-sided rule is 0
    /// earns nothing: alone at a 6¢ midpoint (one-sided under 10¢). Its pill
    /// warns on Farms, Overview and the market page, saying why; one alone at
    /// 50¢ earns a third and stays plain Live.
    #[test]
    fn a_live_order_the_two_sided_rule_scores_at_zero_is_not_shown_as_plain_live() {
        // A market whose one leg rests at `bid` with the midpoint at `mid`.
        let row = |bid: Decimal, mid: Decimal| {
            let mut legs = vec![leg("y", "yes", 0, Some(bid), mid)];
            apply_two_sided(&mut legs);
            MarketRow { legs, ..status_row(None) }
        };
        let low = row(dec!(0.05), dec!(0.06));
        assert_eq!((low.legs[0].in_zone, low.legs[0].weight.as_deref()), (Some(true), Some("0%")));
        let warn = "<span class=\"pill warn\" title=\"Your order is resting on the book.&#10;One-sided orders earn \
                    nothing while the midpoint is under 10¢ or over 90¢. Farm both sides.\">Live · not earning</span>";
        let live = "<span class=\"pill live\" title=\"Your order is resting on the book.\">Live</span>";
        for ((bid, mid), warns) in [((dec!(0.05), dec!(0.06)), true), ((dec!(0.49), dec!(0.50)), false)] {
            let farms = MarketsTableTemplate { csrf_token: "t".into(), rows: vec![row(bid, mid)], flash: None }
                .render()
                .unwrap();
            let book = OverviewBookTemplate { rows: vec![row(bid, mid)] }.render().unwrap();
            let card = PositionCard {
                vals: "{}".into(),
                discord: None,
                row: Some(row(bid, mid)),
                farmed_tokens: String::new(),
                scoring: None,
                reward_pct: None,
                earnings_today: None,
            }
            .render()
            .unwrap();
            for html in [&farms, &book, &card] {
                assert_eq!((html.contains(warn), html.contains(live)), (warns, !warns), "{html}");
            }
        }
    }

    /// A failed load (positions, payouts, reward data, activity) is told in
    /// Polymarket's words: no SDK endpoint, JSON or order hash.
    #[test]
    fn a_failed_load_is_told_plainly() {
        let hash = format!("0x{}", "ab".repeat(32));
        let raw = eyre::eyre!(
            r#"Status: error(400 Bad Request) making GET call to /positions with {{"error":"order {hash} unknown"}}"#
        );
        assert_eq!(load_failed("Could not load positions", &raw), "Could not load positions: order unknown");
        let raw = eyre::eyre!("Polymarket took too long to answer");
        assert_eq!(
            load_failed("Couldn't load payouts", &raw),
            "Couldn't load payouts: Polymarket took too long to answer"
        );
    }

    type Calls = Arc<std::sync::Mutex<Vec<Vec<String>>>>;

    /// A scoring lookup that answers `verdict` for every id and records what it was asked.
    fn lookup(
        calls: &Calls,
        verdict: bool,
    ) -> impl FnOnce(Vec<String>) -> std::future::Ready<eyre::Result<HashMap<String, bool>>> + Send + 'static {
        let calls = Arc::clone(calls);
        move |ids| {
            let answer = ids.iter().map(|id| (id.clone(), verdict)).collect();
            calls.lock().unwrap().push(ids);
            std::future::ready(Ok(answer))
        }
    }

    type Reply = eyre::Result<HashMap<String, bool>>;
    type Pending = std::pin::Pin<Box<dyn Future<Output = Reply> + Send>>;
    type HeldCalls = Vec<(Vec<String>, Option<tokio::sync::oneshot::Sender<Reply>>)>;

    /// A scoring lookup the test answers by hand, call by call.
    #[derive(Clone, Default)]
    struct Held(Arc<std::sync::Mutex<HeldCalls>>);

    impl Held {
        fn lookup(&self) -> impl FnOnce(Vec<String>) -> Pending + Send + 'static {
            let calls = Arc::clone(&self.0);
            move |ids| {
                let (tx, rx) = tokio::sync::oneshot::channel();
                calls.lock().unwrap().push((ids, Some(tx)));
                Box::pin(async move { rx.await.unwrap_or_else(|_| Err(eyre::eyre!("unanswered"))) })
            }
        }

        fn asked(&self) -> Vec<Vec<String>> {
            self.0.lock().unwrap().iter().map(|(ids, _)| ids.clone()).collect()
        }

        /// Answers call `n`; false if it was never made.
        fn answer(&self, n: usize, reply: Reply) -> bool {
            let tx = self.0.lock().unwrap().get_mut(n).and_then(|(_, tx)| tx.take());
            tx.is_some_and(|tx| tx.send(reply).is_ok())
        }
    }

    fn verdicts(list: &[(&str, bool)]) -> HashMap<String, bool> {
        list.iter().map(|(id, v)| (id.to_string(), *v)).collect()
    }

    fn ids(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    /// Lets every background lookup that can finish do so: the tests run on
    /// one thread, so spawned tasks run while this one yields.
    async fn settle() {
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
    }

    /// The verdicts the cache holds, as a render would show them.
    fn stored(cache: &TtlCache<Verdicts>) -> HashMap<String, bool> {
        let held = cache.peek(VERDICTS).map(|(v, _)| v).unwrap_or_default();
        held.into_iter().filter_map(|(id, v)| Some((id, v.scoring?))).collect()
    }

    /// Moves every stored verdict's last answer `ago` into the past.
    fn age(cache: &TtlCache<Verdicts>, ago: Duration) {
        let mut held = cache.peek(VERDICTS).map(|(v, _)| v).unwrap();
        for v in held.values_mut() {
            v.checked = v.checked.checked_sub(ago).unwrap();
        }
        cache.put(VERDICTS, held);
    }

    /// A cache whose entries are never fresh: every render rechecks all live orders.
    fn always_stale() -> Arc<TtlCache<Verdicts>> {
        Arc::new(TtlCache::new(Duration::ZERO))
    }

    #[tokio::test]
    async fn scoring_marks_stay_on_through_a_reprice() {
        let cache = Arc::new(TtlCache::new(Duration::from_secs(60)));
        let calls = Calls::default();
        scoring_verdicts(&cache, ids(&["a", "b"]), lookup(&calls, true));
        settle().await;
        let before = scoring_verdicts(&cache, ids(&["a", "b"]), lookup(&calls, true));
        assert_eq!(before, HashMap::from([("a".into(), true), ("b".into(), true)]));

        // "a" is replaced by "a2": b's order didn't change, so its mark stays.
        let during = scoring_verdicts(&cache, ids(&["a2", "b"]), lookup(&calls, false));
        assert_eq!(during, HashMap::from([("b".into(), true)]), "b's verdict is kept while a2 is looked up");
        settle().await;
        let after = scoring_verdicts(&cache, ids(&["a2", "b"]), lookup(&calls, false));
        assert_eq!(after, HashMap::from([("a2".into(), false), ("b".into(), true)]));
        assert_eq!(*calls.lock().unwrap(), vec![ids(&["a", "b"]), ids(&["a2"])], "only the new order is looked up");
    }

    #[tokio::test]
    async fn scoring_verdicts_are_rechecked_and_go_with_their_orders() {
        let cache = always_stale();
        let calls = Calls::default();
        scoring_verdicts(&cache, ids(&["a", "b"]), lookup(&calls, true));
        settle().await;

        // Stale: the known marks still show while every live order is looked up again.
        let stale = scoring_verdicts(&cache, ids(&["a", "b"]), lookup(&calls, false));
        assert_eq!(stale, verdicts(&[("a", true), ("b", true)]));
        settle().await;
        let rechecked = scoring_verdicts(&cache, ids(&["b"]), lookup(&calls, false));
        assert_eq!(rechecked, verdicts(&[("b", false)]));
        settle().await;
        assert_eq!(*calls.lock().unwrap(), vec![ids(&["a", "b"]), ids(&["a", "b"]), ids(&["b"])]);
        assert_eq!(stored(&cache), verdicts(&[("b", false)]), "a cancelled order's verdict is dropped");
    }

    #[tokio::test]
    async fn no_live_orders_look_nothing_up() {
        let cache = Arc::new(TtlCache::new(Duration::from_secs(60)));
        let calls = Calls::default();
        assert!(scoring_verdicts(&cache, Vec::new(), lookup(&calls, true)).is_empty());
        settle().await;
        assert!(calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn an_order_left_out_of_an_answer_loses_its_mark() {
        let cache = always_stale();
        let held = Held::default();
        scoring_verdicts(&cache, ids(&["a", "b"]), held.lookup());
        settle().await;
        assert!(held.answer(0, Ok(verdicts(&[("a", true), ("b", true)]))));
        settle().await;
        assert_eq!(scoring_verdicts(&cache, ids(&["a", "b"]), held.lookup()), verdicts(&[("a", true), ("b", true)]));
        settle().await;
        // Polymarket no longer confirms b.
        assert!(held.answer(1, Ok(verdicts(&[("a", true)]))));
        settle().await;
        assert_eq!(scoring_verdicts(&cache, ids(&["a", "b"]), held.lookup()), verdicts(&[("a", true)]));
    }

    #[tokio::test]
    async fn a_failed_lookup_keeps_a_mark_until_it_is_too_old() {
        let cache = always_stale();
        let held = Held::default();
        scoring_verdicts(&cache, ids(&["a"]), held.lookup());
        settle().await;
        assert!(held.answer(0, Ok(verdicts(&[("a", true)]))));
        settle().await;
        assert_eq!(scoring_verdicts(&cache, ids(&["a"]), held.lookup()), verdicts(&[("a", true)]));
        settle().await;
        assert!(held.answer(1, Err(eyre::eyre!("timeout"))));
        settle().await;
        assert_eq!(
            scoring_verdicts(&cache, ids(&["a"]), held.lookup()),
            verdicts(&[("a", true)]),
            "one failure keeps it"
        );
        settle().await;
        // Its last answer is now older than the bound, and the lookup fails again.
        age(&cache, VERDICT_MAX_AGE);
        assert!(held.answer(2, Err(eyre::eyre!("timeout"))));
        settle().await;
        assert_eq!(scoring_verdicts(&cache, ids(&["a"]), held.lookup()), HashMap::new(), "too old to show");
    }

    #[tokio::test]
    async fn an_order_left_out_waits_for_the_next_recheck_and_a_new_one_does_not() {
        let cache = Arc::new(TtlCache::new(Duration::from_secs(3600)));
        let held = Held::default();
        scoring_verdicts(&cache, ids(&["a", "b"]), held.lookup());
        settle().await;
        assert!(held.answer(0, Ok(verdicts(&[("a", true)]))));
        settle().await;
        assert_eq!(scoring_verdicts(&cache, ids(&["a", "b"]), held.lookup()), verdicts(&[("a", true)]));
        settle().await;
        // c is new: it is looked up at once, b (already answered for) is not.
        scoring_verdicts(&cache, ids(&["a", "b", "c"]), held.lookup());
        settle().await;
        assert_eq!(held.asked(), vec![ids(&["a", "b"]), ids(&["c"])]);
    }

    #[tokio::test]
    async fn a_lookup_that_works_again_brings_fresh_verdicts() {
        let cache = always_stale();
        let held = Held::default();
        scoring_verdicts(&cache, ids(&["a", "b"]), held.lookup());
        settle().await;
        assert!(held.answer(0, Ok(verdicts(&[("a", true), ("b", true)]))));
        settle().await;
        scoring_verdicts(&cache, ids(&["a", "b"]), held.lookup());
        settle().await;
        assert!(held.answer(1, Err(eyre::eyre!("timeout"))));
        settle().await;
        scoring_verdicts(&cache, ids(&["a", "b"]), held.lookup());
        settle().await;
        assert!(held.answer(2, Ok(verdicts(&[("a", false), ("b", true)]))));
        settle().await;
        assert_eq!(scoring_verdicts(&cache, ids(&["a", "b"]), held.lookup()), verdicts(&[("a", false), ("b", true)]));
    }

    #[tokio::test]
    async fn an_older_lookup_never_overwrites_a_newer_verdict() {
        let cache = Arc::new(TtlCache::new(Duration::from_secs(3600)));
        let held = Held::default();
        let live = ids(&["a", "c", "d"]);
        scoring_verdicts(&cache, ids(&["a"]), held.lookup());
        settle().await;
        assert!(held.answer(0, Ok(verdicts(&[("a", true)]))));
        settle().await;
        // c goes live, then d, while c's first lookup is still out.
        scoring_verdicts(&cache, ids(&["a", "c"]), held.lookup());
        settle().await;
        scoring_verdicts(&cache, live.clone(), held.lookup());
        settle().await;
        // Any lookup started since answers before c's first one does.
        held.answer(2, Ok(verdicts(&[("c", false), ("d", false)])));
        settle().await;
        assert!(held.answer(1, Ok(verdicts(&[("c", true)]))));
        settle().await;
        // Let whatever is still unknown be looked up.
        for n in held.asked().len()..10 {
            scoring_verdicts(&cache, live.clone(), held.lookup());
            settle().await;
            if !held.answer(n, Ok(verdicts(&[("c", false), ("d", false)]))) {
                break;
            }
            settle().await;
        }
        let asked = held.asked();
        // Lookup 1 said c is scoring, every later one that asked about c said it isn't.
        let newest = asked.iter().rposition(|ids| ids.contains(&"c".to_string())) == Some(1);
        let shown = scoring_verdicts(&cache, live, held.lookup());
        assert_eq!(shown.get("c"), Some(&newest), "c shows its newest answer; asked: {asked:?}");
    }

    #[tokio::test]
    async fn a_lookup_still_out_never_brings_a_verdict_back_once_nothing_is_live() {
        let cache = Arc::new(TtlCache::new(Duration::from_secs(3600)));
        let held = Held::default();
        scoring_verdicts(&cache, ids(&["a"]), held.lookup());
        settle().await;
        assert!(scoring_verdicts(&cache, Vec::new(), held.lookup()).is_empty());
        settle().await;
        assert!(held.answer(0, Ok(verdicts(&[("a", true)]))));
        settle().await;
        scoring_verdicts(&cache, Vec::new(), held.lookup());
        settle().await;
        assert_eq!(stored(&cache), HashMap::new());
        assert_eq!(held.asked(), vec![ids(&["a"])]);
    }

    #[tokio::test]
    async fn verdicts_are_cleared_when_the_last_order_goes() {
        let e = crate::engine::test_support::env(Vec::new());
        let store = crate::creds::CredentialStore::open(e.dir.join("data")).unwrap();
        let state = WebState::new(Arc::new(store), Arc::clone(&e.state));
        let a = Verdict { scoring: Some(true), checked: Instant::now() };
        state.caches.scoring.put(VERDICTS, Verdicts::from([("a".to_string(), a)]));
        assert!(scoring_swr(&state, Vec::new()).await.is_empty());
        settle().await;
        assert_eq!(stored(&state.caches.scoring), HashMap::new());
    }

    /// Short, so `ago` never reaches back past boot (Windows counts an
    /// `Instant` from boot, and a fresh CI runner may not be up for long).
    const REWARDS_TTL: Duration = Duration::from_secs(10);

    /// An Overview whose cache holds a total for today of `old`, read long
    /// enough ago (past 4 TTLs) that it is too old to show, as after hours away.
    fn kpis_state_with_old_rewards(old: Decimal) -> (crate::engine::test_support::Env, WebState) {
        kpis_state_with_old_rewards_ttl(old, REWARDS_TTL)
    }

    /// [`kpis_state_with_old_rewards`] with rewards fresh for `ttl`.
    fn kpis_state_with_old_rewards_ttl(old: Decimal, ttl: Duration) -> (crate::engine::test_support::Env, WebState) {
        let e = crate::engine::test_support::env(Vec::new());
        let store = crate::creds::CredentialStore::open(e.dir.join("data")).unwrap();
        let mut state = WebState::new(Arc::new(store), Arc::clone(&e.state));
        state.caches = Arc::new(super::super::state::Caches {
            reward_markets: Arc::new(TtlCache::new(ttl)),
            ..Default::default()
        });
        let read_at = Instant::now().checked_sub(ttl * 5).unwrap();
        state.caches.reward_markets.put_at(&today_key(), Arc::new(vec![earning(old)]), read_at);
        (e, state)
    }

    fn earning(amount: Decimal) -> UserRewardsEarningResponse {
        let zero = format!("0x{}", "0".repeat(40));
        serde_json::from_value(serde_json::json!({
            "condition_id": format!("0x{}", "1".repeat(64)),
            "question": "Q", "market_slug": "m", "event_slug": "e", "image": "",
            "rewards_max_spread": "3", "rewards_min_size": "50", "market_competitiveness": "1",
            "maker_address": zero, "earning_percentage": "1.5",
            "earnings": [{ "asset_address": zero, "earnings": amount, "asset_rate": "1" }],
        }))
        .unwrap()
    }

    /// What the Rewards today tile shows (line endings differ by checkout, so
    /// whitespace is collapsed).
    fn rewards_today_tile(html: &str) -> String {
        let html = html.split_whitespace().collect::<Vec<_>>().join(" ");
        let tile = html.split("Rewards today</div>").nth(1).unwrap();
        tile.split("</div>").next().unwrap().trim().to_string()
    }

    const REPOLL: &str = "hx-get=\"/overview/kpis\" hx-trigger=\"load delay:2s\"";

    /// Hours away: the tile shows "—", not the old total, and the fragment
    /// looks again soon; that next render shows the new total and stops.
    #[tokio::test]
    async fn rewards_today_too_old_to_show_is_a_dash_until_the_new_total_lands() {
        let (_e, state) = kpis_state_with_old_rewards(dec!(1.25));
        let fresh = Arc::new(vec![earning(dec!(3.5))]);
        let Html(html) = kpis(&state, Some(move || async move { Ok(fresh) })).await;
        assert_eq!(rewards_today_tile(&html), "<div class=\"v pos\">—");
        assert!(html.contains(REPOLL), "looks again soon: {html}");
        settle().await;
        let not_asked = || async { Err(eyre::eyre!("the total is fresh: not asked")) };
        let Html(html) = kpis(&state, Some(not_asked)).await;
        assert_eq!(rewards_today_tile(&html), "<div class=\"v pos\">$3.50");
        assert!(!html.contains(REPOLL), "stops looking again soon: {html}");
    }

    /// A failed read is not a total: neither $0 nor the total too old to show.
    /// Once it has failed, the fragment goes back to its normal poll rather
    /// than asking a failing Polymarket every few seconds.
    #[tokio::test]
    async fn rewards_today_too_old_to_show_with_a_failed_read_shows_a_dash() {
        let (_e, state) = kpis_state_with_old_rewards(dec!(1.25));
        let failing = || async { Err(eyre::eyre!("Polymarket is down")) };
        let Html(html) = kpis(&state, Some(failing)).await;
        assert_eq!(rewards_today_tile(&html), "<div class=\"v pos\">—");
        settle().await;
        let failing = || async { Err(eyre::eyre!("Polymarket is down")) };
        let Html(html) = kpis(&state, Some(failing)).await;
        assert_eq!(rewards_today_tile(&html), "<div class=\"v pos\">—");
        assert!(!html.contains(REPOLL), "no quick re-poll after a failure: {html}");
    }

    /// After a failed read the tile shows "—" and asks nothing for a while;
    /// once a retry is due it is on its way again, so its success shows at
    /// the next quick look, with no other tile pending.
    #[tokio::test]
    async fn a_retry_after_a_failed_rewards_read_shows_at_the_next_quick_look() {
        let ttl = Duration::from_millis(200);
        let (_e, state) = kpis_state_with_old_rewards_ttl(dec!(1.25), ttl);
        let failing = || async { Err(eyre::eyre!("Polymarket is down")) };
        let Html(_) = kpis(&state, Some(failing)).await;
        settle().await;
        let not_asked = || async { Err(eyre::eyre!("cooling down: not asked")) };
        let Html(html) = kpis(&state, Some(not_asked)).await;
        assert_eq!(rewards_today_tile(&html), "<div class=\"v pos\">—");
        assert!(!html.contains(REPOLL), "no quick look while cooling down: {html}");
        tokio::time::sleep(ttl + Duration::from_millis(50)).await;
        let (tx, rx) = tokio::sync::oneshot::channel();
        let retry = move || async move { rx.await.map_err(|_| eyre::eyre!("dropped")) };
        let Html(html) = kpis(&state, Some(retry)).await;
        assert_eq!(rewards_today_tile(&html), "<div class=\"v pos\">—");
        assert!(html.contains(REPOLL), "the retry is on its way: look again soon: {html}");
        tx.send(Arc::new(vec![earning(dec!(3.5))])).unwrap();
        settle().await;
        let Html(html) = kpis(&state, Some(not_asked)).await;
        assert_eq!(rewards_today_tile(&html), "<div class=\"v pos\">$3.50");
    }

    /// A rewards read that hasn't answered never holds up the other tiles.
    #[tokio::test]
    async fn a_pending_rewards_read_does_not_delay_the_other_tiles() {
        use futures_util::FutureExt;
        let (_e, state) = kpis_state_with_old_rewards(dec!(1.25));
        let never = std::future::pending::<eyre::Result<Arc<Vec<UserRewardsEarningResponse>>>>;
        let Some(Html(html)) = kpis(&state, Some(never)).now_or_never() else {
            panic!("the tiles waited for the rewards read");
        };
        assert!(html.contains("Resting in orders") && html.contains("Markets"), "{html}");
        assert_eq!(rewards_today_tile(&html), "<div class=\"v pos\">—");
    }

    // ── Positions value ──────────────────────────────────────────────────────

    /// What the Positions value tile shows, whitespace collapsed.
    fn positions_tile(html: &str) -> String {
        let html = html.split_whitespace().collect::<Vec<_>>().join(" ");
        let tile = html.split("Positions value</div>").nth(1).unwrap();
        tile.split("</div>").next().unwrap().trim().to_string()
    }

    type TodayRead = eyre::Result<Arc<Vec<UserRewardsEarningResponse>>>;

    /// The KPI tiles with the engine stopped and the positions value of
    /// `0xabc` read with `fetch`.
    async fn kpis_valued<V, VFut>(state: &WebState, fetch: V) -> String
    where
        V: FnOnce() -> VFut + Send + 'static,
        VFut: Future<Output = eyre::Result<Decimal>> + Send + 'static,
    {
        let no_engine: Option<fn() -> std::future::Ready<TodayRead>> = None;
        let Html(html) = kpis_with(state, no_engine, Some(("0xabc".to_string(), fetch))).await;
        html
    }

    /// An Overview whose positions value of `0xabc` is `old`, read long enough
    /// ago (past 4 TTLs) that it is too old to show, as after hours away.
    fn kpis_state_with_old_value(old: Decimal, ttl: Duration) -> (crate::engine::test_support::Env, WebState) {
        let e = crate::engine::test_support::env(Vec::new());
        let store = crate::creds::CredentialStore::open(e.dir.join("data")).unwrap();
        let mut state = WebState::new(Arc::new(store), Arc::clone(&e.state));
        state.caches =
            Arc::new(super::super::state::Caches { value: Arc::new(TtlCache::new(ttl)), ..Default::default() });
        state.caches.value.put_at("0xabc", old, Instant::now().checked_sub(ttl * 5).unwrap());
        (e, state)
    }

    /// Hours away, then the Data API fails: the tile never shows the old
    /// value as current. It shows "—" while the read is out (and looks again
    /// soon), and "—" once the read has failed (back to the normal poll).
    #[tokio::test]
    async fn a_positions_value_too_old_to_show_is_a_dash_when_its_read_fails() {
        let (_e, state) = kpis_state_with_old_value(dec!(987.65), REWARDS_TTL);
        let html = kpis_valued(&state, || async { Err(eyre::eyre!("Data API is down")) }).await;
        assert_eq!(positions_tile(&html), "<div class=\"v\">—", "{html}");
        assert!(html.contains(REPOLL), "the read is on its way: look again soon: {html}");
        settle().await;
        let html = kpis_valued(&state, || async { Err(eyre::eyre!("cooling down: not asked")) }).await;
        assert_eq!(positions_tile(&html), "<div class=\"v\">—", "{html}");
        assert!(!html.contains(REPOLL), "no quick look after a failure: {html}");
    }

    /// Hours away: the tile shows "—" until the new value lands, never the
    /// old one, without holding up the other tiles, and shows the new one at
    /// the next look.
    #[tokio::test]
    async fn a_positions_value_too_old_to_show_is_a_dash_until_the_new_one_lands() {
        let (_e, state) = kpis_state_with_old_value(dec!(987.65), REWARDS_TTL);
        use futures_util::FutureExt;
        let (tx, rx) = tokio::sync::oneshot::channel();
        let read = kpis_valued(&state, move || async move { rx.await.map_err(|_| eyre::eyre!("dropped")) });
        let Some(html) = read.now_or_never() else {
            panic!("the tiles waited for the positions read");
        };
        assert_eq!(positions_tile(&html), "<div class=\"v\">—", "{html}");
        assert!(html.contains(REPOLL), "{html}");
        tx.send(dec!(12)).unwrap();
        settle().await;
        let html = kpis_valued(&state, || async { Err(eyre::eyre!("fresh: not asked")) }).await;
        assert_eq!(positions_tile(&html), "<div class=\"v\">$12.00", "{html}");
        assert!(!html.contains(REPOLL), "{html}");
    }

    // ── Overview payouts panel ───────────────────────────────────────────────

    const PAYOUTS_REPOLL: &str = "hx-get=\"/overview/rewards\" hx-trigger=\"load delay:2s\"";

    /// A payout of `amount` for the day before `landed_on`, landing just after
    /// that midnight UTC.
    fn payout_activity(landed_on: chrono::NaiveDate, amount: Decimal) -> portfolio::Activity {
        let at = landed_on.and_hms_opt(0, 0, 10).unwrap().and_utc().timestamp();
        serde_json::from_value(serde_json::json!({ "timestamp": at, "type": "REWARD", "usdc_size": amount })).unwrap()
    }

    /// Yesterday's payout of `amount` (landed today) and one of 1 the day before.
    fn payouts_paying(amount: Decimal) -> Vec<portfolio::Activity> {
        let today = Utc::now().date_naive();
        vec![payout_activity(today, amount), payout_activity(today - chrono::Duration::days(1), dec!(1))]
    }

    /// A payouts cache holding `0xabc`'s payouts of `old` yesterday, read long
    /// enough ago (past 4 TTLs) that they are too old to show.
    fn payouts_cache_with_old(old: Decimal) -> Arc<TtlCache<Vec<portfolio::Activity>>> {
        let cache = Arc::new(TtlCache::new(REWARDS_TTL));
        cache.put_at("0xabc", payouts_paying(old), Instant::now().checked_sub(REWARDS_TTL * 5).unwrap());
        cache
    }

    /// The Overview's payouts panel for `0xabc`, read with `fetch`, whitespace
    /// collapsed.
    async fn payouts_panel<F, Fut>(cache: &Arc<TtlCache<Vec<portfolio::Activity>>>, fetch: F) -> String
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: Future<Output = eyre::Result<Vec<portfolio::Activity>>> + Send + 'static,
    {
        let Html(html) =
            overview_rewards_from(cache, Some(("0xabc".to_string(), fetch)), Utc::now().date_naive(), None, None)
                .await
                .expect("no key sent: the card is drawn");
        html.split_whitespace().collect::<Vec<_>>().join(" ")
    }

    /// Hours away, then Polymarket fails: the panel never shows the old
    /// payouts as current (they may predate yesterday's, and the Yesterday
    /// tile shows "—"). "—" while the read is out, with a quick re-look; then
    /// it says the payouts couldn't be loaded.
    #[tokio::test]
    async fn payouts_too_old_to_show_are_not_shown_when_their_read_fails() {
        let cache = payouts_cache_with_old(dec!(7.77));
        let html = payouts_panel(&cache, || async { Err(eyre::eyre!("Polymarket is down")) }).await;
        assert!(!html.contains("$7.77") && !html.contains("$8.77"), "{html}");
        assert!(html.contains("<span class=\"k\">Yesterday</span><span class=\"v\">—</span>"), "{html}");
        assert!(html.contains(PAYOUTS_REPOLL), "the read is on its way: look again soon: {html}");
        settle().await;
        let html = payouts_panel(&cache, || async { Err(eyre::eyre!("cooling down: not asked")) }).await;
        assert!(!html.contains("$7.77") && !html.contains("$8.77"), "{html}");
        assert!(html.contains("Couldn&#39;t load payouts"), "{html}");
        assert!(!html.contains(PAYOUTS_REPOLL), "no quick look after a failure: {html}");
    }

    /// Hours away: the panel shows "—" at once rather than the old payouts
    /// or waiting, and the new ones at the next look.
    #[tokio::test]
    async fn payouts_too_old_to_show_are_a_dash_until_the_new_ones_land() {
        use futures_util::FutureExt;
        let cache = payouts_cache_with_old(dec!(7.77));
        let (tx, rx) = tokio::sync::oneshot::channel();
        let read = payouts_panel(&cache, move || async move { rx.await.map_err(|_| eyre::eyre!("dropped")) });
        let Some(html) = read.now_or_never() else {
            panic!("the panel waited for the payouts read");
        };
        assert!(!html.contains("$7.77"), "{html}");
        assert!(html.contains(PAYOUTS_REPOLL), "{html}");
        tx.send(payouts_paying(dec!(3.5))).unwrap();
        settle().await;
        let html = payouts_panel(&cache, || async { Err(eyre::eyre!("fresh: not asked")) }).await;
        assert!(html.contains("<span class=\"k\">Yesterday</span><span class=\"v\">$3.50</span>"), "{html}");
        assert!(html.contains("<span class=\"k\">Last 7 days</span><span class=\"v\">$4.50</span>"), "{html}");
        assert!(!html.contains(PAYOUTS_REPOLL), "{html}");
    }

    /// The panel polls like the other Overview panels, so a tab hidden
    /// through its one-shot re-look (app.js skips background refreshes in a
    /// hidden tab, and re-fires polls on return) still fills in.
    #[test]
    fn the_payouts_panel_polls_and_is_asked_again_on_return() {
        let page = include_str!("../../templates/index.html");
        assert!(
            page.contains(r#"hx-get="/overview/rewards" hx-trigger="load, every 30s""#),
            "the payouts panel needs a poll for app.js to re-fire on return"
        );
    }

    /// Payouts a few TTLs old are shown (as the Yesterday tile shows them)
    /// while their refresh runs; the next poll shows what it brought, e.g. a
    /// payout that landed since.
    #[tokio::test]
    async fn stale_payouts_shown_are_replaced_at_the_next_poll() {
        let cache = Arc::new(TtlCache::new(REWARDS_TTL));
        cache.put_at("0xabc", payouts_paying(dec!(0)), Instant::now().checked_sub(REWARDS_TTL * 2).unwrap());
        let fresh = payouts_paying(dec!(3.5));
        let html = payouts_panel(&cache, move || async move { Ok(fresh) }).await;
        assert!(html.contains("<span class=\"k\">Yesterday</span><span class=\"v\">$0.00</span>"), "{html}");
        settle().await;
        let html = payouts_panel(&cache, || async { Err(eyre::eyre!("fresh: not asked")) }).await;
        assert!(html.contains("<span class=\"k\">Yesterday</span><span class=\"v\">$3.50</span>"), "{html}");
    }

    #[tokio::test]
    async fn the_payouts_panel_draws_the_range_chart_opening_on_7d() {
        let cache = Arc::new(TtlCache::new(REWARDS_TTL));
        cache.put("0xabc", payouts_paying(dec!(3.5)));
        let html = payouts_panel(&cache, || async { Err(eyre::eyre!("fresh: not asked")) }).await;
        assert!(html.contains("<div class=\"rc mini\" data-rc=\"overview\" data-today="), "{html}");
        assert!(html.contains("data-range=\"7\" aria-pressed=\"true\">7D</button>"), "{html}");
        assert!(html.contains("<div class=\"rc-view\" data-rc-view=\"7\">"), "7D first: {html}");
        assert_eq!(html.matches("role=\"slider\"").count(), 7, "per day and running total, and 30D bars: {html}");
        assert!(html.contains("Show as table"), "{html}");
        assert!(!html.contains("data-kind=\"now\""), "no figure for today, no Now point: {html}");
    }

    /// The card's 30 s poll redraws once a new reading lands (once a minute
    /// while the sampler runs) and gets nothing otherwise; Today is on its
    /// switch, first, and 7D still opens.
    #[tokio::test]
    async fn the_card_is_sent_again_when_a_reading_lands_and_only_then() {
        use super::super::rewards_chart::{Readings, TodayInput, TodayRead};
        use super::super::today_samples::Sample;
        let cache = Arc::new(TtlCache::new(REWARDS_TTL));
        cache.put("0xabc", payouts_paying(dec!(3.5)));
        let today = Utc::now().date_naive();
        let at = |m: i64| today.and_hms_opt(8, 0, 0).unwrap().and_utc() + chrono::Duration::minutes(m);
        // `n` readings a minute apart from 08:00, read a minute after the latest.
        let input = |n: i64| TodayRead {
            input: TodayInput {
                readings: Readings::Read((0..n).map(|m| Sample { at: at(m), total: dec!(0.5) }).collect()),
                prior: Vec::new(),
            },
            at: at(n),
            unreadable: Vec::new(),
        };
        let card = |have: Option<String>, readings: TodayRead| {
            let cache = Arc::clone(&cache);
            async move {
                let fetch = || async { Err::<Vec<portfolio::Activity>, _>(eyre::eyre!("fresh: not asked")) };
                let payouts = Some(("0xabc".to_string(), fetch));
                overview_rewards_read(&cache, payouts, today, Some(dec!(0.5)), Some(&readings), have.as_deref()).await
            }
        };
        let Some(Html(first)) = card(None, input(3)).await else { panic!("the first poll draws the card") };
        let (_, rest) = first.split_once("data-key=\"").unwrap();
        let key = rest.split('"').next().unwrap().to_string();
        assert!(card(Some(key.clone()), input(3)).await.is_none(), "no new reading: nothing to swap");
        assert!(card(Some(key.clone()), input(4)).await.is_some(), "a reading landed (same total)");
        let html = first.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(html.contains("data-range=\"today\" aria-pressed=\"false\">Today</button><button"), "{html}");
        assert!(html.contains("<div class=\"rc-view\" data-rc-view=\"7\">"), "7D first: {html}");
        assert!(html.contains("<div class=\"rc-view\" data-rc-view=\"today\" hidden>"), "{html}");
        assert!(html.contains("<th class=\"num\">Accrued</th>"), "Today's table: {html}");
    }

    /// A wallet earning before its first payout has Today on the card (7D
    /// still opens, saying no payouts yet); without readings it stays the
    /// one message.
    #[tokio::test]
    async fn a_wallet_before_its_first_payout_has_today_on_the_card() {
        use super::super::rewards_chart::{Readings, TodayInput, TodayRead};
        use super::super::today_samples::Sample;
        let cache = Arc::new(TtlCache::new(REWARDS_TTL));
        cache.put("0xabc", Vec::new());
        let today = Utc::now().date_naive();
        let at = today.and_hms_opt(8, 0, 0).unwrap().and_utc();
        let input = TodayInput { readings: Readings::Read(vec![Sample { at, total: dec!(0.5) }]), prior: Vec::new() };
        let input = TodayRead { input, at: at + chrono::Duration::minutes(1), unreadable: Vec::new() };
        let card = |readings: Option<TodayRead>| {
            let cache = Arc::clone(&cache);
            async move {
                let fetch = || async { Err::<Vec<portfolio::Activity>, _>(eyre::eyre!("fresh: not asked")) };
                let payouts = Some(("0xabc".to_string(), fetch));
                overview_rewards_read(&cache, payouts, today, Some(dec!(0.5)), readings.as_ref(), None).await
            }
        };
        let Some(Html(html)) = card(Some(input)).await else { panic!("the card is drawn") };
        let html = html.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(html.contains("data-range=\"today\" aria-pressed=\"false\">Today</button>"), "{html}");
        assert!(html.contains("<div class=\"rc-view\" data-rc-view=\"today\" hidden>"), "{html}");
        assert!(html.contains("<div class=\"rc-view\" data-rc-view=\"7\">"), "{html}");
        assert!(html.contains("No payouts yet."), "{html}");
        let Some(Html(html)) = card(None).await else { panic!("the card is drawn") };
        assert!(!html.contains("rc-switch") && html.contains("No payouts yet."), "{html}");
    }

    /// The card polls every 30 s: when it already shows the chart the server
    /// would draw (same day, payouts and today's figure), nothing is sent.
    #[tokio::test]
    async fn an_unchanged_card_is_not_sent_again() {
        let cache = Arc::new(TtlCache::new(REWARDS_TTL));
        cache.put("0xabc", payouts_paying(dec!(3.5)));
        let today = Utc::now().date_naive();
        let card = |have: Option<String>, so_far: Option<Decimal>| {
            let cache = Arc::clone(&cache);
            async move {
                let fetch = || async { Err::<Vec<portfolio::Activity>, _>(eyre::eyre!("fresh: not asked")) };
                overview_rewards_from(&cache, Some(("0xabc".to_string(), fetch)), today, so_far, have.as_deref()).await
            }
        };
        let Some(Html(first)) = card(None, Some(dec!(1.25))).await else { panic!("the first poll draws the card") };
        let (_, rest) = first.split_once("data-key=\"").unwrap();
        let key = rest.split('"').next().unwrap().to_string();
        assert!(card(Some(key.clone()), Some(dec!(1.25))).await.is_none(), "same key: nothing to swap");
        assert!(card(Some(key.clone()), Some(dec!(1.5))).await.is_some(), "today's figure moved");
        assert!(card(Some(key.clone()), None).await.is_some(), "today's figure went");
        assert!(card(Some("stale".into()), Some(dec!(1.25))).await.is_some());
        cache.put("0xabc", payouts_paying(dec!(4)));
        assert!(card(Some(key), Some(dec!(1.25))).await.is_some(), "a payout changed");
    }

    fn depth_label(depth: Decimal, needs: Decimal, resting: Option<Decimal>) -> Option<String> {
        use crate::engine::test_support::leg;
        let mut c = leg("depth", dec!(0.01));
        c.min_depth_between = needs;
        let status = if resting.is_some() { "Live" } else { "Waiting" };
        QuoteDetail::Target { target: dec!(0.406), depth, resting }.label(&c, status)
    }

    #[test]
    fn depth_amounts_use_the_page_money_format() {
        assert_eq!(
            depth_label(dec!(65940.30), dec!(225000), Some(dec!(0.388))).as_deref(),
            Some("Resting at 38.8¢ — your price 40.6¢ has $65.9k ahead, needs $225.0k"),
        );
        assert_eq!(
            depth_label(dec!(65940.30), dec!(225000), None).as_deref(),
            Some("Only $65.9k ahead at 40.6¢, needs $225.0k"),
        );
    }

    #[test]
    fn depth_amounts_that_compact_alike_are_shown_exactly() {
        assert_eq!(
            depth_label(dec!(224960), dec!(225000), Some(dec!(0.388))).as_deref(),
            Some("Resting at 38.8¢ — your price 40.6¢ has $224,960 ahead, needs $225,000"),
        );
        assert_eq!(
            depth_label(dec!(224960), dec!(225000), None).as_deref(),
            Some("Only $224,960 ahead at 40.6¢, needs $225,000"),
        );
    }

    #[test]
    fn depth_amounts_under_a_thousand_keep_cents() {
        assert_eq!(
            depth_label(dec!(73), dec!(250), Some(dec!(0.388))).as_deref(),
            Some("Resting at 38.8¢ — your price 40.6¢ has $73.00 ahead, needs $250.00"),
        );
        assert_eq!(
            depth_label(dec!(999.60), dec!(1500), None).as_deref(),
            Some("Only $999.60 ahead at 40.6¢, needs $1.5k"),
        );
        // A sub-cent shortfall keeps today's cents format.
        assert_eq!(
            depth_label(dec!(249.996), dec!(250), None).as_deref(),
            Some("Only $250.00 ahead at 40.6¢, needs $250.00"),
        );
    }
}

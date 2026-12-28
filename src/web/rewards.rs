//! Rewards: today's live per-market share and earnings (authenticated, slow
//! call, cached), daily payouts from Polymarket's public activity feed, and
//! your rewards rank from PolyRewards. Every panel is a lazy fragment.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::future::Future;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use alloy::primitives::{Address, B256};
use askama::Template;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{Html, IntoResponse, Response};
use chrono::{DateTime, Days, NaiveDate, Utc};
use polymarket_client_sdk_v2::clob::types::response::UserRewardsEarningResponse;
use rust_decimal::{Decimal, RoundingStrategy};
use rust_decimal_macros::dec;
use serde::Deserialize;
use tower_sessions::Session;

use crate::cache::{Capped, TtlCache};
use crate::engine::executor::Executor;
use crate::rewards::lp_rank::{self, LpRank};
use crate::rewards::portfolio::{self, Activity, DailyPayout};
use crate::types::{MarketConfig, OrderStatus};

use super::dashboard::{load_failed, money, rewards_read_on, slug_of};
use super::rewards_calendar::{self, Calendar, Cell, Month};
use super::rewards_chart::{self, Chart, Readings, Surface, TodayInput};
use super::shell::{render, shell, Shell};
use super::state::WebState;
use super::today_samples;

/// `user_earnings_and_markets_config` is the heaviest call here — it sorts/
/// scores across every reward-eligible market server-side (the SDK's request
/// type can't scope it to "my markets" — see
/// `Executor::user_earnings_and_markets_config`) — so it gets a longer budget.
const MARKETS_CONFIG_TIMEOUT: Duration = Duration::from_secs(20);

// ── History series + chart (shared with Overview) ───────────────────────────

/// The `days` UTC days ending on `last` (oldest first; the caller passes
/// yesterday, as today isn't paid until after midnight UTC), with 0 for days
/// without a payout.
pub(super) fn history_series_to(payouts: &[DailyPayout], days: i64, last: NaiveDate) -> Vec<(NaiveDate, Decimal)> {
    (0..days)
        .rev()
        .map(|i| {
            let d = last - chrono::Duration::days(i);
            let v = payouts.iter().find(|p| p.earned_day == d).map(|p| p.amount).unwrap_or_default();
            (d, v)
        })
        .collect()
}

pub(super) fn sum_last_days(series: &[(NaiveDate, Decimal)], days: usize) -> Decimal {
    series.iter().rev().take(days).map(|(_, v)| *v).sum()
}

// ── Today's earnings (shared) ───────────────────────────────────────────────

/// Fetch today's per-market reward entries. `'static`, so Overview can run it
/// as a background refresh (`get_swr`) without holding up its other numbers.
pub(super) async fn fetch_today_entries(executor: Arc<Executor>) -> eyre::Result<Arc<Vec<UserRewardsEarningResponse>>> {
    fetch_entries_on(executor, Utc::now().date_naive()).await
}

/// [`fetch_today_entries`] for the UTC day `day`.
pub(super) async fn fetch_entries_on(
    executor: Arc<Executor>,
    day: NaiveDate,
) -> eyre::Result<Arc<Vec<UserRewardsEarningResponse>>> {
    let entries = tokio::time::timeout(MARKETS_CONFIG_TIMEOUT, executor.user_earnings_and_markets_config(day))
        .await
        .map_err(|_| eyre::eyre!("Polymarket took too long to answer — it retries on the next refresh."))??;
    Ok(Arc::new(entries))
}

/// Cache key for today's entries: the UTC date, so totals reset at midnight UTC.
pub(super) fn today_key() -> String {
    Utc::now().date_naive().to_string()
}

/// Today's entries as a page reads them.
pub(super) enum TodayRead {
    /// The engine isn't running and nothing is cached.
    NoEngine,
    /// The today sampler's first value of the day is on its way: not a failure.
    Pending,
    Failed(eyre::Report),
    Ready(Arc<Vec<UserRewardsEarningResponse>>),
}

/// Today's per-market reward entries, cached (see `Caches::reward_markets`).
pub(super) async fn today_entries(state: &WebState) -> TodayRead {
    entries_on(state, Utc::now().date_naive()).await
}

/// [`today_entries`] for the UTC day `day` (its cache key and fetch).
async fn entries_on(state: &WebState, day: NaiveDate) -> TodayRead {
    let fetch = state.engine_handle.get().await.map(|(executor, _)| move || fetch_entries_on(executor, day));
    entries_with(state, &day.to_string(), fetch).await
}

/// The entries cached under `key`, fetched with `fetch` when stale (`None`:
/// the engine isn't running, so only what is cached). While the today
/// sampler fetches them (`Caches::fed_entries`) they are only read: pending
/// until its first value, failed when too old to show or its reads fail.
pub(super) async fn entries_with<F, Fut>(state: &WebState, key: &str, fetch: Option<F>) -> TodayRead
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = eyre::Result<Arc<Vec<UserRewardsEarningResponse>>>>,
{
    let cache = &state.caches.reward_markets;
    let Some(fetch) = fetch else {
        return cache.peek(key).map_or(TodayRead::NoEngine, |(v, _)| TodayRead::Ready(v));
    };
    match state.caches.fed_entries(key) {
        Some(Capped::Value(entries)) => TodayRead::Ready(entries),
        Some(Capped::Pending) => TodayRead::Pending,
        Some(Capped::Unavailable) => {
            TodayRead::Failed(eyre::eyre!("Polymarket hasn't answered for a few minutes; retrying."))
        }
        None => match cache.get_or_fetch(key, fetch).await {
            Ok(entries) => TodayRead::Ready(entries),
            Err(e) => TodayRead::Failed(e),
        },
    }
}

/// Today's per-market entries without waiting: the cached list, refreshed in
/// the background when stale (for pages that refresh every few seconds).
pub(super) async fn today_entries_cached(state: &WebState) -> Option<Arc<Vec<UserRewardsEarningResponse>>> {
    entries_cached_on(state, Utc::now().date_naive()).await
}

/// [`today_entries_cached`] for the UTC day `day` (its cache key and fetch).
pub(super) async fn entries_cached_on(
    state: &WebState,
    day: NaiveDate,
) -> Option<Arc<Vec<UserRewardsEarningResponse>>> {
    let fetch = state.engine_handle.get().await.map(|(executor, _)| move || fetch_entries_on(executor, day));
    entries_cached_with(state, &day.to_string(), fetch)
}

/// The entries cached under `key` without waiting, refreshed with `fetch` in
/// the background when stale (`None`: the engine isn't running). While the
/// today sampler fetches them (`Caches::fed_entries`) they are only read, and
/// none shows when they aren't there yet or are too old to show.
pub(super) fn entries_cached_with<F, Fut>(
    state: &WebState,
    key: &str,
    fetch: Option<F>,
) -> Option<Arc<Vec<UserRewardsEarningResponse>>>
where
    F: FnOnce() -> Fut + Send + 'static,
    Fut: Future<Output = eyre::Result<Arc<Vec<UserRewardsEarningResponse>>>> + Send + 'static,
{
    let cache = &state.caches.reward_markets;
    let Some(fetch) = fetch else { return cache.peek(key).map(|(v, _)| v) };
    match state.caches.fed_entries(key) {
        Some(fed) => fed.value(),
        None => cache.get_swr(key, fetch),
    }
}

/// What one market has paid so far today.
pub(super) fn earned(e: &UserRewardsEarningResponse) -> Decimal {
    e.earnings.iter().map(|a| a.earnings).sum()
}

/// Today's total across markets: the sum of the per-market amounts, so it always
/// matches the rows. (Polymarket's day-total endpoint lags during the day.)
pub(super) fn total_earned(entries: &[UserRewardsEarningResponse]) -> Decimal {
    entries.iter().map(earned).sum()
}

// ── Payouts (shared with Overview) ──────────────────────────────────────────

const PAYOUTS_TIMEOUT: Duration = Duration::from_secs(30);

/// What a payouts panel says without a wallet.
pub(super) const NO_WALLET_PAYOUTS: &str = "Configure your wallet in Settings to see payouts.";

/// `user`'s reward payouts from Polymarket's public activity feed, within the
/// time limit.
pub(super) async fn fetch_payouts(user: String) -> eyre::Result<Vec<Activity>> {
    tokio::time::timeout(PAYOUTS_TIMEOUT, portfolio::reward_payouts(&user))
        .await
        .map_err(|_| eyre::eyre!("Polymarket took too long to answer"))?
}

/// Daily payouts for the configured wallet, newest first, from Polymarket's
/// public activity feed (cached). `Err` is a message for the page.
pub(super) async fn load_payouts(state: &WebState) -> Result<Vec<DailyPayout>, String> {
    let Some(user) = state.wallet_address() else {
        return Err(NO_WALLET_PAYOUTS.into());
    };
    let owner = user.clone();
    payouts_awaited(&state.caches.reward_payouts, &user, move || fetch_payouts(owner)).await
}

/// What has been logged about reading the today sampler's files, so each
/// state is said once: today's file failing (and reading again), and each
/// day back that couldn't be read.
#[derive(Debug, Default)]
struct ReadLog {
    today_failing: bool,
    /// Days back already logged, within the days back drawn
    /// ([`rewards_chart::MAX_PRIOR`]): older ones are let go.
    days: BTreeSet<NaiveDate>,
}

#[derive(Debug, PartialEq)]
enum LogLine {
    Warn(String),
    Info(String),
}

impl ReadLog {
    /// Today's file read (`None`) or failed (`Some`, why): what to log, once
    /// a state.
    fn today(&mut self, error: Option<&str>) -> Option<LogLine> {
        match error {
            Some(e) if !self.today_failing => {
                self.today_failing = true;
                Some(LogLine::Warn(format!(
                    "today's rewards samples couldn't be read: {e}. The Today chart says so until they can"
                )))
            }
            None if self.today_failing => {
                self.today_failing = false;
                Some(LogLine::Info("today's rewards samples read again".into()))
            }
            _ => None,
        }
    }

    /// The file of `day`, a day back from `today`, failed: what to log, once
    /// a day.
    fn day_back(&mut self, today: NaiveDate, day: NaiveDate, error: &str) -> Option<LogLine> {
        let oldest = today.checked_sub_days(Days::new(rewards_chart::MAX_PRIOR as u64));
        self.days.retain(|d| oldest.is_none_or(|o| *d >= o));
        self.days.insert(day).then(|| {
            LogLine::Warn(format!(
                "rewards samples of {day} couldn't be read: {error}. Days back shows the day as unavailable"
            ))
        })
    }
}

static READ_LOG: Mutex<ReadLog> = Mutex::new(ReadLog { today_failing: false, days: BTreeSet::new() });

fn log(line: Option<LogLine>) {
    match line {
        Some(LogLine::Warn(m)) => tracing::warn!("{m}"),
        Some(LogLine::Info(m)) => tracing::info!("{m}"),
        None => {}
    }
}

/// A day's samples, or why there are none to trust: its file couldn't be
/// read, or it holds lines but no usable record (torn, or of another day).
fn usable(read: eyre::Result<today_samples::DaySamples>) -> Result<Vec<today_samples::Sample>, String> {
    match read {
        Ok(d) if d.samples.is_empty() && d.bad_lines + d.dropped > 0 => Err(format!(
            "{} unusable line(s) and {} record(s) of another day or out of order, none usable",
            d.bad_lines, d.dropped
        )),
        Ok(d) => Ok(d.samples),
        Err(e) => Err(format!("{e:#}")),
    }
}

/// Today's readings and those of the `back` days before it, for the
/// chart's Today range, from the today sampler's files: `None` without a
/// wallet. Today's file failing to read is an error, never an empty day; a
/// day back's leaves it unavailable. Days back without readings are left out.
pub(super) async fn today_read(state: &WebState, today: NaiveDate, back: usize) -> Option<rewards_chart::TodayRead> {
    let wallet = state.wallet_address()?;
    let at = Utc::now();
    let Ok(wallet) = wallet.parse::<Address>() else {
        log(READ_LOG.lock().unwrap_or_else(PoisonError::into_inner).today(Some("the wallet address isn't one")));
        let input = TodayInput { readings: Readings::Failed, prior: Vec::new() };
        return Some(rewards_chart::TodayRead { input, at, unreadable: Vec::new() });
    };
    let root = today_samples::dir_in(state.store.dir());
    let root = &root;
    let days: Vec<NaiveDate> = (1..=back as u64).filter_map(|k| today.checked_sub_days(Days::new(k))).collect();
    let backs = futures_util::future::join_all(
        days.iter().map(|d| async move { (*d, usable(today_samples::samples_on(root, wallet, *d).await)) }),
    );
    let (read, backs) = tokio::join!(today_samples::samples_on(root, wallet, today), backs);
    let mut logged = READ_LOG.lock().unwrap_or_else(PoisonError::into_inner);
    let readings = match usable(read) {
        Ok(samples) => {
            log(logged.today(None));
            Readings::Read(samples)
        }
        Err(e) => {
            log(logged.today(Some(&e)));
            Readings::Failed
        }
    };
    let (mut prior, mut unreadable) = (Vec::new(), Vec::new());
    for (day, read) in backs {
        match read {
            Ok(samples) if samples.is_empty() => {}
            Ok(samples) => prior.push((day, samples)),
            Err(e) => {
                log(logged.day_back(today, day, &e));
                unreadable.push(day);
            }
        }
    }
    Some(rewards_chart::TodayRead { input: TodayInput { readings, prior }, at, unreadable })
}

/// [`load_payouts`] from `cache`, reading `user`'s payouts with `fetch`.
async fn payouts_awaited<F, Fut>(
    cache: &TtlCache<Vec<Activity>>,
    user: &str,
    fetch: F,
) -> Result<Vec<DailyPayout>, String>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = eyre::Result<Vec<Activity>>>,
{
    cache
        .get_or_fetch(user, fetch)
        .await
        .map(|p| portfolio::daily_payouts(&p))
        .map_err(|e| load_failed("Couldn't load payouts", &e))
}

/// Yesterday's payout (0 if none has landed yet).
pub(super) fn yesterday_amount(days: &[DailyPayout]) -> Decimal {
    amount_earned_on(days, Utc::now().date_naive() - chrono::Duration::days(1)).unwrap_or_default()
}

/// The payout for rewards earned on `day`; `None` until it has landed.
pub(super) fn amount_earned_on(days: &[DailyPayout], day: NaiveDate) -> Option<Decimal> {
    days.iter().find(|d| d.earned_day == day).map(|d| d.amount)
}

/// Yesterday's payout from the cache, refreshed in the background, so a caller
/// that must not wait (the Overview cards) never does. Payouts read too long ago
/// to show (they may predate yesterday's) are not shown: see [`Capped`].
pub(super) fn yesterday_payout_swr(state: &WebState) -> Capped<Decimal> {
    let Some(user) = state.wallet_address() else {
        return Capped::Unavailable;
    };
    let owner = user.clone();
    yesterday_payout(&state.caches.reward_payouts, &user, move || fetch_payouts(owner))
}

/// [`yesterday_payout_swr`] from `cache`, reading `user`'s payouts with `fetch`.
fn yesterday_payout<F, Fut>(cache: &Arc<TtlCache<Vec<Activity>>>, user: &str, fetch: F) -> Capped<Decimal>
where
    F: FnOnce() -> Fut + Send + 'static,
    Fut: Future<Output = eyre::Result<Vec<Activity>>> + Send + 'static,
{
    payouts_read(cache, user, fetch).map(|days| yesterday_amount(&days))
}

/// `user`'s daily payouts from `cache` without waiting, refreshed with `fetch`
/// in the background; payouts read too long ago to show (they may predate
/// yesterday's) are not shown: see [`Capped`].
pub(super) fn payouts_read<F, Fut>(
    cache: &Arc<TtlCache<Vec<Activity>>>,
    user: &str,
    fetch: F,
) -> Capped<Vec<DailyPayout>>
where
    F: FnOnce() -> Fut + Send + 'static,
    Fut: Future<Output = eyre::Result<Vec<Activity>>> + Send + 'static,
{
    cache.get_swr_capped(user, fetch).map(|raw| portfolio::daily_payouts(&raw))
}

/// "1,234,567".
pub(super) fn thousands(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// A reward share already expressed as a percentage, rounded to two decimals.
pub(super) fn share_percent(pct: Decimal) -> String {
    format!("{:.2}%", pct.round_dp_with_strategy(2, RoundingStrategy::MidpointAwayFromZero))
}

/// [`money`] for per-market and per-day amounts, which can be fractions of a
/// cent: a positive amount that would show as "$0.00" shows as "<$0.01".
/// The exact value goes in the cell's title ([`money_exact`]).
fn money_fine(v: Decimal) -> String {
    if v > Decimal::ZERO && v < dec!(0.005) {
        "<$0.01".to_string()
    } else {
        money(v)
    }
}

/// The unrounded amount, for a hover title: "$1.8312".
fn money_exact(v: Decimal) -> String {
    format!("${}", v.normalize())
}

/// A UTC moment shown as "07:00 (00:00 UTC)" in the viewer's own time zone.
/// The server only knows UTC, so `app.js` (`PF.localTimes`) rewrites the text
/// in the browser; without JavaScript the UTC text stays.
pub struct LocalTime {
    pub iso: String,
    /// The fallback and the part in brackets, e.g. "00:00 UTC" or "Oct 29, 00:00 UTC".
    pub utc: String,
    pub with_date: bool,
}

impl LocalTime {
    pub fn new(t: DateTime<Utc>, with_date: bool) -> Self {
        let utc = if with_date { t.format("%b %-d, %H:%M UTC") } else { t.format("%H:%M UTC") }.to_string();
        LocalTime { iso: t.to_rfc3339_opts(chrono::SecondsFormat::Secs, true), utc, with_date }
    }

    /// Today's 00:00 UTC, when the reward day starts.
    pub fn utc_midnight() -> Self {
        Self::new(Utc::now().date_naive().and_time(chrono::NaiveTime::MIN).and_utc(), false)
    }
}

// ── Page ─────────────────────────────────────────────────────────────────────

#[derive(Template)]
#[template(path = "rewards.html")]
struct RewardsTemplate {
    shell: Shell,
    midnight: LocalTime,
    skeleton_rows: usize,
}

/// GET /rewards — the shell; every panel loads as its own fragment.
pub async fn page(State(state): State<WebState>, session: Session) -> Html<String> {
    let cached = state.caches.reward_markets.peek(&today_key());
    let skeleton_rows = {
        let engine = state.engine.read().await;
        today_skeleton_rows(&engine.configs, cached.as_ref().map_or(&[][..], |(entries, _)| entries.as_slice()))
    };
    render(&RewardsTemplate {
        shell: shell(&session, "rewards").await,
        midnight: LocalTime::utc_midnight(),
        skeleton_rows,
    })
}

fn today_skeleton_rows(configs: &[MarketConfig], entries: &[UserRewardsEarningResponse]) -> usize {
    // Two farmed legs or a farmed market with a payout still need only one row.
    let farmed = configs.iter().map(|c| c.condition_id.to_ascii_lowercase());
    let paid = entries.iter().filter(|e| earned(e) > Decimal::ZERO).map(|e| e.condition_id.to_string());
    let mut conditions = HashSet::new();
    for condition in farmed.chain(paid) {
        conditions.insert(condition);
        if conditions.len() == 12 {
            break;
        }
    }
    conditions.len().max(1)
}

// ── KPI row ──────────────────────────────────────────────────────────────────

pub struct Kpi {
    pub label: &'static str,
    pub value: String,
    pub sub: String,
    /// Shown after `sub`, in the viewer's time zone.
    pub time: Option<LocalTime>,
    /// Green value (money earned).
    pub pos: bool,
}

#[derive(Template)]
#[template(path = "_rewards_kpis.html")]
struct KpisTemplate {
    kpis: Vec<Kpi>,
    rank: RankView,
    now: NowFigure,
    /// Today's figure is on its way: look again soon, not at the next 30 s poll.
    repoll: bool,
}

/// Today so far for the history chart's Now point, refreshed with the KPI
/// row: app.js redraws the chart when it changes and hides the point when
/// there is none, so the point never outlives the figure.
struct NowFigure {
    /// The UTC day ("2026-12-16").
    day: String,
    /// The exact amount, as the chart's Now lane carries it; `None` without a figure.
    amount: Option<String>,
    value: String,
    /// [`rewards_chart::paid_key`] of the payouts; `None` when they couldn't be read.
    paid: Option<String>,
    /// [`rewards_chart::samples_key`] of today's readings; `None` without a wallet.
    samples: Option<String>,
}

pub struct RankView {
    pub value: String,
    pub tier: Option<String>,
    pub sub: String,
    pub link: &'static str,
}

/// GET /rewards/kpis — today so far, yesterday, last 7 days, all time, rewards rank.
pub async fn kpis(State(state): State<WebState>) -> Html<String> {
    Html(kpis_on(&state, Utc::now().date_naive()).await)
}

/// The KPI row on the UTC day `day`: every window in it ends on that one day.
async fn kpis_on(state: &WebState, day: NaiveDate) -> String {
    let samples = async { today_read(state, day, 0).await.map(|t| t.key(day)) };
    kpis_with_samples(state, day, || entries_on(state, day), load_payouts(state), samples).await
}

/// [`kpis_on`], reading today's entries with `read_today` while `payouts` load.
#[cfg(test)]
pub(super) async fn kpis_with<R, RFut, P>(state: &WebState, day: NaiveDate, read_today: R, payouts: P) -> String
where
    R: Fn() -> RFut,
    RFut: Future<Output = TodayRead>,
    P: Future<Output = Result<Vec<DailyPayout>, String>>,
{
    kpis_with_samples(state, day, read_today, payouts, async { None }).await
}

/// [`kpis_on`], reading today's entries with `read_today` while `payouts`
/// and what today's readings are (`samples`) load.
async fn kpis_with_samples<R, RFut, P, S>(
    state: &WebState,
    day: NaiveDate,
    read_today: R,
    payouts: P,
    samples: S,
) -> String
where
    R: Fn() -> RFut,
    RFut: Future<Output = TodayRead>,
    P: Future<Output = Result<Vec<DailyPayout>, String>>,
    S: Future<Output = Option<String>>,
{
    let (today, payouts, samples) = tokio::join!(read_today(), payouts, samples);
    // The sampler's first value of the day may have landed while the payouts loaded.
    let today = match today {
        TodayRead::Pending => read_today().await,
        read => read,
    };
    kpis_page(state, day, today, payouts, samples)
}

/// [`kpis_on`] from today's entries as read and the payouts as loaded.
#[cfg(test)]
pub(super) fn kpis_from(
    state: &WebState,
    day: NaiveDate,
    today: TodayRead,
    payouts: Result<Vec<DailyPayout>, String>,
) -> String {
    kpis_page(state, day, today, payouts, None)
}

/// [`kpis_on`] from today's entries as read, the payouts as loaded and what
/// today's readings are ([`rewards_chart::samples_key`]).
fn kpis_page(
    state: &WebState,
    day: NaiveDate,
    today: TodayRead,
    payouts: Result<Vec<DailyPayout>, String>,
    samples: Option<String>,
) -> String {
    let yesterday = day - chrono::Duration::days(1);
    let repoll = matches!(today, TodayRead::Pending);
    let today_total = match &today {
        TodayRead::Ready(entries) => Some(total_earned(entries)),
        TodayRead::NoEngine | TodayRead::Pending | TodayRead::Failed(_) => None,
    };
    let now = NowFigure {
        day: day.to_string(),
        amount: today_total.map(|v| v.normalize().to_string()),
        value: today_total.map(money).unwrap_or_default(),
        paid: payouts.as_ref().ok().map(|days| rewards_chart::paid_key(days, yesterday)),
        samples,
    };

    let today_kpi = match today {
        TodayRead::Ready(entries) => Kpi {
            label: "Today so far",
            value: money(total_earned(&entries)),
            sub: "since".into(),
            time: Some(LocalTime::utc_midnight()),
            pos: true,
        },
        TodayRead::Pending => {
            Kpi { label: "Today so far", value: "—".into(), sub: "on its way".into(), time: None, pos: true }
        }
        TodayRead::Failed(_) => Kpi {
            label: "Today so far",
            value: "—".into(),
            sub: "Polymarket didn't answer, retrying".into(),
            time: None,
            pos: true,
        },
        TodayRead::NoEngine => {
            Kpi { label: "Today so far", value: "—".into(), sub: "engine not running".into(), time: None, pos: true }
        }
    };

    let mut kpis = vec![today_kpi];
    match &payouts {
        Ok(days) => {
            kpis.push(match days.iter().find(|d| d.earned_day == yesterday) {
                Some(d) => Kpi {
                    label: "Yesterday",
                    value: money(d.amount),
                    sub: "paid".into(),
                    time: Some(LocalTime::new(d.paid_at, true)),
                    pos: true,
                },
                None => Kpi {
                    label: "Yesterday",
                    value: money(Decimal::ZERO),
                    sub: "no payout yet".into(),
                    time: None,
                    pos: true,
                },
            });
            let series = history_series_to(days, 30, yesterday);
            kpis.push(Kpi {
                label: "Last 7 days",
                value: money(sum_last_days(&series, 7)),
                sub: format!("30 days: {}", money(sum_last_days(&series, 30))),
                time: None,
                pos: true,
            });
            let total: Decimal = days.iter().map(|d| d.amount).sum();
            let sub = match days.last() {
                Some(first) => format!(
                    "{} day{} paid since {}",
                    days.len(),
                    if days.len() == 1 { "" } else { "s" },
                    first.earned_day.format("%b %-d, %Y")
                ),
                None => "no payouts yet".into(),
            };
            kpis.push(Kpi { label: "All time", value: money(total), sub, time: None, pos: true });
        }
        Err(e) => {
            for label in ["Yesterday", "Last 7 days", "All time"] {
                kpis.push(Kpi { label, value: "—".into(), sub: e.clone(), time: None, pos: true });
            }
        }
    }

    render(&KpisTemplate { kpis, rank: rank_view(state), now, repoll }).0
}

/// `user`'s cached rank, refreshed in the background, so a caller never waits
/// for a download of PolyRewards' public list (~26 MB). `None` until the first
/// lookup lands.
pub(super) fn cached_rank(state: &WebState, user: &str) -> Option<LpRank> {
    let fetch_user = user.to_string();
    let cache = Arc::clone(&state.caches.lp_rank);
    state.caches.lp_rank.get_swr(user, move || async move {
        let now = lp_rank::fetch(&fetch_user).await;
        let previous = cache.peek(&fetch_user).map(|(v, _)| v);
        Ok::<_, std::convert::Infallible>(now.after(previous.as_ref()))
    })
}

/// The rank card never waits: it shows the cached rank and refreshes it in
/// the background.
fn rank_view(state: &WebState) -> RankView {
    let link = lp_rank::SITE_URL;
    let Some(user) = state.wallet_address() else {
        return RankView { value: "—".into(), tier: None, sub: "configure your wallet".into(), link };
    };
    match cached_rank(state, &user) {
        Some(r @ LpRank::Ranked { rank, total }) => RankView {
            value: format!("#{}", thousands(rank)),
            tier: r.tier(),
            sub: format!("of {} wallets", thousands(total)),
            link,
        },
        Some(LpRank::NotRanked { total }) => {
            RankView {
                value: "—".into(), tier: None, sub: format!("not among {} wallets yet", thousands(total)), link
            }
        }
        Some(r @ LpRank::Outdated { rank, total }) => RankView {
            value: format!("#{}", thousands(rank)),
            tier: r.tier(),
            sub: format!("of {} wallets · last check failed, retrying", thousands(total)),
            link,
        },
        Some(LpRank::Unavailable) => {
            RankView {
                value: "—".into(), tier: None, sub: "rank unavailable, retrying in a few minutes".into(), link
            }
        }
        None => {
            RankView { value: "…".into(), tier: None, sub: "checking PolyRewards (can take a minute)".into(), link }
        }
    }
}

// ── Payout history (chart + table) ───────────────────────────────────────────

pub struct PayoutRow {
    pub day: String,
    pub paid_at: LocalTime,
    pub amount: String,
    pub amount_exact: String,
}

#[derive(Default, Template)]
#[template(path = "_rewards_history.html")]
struct HistoryTemplate {
    error: Option<String>,
    chart: Chart,
    rows: Vec<PayoutRow>,
}

/// GET /rewards/history — the payouts chart (Today, 7D with today so far,
/// 30D, All), with every payout as a table.
pub async fn history(State(state): State<WebState>) -> Html<String> {
    // One read of the clock: across midnight UTC, today's figure and the last
    // paid day must still be one day apart.
    let today = Utc::now().date_naive();
    let executor = state.engine_handle.get().await.map(|(e, _)| e);
    let (payouts, so_far, readings) = tokio::join!(
        load_payouts(&state),
        async {
            rewards_read_on(&state, &today.to_string(), executor.map(|e| move || fetch_entries_on(e, today))).value()
        },
        today_read(&state, today, rewards_chart::MAX_PRIOR)
    );
    let days = match payouts {
        Ok(d) => d,
        Err(e) => return render(&HistoryTemplate { error: Some(e), ..HistoryTemplate::default() }),
    };
    render(&history_template_read(days, so_far, today, readings.as_ref()))
}

/// [`history_template_read`] without the Today range.
#[cfg(test)]
fn history_template(days: Vec<DailyPayout>, today_so_far: Option<Decimal>, today: NaiveDate) -> HistoryTemplate {
    history_template_read(days, today_so_far, today, None)
}

/// The history panel for `days` of payouts on the UTC day `today`, with
/// today's figure so far when it is fresh enough to show, and the Today
/// range when its readings are given.
fn history_template_read(
    days: Vec<DailyPayout>,
    today_so_far: Option<Decimal>,
    today: NaiveDate,
    readings: Option<&rewards_chart::TodayRead>,
) -> HistoryTemplate {
    let yesterday = today - chrono::Duration::days(1);
    HistoryTemplate {
        error: None,
        chart: rewards_chart::chart_with_readings(&days, yesterday, Surface::Rewards, today_so_far, readings),
        rows: days
            .iter()
            .map(|d| PayoutRow {
                day: d.earned_day.format("%a %b %-d, %Y").to_string(),
                paid_at: LocalTime::new(d.paid_at, true),
                amount: money_fine(d.amount),
                amount_exact: money_exact(d.amount),
            })
            .collect(),
    }
}

// ── Payout calendar ──────────────────────────────────────────────────────────

#[derive(Template)]
#[template(path = "_rewards_calendar.html")]
struct CalendarTemplate {
    error: Option<String>,
    /// `None` before the first payout (or with `error`).
    cal: Option<Calendar>,
    /// [`rewards_chart::paid_key`] ("" with `error`): before the first
    /// payout app.js reloads the calendar once the KPI row's differs.
    paid: String,
    empty: &'static str,
}

/// The page of the payout calendar its buttons ask for.
#[derive(Default, Deserialize)]
pub struct CalendarQuery {
    /// The page's month, "2026-12"; the latest page without it.
    month: Option<String>,
    /// "30", without a `month`: the last 30 days.
    last: Option<String>,
}

/// A [`CalendarQuery`] that makes sense.
enum CalendarPage {
    /// `None`: the latest.
    Month(Option<Month>),
    Last30,
}

impl CalendarQuery {
    fn page(&self) -> Result<CalendarPage, &'static str> {
        match (self.month.as_deref(), self.last.as_deref()) {
            (None, None) => Ok(CalendarPage::Month(None)),
            (Some(month), None) => match Month::parse(month) {
                Some(month) => Ok(CalendarPage::Month(Some(month))),
                None => Err("Not a month."),
            },
            (None, Some("30")) => Ok(CalendarPage::Last30),
            (None, Some(_)) => Err("Only the last 30 days."),
            (Some(_), Some(_)) => Err("A month or the last 30 days, not both."),
        }
    }
}

/// GET /rewards/calendar — the payout calendar's page for `month`, or for the
/// `last` 30 days; anything else is a 400. A month outside the payouts gives
/// the nearest page (the latest or the earliest), so an old link still works.
pub async fn calendar(State(state): State<WebState>, Query(q): Query<CalendarQuery>) -> Response {
    let page = match q.page() {
        Ok(page) => page,
        Err(why) => return (StatusCode::BAD_REQUEST, why).into_response(),
    };
    let today = Utc::now().date_naive();
    let payouts = load_payouts(&state).await;
    render(&match page {
        CalendarPage::Month(asked) => calendar_template(payouts, today, asked),
        CalendarPage::Last30 => last_30_template(payouts, today),
    })
    .into_response()
}

/// The calendar's page for the month `asked` for the payouts as loaded on the
/// UTC day `today` (paid up to yesterday).
fn calendar_template(
    payouts: Result<Vec<DailyPayout>, String>,
    today: NaiveDate,
    asked: Option<Month>,
) -> CalendarTemplate {
    calendar_page(payouts, today, |days, yesterday| rewards_calendar::calendar(days, yesterday, asked))
}

/// [`calendar_template`] for the last 30 days.
fn last_30_template(payouts: Result<Vec<DailyPayout>, String>, today: NaiveDate) -> CalendarTemplate {
    calendar_page(payouts, today, rewards_calendar::last_30)
}

/// The page `draw` makes of the payouts, given with yesterday, or why there is none.
fn calendar_page(
    payouts: Result<Vec<DailyPayout>, String>,
    today: NaiveDate,
    draw: impl FnOnce(&[DailyPayout], NaiveDate) -> Option<Calendar>,
) -> CalendarTemplate {
    let yesterday = today.pred_opt().unwrap_or(today);
    match payouts {
        Err(e) => CalendarTemplate { error: Some(e), cal: None, paid: String::new(), empty: rewards_chart::NO_PAYOUTS },
        Ok(days) => CalendarTemplate {
            error: None,
            cal: draw(&days, yesterday),
            paid: rewards_chart::paid_key(&days, yesterday),
            empty: rewards_chart::NO_PAYOUTS,
        },
    }
}

// ── Today, by market ─────────────────────────────────────────────────────────

#[derive(Clone)]
pub struct RewardRow {
    pub label: String,
    pub slug: String,
    /// "farming", "placing", "pausing", "paused", "expired", "waiting" or "removed".
    pub status: &'static str,
    /// An "expired" market whose legs are all paused too: it stays paused after Renew.
    pub paused_too: bool,
    /// Polymarket no longer lists it (it left the rewards program): its
    /// earnings are as last listed, still paid (see `today_rows`).
    pub unlisted: bool,
    pub share: String,
    pub earned_today: String,
    pub earned_exact: String,
    pub pool_per_day: String,
    earned: Decimal,
    share_pct: Decimal,
}

#[derive(Template)]
#[template(path = "_rewards_table.html")]
struct RewardsTableTemplate {
    engine_running: bool,
    rows: Vec<RewardRow>,
    today_total: String,
    error: Option<String>,
}

/// The table's total while today's numbers are on their way. No other state
/// shows it: a read total is money, and the others show none.
const PENDING_TOTAL: &str = "—";

impl RewardsTableTemplate {
    /// Today's numbers are on their way: the table looks again in 2 s, as the
    /// Overview tile does, instead of at its next 30 s poll. Only then, so the
    /// look-again can't loop.
    fn repoll(&self) -> bool {
        self.engine_running && self.error.is_none() && self.today_total == PENDING_TOTAL
    }
}

/// GET /rewards/table — every market this bot farms, plus any other market that
/// paid you today (e.g. one you removed), with your live share and earnings.
pub async fn table(State(state): State<WebState>) -> Html<String> {
    table_from(&state, today_entries(&state).await).await
}

/// [`table`] from today's entries as read.
pub(super) async fn table_from(state: &WebState, today: TodayRead) -> Html<String> {
    let entries = match today {
        TodayRead::Ready(entries) => entries,
        TodayRead::Pending => {
            let (configs, order_status) = {
                let s = state.engine.read().await;
                (s.configs.clone(), s.order_status.clone())
            };
            return render(&RewardsTableTemplate {
                engine_running: true,
                rows: pending_rows(&configs, &order_status),
                today_total: PENDING_TOTAL.into(),
                error: None,
            });
        }
        TodayRead::Failed(e) => {
            return render(&RewardsTableTemplate {
                engine_running: true,
                rows: Vec::new(),
                today_total: String::new(),
                error: Some(load_failed("Could not load reward data", &e)),
            })
        }
        TodayRead::NoEngine => {
            return render(&RewardsTableTemplate {
                engine_running: false,
                rows: Vec::new(),
                today_total: String::new(),
                error: None,
            })
        }
    };
    let (configs, order_status) = {
        let s = state.engine.read().await;
        (s.configs.clone(), s.order_status.clone())
    };
    let rows = build_table_marked(&entries, &configs, &order_status, &state.caches.reward_unlisted.get());
    render(&RewardsTableTemplate {
        engine_running: true,
        rows,
        today_total: money(total_earned(&entries)),
        error: None,
    })
}

/// The farmed markets while today's numbers are on their way: their status,
/// with "—" for every number.
fn pending_rows(configs: &[MarketConfig], order_status: &HashMap<String, OrderStatus>) -> Vec<RewardRow> {
    build_table(&[], configs, order_status)
        .into_iter()
        .map(|row| RewardRow {
            share: "—".into(),
            earned_today: "—".into(),
            earned_exact: "Today's rewards are on their way".into(),
            pool_per_day: "—".into(),
            ..row
        })
        .collect()
}

/// Farmed markets first (with or without a share yet), then other markets
/// that paid today; markets that are neither are left out. Highest earner first.
fn build_table(
    entries: &[UserRewardsEarningResponse],
    configs: &[MarketConfig],
    order_status: &HashMap<String, OrderStatus>,
) -> Vec<RewardRow> {
    build_table_marked(entries, configs, order_status, &BTreeSet::new())
}

/// [`build_table`], marking the markets in `unlisted` as no longer listed.
fn build_table_marked(
    entries: &[UserRewardsEarningResponse],
    configs: &[MarketConfig],
    order_status: &HashMap<String, OrderStatus>,
    unlisted: &BTreeSet<B256>,
) -> Vec<RewardRow> {
    // Only a confirmed cancel counts as gone: until then the leg may still
    // have an order on the book, paused or not.
    let order_up = |c: &MarketConfig| {
        matches!(
            order_status.get(&c.id),
            Some(OrderStatus::Live { .. } | OrderStatus::Placing { .. } | OrderStatus::Cancelling { .. })
        )
    };
    // The status word, plus whether an "expired" market is paused too (Renew
    // leaves it paused), as Farms shows it.
    let status_of = |cid: &str| -> (&'static str, bool) {
        let now = chrono::Utc::now();
        let legs: Vec<&MarketConfig> = configs.iter().filter(|c| c.condition_id.eq_ignore_ascii_case(cid)).collect();
        let all_paused = legs.iter().all(|c| c.paused);
        if legs.is_empty() {
            ("removed", false)
        } else if legs.iter().any(|c| !c.paused && matches!(order_status.get(&c.id), Some(OrderStatus::Live { .. }))) {
            ("farming", false)
        } else if legs.iter().any(|c| !c.paused && order_up(c)) {
            ("placing", false)
        } else if legs.iter().any(|c| order_up(c)) {
            ("pausing", false)
        } else if legs.iter().all(|c| c.expires_at <= now) {
            ("expired", all_paused)
        } else if all_paused {
            ("paused", false)
        } else if legs.iter().all(|c| c.paused || c.expires_at <= now) {
            ("expired", false)
        } else {
            ("waiting", false)
        }
    };

    let mut rows: Vec<RewardRow> = entries
        .iter()
        .filter_map(|e| {
            let cid = e.condition_id.to_string();
            let (status, paused_too) = status_of(&cid);
            let paid = earned(e);
            if status == "removed" && paid <= Decimal::ZERO {
                return None;
            }
            let pool: Decimal = e.rewards_config.iter().map(|r| r.rate_per_day).sum();
            // Its share and pool are as last listed, not now: not shown.
            let unlisted = unlisted.contains(&e.condition_id);
            Some(RewardRow {
                label: e.question.clone(),
                slug: e.market_slug.clone(),
                status,
                paused_too,
                unlisted,
                share: if unlisted { "—".into() } else { share_percent(e.earning_percentage) },
                earned_today: money_fine(paid),
                earned_exact: money_exact(paid),
                pool_per_day: match super::dashboard::daily_rewards(pool) {
                    _ if unlisted => "—".into(),
                    s if s.is_empty() => "—".into(),
                    s => s,
                },
                earned: paid,
                share_pct: e.earning_percentage,
            })
        })
        .collect();

    // Farmed markets Polymarket didn't list (no share and nothing paid yet).
    let mut seen: Vec<String> = entries.iter().map(|e| e.condition_id.to_string().to_lowercase()).collect();
    for c in configs {
        let cid = c.condition_id.to_lowercase();
        if seen.contains(&cid) {
            continue;
        }
        seen.push(cid);
        let (status, paused_too) = status_of(&c.condition_id);
        rows.push(RewardRow {
            label: c.label.clone(),
            slug: slug_of(&c.url),
            status,
            paused_too,
            unlisted: false,
            share: "0.00%".into(),
            earned_today: money_fine(Decimal::ZERO),
            earned_exact: money_exact(Decimal::ZERO),
            pool_per_day: "—".into(),
            earned: Decimal::ZERO,
            share_pct: Decimal::ZERO,
        });
    }
    rows.sort_by(|a, b| b.earned.cmp(&a.earned).then(b.share_pct.cmp(&a.share_pct)));
    rows
}

#[cfg(test)]
mod tests {
    use super::*;

    fn payout(day: NaiveDate, amount: Decimal) -> DailyPayout {
        let paid_at = (day + chrono::Duration::days(1)).and_hms_opt(0, 0, 10).unwrap().and_utc();
        DailyPayout { earned_day: day, paid_at, amount }
    }

    #[test]
    fn steady_layout_empty_rewards_message_is_readable_html() {
        let today = NaiveDate::from_ymd_opt(2026, 1, 2).unwrap();
        let empty = history_template(Vec::new(), None, today).render().unwrap();
        assert!(empty.contains("No payouts yet. Each UTC day is paid"), "{empty}");
        assert!(!empty.contains("<svg class=\"rc-svg"), "empty message must not scale with the SVG: {empty}");
    }

    #[test]
    fn series_fills_missing_days_and_sums() {
        let yesterday = Utc::now().date_naive() - chrono::Duration::days(1);
        let days = vec![payout(yesterday, dec!(2)), payout(yesterday - chrono::Duration::days(10), dec!(5))];
        let s = history_series_to(&days, 30, yesterday);
        assert_eq!(s.len(), 30);
        assert_eq!(s.last().unwrap(), &(yesterday, dec!(2)));
        assert_eq!(sum_last_days(&s, 7), dec!(2));
        assert_eq!(sum_last_days(&s, 30), dec!(7));
        let html = history_template(days, None, Utc::now().date_naive()).render().unwrap();
        assert!(html.contains("<rect class=\"rc-bar"), "{html}");
        // Screen readers get a name for each plot.
        assert!(html.contains("role=\"slider\" aria-label=\"Daily payouts in UTC,"), "{html}");
    }

    #[test]
    fn local_time_carries_iso_and_utc_fallback() {
        let t = DateTime::parse_from_rfc3339("2026-10-29T00:00:10Z").unwrap().with_timezone(&Utc);
        let with_date = LocalTime::new(t, true);
        assert_eq!((with_date.iso.as_str(), with_date.utc.as_str()), ("2026-10-29T00:00:10Z", "Oct 29, 00:00 UTC"));
        assert_eq!(LocalTime::new(t, false).utc, "00:00 UTC");
        assert!(LocalTime::utc_midnight().iso.ends_with("T00:00:00Z"));
    }

    #[test]
    fn thousands_separators() {
        assert_eq!(thousands(7), "7");
        assert_eq!(thousands(1_234), "1,234");
        assert_eq!(thousands(171_709), "171,709");
        assert_eq!(thousands(1_000_000), "1,000,000");
    }

    fn config(id: &str, cid: u8, paused: bool) -> MarketConfig {
        serde_json::from_value(serde_json::json!({
            "id": id, "url": "https://polymarket.com/event/ev/farmed-market", "label": format!("Farmed {id}"),
            "condition_id": format!("0x{cid:064x}"), "token_id": "1", "token_label": "Yes",
            "tick_size": "0.01", "distance": "0.01", "min_depth_between": "0", "order_size": "50",
            "expires_at": "2099-01-01T00:00:00Z", "paused": paused,
        }))
        .unwrap()
    }

    #[test]
    fn table_keeps_farmed_and_paid_markets_only() {
        // 1: farmed + live, 2: farmed but paused, 3: removed but paid today,
        // 4: someone else's market with nothing for us, 5: farmed, not listed yet.
        let entries = vec![entry(1, &["0.10"]), entry(2, &["0.40"]), entry(3, &["0.05"]), entry(4, &["0"])];
        let configs = vec![config("a", 1, false), config("b", 2, true), config("c", 5, false)];
        let mut status = HashMap::new();
        status.insert("a".to_string(), OrderStatus::Live { order_id: "o".into(), price: dec!(0.5) });

        let rows = build_table(&entries, &configs, &status);
        let got: Vec<(&str, &str)> = rows.iter().map(|r| (r.status, r.earned_today.as_str())).collect();
        assert_eq!(got, vec![("paused", "$0.40"), ("farming", "$0.10"), ("removed", "$0.05"), ("waiting", "$0.00")]);
        assert_eq!(rows[3].slug, "farmed-market");
    }

    fn entry(cid: u8, earnings: &[&str]) -> UserRewardsEarningResponse {
        let zero = format!("0x{}", "0".repeat(40));
        let earnings: Vec<_> = earnings
            .iter()
            .map(|e| serde_json::json!({ "asset_address": zero, "earnings": e, "asset_rate": "1" }))
            .collect();
        serde_json::from_value(serde_json::json!({
            "condition_id": format!("0x{cid:064x}"),
            "question": "Q", "market_slug": "m", "event_slug": "e", "image": "",
            "rewards_max_spread": "3", "rewards_min_size": "50", "market_competitiveness": "1",
            "maker_address": zero, "earning_percentage": "1.5", "earnings": earnings,
        }))
        .unwrap()
    }

    #[tokio::test]
    async fn rewards_skeleton_includes_distinct_removed_markets_paid_today() {
        let (_env, state) = position_reward_state();
        {
            let mut engine = state.engine.write().await;
            engine.configs[0].condition_id = format!("0X{:064X}", 0xAB);
            engine.configs.push(config("b", 0xBC, false));
        }
        let today = Utc::now().date_naive();
        state.caches.reward_markets.put(&today.pred_opt().unwrap().to_string(), Arc::new(vec![entry(0xDD, &["1"])]));
        let entries = vec![entry(0xAB, &["1"]), entry(0xCC, &["1"]), entry(0xCC, &["1"]), entry(0xEE, &["0"])];
        for (entries, expected) in [(entries, 3), ((1..=15).map(|id| entry(id, &["1"])).collect(), 12)] {
            let entries = Arc::new(entries);
            for day in [today, today.succ_opt().unwrap()] {
                state.caches.reward_markets.put(&day.to_string(), Arc::clone(&entries));
            }
            let session = Session::new(None, Arc::new(state.sessions.clone()), None);
            let Html(html) = page(State(state.clone()), session).await;
            let (_, panel) = html.split_once("id=\"rewards-today\"").unwrap();
            let (panel, _) = panel.split_once("</section>").unwrap();
            let (_, body) = panel.split_once("<tbody>").unwrap();
            let (body, _) = body.split_once("</tbody>").unwrap();
            assert_eq!(body.matches("<tr>").count(), expected, "skeleton body rows");
        }
    }

    #[test]
    fn today_total_is_the_sum_of_the_market_rows() {
        let entries = vec![entry(1, &["0.25", "0.05"]), entry(2, &["1.10"]), entry(3, &[])];
        assert_eq!(earned(&entries[0]), dec!(0.30));
        assert_eq!(total_earned(&entries), dec!(1.40));
        assert_eq!(total_earned(&[]), Decimal::ZERO);
    }

    #[test]
    fn money_is_two_decimals_rounded_with_dust_and_exact_titles() {
        assert_eq!(money(dec!(0)), "$0.00");
        assert_eq!(money(dec!(1.8312)), "$1.83");
        assert_eq!(money(dec!(1.835)), "$1.84", "half away from zero, not truncated");
        assert_eq!(money(dec!(12.345)), "$12.35");
        assert_eq!(money_fine(dec!(0)), "$0.00");
        assert_eq!(money_fine(dec!(0.004)), "<$0.01", "non-zero never shows as $0.00");
        assert_eq!(money_fine(dec!(0.005)), "$0.01");
        assert_eq!(money_fine(dec!(0.4999)), "$0.50");
        assert_eq!(money_exact(dec!(1.83120)), "$1.8312");
        assert_eq!(money_exact(dec!(0)), "$0");
    }

    #[test]
    fn chart_tooltip_rounds_the_payout() {
        let nov = |d| NaiveDate::from_ymd_opt(2026, 11, d).unwrap();
        let days = vec![payout(nov(1), dec!(1.239)), payout(nov(2), dec!(2.125)), payout(nov(3), dec!(0))];
        let html = payout_history_markup(days, nov(3));
        assert!(html.contains("data-name=\"Sun, Nov 1\" data-value=\"$1.24\""), "not truncated to $1.23: {html}");
        assert!(html.contains("data-name=\"Mon, Nov 2\" data-value=\"$2.13\""), "half away from zero: {html}");
        assert!(html.contains("data-name=\"Tue, Nov 3\" data-value=\"$0.00\""), "{html}");
    }

    /// The history panel for `days`, the chart ending on `last`.
    fn payout_history_markup(days: Vec<DailyPayout>, last: NaiveDate) -> String {
        history_template(days, None, last.succ_opt().unwrap()).render().unwrap()
    }

    #[test]
    fn payout_history_shows_rounded_amounts_and_dates() {
        let day = NaiveDate::from_ymd_opt(2026, 11, 29).unwrap();
        let next = day.succ_opt().unwrap();
        let html = payout_history_markup(vec![payout(day, dec!(68.405)), payout(next, dec!(1.239))], next);
        assert!(html.contains(">$68.41</"), "the Nov 29 amount is missing or not rounded");
        assert!(html.contains("data-value=\"$1.24\""), "the Nov 30 amount is missing or not rounded");
        assert!(html.contains(">Nov 29</") && html.contains(">Nov 30</"), "missing day labels");
        assert!(html.contains("data-name=\"Sun, Nov 29\" data-value=\"$68.41\""), "missing hover details");
    }

    #[test]
    fn payout_history_trims_only_leading_zero_days() {
        let nov = |d| NaiveDate::from_ymd_opt(2026, 11, d).unwrap();
        let days = vec![payout(nov(27), dec!(2)), payout(nov(29), dec!(3))];
        let html = payout_history_markup(days, nov(30));
        assert!(!html.contains("data-name=\"Thu, Nov 26\""), "a day before the first payout has no point");
        for day in ["Sat, Nov 28", "Mon, Nov 30"] {
            assert!(html.contains(&format!("data-name=\"{day}\" data-value=\"$0.00\"")), "missing zero day {day}");
        }
        assert!(!html.contains(">$0.00</"), "zero days should not have a visible amount");
    }

    #[test]
    fn payout_history_keeps_the_empty_state_and_escapes_errors() {
        let day = NaiveDate::from_ymd_opt(2026, 11, 29).unwrap();
        // No payout yet, or only one for after the last day shown (today).
        for days in [vec![], vec![payout(day.succ_opt().unwrap(), dec!(1))]] {
            let html = payout_history_markup(days, day);
            assert!(html.contains("No payouts yet. Each UTC day is paid shortly after the following midnight UTC."));
            assert!(!html.contains("Nov 29"), "an empty history should have no date labels or bars");
        }

        let message = r#"<em title="upstream">Unavailable & retrying</em>"#;
        let html = HistoryTemplate { error: Some(message.into()), ..HistoryTemplate::default() }.render().unwrap();
        assert!(html.contains("Unavailable"));
        assert!(!html.contains("<em") && !html.contains("Unavailable & retrying"), "error rendered as raw HTML");
    }

    /// One payout a day for the `n` days before `today`, each `amount`.
    fn paid_days(today: NaiveDate, n: i64, amount: Decimal) -> Vec<DailyPayout> {
        (1..=n).map(|i| payout(today - chrono::Duration::days(i), amount)).collect()
    }

    #[test]
    fn history_opens_on_7d_with_the_switch_the_prior_weeks_and_the_table() {
        let today = NaiveDate::from_ymd_opt(2026, 12, 16).unwrap();
        let html = history_template(paid_days(today, 40, dec!(1)), None, today).render().unwrap();
        assert!(html.contains("<div class=\"seg rc-switch\" role=\"group\" aria-label=\"Paid period\">"), "{html}");
        for (range, label, pressed) in [("7", "7D", true), ("30", "30D", false), ("all", "All", false)] {
            let button = format!("data-range=\"{range}\" aria-pressed=\"{pressed}\">{label}</button>");
            assert!(html.contains(&button), "{button}");
        }
        assert!(html.contains("<div class=\"rc-view\" data-rc-view=\"7\">"), "7D shows first");
        assert!(html.contains("data-rc-view=\"30\" hidden>"));
        assert!(html.contains("data-rc-view=\"all\" hidden>"));
        // Per day first, then the running total (and 30D bars), each readable by key.
        assert_eq!(html.matches("tabindex=\"0\" role=\"slider\"").count(), 7, "each plot can be read by key");
        assert!(html.contains("data-rc-mode=\"per\" data-rc-title=\"Daily payouts\" tabindex"), "{html}");
        assert!(html.contains("data-rc-mode=\"total\" data-rc-title=\"Running total\" hidden"), "{html}");
        assert!(html.contains("data-action=\"rc-mode\" data-mode=\"per\" aria-pressed=\"true\">Per day</button>"));
        assert!(html.contains("data-action=\"rc-style\" data-style=\"bars\" aria-pressed=\"false\">Bars</button>"));
        assert!(html.contains(
            "aria-label=\"Daily payouts in UTC, Dec 9 – 15. Use the left and right arrow keys to read each amount.\""
        ));
        assert!(html.contains("aria-valuetext=\"Tue, Dec 15, $1.00, Paid · UTC\""), "{html}");
        // The prior week is compared by default; up to four can be.
        assert!(html.contains("<input type=\"checkbox\" data-rc-compare checked"));
        assert!(html.contains("class=\"rc-prior p1\" data-prior-n=\"1\""));
        assert!(html.contains("class=\"rc-prior p2 rc-off\" data-prior-n=\"2\""));
        assert!(html.contains("data-action=\"rc-prior\" data-n=\"4\" aria-pressed=\"false\""));
        assert!(!html.contains("data-n=\"5\""));
        assert!(html.contains("Show as table (40 days)"), "the receipts table stays");
    }

    #[test]
    fn today_so_far_is_a_provisional_now_point_outside_every_paid_total() {
        let today = NaiveDate::from_ymd_opt(2026, 12, 16).unwrap();
        let with = history_template(paid_days(today, 10, dec!(1)), Some(dec!(31.84)), today).render().unwrap();
        assert!(with.contains("data-name=\"Today so far · Dec 16\" data-value=\"$31.84\""), "{with}");
        assert!(with.contains("data-kind=\"now\""));
        assert!(with.contains("Now <span class=\"rc-prov\">· provisional</span>"));
        let without = history_template(paid_days(today, 10, dec!(1)), None, today).render().unwrap();
        assert!(!without.contains("data-kind=\"now\"") && !without.contains("rc-lane"), "hidden when unavailable");
        assert!(!without.contains("provisional"));
        for html in [&with, &without] {
            assert!(html.contains("<strong class=\"rc-total\">$7.00</strong>"), "7D: paid days only");
            assert!(html.contains("<strong class=\"rc-total\">$10.00</strong>"), "30D and All: paid days only");
            assert!(
                !html.contains("rc-total\">$41.84") && !html.contains("rc-total\">$38.84"),
                "today never enters a total"
            );
        }
        // On the running total, Now is the paid total plus today, still provisional.
        assert!(with.contains("data-name=\"Today so far · Dec 16\" data-value=\"$38.84\""), "{with}");
    }

    /// Readings a minute apart on `day` from 09:00, the totals given.
    fn readings_on(day: NaiveDate, totals: &[Decimal]) -> Vec<today_samples::Sample> {
        totals
            .iter()
            .enumerate()
            .map(|(i, total)| today_samples::Sample {
                at: day.and_hms_opt(9, 0, 0).unwrap().and_utc() + chrono::Duration::minutes(i as i64),
                total: *total,
            })
            .collect()
    }

    /// `input` read at `at`, every day back readable.
    fn read_at(input: TodayInput, at: DateTime<Utc>) -> rewards_chart::TodayRead {
        rewards_chart::TodayRead { input, at, unreadable: Vec::new() }
    }

    /// The markup of the view `key`, up to the next view.
    fn view_markup<'a>(html: &'a str, key: &str) -> &'a str {
        let (_, rest) = html.split_once(&format!("data-rc-view=\"{key}\"")).unwrap();
        rest.split("<div class=\"rc-view\"").next().unwrap()
    }

    #[test]
    fn today_comes_first_on_the_switch_and_7d_still_opens() {
        let today = NaiveDate::from_ymd_opt(2026, 12, 16).unwrap();
        let yesterday = today.pred_opt().unwrap();
        let input = TodayInput {
            readings: Readings::Read(readings_on(today, &[dec!(1), dec!(1.25)])),
            prior: vec![(yesterday, readings_on(yesterday, &[dec!(2)]))],
        };
        let read = read_at(input, today.and_hms_opt(9, 2, 0).unwrap().and_utc());
        let html = history_template_read(paid_days(today, 40, dec!(1)), None, today, Some(&read)).render().unwrap();
        assert!(
            html.contains(
                "aria-label=\"Paid period\"><button type=\"button\" data-action=\"rc-range\" data-range=\"today\" \
                 aria-pressed=\"false\">Today</button><button type=\"button\" data-action=\"rc-range\" \
                 data-range=\"7\" aria-pressed=\"true\">7D</button>"
            ),
            "{html}"
        );
        assert!(html.contains("<div class=\"rc-view\" data-rc-view=\"today\" hidden>"), "{html}");
        assert!(html.contains("<div class=\"rc-view\" data-rc-view=\"7\">"), "7D shows first");
        let t = view_markup(&html, "today");
        assert!(!t.contains("data-action=\"rc-mode\"") && !t.contains("data-action=\"rc-style\""), "{t}");
        assert!(t.contains("data-rc-mode=\"today\" data-rc-title=\"Today so far\""), "{t}");
        assert!(t.contains("<strong class=\"rc-total\">$1.25</strong>"), "{t}");
        assert!(t.contains("aria-label=\"Compare with the prior day, Dec 15\""), "{t}");
        assert!(t.contains("Even pace") && t.contains("Now <span class=\"rc-prov\">· provisional</span>"), "{t}");
        assert!(!t.contains("data-rc-now-key"), "Today's Now is a reading, not the KPI figure: {t}");
        assert!(html.contains(&format!(
            "data-samples=\"2/{}/1.25\"",
            (today.and_hms_opt(9, 1, 0).unwrap().and_utc()).timestamp()
        )));
    }

    #[test]
    fn todays_samples_failing_to_read_is_an_error_not_an_empty_chart() {
        let today = NaiveDate::from_ymd_opt(2026, 12, 16).unwrap();
        let input = TodayInput { readings: Readings::Failed, prior: Vec::new() };
        let read = read_at(input, today.and_hms_opt(9, 0, 0).unwrap().and_utc());
        let html = history_template_read(paid_days(today, 40, dec!(1)), None, today, Some(&read)).render().unwrap();
        let t = view_markup(&html, "today");
        assert!(t.contains("Couldn&#39;t read today&#39;s samples."), "{t}");
        assert!(!t.contains("rc-svg") && !t.contains("role=\"slider\""), "{t}");
        assert!(t.contains("data-rc-title=\"Today so far\""), "the heading still names it: {t}");
    }

    /// Before the first reading there is nothing to read by key: Today's
    /// plot is a picture with a label, not a slider.
    #[test]
    fn before_the_first_reading_todays_plot_is_no_slider() {
        let today = NaiveDate::from_ymd_opt(2026, 12, 16).unwrap();
        let input = TodayInput { readings: Readings::Read(Vec::new()), prior: Vec::new() };
        let read = read_at(input, today.and_hms_opt(9, 0, 0).unwrap().and_utc());
        let html = history_template_read(paid_days(today, 40, dec!(1)), None, today, Some(&read)).render().unwrap();
        let t = view_markup(&html, "today");
        assert!(t.contains("role=\"img\" aria-label=\"Accrued today in UTC, Dec 16: no readings yet today.\""), "{t}");
        assert!(!t.contains("role=\"slider\"") && !t.contains("tabindex"), "{t}");
    }

    /// The KPI row (every 30 s) and the history chart name today's readings
    /// alike, so a new reading redraws the chart's Today line.
    #[tokio::test]
    async fn the_kpi_marker_and_the_chart_name_the_same_readings() {
        let (_env, state) = position_reward_state();
        let wallet = "0x0000000000000000000000000000000000000000";
        state.set_wallet_address(Some(wallet.into()));
        state.caches.reward_payouts.put(wallet, payouts_of(dec!(1.5)));
        let root = today_samples::dir_in(state.store.dir());
        let sample = today_samples::Sample { at: Utc::now(), total: dec!(0.75) };
        today_samples::append(&root, Address::ZERO, &sample).await.unwrap();
        let samples = |html: &str, at: &str| {
            let (_, rest) = html.split_once(at).unwrap();
            let (_, rest) = rest.split_once("data-samples=\"").unwrap();
            rest.split('"').next().unwrap().to_string()
        };
        let Html(kpi) = kpis(State(state.clone())).await;
        let Html(history) = history(State(state.clone())).await;
        let marker = samples(&kpi, "data-rc-now");
        assert!(marker.starts_with("1/") && marker.ends_with("/0.75"), "{kpi}");
        assert_eq!(marker, samples(&history, "<div class=\"rc\""), "{history}");
        assert!(history.contains("data-range=\"today\""), "{history}");
        // Without a wallet there is no Today and nothing to compare.
        let (_env, idle) = position_reward_state();
        let Html(kpi) = kpis(State(idle)).await;
        assert!(!kpi.contains("data-samples"), "{kpi}");
    }

    /// A file that can't be read is an error for today (and logged), and
    /// only leaves its own day out of the days back.
    #[tokio::test]
    async fn an_unreadable_day_file_is_an_error_for_today_and_left_out_of_the_days_back() {
        let (_env, state) = position_reward_state();
        state.set_wallet_address(Some("0x0000000000000000000000000000000000000000".into()));
        let root = today_samples::dir_in(state.store.dir());
        let today = Utc::now().date_naive();
        let back = |k: u64| today.checked_sub_days(Days::new(k)).unwrap();
        for (day, total) in [(back(1), dec!(1)), (back(3), dec!(3))] {
            let at = day.and_hms_opt(12, 0, 0).unwrap().and_utc();
            today_samples::append(&root, Address::ZERO, &today_samples::Sample { at, total }).await.unwrap();
        }
        // A folder where day 2's file should be cannot be read.
        let wallet_dir = root.join(format!("{:#x}", Address::ZERO));
        std::fs::create_dir_all(wallet_dir.join(format!("{}.jsonl", back(2)))).unwrap();
        let input = today_read(&state, today, 4).await.unwrap().input;
        assert_eq!(input.readings, Readings::Read(Vec::new()), "no file for today yet: no readings, no error");
        assert_eq!(input.prior.iter().map(|(d, _)| *d).collect::<Vec<_>>(), vec![back(1), back(3)]);
        std::fs::create_dir_all(wallet_dir.join(format!("{today}.jsonl"))).unwrap();
        let input = today_read(&state, today, 0).await.unwrap().input;
        assert_eq!(input.readings, Readings::Failed);
        let (_env, idle) = position_reward_state();
        assert!(today_read(&idle, today, 4).await.is_none(), "no wallet, no Today");
    }

    // ── Today: review round 1 ─────────────────────────────────────────────

    /// A wallet that earns before its first payout gets the Today range
    /// (first on the switch) while 7D, 30D and All say no payouts yet.
    #[test]
    fn a_wallet_before_its_first_payout_has_today_on_the_rewards_page() {
        let today = NaiveDate::from_ymd_opt(2026, 12, 16).unwrap();
        let input = TodayInput { readings: Readings::Read(readings_on(today, &[dec!(0.5)])), prior: Vec::new() };
        let read = read_at(input, today.and_hms_opt(9, 1, 0).unwrap().and_utc());
        let html = history_template_read(Vec::new(), None, today, Some(&read)).render().unwrap();
        assert!(html.contains("data-range=\"today\" aria-pressed=\"false\">Today</button>"), "{html}");
        let t = view_markup(&html, "today");
        assert!(t.contains("<strong class=\"rc-total\">$0.50</strong>") && t.contains("data-kind=\"now\""), "{t}");
        for key in ["7", "30", "all"] {
            assert!(view_markup(&html, key).contains("No payouts yet."), "{key}: {html}");
        }
        assert!(html.contains("<div class=\"rc-view\" data-rc-view=\"7\">"), "7D still opens: {html}");
        // Without a wallet's readings there is nothing to switch between.
        let html = history_template(Vec::new(), None, today).render().unwrap();
        assert!(!html.contains("rc-switch") && html.contains("No payouts yet."), "{html}");
    }

    /// Readings a minute apart on `day` from 00:00, so none follows a gap.
    fn from_midnight(day: NaiveDate, n: i64) -> Vec<today_samples::Sample> {
        (0..n)
            .map(|i| today_samples::Sample {
                at: day.and_hms_opt(0, 0, 0).unwrap().and_utc() + chrono::Duration::minutes(i),
                total: Decimal::from(i),
            })
            .collect()
    }

    /// "No samples" is in the legend when any line drawn has a gap: today's,
    /// or a day back's (shown by app.js while that day is drawn).
    #[test]
    fn no_samples_is_in_the_legend_when_any_drawn_day_has_a_gap() {
        let today = NaiveDate::from_ymd_opt(2026, 12, 16).unwrap();
        let back = |k: i64| today - chrono::Duration::days(k);
        let gappy = |day: NaiveDate| {
            let mut s = from_midnight(day, 10);
            s.push(today_samples::Sample { at: day.and_hms_opt(5, 0, 0).unwrap().and_utc(), total: dec!(20) });
            s
        };
        let markup = |readings: Vec<today_samples::Sample>, prior| {
            // A minute after today's latest reading: it is Now, no stretch since.
            let at = readings.last().unwrap().at + chrono::Duration::minutes(1);
            let read = read_at(TodayInput { readings: Readings::Read(readings), prior }, at);
            let html = history_template_read(paid_days(today, 40, dec!(1)), None, today, Some(&read)).render().unwrap();
            view_markup(&html, "today").to_string()
        };
        let clean = markup(from_midnight(today, 30), vec![(back(1), from_midnight(back(1), 30))]);
        assert!(!clean.contains(">No samples</span>"), "{clean}");
        let t = markup(from_midnight(today, 30), vec![(back(1), gappy(back(1)))]);
        assert!(t.contains("data-rc-gap-priors=\"1\"") && t.contains(">No samples</span>"), "{t}");
        let t =
            markup(from_midnight(today, 30), vec![(back(1), from_midnight(back(1), 30)), (back(2), gappy(back(2)))]);
        assert!(t.contains("data-rc-gap-priors=\"2\"") && t.contains(">No samples</span>"), "{t}");
        let t = markup(gappy(today), vec![(back(1), gappy(back(1)))]);
        assert!(t.contains(">No samples</span>") && !t.contains("data-rc-gap-priors"), "today's own: always: {t}");
    }

    /// A file holding lines but no usable record is unreadable, not a day
    /// without readings; unusable lines beside good ones leave the good ones.
    #[tokio::test]
    async fn a_file_of_only_unusable_lines_is_unreadable_not_empty() {
        let (_env, state) = position_reward_state();
        state.set_wallet_address(Some("0x0000000000000000000000000000000000000000".into()));
        let root = today_samples::dir_in(state.store.dir());
        let wallet_dir = root.join(format!("{:#x}", Address::ZERO));
        let today = NaiveDate::from_ymd_opt(2026, 6, 10).unwrap();
        std::fs::create_dir_all(&wallet_dir).unwrap();
        std::fs::write(wallet_dir.join(format!("{today}.jsonl")), "not a record\n{\"at\":\n").unwrap();
        assert_eq!(today_read(&state, today, 0).await.unwrap().input.readings, Readings::Failed);
        let sample = today_samples::Sample { at: today.and_hms_opt(9, 0, 0).unwrap().and_utc(), total: dec!(1.5) };
        today_samples::append(&root, Address::ZERO, &sample).await.unwrap();
        assert_eq!(today_read(&state, today, 0).await.unwrap().input.readings, Readings::Read(vec![sample]));
    }

    /// A day back whose file can't be read (or holds nothing usable) stays
    /// on the Days back control, unavailable, instead of silently going.
    #[tokio::test]
    async fn a_day_back_that_cant_be_read_shows_as_unavailable() {
        let (_env, state) = position_reward_state();
        let wallet = "0x0000000000000000000000000000000000000000";
        state.set_wallet_address(Some(wallet.into()));
        state.caches.reward_payouts.put(wallet, payouts_of(dec!(1.5)));
        let root = today_samples::dir_in(state.store.dir());
        let wallet_dir = root.join(format!("{:#x}", Address::ZERO));
        let today = Utc::now().date_naive();
        let back = |k: u64| today.checked_sub_days(Days::new(k)).unwrap();
        for (day, total) in [(back(1), dec!(1)), (back(4), dec!(4))] {
            let at = day.and_hms_opt(12, 0, 0).unwrap().and_utc();
            today_samples::append(&root, Address::ZERO, &today_samples::Sample { at, total }).await.unwrap();
        }
        std::fs::create_dir_all(wallet_dir.join(format!("{}.jsonl", back(2)))).unwrap();
        std::fs::write(wallet_dir.join(format!("{}.jsonl", back(3))), "torn\n").unwrap();
        let Html(html) = history(State(state)).await;
        let t = view_markup(&html, "today");
        let button = |n: usize| {
            let (_, rest) = t.split_once(&format!("data-action=\"rc-prior\" data-n=\"{n}\"")).unwrap();
            rest.split("</button>").next().unwrap().to_string()
        };
        for n in [2, 3] {
            let b = button(n);
            assert!(b.contains(" disabled") && b.contains(" data-unreadable"), "{n}: {b}");
            let day = back(n as u64).format("%b %-d");
            assert!(b.contains(&format!("title=\"Couldn&#39;t read {day}&#39;s samples\"")), "{n}: {b}");
            assert!(t.contains(&format!(">{day} · couldn&#39;t read</span>")), "{n}: {t}");
        }
        for n in [1, 4] {
            assert!(!button(n).contains("disabled"), "{n}: {t}");
        }
    }

    /// The last reading of a sampler that stopped is named so in the
    /// legend (not Now, not provisional), and the chart names its state the
    /// way the KPI row does.
    #[test]
    fn a_stale_reading_is_the_last_reading_in_the_legend() {
        let today = NaiveDate::from_ymd_opt(2026, 12, 16).unwrap();
        let input =
            TodayInput { readings: Readings::Read(readings_on(today, &[dec!(1), dec!(1.5)])), prior: Vec::new() };
        let at = today.and_hms_opt(11, 0, 0).unwrap().and_utc();
        let read = rewards_chart::TodayRead { input, at, unreadable: Vec::new() };
        let html = history_template_read(paid_days(today, 40, dec!(1)), None, today, Some(&read)).render().unwrap();
        let t = view_markup(&html, "today");
        assert!(t.contains("<i class=\"rc-pin\"></i>Last reading 09:01</span>"), "{t}");
        assert!(!t.contains("rc-prov"), "{t}");
        assert!(html.contains(&format!("data-samples=\"{}\"", read.key(today))), "{html}");
        assert!(read.key(today).ends_with("~11:00"), "{}", read.key(today));
    }

    /// Today's file is logged once when it starts failing and once when it
    /// reads again; each day back that can't be read, once.
    #[test]
    fn sample_read_errors_are_logged_once_a_state_and_each_day_back_once() {
        let mut log = ReadLog::default();
        let today = NaiveDate::from_ymd_opt(2026, 12, 16).unwrap();
        let back = |day: NaiveDate, k: u64| day.checked_sub_days(Days::new(k)).unwrap();
        assert_eq!(log.today(None), None, "readable from the start: nothing to say");
        assert!(matches!(log.today(Some("denied")), Some(LogLine::Warn(m)) if m.contains("denied")));
        assert_eq!(log.today(Some("denied")), None, "still failing: said once");
        assert!(matches!(log.today(None), Some(LogLine::Info(_))));
        assert_eq!(log.today(None), None);
        assert!(matches!(log.today(Some("again")), Some(LogLine::Warn(_))), "failing again is news");
        let day = back(today, 2);
        assert!(matches!(log.day_back(today, day, "denied"), Some(LogLine::Warn(m)) if m.contains(&day.to_string())));
        assert_eq!(log.day_back(today, day, "denied"), None, "once a day");
        assert!(log.day_back(today, back(today, 3), "denied").is_some());
        // Days out of the window are forgotten: what is kept stays bounded.
        let later = today + chrono::Duration::days(30);
        for k in 1..=4 {
            assert!(log.day_back(later, back(later, k), "denied").is_some());
        }
        assert_eq!(log.days.len(), 4, "{:?}", log.days);
        assert!(log.days.iter().all(|d| *d >= back(later, 4)), "{:?}", log.days);
    }

    // ── Today: review round 2 ─────────────────────────────────────────────

    /// A file whose records are all of another UTC day (dropped) holds
    /// nothing usable: unreadable, for today and for a day back.
    #[tokio::test]
    async fn a_file_of_only_another_days_records_is_unreadable() {
        let (_env, state) = position_reward_state();
        state.set_wallet_address(Some("0x0000000000000000000000000000000000000000".into()));
        let wallet_dir = today_samples::dir_in(state.store.dir()).join(format!("{:#x}", Address::ZERO));
        std::fs::create_dir_all(&wallet_dir).unwrap();
        let today = NaiveDate::from_ymd_opt(2026, 6, 10).unwrap();
        let yesterday = today.pred_opt().unwrap();
        let record = |at: &str| format!("{{\"at\":\"{at}\",\"total\":\"1\"}}\n");
        std::fs::write(wallet_dir.join(format!("{today}.jsonl")), record("2026-06-09T12:00:00Z")).unwrap();
        std::fs::write(wallet_dir.join(format!("{yesterday}.jsonl")), record("2026-06-08T12:00:00Z")).unwrap();
        let read = today_read(&state, today, 1).await.unwrap();
        assert_eq!(read.input.readings, Readings::Failed);
        assert!(read.input.prior.is_empty() && read.unreadable == vec![yesterday], "{read:?}");
    }

    /// The Today markup with days back `prior` (readable) and `unreadable`.
    fn days_back_markup(prior: Vec<NaiveDate>, unreadable: Vec<NaiveDate>) -> String {
        let today = NaiveDate::from_ymd_opt(2026, 12, 16).unwrap();
        let prior = prior.into_iter().map(|d| (d, readings_on(d, &[dec!(2)]))).collect();
        let input = TodayInput { readings: Readings::Read(readings_on(today, &[dec!(1)])), prior };
        let read = rewards_chart::TodayRead { input, at: today.and_hms_opt(9, 1, 0).unwrap().and_utc(), unreadable };
        let html = history_template_read(paid_days(today, 40, dec!(1)), None, today, Some(&read)).render().unwrap();
        view_markup(&html, "today").to_string()
    }

    /// Day 1 back unreadable: Days back starts on the nearest day that can
    /// be read; with none, the compare box is off and says why.
    #[test]
    fn days_back_start_on_the_nearest_day_that_can_be_read() {
        let today = NaiveDate::from_ymd_opt(2026, 12, 16).unwrap();
        let back = |k: u64| today.checked_sub_days(Days::new(k)).unwrap();
        let button = |t: &str, n: usize| {
            let (_, rest) = t.split_once(&format!("data-action=\"rc-prior\" data-n=\"{n}\"")).unwrap();
            rest.split("</button>").next().unwrap().to_string()
        };
        let compare = |t: &str| {
            let (before, rest) = t.split_once("<input type=\"checkbox\" data-rc-compare").unwrap();
            let label = before.rsplit("<label").next().unwrap().to_string();
            (label, rest.split('>').next().unwrap().to_string())
        };
        let t = days_back_markup(vec![back(2), back(3)], vec![back(1)]);
        assert!(button(&t, 1).contains("aria-pressed=\"false\"") && button(&t, 1).contains(" disabled"), "{t}");
        assert!(button(&t, 2).contains("aria-pressed=\"true\"") && !button(&t, 2).contains("disabled"), "{t}");
        let (_, input) = compare(&t);
        assert!(input.contains(" checked") && !input.contains("disabled"), "{input}");
        // Only yesterday's file, unreadable: no control, the box off.
        let t = days_back_markup(Vec::new(), vec![back(1)]);
        assert!(!t.contains("data-action=\"rc-prior\""), "{t}");
        let (label, input) = compare(&t);
        assert!(input.contains(" disabled") && !input.contains("checked"), "{input}");
        assert!(label.contains("title=\"Couldn&#39;t read Dec 15&#39;s samples\""), "{label}");
        // No day back readable at all.
        let t = days_back_markup(Vec::new(), vec![back(1), back(2)]);
        let (label, input) = compare(&t);
        assert!(input.contains(" disabled") && !input.contains("checked"), "{input}");
        assert!(label.contains("title=\"Couldn&#39;t read any day back&#39;s samples\""), "{label}");
        assert!(button(&t, 1).contains(" disabled") && button(&t, 2).contains(" disabled"), "{t}");
    }

    /// Payouts of `amount` paid on each of `days` (for the day before each).
    fn payouts_paid_on(days: &[NaiveDate], amount: Decimal) -> Vec<portfolio::Activity> {
        days.iter()
            .map(|day| {
                serde_json::from_value(serde_json::json!({
                    "timestamp": day.and_hms_opt(0, 0, 10).unwrap().and_utc().timestamp(),
                    "type": "REWARD",
                    "usdc_size": amount,
                }))
                .unwrap()
            })
            .collect()
    }

    /// Every window of the KPI row ends on the day the request read, once.
    #[tokio::test]
    async fn the_kpi_row_counts_its_windows_from_the_one_day_it_read() {
        let (_env, state) = position_reward_state();
        let wallet = "0x0000000000000000000000000000000000000000";
        state.set_wallet_address(Some(wallet.into()));
        let day = NaiveDate::from_ymd_opt(2026, 6, 10).unwrap();
        state.caches.reward_payouts.put(wallet, payouts_paid_on(&[day, day - chrono::Duration::days(3)], dec!(2)));
        let html = kpis_on(&state, day).await;
        let tile = |label: &str| {
            let (_, rest) = html.split_once(&format!("<div class=\"k\">{label}</div>")).unwrap();
            rest.split("</div>").next().unwrap().rsplit('>').next().unwrap().to_string()
        };
        assert_eq!(tile("Yesterday"), "$2.00", "{html}");
        assert_eq!(tile("Last 7 days"), "$4.00", "{html}");
        assert!(html.contains(&format!("data-day=\"{day}\"")), "{html}");
    }

    /// The KPI row and the history chart name the same paid state, so a
    /// payout landing (with today's figure unchanged) redraws the chart.
    #[tokio::test]
    async fn the_kpi_marker_and_the_chart_name_the_same_paid_state() {
        let (_env, state) = position_reward_state();
        let wallet = "0x0000000000000000000000000000000000000000";
        state.set_wallet_address(Some(wallet.into()));
        state.caches.reward_payouts.put(wallet, payouts_of(dec!(1.5)));
        let paid = |html: &str, at: &str| {
            let (_, rest) = html.split_once(at).unwrap();
            let (_, rest) = rest.split_once("data-paid=\"").unwrap();
            rest.split('"').next().unwrap().to_string()
        };
        let Html(kpi) = kpis(State(state.clone())).await;
        let Html(history) = history(State(state.clone())).await;
        let marker = paid(&kpi, "data-rc-now");
        assert!(!marker.is_empty(), "{kpi}");
        assert_eq!(marker, paid(&history, "<div class=\"rc\""), "{history}");
    }

    /// Today's entries paying `amount` in all, cached for today (and tomorrow,
    /// for a test that crosses midnight UTC).
    fn cache_today(state: &WebState, amount: &str) {
        let entries = Arc::new(vec![entry(1, &[amount])]);
        let today = Utc::now().date_naive();
        for day in [today, today.succ_opt().unwrap()] {
            state.caches.reward_markets.put(&day.to_string(), Arc::clone(&entries));
        }
    }

    /// The KPI row refreshes every 30 s: it carries today's figure for the
    /// chart's Now point, so the point never outlives the figure.
    #[tokio::test]
    async fn the_kpi_refresh_carries_todays_figure_for_the_now_point() {
        let (_env, state) = position_reward_state();
        cache_today(&state, "3.519");
        let Html(html) = kpis(State(state.clone())).await;
        let today = Utc::now().date_naive();
        let marker = html.split("data-rc-now").nth(1).unwrap_or_default();
        assert!(
            marker.contains(&format!("data-day=\"{today}\""))
                || marker.contains(&format!("data-day=\"{}\"", today.succ_opt().unwrap())),
            "{html}"
        );
        assert!(marker.contains("data-amount=\"3.519\"") && marker.contains("data-value=\"$3.52\""), "{html}");
        // No figure (Polymarket didn't answer, or the engine isn't running): the point goes.
        let (_env, idle) = position_reward_state();
        let Html(html) = kpis(State(idle)).await;
        let marker = html.split("data-rc-now").nth(1).unwrap_or_default();
        assert!(!html.is_empty() && html.contains("data-rc-now") && !marker.contains("data-amount"), "{html}");
    }

    /// The Overview card shows today so far as a Now point too, and keeps the
    /// short form ("$1.2k") for figures of $1,000 or more.
    #[tokio::test]
    async fn the_overview_card_has_a_now_point_and_short_large_figures() {
        let (_env, state) = position_reward_state();
        let wallet = "0x0000000000000000000000000000000000000000";
        state.set_wallet_address(Some(wallet.into()));
        state.caches.reward_payouts.put(wallet, payouts_of(dec!(1234.5)));
        cache_today(&state, "2.25");
        let response =
            super::super::dashboard::overview_rewards(State(state.clone()), axum::extract::Query(Default::default()))
                .await;
        let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let html = String::from_utf8(body.to_vec()).unwrap();
        assert!(html.contains("data-kind=\"now\"") && html.contains("data-value=\"$2.25\""), "{html}");
        assert!(html.contains("<span class=\"k\">Yesterday</span><span class=\"v\">$1.2k</span>"), "{html}");
        assert!(!html.contains(">$1,234.50</span>"), "the short form on the card: {html}");
    }

    #[test]
    fn share_is_rounded_to_two_decimals() {
        let share = |pct: Decimal| {
            let mut e = entry(1, &["0.10"]);
            e.earning_percentage = pct;
            build_table(&[e], &[], &HashMap::new()).remove(0).share
        };
        assert_eq!(share(dec!(4.129)), "4.13%", "not truncated to 4.12%");
        assert_eq!(share(dec!(4.125)), "4.13%", "half away from zero");
        assert_eq!(share(dec!(4.124)), "4.12%");
        assert_eq!(share(dec!(1.5)), "1.50%");
        assert_eq!(share(dec!(0)), "0.00%");
        assert_eq!(share(dec!(100)), "100.00%");
    }

    fn position_reward_state() -> (crate::engine::test_support::Env, WebState) {
        let env = crate::engine::test_support::env(vec![config("a", 1, false)]);
        let store = crate::creds::CredentialStore::open(env.dir.join("data")).unwrap();
        let state = WebState::new(Arc::new(store), Arc::clone(&env.state));
        (env, state)
    }

    async fn position_reward_html(state: &WebState, entry: UserRewardsEarningResponse) -> String {
        let cid = entry.condition_id.to_string();
        let entries = Arc::new(vec![entry]);
        let today = Utc::now().date_naive();
        // The handlers can run on either side of midnight UTC.
        for day in [today, today.succ_opt().unwrap()] {
            state.caches.reward_markets.put(&day.to_string(), Arc::clone(&entries));
        }
        let session = Session::new(None, Arc::new(state.sessions.clone()), None);
        // Keep the current-thread test from yielding to the Gamma cache refresh.
        tokio::task::unconstrained(async {
            let response = super::super::markets::render_position(state, &session, &cid, "", None, None).await;
            let body = axum::body::to_bytes(response.into_body(), 8192).await.unwrap();
            String::from_utf8(body.to_vec()).unwrap()
        })
        .await
    }

    #[tokio::test]
    async fn market_share_matches_rewards_table() {
        let (_env, state) = position_reward_state();
        let cases = [
            (dec!(4.129), "4.13%"),
            (dec!(4.125), "4.13%"),
            (dec!(4.124), "4.12%"),
            (dec!(0), "0.00%"),
            (dec!(-4.125), "-4.13%"),
        ];
        for (pct, expected) in cases {
            let mut earning = entry(1, &["1.239"]);
            earning.earning_percentage = pct;
            let panel = position_reward_html(&state, earning).await;
            let Html(rewards) = table(State(state.clone())).await;
            assert!(rewards.contains(&format!("<b>{expected}</b>")), "{pct}: {rewards}");
            let text = format!("Your share of today's rewards</span><span class=\"v\">{expected}</span>");
            assert!(panel.contains(&text), "{pct}: expected {expected} in the position panel");
        }
    }

    #[tokio::test]
    async fn market_earned_today_rounds_to_cents() {
        let (_env, state) = position_reward_state();
        for (parts, expected) in [
            (&["1.237", "0.002"][..], "$1.24"),
            (&["1.235"][..], "$1.24"),
            (&["999.995"][..], "$1000.00"),
            (&[][..], "$0.00"),
            (&["-1.235"][..], "$-1.24"),
        ] {
            let panel = position_reward_html(&state, entry(1, parts)).await;
            let text = format!("Earned today</span><span class=\"v\">{expected}</span>");
            assert!(panel.contains(&text), "{parts:?}: expected {expected} in the position panel");
        }
    }

    #[tokio::test]
    async fn overview_rewards_today_rounds_to_cents() {
        let (_env, state) = position_reward_state();
        for (amount, expected) in [("1.239", "$1.24"), ("1.235", "$1.24"), ("0", "$0.00"), ("999.995", "$1000.00")] {
            let entries = Arc::new(vec![entry(1, &[amount])]);
            let today = Utc::now().date_naive();
            // The handler can run on either side of midnight UTC.
            for day in [today, today.succ_opt().unwrap()] {
                state.caches.reward_markets.put(&day.to_string(), Arc::clone(&entries));
            }
            let Html(html) = super::super::dashboard::overview_kpis(State(state.clone())).await;
            // Line endings differ by checkout (CRLF on Windows): compare with whitespace collapsed.
            let html = html.split_whitespace().collect::<Vec<_>>().join(" ");
            let tile = format!("Rewards today</div> <div class=\"v pos\">{expected}</div>");
            assert!(html.contains(&tile), "{amount}: expected {expected} for rewards today: {html}");
        }
    }

    #[tokio::test]
    async fn overview_rewards_yesterday_rounds_to_cents() {
        let (_env, state) = position_reward_state();
        let wallet = "0x0000000000000000000000000000000000000000";
        state.set_wallet_address(Some(wallet.into()));
        super::super::shell::seed_balance(&state, wallet, Decimal::ZERO);
        state.caches.value.put(wallet, Decimal::ZERO);
        for (amount, expected) in
            [(dec!(1.239), "$1.24"), (dec!(1.235), "$1.24"), (dec!(0), "$0.00"), (dec!(999.995), "$1000.00")]
        {
            let today = Utc::now().date_naive();
            // Payouts are dated the day after they were earned. Cover UTC rollover.
            let payouts = [today, today.succ_opt().unwrap()]
                .into_iter()
                .map(|day| {
                    serde_json::from_value(serde_json::json!({
                        "timestamp": day.and_hms_opt(0, 0, 0).unwrap().and_utc().timestamp(),
                        "type": "REWARD",
                        "usdc_size": amount,
                    }))
                    .unwrap()
                })
                .collect();
            state.caches.reward_payouts.put(wallet, payouts);
            let Html(html) = super::super::dashboard::overview_kpis(State(state.clone())).await;
            assert!(
                html.contains(&format!("yesterday: {expected} ·")),
                "{amount}: expected {expected} for yesterday: {html}"
            );
        }
    }

    #[test]
    fn status_matches_the_markets_page_words() {
        // Same leg states the Markets table shows, summarised per market.
        // Farmed markets Polymarket hasn't listed yet: rows carry the config labels.
        let entries: Vec<UserRewardsEarningResponse> = Vec::new();
        let mut expired = config("c", 3, false);
        expired.expires_at = chrono::Utc::now() - chrono::Duration::hours(1);
        let configs = vec![config("a", 1, false), config("b", 2, false), expired];
        let mut status = HashMap::new();
        status.insert("a".to_string(), OrderStatus::Placing { price: dec!(0.5) });
        status.insert("b".to_string(), OrderStatus::Idle);
        let rows = build_table(&entries, &configs, &status);
        let by_cid = |cid: u8| {
            rows.iter().find(|r| r.label == format!("Farmed {}", ["a", "b", "c"][cid as usize - 1])).map(|r| r.status)
        };
        assert_eq!(by_cid(1), Some("placing"), "an order being placed is not just \"waiting\"");
        assert_eq!(by_cid(2), Some("waiting"));
        assert_eq!(by_cid(3), Some("expired"));
    }

    /// A paused market says "paused" (no order) only once every cancel is
    /// confirmed; until then an order may still rest, as Farms says "Pausing".
    #[test]
    fn paused_market_with_an_order_still_up_is_pausing() {
        let entries: Vec<UserRewardsEarningResponse> = Vec::new();
        let cases = [
            (Some(OrderStatus::Cancelling { order_id: "o".into(), since: std::time::Instant::now() }), "pausing"),
            (Some(OrderStatus::Live { order_id: "o".into(), price: dec!(0.5) }), "pausing"),
            (Some(OrderStatus::Placing { price: dec!(0.5) }), "pausing"),
            (Some(OrderStatus::Idle), "paused"),
            (None, "paused"),
        ];
        for (leg_b, expected) in cases {
            let configs = vec![config("a", 1, true), config("b", 1, true)];
            let mut status = HashMap::new();
            status.insert("a".to_string(), OrderStatus::Idle);
            if let Some(st) = leg_b.clone() {
                status.insert("b".to_string(), st);
            }
            let rows = build_table(&entries, &configs, &status);
            assert_eq!(rows.iter().map(|r| r.status).collect::<Vec<_>>(), vec![expected], "{leg_b:?}");
        }
    }

    /// No status that promises no order (paused, waiting, expired) while any
    /// leg, paused or not, may still have one on the book.
    #[test]
    fn a_partly_paused_market_with_a_cancel_unconfirmed_does_not_promise_no_order() {
        let cancelling = || OrderStatus::Cancelling { order_id: "o".into(), since: std::time::Instant::now() };
        let live = || OrderStatus::Live { order_id: "o".into(), price: dec!(0.5) };
        let mut expired = config("b", 1, false);
        expired.expires_at = chrono::Utc::now() - chrono::Duration::hours(1);
        let cases = [
            (config("b", 1, false), cancelling(), "pausing"),
            (config("b", 1, false), live(), "pausing"),
            (expired.clone(), cancelling(), "pausing"),
            (expired, live(), "pausing"),
            (config("b", 1, false), OrderStatus::Idle, "waiting"),
        ];
        for (other, paused_leg, expected) in cases {
            let configs = vec![config("a", 1, true), other];
            let mut status = HashMap::new();
            status.insert("a".to_string(), paused_leg.clone());
            status.insert("b".to_string(), OrderStatus::Idle);
            let rows = build_table(&[], &configs, &status);
            assert_eq!(rows.iter().map(|r| r.status).collect::<Vec<_>>(), vec![expected], "{paused_leg:?}");
        }
    }

    /// Same word as Farms (#334): past expiry says "expired", paused or not.
    /// A paused one also carries a "paused" tag, since Renew leaves it paused.
    #[test]
    fn expired_wins_over_paused_when_every_leg_is_past_expiry() {
        let past = chrono::Utc::now() - chrono::Duration::hours(1);
        let leg = |id: &str, paused: bool, expired: bool| {
            let mut c = config(id, 1, paused);
            if expired {
                c.expires_at = past;
            }
            c
        };
        // (leg a, leg b, order on b, expected status, expected paused tag)
        let cases = [
            (leg("a", true, true), leg("b", true, true), None, "expired", true),
            (leg("a", true, true), leg("b", true, true), Some(OrderStatus::Idle), "expired", true),
            (leg("a", true, true), leg("b", false, true), None, "expired", false),
            (leg("a", false, true), leg("b", false, true), None, "expired", false),
            (leg("a", true, false), leg("b", true, false), None, "paused", false),
            (leg("a", true, false), leg("b", true, true), None, "paused", false),
            (leg("a", true, true), leg("b", false, false), None, "waiting", false),
            (
                leg("a", true, true),
                leg("b", true, true),
                Some(OrderStatus::Cancelling { order_id: "o".into(), since: std::time::Instant::now() }),
                "pausing",
                false,
            ),
            (
                leg("a", true, true),
                leg("b", true, true),
                Some(OrderStatus::Live { order_id: "o".into(), price: dec!(0.5) }),
                "pausing",
                false,
            ),
        ];
        for (a, b, order_b, expected, tag) in cases {
            let label =
                format!("{:?} {:?} {order_b:?}", (a.paused, a.expires_at <= past), (b.paused, b.expires_at <= past));
            let mut status = HashMap::new();
            if let Some(st) = order_b {
                status.insert("b".to_string(), st);
            }
            let rows = build_table(&[], &[a, b], &status);
            assert_eq!(
                rows.iter().map(|r| (r.status, r.paused_too)).collect::<Vec<_>>(),
                vec![(expected, tag)],
                "{label}"
            );
        }
    }

    #[test]
    fn expired_and_paused_market_shows_the_paused_tag_like_farms() {
        let mut leg = config("a", 1, true);
        leg.expires_at = chrono::Utc::now() - chrono::Duration::hours(1);
        let mut row = build_table(&[], &[leg], &HashMap::new()).remove(0);
        let render = |row: RewardRow| {
            RewardsTableTemplate { engine_running: true, rows: vec![row], today_total: String::new(), error: None }
                .render()
                .unwrap()
        };
        let html = render(row.clone());
        assert!(html.contains("Expired</span>"), "{html}");
        assert!(
            html.contains(
                "<span class=\"tag\" title=\"Paused: it stays paused after Renew until you Resume\">paused</span>"
            ),
            "{html}"
        );
        row.paused_too = false;
        assert!(!render(row).contains(">paused</span>"));
    }

    #[test]
    fn pausing_pill_does_not_promise_no_order() {
        let mut row = build_table(&[], &[config("a", 1, true)], &HashMap::new()).remove(0);
        row.status = "pausing";
        let html =
            RewardsTableTemplate { engine_running: true, rows: vec![row], today_total: String::new(), error: None }
                .render()
                .unwrap();
        assert!(
            html.contains("<span class=\"pill busy\" title=\"Paused: cancelling the order, waiting for Polymarket to confirm the cancel\">Pausing</span>"),
            "{html}"
        );
        assert!(!html.contains("no order"), "{html}");
    }

    /// Payouts of `amount` landing today and tomorrow, so "yesterday" has one
    /// whichever side of midnight UTC the test runs.
    fn payouts_of(amount: Decimal) -> Vec<portfolio::Activity> {
        let today = Utc::now().date_naive();
        [today, today.succ_opt().unwrap()]
            .into_iter()
            .map(|day| {
                serde_json::from_value(serde_json::json!({
                    "timestamp": day.and_hms_opt(0, 0, 0).unwrap().and_utc().timestamp(),
                    "type": "REWARD",
                    "usdc_size": amount,
                }))
                .unwrap()
            })
            .collect()
    }

    /// Payouts read long ago (past 4 TTLs, as after hours away) may predate
    /// yesterday's: the tile shows none until a new read lands, and none (not
    /// $0, not the old amount) when that read fails.
    #[tokio::test]
    async fn yesterdays_payout_too_old_to_show_is_not_shown() {
        let ttl = Duration::from_secs(10);
        let long_ago = || std::time::Instant::now().checked_sub(ttl * 5).unwrap();
        let cache = Arc::new(TtlCache::new(ttl));
        let wallet = "0xabc";
        cache.put_at(wallet, payouts_of(dec!(1.25)), long_ago());
        let fresh = payouts_of(dec!(3.5));
        assert_eq!(yesterday_payout(&cache, wallet, move || async move { Ok(fresh) }), Capped::Pending);
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
        let not_asked = || async { Err(eyre::eyre!("not asked: fresh")) };
        assert_eq!(yesterday_payout(&cache, wallet, not_asked), Capped::Value(dec!(3.5)));
        cache.put_at(wallet, payouts_of(dec!(1.25)), long_ago());
        let failing = || async { Err(eyre::eyre!("Polymarket is down")) };
        assert_eq!(yesterday_payout(&cache, wallet, failing), Capped::Pending);
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
        let failing = || async { Err(eyre::eyre!("Polymarket is down")) };
        assert_eq!(yesterday_payout(&cache, wallet, failing), Capped::Unavailable, "a failed read is not $0");
    }

    // ── Payout calendar ──────────────────────────────────────────────────────

    fn calendar_markup(days: Vec<DailyPayout>, today: NaiveDate, month: Option<&str>) -> String {
        let asked = month.map(|m| Month::parse(m).unwrap());
        calendar_template(Ok(days), today, asked).render().unwrap()
    }

    /// The opening tag of the calendar tile for `date`.
    fn cal_tile<'a>(html: &'a str, date: &str) -> &'a str {
        html.split("<button type=\"button\" class=\"cal-t")
            .skip(1)
            .map(|t| t.split('>').next().unwrap())
            .find(|t| t.contains(&format!("data-date=\"{date}\"")))
            .unwrap_or_else(|| panic!("no tile {date}"))
    }

    /// 60 days (from Oct 18) paying $28.80, but Dec 7 less and Dec 14 the most.
    fn calendar_days(today: NaiveDate) -> Vec<DailyPayout> {
        let mut days = paid_days(today, 60, dec!(28.8));
        for (day, amount) in [(14, dec!(32.58)), (7, dec!(26.33))] {
            let d = NaiveDate::from_ymd_opt(2026, 12, day).unwrap();
            days.iter_mut().filter(|p| p.earned_day == d).for_each(|p| p.amount = amount);
        }
        days
    }

    #[test]
    fn the_calendar_names_each_day_selects_the_best_and_steps_back_but_not_past_the_latest() {
        let today = NaiveDate::from_ymd_opt(2026, 12, 17).unwrap();
        let html = calendar_markup(calendar_days(today), today, None);
        let best = cal_tile(&html, "2026-12-14");
        assert!(best.contains("aria-label=\"Mon Dec 14, $32.58 paid\""), "{best}");
        assert!(best.contains("aria-pressed=\"true\" tabindex=\"0\""), "the best day is selected: {best}");
        assert_eq!(html.matches("aria-pressed=\"true\"").count(), 1);
        assert!(cal_tile(&html, "2026-12-07").contains("aria-pressed=\"false\" tabindex=\"-1\""));
        assert!(html.contains("data-action=\"cal-day\""));
        assert!(
            html.contains("<div class=\"cal\" data-cal-month=\"2026-12\" data-cal-paid=\"2026-12-16/60/"),
            "{html}"
        );
        assert!(html.contains("\" data-cal-latest style=\"--cal-rows: 5\">"), "{html}");
        // › is off on the latest page, which needs no way back to itself; ‹ names the month it opens.
        assert!(html.contains("data-cal-step=\"next\" aria-label=\"Next month\" disabled>"), "{html}");
        assert!(html.contains(
            "data-cal-step=\"prev\" aria-label=\"Previous month, November 2026\" title=\"November 2026\" hx-get=\"/rewards/calendar?month=2026-11\" hx-target=\"#rewards-calendar\" hx-swap=\"innerHTML\">"
        ), "{html}");
        assert!(!html.contains("data-cal-step=\"latest\""));
        assert!(html.contains("<span class=\"meta\">December 2026</span>"));
        assert!(html.contains("Paid so far · Dec 1 – 16 · UTC"));
        assert!(html.contains(">Best day · Dec 14<") && html.contains(">$32.58<"));
        // Monday's column, lens and line show; the other weekdays' are hidden.
        assert!(html.contains("<div class=\"cal-h on\" data-wd=\"0\""));
        assert_eq!(html.matches("class=\"cal-h on\"").count(), 1);
        assert!(html.contains("<div class=\"cal-rows\" data-cal-lens=\"0\">"));
        assert!(html.contains("<div class=\"cal-rows\" data-cal-lens=\"1\" hidden>"));
        assert!(html.contains("data-cal-lens=\"0\">Last 5 Mondays · avg. $29.06</span>"), "{html}");
        assert!(html.contains("<div class=\"cal-lr on\" data-cal-row=\"2026-12-14\">"));
        assert!(html.contains("data-cal-row=\"2026-11-16\"><span>Nov 16</span>"), "the lens reaches back: {html}");
        assert!(html.contains("<b data-cal-pick=\"head\">Mon, Dec 14</b>"));
        assert!(html.contains("<em data-cal-pick=\"vs\">+$3.70 vs daily avg.</em>"), "{html}");
        // The legend has real figures.
        assert!(html.contains("<span class=\"v\">$26.33</span>") && html.contains("<span class=\"v\">$32.58</span>"));
        assert!(html.contains("style=\"--cal-chars: 6; --cal-short: 6\">"), "under $1,000 nothing shortens");
    }

    /// The grid's cells in order: "h" a weekday, "_" a blank, "1" a tile, "-1" before the first payout, "+1" to come.
    fn cal_cells(html: &str) -> Vec<String> {
        let grid = html.split("<div class=\"cal-grid\"").nth(1).unwrap().split("<p id=\"cal-keys\"").next().unwrap();
        let day = |cell: &str| cell.split_once('>').unwrap().1.split('<').next().unwrap().to_string();
        grid.split("class=\"cal-")
            .skip(1)
            .filter_map(|cell| match cell.split(['"', ' ']).next().unwrap() {
                "h" => Some("h".into()),
                "blank" => Some("_".into()),
                "d" => Some(day(cell)),
                "off" if cell.starts_with("off\" title=\"Before the first payout\" aria-hidden=\"true\">") => {
                    Some(format!("-{}", day(cell)))
                }
                "off" if cell.starts_with("off to-come\" title=\"Not paid yet\" aria-hidden=\"true\">") => {
                    Some(format!("+{}", day(cell)))
                }
                "off" => panic!("a day off without its reason: {cell}"),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn the_calendar_draws_the_whole_month_and_marks_the_days_outside_the_payouts() {
        let today = NaiveDate::from_ymd_opt(2026, 12, 17).unwrap();
        let days = |sign: &'static str, from: u32, to: u32| (from..=to).map(move |n| format!("{sign}{n}"));
        let week = || std::iter::repeat_n("h".to_string(), 7);
        let blanks = |n: usize| std::iter::repeat_n("_".to_string(), n);
        // Dec 1 is a Tuesday; the 16th is the latest day paid.
        let html = calendar_markup(calendar_days(today), today, None);
        let cells: Vec<String> = week().chain(blanks(1)).chain(days("", 1, 16)).chain(days("+", 17, 31)).collect();
        assert_eq!(cal_cells(&html), cells);
        assert!(html.contains("<div class=\"cal-grid\" data-weeks=\"5\""), "{html}");
        // Oct 1 is a Thursday; the first payout is the 18th's.
        let html = calendar_markup(calendar_days(today), today, Some("2026-10"));
        let cells: Vec<String> = week().chain(blanks(3)).chain(days("-", 1, 17)).chain(days("", 18, 31)).collect();
        assert_eq!(cal_cells(&html), cells);
        // Nov 1 is a Sunday: six weeks.
        let html = calendar_markup(calendar_days(today), today, Some("2026-11"));
        let cells: Vec<String> = week().chain(blanks(6)).chain(days("", 1, 30)).collect();
        assert_eq!(cal_cells(&html), cells);
        assert!(html.contains("<div class=\"cal-grid\" data-weeks=\"6\""), "{html}");
    }

    #[test]
    fn the_calendar_of_the_last_30_days_has_no_arrows_and_names_the_months() {
        let today = NaiveDate::from_ymd_opt(2026, 12, 17).unwrap();
        let html = last_30_template(Ok(calendar_days(today)), today).render().unwrap();
        assert!(
            html.contains(
                "<div class=\"cal\" data-cal-last=\"30\" data-cal-day=\"2026-12-17\" data-cal-paid=\"2026-12-16/60/"
            ),
            "app.js redraws it on a new day: {html}"
        );
        assert!(html.contains("\" data-cal-latest style=\"--cal-rows: 5\">"), "a payout redraws it: {html}");
        assert!(!html.contains("cal-nav") && !html.contains("data-cal-step") && !html.contains("data-cal-month"));
        assert!(html.contains("Last 30 days · Nov 17 – Dec 16 · UTC"), "{html}");
        assert!(
            !calendar_markup(calendar_days(today), today, None).contains("data-cal-day"),
            "a month waits for payouts"
        );
        // 28 x $28.80 + $32.58 + $26.33.
        assert!(html.contains("<strong class=\"cal-total\">$865.31</strong>"), "{html}");
        // Nov 17 is a Tuesday.
        let cells: Vec<String> = std::iter::repeat_n("h".to_string(), 7)
            .chain(["_".into(), "Nov 17".into()])
            .chain((18..=30).map(|n| n.to_string()))
            .chain(["Dec 1".into()])
            .chain((2..=16).map(|n| n.to_string()))
            .collect();
        assert_eq!(cal_cells(&html), cells);
        assert!(cal_tile(&html, "2026-12-14").contains("aria-pressed=\"true\""), "the best day is selected");
        // Its total is the one the chart says for its 30D.
        let yesterday = today.pred_opt().unwrap();
        let chart = rewards_chart::chart(&calendar_days(today), yesterday, rewards_chart::Surface::Rewards, None);
        assert_eq!(chart.views.iter().find(|v| v.key == "30").unwrap().total, "$865.31");
    }

    /// The switch is the same on a month and on the last 30 days: app.js marks the one shown.
    #[test]
    fn the_calendar_switches_between_months_and_the_last_30_days() {
        let today = NaiveDate::from_ymd_opt(2026, 12, 17).unwrap();
        let switch = "<span class=\"seg cal-view\" role=\"group\" aria-label=\"Calendar period\" hx-target=\"#rewards-calendar\" hx-swap=\"innerHTML\"><button type=\"button\" id=\"cal-view-month\" data-cal-view=\"month\" hx-get=\"/rewards/calendar\">Month</button><button type=\"button\" id=\"cal-view-30\" data-cal-view=\"30\" hx-get=\"/rewards/calendar?last=30\">30D</button></span>";
        for html in [
            calendar_markup(calendar_days(today), today, None),
            calendar_markup(calendar_days(today), today, Some("2026-10")),
            last_30_template(Ok(calendar_days(today)), today).render().unwrap(),
        ] {
            assert_eq!(html.matches(switch).count(), 1, "{html}");
        }
        // Nothing to switch before the first payout, or when the payouts can't be read.
        for html in [
            last_30_template(Ok(Vec::new()), today).render().unwrap(),
            last_30_template(Err("Polymarket timed out".into()), today).render().unwrap(),
        ] {
            assert!(!html.contains("cal-view"), "{html}");
        }
    }

    #[test]
    fn an_older_calendar_page_steps_a_month_either_way_or_to_the_latest() {
        let today = NaiveDate::from_ymd_opt(2026, 12, 17).unwrap();
        let html = calendar_markup(calendar_days(today), today, Some("2026-11"));
        assert!(html.contains("data-cal-month=\"2026-11\""), "{html}");
        assert!(!html.contains("data-cal-latest"), "only the latest page reloads when a payout lands");
        let nav = html.split("<span class=\"cal-nav\">").nth(1).unwrap().split("</div>").next().unwrap();
        let at = |needle: &str| nav.find(needle).unwrap_or_else(|| panic!("no {needle} in {nav}"));
        let order = [
            at("<button type=\"button\" class=\"btn sm cal-latest\" data-cal-step=\"latest\" aria-label=\"Latest month\" hx-get=\"/rewards/calendar\" hx-target=\"#rewards-calendar\" hx-swap=\"innerHTML\">Latest</button>"),
            at("data-cal-step=\"prev\" aria-label=\"Previous month, October 2026\" title=\"October 2026\" hx-get=\"/rewards/calendar?month=2026-10\" hx-target=\"#rewards-calendar\" hx-swap=\"innerHTML\">"),
            at("<span class=\"meta\">November 2026</span>"),
            at("data-cal-step=\"next\" aria-label=\"Next month, December 2026\" title=\"December 2026\" hx-get=\"/rewards/calendar?month=2026-12\" hx-target=\"#rewards-calendar\" hx-swap=\"innerHTML\">"),
        ];
        assert!(order.is_sorted(), "{order:?} in {nav}");
        assert_eq!(nav.matches("<button").count(), 3, "{nav}");
        // The first payout was in October: no step back from there.
        let html = calendar_markup(calendar_days(today), today, Some("2026-10"));
        assert!(html.contains("data-cal-step=\"prev\" aria-label=\"Previous month\" disabled>"), "{html}");
        assert!(html.contains("Paid · Oct 18 – 31 · UTC"));
    }

    #[test]
    fn every_page_of_a_history_says_the_rows_its_weekday_list_ever_needs() {
        let today = NaiveDate::from_ymd_opt(2026, 12, 17).unwrap();
        for (n, rows) in [(1, 1), (3, 1), (7, 1), (8, 2), (14, 2), (15, 3), (28, 4), (29, 5), (200, 5)] {
            let html = calendar_markup(paid_days(today, n, dec!(2)), today, None);
            let cal = html.split("<div class=\"cal\"").nth(1).unwrap().split('>').next().unwrap();
            assert!(cal.contains(&format!("style=\"--cal-rows: {rows}\"")), "{n} days: {cal}");
        }
        // The same on every page, so the panel's height doesn't change between months.
        for month in ["2026-10", "2026-11", "2026-12"] {
            let html = calendar_markup(calendar_days(today), today, Some(month));
            assert!(html.contains("style=\"--cal-rows: 5\""), "{month}: {html}");
        }
    }

    #[test]
    fn the_calendar_leaves_out_an_average_a_best_day_and_a_legend_that_say_nothing() {
        let today = NaiveDate::from_ymd_opt(2026, 12, 17).unwrap();
        let has = |html: &str| (html.contains("class=\"cal-stats\""), html.contains("vs daily avg."));
        let full = calendar_markup(calendar_days(today), today, None);
        assert_eq!(has(&full), (true, true));
        assert!(full.contains("<span class=\"k\">Daily average</span><span class=\"v\">$28.88</span>"), "{full}");
        // One day, and a month that paid nothing: the total, the grid and the lens.
        for (days, total) in [(paid_days(today, 1, dec!(3.25)), "$3.25"), (paid_days(today, 40, dec!(0)), "$0.00")] {
            let html = calendar_markup(days, today, None);
            assert_eq!(has(&html), (false, false), "{html}");
            assert!(html.contains(&format!("<strong class=\"cal-total\">{total}</strong>")), "{html}");
            assert!(html.contains("<div class=\"cal-leg\"></div>"), "its line stays: {html}");
            assert!(cal_tile(&html, "2026-12-16").contains("data-vs=\"\""), "{html}");
            assert!(html.contains("<em data-cal-pick=\"vs\"></em>"), "{html}");
            assert!(html.contains("<div class=\"cal-rows\" data-cal-lens=\"2\">"), "Wednesday's lens: {html}");
        }
        // Every day the same: an average and a best day, but no range to explain.
        let html = calendar_markup(paid_days(today, 40, dec!(2)), today, None);
        assert!(has(&html).0, "{html}");
        assert!(html.contains("<div class=\"cal-leg\"></div>") && !html.contains("cal-sw"), "{html}");
    }

    #[test]
    fn a_calendar_day_without_a_payout_is_an_empty_tile() {
        let today = NaiveDate::from_ymd_opt(2026, 12, 17).unwrap();
        let mut days = paid_days(today, 40, dec!(2));
        days.retain(|p| p.earned_day != NaiveDate::from_ymd_opt(2026, 12, 2).unwrap());
        let html = calendar_markup(days, today, None);
        let tile = cal_tile(&html, "2026-12-02");
        assert!(tile.starts_with(" none\"") && tile.contains("aria-label=\"Wed Dec 2, no payout\""), "{tile}");
        let body = html.split("data-date=\"2026-12-02\"").nth(1).unwrap().split("</button>").next().unwrap();
        assert!(body.contains("<span class=\"cal-v\">no payout</span>") && !body.contains("cal-bar"), "{body}");
    }

    #[test]
    fn the_calendar_before_any_payout_says_so_and_waits_for_the_first() {
        let today = NaiveDate::from_ymd_opt(2026, 12, 17).unwrap();
        let html = calendar_markup(Vec::new(), today, None);
        assert!(html.contains("No payouts yet. Each UTC day is paid shortly after the following midnight UTC."));
        assert!(html.contains("data-cal-latest data-cal-paid=\"none\""), "{html}");
        assert!(!html.contains("cal-grid"));

        let message = r#"<em title="upstream">Unavailable & retrying</em>"#;
        let html = calendar_template(Err(message.into()), today, None).render().unwrap();
        assert!(html.contains("Unavailable") && !html.contains("<em") && !html.contains("Unavailable & retrying"));
        assert!(!html.contains("data-cal-latest"), "{html}");
    }

    #[test]
    fn a_calendar_that_failed_to_load_is_marked_to_be_asked_again() {
        let today = NaiveDate::from_ymd_opt(2026, 12, 17).unwrap();
        let html = calendar_template(Err("Polymarket timed out".into()), today, None).render().unwrap();
        assert!(html.contains("<div class=\"cal\" data-cal-retry>"), "app.js asks again at the next KPI poll: {html}");
        assert!(html.contains("Polymarket timed out"));
        for page in [calendar_markup(Vec::new(), today, None), calendar_markup(calendar_days(today), today, None)] {
            assert!(!page.contains("data-cal-retry"), "only a failed load is asked again: {page}");
        }
    }

    #[test]
    fn a_calendar_tile_from_1000_carries_a_short_amount_for_a_narrow_tile() {
        let today = NaiveDate::from_ymd_opt(2026, 12, 17).unwrap();
        let mut days = paid_days(today, 60, dec!(28.8));
        let dec14 = NaiveDate::from_ymd_opt(2026, 12, 14).unwrap();
        days.iter_mut().filter(|p| p.earned_day == dec14).for_each(|p| p.amount = dec!(6194.54));
        let html = calendar_markup(days, today, None);
        assert!(html.contains("style=\"--cal-chars: 9; --cal-short: 6\" data-cal-x=\"9\""), "{html}");
        let after = html.split("data-date=\"2026-12-14\"").nth(1).unwrap();
        assert!(
            after.contains(
                "<span class=\"cal-v\"><span class=\"x\">$6,194.54</span><span class=\"s\">$6.19k</span></span>"
            ),
            "{after}"
        );
        assert!(
            cal_tile(&html, "2026-12-14").contains("aria-label=\"Mon Dec 14, $6,194.54 paid\""),
            "the label stays exact"
        );
        let small = html.split("data-date=\"2026-12-13\"").nth(1).unwrap();
        assert!(
            small.contains(
                "<span class=\"cal-v\"><span class=\"x\">$28.80</span><span class=\"s\">$28.80</span></span>"
            ),
            "{small}"
        );
        // Under $1,000 a day nothing is shortened.
        let html = calendar_markup(calendar_days(today), today, None);
        assert!(html.contains("style=\"--cal-chars: 6; --cal-short: 6\">") && !html.contains("data-cal-x"), "{html}");
    }
}

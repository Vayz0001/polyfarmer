//! Rewards share card: what the bot earned as an image to paste into Discord
//! or X, like an exchange's PnL card, in three styles and
//! as [`SCENES`]: one layout over different artworks.
//!
//! Each is a self-contained SVG drawn here: its fonts are inlined as data
//! URLs and nothing else is referenced, and there is no `foreignObject` (it
//! taints a canvas in some browsers). The browser shows it in an `<img>` and
//! draws that image onto a canvas to copy it as a PNG (`assets/app.js`).
//! Text is fitted here, from the length of what it says, so a long amount
//! shrinks instead of being clipped.

use std::fmt;
use std::future::Future;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use askama::Template;
use axum::extract::{Path, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use chrono::{DateTime, NaiveDate, Utc};
use polymarket_client_sdk_v2::clob::types::response::UserRewardsEarningResponse;
use rust_decimal::prelude::ToPrimitive;
use rust_decimal::{Decimal, RoundingStrategy};
use rust_decimal_macros::dec;

use crate::rewards::lp_rank::LpRank;
use crate::rewards::market_data::fmt_shares;
use crate::rewards::portfolio::{Activity, DailyPayout};

use crate::cache::Capped;

use super::capital::{self, CapitalHistory};
use super::dashboard::rewards_read_on;
use super::rewards::{
    amount_earned_on, cached_rank, fetch_entries_on, fetch_payouts, history_series_to, payouts_read, sum_last_days,
    thousands,
};
use super::shell::{balance_read_for, render_failed};
use super::state::WebState;

/// Geist, the dashboard's own font, as base64 for the cards' `@font-face`.
static FONT: LazyLock<String> = LazyLock::new(|| base64(include_bytes!("../../assets/fonts/Geist.woff2")));

/// Geist Mono, for the date on a [`Scene`], as [`FONT`].
static MONO: LazyLock<String> = LazyLock::new(|| base64(include_bytes!("../../assets/fonts/GeistMono.woff2")));

/// The app's logo mark: the shapes inside `assets/favicon.svg`, drawn on a
/// 64x64 grid.
static LOGO: LazyLock<&'static str> = LazyLock::new(|| {
    let favicon = include_str!("../../assets/favicon.svg");
    favicon.split_once('>').and_then(|(_, body)| body.rsplit_once("</svg>")).map_or("", |(shapes, _)| shapes.trim())
});

/// What the card is unsure of shows as this, never as $0.00.
const UNKNOWN: &str = "—";

#[derive(Clone, Copy, Debug, PartialEq)]
enum Style {
    Poster,
    Harvest,
    Report,
}

impl Style {
    fn from_file(file: &str) -> Option<Style> {
        match file {
            "poster.svg" => Some(Style::Poster),
            "harvest.svg" => Some(Style::Harvest),
            "report.svg" => Some(Style::Report),
            _ => None,
        }
    }
}

/// A card of [`SceneSvg`]'s layout: what tells it from the others.
struct Scene {
    file: &'static str,
    /// The drawing, everything on the card that isn't text. `currentColor` in
    /// it is the accent, `url(#aura)` the layout's glow of it.
    art: &'static str,
    /// The amount, the tier and the glow.
    accent: &'static str,
    /// The background, which the artwork fades into.
    ground: &'static str,
}

/// In the dialog's order, after the styles. A new one needs its artwork, a
/// line here, its line in the dialog (`_overlays.html`) and its picture there
/// (`assets/share/`).
static SCENES: [Scene; 3] = [
    Scene {
        file: "reaper.svg",
        art: include_str!("../../templates/_share_reaper.svg"),
        accent: "#ffb444",
        ground: "#0b0907",
    },
    Scene {
        file: "owl.svg",
        art: include_str!("../../templates/_share_owl.svg"),
        accent: "#bd91ff",
        ground: "#090711",
    },
    Scene {
        file: "horse.svg",
        art: include_str!("../../templates/_share_horse.svg"),
        accent: "#84d8ff",
        ground: "#050a10",
    },
];

/// What a card's file name asks for.
enum Look {
    Style(Style),
    Scene(&'static Scene),
}

impl Look {
    fn from_file(file: &str) -> Option<Look> {
        let scene = || SCENES.iter().find(|scene| scene.file == file).map(Look::Scene);
        Style::from_file(file).map(Look::Style).or_else(scene)
    }
}

/// GET /rewards/share/{file}: the card in that style or scene.
pub async fn card(State(state): State<WebState>, Path(file): Path<String>) -> Response {
    let Some(look) = Look::from_file(&file) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let wallet = state.wallet_address();
    let (data, held) = tokio::join!(card_data(&state), capital::read(state.store.dir(), wallet.as_deref()));
    let card = Card::with_capital(&data, &held);
    let svg = match look {
        Look::Style(style) => render_svg(style, &card),
        Look::Scene(scene) => scene_svg(scene, &card).render(),
    };
    match svg {
        Ok(svg) => {
            ([(header::CONTENT_TYPE, "image/svg+xml"), (header::CACHE_CONTROL, "no-store")], svg).into_response()
        }
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, render_failed(&e)).into_response(),
    }
}

// ── Data ─────────────────────────────────────────────────────────────────────

/// Paid rewards, counted as the Rewards page counts them.
struct Paid {
    /// Yesterday's payout; `None` until it lands, shortly after midnight UTC.
    yesterday: Option<Decimal>,
    last_7: Decimal,
    last_30: Decimal,
    /// The last 30 UTC days, oldest first, ending yesterday.
    days: Vec<(NaiveDate, Decimal)>,
    /// The first day with a recorded payout: the history starts here, so a
    /// day before it is unknown, not a day without rewards.
    start: Option<NaiveDate>,
}

impl Paid {
    /// The payouts up to `yesterday`, the last whole UTC day.
    fn from_payouts(payouts: &[DailyPayout], yesterday: NaiveDate) -> Self {
        let days = history_series_to(payouts, 30, yesterday);
        Paid {
            yesterday: amount_earned_on(payouts, yesterday),
            last_7: sum_last_days(&days, 7),
            last_30: sum_last_days(&days, 30),
            days,
            start: payouts.iter().map(|p| p.earned_day).filter(|day| *day <= yesterday).min(),
        }
    }

    /// How many of the last `window` days the history covers. A day inside
    /// it without a payout counts, as a day that paid nothing.
    fn covered(&self, window: usize) -> usize {
        let Some(start) = self.start else { return 0 };
        self.days.iter().rev().take(window).filter(|(day, _)| *day >= start).count()
    }

    /// The APR the payouts of the last `days` days make on the capital held
    /// on those days, without compounding: their sum over the sum of each
    /// day's average balance (`held`), a year of such days. A day with no
    /// balance sampled counts at `balance`, the current one. `None` over no
    /// days, or no capital.
    fn apr_over(&self, days: usize, balance: Decimal, held: &CapitalHistory) -> Option<Apr> {
        if days == 0 {
            return None;
        }
        let (paid, capital) = self.days.iter().rev().take(days).try_fold(
            (Decimal::ZERO, Decimal::ZERO),
            |(paid, capital), (day, amount)| {
                Some((paid.checked_add(*amount)?, capital.checked_add(held.on(*day).unwrap_or(balance))?))
            },
        )?;
        // Both as daily averages: with no balance sampled, the capital is
        // exactly `balance` and this is the average payout over it.
        let n = Decimal::from(days);
        let (average, capital) = (paid.checked_div(n)?, capital.checked_div(n)?);
        if capital <= Decimal::ZERO {
            return None;
        }
        let pct = average.checked_div(capital)?.checked_mul(dec!(100))?.checked_mul(dec!(365))?;
        Some(Apr { value: apr(pct)?, label: format!("{days}-day APR") })
    }
}

/// Everything a card shows. `None` means unknown, never zero.
struct CardData {
    /// Today so far, as the Overview's "Rewards today".
    today: Option<Decimal>,
    paid: Option<Paid>,
    rank: Option<LpRank>,
    /// Spendable pUSD, the Overview's "Available balance". Open bids don't
    /// move pUSD out of the wallet, so this is the whole bankroll.
    balance: Option<Decimal>,
    now: DateTime<Utc>,
}

async fn card_data(state: &WebState) -> CardData {
    card_data_at(state, Utc::now()).await
}

/// The card as of `now`: one instant names its day, its yesterday, its
/// 30-day window and its timestamp, so a card made at midnight can't mix
/// two days. Its money is read as the Overview reads it, from the caches and
/// never too old to show; a value on its way is waited for briefly (see
/// [`settled`]), as an image can't look again.
async fn card_data_at(state: &WebState, now: DateTime<Utc>) -> CardData {
    let day = now.date_naive();
    let executor = state.engine_handle.get().await.map(|(e, _)| e);
    let fetch_today = executor.map(|e| move || fetch_entries_on(Arc::clone(&e), day));
    let payouts = state.wallet_address().map(|user| {
        let owner = user.clone();
        (user, move || fetch_payouts(owner.clone()))
    });
    card_data_from(state, now, fetch_today, payouts).await
}

/// [`card_data_at`], reading today's entries with `fetch_today` (`None` when
/// the engine isn't running) and the payouts of the wallet `payouts` names
/// with its fetch (`None` without a wallet).
async fn card_data_from<T, TFut, P, PFut>(
    state: &WebState,
    now: DateTime<Utc>,
    fetch_today: Option<T>,
    payouts: Option<(String, P)>,
) -> CardData
where
    T: Fn() -> TFut,
    TFut: Future<Output = eyre::Result<Arc<Vec<UserRewardsEarningResponse>>>> + Send + 'static,
    P: Fn() -> PFut,
    PFut: Future<Output = eyre::Result<Vec<Activity>>> + Send + 'static,
{
    let today = now.date_naive();
    let key = today.to_string();
    let earned = || {
        let fetch = fetch_today.as_ref().map(|fetch| {
            let fetching = fetch();
            move || fetching
        });
        std::future::ready(rewards_read_on(state, &key, fetch))
    };
    let paid = || {
        std::future::ready(match &payouts {
            Some((user, fetch)) => {
                let fetching = fetch();
                payouts_read(&state.caches.reward_payouts, user, move || fetching)
            }
            None => Capped::Unavailable,
        })
    };
    // Read once: the balance and the rank are the same wallet's, even if
    // Setup switches wallets while the card waits for its numbers.
    let wallet = state.wallet_address();
    let balance = || async {
        match &wallet {
            Some(wallet) => balance_read_for(state, wallet).await,
            None => Capped::Unavailable,
        }
    };
    // The first look only starts the balance's read, so that it runs while the
    // card waits for the rewards.
    let (earned, paid, _) = tokio::join!(settled(SETTLE_WAIT, earned), settled(SETTLE_WAIT, paid), balance());
    let balance = settled(BALANCE_WAIT, balance).await;
    CardData {
        today: earned,
        paid: paid.map(|p| Paid::from_payouts(&p, today - chrono::Duration::days(1))),
        rank: wallet.and_then(|user| cached_rank(state, &user)),
        balance,
        now,
    }
}

/// How long a card waits at most for a value on its way (see [`settled`]).
const SETTLE_WAIT: Duration = Duration::from_secs(5);

/// How much longer a card waits at most for the balance alone, once it has the
/// rewards. Every style can do without the returns it feeds, and a balance that
/// lands later is there for the next card.
const BALANCE_WAIT: Duration = Duration::from_millis(300);

/// How often a card waiting for a value looks again.
const SETTLE_LOOK_EVERY: Duration = Duration::from_millis(100);

/// The value `read` has to show, looking again while one is on its way for
/// up to `wait`: `None` when none lands by then or the read failed.
/// Each look only asks the cache; it starts no second fetch.
pub(super) async fn settled<V, Fut>(wait: Duration, mut read: impl FnMut() -> Fut) -> Option<V>
where
    Fut: Future<Output = Capped<V>>,
{
    let until = tokio::time::Instant::now() + wait;
    loop {
        match read().await {
            Capped::Value(v) => return Some(v),
            Capped::Unavailable => return None,
            Capped::Pending if tokio::time::Instant::now() >= until => return None,
            Capped::Pending => tokio::time::sleep(SETTLE_LOOK_EVERY).await,
        }
    }
}

// ── What every style shows ───────────────────────────────────────────────────

struct RankLine {
    /// "1,284", without the "#".
    number: String,
    tier: Option<String>,
    /// "of 171,709 LPs".
    of: String,
}

/// A card's words and numbers, formatted once for every style.
struct Card {
    /// Today's amount without its "$" ("1,284.90"), or [`UNKNOWN`].
    hero: String,
    hero_known: bool,
    yesterday: String,
    last_7: String,
    last_30: String,
    /// One bar a day, oldest first, today last, each 0 to 1 of the highest.
    /// Today's is `None` when today is unknown (its slot stays empty). Empty
    /// when the payouts are unknown.
    bars: Vec<Option<f64>>,
    /// The highest of `bars` in dollars (for chart guides).
    bar_max: f64,
    /// The first bar's day: "Nov 3".
    first_day: String,
    /// `None` when not ranked, or the rank isn't known; then `no_rank` says why.
    rank: Option<RankLine>,
    no_rank: &'static str,
    /// `None` when yesterday's payout or the balance is unknown, or there is
    /// no balance.
    returns: Option<Returns>,
    /// "Dec 3, 2026".
    date: String,
    /// "08:20 UTC".
    time: String,
}

/// Dollars with thousands separators and cents: "$1,284.90".
fn dollars(v: Decimal) -> String {
    format!("${}", fmt_shares(v))
}

/// The days the APR averages over.
const APR_DAYS: usize = 7;

/// An APR and the window it was made over.
struct Apr {
    /// "121%".
    value: String,
    /// "7-day APR".
    label: String,
}

impl Apr {
    /// The APR over `days` days, unknown: shown as [`UNKNOWN`] on a card in
    /// a [`Style`], left out of the [`SCENES`] and the daily summary.
    fn unknown(days: usize) -> Self {
        Apr { value: UNKNOWN.to_string(), label: format!("{days}-day APR") }
    }

    fn known(&self) -> bool {
        self.value != UNKNOWN
    }
}

/// Yesterday's payout as a share of the available balance, and the APR the
/// last week's payouts make on the capital held over that week.
struct Returns {
    /// "0.33%".
    day: String,
    /// Over the last 7 days, or the fewer the history covers ("4-day APR").
    apr: Apr,
}

impl Returns {
    /// [`Self::held`] with no balance sampled: the APR on today's balance.
    #[cfg(test)]
    fn new(paid: &Paid, balance: Decimal) -> Option<Self> {
        Self::held(paid, balance, &CapitalHistory::default())
    }

    /// The return on `balance`, the available balance now, and the APR on
    /// the capital `held` each day (see [`Paid::apr_over`]), unknown when
    /// there is none over the window: it doesn't take the return with it.
    /// `None` until yesterday is paid (no record yet isn't 0%), and for no
    /// balance.
    fn held(paid: &Paid, balance: Decimal, held: &CapitalHistory) -> Option<Self> {
        if balance <= Decimal::ZERO {
            return None;
        }
        let day = paid.yesterday?.checked_div(balance)?.checked_mul(dec!(100))?;
        let days = paid.covered(APR_DAYS);
        if days == 0 {
            return None;
        }
        let apr = paid.apr_over(days, balance, held).unwrap_or_else(|| Apr::unknown(days));
        Some(Returns { day: percent(day), apr })
    }
}

/// A percentage to the hundredth with thousands separators: "0.33%",
/// "1,234.57%". A positive one too small for that reads "<0.01%", not "0.00%".
fn percent(pct: Decimal) -> String {
    if pct > Decimal::ZERO && pct < dec!(0.005) {
        "<0.01%".to_string()
    } else {
        format!("{}%", fmt_shares(pct))
    }
}

/// An APR: whole percent with thousands separators from 10% ("121%",
/// "1,234%"), one decimal under it ("4.5%"); a positive one too small for
/// that reads "<0.1%".
fn apr(pct: Decimal) -> Option<String> {
    let tenths = pct.round_dp_with_strategy(1, RoundingStrategy::MidpointAwayFromZero);
    Some(if tenths >= dec!(10) {
        let whole = pct.round_dp_with_strategy(0, RoundingStrategy::MidpointAwayFromZero);
        format!("{}%", thousands(whole.to_u64()?))
    } else if pct > Decimal::ZERO && tenths.is_zero() {
        "<0.1%".to_string()
    } else {
        format!("{tenths:.1}%")
    })
}

/// The numbers of a daily rewards summary, formatted as the cards format them.
struct DailySummary {
    /// "Daily rewards · Dec 2".
    title: String,
    yesterday: String,
    last_7: String,
    last_30: String,
    /// Left out for an unknown or empty balance.
    returns: Option<Returns>,
    /// Left out when unknown.
    balance: Option<String>,
    /// "#5,893 (Top 4%)"; left out for an unknown or missing rank.
    rank: Option<String>,
}

impl DailySummary {
    /// `None` until `day`'s payout has landed.
    fn new(
        payouts: &[DailyPayout],
        day: NaiveDate,
        balance: Option<Decimal>,
        held: &CapitalHistory,
        rank: Option<&LpRank>,
    ) -> Option<Self> {
        let paid = Paid::from_payouts(payouts, day);
        let amount = paid.yesterday?;
        let rank = match rank {
            Some(r @ (LpRank::Ranked { rank, .. } | LpRank::Outdated { rank, .. })) => {
                let tier = r.tier().map(|t| format!(" ({t})")).unwrap_or_default();
                Some(format!("#{}{tier}", thousands(*rank)))
            }
            Some(LpRank::NotRanked { .. } | LpRank::Unavailable) | None => None,
        };
        Some(Self {
            title: format!("Daily rewards · {}", day.format("%b %-d")),
            yesterday: dollars(amount),
            last_7: dollars(paid.last_7),
            last_30: dollars(paid.last_30),
            returns: balance.and_then(|balance| Returns::held(&paid, balance, held)),
            balance: balance.map(dollars),
            rank,
        })
    }
}

/// [`daily_summary_held`] with no balance sampled: the APR on `balance`.
#[cfg(test)]
fn daily_summary(
    payouts: &[DailyPayout],
    day: NaiveDate,
    balance: Option<Decimal>,
    rank: Option<&LpRank>,
) -> Option<String> {
    daily_summary_held(payouts, day, balance, &CapitalHistory::default(), rank)
}

/// The daily rewards summary sent to Discord, with the cards' numbers and
/// formats: "Daily rewards · Dec 2: $14.79 · last 7 days $257.07 · last 30
/// days $386.74 · 0.33% return on capital (301% 7-day APR) · rank #5,893 (Top
/// 4%)", the APR the cards show, on the capital `held` each day.
/// `None` until `day`'s payout has landed. The return leaves out an unknown
/// or empty balance, and the rank leaves out an unknown or missing rank.
pub(super) fn daily_summary_held(
    payouts: &[DailyPayout],
    day: NaiveDate,
    balance: Option<Decimal>,
    held: &CapitalHistory,
    rank: Option<&LpRank>,
) -> Option<String> {
    let s = DailySummary::new(payouts, day, balance, held, rank)?;
    let mut parts = vec![
        format!("{}: {}", s.title, s.yesterday),
        format!("last 7 days {}", s.last_7),
        format!("last 30 days {}", s.last_30),
    ];
    if let Some(r) = s.returns {
        match r.apr.known() {
            true => parts.push(format!("{} return on capital ({} {})", r.day, r.apr.value, r.apr.label)),
            false => parts.push(format!("{} return on capital", r.day)),
        }
    }
    if let Some(rank) = s.rank {
        parts.push(format!("rank {rank}"));
    }
    Some(parts.join(" · "))
}

/// [`daily_summary_fields_held`] with no balance sampled: the APR on `balance`.
#[cfg(test)]
fn daily_summary_fields(
    payouts: &[DailyPayout],
    day: NaiveDate,
    balance: Option<Decimal>,
    rank: Option<&LpRank>,
) -> Option<(String, Vec<(String, String)>)> {
    daily_summary_fields_held(payouts, day, balance, &CapitalHistory::default(), rank)
}

/// The daily rewards summary as an embed: its title ("Daily rewards · Dec 2")
/// and fields with the same numbers as [`daily_summary_held`]: Yesterday,
/// Last 7 days and Last 30 days, then Daily return, Balance and Rank when
/// known. `None` until `day`'s payout has landed.
pub(super) fn daily_summary_fields_held(
    payouts: &[DailyPayout],
    day: NaiveDate,
    balance: Option<Decimal>,
    held: &CapitalHistory,
    rank: Option<&LpRank>,
) -> Option<(String, Vec<(String, String)>)> {
    let s = DailySummary::new(payouts, day, balance, held, rank)?;
    let mut fields = vec![
        ("Yesterday".to_string(), s.yesterday),
        ("Last 7 days".to_string(), s.last_7),
        ("Last 30 days".to_string(), s.last_30),
    ];
    if let Some(r) = s.returns {
        let value = match r.apr.known() {
            true => format!("{} ({} {})", r.day, r.apr.value, r.apr.label),
            false => r.day,
        };
        fields.push(("Daily return".to_string(), value));
    }
    if let Some(balance) = s.balance {
        fields.push(("Balance".to_string(), balance));
    }
    if let Some(rank) = s.rank {
        fields.push(("Rank".to_string(), rank));
    }
    Some((s.title, fields))
}

impl Card {
    /// [`Self::with_capital`] with no balance sampled: the APR on today's
    /// balance.
    #[cfg(test)]
    fn new(d: &CardData) -> Self {
        Self::with_capital(d, &CapitalHistory::default())
    }

    /// The card for `d`, its APR on the capital `held` each day.
    fn with_capital(d: &CardData, held: &CapitalHistory) -> Self {
        let paid_or_unknown = |f: fn(&Paid) -> Decimal| d.paid.as_ref().map_or(UNKNOWN.to_string(), |p| dollars(f(p)));
        let (bars, bar_max) = match &d.paid {
            Some(p) => {
                let chart = |v: Decimal| v.to_f64().unwrap_or(0.0).max(0.0);
                let days: Vec<Option<f64>> =
                    p.days.iter().map(|(_, v)| Some(chart(*v))).chain([d.today.map(chart)]).collect();
                let max = days.iter().flatten().copied().fold(0.0, f64::max);
                (days.iter().map(|v| v.map(|v| if max > 0.0 { v / max } else { 0.0 })).collect(), max)
            }
            None => (Vec::new(), 0.0),
        };
        let first_day = d.paid.as_ref().and_then(|p| p.days.first()).map(|(day, _)| day.format("%b %-d").to_string());
        let rank = match d.rank.as_ref() {
            Some(r @ (LpRank::Ranked { rank, total } | LpRank::Outdated { rank, total })) => {
                Some(RankLine { number: thousands(*rank), tier: r.tier(), of: format!("of {} LPs", thousands(*total)) })
            }
            Some(LpRank::NotRanked { .. } | LpRank::Unavailable) | None => None,
        };
        // As the Rewards page's rank card: a failed lookup with no earlier
        // rank to fall back on is unavailable, not "not ranked".
        let no_rank = match d.rank {
            Some(LpRank::Unavailable) => "Rank unavailable",
            _ => "Not ranked yet",
        };
        let returns = match (&d.paid, d.balance) {
            (Some(paid), Some(balance)) => Returns::held(paid, balance, held),
            _ => None,
        };
        Card {
            hero: d.today.map_or(UNKNOWN.to_string(), fmt_shares),
            hero_known: d.today.is_some(),
            yesterday: paid_or_unknown(|p| p.yesterday.unwrap_or_default()),
            last_7: paid_or_unknown(|p| p.last_7),
            last_30: paid_or_unknown(|p| p.last_30),
            bars,
            bar_max,
            first_day: first_day.unwrap_or_default(),
            rank,
            no_rank,
            returns,
            date: d.now.format("%b %-d, %Y").to_string(),
            time: d.now.format("%H:%M UTC").to_string(),
        }
    }

    /// The hero's font size: at most `max`, smaller for a long amount, as the
    /// designs size it from its characters ("$" included). An unknown amount
    /// is a dash, kept small so it doesn't read as a redaction bar.
    fn hero_size(&self, max: f64, width: f64) -> f64 {
        if self.hero_known {
            fit(max, width, (self.hero.chars().count() + 1) as f64)
        } else {
            max * 0.45
        }
    }

    fn stamp(&self) -> String {
        format!("{}, {}", self.date, self.time)
    }
}

// ── Drawing helpers ──────────────────────────────────────────────────────────

/// A length in the SVG, written with at most one decimal. Never NaN or
/// infinite in the output: those are written as 0.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Px(f64);

impl fmt::Display for Px {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let v = if self.0.is_finite() { (self.0 * 10.0).round() / 10.0 } else { 0.0 };
        write!(f, "{}", if v == 0.0 { 0.0 } else { v })
    }
}

/// The font size that fits `chars` characters into a line, as the designs
/// size their hero amount and rank: `min(max, width / chars)`.
fn fit(max: f64, width: f64, chars: f64) -> f64 {
    max.min(width / chars.max(1.0))
}

/// Roughly how wide `text` is in Geist at `size` px and `weight`, with
/// tabular figures; generous for letters, so what is laid out by it fits.
fn text_width(text: &str, size: f64, weight: f64) -> f64 {
    // Advance widths in em measured from Geist at 400 and 800 (figures are
    // tabular, as the cards set "tnum").
    let heavy = ((weight - 400.0) / 400.0).clamp(0.0, 1.0);
    text.chars()
        .map(|c| {
            let (regular, bold) = match c {
                '0'..='9' => (0.60, 0.65),
                ',' | '.' => (0.20, 0.25),
                ' ' => (0.25, 0.22),
                '$' => (0.63, 0.68),
                '%' => (0.80, 0.83),
                '#' => (0.48, 0.63),
                '—' => (0.91, 0.91),
                'A'..='Z' => (0.66, 0.70),
                _ => (0.53, 0.59),
            };
            regular + (bold - regular) * heavy
        })
        .sum::<f64>()
        * size
}

struct Bar {
    x: Px,
    y: Px,
    w: Px,
    h: Px,
    today: bool,
}

/// Bars side by side from `left` to `right`, standing on `bottom`, the highest
/// `height` tall; every bar at least `stub` tall, so a day without rewards
/// still marks its place. An unknown value keeps its slot but draws nothing.
fn lay_bars(fracs: &[Option<f64>], left: f64, right: f64, gap: f64, bottom: f64, height: f64, stub: f64) -> Vec<Bar> {
    let n = fracs.len();
    if n == 0 {
        return Vec::new();
    }
    let w = (right - left - gap * (n - 1) as f64) / n as f64;
    fracs
        .iter()
        .enumerate()
        .filter_map(|(i, f)| {
            let h = ((*f)? * height).max(stub);
            Some(Bar { x: Px(left + i as f64 * (w + gap)), y: Px(bottom - h), w: Px(w), h: Px(h), today: i + 1 == n })
        })
        .collect()
}

/// A run of text in one weight.
struct Seg {
    text: String,
    bold: bool,
}

/// `words` (text, bold) wrapped into lines no wider than `width`.
fn wrap(words: &[(String, bool)], size: f64, width: f64) -> Vec<Vec<Seg>> {
    let weight = |bold: bool| if bold { 600.0 } else { 400.0 };
    let space = text_width(" ", size, 400.0);
    let mut lines: Vec<Vec<Seg>> = vec![Vec::new()];
    let mut used: Option<f64> = None;
    for (word, bold) in words {
        let w = text_width(word, size, weight(*bold));
        let text = match used {
            Some(u) if u + space + w <= width => {
                used = Some(u + space + w);
                format!(" {word}")
            }
            Some(_) => {
                lines.push(Vec::new());
                used = Some(w);
                word.clone()
            }
            None => {
                used = Some(w);
                word.clone()
            }
        };
        let Some(line) = lines.last_mut() else { continue };
        match line.last_mut() {
            Some(seg) if seg.bold == *bold => seg.text.push_str(&text),
            // The space between runs goes with the regular one, so a bold run
            // is only its words.
            Some(seg) => match text.strip_prefix(' ') {
                Some(word) if *bold => {
                    seg.text.push(' ');
                    line.push(Seg { text: word.to_string(), bold: true });
                }
                _ => line.push(Seg { text, bold: *bold }),
            },
            None => line.push(Seg { text, bold: *bold }),
        }
    }
    lines.retain(|l| !l.is_empty());
    lines
}

fn words(text: &str, bold: bool) -> impl Iterator<Item = (String, bool)> + '_ {
    text.split_whitespace().map(move |w| (w.to_string(), bold))
}

/// Starts of `widths` spread from `left` to `right` with equal gaps, the
/// first at `left` and the last ending at `right` (CSS `space-between`).
fn space_between(widths: &[f64], left: f64, right: f64) -> Vec<f64> {
    let gaps = widths.len().saturating_sub(1).max(1) as f64;
    let gap = (right - left - widths.iter().sum::<f64>()) / gaps;
    let mut x = left;
    widths
        .iter()
        .map(|w| {
            let at = x;
            x += w + gap;
            at
        })
        .collect()
}

// ── Poster: a green field with the amount, and a dark ledger ────────────────

struct PosterRow {
    label: &'static str,
    value: String,
    y: Px,
    rule: Px,
}

#[derive(Template)]
#[template(path = "share_poster.svg")]
struct PosterSvg<'a> {
    c: &'a Card,
    font: &'a str,
    logo: &'a str,
    hero_size: Px,
    hero_x: Px,
    hero_y: Px,
    cur_size: Px,
    cur_rise: Px,
    cur_gap: Px,
    hero_ls: Px,
    rank_size: Px,
    rank_y: Px,
    tier_y: Px,
    bars: Vec<Bar>,
    rows_top: Px,
    rows: Vec<PosterRow>,
    foot: Vec<(Px, Vec<Seg>)>,
}

fn poster(c: &Card) -> PosterSvg<'_> {
    let size = c.hero_size(232.0, 1360.0);
    let rank_size = c.rank.as_ref().map_or(96.0, |r| fit(96.0, 560.0, r.number.chars().count() as f64));
    let rank_y = 160.0 + 0.75 * rank_size;

    // The return on capital, each figure starting its own line; without it
    // the ledger moves down to the foot.
    let phrases: Vec<Vec<(String, bool)>> = c.returns.as_ref().map_or_else(Vec::new, |r| {
        vec![
            std::iter::once((r.day.clone(), true)).chain(words("return on capital yesterday", false)).collect(),
            std::iter::once((r.apr.value.clone(), true)).chain(words(&r.apr.label, false)).collect(),
        ]
    });
    const LINE: f64 = 23.2;
    let lines: Vec<Vec<Seg>> = phrases.iter().flat_map(|p| wrap(p, 16.0, 340.0)).collect();
    let first = 633.0 - (lines.len().saturating_sub(1)) as f64 * LINE;
    let rows_top = if lines.is_empty() { 633.0 - 180.0 } else { first - 34.0 - 180.0 };
    let foot = lines.into_iter().enumerate().map(|(i, l)| (Px(first + i as f64 * LINE), l)).collect();
    let rows = [("Yesterday", &c.yesterday), ("Last 7 days", &c.last_7), ("Last 30 days", &c.last_30)]
        .into_iter()
        .enumerate()
        .map(|(i, (label, value))| PosterRow {
            label,
            value: value.clone(),
            y: Px(rows_top + 40.0 + 60.0 * i as f64),
            rule: Px(rows_top + 60.0 * (i + 1) as f64 - 0.5),
        })
        .collect();

    PosterSvg {
        c,
        font: &FONT,
        logo: &LOGO,
        hero_size: Px(size),
        hero_x: Px(52.0 - 0.04 * size),
        hero_y: Px(362.0 - (232.0 - size) * 0.72),
        cur_size: Px(size * 0.5),
        cur_rise: Px(size * 0.37),
        cur_gap: Px(size * 0.5 * 0.04),
        hero_ls: Px(-0.055 * size),
        rank_size: Px(rank_size),
        rank_y: Px(rank_y),
        tier_y: Px(rank_y + 52.0),
        bars: lay_bars(&c.bars, 52.0, 716.0, 6.0, 675.0, 150.0, 2.0),
        rows_top: Px(rows_top - 1.0),
        rows,
        foot,
    }
}

// ── Harvest: one stalk a day growing out of the soil ────────────────────────

struct Leaf {
    d: String,
    fill: &'static str,
    opacity: Px,
    x: Px,
    y: Px,
    angle: Px,
}

struct Stalk {
    d: String,
    stroke: &'static str,
    width: Px,
    opacity: Px,
    leaves: Vec<Leaf>,
}

struct Guide {
    y: Px,
    x: Px,
    label: String,
}

struct Stat {
    label: String,
    value: String,
    x: Px,
}

#[derive(Template)]
#[template(path = "share_harvest.svg")]
struct HarvestSvg<'a> {
    c: &'a Card,
    font: &'a str,
    logo: &'a str,
    stamp: String,
    hero_size: Px,
    hero_y: Px,
    cur_size: Px,
    cur_rise: Px,
    hero_ls: Px,
    rank_y: Px,
    furrows: Vec<Px>,
    guides: Vec<Guide>,
    stalks: Vec<Stalk>,
    /// The tip of today's stalk, and where its "Today" label sits.
    today: Option<(Px, Px, Px)>,
    stats: Vec<Stat>,
    stat_size: Px,
}

/// The same pseudo-random sway on every render (Park-Miller, as the design).
struct Sway(u64);

impl Sway {
    fn next(&mut self) -> f64 {
        self.0 = self.0 * 16807 % 2_147_483_647;
        self.0 as f64 / 2_147_483_647.0
    }
}

/// A pointed leaf like the logo's, its base at the origin, `len` long.
fn leaf_path(len: f64) -> String {
    let w = len * 0.42;
    format!(
        "M0 0C{} {} {} {} {} 0C{} {} {} {} 0 0Z",
        Px(len * 0.15),
        Px(-w),
        Px(len * 0.7),
        Px(-w * 1.05),
        Px(len),
        Px(len * 0.7),
        Px(w * 0.55),
        Px(len * 0.2),
        Px(w * 0.5)
    )
}

/// A round step for chart guides: 1, 2, 2.5 or 5 times a power of ten, about
/// `max / 2.6`, so two or three guides fall under the highest day. Never under
/// a cent (it would read "$0.00"), and none at all when the highest day is.
/// Below a dime the step is whole cents: 2.5¢ would read "$0.03".
fn guide_step(max: f64) -> Option<f64> {
    if !max.is_finite() || max < 0.01 {
        return None;
    }
    let raw = (max / 2.6).max(0.01);
    let mag = 10f64.powf(raw.log10().floor());
    let whole_cents = |s: &f64| (s * 100.0 - (s * 100.0).round()).abs() < 1e-6;
    [1.0, 2.0, 2.5, 5.0, 10.0].into_iter().map(|m| m * mag).filter(|s| *s >= 0.1 || whole_cents(s)).find(|s| *s >= raw)
}

/// A guide's value, short enough for the card's edge: "$0.25", "$5",
/// "$2.5", "$1.2k", "$100k", "$2.5M".
fn guide_label(v: f64) -> String {
    let short = |x: f64| {
        let s = format!("{x:.1}");
        s.strip_suffix(".0").map_or_else(|| s.clone(), str::to_string)
    };
    if v >= 1e6 {
        format!("${}M", short(v / 1e6))
    } else if v >= 1e3 {
        format!("${}k", short(v / 1e3))
    } else if v >= 1.0 {
        format!("${}", short(v))
    } else {
        format!("${v:.2}")
    }
}

fn harvest(c: &Card) -> HarvestSvg<'_> {
    const GROUND: f64 = 536.0;
    const X0: f64 = 626.0;
    const X1: f64 = 1120.0;
    const TOP: f64 = 150.0;
    const TALLEST: f64 = GROUND - TOP - 24.0;
    let size = c.hero_size(172.0, 1032.0);

    let mut sway = Sway(7);
    let n = c.bars.len();
    let step = if n > 1 { (X1 - X0) / (n - 1) as f64 } else { 0.0 };
    let mut today = None;
    let stalks = c
        .bars
        .iter()
        .enumerate()
        .filter_map(|(i, f)| {
            let is_today = i + 1 == n;
            let x = X0 + i as f64 * step;
            // A day without rewards is a seedling, not nothing; an unknown
            // today grows nothing.
            let h = ((*f)? * TALLEST).max(8.0);
            let t = if n > 1 { i as f64 / (n - 1) as f64 } else { 1.0 };
            let op = if is_today { 1.0 } else { 0.28 + 0.55 * t };
            let col = if is_today { "#2ebd73" } else { "#2a9d62" };
            let tx = x + (sway.next() - 0.5) * 6.0;
            let ty = GROUND - h;
            let mut leaves = Vec::new();
            let count = ((h / 46.0).floor() as usize).max(1);
            for k in 1..=count {
                let f = k as f64 / (count + 1) as f64;
                let len = if is_today { 17.0 } else { 12.0 } * (0.75 + 0.5 * (1.0 - f));
                let angle = if (k + i) % 2 == 1 { -35.0 - sway.next() * 15.0 } else { -145.0 + sway.next() * 15.0 };
                leaves.push(Leaf {
                    d: leaf_path(len),
                    fill: col,
                    opacity: Px(op * 0.9),
                    x: Px(x + (tx - x) * f * f),
                    y: Px(GROUND - h * f),
                    angle: Px(angle),
                });
            }
            leaves.push(Leaf {
                d: leaf_path(if is_today { 26.0 } else { 14.0 }),
                fill: if is_today { "#3fd987" } else { col },
                opacity: Px(op),
                x: Px(tx),
                y: Px(ty),
                angle: Px(-60.0 + (sway.next() - 0.5) * 30.0),
            });
            if is_today {
                today = Some((Px(tx), Px(ty), Px(ty - 30.0)));
            }
            Some(Stalk {
                d: format!("M{} {}Q{} {} {} {}", Px(x), Px(GROUND), Px(x), Px(GROUND - h * 0.6), Px(tx), Px(ty)),
                stroke: col,
                width: Px(if is_today { 3.2 } else { 2.2 }),
                opacity: Px(op),
                leaves,
            })
        })
        .collect();

    // Labels end before the card's edge; a guide whose label would sit on
    // the "Today" label is left out, line and all.
    const GUIDE_TEXT: f64 = 15.0;
    let near_today = |label_y: f64| today.is_some_and(|(_, _, t): (Px, Px, Px)| (label_y - t.0).abs() < 16.0);
    let guides = match guide_step(c.bar_max) {
        Some(step) if n > 0 => (1..=3)
            .map(|k| step * k as f64)
            .filter(|v| *v <= c.bar_max)
            .map(|v| (GROUND - v / c.bar_max * TALLEST, guide_label(v)))
            .filter(|(y, _)| !near_today(y + 5.0))
            .map(|(y, label)| {
                let x = 1142.0_f64.min(1196.0 - text_width(&label, GUIDE_TEXT, 400.0));
                Guide { y: Px(y), x: Px(x), label }
            })
            .collect(),
        _ => Vec::new(),
    };

    // The return on capital and its APR when known; each column as wide as
    // its label or value, spread across the card. Values shrink if they
    // would collide.
    let stat = |label: &str, value: &str| Stat { label: label.to_string(), value: value.to_string(), x: Px(0.0) };
    let mut stats =
        vec![stat("Yesterday", &c.yesterday), stat("Last 7 days", &c.last_7), stat("Last 30 days", &c.last_30)];
    if let Some(r) = &c.returns {
        stats.push(stat("Return yesterday", &r.day));
        stats.push(stat(&r.apr.label, &r.apr.value));
    }
    let widths = |stats: &[Stat], value_size: f64| -> Vec<f64> {
        stats.iter().map(|s| text_width(&s.label, 17.0, 400.0).max(text_width(&s.value, value_size, 600.0))).collect()
    };
    const MIN_GAP: f64 = 28.0;
    let room = 1088.0 - MIN_GAP * (stats.len() - 1) as f64;
    let mut stat_size = 30.0;
    while stat_size > 18.0 && widths(&stats, stat_size).iter().sum::<f64>() > room {
        stat_size -= 1.0;
    }
    let starts = space_between(&widths(&stats, stat_size), 56.0, 1144.0);
    for (s, x) in stats.iter_mut().zip(starts) {
        s.x = Px(x);
    }

    HarvestSvg {
        c,
        font: &FONT,
        logo: &LOGO,
        stamp: c.stamp(),
        hero_size: Px(size),
        hero_y: Px(177.0 + 0.84 * size),
        cur_size: Px(size * 0.55),
        cur_rise: Px(size * 0.55 * 0.62),
        hero_ls: Px(-0.05 * size),
        rank_y: Px(177.0 + 0.95 * size + 22.0 + 47.0),
        furrows: (0..7).map(|i| Px(GROUND + 10.0 + f64::from(i * i) * 3.2 + f64::from(i) * 6.0)).collect(),
        guides,
        stalks,
        today,
        stats,
        stat_size: Px(stat_size),
    }
}

// ── Report: a printed statement on paper ─────────────────────────────────────

struct ReportRow {
    label: &'static str,
    value: String,
    y: Px,
    rule: Px,
    /// The dotted leader between label and value, when there is room.
    leader: Option<(Px, Px)>,
}

#[derive(Template)]
#[template(path = "share_report.svg")]
struct ReportSvg<'a> {
    c: &'a Card,
    font: &'a str,
    logo: &'a str,
    hero_size: Px,
    hero_x: Px,
    hero_y: Px,
    cur_size: Px,
    cur_rise: Px,
    cur_gap: Px,
    hero_ls: Px,
    rank_size: Px,
    rank_y: Px,
    hash_size: Px,
    hash_rise: Px,
    tier_box: Px,
    bars: Vec<Bar>,
    rows: Vec<ReportRow>,
}

fn report(c: &Card) -> ReportSvg<'_> {
    let size = c.hero_size(232.0, 1400.0);
    let rank_size = c.rank.as_ref().map_or(84.0, |r| fit(84.0, 460.0, r.number.chars().count() as f64));
    let tier_box = c.rank.as_ref().and_then(|r| r.tier.as_ref()).map_or(0.0, |t| text_width(t, 24.0, 700.0) + 20.0);
    let rows = [("Yesterday", &c.yesterday), ("Last 7 days", &c.last_7), ("Last 30 days", &c.last_30)]
        .into_iter()
        .enumerate()
        .map(|(i, (label, value))| {
            let top = 410.0 + 57.0 * i as f64;
            let y = top + 38.0;
            let from = 804.0 + text_width(label, 20.0, 400.0) + 10.0;
            let to = 1144.0 - text_width(value, 26.0, 600.0) - 10.0;
            ReportRow {
                label,
                value: value.clone(),
                y: Px(y),
                rule: Px(top + 57.0 - 0.5),
                leader: (to > from).then_some((Px(from), Px(to))),
            }
        })
        .collect();
    ReportSvg {
        c,
        font: &FONT,
        logo: &LOGO,
        hero_size: Px(size),
        hero_x: Px(56.0 - 0.05 * size),
        hero_y: Px(347.0 - (232.0 - size) * 0.72),
        cur_size: Px(size * 0.42),
        cur_rise: Px(size * 0.42 * 0.95),
        cur_gap: Px(size * 0.42 * 0.08),
        hero_ls: Px(-0.045 * size),
        rank_size: Px(rank_size),
        rank_y: Px(164.0 + 0.79 * rank_size),
        hash_size: Px(rank_size * 0.55),
        hash_rise: Px(rank_size * 0.55 * 0.55),
        tier_box: Px(tier_box),
        bars: lay_bars(&c.bars, 56.0, 740.0, 12.0, 553.0, 112.0, 2.0),
        rows,
    }
}

// ── Scenes: the numbers on the left, an artwork on the right ────────────────

#[derive(Template)]
#[template(path = "share_scene.svg")]
struct SceneSvg<'a> {
    c: &'a Card,
    scene: &'a Scene,
    font: &'a str,
    mono: &'a str,
    logo: &'a str,
    stamp: String,
    /// From one sprig to the other, the tier between them.
    tier_width: Px,
    /// Where the rank starts: after the sprigs, or in their place.
    number_x: Px,
    /// Under 1 for a rank that would reach the artwork.
    tag_scale: f64,
    hero_size: Px,
    hero_x: Px,
    hero_y: Px,
    cur_size: Px,
    cur_rise: Px,
    cur_gap: Px,
    facts: Vec<Stat>,
    fact_size: Px,
}

/// How wide `text` is in em in Geist's own figures (the scenes don't set
/// "tnum", and [`text_width`] is for tabular ones), each character followed by
/// `tracking`. Measured from the font at the weights they use; a character it
/// doesn't list counts as 0.7, wider than the letters they show.
fn ems(text: &str, tracking: f64) -> f64 {
    text.chars()
        .map(|c| {
            let advance = match c {
                '0' => 0.680,
                '1' => 0.420,
                '2' | '4' => 0.638,
                '3' => 0.633,
                '5' | '$' => 0.651,
                '6' => 0.611,
                '7' => 0.535,
                '8' => 0.637,
                '9' => 0.614,
                '.' | ',' => 0.220,
                ' ' => 0.233,
                '%' => 0.821,
                'T' => 0.590,
                'o' => 0.609,
                'p' => 0.626,
                '—' => 0.910,
                _ => 0.700,
            };
            advance + tracking
        })
        .sum()
}

fn scene_svg<'a>(scene: &'a Scene, c: &'a Card) -> SceneSvg<'a> {
    // The amount ends at x 640, where the artwork starts to show. Its "$" is
    // set at 76% with a small gap, 0.535 em in all.
    const TRACKING: f64 = -0.044;
    let size = if c.hero_known {
        fit(214.0, 580.0, 0.535 + TRACKING + ems(&c.hero, TRACKING)).floor()
    } else {
        c.hero_size(214.0, 580.0)
    };

    // From x 60 to 740: beside the tag the nearest artwork, the owl's ear,
    // starts at 760.
    const TAG_ROOM: f64 = 680.0;
    let tier_width = c.rank.as_ref().and_then(|r| r.tier.as_ref()).map(|t| 55.0 + (ems(t, 0.0) * 30.0).ceil());
    let number_x = tier_width.map_or(0.0, |w| w + 27.0);
    let tag_width = c.rank.as_ref().map_or(0.0, |r| {
        number_x + ems(&format!("#{}", r.number), 0.0) * 34.0 + 4.0 + ems(&format!(" {}", r.of), 0.0) * 25.0
    });
    let tag_scale = if tag_width > TAG_ROOM { (TAG_ROOM / tag_width * 100.0).floor() / 100.0 } else { 1.0 };

    // An unknown APR is left out, and the others spread over the row.
    let mut facts = vec![("Yesterday", &c.yesterday), ("Last 7 days", &c.last_7), ("Last 30 days", &c.last_30)];
    if let Some(r) = c.returns.as_ref().filter(|r| r.apr.known()) {
        facts.push((&r.apr.label, &r.apr.value));
    }
    const MIN_GAP: f64 = 20.0;
    let column = 690.0 / facts.len() as f64;
    let widest = facts.iter().map(|(_, value)| ems(value, -1.0 / 32.0)).fold(0.0, f64::max);
    let fact_size = fit(32.0, column - MIN_GAP, widest).floor();
    let facts = facts
        .into_iter()
        .enumerate()
        .map(|(i, (label, value))| Stat {
            label: label.to_string(),
            value: value.clone(),
            x: Px(60.0 + column * i as f64),
        })
        .collect();

    SceneSvg {
        c,
        scene,
        font: &FONT,
        mono: &MONO,
        logo: &LOGO,
        stamp: c.stamp(),
        tier_width: Px(tier_width.unwrap_or(0.0)),
        number_x: Px(number_x),
        tag_scale,
        hero_size: Px(size),
        hero_x: Px(60.0 - 0.034 * size),
        hero_y: Px(307.0 + 0.36 * size),
        cur_size: Px(0.76 * size),
        cur_rise: Px(0.1 * size),
        cur_gap: Px(0.04 * size),
        facts,
        fact_size: Px(fact_size),
    }
}

fn render_svg(style: Style, card: &Card) -> askama::Result<String> {
    match style {
        Style::Poster => poster(card).render(),
        Style::Harvest => harvest(card).render(),
        Style::Report => report(card).render(),
    }
}

/// Standard base64 with padding, for the font's data URL.
fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let byte = |i: usize| u32::from(chunk.get(i).copied().unwrap_or(0));
        let n = (byte(0) << 16) | (byte(1) << 8) | byte(2);
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(char::from(ALPHABET[((n >> (18 - 6 * i)) & 63) as usize]));
            } else {
                out.push('=');
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    use super::*;

    const STYLES: [Style; 3] = [Style::Poster, Style::Harvest, Style::Report];

    fn at_0820() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-12-03T08:20:00Z").unwrap().with_timezone(&Utc)
    }

    /// Paid days ending Dec 2, 2026, oldest first.
    fn paid(days: &[Decimal]) -> Paid {
        let last = NaiveDate::from_ymd_opt(2026, 12, 2).unwrap();
        let days: Vec<(NaiveDate, Decimal)> = days
            .iter()
            .enumerate()
            .map(|(i, v)| (last - chrono::Duration::days((days.len() - 1 - i) as i64), *v))
            .collect();
        Paid {
            yesterday: days.last().map(|(_, v)| *v),
            last_7: sum_last_days(&days, 7),
            last_30: sum_last_days(&days, 30),
            start: days.first().map(|(day, _)| *day),
            days,
        }
    }

    fn sample() -> CardData {
        let mut days = vec![dec!(4); 29];
        days.push(dec!(10.92));
        CardData {
            today: Some(dec!(12.48)),
            paid: Some(paid(&days)),
            rank: Some(LpRank::Ranked { rank: 1_284, total: 171_709 }),
            balance: Some(dec!(4512)),
            now: at_0820(),
        }
    }

    fn svgs(d: &CardData) -> Vec<String> {
        let card = Card::new(d);
        STYLES.iter().map(|s| render_svg(*s, &card).unwrap()).collect()
    }

    fn state() -> (crate::engine::test_support::Env, WebState) {
        let env = crate::engine::test_support::env(vec![]);
        let store = crate::creds::CredentialStore::open(env.dir.join("data")).unwrap();
        let state = WebState::new(Arc::new(store), Arc::clone(&env.state));
        (env, state)
    }

    async fn get(state: &WebState, file: &str) -> (StatusCode, Option<String>, Option<String>, String) {
        let res = card(State(state.clone()), Path(file.to_string())).await;
        let header = |name| res.headers().get(name).map(|v| v.to_str().unwrap().to_string());
        let (ct, cc) = (header(header::CONTENT_TYPE), header(header::CACHE_CONTROL));
        let status = res.status();
        let body = axum::body::to_bytes(res.into_body(), 1 << 20).await.unwrap();
        (status, ct, cc, String::from_utf8(body.to_vec()).unwrap())
    }

    #[tokio::test]
    async fn each_style_is_an_uncached_svg_and_any_other_name_is_not_found() {
        let (_env, state) = state();
        for style in ["poster", "harvest", "report"] {
            let (status, ct, cc, body) = get(&state, &format!("{style}.svg")).await;
            assert_eq!(status, StatusCode::OK, "{style}");
            assert_eq!(ct.as_deref(), Some("image/svg+xml"), "{style}");
            assert_eq!(cc.as_deref(), Some("no-store"), "{style}");
            assert!(body.starts_with("<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"1200\" height=\"675\""));
        }
        for file in ["nope.svg", "poster", "poster.png", "Poster.svg", "poster.svg.svg", "..%2Fposter.svg"] {
            let (status, _, _, body) = get(&state, file).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{file}");
            assert!(body.is_empty(), "{file}");
        }
    }

    #[tokio::test]
    async fn the_card_needs_a_login() {
        let (_env, state) = state();
        state.store.set_password("test-password-123").unwrap();
        let app = super::super::router(state);
        let req = Request::builder().uri("/rewards/share/poster.svg").body(Body::empty()).unwrap();
        let res = app.oneshot(req).await.unwrap();
        assert!(res.status().is_redirection(), "got {}", res.status());
        assert_eq!(res.headers().get(header::LOCATION).unwrap(), "/login");
    }

    #[test]
    fn cards_reference_nothing_outside_themselves() {
        let empty = CardData { today: None, paid: None, rank: None, balance: None, now: at_0820() };
        for svg in svgs(&sample()).into_iter().chain(svgs(&empty)) {
            assert!(!svg.contains("foreignObject"));
            assert!(!svg.contains("href"), "no links, <use> or <image> references");
            let body = svg.replacen("xmlns=\"http://www.w3.org/2000/svg\"", "", 1);
            assert!(!body.contains("http"), "no URL other than the SVG namespace");
            let urls: Vec<&str> = body.match_indices("url(").map(|(i, _)| &body[i..i + 9]).collect();
            assert!(urls.iter().all(|u| u.starts_with("url(data:") || u.starts_with("url(#")), "{urls:?}");
            assert!(body.contains("url(data:font/woff2;base64,d09GMg"), "the font is inlined (a woff2 file)");
        }
    }

    #[test]
    fn amounts_show_with_separators_and_cents() {
        let mut days = vec![dec!(0); 30];
        days[29] = dec!(1234.5);
        let d = CardData { today: Some(dec!(1284.9)), paid: Some(paid(&days)), ..sample() };
        for svg in svgs(&d) {
            assert!(svg.contains(">1,284.90</tspan>"), "hero: {svg}");
            assert!(svg.matches(">$1,234.50<").count() >= 3, "yesterday, last 7 and last 30 days");
            assert!(svg.contains("Dec 3, 2026") && svg.contains("08:20 UTC"));
        }
        assert_eq!(dollars(dec!(12345.675)), "$12,345.68", "half away from zero");
        assert_eq!(dollars(dec!(0.37)), "$0.37");
    }

    #[test]
    fn the_hero_and_rank_shrink_to_fit_long_values() {
        let amounts = [dec!(0.37), dec!(12.48), dec!(1284.90), dec!(12345.67)];
        let cards: Vec<Card> = amounts.iter().map(|a| Card::new(&CardData { today: Some(*a), ..sample() })).collect();
        // The amount's width with its letter-spacing (em), plus its smaller "$".
        let hero = |c: &Card, size: f64, weight: f64, cur: f64, spacing: f64| {
            let tracking = spacing * size * c.hero.chars().count() as f64;
            text_width(&c.hero, size, weight) + tracking + text_width("$", size * cur, weight)
        };
        let sizes: Vec<(f64, f64, f64)> =
            cards.iter().map(|c| (poster(c).hero_size.0, harvest(c).hero_size.0, report(c).hero_size.0)).collect();
        for pair in sizes.windows(2) {
            let ((p0, h0, r0), (p1, h1, r1)) = (pair[0], pair[1]);
            assert!(p1 <= p0 && h1 <= h0 && r1 <= r0, "{sizes:?}");
        }
        assert!(sizes[3].0 < sizes[1].0 && sizes[3].1 < sizes[1].1 && sizes[3].2 < sizes[1].2, "{sizes:?}");
        for (c, (p, h, r)) in cards.iter().zip(&sizes) {
            // From where each starts to the green field's edge, the chart, the column rule.
            assert!(hero(c, *p, 800.0, 0.5, -0.055) <= 708.0, "poster's field: {} at {p}px", c.hero);
            assert!(hero(c, *h, 650.0, 0.55, -0.05) <= 556.0, "harvest's column: {} at {h}px", c.hero);
            assert!(hero(c, *r, 200.0, 0.42, -0.045) <= 720.0, "report's column: {} at {r}px", c.hero);
        }
        // The rank's width with its letter-spacing (em), plus its smaller "#".
        let rank_width = |number: &str, size: f64, weight: f64, hash: f64, spacing: f64| {
            let tracking = spacing * size * number.chars().count() as f64;
            text_width(number, size, weight) + tracking + text_width("#", size * hash, weight)
        };
        for rank in [1_284, 171_709, 1_234_567] {
            let c = Card::new(&CardData { rank: Some(LpRank::Ranked { rank, total: 9_999_999 }), ..sample() });
            let number = thousands(rank);
            let p = poster(&c).rank_size.0;
            assert!(rank_width(&number, p, 800.0, 0.6, -0.05) <= 340.0, "{number} at {p}px");
            let r = report(&c).rank_size.0;
            assert!(rank_width(&number, r, 300.0, 0.55, -0.045) <= 340.0, "{number} at {r}px");
        }
    }

    #[test]
    fn an_all_zero_history_draws_flat_bars_and_no_nan() {
        let d = CardData {
            today: Some(dec!(0)),
            paid: Some(paid(&[dec!(0); 30])),
            rank: None,
            balance: Some(dec!(0)),
            now: at_0820(),
        };
        let card = Card::new(&d);
        assert_eq!(card.bars, vec![Some(0.0); 31], "30 days and today");
        assert_eq!(poster(&card).bars.len(), 31);
        assert_eq!(report(&card).bars.len(), 31);
        assert_eq!(harvest(&card).stalks.len(), 31);
        assert!(harvest(&card).guides.is_empty(), "no guide for a zero chart");
        for svg in svgs(&d) {
            // After the inlined font, whose base64 may spell anything.
            let (_, drawing) = svg.split_once("</style>").unwrap();
            for bad in ["NaN", "inf"] {
                assert!(!drawing.contains(bad), "{bad} in {drawing}");
            }
            assert!(svg.contains(">0.00</tspan>"), "today is a known zero");
        }
    }

    #[test]
    fn unknown_payouts_show_dashes_and_no_chart() {
        let d = CardData { paid: None, ..sample() };
        let card = Card::new(&d);
        assert_eq!((card.yesterday.as_str(), card.last_7.as_str(), card.last_30.as_str()), (UNKNOWN, UNKNOWN, UNKNOWN));
        assert!(card.bars.is_empty() && card.returns.is_none());
        assert!(poster(&card).bars.is_empty() && report(&card).bars.is_empty() && harvest(&card).stalks.is_empty());
        for svg in svgs(&d) {
            assert!(!svg.contains("$0.00"), "{svg}");
            assert!(svg.contains(">—<"), "{svg}");
            assert!(svg.contains(">12.48</tspan>"), "today is still known");
        }
        for svg in svgs(&CardData { today: None, ..sample() }) {
            assert!(!svg.contains(">$</tspan>"), "an unknown amount has no dollar sign");
            assert!(svg.contains(">—</text>"));
        }
    }

    #[tokio::test]
    async fn payouts_that_fail_to_load_read_as_unknown_not_zero() {
        // No wallet: the payouts can't load (and nothing touches the network).
        let (_env, state) = state();
        for style in ["poster", "harvest", "report"] {
            let (status, _, _, svg) = get(&state, &format!("{style}.svg")).await;
            assert_eq!(status, StatusCode::OK);
            assert!(!svg.contains("$0.00"), "{style}: {svg}");
            assert!(svg.contains(">—<"), "{style}");
            assert!(svg.contains(">Not ranked yet<"), "{style}: no wallet, no rank");
        }
    }

    #[tokio::test]
    async fn the_card_shows_cached_payouts_and_rank() {
        let (_env, state) = state();
        let wallet = "0x00000000000000000000000000000000000000de";
        state.set_wallet_address(Some(wallet.into()));
        let today = Utc::now().date_naive();
        // Payouts land the day after they were earned; cover both sides of midnight UTC.
        let payouts = [today, today.succ_opt().unwrap()]
            .into_iter()
            .map(|day| {
                serde_json::from_value(serde_json::json!({
                    "timestamp": day.and_hms_opt(0, 0, 10).unwrap().and_utc().timestamp(),
                    "type": "REWARD",
                    "usdc_size": "10.92",
                }))
                .unwrap()
            })
            .collect();
        state.caches.reward_payouts.put(wallet, payouts);
        state.caches.lp_rank.put(wallet, LpRank::Ranked { rank: 1_284, total: 171_709 });
        super::super::shell::seed_balance(&state, wallet, dec!(1000));
        let (_, _, _, svg) = get(&state, "report.svg").await;
        assert!(svg.contains(">$10.92<"), "{svg}");
        // 10.92 / 1000 = 1.092% yesterday, the only paid day: times 365 is 398.6%.
        assert!(svg.contains(">1.09%</tspan> return on capital yesterday<"), "the cached balance: {svg}");
        // The card reads the clock itself. Made after midnight UTC, its
        // yesterday is `today` and the history covers two days of 10.92.
        let (_, stamp) = svg.split_once("report, <tspan font-weight=\"600\" fill=\"#0e1530\">").unwrap();
        let card_day = NaiveDate::parse_from_str(stamp.split('<').next().unwrap(), "%b %-d, %Y").unwrap();
        let covered = (card_day - today).num_days() + 1;
        assert!(svg.contains(&format!(">399%</tspan> {covered}-day APR<")), "{svg}");
        assert!(svg.contains(">1,284</tspan>") && svg.contains(">Top 0.8%<") && svg.contains(">of 171,709 LPs<"));
        assert!(svg.contains(">—</text>"), "today is unknown: no engine and nothing cached");
    }

    #[test]
    fn rank_shows_number_tier_and_field_or_not_ranked_yet() {
        for rank in [LpRank::Ranked { rank: 1_284, total: 171_709 }, LpRank::Outdated { rank: 1_284, total: 171_709 }] {
            for svg in svgs(&CardData { rank: Some(rank.clone()), ..sample() }) {
                assert!(svg.contains(">1,284</tspan>"), "{rank:?}");
                assert!(svg.contains(">Top 0.8%<"), "{rank:?}");
                assert!(svg.contains("of 171,709 LPs<"), "{rank:?}");
                assert!(!svg.contains("Not ranked yet"));
            }
        }
        for rank in [Some(LpRank::NotRanked { total: 171_709 }), None] {
            for svg in svgs(&CardData { rank: rank.clone(), ..sample() }) {
                assert!(svg.contains(">Not ranked yet<"), "{rank:?}");
                assert!(!svg.contains("Top ") && !svg.contains("LPs"), "{rank:?}");
            }
        }
    }

    /// As the Rewards page's rank card: a failed lookup with nothing known
    /// before is "unavailable", not "not ranked".
    #[test]
    fn an_unavailable_rank_says_so() {
        for svg in svgs(&CardData { rank: Some(LpRank::Unavailable), ..sample() }) {
            assert!(svg.contains(">Rank unavailable<"), "{svg}");
            assert!(!svg.contains("Not ranked yet") && !svg.contains("Top ") && !svg.contains("LPs"));
        }
    }

    /// Today's bar (stalk, seedling) is drawn only when today is known: an
    /// unknown today is left out, not drawn as zero.
    #[test]
    fn an_unknown_today_keeps_the_history_and_draws_no_today_mark() {
        let unknown = svgs(&CardData { today: None, ..sample() });
        let zero = svgs(&CardData { today: Some(dec!(0)), ..sample() });
        let [poster_u, harvest_u, report_u] = [&unknown[0], &unknown[1], &unknown[2]];
        let [poster_z, harvest_z, report_z] = [&zero[0], &zero[1], &zero[2]];
        assert_ne!(unknown, zero);

        let black_bars = |s: &str| s.matches("fill=\"#06080c\"/>").count();
        assert_eq!(black_bars(poster_u), 30, "the 30 paid days stay");
        assert_eq!(black_bars(poster_z), 30);
        assert!(poster_z.contains("today so far") && poster_z.contains("fill=\"#ffffff\"/>"));
        assert!(!poster_u.contains("today so far") && !poster_u.contains("fill=\"#ffffff\"/>"), "{poster_u}");
        assert!(poster_u.contains("Daily rewards, last 30 days"), "the history keeps its legend");

        let stalks = |s: &str| s.matches("stroke-linecap=\"round\"").count();
        assert_eq!((stalks(harvest_u), stalks(harvest_z)), (30, 31));
        assert!(harvest_z.contains(">Today<") && harvest_z.contains("<circle"));
        assert!(!harvest_u.contains(">Today<") && !harvest_u.contains("<circle"), "{harvest_u}");

        let green = |s: &str| s.matches("fill=\"#2ebd73\"/>").count();
        assert_eq!(green(report_z), green(report_u) + 1, "today's green bar");
        assert!(report_z.contains(">Today<") && !report_u.contains(">Today<"));
        assert!(report_u.contains(">Nov 3<"), "the axis still dates the history");
    }

    /// A card captures one instant: built at 23:59:59, it stays on that day
    /// even when the cache already holds the next day's numbers.
    #[tokio::test]
    async fn a_card_just_before_midnight_stays_on_its_day() {
        let (_env, state) = state();
        let wallet = "0x00000000000000000000000000000000000000de";
        state.set_wallet_address(Some(wallet.into()));
        // A cached rank, so the card starts no background PolyRewards fetch.
        state.caches.lp_rank.put(wallet, LpRank::Ranked { rank: 7, total: 100 });
        super::super::shell::seed_balance(&state, wallet, dec!(100));
        // A day far from any real "now", so a card that used the clock would fail.
        let now = DateTime::parse_from_rfc3339("2025-06-14T23:59:59Z").unwrap().with_timezone(&Utc);
        // Today (Jun 14) so far, and the next day's, already refreshed.
        state.caches.reward_markets.put("2025-06-14", Arc::new(vec![earning("1.25")]));
        state.caches.reward_markets.put("2025-06-15", Arc::new(vec![earning("9.99")]));
        // Each payout lands just after the midnight that ends its day: Jun 13's
        // on Jun 14, and Jun 14's on Jun 15, after the card's instant.
        let payout = |day: &str, amount: &str| {
            let at = DateTime::parse_from_rfc3339(&format!("{day}T00:00:10Z")).unwrap().timestamp();
            serde_json::from_value(serde_json::json!({ "timestamp": at, "type": "REWARD", "usdc_size": amount }))
                .unwrap()
        };
        state.caches.reward_payouts.put(wallet, vec![payout("2025-06-15", "7.77"), payout("2025-06-14", "2.50")]);

        let card = Card::new(&card_data_at(&state, now).await);
        assert_eq!((card.date.as_str(), card.time.as_str()), ("Jun 14, 2025", "23:59 UTC"));
        assert_eq!(card.hero, "1.25", "Jun 14's earnings, not Jun 15's");
        assert_eq!((card.yesterday.as_str(), card.last_7.as_str()), ("$2.50", "$2.50"), "Jun 14 isn't paid yet");
        assert_eq!(card.first_day, "May 15", "30 days ending Jun 13");
    }

    fn earning(amount: &str) -> polymarket_client_sdk_v2::clob::types::response::UserRewardsEarningResponse {
        let zero = format!("0x{}", "0".repeat(40));
        serde_json::from_value(serde_json::json!({
            "condition_id": format!("0x{:064x}", 1), "question": "Q", "market_slug": "m", "event_slug": "e",
            "image": "", "rewards_max_spread": "3", "rewards_min_size": "50", "market_competitiveness": "1",
            "maker_address": zero, "earning_percentage": "1.5",
            "earnings": [{ "asset_address": zero, "earnings": amount, "asset_rate": "1" }],
        }))
        .unwrap()
    }

    #[test]
    fn guide_labels_are_compact_and_stay_on_the_card() {
        let cases = [(0.25, "$0.25"), (0.5, "$0.50"), (5.0, "$5"), (10.0, "$10"), (2.5, "$2.5"), (250.0, "$250")];
        let more = [(1200.0, "$1.2k"), (2500.0, "$2.5k"), (10000.0, "$10k"), (100_000.0, "$100k"), (2.5e6, "$2.5M")];
        for (v, want) in cases.into_iter().chain(more) {
            assert_eq!(guide_label(v), want, "{v}");
        }
        for top in [dec!(9.5), dec!(1234.56), dec!(123456.78), dec!(9876543.21)] {
            let mut days = vec![top / dec!(3); 30];
            days[10] = top;
            let card = Card::new(&CardData { paid: Some(paid(&days)), ..sample() });
            let h = harvest(&card);
            assert!(!h.guides.is_empty(), "{top}");
            for g in &h.guides {
                assert!(g.x.0 + text_width(&g.label, 15.0, 400.0) <= 1196.0, "{} clips at {top}", g.label);
            }
        }
    }

    #[test]
    fn cent_charts_get_whole_cent_guides() {
        for (max, want) in [(0.012, "$0.01"), (0.06, "$0.05"), (0.065, "$0.05"), (0.3, "$0.20")] {
            let step = guide_step(max).unwrap_or_else(|| panic!("no guide for {max}"));
            assert_eq!(guide_label(step), want, "{max}");
        }
    }

    #[test]
    fn a_sub_cent_chart_has_no_guides() {
        let mut days = vec![dec!(0.001); 30];
        days[29] = dec!(0.004);
        let d = CardData { today: Some(dec!(0.002)), paid: Some(paid(&days)), ..sample() };
        assert!(harvest(&Card::new(&d)).guides.is_empty());
        assert!(!svgs(&d)[1].contains("fill=\"#4d5664\">$0"), "no guide label under a cent");
    }

    /// The judge's case: highest day $10 and today $4.00 put the $5 guide's
    /// label (y 360) on the "Today" label (y 361); that guide is left out.
    #[test]
    fn a_guide_beside_the_today_label_is_left_out() {
        let mut days = vec![dec!(3); 30];
        days[5] = dec!(10);
        let card = Card::new(&CardData { today: Some(dec!(4)), paid: Some(paid(&days)), ..sample() });
        let labels: Vec<String> = harvest(&card).guides.into_iter().map(|g| g.label).collect();
        assert_eq!(labels, vec!["$10"]);
        let svg = render_svg(Style::Harvest, &card).unwrap();
        assert!(!svg.contains(">$5<") && svg.matches("stroke-dasharray").count() == 1, "{svg}");
    }

    /// Log in through the real router: the session cookie.
    async fn login(app: &axum::Router, password: &str) -> String {
        let res = app.clone().oneshot(Request::builder().uri("/login").body(Body::empty()).unwrap()).await.unwrap();
        let cookie = res.headers()[header::SET_COOKIE].to_str().unwrap().split(';').next().unwrap().to_string();
        let html = String::from_utf8(axum::body::to_bytes(res.into_body(), 1 << 20).await.unwrap().to_vec()).unwrap();
        let (_, after) = html.split_once("name=\"csrf\" value=\"").unwrap();
        let csrf = after.split_once('"').unwrap().0;
        let req = Request::builder()
            .method("POST")
            .uri("/login")
            .header(header::COOKIE, &cookie)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(format!("csrf={csrf}&password={password}")))
            .unwrap();
        let res = app.clone().oneshot(req).await.unwrap();
        assert!(res.status().is_redirection(), "login: {}", res.status());
        res.headers()
            .get(header::SET_COOKIE)
            .map_or(cookie, |c| c.to_str().unwrap().split(';').next().unwrap().to_string())
    }

    #[tokio::test]
    async fn the_router_serves_cards_with_a_cache_buster_and_nothing_else() {
        let (_env, state) = state();
        state.store.set_password("test-password-123").unwrap();
        let app = super::super::router(state);
        let cookie = login(&app, "test-password-123").await;
        let get = |uri: &str| {
            let req = Request::builder().uri(uri).header(header::COOKIE, &cookie).body(Body::empty()).unwrap();
            app.clone().oneshot(req)
        };
        let res = get("/rewards/share/poster.svg?t=123").await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(res.headers()[header::CONTENT_TYPE], "image/svg+xml");
        assert_eq!(res.headers()[header::CACHE_CONTROL], "no-store");
        let body = axum::body::to_bytes(res.into_body(), 1 << 20).await.unwrap();
        assert!(body.starts_with(b"<svg xmlns=\"http://www.w3.org/2000/svg\""));
        for uri in ["/rewards/share/Poster.svg", "/rewards/share/..%2Fposter.svg", "/rewards/share/poster.svg%2F"] {
            assert_eq!(get(uri).await.unwrap().status(), StatusCode::NOT_FOUND, "{uri}");
        }
    }

    /// Paid days ending Dec 2, yesterday paying `yesterday`.
    fn paid_yesterday(yesterday: Decimal) -> Paid {
        let mut days = vec![dec!(3); 30];
        days[29] = yesterday;
        paid(&days)
    }

    #[test]
    fn return_on_capital_is_yesterdays_payout_over_the_balance() {
        let d = CardData { paid: Some(paid_yesterday(dec!(33.2))), balance: Some(dec!(10000)), ..sample() };
        let card = Card::new(&d);
        let r = card.returns.as_ref().unwrap();
        // 33.20 / 10,000 = 0.332% yesterday. The last 7 days paid 51.20, 7.31
        // a day: times 365 is 26.7%.
        assert_eq!((r.day.as_str(), r.apr.value.as_str()), ("0.33%", "27%"));
        let s = svgs(&d);
        assert!(s[0].contains(">0.33%</tspan><tspan> return on capital yesterday</tspan>"), "{}", s[0]);
        assert!(s[0].contains(">27%</tspan><tspan> 7-day APR</tspan>"), "{}", s[0]);
        assert!(s[1].contains(">Return yesterday<") && s[1].contains(">0.33%</text>"), "{}", s[1]);
        assert!(s[1].contains(">7-day APR<") && s[1].contains(">27%</text>"), "{}", s[1]);
        assert!(s[2].contains(">0.33%</tspan> return on capital yesterday<"), "{}", s[2]);
        assert!(s[2].contains(">27%</tspan> 7-day APR<"), "{}", s[2]);
    }

    #[test]
    fn a_recorded_zero_payout_is_a_zero_return() {
        let d = CardData { paid: Some(paid_yesterday(dec!(0))), balance: Some(dec!(4512)), ..sample() };
        let r = Card::new(&d).returns.unwrap();
        // The days before it paid 3 each: 18 over 7 days on 4,512 is 20.8%.
        assert_eq!((r.day.as_str(), r.apr.value.as_str()), ("0.00%", "21%"));
    }

    #[test]
    fn return_on_capital_hides_until_yesterday_is_paid_and_with_no_balance() {
        let unpaid = Paid { yesterday: None, ..paid_yesterday(dec!(0)) };
        let hidden = [
            ("yesterday not paid yet", CardData { paid: Some(unpaid), ..sample() }),
            ("payouts unknown", CardData { paid: None, ..sample() }),
            ("balance unknown", CardData { balance: None, ..sample() }),
            ("no balance", CardData { balance: Some(dec!(0)), ..sample() }),
            ("negative balance", CardData { balance: Some(dec!(-5)), ..sample() }),
        ];
        for (why, d) in hidden {
            let card = Card::new(&d);
            assert!(card.returns.is_none(), "{why}");
            let p = poster(&card);
            assert!(p.foot.is_empty(), "{why}");
            assert_eq!(p.rows_top, Px(633.0 - 180.0 - 1.0), "{why}: the ledger moves down to the foot");
            assert_eq!(harvest(&card).stats.len(), 3, "{why}");
            for svg in svgs(&d) {
                let (_, drawing) = svg.split_once("</style>").unwrap();
                for gone in ["return on capital", "Return yesterday", "APR"] {
                    assert!(!drawing.contains(gone), "{why}: {gone} in {drawing}");
                }
            }
        }
    }

    #[test]
    fn returns_read_to_the_hundredth_and_aprs_to_the_whole_percent() {
        assert_eq!(percent(dec!(0.325)), "0.33%", "half away from zero");
        assert_eq!(percent(dec!(0)), "0.00%");
        assert_eq!(percent(dec!(0.004)), "<0.01%", "a positive return never reads as none");
        assert_eq!(percent(dec!(0.005)), "0.01%");
        assert_eq!(percent(dec!(1234.567)), "1,234.57%");
        let cases = [
            (dec!(121.18), "121%"),
            (dec!(1234.4), "1,234%"),
            (dec!(1234567.5), "1,234,568%"),
            (dec!(10), "10%"),
            (dec!(9.96), "10%"),
            (dec!(9.94), "9.9%"),
            (dec!(4.54), "4.5%"),
            (dec!(0.05), "0.1%"),
            (dec!(0.04), "<0.1%"),
            (dec!(0), "0.0%"),
        ];
        for (pct, want) in cases {
            assert_eq!(apr(pct).as_deref(), Some(want), "{pct}");
        }
        let tiny = Returns::new(&paid(&[dec!(0.01)]), dec!(1000)).unwrap();
        assert_eq!((tiny.day.as_str(), tiny.apr.value.as_str()), ("<0.01%", "0.4%"));
    }

    #[test]
    fn no_card_shows_a_30_day_return() {
        for svg in svgs(&sample()) {
            let (_, drawing) = svg.split_once("</style>").unwrap();
            for gone in ["return on capital, last 30 days", "Return on capital, 30 days", "a day on average", "% a day"]
            {
                assert!(!drawing.contains(gone), "{gone}: {drawing}");
            }
        }
    }

    #[test]
    fn no_card_mentions_resting_capital() {
        for d in [sample(), CardData { balance: None, ..sample() }] {
            for svg in svgs(&d) {
                let (_, drawing) = svg.split_once("</style>").unwrap();
                for gone in ["resting", "Capital", "bids", "markets", "yield", "7-day yield", "$4,512"] {
                    assert!(!drawing.contains(gone), "{gone}: {drawing}");
                }
            }
        }
    }

    #[test]
    fn every_value_is_escaped() {
        let mut card = Card::new(&sample());
        card.date = "<b>Dec & 3</b>".into();
        card.returns =
            Some(Returns { day: "<script>".into(), apr: Apr { value: "<em>1%".into(), label: "7-day <u>APR".into() } });
        for style in STYLES {
            let svg = render_svg(style, &card).unwrap();
            let (_, drawing) = svg.split_once("</style>").unwrap();
            assert!(!drawing.contains("<b>") && !drawing.contains("<script>"), "{style:?} {drawing}");
            assert!(drawing.contains("&#60;b&#62;Dec &#38; 3&#60;/b&#62;"), "{style:?} {drawing}");
            assert!(drawing.contains("&#60;script&#62;"), "{style:?} {drawing}");
            assert!(!drawing.contains("<em>") && !drawing.contains("<u>"), "{style:?} {drawing}");
            assert!(drawing.contains("&#60;em&#62;1%"), "{style:?} {drawing}");
            assert!(drawing.contains("&#60;u&#62;APR"), "{style:?} {drawing}");
        }
    }

    /// Long amounts, a seven-digit rank and a cent of balance (a six-digit return).
    fn long_values() -> CardData {
        let mut days = vec![dec!(98765.43); 30];
        days[29] = dec!(1092.37);
        CardData {
            today: Some(dec!(12345678.90)),
            paid: Some(paid(&days)),
            rank: Some(LpRank::Ranked { rank: 1_234_567, total: 9_999_999 }),
            balance: Some(dec!(0.01)),
            now: DateTime::parse_from_rfc3339("2026-09-30T23:59:00Z").unwrap().with_timezone(&Utc),
        }
    }

    /// The site's address sits in each header beside the wordmark, clear of it
    /// and of the date, whatever the card shows.
    #[test]
    fn every_card_names_the_site_beside_the_wordmark() {
        const SITE: &str = "polyfarmer.xyz";
        let site_x = |svg: &str| -> f64 {
            let (before, _) = svg.split_once(&format!(">{SITE}</text>")).unwrap();
            let tag = &before[before.rfind("<text x=\"").unwrap() + 9..];
            tag.split('"').next().unwrap().parse().unwrap()
        };
        // Per style: the wordmark (x, size, weight, letter-spacing), the
        // address (size, weight), and where the header's other text begins.
        let header_right = |card: &Card, style| match style {
            // The green field's right margin; the date is in the dark panel.
            Style::Poster => 716.0,
            Style::Harvest => 1144.0 - text_width(&card.stamp(), 20.0, 400.0),
            Style::Report => 1144.0 - text_width(&format!("Liquidity rewards report, {}", card.stamp()), 18.0, 600.0),
        };
        let wordmark_end = |style| {
            let (x, size, weight, spacing) = match style {
                Style::Poster => (110.0, 30.0, 700.0, -0.6),
                Style::Harvest => (114.0, 28.0, 600.0, -0.28),
                Style::Report => (106.0, 26.0, 700.0, -0.52),
            };
            x + text_width("Polyfarmer", size, weight) + spacing * 10.0
        };
        let site_size = |style| match style {
            Style::Poster => (17.0, 500.0),
            Style::Harvest => (17.0, 400.0),
            Style::Report => (16.0, 450.0),
        };
        let cases = [sample(), CardData { balance: None, ..sample() }, long_values()];
        for d in cases {
            let card = Card::new(&d);
            for style in STYLES {
                let svg = render_svg(style, &card).unwrap();
                assert_eq!(svg.matches(SITE).count(), 1, "{style:?}");
                let x = site_x(&svg);
                let (size, weight) = site_size(style);
                assert!(x > wordmark_end(style) + 8.0, "{style:?}: {x}");
                assert!(x + text_width(SITE, size, weight) + 16.0 < header_right(&card, style), "{style:?}: {x}");
            }
        }
    }

    #[test]
    fn the_logo_is_the_favicons_mark() {
        assert!(LOGO.starts_with("<rect") && LOGO.contains("#2ebd73") && LOGO.contains("#4a6cf7"), "{}", *LOGO);
        assert!(!LOGO.contains("<svg") && !LOGO.contains("</svg>"));
    }

    #[test]
    fn base64_matches_the_standard_alphabet_with_padding() {
        let cases =
            [("", ""), ("f", "Zg=="), ("fo", "Zm8="), ("foo", "Zm9v"), ("foob", "Zm9vYg=="), ("\u{ff}", "w78=")];
        for (raw, want) in cases {
            assert_eq!(base64(raw.as_bytes()), want, "{raw:?}");
        }
        assert_eq!(base64(&[0xfb, 0xff, 0xbf]), "+/+/");
    }

    #[test]
    fn long_text_wraps_or_spreads_within_its_column() {
        // A balance of a cent: a return of over a hundred thousand percent.
        let card = Card::new(&CardData { balance: Some(dec!(0.01)), ..sample() });
        let r = card.returns.as_ref().unwrap();
        assert_eq!((r.day.as_str(), r.apr.value.as_str()), ("109,200.00%", "18,208,286%"));
        let p = poster(&card);
        assert!(p.foot.len() >= 2, "each figure starts a line");
        for (_, line) in &p.foot {
            let width: f64 = line.iter().map(|s| text_width(&s.text, 16.0, if s.bold { 600.0 } else { 400.0 })).sum();
            assert!(width <= 345.0, "{width}");
        }
        let h = harvest(&card);
        assert!(h.stats.windows(2).all(|w| w[0].x.0 < w[1].x.0), "columns in order");
        assert!(h.stats.last().is_some_and(|s| s.x.0 < 1144.0));
    }

    fn payout(day: NaiveDate, amount: Decimal) -> DailyPayout {
        DailyPayout {
            earned_day: day,
            paid_at: (day + chrono::Duration::days(1)).and_hms_opt(0, 5, 0).unwrap().and_utc(),
            amount,
        }
    }

    #[test]
    fn the_daily_summary_uses_the_cards_numbers_and_formats() {
        let dec2 = NaiveDate::from_ymd_opt(2026, 12, 2).unwrap();
        let days_ago = |n| dec2 - chrono::Duration::days(n);
        let payouts = [
            payout(dec2, dec!(14.79)),
            payout(days_ago(2), dec!(242.28)),
            payout(days_ago(22), dec!(129.67)),
            payout(days_ago(30), dec!(1000)),
        ];
        let rank = LpRank::Ranked { rank: 5_893, total: 150_000 };
        assert_eq!(
            daily_summary(&payouts, dec2, Some(dec!(4460)), Some(&rank)).unwrap(),
            "Daily rewards · Dec 2: $14.79 · last 7 days $257.07 · last 30 days $386.74 · \
             0.33% return on capital (301% 7-day APR) · rank #5,893 (Top 4%)"
        );
        let plain = "Daily rewards · Dec 2: $14.79 · last 7 days $257.07 · last 30 days $386.74";
        for (balance, rank) in [
            (None, None),
            (Some(Decimal::ZERO), Some(LpRank::NotRanked { total: 150_000 })),
            (None, Some(LpRank::Unavailable)),
        ] {
            assert_eq!(daily_summary(&payouts, dec2, balance, rank.as_ref()).unwrap(), plain, "{balance:?} {rank:?}");
        }
        let outdated = LpRank::Outdated { rank: 900, total: 150_000 };
        assert!(daily_summary(&payouts, dec2, None, Some(&outdated)).unwrap().ends_with(" · rank #900 (Top 1000)"));
    }

    #[test]
    fn the_daily_summary_fields_have_the_texts_numbers() {
        let dec2 = NaiveDate::from_ymd_opt(2026, 12, 2).unwrap();
        let days_ago = |n| dec2 - chrono::Duration::days(n);
        let payouts =
            [payout(dec2, dec!(14.79)), payout(days_ago(2), dec!(242.28)), payout(days_ago(22), dec!(129.67))];
        let rank = LpRank::Ranked { rank: 5_893, total: 150_000 };
        let field = |name: &str, value: &str| (name.to_string(), value.to_string());
        let three =
            vec![field("Yesterday", "$14.79"), field("Last 7 days", "$257.07"), field("Last 30 days", "$386.74")];

        let (title, fields) = daily_summary_fields(&payouts, dec2, Some(dec!(4460)), Some(&rank)).unwrap();
        assert_eq!(title, "Daily rewards · Dec 2");
        let mut six = three.clone();
        six.extend([
            field("Daily return", "0.33% (301% 7-day APR)"),
            field("Balance", "$4,460.00"),
            field("Rank", "#5,893 (Top 4%)"),
        ]);
        assert_eq!(fields, six);

        for rank in [None, Some(LpRank::NotRanked { total: 150_000 }), Some(LpRank::Unavailable)] {
            let (title, fields) = daily_summary_fields(&payouts, dec2, None, rank.as_ref()).unwrap();
            assert_eq!((title.as_str(), &fields), ("Daily rewards · Dec 2", &three), "{rank:?}");
        }
        // An empty balance is known, but makes no return.
        let (_, fields) = daily_summary_fields(&payouts, dec2, Some(Decimal::ZERO), None).unwrap();
        assert_eq!(fields.len(), 4);
        assert_eq!(fields.last(), Some(&field("Balance", "$0.00")));
        let outdated = LpRank::Outdated { rank: 900, total: 150_000 };
        let (_, fields) = daily_summary_fields(&payouts, dec2, None, Some(&outdated)).unwrap();
        assert_eq!(fields.last(), Some(&field("Rank", "#900 (Top 1000)")));
        assert_eq!(daily_summary_fields(&[], dec2, Some(dec!(100)), Some(&rank)), None, "not paid yet");
    }

    #[test]
    fn no_daily_summary_before_the_days_payout_lands() {
        let dec2 = NaiveDate::from_ymd_opt(2026, 12, 2).unwrap();
        let older = [payout(dec2 - chrono::Duration::days(1), dec!(5))];
        assert_eq!(daily_summary(&older, dec2, Some(dec!(100)), None), None);
        assert_eq!(daily_summary(&[], dec2, None, None), None);
        // A payout of zero landed: it is a day like any other.
        let zero = [payout(dec2, Decimal::ZERO)];
        assert!(daily_summary(&zero, dec2, None, None).unwrap().starts_with("Daily rewards · Dec 2: $0.00 ·"));
    }

    /// Payouts earned `n` days before Dec 2 (0 is Dec 2), as `Paid` ending Dec 2.
    fn paid_ago(days: &[(i64, Decimal)]) -> Paid {
        let dec2 = NaiveDate::from_ymd_opt(2026, 12, 2).unwrap();
        let payouts: Vec<DailyPayout> =
            days.iter().map(|(ago, amount)| payout(dec2 - chrono::Duration::days(*ago), *amount)).collect();
        Paid::from_payouts(&payouts, dec2)
    }

    fn values(r: &Returns) -> (&str, &str) {
        (r.apr.value.as_str(), r.apr.label.as_str())
    }

    #[test]
    fn the_apr_averages_the_last_7_days() {
        // 10 a day for the last 7 days, 2 a day for the 23 before, and an
        // older payout that starts the history.
        let days: Vec<(i64, Decimal)> =
            (0..30).map(|ago| (ago, if ago < 7 { dec!(10) } else { dec!(2) })).chain([(40, dec!(99))]).collect();
        let r = Returns::new(&paid_ago(&days), dec!(1000)).unwrap();
        // 70 / 7 / 1,000 x 365 = 365%; the older days don't count.
        assert_eq!(values(&r), ("365%", "7-day APR"));
        assert_eq!(r.day, "1.00%", "the daily return stays yesterday's");
    }

    #[test]
    fn a_history_under_7_days_averages_the_days_it_covers() {
        let p = paid_ago(&[(3, dec!(1)), (2, dec!(2)), (1, dec!(3)), (0, dec!(4))]);
        let r = Returns::new(&p, dec!(1000)).unwrap();
        // 10 / 4 / 1,000 x 365 = 91.25%.
        assert_eq!(values(&r), ("91%", "4-day APR"));
        let d = CardData { paid: Some(p), balance: Some(dec!(1000)), ..sample() };
        let s = svgs(&d);
        assert!(s[0].contains(">91%</tspan><tspan> 4-day APR</tspan>"), "{}", s[0]);
        assert!(s[1].contains(">4-day APR<") && s[1].contains(">91%</text>"), "{}", s[1]);
        assert!(s[2].contains(">91%</tspan> 4-day APR<"), "{}", s[2]);
        for svg in &s {
            assert!(!svg.contains("7-day APR") && !svg.contains("30-day"), "{svg}");
        }
    }

    #[test]
    fn the_windows_fill_as_the_history_grows() {
        for covered in 1..=31_i64 {
            let days: Vec<(i64, Decimal)> = (0..covered).map(|ago| (ago, dec!(1))).collect();
            let r = Returns::new(&paid_ago(&days), dec!(365)).unwrap();
            // 1 a day on 365 is 100% a year, whatever the window.
            let want_days = covered.min(7);
            assert_eq!((r.apr.value.as_str(), r.apr.label.clone()), ("100%", format!("{want_days}-day APR")));
        }
    }

    #[test]
    fn a_day_without_a_payout_inside_the_history_counts_as_zero() {
        // Paid 6 days ago and yesterday only: 14 over 7 days, not over 2.
        let r = Returns::new(&paid_ago(&[(6, dec!(7)), (0, dec!(7))]), dec!(1000)).unwrap();
        assert_eq!(values(&r), ("73%", "7-day APR"));
        // A history that starts earlier changes nothing inside the week.
        let r = Returns::new(&paid_ago(&[(29, dec!(0)), (6, dec!(7)), (0, dec!(7))]), dec!(1000)).unwrap();
        assert_eq!(values(&r), ("73%", "7-day APR"));
    }

    #[test]
    fn payouts_of_zero_make_a_zero_apr() {
        let days: Vec<(i64, Decimal)> = (0..30).map(|ago| (ago, dec!(0))).collect();
        let r = Returns::new(&paid_ago(&days), dec!(1000)).unwrap();
        assert_eq!(values(&r), ("0.0%", "7-day APR"));
    }

    #[test]
    fn no_apr_without_a_balance_or_a_covered_day() {
        let p = paid_ago(&[(1, dec!(5)), (0, dec!(5))]);
        for balance in [dec!(0), dec!(-1)] {
            assert!(Returns::new(&p, balance).is_none(), "{balance}");
        }
        let d = CardData { paid: Some(paid_ago(&[(1, dec!(5)), (0, dec!(5))])), balance: None, ..sample() };
        assert!(Card::new(&d).returns.is_none());
        let no_history = Paid { start: None, ..paid_ago(&[(0, dec!(5))]) };
        assert_eq!(no_history.covered(7), 0);
        assert!(Returns::new(&no_history, dec!(1000)).is_none());
        // Yesterday not paid yet: no return and no APR, though older days paid.
        assert!(Returns::new(&paid_ago(&[(2, dec!(5)), (1, dec!(5))]), dec!(1000)).is_none());
    }

    #[test]
    fn every_card_labels_its_apr_and_keeps_it_inside() {
        let short = paid_ago(&[(3, dec!(1)), (0, dec!(4))]);
        let cases = [
            sample(),
            CardData { paid: Some(short), ..sample() },
            long_values(),
            CardData { rank: None, ..long_values() },
        ];
        for d in cases {
            let card = Card::new(&d);
            let r = card.returns.as_ref().unwrap();
            for svg in svgs(&d) {
                assert!(svg.contains(&format!("{}<", r.apr.label)), "{svg}");
                assert!(!svg.contains("at that rate") && !svg.contains("> APR"), "every APR names its window");
            }

            // Poster: each line in the dark panel, and the ledger below the rank.
            let p = poster(&card);
            assert!(p.foot.len() >= 2, "each figure starts a line");
            for (y, line) in &p.foot {
                let width: f64 =
                    line.iter().map(|s| text_width(&s.text, 16.0, if s.bold { 600.0 } else { 400.0 })).sum();
                assert!(width <= 345.0 && y.0 <= 640.0, "{width} at {y}");
            }
            assert!(p.rows_top.0 >= p.tier_y.0 + 30.0, "ledger {} under the tier at {}", p.rows_top, p.tier_y);

            // Harvest: the columns don't touch and end inside the card.
            let h = harvest(&card);
            let size = h.stat_size.0;
            let ends: Vec<(f64, f64)> = h
                .stats
                .iter()
                .map(|s| {
                    let w = text_width(&s.label, 17.0, 400.0).max(text_width(&s.value, size, 600.0));
                    (s.x.0, s.x.0 + w)
                })
                .collect();
            for pair in ends.windows(2) {
                assert!(pair[0].1 + 16.0 <= pair[1].0, "{ends:?}");
            }
            assert!(ends.last().is_some_and(|(_, end)| *end <= 1146.0), "{ends:?}");

            // Report: the footer's two sides don't meet.
            let left = 56.0 + text_width(&format!("{} return on capital yesterday", r.day), 17.0, 450.0);
            let right = 1144.0 - text_width(&format!("{} {}", r.apr.value, r.apr.label), 17.0, 450.0);
            assert!(left + 24.0 <= right, "{left} {right}");
        }
    }

    /// Only the 7-day APR is shown, even with a longer history.
    #[test]
    fn no_card_or_summary_shows_a_30_day_apr() {
        let days: Vec<(i64, Decimal)> = (0..40).map(|ago| (ago, dec!(3))).collect();
        let d = CardData { paid: Some(paid_ago(&days)), ..sample() };
        for svg in svgs(&d).into_iter().chain(svgs(&sample())) {
            let (_, drawing) = svg.split_once("</style>").unwrap();
            assert!(drawing.contains("7-day APR") && !drawing.contains("30-day"), "{drawing}");
        }
        let dec2 = NaiveDate::from_ymd_opt(2026, 12, 2).unwrap();
        let payouts: Vec<DailyPayout> =
            (0..40).map(|ago| payout(dec2 - chrono::Duration::days(ago), dec!(3))).collect();
        let text = daily_summary(&payouts, dec2, Some(dec!(1000)), None).unwrap();
        assert!(text.contains("(110% 7-day APR)") && !text.contains("30-day"), "{text}");
        let (_, fields) = daily_summary_fields(&payouts, dec2, Some(dec!(1000)), None).unwrap();
        assert!(fields.iter().all(|(name, value)| !name.contains("30-day") && !value.contains("30-day")), "{fields:?}");
        assert!(fields.contains(&("Daily return".to_string(), "0.30% (110% 7-day APR)".to_string())), "{fields:?}");
    }

    // ── Money too old to show ────────────────────────────────────────────────

    /// Short, so `ago` never reaches back past boot (Windows counts an
    /// `Instant` from boot, and a fresh CI runner may not be up for long).
    const TTL: std::time::Duration = std::time::Duration::from_secs(10);

    type Entries = Arc<Vec<polymarket_client_sdk_v2::clob::types::response::UserRewardsEarningResponse>>;

    /// A card's state at `now` whose caches hold today's earnings of 1.25 and
    /// `0xabc`'s payouts (2.50 yesterday), read long enough ago (past 4 TTLs)
    /// that they are too old to show, as after hours away.
    fn state_with_old_money(now: DateTime<Utc>) -> (crate::engine::test_support::Env, WebState) {
        let (env, mut state) = state();
        state.caches = Arc::new(super::super::state::Caches {
            reward_markets: Arc::new(crate::cache::TtlCache::new(TTL)),
            reward_payouts: Arc::new(crate::cache::TtlCache::new(TTL)),
            ..Default::default()
        });
        let long_ago = std::time::Instant::now().checked_sub(TTL * 5).unwrap();
        let today = now.date_naive();
        state.caches.reward_markets.put_at(&today.to_string(), Arc::new(vec![earning("1.25")]), long_ago);
        state.caches.reward_payouts.put_at("0xabc", payouts_landed(today, "2.50"), long_ago);
        (env, state)
    }

    /// Yesterday's payout of `amount`, landed on `today`.
    fn payouts_landed(today: NaiveDate, amount: &str) -> Vec<Activity> {
        let at = today.and_hms_opt(0, 0, 10).unwrap().and_utc().timestamp();
        vec![serde_json::from_value(serde_json::json!({ "timestamp": at, "type": "REWARD", "usdc_size": amount }))
            .unwrap()]
    }

    /// The card at `now` with today's entries and `0xabc`'s payouts read
    /// with these fetches.
    async fn card_reading<T, TFut, P, PFut>(state: &WebState, now: DateTime<Utc>, today: T, payouts: P) -> Card
    where
        T: Fn() -> TFut,
        TFut: Future<Output = eyre::Result<Entries>> + Send + 'static,
        P: Fn() -> PFut,
        PFut: Future<Output = eyre::Result<Vec<Activity>>> + Send + 'static,
    {
        Card::new(&card_data_from(state, now, Some(today), Some(("0xabc".to_string(), payouts))).await)
    }

    /// Hours away, then Polymarket fails: the card shows neither today's
    /// earnings nor the payouts read hours ago, as the Overview doesn't.
    #[tokio::test(start_paused = true)]
    async fn a_card_never_shows_money_too_old_to_show_when_its_reads_fail() {
        let now = Utc::now();
        let (_env, state) = state_with_old_money(now);
        let card = card_reading(
            &state,
            now,
            || async { Err::<Entries, _>(eyre::eyre!("Polymarket is down")) },
            || async { Err::<Vec<Activity>, _>(eyre::eyre!("Polymarket is down")) },
        )
        .await;
        assert_eq!(card.hero, UNKNOWN, "not the 1.25 read hours ago");
        assert_eq!((card.yesterday.as_str(), card.last_7.as_str()), (UNKNOWN, UNKNOWN), "not the old payouts");
        assert!(card.returns.is_none());
    }

    /// Hours away: a card waits a moment for the new numbers on their way,
    /// and shows them rather than the old ones.
    #[tokio::test(start_paused = true)]
    async fn a_card_waits_briefly_for_new_money_and_shows_it() {
        let now = Utc::now();
        let (_env, state) = state_with_old_money(now);
        let today = now.date_naive();
        let card = card_reading(
            &state,
            now,
            || async {
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                Ok::<Entries, eyre::Report>(Arc::new(vec![earning("3.75")]))
            },
            move || async move {
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                Ok::<_, eyre::Report>(payouts_landed(today, "4.20"))
            },
        )
        .await;
        assert_eq!(card.hero, "3.75");
        assert_eq!(card.yesterday, "$4.20");
    }

    /// Reads that never answer hold a card up only briefly (today's worst
    /// case, the payouts' time limit, is 30 s): then it shows "—" for them,
    /// never the old numbers.
    #[tokio::test(start_paused = true)]
    async fn a_card_waits_only_briefly_for_reads_that_never_answer() {
        let now = Utc::now();
        let (_env, state) = state_with_old_money(now);
        let made = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            card_reading(
                &state,
                now,
                std::future::pending::<eyre::Result<Entries>>,
                std::future::pending::<eyre::Result<Vec<Activity>>>,
            ),
        )
        .await;
        let Ok(card) = made else {
            panic!("the card waited 10 s for reads that never answer");
        };
        assert_eq!((card.hero.as_str(), card.yesterday.as_str()), (UNKNOWN, UNKNOWN));
    }

    /// One card after hours away, with each read taking as long as given:
    /// the card and how long it took.
    async fn card_with_slow_reads(
        state: &WebState,
        now: DateTime<Utc>,
        (earned, paid, balance): (Duration, Duration, Duration),
    ) -> (Card, Duration) {
        // The balance's own fetch asks the network. One already on its way
        // stands in for it, as a key is never fetched twice at once.
        state.set_wallet_address(Some(WALLET.into()));
        super::super::shell::seed_slow_balance(state, WALLET, dec!(1000), balance);
        let today = now.date_naive();
        let asked = tokio::time::Instant::now();
        let card = card_reading(
            state,
            now,
            move || async move {
                tokio::time::sleep(earned).await;
                Ok::<Entries, eyre::Report>(Arc::new(vec![earning("3.75")]))
            },
            move || async move {
                tokio::time::sleep(paid).await;
                Ok::<_, eyre::Report>(payouts_landed(today, "4.20"))
            },
        )
        .await;
        (card, asked.elapsed())
    }

    const WALLET: &str = "0x00000000000000000000000000000000000000de";

    /// Today's amount and the payouts are what the card is about, so it waits
    /// for them. The balance only feeds the APR: a slow one is left out, and
    /// is there for the next card.
    #[tokio::test(start_paused = true)]
    async fn a_slow_balance_does_not_hold_the_card_but_slow_rewards_do() {
        const AT_ONCE: Duration = Duration::ZERO;
        const SLOW: Duration = Duration::from_secs(3);
        let now = Utc::now();

        for reads in [(SLOW, AT_ONCE, AT_ONCE), (AT_ONCE, SLOW, AT_ONCE)] {
            let (_env, state) = state_with_old_money(now);
            let (card, took) = card_with_slow_reads(&state, now, reads).await;
            assert!(took >= SLOW, "waits for {reads:?}: {took:?}");
            assert_eq!((card.hero.as_str(), card.yesterday.as_str()), ("3.75", "$4.20"), "{reads:?}");
            assert!(card.returns.is_some(), "{reads:?}");
        }

        let (_env, state) = state_with_old_money(now);
        let (card, took) = card_with_slow_reads(&state, now, (AT_ONCE, AT_ONCE, SLOW)).await;
        assert!(took <= Duration::from_millis(500), "held by the balance alone: {took:?}");
        assert_eq!((card.hero.as_str(), card.yesterday.as_str()), ("3.75", "$4.20"));
        assert!(card.returns.is_none(), "no balance yet, so no APR");

        tokio::time::sleep(SLOW).await;
        let (card, _) = card_with_slow_reads(&state, now, (AT_ONCE, AT_ONCE, SLOW)).await;
        assert!(card.returns.is_some(), "the slow balance landed for the next card");
    }

    /// A balance that lands while the card waits for the rewards anyway is
    /// on the card, however long after the balance's own wait it lands.
    #[tokio::test(start_paused = true)]
    async fn a_balance_that_lands_before_the_rewards_is_on_the_card() {
        let now = Utc::now();
        let (_env, state) = state_with_old_money(now);
        let secs = Duration::from_secs;
        let (card, took) = card_with_slow_reads(&state, now, (secs(1), secs(3), secs(2))).await;
        assert!(card.returns.is_some());
        assert!(took < Duration::from_millis(3500), "{took:?}");
    }

    // ── APR on the capital held ──────────────────────────────────────────────

    /// The capital held on days `n` before Dec 2 (0 is Dec 2), as sampled,
    /// oldest first.
    fn held_ago(days: &[(i64, Decimal)]) -> CapitalHistory {
        let dec2 = NaiveDate::from_ymd_opt(2026, 12, 2).unwrap();
        let mut held = CapitalHistory::default();
        let mut days = days.to_vec();
        days.sort_by_key(|(ago, _)| std::cmp::Reverse(*ago));
        for (ago, avg) in &days {
            let day = dec2 - chrono::Duration::days(*ago);
            held.record(day.and_hms_opt(12, 0, 0).unwrap().and_utc(), *avg);
        }
        held
    }

    /// 10 paid on each of the last 7 days.
    fn ten_a_day() -> Paid {
        paid_ago(&(0..7).map(|ago| (ago, dec!(10))).collect::<Vec<_>>())
    }

    /// A deposit two days ago: 1,000 held for 5 days, then 2,000. The APR is
    /// the week's payouts over the capital held each day, not over today's
    /// balance; yesterday's return stays on today's balance.
    #[test]
    fn a_deposit_mid_week_counts_only_for_the_days_it_was_held() {
        let held =
            held_ago(&(0..7).map(|ago| (ago, if ago < 2 { dec!(2000) } else { dec!(1000) })).collect::<Vec<_>>());
        let r = Returns::held(&ten_a_day(), dec!(2000), &held).unwrap();
        // 70 / (5 x 1,000 + 2 x 2,000) x 365 = 283.9%.
        assert_eq!(values(&r), ("284%", "7-day APR"));
        assert_eq!(r.day, "0.50%", "10 on today's 2,000");
        // On today's balance alone it would read 70 / 7 / 2,000 x 365 = 182.5%.
        assert_eq!(values(&Returns::new(&ten_a_day(), dec!(2000)).unwrap()), ("183%", "7-day APR"));
    }

    /// A withdrawal moves the APR the other way, again only for its days.
    #[test]
    fn a_withdrawal_mid_week_counts_only_for_the_days_after_it() {
        let held =
            held_ago(&(0..7).map(|ago| (ago, if ago < 4 { dec!(1000) } else { dec!(4000) })).collect::<Vec<_>>());
        let r = Returns::held(&ten_a_day(), dec!(1000), &held).unwrap();
        // 70 / (3 x 4,000 + 4 x 1,000) x 365 = 159.7%.
        assert_eq!(values(&r), ("160%", "7-day APR"));
    }

    /// A day of the window with no balance sampled counts at today's balance.
    #[test]
    fn a_window_day_without_a_sample_uses_the_current_balance() {
        let held = held_ago(&[(1, dec!(500)), (0, dec!(500))]);
        let r = Returns::held(&ten_a_day(), dec!(1000), &held).unwrap();
        // 70 / (5 x 1,000 + 2 x 500) x 365 = 425.8%.
        assert_eq!(values(&r), ("426%", "7-day APR"));
    }

    /// With no day of the window sampled the APR is exactly today's, on the
    /// current balance: days outside the window don't count.
    #[test]
    fn with_no_window_day_sampled_the_apr_is_on_the_current_balance() {
        let outside = held_ago(&[(7, dec!(1)), (20, dec!(1)), (39, dec!(1))]);
        for (p, balance) in [(ten_a_day(), dec!(1000)), (paid_ago(&[(3, dec!(1)), (0, dec!(4))]), dec!(365))] {
            let held = Returns::held(&p, balance, &outside).unwrap();
            let today = Returns::new(&p, balance).unwrap();
            assert_eq!((values(&held), held.day.as_str()), (values(&today), today.day.as_str()));
        }
    }

    /// A shorter history averages the capital over the days it covers too.
    #[test]
    fn a_short_window_counts_the_capital_of_its_days_only() {
        let p = paid_ago(&[(3, dec!(1)), (2, dec!(2)), (1, dec!(3)), (0, dec!(4))]);
        let held = held_ago(&[(10, dec!(1)), (3, dec!(250)), (2, dec!(250)), (1, dec!(250)), (0, dec!(250))]);
        let r = Returns::held(&p, dec!(1000), &held).unwrap();
        // 10 / (4 x 250) x 365 = 365%.
        assert_eq!(values(&r), ("365%", "4-day APR"));
    }

    /// No capital held over the window is an unknown APR, never a division
    /// by zero (yesterday's return still shows: see below).
    #[test]
    fn no_apr_without_capital_held_over_the_window() {
        let held = held_ago(&(0..7).map(|ago| (ago, Decimal::ZERO)).collect::<Vec<_>>());
        assert!(!Returns::held(&ten_a_day(), dec!(1000), &held).unwrap().apr.known());
        // No balance now: no return and no APR, whatever was held.
        let held = held_ago(&[(0, dec!(1000))]);
        for balance in [dec!(0), dec!(-1)] {
            assert!(Returns::held(&ten_a_day(), balance, &held).is_none(), "{balance}");
        }
    }

    /// The cards and the daily summary show the APR on the capital held.
    #[test]
    fn cards_and_the_summary_show_the_apr_on_the_capital_held() {
        let held = held_ago(&(0..7).map(|ago| (ago, dec!(500))).collect::<Vec<_>>());
        let d = CardData { paid: Some(ten_a_day()), balance: Some(dec!(1000)), ..sample() };
        // 70 / (7 x 500) x 365 = 730%.
        let card = Card::with_capital(&d, &held);
        for style in STYLES {
            let svg = render_svg(style, &card).unwrap();
            assert!(svg.contains("730%") && !svg.contains("365%"), "{style:?} {svg}");
        }
        let dec2 = NaiveDate::from_ymd_opt(2026, 12, 2).unwrap();
        let payouts: Vec<DailyPayout> =
            (0..7).map(|ago| payout(dec2 - chrono::Duration::days(ago), dec!(10))).collect();
        let text = daily_summary_held(&payouts, dec2, Some(dec!(1000)), &held, None).unwrap();
        assert!(text.ends_with("1.00% return on capital (730% 7-day APR)"), "{text}");
        let (_, fields) = daily_summary_fields_held(&payouts, dec2, Some(dec!(1000)), &held, None).unwrap();
        assert!(fields.contains(&("Daily return".to_string(), "1.00% (730% 7-day APR)".to_string())), "{fields:?}");
    }

    /// The card served reads the capital file in the data directory.
    #[tokio::test]
    async fn the_card_served_uses_the_capital_file() {
        let (_env, state) = state();
        let wallet = "0x00000000000000000000000000000000000000de";
        state.set_wallet_address(Some(wallet.into()));
        state.caches.lp_rank.put(wallet, LpRank::Ranked { rank: 7, total: 100 });
        super::super::shell::seed_balance(&state, wallet, dec!(1000));
        let today = Utc::now().date_naive();
        let landed = |earned: NaiveDate| {
            let at = earned.succ_opt().unwrap().and_hms_opt(0, 0, 10).unwrap().and_utc().timestamp();
            serde_json::from_value(serde_json::json!({ "timestamp": at, "type": "REWARD", "usdc_size": "10" })).unwrap()
        };
        let (yesterday, before) = (today.pred_opt().unwrap(), today - chrono::Duration::days(2));
        state.caches.reward_payouts.put(wallet, vec![landed(yesterday), landed(before)]);
        let (_, _, _, on_balance) = get(&state, "report.svg").await;
        // 20 / 2 / 1,000 x 365 = 365% on today's balance.
        assert!(on_balance.contains(">365%</tspan> 2-day APR<"), "{on_balance}");
        let file = format!(
            r#"{{"wallet":"{wallet}","days":[{{"day":"{before}","sum":"12000","samples":24}},{{"day":"{yesterday}","sum":"12000","samples":24}}]}}"#
        );
        crate::fsutil::write_private_atomic(&state.store.dir().join(capital::FILE), file.as_bytes()).unwrap();
        let (_, _, _, on_held) = get(&state, "report.svg").await;
        // 20 / (2 x 500) x 365 = 730% on what was held.
        assert!(on_held.contains(">730%</tspan> 2-day APR<"), "{on_held}");
    }

    /// An APR with no capital over its window is unknown, and yesterday's
    /// return still shows: on the cards with the APR as "—", in the daily
    /// summary without it.
    #[test]
    fn the_return_shows_without_an_apr() {
        let held = held_ago(&(0..7).map(|ago| (ago, Decimal::ZERO)).collect::<Vec<_>>());
        let r = Returns::held(&ten_a_day(), dec!(1000), &held).expect("yesterday's return is known");
        assert_eq!((r.day.as_str(), values(&r)), ("1.00%", (UNKNOWN, "7-day APR")));
        let d = CardData { paid: Some(ten_a_day()), balance: Some(dec!(1000)), ..sample() };
        let card = Card::with_capital(&d, &held);
        for style in STYLES {
            let svg = render_svg(style, &card).unwrap();
            assert!(svg.contains("1.00%"), "{style:?} {svg}");
        }
        let dec2 = NaiveDate::from_ymd_opt(2026, 12, 2).unwrap();
        let payouts: Vec<DailyPayout> =
            (0..7).map(|ago| payout(dec2 - chrono::Duration::days(ago), dec!(10))).collect();
        let text = daily_summary_held(&payouts, dec2, Some(dec!(1000)), &held, None).unwrap();
        assert!(text.ends_with(" · 1.00% return on capital"), "{text}");
        let (_, fields) = daily_summary_fields_held(&payouts, dec2, Some(dec!(1000)), &held, None).unwrap();
        assert!(fields.contains(&("Daily return".to_string(), "1.00%".to_string())), "{fields:?}");
    }

    // ── Scenes ───────────────────────────────────────────────────────────────

    #[tokio::test]
    async fn each_scene_is_served_uncached_like_the_styles() {
        let (_env, state) = state();
        for file in ["reaper.svg", "owl.svg", "horse.svg"] {
            let (status, ct, cc, svg) = get(&state, file).await;
            assert_eq!(status, StatusCode::OK, "{file}");
            assert_eq!((ct.as_deref(), cc.as_deref()), (Some("image/svg+xml"), Some("no-store")), "{file}");
            assert!(svg.starts_with("<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"1200\" height=\"675\""));
            // No wallet and no engine: unknown, never zero.
            assert!(svg.contains(">Not ranked yet<") && svg.contains(">—</text>") && !svg.contains("$0.00"), "{file}");
        }
        for file in ["Reaper.svg", "reaper", "owl.png", "horse.svg.svg"] {
            assert_eq!(get(&state, file).await.0, StatusCode::NOT_FOUND, "{file}");
        }
    }

    /// What `card` draws over the artwork, the same in every scene.
    fn scene_text(card: &Card) -> String {
        let mut texts = SCENES.iter().map(|scene| {
            let svg = scene_svg(scene, card).render().unwrap();
            svg.split_once(scene.art).unwrap().1.to_string()
        });
        let text = texts.next().unwrap();
        assert!(texts.all(|other| other == text), "the scenes differ only in artwork and colours");
        text
    }

    /// Where a scene puts things for `card`.
    fn scene_layout(card: &Card) -> SceneSvg<'_> {
        scene_svg(&SCENES[0], card)
    }

    /// The numbers on the designs' pictures.
    fn design_sample() -> Card {
        Card {
            hero: "41.87".into(),
            yesterday: "$36.20".into(),
            last_7: "$228.64".into(),
            last_30: "$921.35".into(),
            rank: Some(RankLine { number: "1,284".into(), tier: Some("Top 1%".into()), of: "of 171,709 LPs".into() }),
            returns: Some(Returns {
                day: "0.29%".into(),
                apr: Apr { value: "131.6%".into(), label: "7-day APR".into() },
            }),
            date: "Dec 31, 2026".into(),
            time: "00:12 UTC".into(),
            ..Card::new(&sample())
        }
    }

    #[test]
    fn scenes_set_the_sample_as_the_designs_do() {
        // A checkout on Windows gives the template CRLF line ends.
        let drawing = scene_text(&design_sample()).replace("\r\n", "\n");
        let fact = |x: &str, label: &str, value: &str| {
            format!(
                "<text x=\"{x}\" y=\"475\" font-size=\"22\" font-weight=\"450\" fill=\"#a4a9b2\">{label}</text>\n\
                 <text x=\"{x}\" y=\"518\" font-size=\"32\" font-weight=\"580\" fill=\"#f7f8fa\" letter-spacing=\"-1\">{value}</text>"
            )
        };
        for want in [
            "<g transform=\"translate(60 80)\">".to_string(),
            "<g transform=\"translate(154 0) scale(-1 1)\"".to_string(),
            "<text x=\"77\" y=\"10\" font-size=\"30\"".to_string(),
            ">Top 1%</text>".to_string(),
            "<text x=\"181\" y=\"11\" font-size=\"34\"".to_string(),
            ">#1,284<tspan dx=\"4\" fill=\"#a4a9b2\" font-size=\"25\" font-weight=\"450\"> of 171,709 LPs</tspan>"
                .to_string(),
            "<text x=\"60\" y=\"187\" font-size=\"31\" font-weight=\"480\" fill=\"#d7dbe0\">Earned today</text>"
                .to_string(),
            "<text x=\"52.8\" y=\"383.7\" font-size=\"213\"".to_string(),
            "<tspan font-size=\"161.9\" dy=\"-21.3\">$</tspan><tspan y=\"383.7\" dx=\"8.5\">41.87</tspan>".to_string(),
            fact("60", "Yesterday", "$36.20"),
            fact("232.5", "Last 7 days", "$228.64"),
            fact("405", "Last 30 days", "$921.35"),
            fact("577.5", "7-day APR", "131.6%"),
            ">Dec 31, 2026, 00:12 UTC</text>".to_string(),
        ] {
            assert!(drawing.contains(&want), "{want} in {drawing}");
        }
        assert!(!drawing.contains("0.29%"), "yesterday's return isn't on these cards");
        for (scene, colours) in
            SCENES.iter().zip([("#ffb444", "#0b0907"), ("#bd91ff", "#090711"), ("#84d8ff", "#050a10")])
        {
            let svg = scene_svg(scene, &design_sample()).render().unwrap();
            assert!(svg.split_once('>').unwrap().0.contains(&format!("color=\"{}\"", colours.0)), "{}", scene.file);
            assert!(svg.contains(&format!("<rect width=\"1200\" height=\"675\" fill=\"{}\"/>", colours.1)));
        }
    }

    #[test]
    fn scenes_reference_nothing_outside_themselves() {
        let empty = CardData { today: None, paid: None, rank: None, balance: None, now: at_0820() };
        let cards = [sample(), long_values(), empty].map(|d| Card::new(&d));
        for (scene, card) in SCENES.iter().flat_map(|scene| cards.iter().map(move |card| (scene, card))) {
            let svg = scene_svg(scene, card).render().unwrap();
            let (fonts, drawing) = svg.split_once("</style>").unwrap();
            assert_eq!(fonts.matches("url(data:font/woff2;base64,d09GMg").count(), 2, "Geist and Geist Mono");
            assert_eq!(fonts.matches("url(").count(), 2);
            for bad in ["foreignObject", "href", "<image", "<use", "<style", "filter", "blend", "http", "data:"] {
                assert!(!drawing.contains(bad), "{}: {bad}", scene.file);
            }
            let ids: Vec<&str> =
                drawing.split(" id=\"").skip(1).map(|after| after.split('"').next().unwrap()).collect();
            let unique: std::collections::HashSet<&str> = ids.iter().copied().collect();
            assert_eq!(unique.len(), ids.len(), "{}: {ids:?}", scene.file);
            for after in drawing.split("url(").skip(1) {
                let id = after.split(')').next().unwrap().strip_prefix('#').unwrap();
                assert!(unique.contains(id), "{}: {id} isn't on the card", scene.file);
            }
        }
    }

    #[test]
    fn scenes_escape_every_value() {
        let raw = |name: &str| format!("<b>{name}&");
        let card = Card {
            hero: raw("hero"),
            yesterday: raw("yesterday"),
            last_7: raw("week"),
            last_30: raw("month"),
            rank: Some(RankLine { number: raw("number"), tier: Some(raw("tier")), of: raw("of") }),
            returns: Some(Returns { day: raw("day"), apr: Apr { value: raw("apr"), label: raw("label") } }),
            date: raw("date"),
            time: raw("time"),
            ..design_sample()
        };
        let drawing = scene_text(&card);
        for name in ["hero", "yesterday", "week", "month", "number", "tier", "of", "apr", "label", "date", "time"] {
            assert!(drawing.contains(&format!("&#60;b&#62;{name}&#38;")), "{name} in {drawing}");
        }
        assert!(!drawing.contains("<b>"), "{drawing}");
        let drawing = scene_text(&Card { hero: raw("dash"), hero_known: false, ..design_sample() });
        assert!(drawing.contains("&#60;b&#62;dash&#38;") && !drawing.contains("<b>"), "{drawing}");
    }

    /// The width of the number `text` at `size` px, by the larger of the two
    /// measures.
    fn widest(text: &str, size: f64, weight: f64) -> f64 {
        text_width(text, size, weight).max(ems(text, 0.0) * size)
    }

    /// Where the amount ends, by the card's own figures: [`text_width`] is for
    /// tabular ones, a tenth wider than the design's "41.87".
    fn scene_hero_end(card: &Card) -> f64 {
        let r = scene_layout(card);
        let chars = card.hero.chars().count() as f64 + 1.0;
        r.hero_x.0
            + ems("$", 0.0) * r.cur_size.0
            + r.cur_gap.0
            + ems(&card.hero, 0.0) * r.hero_size.0
            + -0.044 * r.hero_size.0 * chars
    }

    #[test]
    fn scenes_keep_long_values_apart() {
        let long = Card::new(&long_values());
        assert_eq!((long.hero.as_str(), long.last_7.as_str()), ("12,345,678.90", "$593,684.95"));
        let largest = Card {
            last_7: "$691,358.01".into(),
            last_30: "$12,345,678.90".into(),
            returns: Some(Returns {
                day: "109,200.00%".into(),
                apr: Apr { value: "18,208,286%".into(), label: "7-day APR".into() },
            }),
            ..Card::new(&long_values())
        };
        let zeros = Card { hero: "20,000,000.00".into(), last_30: "$600,000.00".into(), ..Card::new(&sample()) };
        let mut sizes = Vec::new();
        for card in [design_sample(), Card::new(&sample()), zeros, long, largest] {
            let r = scene_layout(&card);
            let end = scene_hero_end(&card);
            assert!(end <= 640.0, "{} ends at {end}", card.hero);

            // Each fact ends clear of the next one, the last of the artwork.
            let starts = r.facts.iter().map(|f| f.x.0).skip(1).chain([750.0]);
            for (f, next) in r.facts.iter().zip(starts) {
                let tracking = -r.fact_size.0 / 32.0 * f.value.chars().count() as f64;
                let value = widest(&f.value, r.fact_size.0, 580.0) + tracking;
                assert!(f.x.0 + value + 12.0 <= next, "{} at {}px: {value}", f.value, r.fact_size);
                assert!(f.x.0 + text_width(&f.label, 22.0, 450.0) + 12.0 <= next, "{}", f.label);
            }

            let rank = card.rank.as_ref().unwrap();
            let end = 60.0
                + r.number_x.0
                + widest(&format!("#{}", rank.number), 34.0, 590.0)
                + 4.0
                + widest(&format!(" {}", rank.of), 25.0, 450.0);
            assert!(end <= 740.0 && r.tag_scale == 1.0, "#{} {} ends at {end}", rank.number, rank.of);
            sizes.push((r.hero_size.0, r.fact_size.0));
        }
        assert_eq!(sizes[0], (213.0, 32.0), "the sample as designed");
        assert!(sizes[2..].iter().all(|(hero, fact)| *hero < 100.0 && *fact < 32.0), "{sizes:?}");
    }

    #[test]
    fn a_rank_that_would_reach_the_artwork_shrinks() {
        let rank = LpRank::Ranked { rank: u64::MAX / 2, total: u64::MAX };
        let card = Card::new(&CardData { rank: Some(rank), ..sample() });
        let r = scene_layout(&card);
        let line = card.rank.as_ref().unwrap();
        let width = r.number_x.0
            + widest(&format!("#{}", line.number), 34.0, 590.0)
            + 4.0
            + widest(&format!(" {}", line.of), 25.0, 450.0);
        assert!(width > 680.0 && width * r.tag_scale <= 680.0, "{width} at {}", r.tag_scale);
        assert!(scene_text(&card).contains(&format!("translate(60 80) scale({})\">", r.tag_scale)));
    }

    /// The facts on the card, each with where it starts.
    fn scene_facts(card: &Card) -> Vec<(String, String, f64)> {
        scene_layout(card).facts.into_iter().map(|f| (f.label, f.value, f.x.0)).collect()
    }

    #[test]
    fn scenes_name_the_aprs_own_window() {
        let short = paid_ago(&[(3, dec!(1)), (2, dec!(2)), (1, dec!(3)), (0, dec!(4))]);
        let card = Card::new(&CardData { paid: Some(short), balance: Some(dec!(1000)), ..sample() });
        assert_eq!(scene_facts(&card)[3], ("4-day APR".to_string(), "91%".to_string(), 577.5));
        let drawing = scene_text(&card);
        assert!(drawing.contains(">4-day APR<") && drawing.contains(">91%<") && !drawing.contains("7-day"));
    }

    #[test]
    fn scenes_leave_out_an_apr_they_do_not_know() {
        let none_held = held_ago(&(0..7).map(|ago| (ago, Decimal::ZERO)).collect::<Vec<_>>());
        let d = CardData { paid: Some(ten_a_day()), balance: Some(dec!(1000)), ..sample() };
        let unknown = Card::with_capital(&d, &none_held);
        assert!(unknown.returns.as_ref().is_some_and(|r| !r.apr.known()));
        let no_balance = Card::new(&CardData { balance: None, ..d });
        let three =
            [("Yesterday", "$10.00", 60.0), ("Last 7 days", "$70.00", 290.0), ("Last 30 days", "$70.00", 520.0)]
                .map(|(label, value, x)| (label.to_string(), value.to_string(), x));
        for card in [unknown, no_balance] {
            assert_eq!(scene_facts(&card), three);
            let drawing = scene_text(&card);
            for bad in ["APR", UNKNOWN, ">0"] {
                assert!(!drawing.contains(bad), "{bad} in {drawing}");
            }
        }
    }

    #[test]
    fn scenes_show_unknown_money_as_a_small_dash() {
        let known = scene_layout(&Card::new(&sample())).hero_size.0;
        let card = Card::new(&CardData { today: None, ..sample() });
        assert!(scene_layout(&card).hero_size.0 < known / 2.0);
        let drawing = scene_text(&card);
        assert!(drawing.contains(">—</text>") && !drawing.contains(">$</tspan>"), "{drawing}");
        assert!(drawing.contains(">$10.92</text>"), "yesterday is still known");

        let drawing = scene_text(&Card::new(&CardData { paid: None, ..sample() }));
        assert_eq!(drawing.matches(">—</text>").count(), 3, "yesterday, last 7 and last 30 days");
        assert!(drawing.contains(">12.48</tspan>") && !drawing.contains("$0.00"), "{drawing}");

        let drawing = scene_text(&Card::new(&CardData { today: Some(dec!(0)), ..sample() }));
        assert!(drawing.contains(">$</tspan>") && drawing.contains(">0.00</tspan>"), "a known zero");
    }

    #[test]
    fn scenes_say_why_there_is_no_rank() {
        let no_rank = [
            (None, "Not ranked yet"),
            (Some(LpRank::NotRanked { total: 171_709 }), "Not ranked yet"),
            (Some(LpRank::Unavailable), "Rank unavailable"),
        ];
        for (rank, words) in no_rank {
            let drawing = scene_text(&Card::new(&CardData { rank: rank.clone(), ..sample() }));
            assert!(
                drawing.contains(&format!(
                    "<text x=\"58\" y=\"91\" font-size=\"32\" font-weight=\"570\" fill=\"#f7f8fa\">{words}</text>"
                )),
                "{rank:?}"
            );
            for gone in ["LPs", "Top ", "translate(60 80)", ">#"] {
                assert!(!drawing.contains(gone), "{rank:?}: {gone}");
            }
        }
    }

    /// Without a tier the rank stands alone, no sprigs.
    #[test]
    fn scenes_show_a_rank_without_a_tier_bare() {
        let rank = RankLine { number: "5,000".into(), tier: None, of: "of 171,709 LPs".into() };
        let drawing = scene_text(&Card { rank: Some(rank), ..design_sample() });
        assert!(drawing.contains("<text x=\"0\" y=\"11\"") && drawing.contains(">#5,000<tspan"), "{drawing}");
        assert!(!drawing.contains("scale(-1 1)") && !drawing.contains("Top "), "{drawing}");
        let ranked = scene_text(&Card::new(&sample()));
        assert!(ranked.contains("scale(-1 1)") && ranked.contains(">Top 0.8%</text>") && ranked.contains(">#1,284<"));
    }

    /// The site's address sits in the foot between the wordmark and the date.
    #[test]
    fn scenes_name_the_site_beside_the_wordmark() {
        for d in [sample(), long_values()] {
            let card = Card::new(&d);
            let drawing = scene_text(&card);
            assert_eq!(drawing.matches("polyfarmer.xyz").count(), 1);
            assert!(drawing.contains("<text x=\"301\" y=\"614\" font-size=\"23\""), "{drawing}");
            assert!(118.0 + text_width("Polyfarmer", 31.0, 650.0) - 9.0 + 8.0 < 301.0);
            // Geist Mono: every character is 0.6 em.
            let date = 1140.0 - card.stamp().chars().count() as f64 * 0.6 * 19.0;
            assert!(301.0 + text_width("polyfarmer.xyz", 23.0, 440.0) + 16.0 < date, "{date}");
        }
    }

    #[derive(Template)]
    #[template(path = "_overlays.html")]
    struct Overlays;

    /// The dialog's buttons are the cards the server draws, in one order, each
    /// with its file, name and picture: a card can't be added to one place only.
    #[test]
    fn the_dialog_offers_every_card_the_server_draws() {
        let html = Overlays.render().unwrap();
        let buttons: Vec<&str> = html.lines().filter(|line| line.contains("data-share-style=")).collect();
        let attr = |tag: &str, name: &str| -> String {
            let (_, after) = tag.split_once(&format!(" {name}=\"")).unwrap();
            after.split_once('"').unwrap().0.to_string()
        };
        let styles: Vec<String> = buttons.iter().map(|button| attr(button, "data-share-style")).collect();
        let files: Vec<String> = styles.iter().map(|style| format!("{style}.svg")).collect();
        let (of_styles, of_scenes) = files.split_at(STYLES.len());
        assert_eq!(of_styles.iter().map(|file| Style::from_file(file)).collect::<Vec<_>>(), STYLES.map(Some));
        assert_eq!(of_scenes, SCENES.iter().map(|scene| scene.file).collect::<Vec<_>>());

        let names: Vec<String> = buttons.iter().map(|button| attr(button, "aria-label")).collect();
        assert_eq!(
            names,
            ["Poster", "Harvest", "Report", "Reaper", "Owl", "Horse"].map(|name| format!("{name} style"))
        );
        let mut pictures = std::collections::HashSet::new();
        for ((button, style), name) in buttons.iter().zip(&styles).zip(&names) {
            assert_eq!(*name.to_lowercase(), format!("{style} style"));
            let (_, img) = button.split_once("<img").unwrap();
            assert!(img.contains("loading=\"lazy\"") && img.contains(" alt=\"\""), "{img}");
            let path = format!("assets/share/{style}.webp");
            let picture = std::fs::read(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(&path)).expect(&path);
            assert!(picture.starts_with(b"RIFF") && picture.len() <= 6 * 1024, "{path}: {} bytes", picture.len());
            // Versioned, so kept by the browser: only an embedded file gets one.
            assert_eq!(attr(img, "src"), super::super::assets::url(&format!("/{path}")));
            assert!(attr(img, "src").contains(".webp?v="), "{img}");
            assert!(pictures.insert(picture), "{path} is another card's picture");
        }
    }
}

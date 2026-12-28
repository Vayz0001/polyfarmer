//! The payout calendar beside the rewards chart on the Rewards page: one
//! calendar month (UTC) of payouts, or the last 30 days, as tiles in
//! Monday-first weeks, coloured in seven bands scaled to the days paid in it,
//! with a weekday lens under the grid. It reads the same payouts as the chart
//! ([`History`]). Money stays `Decimal`; `f64` is only for the bar widths and
//! the colour bands.

use std::fmt;

use chrono::{Datelike, Days, Months, NaiveDate};
use rust_decimal::prelude::ToPrimitive;
use rust_decimal::{Decimal, RoundingStrategy};

use super::rewards_chart::{self, dollars, span_label, Day, History};
use crate::rewards::portfolio::DailyPayout;

/// How many of a weekday its lens lists. Neither a month nor 30 days ever have
/// more of one, so each of their days is among them.
const LENS_DAYS: usize = 5;
/// Colour bands, least to most.
const BANDS: usize = 7;
/// The band of every day when all the days paid on the page paid the same.
const MIDDLE_BAND: usize = BANDS / 2;

/// A calendar month, held as its 1st.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Month(NaiveDate);

impl Month {
    /// The month `day` is in.
    pub fn of(day: NaiveDate) -> Self {
        // Every month has a 1st: chrono's dates start on a Jan 1.
        Month(day.with_day(1).unwrap_or(day))
    }

    /// A month as the calendar's address carries it: "2026-12", exactly a
    /// four-digit year and 01 to 12, else `None`.
    pub fn parse(text: &str) -> Option<Self> {
        let digits = |s: &str, n: usize| s.len() == n && s.bytes().all(|b| b.is_ascii_digit());
        let (year, month) = text.split_once('-').filter(|(y, m)| digits(y, 4) && digits(m, 2))?;
        NaiveDate::from_ymd_opt(year.parse().ok()?, month.parse().ok()?, 1).map(Month::of)
    }

    /// "December 2026".
    pub fn name(self) -> String {
        self.0.format("%B %Y").to_string()
    }

    /// The month before; `None` before the first date there is.
    fn prev(self) -> Option<Self> {
        self.0.checked_sub_months(Months::new(1)).map(Month::of)
    }

    /// The month after; `None` past the last date there is.
    fn next(self) -> Option<Self> {
        self.0.checked_add_months(Months::new(1)).map(Month::of)
    }

    /// Its last day. The month without a next one ends on the last date there is.
    fn last(self) -> NaiveDate {
        self.next().and_then(|m| m.0.pred_opt()).unwrap_or(NaiveDate::MAX)
    }

    /// Its days, oldest first.
    fn days(self) -> impl Iterator<Item = NaiveDate> {
        (1..=self.last().day()).filter_map(move |day| self.0.with_day(day))
    }
}

/// As in the calendar's address: "2026-12".
impl fmt::Display for Month {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0.format("%Y-%m"))
    }
}

/// Which days a page shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum View {
    /// A calendar month.
    Month,
    /// The last 30 days, `first` to yesterday; `start` is the first of them
    /// from the first payout on.
    Last30 { first: NaiveDate, start: NaiveDate },
}

/// What a page shows: its days (`dates`, oldest first), the ones of them that
/// are tiles (`start` to `end`), the last one its total and average are over
/// (`figures_to`), the month they are in (the last 30 days: end in), and where
/// ‹ and › lead (`None` where there is nothing).
struct Page {
    view: View,
    month: Month,
    dates: Vec<NaiveDate>,
    start: NaiveDate,
    end: NaiveDate,
    figures_to: NaiveDate,
    prev: Option<Month>,
    next: Option<Month>,
}

/// The page for `asked` (`None`: the latest), for payouts from `first` to
/// `latest`. No page is before the first payout's month or after the latest
/// one's: an `asked` month out of that range gives the nearest page.
fn page(first: NaiveDate, latest: NaiveDate, asked: Option<Month>) -> Page {
    let (oldest, newest) = (Month::of(first), Month::of(latest));
    let month = asked.unwrap_or(newest).clamp(oldest, newest);
    let end = month.last().min(latest);
    Page {
        view: View::Month,
        month,
        dates: month.days().collect(),
        start: month.0.max(first),
        end,
        figures_to: end,
        prev: month.prev().filter(|m| *m >= oldest),
        next: month.next().filter(|m| *m <= newest),
    }
}

/// What a tile says it paid.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Paid {
    /// More than $0: green, in a band from 0 (least) to 6.
    Band(usize),
    /// A payout of $0 or less (Polymarket has never sent a negative one, but
    /// the amount is shown as it is): neutral.
    Flat,
    /// No payout came for the day: neutral, "no payout".
    None,
}

impl Paid {
    /// The tile's class in app.css.
    pub fn class(&self) -> &'static str {
        match self {
            Paid::Band(0) => "h0",
            Paid::Band(1) => "h1",
            Paid::Band(2) => "h2",
            Paid::Band(3) => "h3",
            Paid::Band(4) => "h4",
            Paid::Band(5) => "h5",
            Paid::Band(_) => "h6",
            Paid::Flat => "flat",
            Paid::None => "none",
        }
    }
}

/// A day that counts: from the first payout to the latest.
#[derive(Debug)]
pub(super) struct Tile {
    /// "2026-12-14".
    pub date: String,
    /// Its number in the month: the header says which month.
    pub day: u32,
    /// What the tile says: "$32.58", "$6,194.54" or "no payout".
    pub amount: String,
    /// What it says when the page's amounts in full won't fit its tiles:
    /// [`short_amount`] from $1,000 ("$6.19k"), else `amount`.
    pub short: String,
    /// What it says on a phone, where a tile is about 44 px wide:
    /// [`rounded_amount`]. The exact amount is one tap away.
    pub rounded: String,
    /// "Mon Dec 14, $32.58 paid".
    pub aria: String,
    pub paid: Paid,
    /// The bar's width in percent of the most paid on the page's days and in
    /// its lenses: one scale for all of them ("" for none).
    pub bar: String,
    /// Monday 0 … Sunday 6.
    pub weekday: usize,
    /// The weekday lens's line for this day: "Mon, Dec 14", "$32.58" (in
    /// full) and "+$3.78 vs daily avg.".
    pub head: String,
    pub full: String,
    pub vs: String,
    /// Selected at first.
    pub selected: bool,
}

impl Tile {
    /// It says an amount (in full and in short), not "no payout".
    pub fn has_amount(&self) -> bool {
        self.paid != Paid::None
    }
}

/// One day in the grid. Only a [`Tile`] can be picked; the others are a number
/// and don't count in the figures, except that the last 30 days count
/// yesterday as $0 until it is paid, as the chart does.
#[derive(Debug)]
pub(super) enum Cell {
    /// Before the first payout.
    Before(u32),
    Tile(Box<Tile>),
    /// After the latest payout.
    ToCome(u32),
}

/// A weekday column's heading.
#[derive(Debug)]
pub(super) struct Head {
    pub name: &'static str,
    /// The selected day's weekday.
    pub on: bool,
}

/// The legend's ends: the least and the most a day of the page paid.
#[derive(Debug)]
pub(super) struct Legend {
    pub min: String,
    pub max: String,
}

/// What compares the page's days with each other.
#[derive(Debug)]
pub(super) struct Stats {
    /// "—" when the total is too large to add up.
    pub average: String,
    /// "Best day · Dec 14".
    pub best_label: String,
    pub best_value: String,
}

/// The weekday lens for one weekday of the page: the last [`LENS_DAYS`] of it
/// up to the last day that counts, also from the months before, but none
/// before the first payout.
#[derive(Debug)]
pub(super) struct Lens {
    pub weekday: usize,
    /// "Last 5 Mondays · avg. $28.96"; with fewer, "3 Mondays · avg. $28.96".
    pub title: String,
    pub rows: Vec<LensRow>,
}

#[derive(Debug)]
pub(super) struct LensRow {
    pub date: String,
    /// "Nov 23".
    pub label: String,
    /// "$29.17" in full, or "no payout".
    pub amount: String,
    /// No payout came for the day.
    pub none: bool,
    pub bar: String,
}

/// One page of the calendar.
#[derive(Debug)]
pub(super) struct Calendar {
    pub view: View,
    /// The month shown, or the one the last 30 days end in.
    pub month: Month,
    pub prev: Option<Month>,
    pub next: Option<Month>,
    /// What has been paid ([`rewards_chart::paid_key`]): app.js reloads the
    /// latest page when the KPI row's differs.
    pub paid: String,
    /// The UTC day it was drawn on, "2026-12-17": app.js reloads the last 30
    /// days on a new one, when the chart's move on a day too.
    pub drawn_on: String,
    /// The days that count: "Paid · Nov 1 – 30 · UTC", or "Paid so far · Dec 1 – 16 · UTC"
    /// while the month isn't over; "Last 30 days · Nov 17 – Dec 16 · UTC".
    pub kicker: String,
    pub total: String,
    /// `None` where they would say nothing: on a month of one day, which is
    /// its own average and best day, and where no day of it paid above $0. The
    /// last 30 days always have them, as the chart beside them does.
    pub stats: Option<Stats>,
    pub heads: Vec<Head>,
    /// Empty cells before the first day, so it falls under its weekday.
    pub blanks: usize,
    /// Rows of the grid, 4 to 6.
    pub weeks: usize,
    /// The page's days, oldest first.
    pub cells: Vec<Cell>,
    /// The longest amount in full on a tile, in characters: app.css sizes
    /// the amounts so it fits.
    pub chars: usize,
    /// The longest a tile says in short ([`Tile::short`]), likewise.
    pub short_chars: usize,
    /// Some tile has a short amount: app.css shows the short ones when the
    /// amounts in full would be under 9 px.
    pub shortens: bool,
    /// `None` when there is no range to explain: fewer than two different
    /// amounts above $0.
    pub legend: Option<Legend>,
    /// The weekdays in the page, Monday first.
    pub lenses: Vec<Lens>,
    /// [`most_rows`]: app.css keeps this many rows free under the grid.
    pub rows: usize,
}

impl Calendar {
    pub fn tiles(&self) -> impl Iterator<Item = &Tile> {
        self.cells.iter().filter_map(|c| match c {
            Cell::Tile(tile) => Some(&**tile),
            Cell::Before(_) | Cell::ToCome(_) => None,
        })
    }

    /// The tile shown selected at first: the best day, or without one the
    /// last day that counts.
    pub fn picked(&self) -> Option<&Tile> {
        self.tiles().find(|t| t.selected)
    }

    /// The selected tile's weekday.
    pub fn picked_weekday(&self) -> usize {
        self.picked().map_or(0, |t| t.weekday)
    }

    pub fn is_latest(&self) -> bool {
        self.next.is_none()
    }

    pub fn is_last_30(&self) -> bool {
        self.view != View::Month
    }

    /// What the grid says for the day in cell `i`, number `day` of its month:
    /// "14", and with its month where the last 30 days need it (the first cell,
    /// the first day that counts and every 1st): "Nov 17". A month's is in the header.
    pub fn label(&self, i: &usize, day: &u32) -> String {
        let date = match self.view {
            View::Month => None,
            View::Last30 { first, start } => first
                .checked_add_days(Days::new(*i as u64))
                .filter(|date| *date == first || *date == start || *day == 1),
        };
        date.map_or_else(|| day.to_string(), |date| date.format("%b %-d").to_string())
    }

    /// The longest amount in full that app.css knows a tile width for (9 to
    /// 14 characters; 15 for longer: always short), when a tile shortens.
    pub fn squeeze(&self) -> Option<usize> {
        self.shortens.then_some(self.chars.min(15))
    }
}

const WEEKDAYS: [&str; 7] = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];
const WEEKDAY_NAMES: [&str; 7] = ["Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday", "Sunday"];

/// The page of the calendar for `payouts` up to `last` (yesterday: today
/// isn't paid yet) showing the month `asked` (`None`: the latest page, the
/// month of the latest day paid); `None` before the first payout.
pub(super) fn calendar(payouts: &[DailyPayout], last: NaiveDate, asked: Option<Month>) -> Option<Calendar> {
    let h = History::new(payouts, last);
    let (first, latest) = (h.first()?, h.last_paid()?);
    let p = page(first, latest, asked);
    // Its last day is paid on the 1st after it, so a month is over once `last` is past that day.
    let so_far = if p.end < p.month.last() && p.month.last() >= last { " so far" } else { "" };
    let kicker = format!("Paid{so_far} · {} · UTC", span_label(p.start, p.end));
    let rows = most_rows(first, tiles_to(latest, last));
    Some(draw(&h, first, p, kicker, rows, rewards_chart::paid_key(payouts, last)))
}

/// The page of the last 30 days for `payouts` up to `last` (yesterday): the
/// days of the chart's 30D view, with its total, average and best day (a day
/// not paid yet counts as $0 there); `None` before the first payout.
pub(super) fn last_30(payouts: &[DailyPayout], last: NaiveDate) -> Option<Calendar> {
    let h = History::new(payouts, last);
    let (first, latest) = (h.first()?, h.last_paid()?);
    let dates: Vec<NaiveDate> = rewards_chart::month(&h).days.iter().map(|day| day.date).collect();
    let from = *dates.first()?;
    let (start, end) = (from.max(first), tiles_to(latest, last));
    let days = match (last - start).num_days() + 1 {
        1 => "Last day".to_string(),
        n => format!("Last {n} days"),
    };
    // The last 30 days need no year, also over the new one.
    let span = if start.year() == last.year() {
        span_label(start, last)
    } else {
        format!("{} – {}", start.format("%b %-d"), last.format("%b %-d"))
    };
    let page = Page {
        view: View::Last30 { first: from, start },
        month: Month::of(last),
        dates,
        start,
        end,
        figures_to: last,
        prev: None,
        next: None,
    };
    let kicker = format!("{days} · {span} · UTC");
    Some(draw(&h, first, page, kicker, most_rows(first, end), rewards_chart::paid_key(payouts, last)))
}

/// The last of the last 30 days that is a tile: `last` (yesterday), or the day
/// before while that is the `latest` paid, as yesterday's payout is then still
/// on its way. A longer time without a payout is over: its days got none.
fn tiles_to(latest: NaiveDate, last: NaiveDate) -> NaiveDate {
    if latest.succ_opt() == Some(last) {
        latest
    } else {
        last
    }
}

/// The page `p` of `h`, whose first payout is `first`'s. `rows` are the most a
/// lens has on any page ([`most_rows`]).
fn draw(h: &History, first: NaiveDate, p: Page, kicker: String, rows: usize, paid: String) -> Calendar {
    let dates: Vec<NaiveDate> = p.dates.iter().copied().filter(|d| p.start <= *d && *d <= p.end).collect();
    let days: Vec<Day> = p.dates.iter().filter(|d| p.start <= **d && **d <= p.figures_to).map(|d| h.on(*d)).collect();
    let total = h.sum(&days);
    let best = rewards_chart::best(&days);
    let above_zero = best.filter(|b| b.amount > Decimal::ZERO);
    let selected = above_zero.map_or(p.end, |b| b.date);
    let said_best = match p.view {
        View::Month => above_zero.filter(|_| days.len() > 1),
        View::Last30 { .. } => best,
    };
    let stats = said_best.map(|best| (rewards_chart::average(total, &days), best));
    let average = stats.and_then(|(average, _)| average);
    let receipts: Vec<Option<Decimal>> = dates.iter().map(|d| h.paid_on(*d)).collect();
    let scale = Scale::of(&receipts);
    let lens_days: Vec<(usize, Vec<NaiveDate>)> = (0..WEEKDAYS.len())
        .filter_map(|wd| dates.iter().rev().find(|d| weekday(**d) == wd).map(|d| (wd, lens_days(*d, first))))
        .collect();
    // Every day of the page is in its lens, so this is the most paid on either.
    let most = lens_days.iter().flat_map(|(_, days)| days).filter_map(|d| h.paid_on(*d)).max().unwrap_or_default();

    let tiles: Vec<Tile> = dates
        .iter()
        .zip(&receipts)
        .map(|(date, receipt)| {
            let full = said(*receipt);
            let short = receipt.and_then(short_amount).unwrap_or_else(|| full.clone());
            Tile {
                date: date.to_string(),
                day: date.day(),
                aria: match receipt {
                    Some(_) => format!("{}, {full} paid", date.format("%a %b %-d")),
                    None => format!("{}, {NO_PAYOUT}", date.format("%a %b %-d")),
                },
                amount: full.clone(),
                short,
                rounded: receipt.map_or(NO_PAYOUT.to_string(), rounded_amount),
                paid: scale.paid(*receipt),
                bar: bar(*receipt, most),
                weekday: weekday(*date),
                head: date.format("%a, %b %-d").to_string(),
                full,
                vs: versus(receipt.unwrap_or_default(), average),
                selected: *date == selected,
            }
        })
        .collect();
    let paid_tiles = || tiles.iter().filter(|t| t.paid != Paid::None);
    let chars = paid_tiles().map(|t| t.amount.chars().count()).max().unwrap_or(0);
    let short_chars = paid_tiles().map(|t| t.short.chars().count()).max().unwrap_or(0);
    let shortens = paid_tiles().any(|t| t.short != t.amount);
    let lenses = lens_days
        .into_iter()
        .map(|(weekday, days)| {
            let rows: Vec<(NaiveDate, Option<Decimal>)> = days.into_iter().map(|d| (d, h.paid_on(d))).collect();
            Lens {
                weekday,
                title: lens_title(weekday, &rows),
                rows: rows
                    .into_iter()
                    .map(|(date, receipt)| LensRow {
                        date: date.to_string(),
                        label: date.format("%b %-d").to_string(),
                        amount: said(receipt),
                        none: receipt.is_none(),
                        bar: bar(receipt, most),
                    })
                    .collect(),
            }
        })
        .collect();

    let blanks = p.dates.first().map_or(0, |d| weekday(*d));
    let before = p.dates.iter().filter(|d| **d < p.start).map(|d| Cell::Before(d.day()));
    let to_come = p.dates.iter().filter(|d| **d > p.end).map(|d| Cell::ToCome(d.day()));
    Calendar {
        view: p.view,
        month: p.month,
        prev: p.prev,
        next: p.next,
        paid,
        drawn_on: h.last().succ_opt().unwrap_or(h.last()).to_string(),
        kicker,
        total: total.map_or("—".into(), dollars),
        stats: stats.map(|(average, best)| Stats {
            average: average.map_or("—".into(), dollars),
            best_label: format!("Best day · {}", best.date.format("%b %-d")),
            best_value: dollars(best.amount),
        }),
        heads: WEEKDAYS.iter().enumerate().map(|(i, name)| Head { name, on: weekday(selected) == i }).collect(),
        blanks,
        weeks: (blanks + p.dates.len()).div_ceil(WEEKDAYS.len()),
        cells: before.chain(tiles.into_iter().map(|t| Cell::Tile(Box::new(t)))).chain(to_come).collect(),
        chars,
        short_chars,
        shortens,
        legend: scale.legend(),
        lenses,
        rows,
    }
}

/// The last [`LENS_DAYS`] days of `newest`'s weekday up to it, oldest first,
/// none before `first`.
fn lens_days(newest: NaiveDate, first: NaiveDate) -> Vec<NaiveDate> {
    let back = std::iter::successors(Some(newest), |d| d.checked_sub_days(Days::new(7)));
    let mut days: Vec<NaiveDate> = back.take(LENS_DAYS).take_while(|d| *d >= first).collect();
    days.reverse();
    days
}

/// The most rows a lens has on any page, for tiles from `first` to `end`
/// ([`tiles_to`]): 1 to [`LENS_DAYS`]. The same for every page of one
/// history, so the panel's height doesn't change between months, or between a
/// month and the last 30 days.
fn most_rows(first: NaiveDate, end: NaiveDate) -> usize {
    // No weekday comes up more often between the two than the last day's own.
    lens_days(end, first).len()
}

/// "Last 5 Mondays · avg. $28.96", "3 Mondays · avg. $28.96" or "1 Monday ·
/// avg. $28.96"; a day without a payout counts as $0.
fn lens_title(weekday: usize, rows: &[(NaiveDate, Option<Decimal>)]) -> String {
    let n = rows.len();
    let sum = rows.iter().try_fold(Decimal::ZERO, |a, (_, receipt)| a.checked_add(receipt.unwrap_or_default()));
    let avg = sum.and_then(|s| s.checked_div(Decimal::from(n))).map_or("—".into(), dollars);
    let last = if n == LENS_DAYS { "Last " } else { "" };
    let plural = if n == 1 { "" } else { "s" };
    format!("{last}{n} {}{plural} · avg. {avg}", WEEKDAY_NAMES[weekday])
}

/// What a tile without a payout says.
const NO_PAYOUT: &str = "no payout";

/// A day's amount in full, or that it has none.
fn said(receipt: Option<Decimal>) -> String {
    receipt.map_or(NO_PAYOUT.to_string(), dollars)
}

/// Monday 0 … Sunday 6.
fn weekday(d: NaiveDate) -> usize {
    d.weekday().num_days_from_monday() as usize
}

/// "+$3.78 vs daily avg.", "−$2.49 vs daily avg.", or "same as the daily
/// avg." when it rounds to the cent; "" without an average.
fn versus(amount: Decimal, average: Option<Decimal>) -> String {
    let Some(diff) = average.and_then(|a| amount.checked_sub(a)) else { return String::new() };
    if diff.abs() < Decimal::new(5, 3) {
        return "same as the daily avg.".into();
    }
    let sign = if diff > Decimal::ZERO { "+" } else { "−" };
    format!("{sign}{} vs daily avg.", dollars(diff.abs()))
}

/// The least and the most paid on a day of the page, over the days that
/// paid more than $0: the colour bands are scaled to them.
struct Scale {
    range: Option<(Decimal, Decimal)>,
}

impl Scale {
    fn of(receipts: &[Option<Decimal>]) -> Self {
        let paid = receipts.iter().flatten().filter(|v| **v > Decimal::ZERO);
        let range = paid.fold(None, |r: Option<(Decimal, Decimal)>, v| match r {
            None => Some((*v, *v)),
            Some((lo, hi)) => Some((lo.min(*v), hi.max(*v))),
        });
        Scale { range }
    }

    fn paid(&self, receipt: Option<Decimal>) -> Paid {
        match (receipt, self.range) {
            (None, _) => Paid::None,
            (Some(v), Some((lo, hi))) if v > Decimal::ZERO => {
                if hi == lo {
                    return Paid::Band(MIDDLE_BAND);
                }
                // f64 only to pick the band: v - lo over hi - lo, in [0, 1].
                let at = (v - lo).to_f64().unwrap_or(0.0) / (hi - lo).to_f64().unwrap_or(1.0);
                Paid::Band(((at * BANDS as f64).floor() as usize).min(BANDS - 1))
            }
            (Some(_), _) => Paid::Flat,
        }
    }

    fn legend(&self) -> Option<Legend> {
        let (lo, hi) = self.range?;
        (hi != lo).then(|| Legend { min: dollars(lo), max: dollars(hi) })
    }
}

/// A paid day's bar, in percent of `most` ("" for none).
fn bar(receipt: Option<Decimal>, most: Decimal) -> String {
    match receipt {
        Some(v) if v > Decimal::ZERO => {
            let pct = v.to_f64().unwrap_or(0.0) / most.to_f64().unwrap_or(1.0) * 100.0;
            format!("{:.1}", pct.clamp(0.0, 100.0))
        }
        _ => String::new(),
    }
}

/// A tile's amount in short, for tiles too narrow for it in full: from
/// $1,000 (to the cent, as shown in full) 3 significant digits and k, M or B
/// ("$6.19k", "$12.3k", "$619k", "$1.23M"); `None` below, where the amount in
/// full is short enough.
pub(super) fn short_amount(v: Decimal) -> Option<String> {
    let cents = v.round_dp_with_strategy(2, RoundingStrategy::MidpointAwayFromZero);
    (cents.abs() >= Decimal::ONE_THOUSAND).then(|| with_unit(cents, [2, 1, 0]))
}

/// A tile's amount on a phone, at most 5 characters (6 with a minus or under
/// a cent): to the cent under $10, whole dollars under $1,000, then with a
/// unit ("$3.52", "$26", "$1.2k", "$12k", "$1.2M").
fn rounded_amount(v: Decimal) -> String {
    let away = RoundingStrategy::MidpointAwayFromZero;
    if v.round_dp_with_strategy(2, away).abs() < Decimal::TEN {
        return dollars(v);
    }
    let whole = v.round_dp_with_strategy(0, away);
    if whole.abs() < Decimal::ONE_THOUSAND {
        return dollars(whole).trim_end_matches(".00").to_string();
    }
    with_unit(v, [1, 0, 0])
}

/// `v`, $1,000 or about that either way, in k, M or B with `decimals` places under
/// 10, under 100 and under 1,000 of the unit, moving up a unit when rounding
/// reaches 1,000 ("$999.5k" is "$1.00M").
fn with_unit(v: Decimal, decimals: [u32; 3]) -> String {
    let away = RoundingStrategy::MidpointAwayFromZero;
    let (sign, abs) = (if v.is_sign_negative() { "-" } else { "" }, v.abs());
    let mut unit = Decimal::ONE_THOUSAND;
    for suffix in ["k", "M", "B"] {
        let scaled = abs / unit;
        for (dp, below) in decimals.into_iter().zip([10, 100, 1000]) {
            let r = scaled.round_dp_with_strategy(dp, away);
            if r < Decimal::from(below) {
                return format!("{sign}${r:.prec$}{suffix}", prec = dp as usize);
            }
        }
        unit *= Decimal::ONE_THOUSAND;
    }
    format!("{sign}${}B", (abs / Decimal::from(1_000_000_000)).round_dp_with_strategy(0, away))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{DateTime, Utc};
    use rust_decimal_macros::dec;

    fn d(y: i32, m: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, day).unwrap()
    }

    fn payout(day: NaiveDate, amount: Decimal) -> DailyPayout {
        let paid_at = (day + chrono::Duration::days(1)).and_hms_opt(0, 0, 10).unwrap().and_utc();
        DailyPayout { earned_day: day, paid_at, amount }
    }

    /// One payout a day from `first` to `last`, `f(i)` on the `i`th day.
    fn days(first: NaiveDate, last: NaiveDate, f: &dyn Fn(i64) -> Decimal) -> Vec<DailyPayout> {
        (0..=(last - first).num_days()).map(|i| payout(first + chrono::Duration::days(i), f(i))).collect()
    }

    /// Yesterday in these tests, where they don't say otherwise.
    fn last() -> NaiveDate {
        d(2026, 12, 16)
    }

    fn cal(payouts: &[DailyPayout], asked: Option<&str>) -> Calendar {
        cal_on(payouts, last(), asked)
    }

    /// The page for the month `asked` ("2026-11"), with `yesterday` the last day that can be paid.
    fn cal_on(payouts: &[DailyPayout], yesterday: NaiveDate, asked: Option<&str>) -> Calendar {
        calendar(payouts, yesterday, asked.map(month)).expect("a calendar")
    }

    fn tile<'a>(c: &'a Calendar, date: &str) -> &'a Tile {
        tiles(c).into_iter().find(|t| t.date == date).unwrap_or_else(|| panic!("no tile {date}"))
    }

    fn dates(c: &Calendar) -> Vec<&str> {
        tiles(c).iter().map(|t| t.date.as_str()).collect()
    }

    fn lens(c: &Calendar, weekday: usize) -> &Lens {
        c.lenses.iter().find(|l| l.weekday == weekday).unwrap_or_else(|| panic!("no lens {weekday}"))
    }

    fn rows(l: &Lens) -> Vec<(&str, &str)> {
        l.rows.iter().map(|r| (r.label.as_str(), r.amount.as_str())).collect()
    }

    fn month(text: &str) -> Month {
        Month::parse(text).unwrap_or_else(|| panic!("not a month: {text}"))
    }

    fn tiles(c: &Calendar) -> Vec<&Tile> {
        c.tiles().collect()
    }

    /// The days drawn as a number only: before the first payout, and not paid yet.
    fn off(c: &Calendar) -> (Vec<u32>, Vec<u32>) {
        let (mut before, mut to_come) = (vec![], vec![]);
        for cell in &c.cells {
            match cell {
                Cell::Before(day) => before.push(*day),
                Cell::ToCome(day) => to_come.push(*day),
                Cell::Tile(_) => {}
            }
        }
        (before, to_come)
    }

    /// The header, the page's address, and the addresses ‹ and › lead to.
    fn nav(c: &Calendar) -> (String, String, Option<String>, Option<String>) {
        let address = |m: Option<Month>| m.map(|m| m.to_string());
        (c.month.name(), c.month.to_string(), address(c.prev), address(c.next))
    }

    /// The daily average, the best day and what it paid, where the page says them.
    fn stats(c: &Calendar) -> Option<(&str, &str, &str)> {
        c.stats.as_ref().map(|s| (s.average.as_str(), s.best_label.as_str(), s.best_value.as_str()))
    }

    /// The legend's ends.
    fn legend(c: &Calendar) -> Option<(&str, &str)> {
        c.legend.as_ref().map(|l| (l.min.as_str(), l.max.as_str()))
    }

    fn to(address: &str) -> Option<String> {
        Some(address.into())
    }

    #[test]
    fn the_page_is_the_month_of_the_last_paid_day_in_monday_weeks() {
        let c = cal(&days(d(2026, 10, 1), last(), &|_| dec!(2)), None);
        assert_eq!(nav(&c), ("December 2026".into(), "2026-12".into(), to("2026-11"), None));
        assert!(c.is_latest());
        assert_eq!(tiles(&c).len(), 16);
        assert_eq!((dates(&c)[0], dates(&c)[15]), ("2026-12-01", "2026-12-16"));
        // Dec 1, 2026 is a Tuesday: one blank under Monday.
        assert_eq!(c.blanks, 1);
        assert_eq!(tiles(&c)[0].weekday, 1);
        assert_eq!(c.heads.iter().map(|h| h.name).collect::<Vec<_>>(), WEEKDAYS);
        // The header says the month, a tile its day.
        assert_eq!(tiles(&c).iter().map(|t| t.day).collect::<Vec<_>>(), (1..=16).collect::<Vec<_>>());
        // The rest of the month is there as numbers.
        assert_eq!(off(&c), (vec![], (17..=31).collect()));
        assert_eq!(c.kicker, "Paid so far · Dec 1 – 16 · UTC");
    }

    #[test]
    fn every_month_starts_under_its_weekday_and_takes_four_to_six_weeks() {
        let p = days(d(2026, 6, 1), d(2028, 3, 31), &|_| dec!(1));
        for (month, blanks, days, weeks_of) in [
            ("2026-06", 0, 30, 5), // starts on a Monday
            ("2026-11", 6, 30, 6), // starts on a Sunday
            ("2026-08", 5, 31, 6),
            ("2027-02", 0, 28, 4), // 28 days from a Monday
            ("2028-02", 1, 29, 5), // a leap year
        ] {
            let c = cal_on(&p, d(2028, 3, 31), Some(month));
            assert_eq!((c.blanks, tiles(&c).len(), c.weeks), (blanks, days, weeks_of), "{month}");
            assert_eq!(dates(&c)[0], format!("{month}-01"));
            assert_eq!(dates(&c)[days - 1], format!("{month}-{days}"));
            assert_eq!(off(&c), (vec![], vec![]), "{month}");
        }
    }

    #[test]
    fn before_yesterdays_payout_lands_the_page_ends_on_the_day_before() {
        let c = cal(&days(d(2026, 10, 1), d(2026, 12, 15), &|_| dec!(2)), None);
        assert_eq!(tiles(&c).last().unwrap().date, "2026-12-15");
        assert_eq!(off(&c).1[0], 16);
        // A payout for today (not over yet) never shows.
        let mut p = days(d(2026, 10, 1), last(), &|_| dec!(2));
        p.push(payout(d(2026, 12, 17), dec!(5)));
        let c = cal(&p, None);
        assert_eq!(tiles(&c).last().unwrap().date, "2026-12-16");
        assert_eq!(c.total, "$32.00");
    }

    #[test]
    fn the_first_days_of_a_month_show_the_month_of_the_latest_payout() {
        let paid_to = |latest: NaiveDate| days(d(2026, 10, 1), latest, &|_| dec!(2));
        let (dec_30, dec_31, jan_1) = (d(2026, 12, 30), d(2026, 12, 31), d(2027, 1, 1));
        // Jan 1, between midnight and the payout: December, its last day still to come.
        let c = cal_on(&paid_to(dec_30), dec_31, None);
        assert_eq!(nav(&c), ("December 2026".into(), "2026-12".into(), to("2026-11"), None));
        assert_eq!((c.kicker.as_str(), off(&c)), ("Paid so far · Dec 1 – 30 · UTC", (vec![], vec![31])));
        // Jan 1, paid: December, whole. Nothing of January is paid yet.
        let c = cal_on(&paid_to(dec_31), dec_31, None);
        assert_eq!(nav(&c), ("December 2026".into(), "2026-12".into(), to("2026-11"), None));
        assert_eq!((c.kicker.as_str(), off(&c)), ("Paid · Dec 1 – 31 · UTC", (vec![], vec![])));
        assert_eq!((tiles(&c).len(), c.total.as_str()), (31, "$62.00"));
        // Jan 2, between midnight and the payout: the same.
        let c = cal_on(&paid_to(dec_31), jan_1, None);
        assert_eq!((c.kicker.as_str(), off(&c)), ("Paid · Dec 1 – 31 · UTC", (vec![], vec![])));
        // Jan 2, paid: January with its one day.
        let c = cal_on(&paid_to(jan_1), jan_1, None);
        assert_eq!(nav(&c), ("January 2027".into(), "2027-01".into(), to("2026-12"), None));
        assert_eq!((c.kicker.as_str(), off(&c)), ("Paid so far · Jan 1 · UTC", (vec![], (2..=31).collect())));
        assert_eq!((dates(&c), c.blanks), (vec!["2027-01-01"], 4), "a Friday");
        assert_eq!((c.total.as_str(), stats(&c)), ("$2.00", None));
    }

    #[test]
    fn a_month_that_is_over_is_never_paid_so_far() {
        // The last payout was in September: that page is the latest, and its other days stay unpaid.
        let c = cal(&days(d(2026, 8, 20), d(2026, 9, 10), &|_| dec!(2)), None);
        assert_eq!(nav(&c), ("September 2026".into(), "2026-09".into(), to("2026-08"), None));
        assert_eq!((c.kicker.as_str(), off(&c)), ("Paid · Sep 1 – 10 · UTC", (vec![], (11..=30).collect())));
        assert_eq!(stats(&c).unwrap().0, "$2.00", "over the ten days, not the thirty");
        // December's last days got no payout, and it is Jan 2: December is over.
        let c = cal_on(&days(d(2026, 12, 1), d(2026, 12, 29), &|_| dec!(2)), d(2027, 1, 1), None);
        assert_eq!((c.kicker.as_str(), off(&c)), ("Paid · Dec 1 – 29 · UTC", (vec![], vec![30, 31])));
        // A month before the latest one is whole.
        let c = cal(&days(d(2026, 10, 1), last(), &|_| dec!(2)), Some("2026-11"));
        assert_eq!((c.kicker.as_str(), c.is_latest()), ("Paid · Nov 1 – 30 · UTC", false));
    }

    #[test]
    fn a_history_within_one_month_is_one_page() {
        let c = cal(&days(d(2026, 12, 12), last(), &|i| Decimal::from(i + 1)), None);
        assert_eq!(tiles(&c).len(), 5);
        assert_eq!(nav(&c), ("December 2026".into(), "2026-12".into(), None, None));
        assert_eq!(off(&c), ((1..=11).collect(), (17..=31).collect()));
        assert_eq!(c.kicker, "Paid so far · Dec 12 – 16 · UTC");
        assert_eq!((c.total.as_str(), stats(&c).unwrap().0), ("$15.00", "$3.00"), "over the five days");
        // One day works too.
        let one = cal(&[payout(last(), dec!(3.25))], None);
        assert_eq!(dates(&one), ["2026-12-16"]);
        assert_eq!(one.kicker, "Paid so far · Dec 16 · UTC");
        assert_eq!(one.total, "$3.25");
        assert_eq!(tiles(&one)[0].paid, Paid::Band(MIDDLE_BAND));
        assert_eq!(one.picked().unwrap().date, "2026-12-16");
    }

    #[test]
    fn the_first_payouts_month_starts_on_it() {
        let c = cal(&days(d(2026, 9, 12), last(), &|_| dec!(2)), Some("2026-09"));
        assert_eq!(nav(&c), ("September 2026".into(), "2026-09".into(), None, to("2026-10")));
        assert_eq!(off(&c), ((1..=11).collect(), vec![]));
        assert_eq!(c.kicker, "Paid · Sep 12 – 30 · UTC");
        assert_eq!((c.total.as_str(), stats(&c).unwrap().0), ("$38.00", "$2.00"), "over the 19 days");
        // Sep 1, 2026 is a Tuesday: the days before the first payout keep the weeks in line.
        assert_eq!((c.blanks, c.weeks, tiles(&c)[0].weekday), (1, 5, 5));
    }

    #[test]
    fn a_month_without_any_payout_between_two_is_a_page() {
        let mut p = days(d(2026, 9, 1), d(2026, 9, 30), &|_| dec!(4));
        p.extend(days(d(2026, 11, 1), last(), &|_| dec!(2)));
        assert_eq!(nav(&cal(&p, Some("2026-11"))).2, to("2026-10"));
        let c = cal(&p, Some("2026-10"));
        assert_eq!(nav(&c), ("October 2026".into(), "2026-10".into(), to("2026-09"), to("2026-11")));
        assert_eq!(tiles(&c).len(), 31);
        assert!(tiles(&c).iter().all(|t| t.paid == Paid::None && t.amount == "no payout"));
        assert_eq!(c.kicker, "Paid · Oct 1 – 31 · UTC");
        assert_eq!((c.total.as_str(), stats(&c), legend(&c)), ("$0.00", None, None));
        assert_eq!(c.picked().unwrap().date, "2026-10-31", "without a best day, the last day");
    }

    #[test]
    fn a_step_is_one_month_also_over_the_new_year_and_an_older_page_names_its_year() {
        let p = days(d(2025, 11, 5), d(2027, 1, 10), &|_| dec!(1));
        let mut c = cal_on(&p, d(2027, 1, 10), None);
        let mut seen = vec![nav(&c).1];
        while let Some(prev) = nav(&c).2 {
            let from = nav(&c).1;
            c = cal_on(&p, d(2027, 1, 10), Some(&prev));
            assert_eq!(nav(&c).3, Some(from), "› from {prev} leads back");
            seen.push(prev);
        }
        seen.reverse();
        let year = (1..=12).map(|m| format!("2026-{m:02}"));
        let all: Vec<String> =
            ["2025-11".into(), "2025-12".into()].into_iter().chain(year).chain(["2027-01".into()]).collect();
        assert_eq!(seen, all, "every month from the first payout's to the latest one's");
        let c = cal_on(&p, d(2027, 1, 10), Some("2025-12"));
        assert_eq!((nav(&c).0.as_str(), c.kicker.as_str()), ("December 2025", "Paid · Dec 1 – 31 · UTC"));
    }

    #[test]
    fn a_month_out_of_range_gives_the_nearest_page() {
        let p = days(d(2026, 9, 12), last(), &|_| dec!(1));
        for (asked, shown) in [
            ("2026-08", "2026-09"),
            ("1999-01", "2026-09"),
            ("0000-01", "2026-09"),
            ("2026-10", "2026-10"),
            ("2027-01", "2026-12"),
            ("9999-12", "2026-12"),
        ] {
            assert_eq!(nav(&cal(&p, Some(asked))).1, shown, "{asked}");
        }
    }

    #[test]
    fn the_first_and_the_last_dates_there_are_make_a_page_and_no_panic() {
        let at = |earned_day| DailyPayout { earned_day, paid_at: DateTime::<Utc>::MIN_UTC, amount: dec!(3) };
        let p = [at(NaiveDate::MIN), at(NaiveDate::MAX)];
        let latest = calendar(&p, NaiveDate::MAX, None).unwrap();
        assert_eq!((tiles(&latest).len(), latest.next), (31, None));
        assert_eq!(tiles(&latest)[30].date, NaiveDate::MAX.to_string());
        assert_eq!(latest.kicker, "Paid · Dec 1 – 31 · UTC");
        let earliest = calendar(&p, NaiveDate::MAX, Some(Month::of(NaiveDate::MIN))).unwrap();
        assert_eq!((tiles(&earliest).len(), earliest.prev), (31, None));
        assert_eq!(tiles(&earliest)[0].date, NaiveDate::MIN.to_string());
        assert!(earliest.lenses.iter().all(|l| l.rows.len() >= 4));
        let only = calendar(&p[..1], NaiveDate::MIN, Some(Month::of(NaiveDate::MAX))).unwrap();
        assert_eq!((tiles(&only).len(), only.prev, only.next), (1, None, None));
        assert_eq!(Month::of(NaiveDate::MIN).prev(), None);
        assert_eq!(Month::of(NaiveDate::MAX).next(), None);
        assert_eq!(Month::of(NaiveDate::MAX).last(), NaiveDate::MAX);
    }

    #[test]
    fn the_month_in_the_address_is_a_four_digit_year_and_a_two_digit_month() {
        assert_eq!(Month::parse("2026-12"), Some(Month::of(d(2026, 12, 31))));
        assert_eq!(Month::parse("2026-01").map(|m| m.to_string()).as_deref(), Some("2026-01"));
        for bad in [
            "",
            "-",
            "2026",
            "2026-",
            "2026-1",
            "2026-13",
            "2026-00",
            "2026-11-01",
            "26-11",
            "02026-11",
            "+026-11",
            "-026-11",
            "2026-+1",
            " 2026-11",
            "2026-11 ",
            "2026/11",
            "202611",
            "yesterday",
            "<script>",
        ] {
            assert_eq!(Month::parse(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn total_average_and_best_day_add_up_in_decimal() {
        let november = |f: &dyn Fn(i64) -> Decimal| cal(&days(d(2026, 11, 1), last(), f), Some("2026-11"));
        // 30 × $1.005: $30.15 exactly; the average rounds half away from zero.
        let c = november(&|_| dec!(1.005));
        assert_eq!(c.total, "$30.15");
        // A tie goes to the earliest day.
        assert_eq!(stats(&c), Some(("$1.01", "Best day · Nov 1", "$1.01")));
        // December pays more, but isn't on the page.
        let c = november(&|i| match i {
            10 | 13 => dec!(9.99),
            30.. => dec!(50),
            _ => dec!(0.1),
        });
        // 28 × $0.10 + 2 × $9.99 = $22.78; no float drift.
        assert_eq!(c.total, "$22.78");
        assert_eq!(stats(&c), Some(("$0.76", "Best day · Nov 11", "$9.99")));
        assert_eq!(c.picked().unwrap().date, "2026-11-11", "the best day is selected");
        assert!(c.heads[2].on && c.heads.iter().filter(|h| h.on).count() == 1, "Wednesday's column");
    }

    #[test]
    fn days_without_a_payout_are_neutral_tiles_and_count_as_nothing_paid() {
        let mut p = days(d(2026, 11, 1), last(), &|_| dec!(3));
        p.retain(|x| x.earned_day != d(2026, 11, 4) && x.earned_day != d(2026, 11, 11));
        let c = cal(&p, Some("2026-11"));
        let t = tile(&c, "2026-11-04");
        assert_eq!(t.paid, Paid::None);
        assert_eq!(t.amount, "no payout");
        assert_eq!(t.aria, "Wed Nov 4, no payout");
        assert_eq!(t.bar, "");
        // 28 × $3 over 30 days.
        assert_eq!(c.total, "$84.00");
        assert_eq!(stats(&c).unwrap().0, "$2.80");
        // The rest paid the same: one band, the middle one, which needs no legend.
        assert!(tiles(&c).iter().filter(|t| t.paid != Paid::None).all(|t| t.paid == Paid::Band(MIDDLE_BAND)));
        assert_eq!(legend(&c), None);
    }

    #[test]
    fn zero_and_negative_payouts_are_neutral_and_exact_never_green() {
        let p = days(d(2026, 11, 1), d(2026, 11, 30), &|i| match i {
            3 => dec!(0),
            5 => dec!(-12.5),
            _ => Decimal::from(i),
        });
        let c = cal(&p, None);
        let zero = tile(&c, "2026-11-04");
        assert_eq!((zero.paid, zero.amount.as_str(), zero.bar.as_str()), (Paid::Flat, "$0.00", ""));
        assert_eq!(zero.aria, "Wed Nov 4, $0.00 paid");
        let neg = tile(&c, "2026-11-06");
        assert_eq!((neg.paid, neg.amount.as_str(), neg.bar.as_str()), (Paid::Flat, "-$12.50", ""));
        assert_eq!(neg.aria, "Fri Nov 6, -$12.50 paid");
        // Bands and legend from the days that paid something: $1 (day 1) to $29.
        assert_eq!(legend(&c), Some(("$1.00", "$29.00")));
        assert_eq!(tile(&c, "2026-11-02").paid, Paid::Band(0));
        assert_eq!(tile(&c, "2026-11-30").paid, Paid::Band(6));
        // The total counts the negative day as it is.
        let sum: Decimal = (1..30).filter(|i| *i != 3 && *i != 5).map(Decimal::from).sum::<Decimal>() - dec!(12.5);
        assert_eq!(c.total, dollars(sum));
    }

    #[test]
    fn seven_bands_span_the_least_to_the_most_paid_of_the_page() {
        let c = cal(&days(d(2026, 11, 1), d(2026, 11, 30), &|i| Decimal::from(i + 1)), None);
        let bands: Vec<usize> = tiles(&c)
            .iter()
            .map(|t| match t.paid {
                Paid::Band(b) => b,
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(bands[0], 0);
        assert_eq!(bands[29], 6);
        assert!(bands.windows(2).all(|w| w[0] <= w[1]), "{bands:?}");
        for b in 0..BANDS {
            assert!(bands.contains(&b), "band {b} unused: {bands:?}");
        }
        assert_eq!(legend(&c), Some(("$1.00", "$30.00")));
        // Bars are each day against the best one.
        assert_eq!(tile(&c, "2026-11-30").bar, "100.0");
        assert_eq!(tile(&c, "2026-11-15").bar, "50.0");
        // Bands are relative to the page: the days of an older one don't count.
        let p = days(d(2026, 10, 1), last(), &|i| if i < 31 { dec!(100) } else { Decimal::from(i) });
        let older = cal(&p, Some("2026-10"));
        assert!(tiles(&older).iter().all(|t| t.paid == Paid::Band(MIDDLE_BAND)), "all $100 there");
        assert_eq!(legend(&older), None);
        let november = cal(&p, Some("2026-11"));
        assert_eq!(legend(&november), Some(("$31.00", "$60.00")));
        assert_eq!(tile(&november, "2026-11-30").paid, Paid::Band(6));
    }

    #[test]
    fn tiles_say_the_amount_in_full_and_from_1000_also_short_for_narrow_tiles() {
        let c = cal(
            &days(d(2026, 11, 1), d(2026, 11, 30), &|i| match i {
                2 => dec!(12345.67),
                3 => dec!(999.5),
                _ => dec!(1234.5),
            }),
            None,
        );
        let big = tile(&c, "2026-11-03");
        assert_eq!((big.amount.as_str(), big.short.as_str()), ("$12,345.67", "$12.3k"));
        assert_eq!(big.aria, "Tue Nov 3, $12,345.67 paid", "the label is exact");
        assert_eq!(big.full, "$12,345.67");
        let small = tile(&c, "2026-11-04");
        assert_eq!(
            (small.amount.as_str(), small.short.as_str()),
            ("$999.50", "$999.50"),
            "nothing shorter under $1,000"
        );
        assert_eq!(c.chars, "$12,345.67".len(), "the longest amount in full");
        assert_eq!(c.short_chars, "$999.50".len(), "the longest a narrow tile says");
        assert!(c.shortens);
        // A page under $1,000 a day has nothing to shorten.
        let c = cal(&days(d(2026, 11, 1), last(), &|_| dec!(32.58)), None);
        assert!(!c.shortens);
        assert_eq!((c.chars, c.short_chars), (6, 6));
    }

    #[test]
    fn from_1000_the_short_amount_keeps_3_significant_digits() {
        let short = |v| short_amount(v);
        assert_eq!(short(dec!(32.58)), None);
        assert_eq!(short(dec!(999.99)), None);
        assert_eq!(short(dec!(-999.99)), None);
        assert_eq!(short(dec!(999.995)).as_deref(), Some("$1.00k"), "rounded to the cent first, as shown in full");
        assert_eq!(short(dec!(1000)).as_deref(), Some("$1.00k"));
        assert_eq!(short(dec!(6194.54)).as_deref(), Some("$6.19k"));
        assert_eq!(short(dec!(9994.99)).as_deref(), Some("$9.99k"));
        assert_eq!(short(dec!(9995)).as_deref(), Some("$10.0k"));
        assert_eq!(short(dec!(12345.67)).as_deref(), Some("$12.3k"));
        assert_eq!(short(dec!(99950)).as_deref(), Some("$100k"));
        assert_eq!(short(dec!(619400)).as_deref(), Some("$619k"));
        assert_eq!(short(dec!(999500)).as_deref(), Some("$1.00M"));
        assert_eq!(short(dec!(1234567.89)).as_deref(), Some("$1.23M"));
        assert_eq!(short(dec!(2500000000)).as_deref(), Some("$2.50B"));
        assert_eq!(short(dec!(-1234.5)).as_deref(), Some("-$1.23k"));
    }

    #[test]
    fn on_a_phone_a_tile_says_a_rounded_amount_of_at_most_six_characters() {
        for (paid, said) in [
            (dec!(0), "$0.00"),
            (dec!(0.004), "<$0.01"),
            (dec!(3.524), "$3.52"),
            (dec!(9.994), "$9.99"),
            (dec!(9.995), "$10"),
            (dec!(26.00), "$26"),
            (dec!(32.58), "$33"),
            (dec!(999.49), "$999"),
            (dec!(999.5), "$1.0k"),
            (dec!(1049.99), "$1.0k"),
            (dec!(1050), "$1.1k"),
            (dec!(1234.5), "$1.2k"),
            (dec!(9949.99), "$9.9k"),
            (dec!(9950), "$10k"),
            (dec!(12345.67), "$12k"),
            (dec!(619400), "$619k"),
            (dec!(999500), "$1.0M"),
            (dec!(1234567.89), "$1.2M"),
            (dec!(2500000000), "$2.5B"),
            (dec!(-1.25), "-$1.25"),
            (dec!(-12.5), "-$13"),
            (dec!(-1049.99), "-$1.0k"),
            (dec!(-1234.5), "-$1.2k"),
        ] {
            assert_eq!(rounded_amount(paid), said, "{paid}");
            assert!(said.len() <= 6, "{said}");
        }
        let c = cal(&days(d(2026, 12, 1), last(), &|i| Decimal::from(i) + dec!(20.4)), None);
        let t = tile(&c, "2026-12-03");
        assert_eq!((t.rounded.as_str(), t.full.as_str()), ("$22", "$22.40"), "the exact amount stays a tap away");
        assert_eq!(t.aria, "Thu Dec 3, $22.40 paid", "and is what a screen reader hears");
    }

    #[test]
    fn a_page_where_no_day_paid_above_zero_says_its_total_and_no_average_or_best_day() {
        let c = cal(&days(d(2026, 11, 17), last(), &|i| if i == 20 { dec!(-1.25) } else { Decimal::ZERO }), None);
        assert_eq!((c.total.as_str(), stats(&c), legend(&c)), ("-$1.25", None, None));
        assert!(tiles(&c).iter().all(|t| t.vs.is_empty()), "nothing to compare a day with");
        assert_eq!(c.picked().unwrap().date, "2026-12-16", "the lens starts on the last day");
        assert_eq!(c.lenses.len(), 7);
    }

    #[test]
    fn a_page_of_one_day_says_no_average_or_best_day_and_one_of_two_does() {
        let one = cal(&[payout(last(), dec!(3.25))], None);
        assert_eq!((one.total.as_str(), stats(&one), legend(&one)), ("$3.25", None, None));
        assert_eq!((one.picked().unwrap().date.as_str(), one.picked().unwrap().vs.as_str()), ("2026-12-16", ""));
        let two = cal(&days(d(2026, 12, 15), last(), &|i| Decimal::from(3 - i)), None);
        assert_eq!(stats(&two), Some(("$2.50", "Best day · Dec 15", "$3.00")));
        assert_eq!(legend(&two), Some(("$2.00", "$3.00")));
        assert_eq!(tile(&two, "2026-12-16").vs, "−$0.50 vs daily avg.");
        // It is the page's days that count, not those with a payout: the 15th paid, the 16th's is missing.
        let mut p = days(d(2026, 12, 15), d(2027, 1, 1), &|_| dec!(4));
        p.retain(|x| x.earned_day == d(2026, 12, 15) || x.earned_day >= d(2027, 1, 1));
        let december = cal_on(&p, d(2027, 1, 1), Some("2026-12"));
        assert_eq!(stats(&december), Some(("$0.24", "Best day · Dec 15", "$4.00")), "$4 over 17 days");
        assert_eq!(legend(&december), None, "one amount");
    }

    #[test]
    fn amounts_too_large_to_add_up_have_no_total_or_average() {
        let c = cal(&days(d(2026, 12, 15), last(), &|_| Decimal::MAX), None);
        assert_eq!(c.total, "—");
        let (average, best, _) = stats(&c).unwrap();
        assert_eq!((average, best), ("—", "Best day · Dec 15"));
        assert!(tiles(&c).iter().all(|t| t.vs.is_empty() && t.bar == "100.0"));
    }

    #[test]
    fn the_weekday_lens_lists_each_weekday_of_the_page_with_its_average() {
        // Mondays (Nov 23, 30, Dec 7, 14) pay $29.17, $27.75, $26.33, $32.58.
        let mondays = [
            (d(2026, 11, 23), dec!(29.17)),
            (d(2026, 11, 30), dec!(27.75)),
            (d(2026, 12, 7), dec!(26.33)),
            (d(2026, 12, 14), dec!(32.58)),
        ];
        let mut p = days(d(2026, 11, 17), last(), &|_| dec!(28.8));
        for x in &mut p {
            if let Some((_, v)) = mondays.iter().find(|(day, _)| *day == x.earned_day) {
                x.amount = *v;
            }
        }
        let c = cal(&p, None);
        let t = c.picked().unwrap();
        assert_eq!((t.head.as_str(), t.full.as_str()), ("Mon, Dec 14", "$32.58"));
        // December: 14 × 28.80 + 58.91 = 462.11 over 16 days; average 28.8819 → +3.698.
        assert_eq!((c.total.as_str(), stats(&c)), ("$462.11", Some(("$28.88", "Best day · Dec 14", "$32.58"))));
        assert_eq!(t.vs, "+$3.70 vs daily avg.");
        assert_eq!(tile(&c, "2026-12-07").vs, "−$2.55 vs daily avg.");
        // The lens reaches back into November, but not before the first payout (Tue Nov 17).
        let monday = lens(&c, 0);
        assert_eq!(monday.title, "4 Mondays · avg. $28.96");
        assert_eq!(
            rows(monday),
            [("Nov 23", "$29.17"), ("Nov 30", "$27.75"), ("Dec 7", "$26.33"), ("Dec 14", "$32.58")]
        );
        assert_eq!(monday.rows[3].bar, "100.0");
        // Every weekday of the page has its lens, Monday first; the first payout's still has five.
        assert_eq!(c.lenses.iter().map(|l| l.weekday).collect::<Vec<_>>(), (0..7).collect::<Vec<_>>());
        assert_eq!(lens(&c, 1).title, "Last 5 Tuesdays · avg. $28.80");
        assert_eq!(rows(lens(&c, 1))[0].0, "Nov 17");
    }

    #[test]
    fn the_lens_lists_the_last_five_up_to_the_pages_last_paid_day() {
        let c = cal(&days(d(2026, 9, 1), last(), &|i| Decimal::from(i + 1)), Some("2026-11"));
        // Nov 30 is a Monday; December's Mondays come after the page.
        let monday = lens(&c, 0);
        assert_eq!(monday.title, "Last 5 Mondays · avg. $77.00");
        assert_eq!(
            rows(monday).iter().map(|r| r.0).collect::<Vec<_>>(),
            ["Nov 2", "Nov 9", "Nov 16", "Nov 23", "Nov 30"]
        );
        // November has four Tuesdays: the fifth is October's last.
        assert_eq!(
            rows(lens(&c, 1)).iter().map(|r| r.0).collect::<Vec<_>>(),
            ["Oct 27", "Nov 3", "Nov 10", "Nov 17", "Nov 24"]
        );
        // Of a month's first days, only their weekdays have a lens.
        let c = cal_on(&days(d(2026, 9, 1), d(2026, 12, 2), &|_| dec!(2)), d(2026, 12, 2), None);
        assert_eq!(
            c.lenses.iter().map(|l| l.title.as_str()).collect::<Vec<_>>(),
            ["Last 5 Tuesdays · avg. $2.00", "Last 5 Wednesdays · avg. $2.00"]
        );
    }

    #[test]
    fn the_lens_reaches_over_the_new_year_and_shares_one_bar_scale_with_the_tiles() {
        // January pays $20 a day and $10 on the 5th, December $10 and $40 on Fri Dec 25; Fri Dec 11 got no payout.
        let mut p = days(d(2026, 11, 20), d(2027, 1, 5), &|i| match i {
            35 => dec!(40),
            42..=45 => dec!(20),
            _ => dec!(10),
        });
        p.retain(|x| x.earned_day != d(2026, 12, 11));
        let c = cal_on(&p, d(2027, 1, 5), None);
        let friday = lens(&c, 4);
        assert_eq!(friday.title, "Last 5 Fridays · avg. $16.00", "$80 over five, the missing one as $0");
        assert_eq!(
            rows(friday),
            [
                ("Dec 4", "$10.00"),
                ("Dec 11", "no payout"),
                ("Dec 18", "$10.00"),
                ("Dec 25", "$40.00"),
                ("Jan 1", "$20.00")
            ]
        );
        let bars: Vec<&str> = friday.rows.iter().map(|r| r.bar.as_str()).collect();
        assert_eq!(bars, ["25.0", "", "25.0", "100.0", "50.0"]);
        assert!(friday.rows[1].none);
        // The most paid in any lens is every bar's 100%, on the tiles too.
        assert_eq!(
            tiles(&c).iter().map(|t| t.bar.as_str()).collect::<Vec<_>>(),
            ["50.0", "50.0", "50.0", "50.0", "25.0"]
        );
        assert_eq!(lens(&c, 0).rows.last().unwrap().bar, "50.0");
        // The rest stays the month's own.
        assert_eq!(legend(&c), Some(("$10.00", "$20.00")));
        assert_eq!((c.total.as_str(), stats(&c)), ("$90.00", Some(("$18.00", "Best day · Jan 1", "$20.00"))));
        assert_eq!(c.picked().unwrap().vs, "+$2.00 vs daily avg.");
    }

    #[test]
    fn every_day_of_every_page_has_its_own_row_in_its_weekdays_lens() {
        let (first, latest) = (d(2025, 12, 9), d(2028, 3, 20));
        let p = days(first, latest, &|i| Decimal::from(i % 11));
        let mut c = cal_on(&p, latest, None);
        let mut pages = 1;
        loop {
            for t in tiles(&c) {
                let l = lens(&c, t.weekday);
                let row: Vec<_> = l.rows.iter().filter(|r| r.date == t.date).collect();
                assert_eq!(row.len(), 1, "{} in {}", t.date, l.title);
                assert_eq!((&row[0].amount, &row[0].bar), (&t.full, &t.bar));
            }
            for l in &c.lenses {
                assert!((1..=c.rows).contains(&l.rows.len()), "{}", l.title);
                assert!(l.rows.windows(2).all(|w| w[0].date < w[1].date), "oldest first: {:?}", l.rows);
                assert!(l.rows[0].date >= first.to_string(), "{:?}", l.rows[0]);
            }
            let Some(prev) = nav(&c).2 else { break };
            c = cal_on(&p, latest, Some(&prev));
            pages += 1;
        }
        assert_eq!(pages, 28);
    }

    #[test]
    fn a_lens_needs_a_row_for_each_week_of_payouts_up_to_five() {
        let latest = last();
        for (days, rows) in [(1, 1), (3, 1), (7, 1), (8, 2), (14, 2), (15, 3), (22, 4), (28, 4), (29, 5), (900, 5)] {
            let first = latest - chrono::Duration::days(days - 1);
            assert_eq!(most_rows(first, latest), rows, "{days} days");
        }
        assert_eq!(most_rows(NaiveDate::MIN, NaiveDate::MIN), 1);
        assert_eq!(most_rows(NaiveDate::MIN, NaiveDate::MAX), 5);
    }

    #[test]
    fn the_lens_says_a_day_level_with_the_average_and_one_without_a_payout() {
        let mut p = days(d(2026, 11, 17), last(), &|_| dec!(2));
        p.retain(|x| x.earned_day != d(2026, 12, 7));
        let c = cal(&p, None);
        // 15 × $2 over 16 days: $1.875.
        assert_eq!(tile(&c, "2026-12-07").vs, "−$1.88 vs daily avg.");
        assert_eq!(tile(&c, "2026-12-07").full, "no payout");
        let monday = lens(&c, 0);
        assert_eq!(monday.title, "4 Mondays · avg. $1.50", "the missing one counts as $0");
        assert!(monday.rows.iter().any(|r| r.amount == "no payout" && r.none && r.bar.is_empty()));
        assert!(monday.rows.iter().filter(|r| !r.none).all(|r| r.amount == "$2.00"));
        let level = cal(&days(d(2026, 11, 17), last(), &|_| dec!(2)), None);
        assert_eq!(tiles(&level)[0].vs, "same as the daily avg.");
        // One day's lens has one row.
        let one = cal(&[payout(last(), dec!(3))], None);
        assert_eq!(one.lenses.len(), 1);
        assert_eq!(one.lenses[0].title, "1 Wednesday · avg. $3.00");
    }

    #[test]
    fn no_payout_yet_is_no_calendar() {
        assert!(calendar(&[], last(), None).is_none());
        // Only a payout for today, not over yet.
        assert!(calendar(&[payout(d(2026, 12, 17), dec!(1))], last(), None).is_none());
    }

    /// The last 30 days, with `yesterday` the last day that can be paid.
    fn cal_30(payouts: &[DailyPayout], yesterday: NaiveDate) -> Calendar {
        last_30(payouts, yesterday).expect("a calendar")
    }

    /// What the grid says for each day, in order: "-28" before the first payout, "+17" not paid yet.
    fn labels(c: &Calendar) -> Vec<String> {
        let sign = |cell: &Cell| match cell {
            Cell::Before(day) => ("-", *day),
            Cell::Tile(tile) => ("", tile.day),
            Cell::ToCome(day) => ("+", *day),
        };
        c.cells.iter().map(sign).enumerate().map(|(i, (sign, day))| format!("{sign}{}", c.label(&i, &day))).collect()
    }

    #[test]
    fn the_last_30_days_are_the_charts_with_its_total_average_and_best_day() {
        // A cent that only adds up over all 30 days, a gap and a negative day inside, more paid just before.
        let mut p = days(d(2026, 9, 1), last(), &|i| Decimal::from(i % 7) + dec!(1.005));
        p.retain(|x| x.earned_day != d(2026, 12, 3));
        p.iter_mut().filter(|x| x.earned_day == d(2026, 12, 9)).for_each(|x| x.amount = dec!(-2.5));
        p.iter_mut().filter(|x| x.earned_day == d(2026, 11, 16)).for_each(|x| x.amount = dec!(900));
        let chart = rewards_chart::month(&History::new(&p, last()));
        let c = cal_30(&p, last());
        assert_eq!(dates(&c), chart.days.iter().map(|x| x.date.to_string()).collect::<Vec<_>>());
        assert_eq!((dates(&c)[0], dates(&c)[29]), ("2026-11-17", "2026-12-16"));
        assert_eq!(c.total, dollars(chart.total.unwrap()));
        let best = chart.best.unwrap();
        let label = format!("Best day · {}", best.date.format("%b %-d"));
        let average = dollars(chart.average.unwrap());
        assert_eq!(stats(&c), Some((average.as_str(), label.as_str(), dollars(best.amount).as_str())));
        assert_eq!(c.picked().unwrap().date, best.date.to_string(), "the best day is selected");
        assert_eq!(c.kicker, "Last 30 days · Nov 17 – Dec 16 · UTC");
        assert!(c.is_last_30() && c.is_latest() && c.prev.is_none() && c.next.is_none());
        assert_eq!(c.paid, rewards_chart::paid_key(&p, last()));
        // Bands and legend are those of the 30 days. The $900 isn't among them, but it is among the last
        // five Mondays, and the tiles share one bar scale with the lists, as on a month.
        assert_eq!(legend(&c), Some(("$1.01", "$7.01")));
        assert_eq!((lens(&c, 0).rows[0].label.as_str(), lens(&c, 0).rows[0].bar.as_str()), ("Nov 16", "100.0"));
        assert_eq!(c.picked().unwrap().bar, "0.8", "$7.005 of $900");
        assert_eq!(tile(&c, "2026-12-03").paid, Paid::None);
        assert_eq!(tile(&c, "2026-12-09").paid, Paid::Flat);
        assert!(!cal(&p, None).is_last_30(), "a month isn't");
    }

    #[test]
    fn the_last_30_days_are_five_or_six_monday_weeks_that_name_the_month_where_it_starts() {
        let p = days(d(2026, 1, 1), d(2027, 3, 31), &|_| dec!(2));
        for back in 0..60 {
            let end = d(2027, 3, 31) - chrono::Duration::days(back);
            let c = cal_30(&p, end);
            assert_eq!((tiles(&c).len(), c.cells.len()), (30, 30), "{end}");
            assert_eq!(c.blanks, tiles(&c)[0].weekday, "{end}: the first day is under its weekday");
            assert_eq!(c.weeks, if c.blanks > 5 { 6 } else { 5 }, "{end}");
            for (t, label) in tiles(&c).iter().zip(labels(&c)) {
                let date: NaiveDate = t.date.parse().unwrap();
                let named = date.day() == 1 || t.date == dates(&c)[0];
                assert_eq!(label, date.format(if named { "%b %-d" } else { "%-d" }).to_string(), "{end}");
            }
            assert!(tiles(&c).iter().all(|t| lens(&c, t.weekday).rows.iter().any(|r| r.date == t.date)), "{end}");
            assert!(c.lenses.iter().all(|l| l.rows.len() <= c.rows), "{end}");
        }
        // February within them: two months are named, and the first day.
        let c = cal_30(&p, d(2027, 3, 1));
        let named: Vec<String> = labels(&c).into_iter().filter(|l| l.contains(' ')).collect();
        assert_eq!(named, ["Jan 31", "Feb 1", "Mar 1"]);
        // A month's days are their number, its 1st too.
        assert_eq!(labels(&cal_on(&p, d(2027, 3, 31), Some("2027-02")))[0], "1");
    }

    #[test]
    fn a_shorter_history_counts_the_days_there_are_in_the_last_30() {
        let c = cal_30(&days(d(2026, 12, 12), last(), &|i| Decimal::from(i + 1)), last());
        assert_eq!(dates(&c), ["2026-12-12", "2026-12-13", "2026-12-14", "2026-12-15", "2026-12-16"]);
        assert_eq!(c.kicker, "Last 5 days · Dec 12 – 16 · UTC");
        assert_eq!((c.total.as_str(), stats(&c).unwrap().0), ("$15.00", "$3.00"), "over the five days");
        // The days before keep their place: the grid is as tall as with 30 days.
        assert_eq!((c.cells.len(), c.weeks, off(&c).0.len()), (30, 5, 25));
        let named: Vec<String> = labels(&c).into_iter().filter(|l| l.contains(' ')).collect();
        assert_eq!(named, ["-Nov 17", "-Dec 1", "Dec 12"], "the first day paid says its month too");
        // One day.
        let one = cal_30(&[payout(last(), dec!(3.25))], last());
        assert_eq!((one.kicker.as_str(), one.total.as_str()), ("Last day · Dec 16 · UTC", "$3.25"));
        assert_eq!(stats(&one), Some(("$3.25", "Best day · Dec 16", "$3.25")), "as the chart says them");
        // None.
        assert!(last_30(&[], last()).is_none());
        assert!(last_30(&[payout(d(2026, 12, 17), dec!(1))], last()).is_none(), "today isn't over yet");
    }

    #[test]
    fn before_yesterdays_payout_lands_it_counts_as_nothing_and_is_not_paid_yet() {
        let p = days(d(2026, 10, 1), d(2026, 11, 30), &|_| dec!(2));
        let c = cal_30(&p, d(2026, 12, 1));
        assert_eq!(c.kicker, "Last 30 days · Nov 2 – Dec 1 · UTC");
        assert_eq!((tiles(&c).len(), c.total.as_str(), stats(&c).unwrap().0), (29, "$58.00", "$1.93"));
        assert_eq!(tiles(&c)[0].vs, "+$0.07 vs daily avg.");
        // It is in no band and no list: Dec 1 is a Tuesday.
        assert!(legend(&c).is_none() && tiles(&c).iter().all(|t| t.paid == Paid::Band(MIDDLE_BAND)));
        assert_eq!(lens(&c, 1).rows.last().unwrap().label, "Nov 24");
        let said = labels(&c);
        assert_eq!((said[0].as_str(), said[28].as_str(), said[29].as_str()), ("Nov 2", "30", "+Dec 1"));
    }

    #[test]
    fn days_after_payouts_stopped_got_no_payout_and_count_in_the_last_30() {
        // The last payout is Nov 20's: the days since are over.
        let c = cal_30(&days(d(2026, 10, 1), d(2026, 11, 20), &|_| dec!(3)), last());
        assert_eq!((c.kicker.as_str(), c.total.as_str()), ("Last 30 days · Nov 17 – Dec 16 · UTC", "$12.00"));
        assert_eq!((stats(&c).unwrap().0, tile(&c, "2026-12-16").paid), ("$0.40", Paid::None));
        // None in the 30 days: a total of $0, still a grid, and a day selected.
        let c = cal_30(&days(d(2026, 8, 20), d(2026, 9, 10), &|_| dec!(2)), last());
        assert_eq!((tiles(&c).len(), c.total.as_str(), legend(&c)), (30, "$0.00", None));
        assert_eq!((c.picked().unwrap().date.as_str(), c.lenses.len()), ("2026-12-16", 7));
    }

    #[test]
    fn the_last_30_days_say_the_charts_figures_at_every_moment() {
        let paid = |first, latest| days(first, latest, &|i| Decimal::from(i % 9) + dec!(1.115));
        let mut gaps = paid(d(2026, 9, 1), last());
        gaps.retain(|x| x.earned_day.day() % 5 != 0);
        let mut below = days(d(2026, 12, 10), d(2026, 12, 15), &|_| dec!(-1));
        below.extend(days(d(2026, 9, 1), d(2026, 9, 3), &|_| dec!(4)));
        for (name, p) in [
            ("full", paid(d(2026, 9, 1), last())),
            ("short", paid(d(2026, 12, 12), last())),
            ("pending", paid(d(2026, 9, 1), d(2026, 12, 15))),
            ("short and pending", paid(d(2026, 12, 12), d(2026, 12, 15))),
            ("stopped", paid(d(2026, 9, 1), d(2026, 11, 28))),
            ("stopped before the 30 days", paid(d(2026, 9, 1), d(2026, 10, 28))),
            ("gaps", gaps),
            ("one day", paid(last(), last())),
            ("one day and pending", paid(d(2026, 12, 15), d(2026, 12, 15))),
            ("all $0", days(d(2026, 9, 1), last(), &|_| dec!(0))),
            ("nothing above $0, and pending", below),
            ("too large to add up", days(d(2026, 12, 1), last(), &|_| Decimal::MAX)),
        ] {
            let chart = rewards_chart::month(&History::new(&p, last()));
            let c = cal_30(&p, last());
            let or_dash = |v: Option<Decimal>| v.map_or("—".to_string(), dollars);
            let best = chart.best.unwrap();
            let label = format!("Best day · {}", best.date.format("%b %-d"));
            assert_eq!(c.total, or_dash(chart.total), "{name}");
            let (average, amount) = (or_dash(chart.average), dollars(best.amount));
            assert_eq!(stats(&c), Some((average.as_str(), label.as_str(), amount.as_str())), "{name}");
            let from = chart.days.iter().find(|day| day.amount.is_some()).unwrap().date;
            assert!(c.kicker.ends_with(&format!(" · {} · UTC", span_label(from, last()))), "{name}: {}", c.kicker);
            assert_eq!(
                c.picked().map(|t| t.vs.is_empty()),
                Some(chart.average.is_none()),
                "{name}: against the average"
            );
        }
    }

    #[test]
    fn the_last_30_days_over_the_new_year_leave_the_year_out() {
        let c = cal_30(&days(d(2026, 10, 1), d(2027, 1, 5), &|_| dec!(2)), d(2027, 1, 5));
        assert_eq!(c.kicker, "Last 30 days · Dec 7 – Jan 5 · UTC");
        assert_eq!(c.total, "$60.00");
    }

    /// The panel is as tall on a month as on the last 30 days: the rows kept free are the same.
    #[test]
    fn a_month_and_the_last_30_days_keep_the_same_rows_free() {
        for (first, latest) in [
            (d(2026, 9, 1), last()),
            (d(2026, 12, 3), last()),
            (d(2026, 12, 3), d(2026, 12, 15)),
            (d(2026, 11, 20), d(2026, 11, 22)), // stopped: the days since count in the 30
            (last(), last()),
        ] {
            let p = days(first, latest, &|_| dec!(2));
            let c = cal_30(&p, last());
            assert_eq!(c.rows, cal(&p, None).rows, "{first} to {latest}");
            assert!(c.lenses.iter().all(|l| l.rows.len() <= c.rows), "{first} to {latest}");
        }
    }

    #[test]
    fn its_paid_key_is_the_charts() {
        let p = days(d(2026, 11, 1), last(), &|_| dec!(2));
        assert_eq!(cal(&p, None).paid, rewards_chart::paid_key(&p, last()));
    }
}

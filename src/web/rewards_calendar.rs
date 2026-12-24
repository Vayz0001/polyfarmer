//! The payout calendar beside the rewards chart on the Rewards page: 30 UTC
//! days of payouts as tiles in Monday-first weeks, coloured in seven bands
//! scaled to the days shown, with a weekday lens under the grid. It reads the
//! same payouts as the chart ([`History`]). Money stays `Decimal`; `f64` is
//! only for the bar widths and the colour bands.

use chrono::{Datelike, Days, NaiveDate};
use rust_decimal::prelude::ToPrimitive;
use rust_decimal::{Decimal, RoundingStrategy};

use super::rewards_chart::{self, dollars, span_label, Day, History};
use crate::rewards::portfolio::DailyPayout;

/// How many days one page of the calendar shows.
pub(super) const DAYS: u64 = 30;
/// Colour bands, least to most.
const BANDS: usize = 7;
/// The band of every day when all the days shown paid the same.
const MIDDLE_BAND: usize = BANDS / 2;

/// The days a page shows, oldest first, and where ‹ and › lead (the end day
/// of the page before and after; `None` where there is none).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Window {
    pub start: NaiveDate,
    pub end: NaiveDate,
    pub prev: Option<NaiveDate>,
    pub next: Option<NaiveDate>,
}

/// The page ending on `asked` (`None`: the latest), for payouts from `first`
/// to `latest`. A page never starts before the first payout or ends after
/// the latest: an `asked` day out of that range gives the nearest page. The
/// earliest page holds the first 30 days (all of them when fewer).
pub(super) fn window(first: NaiveDate, latest: NaiveDate, asked: Option<NaiveDate>) -> Window {
    let earliest_end = first.checked_add_days(Days::new(DAYS - 1)).map_or(latest, |d| d.min(latest));
    let end = asked.unwrap_or(latest).clamp(earliest_end, latest);
    let start = end.checked_sub_days(Days::new(DAYS - 1)).map_or(first, |d| d.max(first));
    let prev =
        (start > first).then(|| end.checked_sub_days(Days::new(DAYS)).map_or(earliest_end, |d| d.max(earliest_end)));
    let next = (end < latest).then(|| end.checked_add_days(Days::new(DAYS)).map_or(latest, |d| d.min(latest)));
    Window { start, end, prev, next }
}

/// `end` as the calendar's address carries it ("2026-12-16"); `None` when
/// it isn't a date.
pub(super) fn parse_end(end: &str) -> Option<NaiveDate> {
    NaiveDate::parse_from_str(end, "%Y-%m-%d").ok()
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

/// One day of the page.
#[derive(Debug)]
pub(super) struct Tile {
    /// "2026-12-14".
    pub date: String,
    /// "Nov 17" on the first tile and the 1st of a month, else "18".
    pub label: String,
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
    /// The bar's width in percent of the best day shown ("" for none).
    pub bar: String,
    /// Monday 0 … Sunday 6.
    pub weekday: usize,
    /// The weekday lens's line for this day: "Mon, Dec 14", "$32.58" (in
    /// full) and "+$3.78 vs daily avg.".
    pub head: String,
    pub full: String,
    pub vs: String,
}

impl Tile {
    /// It says an amount (in full and in short), not "no payout".
    pub fn has_amount(&self) -> bool {
        self.paid != Paid::None
    }
}

/// A weekday column's heading.
#[derive(Debug)]
pub(super) struct Head {
    pub name: &'static str,
    /// The selected day's weekday.
    pub on: bool,
}

/// The legend's ends: the least and the most a day shown paid (`max` is
/// `None` when every paid day paid the same: one band).
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Legend {
    pub min: String,
    pub max: Option<String>,
}

/// The weekday lens for one weekday: its days in the page.
#[derive(Debug)]
pub(super) struct Lens {
    pub weekday: usize,
    /// "4 Mondays · avg. $28.96".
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
    /// The page's last day ("2026-12-16").
    pub end: String,
    /// What has been paid ([`rewards_chart::paid_key`]): app.js reloads the
    /// latest page when the KPI row's differs.
    pub paid: String,
    /// "Last 30 days", "Since first payout" or "Ending Nov 16".
    pub nav: String,
    pub prev: Option<String>,
    pub next: Option<String>,
    /// "Paid · Nov 17 – Dec 16 · UTC".
    pub kicker: String,
    pub total: String,
    pub average: String,
    /// "Best day · Dec 14".
    pub best_label: String,
    pub best_value: String,
    pub heads: Vec<Head>,
    /// Empty cells before the first day, so it falls under its weekday.
    pub blanks: usize,
    pub tiles: Vec<Tile>,
    /// The longest amount in full on a tile, in characters: app.css sizes
    /// the amounts so it fits.
    pub chars: usize,
    /// The longest a tile says in short ([`Tile::short`]), likewise.
    pub short_chars: usize,
    /// Some tile has a short amount: app.css shows the short ones when the
    /// amounts in full would be under 9 px.
    pub shortens: bool,
    pub legend: Option<Legend>,
    /// The weekdays in the page, Monday first.
    pub lenses: Vec<Lens>,
    /// The tile selected at first: the best day.
    pub selected: usize,
}

impl Calendar {
    /// The tile shown selected at first.
    pub fn picked(&self) -> Option<&Tile> {
        self.tiles.get(self.selected)
    }

    /// The selected tile's weekday.
    pub fn picked_weekday(&self) -> usize {
        self.picked().map_or(0, |t| t.weekday)
    }

    pub fn is_latest(&self) -> bool {
        self.next.is_none()
    }

    /// The longest amount in full that app.css knows a tile width for (9 to
    /// 14 characters; 15 for longer: always short), when a tile shortens.
    pub fn squeeze(&self) -> Option<usize> {
        self.shortens.then_some(self.chars.min(15))
    }
}

const WEEKDAYS: [&str; 7] = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];
const WEEKDAYS_PLURAL: [&str; 7] =
    ["Mondays", "Tuesdays", "Wednesdays", "Thursdays", "Fridays", "Saturdays", "Sundays"];

/// The page of the calendar for `payouts` up to `last` (yesterday: today
/// isn't paid yet) ending on `asked` (`None`: the latest page, ending on the
/// latest day paid); `None` before the first payout.
pub(super) fn calendar(payouts: &[DailyPayout], last: NaiveDate, asked: Option<NaiveDate>) -> Option<Calendar> {
    let h = History::new(payouts, last);
    let (first, latest) = (h.first()?, h.last_paid()?);
    let w = window(first, latest, asked);
    let dates: Vec<NaiveDate> = w.start.iter_days().take_while(|d| *d <= w.end).collect();
    let days: Vec<Day> = dates.iter().map(|d| h.on(*d)).collect();
    let total = h.sum(&days);
    let average = rewards_chart::average(total, &days);
    // A page where no day paid above $0 has no best day to name.
    let best = rewards_chart::best(&days).filter(|b| b.amount > Decimal::ZERO);
    let receipts: Vec<Option<Decimal>> = dates.iter().map(|d| h.paid_on(*d)).collect();
    let scale = Scale::of(&receipts);
    let selected = best.and_then(|b| dates.iter().position(|d| *d == b.date)).unwrap_or(dates.len() - 1);

    let tiles: Vec<Tile> = dates
        .iter()
        .zip(&receipts)
        .enumerate()
        .map(|(i, (date, receipt))| {
            let paid = scale.paid(*receipt);
            let full = receipt.map_or(NO_PAYOUT.to_string(), dollars);
            let short = receipt.and_then(short_amount).unwrap_or_else(|| full.clone());
            Tile {
                date: date.to_string(),
                label: if i == 0 || date.day() == 1 { date.format("%b %-d") } else { date.format("%-d") }.to_string(),
                aria: match receipt {
                    Some(_) => format!("{}, {full} paid", date.format("%a %b %-d")),
                    None => format!("{}, {NO_PAYOUT}", date.format("%a %b %-d")),
                },
                amount: full.clone(),
                short,
                rounded: receipt.map_or(NO_PAYOUT.to_string(), rounded_amount),
                paid,
                bar: scale.bar(*receipt),
                weekday: weekday(*date),
                head: date.format("%a, %b %-d").to_string(),
                full,
                vs: versus(receipt.unwrap_or_default(), average),
            }
        })
        .collect();
    let paid_tiles = || tiles.iter().filter(|t| t.paid != Paid::None);
    let chars = paid_tiles().map(|t| t.amount.chars().count()).max().unwrap_or(0);
    let short_chars = paid_tiles().map(|t| t.short.chars().count()).max().unwrap_or(0);
    let shortens = paid_tiles().any(|t| t.short != t.amount);
    let lenses = (0..7)
        .filter_map(|wd| {
            let mine: Vec<usize> = (0..dates.len()).filter(|i| tiles[*i].weekday == wd).collect();
            let n = mine.len();
            let sum = mine.iter().try_fold(Decimal::ZERO, |a, i| a.checked_add(receipts[*i].unwrap_or_default()));
            let avg = sum.and_then(|s| s.checked_div(Decimal::from(n))).map_or("—".into(), dollars);
            let plural = WEEKDAYS_PLURAL[wd];
            let name = if n == 1 { plural.strip_suffix('s').unwrap_or(plural) } else { plural };
            (n > 0).then(|| Lens {
                weekday: wd,
                title: format!("{n} {name} · avg. {avg}"),
                rows: mine
                    .iter()
                    .map(|i| LensRow {
                        date: tiles[*i].date.clone(),
                        label: dates[*i].format("%b %-d").to_string(),
                        amount: tiles[*i].full.clone(),
                        none: tiles[*i].paid == Paid::None,
                        bar: tiles[*i].bar.clone(),
                    })
                    .collect(),
            })
        })
        .collect();
    let picked = tiles.get(selected).map(|t| t.weekday);
    // A page of another year than the latest says which.
    let span = if w.start.year() == latest.year() && w.end.year() == latest.year() {
        span_label(w.start, w.end)
    } else {
        rewards_chart::span_label_year(w.start, w.end)
    };
    Some(Calendar {
        end: w.end.to_string(),
        paid: rewards_chart::paid_key(payouts, last),
        nav: match (w.next, dates.len() as u64) {
            (None, DAYS) => format!("Last {DAYS} days"),
            (None, _) => "Since first payout".into(),
            (Some(_), _) if w.end.year() == latest.year() => format!("Ending {}", w.end.format("%b %-d")),
            (Some(_), _) => format!("Ending {}", w.end.format("%b %-d, %Y")),
        },
        prev: w.prev.map(|d| d.to_string()),
        next: w.next.map(|d| d.to_string()),
        kicker: format!("Paid · {span} · UTC"),
        total: total.map_or("—".into(), dollars),
        average: average.map_or("—".into(), dollars),
        best_label: best.map_or("Best day".into(), |b| format!("Best day · {}", b.date.format("%b %-d"))),
        best_value: best.map_or("—".into(), |b| dollars(b.amount)),
        heads: WEEKDAYS.iter().enumerate().map(|(i, name)| Head { name, on: picked == Some(i) }).collect(),
        blanks: weekday(w.start),
        tiles,
        chars,
        short_chars,
        shortens,
        legend: scale.legend(),
        lenses,
        selected,
    })
}

/// What a tile without a payout says.
const NO_PAYOUT: &str = "no payout";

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
/// paid more than $0: the colour bands and the bars are scaled to them.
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

    /// A paid day's bar, in percent of the most paid ("" for none).
    fn bar(&self, receipt: Option<Decimal>) -> String {
        match (receipt, self.range) {
            (Some(v), Some((_, hi))) if v > Decimal::ZERO => {
                let pct = v.to_f64().unwrap_or(0.0) / hi.to_f64().unwrap_or(1.0) * 100.0;
                format!("{:.1}", pct.clamp(0.0, 100.0))
            }
            _ => String::new(),
        }
    }

    fn legend(&self) -> Option<Legend> {
        let (lo, hi) = self.range?;
        Some(Legend { min: dollars(lo), max: (hi != lo).then(|| dollars(hi)) })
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

    /// Yesterday in these tests: the chart and the calendar end on it.
    fn last() -> NaiveDate {
        d(2026, 12, 16)
    }

    fn cal(payouts: &[DailyPayout], asked: Option<NaiveDate>) -> Calendar {
        calendar(payouts, last(), asked).expect("a calendar")
    }

    fn tile<'a>(c: &'a Calendar, date: &str) -> &'a Tile {
        c.tiles.iter().find(|t| t.date == date).unwrap_or_else(|| panic!("no tile {date}"))
    }

    #[test]
    fn the_page_is_the_30_days_ending_on_the_last_paid_day_in_monday_weeks() {
        let c = cal(&days(d(2026, 10, 1), last(), &|_| dec!(2)), None);
        assert_eq!(c.tiles.len(), 30);
        assert_eq!(c.tiles[0].date, "2026-11-17");
        assert_eq!(c.tiles[29].date, "2026-12-16");
        // Nov 17, 2026 is a Tuesday: one blank under Monday.
        assert_eq!(c.blanks, 1);
        assert_eq!(c.tiles[0].weekday, 1);
        assert_eq!(c.heads.iter().map(|h| h.name).collect::<Vec<_>>(), WEEKDAYS);
        // The first tile and the 1st of a month carry the month.
        let labels: Vec<&str> = c.tiles.iter().map(|t| t.label.as_str()).collect();
        assert_eq!(&labels[..3], ["Nov 17", "18", "19"]);
        assert_eq!(tile(&c, "2026-12-01").label, "Dec 1");
        assert_eq!(tile(&c, "2026-11-30").label, "30");
        assert_eq!(c.kicker, "Paid · Nov 17 – Dec 16 · UTC");
        assert_eq!(c.nav, "Last 30 days");
        assert_eq!(c.end, "2026-12-16");
    }

    #[test]
    fn a_monday_start_has_no_blanks_and_a_sunday_start_six() {
        // Dec 14, 2026 is a Monday; Dec 13 a Sunday.
        for (end, blanks) in [(d(2027, 1, 12), 0), (d(2027, 1, 11), 6)] {
            let c = calendar(&days(d(2026, 11, 1), end, &|_| dec!(1)), end, None).unwrap();
            assert_eq!(c.tiles[0].date, (end - chrono::Duration::days(29)).to_string());
            assert_eq!(c.blanks, blanks, "ending {end}");
        }
    }

    #[test]
    fn before_yesterdays_payout_lands_the_page_ends_on_the_day_before() {
        let c = cal(&days(d(2026, 10, 1), d(2026, 12, 15), &|_| dec!(2)), None);
        assert_eq!(c.tiles.last().unwrap().date, "2026-12-15");
        assert_eq!(c.tiles[0].date, "2026-11-16");
        // A payout for today (not over yet) never shows.
        let mut p = days(d(2026, 10, 1), last(), &|_| dec!(2));
        p.push(payout(d(2026, 12, 17), dec!(5)));
        assert_eq!(cal(&p, None).end, "2026-12-16");
    }

    #[test]
    fn pages_step_30_days_and_stay_within_the_payouts() {
        let (first, latest) = (d(2026, 9, 1), last());
        // The latest page: back 30 days, nothing ahead.
        let w = window(first, latest, None);
        assert_eq!((w.start, w.end), (d(2026, 11, 17), latest));
        assert_eq!((w.prev, w.next), (Some(d(2026, 11, 16)), None));
        // One back: forward leads to the latest again.
        let w = window(first, latest, w.prev);
        assert_eq!((w.start, w.end), (d(2026, 10, 18), d(2026, 11, 16)));
        assert_eq!(w.next, Some(latest));
        assert_eq!(w.prev, Some(d(2026, 10, 17)));
        // The earliest page holds the first 30 days: never a day before the first payout.
        let w = window(first, latest, Some(d(2026, 9, 20)));
        assert_eq!((w.start, w.end), (first, d(2026, 9, 30)));
        assert_eq!(w.prev, None);
        assert_eq!(w.next, Some(d(2026, 10, 30)));
        // Back from the page after it lands on it, not before the first payout.
        let w = window(first, latest, Some(d(2026, 10, 10)));
        assert_eq!(w.prev, Some(d(2026, 9, 30)));
        // Past the latest day: the latest page.
        assert_eq!(window(first, latest, Some(d(2030, 1, 1))), window(first, latest, None));
        // Long before the first payout: the earliest page.
        assert_eq!(window(first, latest, Some(d(2000, 1, 1))).end, d(2026, 9, 30));
        // At the representable ends: no panic, still inside.
        let w = window(NaiveDate::MIN, NaiveDate::MIN, Some(NaiveDate::MIN));
        assert_eq!((w.start, w.end, w.prev, w.next), (NaiveDate::MIN, NaiveDate::MIN, None, None));
        let w = window(NaiveDate::MIN, latest, Some(NaiveDate::MAX));
        assert_eq!(w.end, latest);
    }

    #[test]
    fn a_history_shorter_than_30_days_shows_it_all_on_one_page() {
        let c = cal(&days(d(2026, 12, 12), last(), &|i| Decimal::from(i + 1)), None);
        assert_eq!(c.tiles.len(), 5);
        assert_eq!((c.prev.as_deref(), c.next.as_deref()), (None, None));
        assert_eq!(c.nav, "Since first payout");
        assert_eq!(c.kicker, "Paid · Dec 12 – 16 · UTC");
        // One day works too.
        let one = cal(&[payout(last(), dec!(3.25))], None);
        assert_eq!(one.tiles.len(), 1);
        assert_eq!(one.kicker, "Paid · Dec 16 · UTC");
        assert_eq!((one.total.as_str(), one.average.as_str(), one.best_value.as_str()), ("$3.25", "$3.25", "$3.25"));
        assert_eq!(one.tiles[0].paid, Paid::Band(MIDDLE_BAND));
        assert_eq!(one.legend, Some(Legend { min: "$3.25".into(), max: None }));
        assert_eq!(one.selected, 0);
    }

    #[test]
    fn an_older_page_names_its_end_and_the_year_when_not_the_latest_one() {
        let p = days(d(2025, 10, 1), last(), &|_| dec!(1));
        let c = cal(&p, Some(d(2026, 11, 16)));
        assert_eq!(c.nav, "Ending Nov 16");
        assert_eq!(c.prev.as_deref(), Some("2026-10-17"));
        assert_eq!(c.next.as_deref(), Some("2026-12-16"));
        let c = cal(&p, Some(d(2025, 12, 31)));
        assert_eq!(c.nav, "Ending Dec 31, 2025");
        assert_eq!(c.kicker, "Paid · Dec 2 – 31, 2025 · UTC");
        let c = cal(&p, Some(d(2026, 1, 10)));
        assert_eq!(c.kicker, "Paid · Dec 12, 2025 – Jan 10, 2026 · UTC");
    }

    #[test]
    fn total_average_and_best_day_add_up_in_decimal() {
        // 30 × $1.005: $30.15 exactly; the average rounds half away from zero.
        let c = cal(&days(d(2026, 11, 17), last(), &|_| dec!(1.005)), None);
        assert_eq!(c.total, "$30.15");
        assert_eq!(c.average, "$1.01");
        // A tie goes to the earliest day.
        assert_eq!(c.best_label, "Best day · Nov 17");
        let p = days(d(2026, 11, 1), last(), &|i| if i == 40 || i == 43 { dec!(9.99) } else { dec!(0.1) });
        let c = cal(&p, None);
        assert_eq!(c.best_label, "Best day · Dec 11");
        assert_eq!(c.best_value, "$9.99");
        // 28 × $0.10 + 2 × $9.99 = $22.78; no float drift.
        assert_eq!(c.total, "$22.78");
        assert_eq!(c.average, "$0.76");
        assert_eq!(c.tiles[c.selected].date, "2026-12-11", "the best day is selected");
        assert!(c.heads[4].on && c.heads.iter().filter(|h| h.on).count() == 1, "Friday's column");
    }

    #[test]
    fn days_without_a_payout_are_neutral_tiles_and_count_as_nothing_paid() {
        let mut p = days(d(2026, 11, 17), last(), &|_| dec!(3));
        p.retain(|x| x.earned_day != d(2026, 12, 2) && x.earned_day != d(2026, 12, 9));
        let c = cal(&p, None);
        let t = tile(&c, "2026-12-02");
        assert_eq!(t.paid, Paid::None);
        assert_eq!(t.amount, "no payout");
        assert_eq!(t.aria, "Wed Dec 2, no payout");
        assert_eq!(t.bar, "");
        // 28 × $3 over 30 days.
        assert_eq!(c.total, "$84.00");
        assert_eq!(c.average, "$2.80");
        // The rest paid the same: one band, the middle one.
        assert!(c.tiles.iter().filter(|t| t.paid != Paid::None).all(|t| t.paid == Paid::Band(MIDDLE_BAND)));
        assert_eq!(c.legend, Some(Legend { min: "$3.00".into(), max: None }));
    }

    #[test]
    fn zero_and_negative_payouts_are_neutral_and_exact_never_green() {
        let p = days(d(2026, 11, 17), last(), &|i| match i {
            3 => dec!(0),
            5 => dec!(-12.5),
            _ => Decimal::from(i),
        });
        let c = cal(&p, None);
        let zero = tile(&c, "2026-11-20");
        assert_eq!((zero.paid, zero.amount.as_str(), zero.bar.as_str()), (Paid::Flat, "$0.00", ""));
        assert_eq!(zero.aria, "Fri Nov 20, $0.00 paid");
        let neg = tile(&c, "2026-11-22");
        assert_eq!((neg.paid, neg.amount.as_str(), neg.bar.as_str()), (Paid::Flat, "-$12.50", ""));
        assert_eq!(neg.aria, "Sun Nov 22, -$12.50 paid");
        // Bands and legend from the days that paid something: $1 (day 1) to $29.
        assert_eq!(c.legend, Some(Legend { min: "$1.00".into(), max: Some("$29.00".into()) }));
        assert_eq!(tile(&c, "2026-11-18").paid, Paid::Band(0));
        assert_eq!(tile(&c, "2026-12-16").paid, Paid::Band(6));
        // The total counts the negative day as it is.
        let sum: Decimal = (1..30).filter(|i| *i != 3 && *i != 5).map(Decimal::from).sum::<Decimal>() - dec!(12.5);
        assert_eq!(c.total, dollars(sum));
    }

    #[test]
    fn seven_bands_span_the_least_to_the_most_paid_of_the_page() {
        let c = cal(&days(d(2026, 11, 17), last(), &|i| Decimal::from(i + 1)), None);
        let bands: Vec<usize> = c
            .tiles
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
        assert_eq!(c.legend, Some(Legend { min: "$1.00".into(), max: Some("$30.00".into()) }));
        // Bars are each day against the best one.
        assert_eq!(tile(&c, "2026-12-16").bar, "100.0");
        assert_eq!(tile(&c, "2026-12-01").bar, "50.0");
        // Bands are relative to the page: the same days in an older page.
        let p = days(d(2026, 10, 1), last(), &|i| if i < 47 { dec!(100) } else { Decimal::from(i) });
        let older = cal(&p, Some(d(2026, 11, 16)));
        assert!(older.tiles.iter().all(|t| t.paid == Paid::Band(MIDDLE_BAND)), "all $100 there");
        assert_eq!(older.legend, Some(Legend { min: "$100.00".into(), max: None }));
    }

    #[test]
    fn tiles_say_the_amount_in_full_and_from_1000_also_short_for_narrow_tiles() {
        let c = cal(
            &days(d(2026, 11, 17), last(), &|i| match i {
                2 => dec!(12345.67),
                3 => dec!(999.5),
                _ => dec!(1234.5),
            }),
            None,
        );
        let big = tile(&c, "2026-11-19");
        assert_eq!((big.amount.as_str(), big.short.as_str()), ("$12,345.67", "$12.3k"));
        assert_eq!(big.aria, "Thu Nov 19, $12,345.67 paid", "the label is exact");
        assert_eq!(big.full, "$12,345.67");
        let small = tile(&c, "2026-11-20");
        assert_eq!(
            (small.amount.as_str(), small.short.as_str()),
            ("$999.50", "$999.50"),
            "nothing shorter under $1,000"
        );
        assert_eq!(c.chars, "$12,345.67".len(), "the longest amount in full");
        assert_eq!(c.short_chars, "$999.50".len(), "the longest a narrow tile says");
        assert!(c.shortens);
        // A page under $1,000 a day has nothing to shorten.
        let c = cal(&days(d(2026, 11, 17), last(), &|_| dec!(32.58)), None);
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
        let c = cal(&days(d(2026, 11, 17), last(), &|i| Decimal::from(i) + dec!(20.4)), None);
        let t = tile(&c, "2026-11-19");
        assert_eq!((t.rounded.as_str(), t.full.as_str()), ("$22", "$22.40"), "the exact amount stays a tap away");
        assert_eq!(t.aria, "Thu Nov 19, $22.40 paid", "and is what a screen reader hears");
    }

    #[test]
    fn a_page_where_no_day_paid_above_zero_names_no_best_day() {
        let c = cal(&days(d(2026, 11, 17), last(), &|i| if i == 4 { dec!(-1.25) } else { Decimal::ZERO }), None);
        assert_eq!((c.best_label.as_str(), c.best_value.as_str()), ("Best day", "—"));
        assert_eq!(c.selected, c.tiles.len() - 1, "the lens starts on the last day");
        assert_eq!(c.tiles[c.selected].date, "2026-12-16");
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
        assert_eq!(c.best_label, "Best day · Dec 14");
        let t = &c.tiles[c.selected];
        assert_eq!((t.head.as_str(), t.full.as_str()), ("Mon, Dec 14", "$32.58"));
        // Total 26 × 28.80 + 115.83 = 864.63; average 28.821 → +3.759.
        assert_eq!(c.average, "$28.82");
        assert_eq!(t.vs, "+$3.76 vs daily avg.");
        assert_eq!(tile(&c, "2026-12-07").vs, "−$2.49 vs daily avg.");
        let lens = c.lenses.iter().find(|l| l.weekday == 0).unwrap();
        assert_eq!(lens.title, "4 Mondays · avg. $28.96");
        let rows: Vec<(&str, &str)> = lens.rows.iter().map(|r| (r.label.as_str(), r.amount.as_str())).collect();
        assert_eq!(rows, [("Nov 23", "$29.17"), ("Nov 30", "$27.75"), ("Dec 7", "$26.33"), ("Dec 14", "$32.58")]);
        assert_eq!(lens.rows[3].bar, "100.0");
        // Every weekday of the page has its lens, Monday first; Tuesday has five days here.
        assert_eq!(c.lenses.iter().map(|l| l.weekday).collect::<Vec<_>>(), (0..7).collect::<Vec<_>>());
        assert!(c.lenses[1].title.starts_with("5 Tuesdays · avg. "), "{}", c.lenses[1].title);
    }

    #[test]
    fn the_lens_says_a_day_level_with_the_average_and_one_without_a_payout() {
        let mut p = days(d(2026, 11, 17), last(), &|_| dec!(2));
        p.retain(|x| x.earned_day != d(2026, 12, 7));
        let c = cal(&p, None);
        // 29 × $2 over 30 days: $1.9333.
        assert_eq!(tile(&c, "2026-12-07").vs, "−$1.93 vs daily avg.");
        assert_eq!(tile(&c, "2026-12-07").full, "no payout");
        let monday = c.lenses.iter().find(|l| l.weekday == 0).unwrap();
        assert!(monday.rows.iter().any(|r| r.amount == "no payout" && r.none && r.bar.is_empty()));
        assert!(monday.rows.iter().filter(|r| !r.none).all(|r| r.amount == "$2.00"));
        let level = cal(&days(d(2026, 11, 17), last(), &|_| dec!(2)), None);
        assert_eq!(level.tiles[0].vs, "same as the daily avg.");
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

    #[test]
    fn the_end_in_the_address_is_a_date_or_nothing() {
        assert_eq!(parse_end("2026-12-01"), Some(d(2026, 12, 1)));
        for bad in ["", "2026-13-01", "2026-02-30", "yesterday", "2026-12-01T00:00:00Z", "<script>"] {
            assert_eq!(parse_end(bad), None, "{bad}");
        }
    }

    #[test]
    fn its_paid_key_is_the_charts() {
        let p = days(d(2026, 11, 1), last(), &|_| dec!(2));
        assert_eq!(cal(&p, None).paid, rewards_chart::paid_key(&p, last()));
    }
}

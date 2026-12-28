//! The rewards charts (Today, 7D, 30D and All) on the Rewards page and the
//! Overview card. Days are UTC earned days ending yesterday: today is not
//! paid until after midnight UTC, so it never enters a paid total; the Today
//! range draws it apart, from the today sampler's readings. Money stays
//! `Decimal` (checked: a total too large to add up is not shown); `f64` is
//! only for drawing coordinates.

use std::collections::BTreeMap;

use chrono::{DateTime, Datelike, Days, Duration, NaiveDate, NaiveTime, Timelike, Utc};
use rust_decimal::prelude::ToPrimitive;
use rust_decimal::Decimal;

use super::today_samples::{Sample, GAP_AFTER};
use crate::rewards::portfolio::DailyPayout;

/// Up to this many days of history the All view plots each day; past it, it
/// plots seven-day totals.
const DAILY_UP_TO: i64 = 90;
/// Past this many weeks the All view's points each hold several weeks, so a
/// receipt dated long ago never costs a point per day.
const MAX_ALL_POINTS: i64 = 520;
/// How many prior periods (weeks for 7D, 30 days for 30D) a line can compare with.
pub(super) const MAX_PRIOR: usize = 4;

/// One UTC earned day. `amount` is `None` before the first payout ever (no
/// data) and `Some(0)` for a later day that paid nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Day {
    pub date: NaiveDate,
    pub amount: Option<Decimal>,
}

/// A day and what it paid (a best day).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Paid {
    pub date: NaiveDate,
    pub amount: Decimal,
}

/// Every paid day up to `last`, the day the charts end on.
pub(super) struct History {
    by_day: BTreeMap<NaiveDate, Decimal>,
    first: Option<NaiveDate>,
    last: NaiveDate,
    /// Two receipts for one day were too large to add up: no total is shown.
    unsummable: bool,
}

impl History {
    /// The payouts earned on or before `last`; later ones (today, before it is
    /// over) are left out of every total.
    pub fn new(payouts: &[DailyPayout], last: NaiveDate) -> Self {
        let mut by_day: BTreeMap<NaiveDate, Decimal> = BTreeMap::new();
        let mut unsummable = false;
        for p in payouts.iter().filter(|p| p.earned_day <= last) {
            let day = by_day.entry(p.earned_day).or_insert(Decimal::ZERO);
            match day.checked_add(p.amount) {
                Some(sum) => *day = sum,
                None => unsummable = true,
            }
        }
        let first = by_day.keys().next().copied();
        History { by_day, first, last, unsummable }
    }

    pub(super) fn on(&self, date: NaiveDate) -> Day {
        let amount = match self.first {
            Some(first) if date >= first && date <= self.last => {
                Some(self.by_day.get(&date).copied().unwrap_or_default())
            }
            _ => None,
        };
        Day { date, amount }
    }

    /// The `days` days ending on `end`, oldest first.
    pub(super) fn window(&self, days: i64, end: NaiveDate) -> Vec<Day> {
        (0..days).rev().map(|i| self.on(end - Duration::days(i))).collect()
    }

    /// The paid total of `days` (no data counts as nothing); `None` when it
    /// is too large to add up.
    pub(super) fn sum(&self, days: &[Day]) -> Option<Decimal> {
        if self.unsummable {
            return None;
        }
        days.iter().filter_map(|d| d.amount).try_fold(Decimal::ZERO, |a, v| a.checked_add(v))
    }

    /// The day the charts end on: yesterday.
    pub(super) fn last(&self) -> NaiveDate {
        self.last
    }

    /// The day of the first payout.
    pub(super) fn first(&self) -> Option<NaiveDate> {
        self.first
    }

    /// The latest day with a payout, up to the last day.
    pub(super) fn last_paid(&self) -> Option<NaiveDate> {
        self.by_day.keys().next_back().copied()
    }

    /// What was paid for `date`: `None` when no payout came for it (which
    /// [`Self::on`] counts as $0 after the first payout).
    pub(super) fn paid_on(&self, date: NaiveDate) -> Option<Decimal> {
        self.by_day.get(&date).copied()
    }

    /// The first day since the first payout with no receipt (a $0 day).
    fn first_gap(&self) -> Option<NaiveDate> {
        let mut expected = self.first?;
        for &date in self.by_day.keys() {
            if date != expected {
                return Some(expected);
            }
            expected = date.succ_opt()?;
        }
        (expected <= self.last).then_some(expected)
    }
}

/// The earliest day that paid the most among the days with data ($0 days
/// count: with only $0 days, the best day is the first at $0).
pub(super) fn best(days: &[Day]) -> Option<Paid> {
    let mut top: Option<Paid> = None;
    for d in days {
        if let Some(amount) = d.amount {
            if top.is_none_or(|t| amount > t.amount) {
                top = Some(Paid { date: d.date, amount });
            }
        }
    }
    top
}

/// What `days` paid on average, over the days with data.
pub(super) fn average(total: Option<Decimal>, days: &[Day]) -> Option<Decimal> {
    let covered = days.iter().filter(|d| d.amount.is_some()).count();
    if covered == 0 {
        return None;
    }
    total?.checked_div(Decimal::from(covered))
}

/// Running totals of `values` from $0: `None` where a value has no data, and
/// from the first sum too large to add up on.
pub(super) fn running(values: impl IntoIterator<Item = Option<Decimal>>) -> Vec<Option<Decimal>> {
    let mut acc = Some(Decimal::ZERO);
    values
        .into_iter()
        .map(|v| {
            let v = v?;
            acc = acc.and_then(|a| a.checked_add(v));
            acc
        })
        .collect()
}

/// A line view (7D or 30D): the last `len` days and up to [`MAX_PRIOR`]
/// periods of `len` days before them, each aligned day by day (day 1 with day
/// 1) with the current one.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Span {
    pub days: Vec<Day>,
    /// Prior periods, newest first; only as far back as there is data.
    pub prior: Vec<Vec<Day>>,
    pub total: Option<Decimal>,
    pub average: Option<Decimal>,
    pub best: Option<Paid>,
    /// Percent change against the period just before, when that one is fully
    /// covered and paid more than $0.
    pub change: Option<Decimal>,
    /// The running total from $0 at day 1, day by day; the last is `total`.
    pub running: Vec<Option<Decimal>>,
    /// Each prior period's running total from $0 at its own day 1.
    pub prior_running: Vec<Vec<Option<Decimal>>>,
}

pub(super) fn span(h: &History, len: i64) -> Span {
    let days = h.window(len, h.last);
    let prior: Vec<Vec<Day>> = (1..=MAX_PRIOR as i64)
        .map(|k| h.window(len, h.last - Duration::days(len * k)))
        .take_while(|w| w.iter().any(|d| d.amount.is_some()))
        .collect();
    let total = h.sum(&days);
    let change = prior.first().filter(|w| w.iter().all(|d| d.amount.is_some())).and_then(|w| {
        let before = h.sum(w).filter(|b| *b > Decimal::ZERO)?;
        total?.checked_sub(before)?.checked_div(before)?.checked_mul(Decimal::ONE_HUNDRED)
    });
    // No running total where the total itself can't be added up.
    let run = |w: &[Day]| match h.sum(w) {
        Some(_) => running(w.iter().map(|d| d.amount)),
        None => vec![None; w.len()],
    };
    let prior_running = prior.iter().map(|w| run(w)).collect();
    Span {
        average: average(total, &days),
        best: best(&days),
        running: run(&days),
        days,
        prior,
        total,
        change,
        prior_running,
    }
}

pub(super) fn week(h: &History) -> Span {
    span(h, 7)
}

pub(super) fn month(h: &History) -> Span {
    span(h, 30)
}

/// One point of the All view: a day, or the days from `start` to `end`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Period {
    pub start: NaiveDate,
    pub end: NaiveDate,
    /// `None` when too large to add up.
    pub amount: Option<Decimal>,
    /// The period's best receipt (its first day at $0 when it has none).
    pub top: Paid,
}

/// The All view: every day since the first payout, by day up to
/// [`DAILY_UP_TO`] days, then as seven-day totals (or totals of several weeks
/// past [`MAX_ALL_POINTS`] weeks), ending on the last day.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct AllTime {
    pub periods: Vec<Period>,
    /// Days per point: 1, 7, or a multiple of 7.
    pub bucket_days: i64,
    pub first: NaiveDate,
    pub last: NaiveDate,
    /// Days from the first payout to the last day, both included.
    pub days: i64,
    pub total: Option<Decimal>,
    pub best_day: Option<Paid>,
    /// The best full seven days, aligned like the weekly totals.
    pub best_week: Option<Period>,
    /// The running total at each period; the last is `total`.
    pub running: Vec<Option<Decimal>>,
}

/// Sums and best receipts of `bucket_days`-day buckets ending on `last`
/// (index 0 the newest), from the receipts alone.
struct Buckets {
    sums: BTreeMap<i64, Option<Decimal>>,
    tops: BTreeMap<i64, Paid>,
}

fn buckets(h: &History, bucket_days: i64) -> Buckets {
    let mut b = Buckets { sums: BTreeMap::new(), tops: BTreeMap::new() };
    // Oldest first, so the earliest of equal days stays the best.
    for (&date, &amount) in &h.by_day {
        let k = (h.last - date).num_days() / bucket_days;
        let sum = b.sums.entry(k).or_insert(Some(Decimal::ZERO));
        *sum = sum.and_then(|s| s.checked_add(amount)).filter(|_| !h.unsummable);
        if b.tops.get(&k).is_none_or(|t| amount > t.amount) {
            b.tops.insert(k, Paid { date, amount });
        }
    }
    b
}

/// `None` before the first payout.
pub(super) fn all_time(h: &History) -> Option<AllTime> {
    let first = h.first?;
    let days = (h.last - first).num_days() + 1;
    let bucket_days = if days <= DAILY_UP_TO {
        1
    } else {
        let weeks = (days + 6) / 7;
        7 * ((weeks + MAX_ALL_POINTS - 1) / MAX_ALL_POINTS).max(1)
    };
    let count = (days + bucket_days - 1) / bucket_days;
    let b = buckets(h, bucket_days);
    let periods: Vec<Period> = (0..count)
        .rev()
        .map(|k| {
            let end = h.last - Duration::days(k * bucket_days);
            // The oldest bucket is cut at the first payout, which can be
            // the first representable day: clamp before subtracting.
            let start = end.checked_sub_days(Days::new(bucket_days.unsigned_abs() - 1)).map_or(first, |s| s.max(first));
            let amount = b.sums.get(&k).copied().unwrap_or(Some(Decimal::ZERO)).filter(|_| !h.unsummable);
            let top = b.tops.get(&k).copied().unwrap_or(Paid { date: start, amount: Decimal::ZERO });
            Period { start, end, amount, top }
        })
        .collect();

    // Best day: the best receipt, or the first $0 day when that is better.
    let mut best_day: Option<Paid> = None;
    for (&date, &amount) in &h.by_day {
        if best_day.is_none_or(|t| amount > t.amount) {
            best_day = Some(Paid { date, amount });
        }
    }
    if let Some(gap) = h.first_gap() {
        if best_day.is_none_or(|t| t.amount < Decimal::ZERO || (t.amount == Decimal::ZERO && gap < t.date)) {
            best_day = Some(Paid { date: gap, amount: Decimal::ZERO });
        }
    }

    // Best week: full weeks only (the oldest may be short); the earliest of equals.
    let full_weeks = days / 7;
    let w = buckets(h, 7);
    let week_at = |k: i64| {
        let end = h.last - Duration::days(7 * k);
        let start = end - Duration::days(6);
        let amount = w.sums.get(&k).copied().unwrap_or(Some(Decimal::ZERO)).filter(|_| !h.unsummable);
        let top = w.tops.get(&k).copied().unwrap_or(Paid { date: start, amount: Decimal::ZERO });
        Period { start, end, amount, top }
    };
    let mut best_week: Option<Period> = None;
    let mut consider = |p: Period| {
        let Some(a) = p.amount else { return };
        let better = match best_week.and_then(|b| b.amount.map(|v| (v, b.start))) {
            None => best_week.is_none(),
            Some((b, start)) => a > b || (a == b && p.start < start),
        };
        if better {
            best_week = Some(p);
        }
    };
    for k in w.sums.keys().copied().filter(|k| *k < full_weeks) {
        consider(week_at(k));
    }
    // The oldest full week without a receipt paid $0.
    if let Some(k) = (0..full_weeks).rev().find(|k| !w.sums.contains_key(k)) {
        consider(week_at(k));
    }
    let total = if h.unsummable { None } else { h.by_day.values().try_fold(Decimal::ZERO, |a, v| a.checked_add(*v)) };
    let running = if total.is_some() { running(periods.iter().map(|p| p.amount)) } else { vec![None; periods.len()] };
    Some(AllTime { periods, bucket_days, first, last: h.last, days, total, best_day, best_week, running })
}

/// What has been paid for the days up to `last`: the latest paid day, how
/// many days were paid and a hash of every day and amount. It changes when a
/// payout lands or is corrected, so the KPI row (which refreshes every 30 s)
/// can tell that the history chart is out of date even when today's figure
/// isn't, and the Overview card's poll can skip an unchanged chart.
pub(super) fn paid_key(payouts: &[DailyPayout], last: NaiveDate) -> String {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let mut paid: Vec<(NaiveDate, Decimal)> =
        payouts.iter().filter(|p| p.earned_day <= last).map(|p| (p.earned_day, p.amount)).collect();
    paid.sort_unstable();
    let Some(&(latest, _)) = paid.last() else { return "none".into() };
    let mut h = DefaultHasher::new();
    paid.hash(&mut h);
    format!("{latest}/{}/{:016x}", paid.len(), h.finish())
}

/// "Dec 9 – 15", "Nov 16 – Dec 15", "Dec 28, 2026 – Jan 3, 2027"; one day is "Dec 9".
pub(super) fn span_label(a: NaiveDate, b: NaiveDate) -> String {
    if a == b {
        a.format("%b %-d").to_string()
    } else if a.year() != b.year() {
        format!("{} – {}", a.format("%b %-d, %Y"), b.format("%b %-d, %Y"))
    } else if a.month() != b.month() {
        format!("{} – {}", a.format("%b %-d"), b.format("%b %-d"))
    } else {
        format!("{} – {}", a.format("%b %-d"), b.format("%-d"))
    }
}

/// [`span_label`] with the year, also within one year: "Mar 4 – 10, 2025".
pub(super) fn span_label_year(a: NaiveDate, b: NaiveDate) -> String {
    if a.year() != b.year() {
        span_label(a, b)
    } else {
        format!("{}, {}", span_label(a, b), b.year())
    }
}

// ── Drawing ─────────────────────────────────────────────────────────────────
//
// Each plot is an SVG whose marks sit at percentages of the plot box, so it
// fits any width without a script: circles and text keep their size, and the
// curves live in a nested 1000×1000 box stretched to fit, with strokes that
// don't scale. Each view carries a plot per mode (per day, running total, and
// for 30D bars); app.js shows the one picked and reads the points (`.rc-pt`)
// for the scrub readout.

/// Space above the top gridline, in percent of the plot height.
const TOP_PAD: f64 = 4.0;

// ── Label geometry ──────────────────────────────────────────────────────────
//
// A value label sits at its point (percent of the plot) plus a px offset, so
// whether it fits, and whether it meets another label, depends on the plot's
// size in px. These mirror app.css (a test reads them back from it), and the
// text sizes are estimated on the large side for Geist Mono 12px and its halo.

/// Room above the drawing area, inside the plot box (`.rc-plot` padding-top):
/// a label over the highest point is drawn there, below the switches.
const LABEL_ROOM: f64 = 30.0;
const LABEL_CHAR_W: f64 = 7.6;
const LABEL_HALO: f64 = 2.0;
const LABEL_ASCENT: f64 = 12.0;
const LABEL_DESCENT: f64 = 5.0;
/// Baseline offsets: a point's label above it, Now's above or below its ring.
const DY_ABOVE: f64 = -12.0;
const DY_BELOW: f64 = 18.0;
const DY_NOW_ABOVE: f64 = -17.0;
const DY_NOW_BELOW: f64 = 23.0;

/// The chart's (`.rc`, app.css's `rc` container) narrowest width at each
/// size: on a 320 px phone (its 288 px card inside the border, and on the
/// Overview card inside the panel's 14 px padding), then the 520 and 900 px
/// container breakpoints. On the Rewards page the chart shares a row with the
/// payout calendar from 1024 px up: its column there (about 390 to 800 px) is
/// never narrower than the phone's (a test lays the row out from app.css).
fn chart_widths(surface: Surface) -> [f64; 3] {
    match surface {
        Surface::Rewards => [286.0, 520.0, 900.0],
        Surface::Overview => [258.0, 520.0, 900.0],
    }
}

/// Now lane widths, narrow and wide (`.rc-lane`).
const LANE: [f64; 2] = [54.0, 120.0];

/// What sets a plot's drawing width (the curves' box, left of the Now lane)
/// for a chart width, as app.css lays it out.
#[derive(Clone, Copy)]
struct Frame {
    surface: Surface,
    /// The left gutter, wide and narrow ([`Scale::gutter_px`]).
    gutter: [f64; 2],
    lane: bool,
    bars: bool,
}

impl Frame {
    /// The plot box's padding left of the drawing area.
    fn left(&self, narrow: bool) -> f64 {
        match (self.surface, self.bars) {
            (Surface::Rewards, _) => self.gutter[usize::from(narrow)],
            (Surface::Overview, true) => 1.0,
            (Surface::Overview, false) => 22.0,
        }
    }

    /// The plot box's padding right of the drawing area (and of the lane).
    fn right(&self, narrow: bool) -> f64 {
        match (self.surface, self.lane, self.bars) {
            (Surface::Rewards, true, _) => 0.0,
            (Surface::Rewards, false, true) => {
                if narrow {
                    2.0
                } else {
                    4.0
                }
            }
            (Surface::Rewards, false, false) => {
                if narrow {
                    12.0
                } else {
                    20.0
                }
            }
            (Surface::Overview, _, true) => 1.0,
            (Surface::Overview, _, false) => 22.0,
        }
    }

    fn lane_width(&self, narrow: bool) -> f64 {
        if !self.lane {
            0.0
        } else if narrow {
            LANE[0]
        } else {
            LANE[1]
        }
    }

    /// The drawing width in a chart `chart` px wide.
    fn drawing(&self, chart: f64, narrow: bool) -> f64 {
        // On the Rewards page the panel body (14 px padding) is inside the chart.
        let inset = if self.surface == Surface::Rewards { 28.0 } else { 0.0 };
        chart - inset - self.left(narrow) - self.right(narrow) - self.lane_width(narrow)
    }
}

/// One of the sizes a plot is drawn at: app.css switches at 520 px of chart
/// width. `fit` is the class that shows a label only at this size ("n" or
/// "w", as for the date ticks).
struct Fit {
    fit: &'static str,
    /// The Now lane's width.
    lane: f64,
    /// The drawing area's narrowest and a wide width at this size.
    widths: [f64; 2],
    /// Its lowest and tallest height.
    heights: [f64; 2],
}

fn fits(frame: &Frame) -> [Fit; 2] {
    let [phone, wide, _] = chart_widths(frame.surface);
    let (narrow_h, wide_h) = match frame.surface {
        Surface::Rewards => ([220.0, 220.0], [280.0, 280.0]),
        Surface::Overview => ([119.0, 131.0], [131.0, 131.0]),
    };
    [
        Fit {
            fit: "n",
            lane: LANE[0],
            widths: [frame.drawing(phone, true), frame.drawing(wide, true)],
            heights: narrow_h,
        },
        Fit {
            fit: "w",
            lane: LANE[1],
            widths: [frame.drawing(wide, false), frame.drawing(4.0 * wide, false)],
            heights: wide_h,
        },
    ]
}

/// A box in px: left, top, right, bottom.
type Rect = (f64, f64, f64, f64);

fn text_width(text: &str) -> f64 {
    text.chars().count() as f64 * LABEL_CHAR_W + 2.0 * LABEL_HALO
}

/// A label to place: at `x`, `y` (percent of its SVG) saying `text`.
struct Tag<'a> {
    x: f64,
    y: f64,
    text: &'a str,
}

/// Where a label goes: its anchor and baseline offset.
#[derive(Clone, Copy, PartialEq)]
struct Spot {
    anchor: &'static str,
    dy: f64,
}

/// The anchor that keeps a label `w` px wide inside a plot `width` px wide
/// at `x` percent: centred when it fits, else from or to the point.
fn anchor_within(x: f64, w: f64, width: f64) -> &'static str {
    let at = x / 100.0 * width;
    if at >= w / 2.0 && width - at >= w / 2.0 {
        "middle"
    } else if width - at >= w || at < width / 2.0 {
        "start"
    } else {
        "end"
    }
}

/// The box of a label in px, `x0` being where its SVG starts, `width` and
/// `height` its size.
fn label_rect(t: &Tag, spot: Spot, x0: f64, width: f64, height: f64) -> Rect {
    let w = text_width(t.text);
    let at = x0 + t.x / 100.0 * width;
    let left = match spot.anchor {
        "start" => at,
        "end" => at - w,
        _ => at - w / 2.0,
    };
    let base = t.y / 100.0 * height + spot.dy;
    (left, base - LABEL_ASCENT, left + w, base + LABEL_DESCENT)
}

fn rects_meet(a: Rect, b: Rect) -> bool {
    const GAP: f64 = 2.0;
    a.0 < b.2 + GAP && b.0 < a.2 + GAP && a.1 < b.3 + GAP && b.1 < a.3 + GAP
}

/// Where the point's label (`main`) and Now's (`now`, in the lane) go at
/// the size `f`, so that each stays inside the plot box and they never meet:
/// both above their points if they can; else Now below its ring, else the
/// point's label below it, else the point's label goes (Now is the live
/// figure, and the headline states the paid total).
fn place(f: &Fit, main: Option<&Tag>, now: Option<&Tag>) -> (Option<Spot>, Option<Spot>) {
    let fits_above = |t: &Tag, dy: f64| f.heights.iter().all(|h| t.y / 100.0 * h + dy - LABEL_ASCENT >= -LABEL_ROOM);
    let main_spot = main.map(|t| Spot {
        anchor: anchor_within(t.x, text_width(t.text), f.widths[0]),
        dy: if fits_above(t, DY_ABOVE) { DY_ABOVE } else { DY_BELOW },
    });
    let Some(n) = now else { return (main_spot, None) };
    let nw = text_width(n.text);
    // Centred over its dot when that fits in the lane, else right-aligned to
    // the lane's edge (reaching back over the plot, which is in the box).
    let now_anchor = if n.x / 100.0 * f.lane + nw / 2.0 <= f.lane { "middle" } else { "end" };
    let now_tag = Tag { x: if now_anchor == "end" { 100.0 } else { n.x }, ..*n };
    let fits_below = |t: &Tag, dy: f64| f.heights.iter().all(|h| t.y / 100.0 * h + dy + LABEL_DESCENT <= *h);
    let clear = |m: Option<(&Tag, Spot)>, ns: Spot| {
        let Some((m, ms)) = m else { return true };
        let widths = [f.widths[0], (f.widths[0] + f.widths[1]) / 2.0, f.widths[1]];
        widths.iter().all(|w| {
            f.heights
                .iter()
                .all(|h| !rects_meet(label_rect(m, ms, -w, *w, *h), label_rect(&now_tag, ns, 0.0, f.lane, *h)))
        })
    };
    let above = Spot { anchor: now_anchor, dy: if fits_above(n, DY_NOW_ABOVE) { DY_NOW_ABOVE } else { DY_NOW_BELOW } };
    let below = Spot { anchor: now_anchor, dy: DY_NOW_BELOW };
    let m = main.zip(main_spot);
    if clear(m, above) {
        return (main_spot, Some(above));
    }
    if fits_below(n, DY_NOW_BELOW) && clear(m, below) {
        return (main_spot, Some(below));
    }
    if let Some((t, ms)) = m {
        let low = Spot { dy: DY_BELOW, ..ms };
        if fits_below(t, DY_BELOW) && clear(Some((t, low)), above) {
            return (Some(low), Some(above));
        }
    }
    (None, Some(above))
}

/// The labels for `main` and `now` at both sizes: one label when both sizes
/// place it alike, else one per size, shown by its class.
fn placed_labels(frame: &Frame, main: Option<&Tag>, now: Option<&Tag>) -> (String, String) {
    let [narrow, wide] = fits(frame);
    let (mn, nn) = place(&narrow, main, now);
    let (mw, nw) = place(&wide, main, now);
    let (nf, wf) = (format!(" {}", narrow.fit), format!(" {}", wide.fit));
    let marks = |t: Option<&Tag>, a: Option<Spot>, b: Option<Spot>, class: &str, now: bool| -> String {
        let Some(t) = t else { return String::new() };
        let one = |s: Spot, fit: &str| {
            let x = if now && s.anchor == "end" { 100.0 } else { t.x };
            value_label(x, t.y, t.text, &format!("{class}{fit}"), s.dy, s.anchor)
        };
        match (a, b) {
            (Some(a), Some(b)) if a == b => one(a, ""),
            (a, b) => a.map(|a| one(a, &nf)).unwrap_or_default() + &b.map(|b| one(b, &wf)).unwrap_or_default(),
        }
    };
    (marks(main, mn, mw, "", false), marks(now, nn, nw, " rc-mint", true))
}

/// Where the chart is shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Surface {
    /// The Rewards page: axis labels, prior periods and their controls.
    Rewards,
    /// The Overview card: compact, stats under the plot, its own table.
    Overview,
}

/// What a line plots: each day's (or period's) amount, or the running total.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Per,
    Running,
}

/// The rewards chart: one view per range, Today (when drawn) then 7D (the
/// default), 30D and All.
#[derive(Default)]
pub(super) struct Chart {
    /// The browser keeps the choices made here per surface under this name.
    pub surface: &'static str,
    pub mini: bool,
    /// No payout yet: one message instead of the paid views (and of every
    /// view without the Today range).
    pub empty: bool,
    /// The UTC day of the Now point ("2026-12-16"): the day after the last one.
    pub today: String,
    /// What has been paid ([`paid_key`]), for app.js to compare with the KPI row.
    pub paid: String,
    /// Everything the chart is drawn from (day, payouts, today's figure and
    /// readings): the Overview card's poll sends it back and gets nothing
    /// when it's unchanged.
    pub key: String,
    /// Today's readings ([`samples_key`]), for app.js to compare with the
    /// KPI row: a new reading redraws the Today range.
    pub samples: String,
    /// The Today range is drawn (first on the switch).
    pub has_today: bool,
    pub views: Vec<View>,
}

/// One range: its headline, plots, legend and (Overview) table.
pub(super) struct View {
    /// "today", "7", "30" or "all", as the switch names it.
    pub key: &'static str,
    pub kicker: String,
    pub total: String,
    pub chip: Option<Chip>,
    pub total_note: String,
    pub stats: Vec<Stat>,
    /// One plot per mode; the first (per day or per week) shows by default.
    pub plots: Vec<ModePlot>,
    /// "Per day", "Per week"…: the per-period mode's name on the switch.
    pub per_label: &'static str,
    /// The Per day / Running total switch (not on Today, a running total by nature).
    pub modes: bool,
    /// The headline (not on a paid range before any payout).
    pub hero: bool,
    /// Shown instead of the plots: what couldn't be read, or that nothing
    /// has been paid yet.
    pub error: Option<String>,
    /// The panel heading while `error` shows.
    pub heading: &'static str,
    pub legend: Legend,
    pub table: Table,
}

/// A plot and the mode it is for.
pub(super) struct ModePlot {
    /// "per", "total" or "bars"; "today" for Today's one plot.
    pub mode: &'static str,
    /// The panel heading while it shows.
    pub title: &'static str,
    pub plot: Plot,
}

pub(super) struct Chip {
    pub text: String,
    pub up: bool,
}

pub(super) struct Stat {
    pub label: String,
    pub value: String,
}

pub(super) struct Plot {
    /// The plot's SVG markup (built here from dates and amounts only).
    pub svg: String,
    /// The Now lane's SVG markup, when today's figure is shown.
    pub lane: Option<String>,
    pub bars: bool,
    pub aria_label: String,
    /// `aria_label` without the Now sentence, for when app.js hides Now.
    pub label_without_now: Option<String>,
    pub points: usize,
    /// What a screen reader hears before any key is pressed: the last point.
    pub valuetext: String,
    /// The `.rc-plot` style that widens its left gutter to fit the dollar
    /// labels ("" where app.css's default fits them).
    pub gutter: String,
}

/// The legend under the plot.
#[derive(Default)]
pub(super) struct Legend {
    /// The solid line's label.
    pub main: String,
    /// Each prior period's dates, newest first (Rewards page).
    pub prior: Vec<String>,
    /// "Weeks back", "Months back" or "Days back".
    pub prior_control: &'static str,
    /// "week", "30-day period" or "day", for the controls' names.
    pub prior_unit: &'static str,
    pub now: bool,
    /// 30D bars: the earlier days' label (the latest 7 are "Last 7 days").
    pub bars_main: Option<String>,
    /// Today: the main line is green (accrued, not paid).
    pub accrued: bool,
    /// Today: the dashed even-pace line.
    pub pace: bool,
    /// Today: some stretch of today had no readings (dotted).
    pub gaps: bool,
    /// Today: the days back (as numbered on the Days back control, "1 3")
    /// with a stretch without readings: "No samples" shows while one is drawn.
    pub gap_priors: String,
    /// Today: the days back (numbered as on the Days back control) whose
    /// files couldn't be read.
    pub unreadable: Vec<usize>,
    /// Today: its line ends on the latest reading, provisional.
    pub latest: bool,
    /// Today: the latest reading is stale ("09:01"): no Now, the last reading.
    pub last_reading: Option<String>,
}

impl Legend {
    /// Day back `n` (from 1) couldn't be read.
    pub fn is_unreadable(&self, n: &usize) -> bool {
        self.unreadable.contains(n)
    }

    /// The prior period Days back starts on: the nearest that can be read.
    pub fn back_default(&self) -> usize {
        (1..=self.prior.len()).find(|n| !self.is_unreadable(n)).unwrap_or(1)
    }

    /// Why the compare box is off: no day back could be read.
    pub fn compare_off(&self) -> Option<String> {
        if (1..=self.prior.len()).any(|n| !self.is_unreadable(&n)) {
            return None;
        }
        match self.prior.as_slice() {
            [] => None,
            [day] => Some(format!("Couldn't read {day}'s samples")),
            _ => Some("Couldn't read any day back's samples".into()),
        }
    }
}

/// The Overview's "Show as table" for one range.
#[derive(Default)]
pub(super) struct Table {
    /// The first column's heading.
    pub first: &'static str,
    /// The second's: "Paid", or "Accrued" for Today.
    pub value_head: &'static str,
    pub extra: Option<&'static str>,
    pub rows: Vec<TableRow>,
}

pub(super) struct TableRow {
    pub name: String,
    pub value: String,
    pub extra: String,
}

/// "$1,234.57", rounded half away from zero; a positive amount under half a
/// cent is "<$0.01", never "$0.00".
pub(super) fn dollars(v: Decimal) -> String {
    if v > Decimal::ZERO && v < Decimal::new(5, 3) {
        return "<$0.01".into();
    }
    let s = crate::rewards::market_data::fmt_shares(v);
    match s.strip_prefix('-') {
        Some(abs) => format!("-${abs}"),
        None => format!("${s}"),
    }
}

/// An axis label: "$20", "$2.50", "$1,000".
fn axis_label(v: Decimal) -> String {
    // Gridlines are 1, 2, 2.5 or 5 steps of a power of ten, so the short form
    // stays exact: "$12.5k", "$1.25M".
    let (thousand, million) = (Decimal::from(1_000), Decimal::from(1_000_000));
    let short = |unit: Decimal, suffix: &str| {
        let sign = if v.is_sign_negative() { "-" } else { "" };
        format!("{sign}${}{suffix}", (v.abs() / unit).normalize())
    };
    if v.abs() >= million {
        return short(million, "M");
    }
    if v.abs() >= Decimal::from(10_000) {
        return short(thousand, "k");
    }
    // A 0.025 step's 0.075 would round to "$0.08": show every decimal.
    if v.normalize().scale() > 2 {
        return short(Decimal::ONE, "");
    }
    let s = dollars(v);
    if v.fract().is_zero() {
        s.trim_end_matches(".00").to_string()
    } else {
        s
    }
}

/// The gridline step: four steps of 1, 2, 2.5 or 5 × a power of ten reach `range`.
fn grid_step(range: Decimal) -> Decimal {
    let raw = range / Decimal::from(4);
    if raw <= Decimal::ZERO {
        return Decimal::ONE;
    }
    let mut magnitude = Decimal::new(1, 2);
    for _ in 0..30 {
        for c in [Decimal::ONE, Decimal::TWO, Decimal::new(25, 1), Decimal::from(5)] {
            match c.checked_mul(magnitude) {
                Some(step) if step >= raw => return step,
                Some(_) => {}
                None => return raw,
            }
        }
        match magnitude.checked_mul(Decimal::TEN) {
            Some(m) => magnitude = m,
            None => return raw,
        }
    }
    raw
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Grid {
    Labelled,
    Lines,
    Mini,
}

impl Grid {
    fn of(mini: bool) -> Self {
        if mini {
            Grid::Mini
        } else {
            Grid::Labelled
        }
    }
}

/// Vertical scale: gridlines `step` apart from `-lo_steps` to `hi_steps`
/// steps, $0 among them, so a negative amount is drawn below zero.
struct Scale {
    step: Decimal,
    lo_steps: i64,
    hi_steps: i64,
}

impl Scale {
    fn new(values: impl IntoIterator<Item = Decimal>) -> Self {
        let (mut min, mut max) = (Decimal::ZERO, Decimal::ZERO);
        for v in values {
            min = min.min(v);
            max = max.max(v);
        }
        let step = grid_step(max.checked_sub(min).unwrap_or(Decimal::MAX));
        let steps = |v: Decimal| v.checked_div(step).map_or(4, |n| n.ceil().to_i64().unwrap_or(4));
        // Up to the first step at or above the largest amount (at most four).
        let (lo_steps, hi_steps) = (steps(-min), steps(max).max(1));
        Scale { step, lo_steps, hi_steps }
    }

    fn lo(&self) -> f64 {
        -(self.lo_steps as f64) * self.step.to_f64().unwrap_or(1.0)
    }

    fn top(&self) -> f64 {
        self.hi_steps as f64 * self.step.to_f64().unwrap_or(1.0)
    }

    fn y_of(&self, v: f64) -> f64 {
        let (lo, top) = (self.lo(), self.top());
        let f = if top > lo { (top - v) / (top - lo) } else { 1.0 };
        TOP_PAD + f.clamp(0.0, 1.0) * (100.0 - TOP_PAD)
    }

    fn y(&self, v: Decimal) -> f64 {
        self.y_of(v.to_f64().unwrap_or(0.0))
    }

    fn zero(&self) -> f64 {
        self.y_of(0.0)
    }

    /// Gridlines: labelled in dollars, unlabelled (`Grid::Lines`), or just
    /// zero, the middle and the lowest (`Grid::Mini`). The $0 line is solid.
    fn grid(&self, grid: Grid) -> String {
        let mut s = String::from("<g class=\"rc-grid\">");
        let sf = self.step.to_f64().unwrap_or(1.0);
        for k in -self.lo_steps..=self.hi_steps {
            let shown = k == 0 || k == -self.lo_steps || (self.hi_steps >= 2 && k == self.hi_steps / 2);
            if grid == Grid::Mini && !shown {
                continue;
            }
            let y = self.y_of(k as f64 * sf);
            let class = if k == 0 { "rc-base" } else { "rc-gl" };
            s += &format!("<line class=\"{class}\" x1=\"0\" x2=\"100%\" y1=\"{y:.2}%\" y2=\"{y:.2}%\"/>");
            if let (Grid::Labelled, Some(v)) = (grid, self.step.checked_mul(Decimal::from(k))) {
                s += &format!(
                    "<text class=\"rc-axis\" x=\"-{AXIS_GAP}\" y=\"{y:.2}%\" dy=\"4\" text-anchor=\"end\">{}</text>",
                    esc(&axis_label(v))
                );
            }
        }
        s + "</g>"
    }

    /// The left gutter in px for `grid`'s dollar labels, wide and narrow:
    /// app.css's default, or wider to fit them.
    fn gutter_px(&self, grid: Grid) -> [f64; 2] {
        if grid != Grid::Labelled {
            return AXIS_GUTTER;
        }
        let chars = (-self.lo_steps..=self.hi_steps)
            .filter_map(|k| self.step.checked_mul(Decimal::from(k)))
            .map(|v| axis_label(v).chars().count())
            .max()
            .unwrap_or(0) as f64;
        let [wide, narrow] = AXIS_GUTTER;
        let fit = |char_w: f64, least: f64| (AXIS_GAP + chars * char_w + 3.0).ceil().max(least);
        [fit(AXIS_CHAR_W[0], wide), fit(AXIS_CHAR_W[1], narrow)]
    }
}

/// [`Plot::gutter`] for a gutter of `px` (wide, narrow).
fn gutter_style(px: [f64; 2]) -> String {
    if px == AXIS_GUTTER {
        String::new()
    } else {
        format!("--rc-axis:{}px;--rc-axis-n:{}px", px[0], px[1])
    }
}

/// `.rc-plot`'s left gutter in px in app.css, wide and narrow: room for the
/// dollar labels, drawn `AXIS_GAP` px left of the plot.
const AXIS_GUTTER: [f64; 2] = [43.0, 31.0];
const AXIS_GAP: f64 = 10.0;
/// A dollar label's character width at 11.5 and 10 px mono, on the large side.
const AXIS_CHAR_W: [f64; 2] = [7.2, 6.3];

/// Text for SVG markup built here: `<`, `>`, `&` and `"` escaped ("<$0.01").
fn esc(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

/// A scrub point: where it is (percent of its SVG) and what the readout says.
struct Point {
    x: f64,
    y: f64,
    name: String,
    value: String,
    note: String,
    /// One readout line per prior period ("" where that day has no data).
    prior: Vec<String>,
    /// "paid", "bar", "recent" or "now": the cursor's colour.
    kind: &'static str,
}

impl Point {
    fn text(&self) -> String {
        format!("{}, {}, {}", self.name, self.value, self.note)
    }

    /// The point as a circle of radius `r` (0: invisible) carrying its readout.
    fn circle(&self, r: f64, class: &str) -> String {
        let prior = if self.prior.is_empty() {
            String::new()
        } else {
            format!(" data-prior=\"{}\"", esc(&self.prior.join("|")))
        };
        format!(
            "<circle class=\"rc-pt {class}\" cx=\"{x:.3}%\" cy=\"{y:.3}%\" r=\"{r}\" data-x=\"{x:.3}\" data-y=\"{y:.3}\" \
             data-name=\"{}\" data-value=\"{}\" data-note=\"{}\" data-kind=\"{}\"{prior}/>",
            esc(&self.name),
            esc(&self.value),
            esc(&self.note),
            self.kind,
            x = self.x,
            y = self.y,
        )
    }
}

/// A smooth curve through `pts` (x, y in percent) in the nested 1000-unit box:
/// cubic segments with slopes that never overshoot a local peak or dip.
fn curve(pts: &[(f64, f64)]) -> String {
    let p: Vec<(f64, f64)> = pts.iter().map(|(x, y)| (x * 10.0, y * 10.0)).collect();
    let Some(&(x0, y0)) = p.first() else { return String::new() };
    let n = p.len();
    let slope = |i: usize| -> f64 {
        if n < 2 {
            0.0
        } else if i == 0 {
            p[1].1 - p[0].1
        } else if i == n - 1 {
            p[i].1 - p[i - 1].1
        } else {
            let a = p[i].1 - p[i - 1].1;
            let b = p[i + 1].1 - p[i].1;
            if a * b > 0.0 {
                2.0 * a * b / (a + b)
            } else {
                0.0
            }
        }
    };
    let mut d = format!("M{x0:.1} {y0:.1}");
    for i in 1..n {
        let (ax, ay) = p[i - 1];
        let (bx, by) = p[i];
        let dx = (bx - ax) / 3.0;
        d += &format!(
            "C{:.1} {:.1},{:.1} {:.1},{bx:.1} {by:.1}",
            ax + dx,
            ay + slope(i - 1) / 3.0,
            bx - dx,
            by - slope(i) / 3.0
        );
    }
    d
}

/// The paid line with its fading fill down to $0 (`zero`), plus the dashed
/// `prior` lines behind it (the first shown, the rest off until asked for).
fn line_marks(id: &str, pts: &[(f64, f64)], prior: &[Vec<(f64, f64)>], zero: f64) -> String {
    let mut s = format!(
        "<svg class=\"rc-curves\" viewBox=\"0 0 1000 1000\" preserveAspectRatio=\"none\" width=\"100%\" height=\"100%\">\
         <defs><linearGradient id=\"{id}\" x1=\"0\" y1=\"0\" x2=\"0\" y2=\"1\">\
         <stop offset=\"0\" class=\"rc-shade-top\"/><stop offset=\"1\" class=\"rc-shade-end\"/></linearGradient></defs>"
    );
    for (k, w) in prior.iter().enumerate().filter(|(_, w)| w.len() > 1) {
        let off = if k == 0 { "" } else { " rc-off" };
        s += &format!(
            "<path class=\"rc-prior p{n}{off}\" data-prior-n=\"{n}\" d=\"{}\" vector-effect=\"non-scaling-stroke\"/>",
            curve(w),
            n = k + 1,
        );
    }
    if let (Some(first), Some(last), true) = (pts.first(), pts.last(), pts.len() > 1) {
        let d = curve(pts);
        s += &format!(
            "<path class=\"rc-fill\" fill=\"url(#{id})\" d=\"{d}L{:.1} {z:.1}L{:.1} {z:.1}Z\"/>",
            last.0 * 10.0,
            first.0 * 10.0,
            z = zero * 10.0,
        );
        s += &format!("<path class=\"rc-line\" d=\"{d}\" vector-effect=\"non-scaling-stroke\"/>");
    }
    s + "</svg>"
}

/// A value label at `x`, `y`, `dy` px off, placed by [`placed_labels`].
fn value_label(x: f64, y: f64, text: &str, class: &str, dy: f64, anchor: &str) -> String {
    format!(
        "<text class=\"rc-value{class}\" x=\"{x:.3}%\" y=\"{y:.3}%\" dy=\"{dy}\" text-anchor=\"{anchor}\">{}</text>",
        esc(text)
    )
}

/// A date under the plot. `fit`: "" for every width, "w" wide only, "n" narrow only.
fn tick(x: f64, text: &str, anchor: &str, fit: &str) -> String {
    let class = if fit.is_empty() { "rc-tick".to_string() } else { format!("rc-tick {fit}") };
    format!("<text class=\"{class}\" x=\"{x:.3}%\" y=\"100%\" dy=\"21\" text-anchor=\"{anchor}\">{}</text>", esc(text))
}

fn day_name(d: NaiveDate) -> String {
    d.format("%a, %b %-d").to_string()
}

fn svg(class: &str, attrs: &str, body: &str) -> String {
    format!("<svg class=\"{class}\"{attrs} aria-hidden=\"true\" focusable=\"false\">{body}</svg>")
}

fn keyboard_hint(what: &str, span: &str) -> String {
    format!("{what} in UTC, {span}. Use the left and right arrow keys to read each amount.")
}

// ── Date ticks ──────────────────────────────────────────────────────────────
//
// Like the value labels, the dates under a plot are placed with a px model of
// each size app.css draws it at: at each, as many evenly spread dates as fit
// its narrowest width without meeting, each inside the plot box.

/// Room kept between two dates, in px (on top of `tick_width`'s margin:
/// real dates come out about 8% narrower).
const TICK_GAP: f64 = 4.0;

/// A date tick's width in px at `px`: Geist's advances in em, rounded up
/// (checked in Chromium against every month, day and year label).
fn tick_width(text: &str, px: f64) -> f64 {
    let em: f64 = text
        .chars()
        .map(|c| match c {
            '0'..='9' => 0.67,
            ' ' => 0.3,
            'w' | 'm' => 0.82,
            c if c.is_uppercase() => 0.78,
            _ => 0.6,
        })
        .sum();
    em * px
}

/// A size the dates are drawn at (app.css's `rc` container queries).
struct TickSize {
    /// The sizes a date picked here shows at: "n" below 520 px of chart,
    /// "w" up to 900 px, "x" from there ("w x" on the card, which keeps its
    /// wide dates however wide it gets).
    class: &'static str,
    narrow: bool,
    /// Font size, narrowest drawing width, Now lane width (0 without), and
    /// the plot box's padding left and right of the drawing area.
    px: f64,
    width: f64,
    lane: f64,
    left: f64,
    right: f64,
}

fn tick_sizes(frame: &Frame) -> Vec<TickSize> {
    let [phone, wide, wider] = chart_widths(frame.surface);
    let size = |class, narrow: bool, px, chart| TickSize {
        class,
        narrow,
        px,
        width: frame.drawing(chart, narrow),
        lane: frame.lane_width(narrow),
        left: frame.left(narrow),
        right: frame.right(narrow),
    };
    match frame.surface {
        Surface::Rewards => {
            vec![size("n", true, 11.0, phone), size("w", false, 12.0, wide), size("x", false, 12.0, wider)]
        }
        Surface::Overview => vec![size("n", true, 11.0, phone), size("w x", false, 11.0, wide)],
    }
}

/// A plot's row of dates: `n` points at `x(i)` percent, at most `most`
/// intervals between dates (narrow, wide), in `frame` (with the Now lane, and
/// its own "Now", to the right when it has one). `even`: only as many
/// intervals as divide the points evenly (Today's hours: every 3, 4, 6 h…).
struct TickRow<'a> {
    frame: Frame,
    n: usize,
    x: &'a dyn Fn(usize) -> f64,
    most: [usize; 2],
    even: bool,
}

/// A date placed at one size: point, text, anchor, left and right in px.
type PlacedTick = (usize, String, &'static str, f64, f64);

impl TickRow<'_> {
    /// The ticks, `label(i, narrow)` naming point `i`: one per point and
    /// placement, classed by the sizes it shows at ("" for all).
    fn marks(&self, label: &dyn Fn(usize, bool) -> String) -> String {
        let sizes = tick_sizes(&self.frame);
        let picks: Vec<Vec<PlacedTick>> = sizes.iter().map(|s| self.pick(s, label)).collect();
        let mut out = String::new();
        for i in 0..self.n {
            let mut shown: Vec<(&str, &str, Vec<&str>)> = Vec::new();
            for (size, pick) in sizes.iter().zip(&picks) {
                if let Some(t) = pick.iter().find(|t| t.0 == i) {
                    match shown.iter_mut().find(|g| g.0 == t.1 && g.1 == t.2) {
                        Some(g) => g.2.push(size.class),
                        None => shown.push((&t.1, t.2, vec![size.class])),
                    }
                }
            }
            for (text, anchor, classes) in shown {
                let class = if classes.len() == sizes.len() { String::new() } else { classes.join(" ") };
                out += &tick((self.x)(i), text, anchor, &class);
            }
        }
        out
    }

    /// The most evenly spread dates that fit `s` (the first and last at
    /// least, else the last alone), each centred where it fits.
    fn pick(&self, s: &TickSize, label: &dyn Fn(usize, bool) -> String) -> Vec<PlacedTick> {
        // With the lane, a date may reach into it up to the "Now" under its dot.
        let right = if self.frame.lane { s.lane * 0.62 - tick_width("Now", s.px) / 2.0 - TICK_GAP } else { s.right };
        let place = |i: usize| -> PlacedTick {
            let text = label(i, s.narrow);
            let w = tick_width(&text, s.px);
            let at = (self.x)(i) / 100.0 * s.width;
            let (anchor, left) = if at - w / 2.0 >= -s.left && at + w / 2.0 <= s.width + right {
                ("middle", at - w / 2.0)
            } else if at < s.width / 2.0 {
                ("start", at)
            } else {
                ("end", at - w)
            };
            (i, text, anchor, left, left + w)
        };
        let most = if s.narrow { self.most[0] } else { self.most[1] };
        for k in (1..=most.max(1)).rev().filter(|k| !self.even || self.n.saturating_sub(1).is_multiple_of(*k)) {
            let picked: Vec<PlacedTick> = spread(self.n, k).into_iter().map(place).collect();
            let apart = picked.windows(2).all(|p| p[0].4 + TICK_GAP <= p[1].3);
            if apart && picked.iter().all(|t| t.3 >= -s.left && t.4 <= s.width + right) {
                return picked;
            }
        }
        vec![place(self.n.saturating_sub(1))]
    }
}

/// `intervals + 1` tick indexes spread over `n` points.
fn spread(n: usize, intervals: usize) -> Vec<usize> {
    let k = intervals.min(n.saturating_sub(1));
    if k == 0 {
        return vec![0];
    }
    (0..=k).map(|j| ((j * (n - 1)) as f64 / k as f64).round() as usize).collect()
}

/// Today so far in its own lane right of the plot, never joined to the paid
/// line but joined to the last paid point (`from`, its height) by a dotted
/// connector: at `base` (the running total through yesterday, or $0) plus
/// `amount`. app.js redraws the chart when the KPI row brings a new figure
/// and hides the point when there is none.
fn now_point(scale: &Scale, today: NaiveDate, base: Decimal, amount: Decimal, running: bool) -> Option<Point> {
    let value = base.checked_add(amount)?;
    Some(Point {
        x: 62.0,
        y: scale.y(value),
        name: format!("Today so far · {}", today.format("%b %-d")),
        value: dollars(value),
        note: if running {
            format!("Running total with today's {} · provisional, not paid yet", dollars(amount))
        } else {
            "Accrued, not paid yet · provisional".into()
        },
        prior: Vec::new(),
        kind: "now",
    })
}

/// The lane for `point`, with its `label` (from [`placed_labels`]).
fn now_lane(scale: &Scale, today: NaiveDate, amount: Decimal, point: &Point, from: Option<f64>, label: &str) -> String {
    let body = format!(
        "{grid}<rect class=\"rc-lane-bg\" x=\"24%\" y=\"0\" width=\"76%\" height=\"100%\"/>\
         <line class=\"rc-split\" x1=\"24%\" x2=\"24%\" y1=\"0\" y2=\"100%\"/>\
         {link}<circle class=\"rc-ring\" cx=\"62%\" cy=\"{y:.3}%\" r=\"10\"/>{dot}{label}\
         <text class=\"rc-tick rc-mint\" x=\"62%\" y=\"100%\" dy=\"21\" text-anchor=\"middle\">Now</text>",
        grid = scale.grid(Grid::Lines),
        // From the last paid point, at the lane's left edge (the plot's right
        // edge), to Now: dotted, so it never reads as a paid day.
        link = from.map_or(String::new(), |y0| {
            format!("<line class=\"rc-link\" x1=\"0\" y1=\"{y0:.3}%\" x2=\"62%\" y2=\"{:.3}%\"/>", point.y)
        }),
        y = point.y,
        dot = point.circle(6.0, "rc-now"),
    );
    // app.js compares this with the KPI row's figure to know when to redraw.
    let attrs = format!(" data-rc-lane data-day=\"{today}\" data-amount=\"{}\"", amount.normalize());
    svg("rc-lane", &attrs, &body)
}

/// A line plot (7D or 30D): each day's amount or the running total, prior
/// periods dashed behind it (Rewards page), and today so far in its own lane.
fn line_plot(s: &Span, key: &str, surface: Surface, mode: Mode, now: Option<(NaiveDate, Decimal)>) -> Plot {
    let mini = surface == Surface::Overview;
    let len = s.days.len();
    let values: Vec<Option<Decimal>> = match mode {
        Mode::Per => s.days.iter().map(|d| d.amount).collect(),
        Mode::Running => s.running.clone(),
    };
    let prior_values: Vec<Vec<Option<Decimal>>> = match mode {
        Mode::Per => s.prior.iter().map(|w| w.iter().map(|d| d.amount).collect()).collect(),
        Mode::Running => s.prior_running.clone(),
    };
    let base = match mode {
        Mode::Per => Some(Decimal::ZERO),
        // The running total through yesterday is the window's paid total.
        Mode::Running => s.total,
    };
    let now = now.and_then(|(day, v)| Some((day, base?, v)));
    let now_value = now.and_then(|(_, b, v)| b.checked_add(v));
    let drawn_prior: &[Vec<Option<Decimal>>] = if mini { &[] } else { &prior_values };
    let scale = Scale::new(values.iter().chain(drawn_prior.iter().flatten()).flatten().copied().chain(now_value));
    let x = |i: usize| if len < 2 { 50.0 } else { i as f64 / (len - 1) as f64 * 100.0 };
    let prior_labels: Vec<String> = s.prior.iter().map(|w| span_label(w[0].date, w[len - 1].date)).collect();
    let points: Vec<Point> = s
        .days
        .iter()
        .enumerate()
        .filter_map(|(i, d)| {
            let value = values[i]?;
            let own = d.amount?;
            let prior = s
                .prior
                .iter()
                .zip(&prior_values)
                .zip(&prior_labels)
                .map(|((w, vals), label)| {
                    vals[i]
                        .map(|v| {
                            let what = if mode == Mode::Running { " so far" } else { "" };
                            format!("{label} · {}{what} · {}", w[i].date.format("%b %-d"), dollars(v))
                        })
                        .unwrap_or_default()
                })
                .collect();
            Some(Point {
                x: x(i),
                y: scale.y(value),
                name: day_name(d.date),
                value: dollars(value),
                note: match mode {
                    Mode::Per => "Paid · UTC".into(),
                    Mode::Running => format!("Running total · that day {}", dollars(own)),
                },
                prior,
                kind: "paid",
            })
        })
        .collect();
    let line: Vec<(f64, f64)> = points.iter().map(|p| (p.x, p.y)).collect();
    let prior_lines: Vec<Vec<(f64, f64)>> = drawn_prior
        .iter()
        .map(|vals| vals.iter().enumerate().filter_map(|(i, v)| v.map(|v| (x(i), scale.y(v)))).collect())
        .collect();
    let mode_key = if mode == Mode::Per { "per" } else { "total" };
    let id = format!("rc-shade-{}-{key}-{mode_key}", surface_key(surface));
    let gutter = scale.gutter_px(Grid::of(mini));
    let mut body = scale.grid(Grid::of(mini)) + &line_marks(&id, &line, &prior_lines, scale.zero());
    let labelled = match mode {
        Mode::Per => s.best.and_then(|b| points.iter().find(|p| p.name == day_name(b.date))),
        Mode::Running => points.last(),
    };
    let now_pt = now.and_then(|(day, b, v)| now_point(&scale, day, b, v, mode == Mode::Running).map(|p| (day, v, p)));
    let main_tag = labelled.map(|p| Tag { x: p.x, y: p.y, text: &p.value });
    let now_tag = now_pt.as_ref().map(|(_, _, p)| Tag { x: p.x, y: p.y, text: &p.value });
    let frame = Frame { surface, gutter, lane: now_pt.is_some(), bars: false };
    let (main_label, now_label) = placed_labels(&frame, main_tag.as_ref(), now_tag.as_ref());
    body += &main_label;
    let r = match (len > 7, mini) {
        (false, false) => 4.0,
        (true, true) => 2.0,
        _ => 3.0,
    };
    for p in &points {
        body += &p.circle(r, "rc-dot");
    }
    if let (true, Some(p)) = (mini, points.last()) {
        body += &format!(
            "<circle class=\"rc-end-ring\" cx=\"{x:.3}%\" cy=\"{y:.3}%\" r=\"7\"/><circle class=\"rc-end\" cx=\"{x:.3}%\" cy=\"{y:.3}%\" r=\"3.8\"/>",
            x = p.x,
            y = p.y
        );
    }
    // A week's narrow Rewards plot names each day by its number.
    let most = if len <= 7 { [len - 1; 2] } else { [3, 7] };
    let row = TickRow { frame, n: len, x: &x, most, even: false };
    body += &row.marks(&|i, narrow| {
        let format = if narrow && len <= 7 && !mini { "%-d" } else { "%b %-d" };
        s.days[i].date.format(format).to_string()
    });

    let range = span_label(s.days[0].date, s.days[len - 1].date);
    let what = if mode == Mode::Per { "Daily payouts" } else { "Running total of payouts" };
    let mut aria_label = keyboard_hint(what, &range);
    let mut lane = None;
    let mut last_text = points.last().map(Point::text);
    let from = points.last().filter(|p| p.x >= 100.0).map(|p| p.y);
    let mut label_without_now = None;
    if let Some((day, amount, point)) = &now_pt {
        label_without_now = Some(aria_label.clone());
        aria_label += " The last point, Now, is today so far: provisional, not paid yet.";
        last_text = Some(point.text());
        lane = Some(now_lane(&scale, *day, *amount, point, from, &now_label));
    }
    Plot {
        svg: svg("rc-svg", "", &body),
        points: points.len() + usize::from(lane.is_some()),
        lane,
        bars: false,
        label_without_now,
        aria_label,
        valuetext: last_text.unwrap_or_default(),
        gutter: gutter_style(gutter),
    }
}

/// The 30D bars: quiet bars, the latest seven wider and lighter after a divider.
fn bars_plot(m: &Span, surface: Surface) -> Plot {
    let mini = surface == Surface::Overview;
    let scale = Scale::new(m.days.iter().filter_map(|d| d.amount));
    let n = m.days.len();
    let slot = 100.0 / n as f64;
    let split = n.saturating_sub(7);
    let zero = scale.zero();
    let gutter = scale.gutter_px(Grid::of(mini));
    let mut body = scale.grid(Grid::of(mini));
    if m.days[..split].iter().any(|d| d.amount.is_some()) {
        let x = split as f64 * slot;
        body += &format!("<line class=\"rc-split\" x1=\"{x:.3}%\" x2=\"{x:.3}%\" y1=\"{TOP_PAD}%\" y2=\"100%\"/>");
    }
    let mut points = Vec::new();
    for (i, d) in m.days.iter().enumerate() {
        let Some(amount) = d.amount else { continue };
        let recent = i >= split;
        let x = slot * (i as f64 + 0.5);
        let y = scale.y(amount);
        if !amount.is_zero() {
            let w = slot * if recent { 0.74 } else { 0.56 };
            body += &format!(
                "<rect class=\"rc-bar{}\" x=\"{:.3}%\" y=\"{:.3}%\" width=\"{w:.3}%\" height=\"{:.3}%\" rx=\"2\"/>",
                if recent { " recent" } else { "" },
                x - w / 2.0,
                y.min(zero),
                (y - zero).abs()
            );
        }
        points.push(Point {
            x,
            y,
            name: day_name(d.date),
            value: dollars(amount),
            note: if recent { "Paid · last 7 days" } else { "Paid · UTC" }.into(),
            prior: Vec::new(),
            kind: if recent { "recent" } else { "bar" },
        });
    }
    for p in &points {
        body += &p.circle(0.0, "");
    }
    let x = |i: usize| slot * (i as f64 + 0.5);
    let frame = Frame { surface, gutter, lane: false, bars: true };
    let row = TickRow { frame, n, x: &x, most: [4, 8], even: false };
    body += &row.marks(&|i, _| m.days[i].date.format("%b %-d").to_string());
    let range = span_label(m.days[0].date, m.days[n - 1].date);
    Plot {
        svg: svg("rc-svg", "", &body),
        lane: None,
        bars: true,
        label_without_now: None,
        aria_label: keyboard_hint("Daily payouts", &range),
        points: points.len(),
        valuetext: points.last().map(Point::text).unwrap_or_default(),
        gutter: gutter_style(gutter),
    }
}

/// What a point of the All view is called: a day, or its days, with the year
/// when the history spans years.
fn period_name(a: &AllTime, p: &Period) -> String {
    let years = a.first.year() != a.last.year();
    match (a.bucket_days, years) {
        (1, false) => day_name(p.start),
        (1, true) => p.start.format("%a, %b %-d, %Y").to_string(),
        (_, false) => span_label(p.start, p.end),
        (_, true) => span_label_year(p.start, p.end),
    }
}

/// The All plot: every day, or totals of seven days or more; or the running
/// total over the same points. No Now point: today is not paid.
fn all_plot(a: &AllTime, surface: Surface, mode: Mode) -> Plot {
    let mini = surface == Surface::Overview;
    let values: Vec<Option<Decimal>> = match mode {
        Mode::Per => a.periods.iter().map(|p| p.amount).collect(),
        Mode::Running => a.running.clone(),
    };
    let drawn: Vec<(usize, Decimal)> = values.iter().enumerate().filter_map(|(i, v)| v.map(|v| (i, v))).collect();
    let peak = drawn.iter().fold(None::<(usize, Decimal)>, |top, &(i, v)| match top {
        Some((_, t)) if t >= v => top,
        _ => Some((i, v)),
    });
    let scale = Scale::new(drawn.iter().map(|(_, v)| *v));
    let n = a.periods.len();
    let x = |i: usize| if n < 2 { 50.0 } else { i as f64 / (n - 1) as f64 * 100.0 };
    let years = a.first.year() != a.last.year();
    let points: Vec<Point> = drawn
        .iter()
        .map(|&(i, v)| {
            let p = &a.periods[i];
            let own = p.amount.map_or("—".into(), dollars);
            let best = if years { p.top.date.format("%b %-d, %Y") } else { p.top.date.format("%b %-d") };
            Point {
                x: x(i),
                y: scale.y(v),
                name: period_name(a, p),
                value: dollars(v),
                note: match (mode, a.bucket_days > 1) {
                    (Mode::Per, true) => format!("Best: {best} · {}", dollars(p.top.amount)),
                    (Mode::Per, false) => "Paid · UTC".into(),
                    (Mode::Running, _) => format!(
                        "Total paid so far · that {} {own}",
                        match a.bucket_days {
                            1 => "day",
                            7 => "week",
                            _ => "period",
                        }
                    ),
                },
                prior: Vec::new(),
                kind: "paid",
            }
        })
        .collect();
    let line: Vec<(f64, f64)> = points.iter().map(|p| (p.x, p.y)).collect();
    let mode_key = if mode == Mode::Per { "per" } else { "total" };
    let id = format!("rc-shade-{}-all-{mode_key}", surface_key(surface));
    let gutter = scale.gutter_px(Grid::of(mini));
    let frame = Frame { surface, gutter, lane: false, bars: false };
    let mut body = scale.grid(Grid::of(mini)) + &line_marks(&id, &line, &[], scale.zero());
    for p in &points {
        body += &p.circle(0.0, "");
    }
    let labelled = match mode {
        Mode::Per => peak.and_then(|(i, _)| drawn.iter().position(|(j, _)| *j == i)).map(|k| &points[k]),
        Mode::Running => points.last(),
    };
    if let Some(p) = labelled {
        if mode == Mode::Per {
            body += &format!("<circle class=\"rc-peak\" cx=\"{:.3}%\" cy=\"{:.3}%\" r=\"4\"/>", p.x, p.y);
        }
        let tag = Tag { x: p.x, y: p.y, text: &p.value };
        body += &placed_labels(&frame, Some(&tag), None).0;
    }
    if let Some(p) = points.last() {
        body += &format!("<circle class=\"rc-end\" cx=\"{:.3}%\" cy=\"{:.3}%\" r=\"5\"/>", p.x, p.y);
    }
    let format = if a.bucket_days > 1 && a.days >= 365 { "%b %Y" } else { "%b %-d" };
    let row = TickRow { frame, n, x: &x, most: [4, 9], even: false };
    body += &row.marks(&|i, _| a.periods[i].end.format(format).to_string());
    let what = match (mode, a.bucket_days) {
        (Mode::Running, _) => "Total paid over time",
        (Mode::Per, 1) => "Daily payouts",
        (Mode::Per, 7) => "Weekly payouts",
        (Mode::Per, _) => "Multi-week payouts",
    };
    Plot {
        svg: svg("rc-svg", "", &body),
        lane: None,
        bars: false,
        label_without_now: None,
        aria_label: keyboard_hint(what, &span_label(a.first, a.last)),
        points: points.len(),
        valuetext: points.last().map(Point::text).unwrap_or_default(),
        gutter: gutter_style(gutter),
    }
}

// ── Today ───────────────────────────────────────────────────────────────────
//
// Today's accrued rewards through the UTC day, from the readings the today
// sampler keeps (`today_samples`). Each reading is the day's running total,
// so the line holds it until the next one (a step line), from $0 at 00:00 to
// the latest reading (Now). Where no reading was made for longer than
// `GAP_AFTER` a dotted join stands in: nothing is drawn as if it had been
// read. Marks are placed from the readings and the payouts; the clock counts
// only once the latest reading is older than `GAP_AFTER` (the bot stopped),
// and then to the minute. So the Overview card's key changes when a reading
// lands, or once a minute while none does, and only then.

/// Today's readings as read from its sample file.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum Readings {
    /// The day's samples, oldest first: none yet is an empty list.
    Read(Vec<Sample>),
    /// The file couldn't be read: an error, never an empty day.
    Failed,
}

/// What the Today range is drawn from.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct TodayInput {
    pub readings: Readings,
    /// Earlier days and their samples, newest first ("Days back"); days
    /// without samples are left out.
    pub prior: Vec<(NaiveDate, Vec<Sample>)>,
}

/// [`TodayInput`] as a page reads it: when, and which days back couldn't be
/// read.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct TodayRead {
    pub input: TodayInput,
    /// When the readings were read: a latest reading older than
    /// [`GAP_AFTER`] by then is stale (the bot stopped, or the sampler backs
    /// off).
    pub at: DateTime<Utc>,
    /// Days back whose files couldn't be read, newest first: shown as
    /// unavailable, not left out.
    pub unreadable: Vec<NaiveDate>,
}

impl TodayRead {
    /// What Today draws from the readings on `day`: [`samples_key`], and
    /// while the latest is stale the minute its stretch without samples
    /// runs to. The KPI row names it too, so a change redraws the chart.
    pub(super) fn key(&self, day: NaiveDate) -> String {
        let key = samples_key(&self.input.readings, day);
        match self.stale_until(day) {
            Some(end) => format!("{key}~{}", clock(day, end)),
            None => key,
        }
    }

    /// Where a stale latest reading's stretch without samples ends: now, to
    /// the minute, or 24:00 once the day is over. `None` while the latest
    /// reading is fresh, and before the first.
    fn stale_until(&self, day: NaiveDate) -> Option<DateTime<Utc>> {
        let Readings::Read(samples) = &self.input.readings else { return None };
        let latest = samples.iter().rev().find(|s| s.at.date_naive() == day)?;
        if self.at - latest.at <= GAP_AFTER {
            return None;
        }
        let minute = self.at.with_second(0).and_then(|t| t.with_nanosecond(0)).unwrap_or(self.at);
        Some(minute.min(day_end(day)))
    }
}

const DAY_SECS: i64 = 86_400;
/// The readout reads the last reading of each quarter hour, the latest and
/// those beside a gap: a day of readings a minute would be 1,440 points.
const SLOT_SECS: i64 = 15 * 60;
pub(super) const NO_PAYOUTS: &str = "No payouts yet. Each UTC day is paid shortly after the following midnight UTC.";

fn day_secs(at: DateTime<Utc>) -> i64 {
    i64::from(at.time().num_seconds_from_midnight())
}

fn day_start(day: NaiveDate) -> DateTime<Utc> {
    day.and_time(NaiveTime::MIN).and_utc()
}

/// 24:00 on `day`: the next day's start.
fn day_end(day: NaiveDate) -> DateTime<Utc> {
    day_start(day).checked_add_signed(Duration::days(1)).unwrap_or(DateTime::<Utc>::MAX_UTC)
}

/// Where `at` is across its day, in percent from 00:00 to 24:00.
fn x_at(at: DateTime<Utc>) -> f64 {
    day_secs(at) as f64 / DAY_SECS as f64 * 100.0
}

/// Where `at` is across `day`, in percent: [`x_at`], with 24:00 at 100.
fn x_on(day: NaiveDate, at: DateTime<Utc>) -> f64 {
    ((at - day_start(day)).num_seconds() as f64 / DAY_SECS as f64 * 100.0).clamp(0.0, 100.0)
}

/// "15:04".
fn hhmm(at: DateTime<Utc>) -> String {
    at.format("%H:%M").to_string()
}

/// [`hhmm`] on `day`, "24:00" at its end.
fn clock(day: NaiveDate, at: DateTime<Utc>) -> String {
    if at >= day_end(day) {
        "24:00".into()
    } else {
        hhmm(at)
    }
}

/// `day`'s own samples, as read back (oldest first).
fn readings_on(samples: &[Sample], day: NaiveDate) -> Vec<Sample> {
    samples.iter().filter(|s| s.at.date_naive() == day).copied().collect()
}

/// What today's readings are: their count, the latest's time and total. It
/// changes when a reading lands and only then ("none" before the first,
/// "failed" when they couldn't be read).
pub(super) fn samples_key(readings: &Readings, day: NaiveDate) -> String {
    match readings {
        Readings::Failed => "failed".into(),
        Readings::Read(samples) => {
            let mut on = samples.iter().filter(|s| s.at.date_naive() == day);
            let count = on.clone().count();
            match on.next_back() {
                Some(last) => format!("{count}/{}/{}", last.at.timestamp(), last.total.normalize()),
                None => "none".into(),
            }
        }
    }
}

/// A day's line: readings held from one to the next, or a stretch with none.
#[derive(Debug, Clone, PartialEq)]
enum Piece {
    /// A step line through these readings.
    Steps(Vec<Sample>),
    /// No reading between these two: a dotted join.
    Gap(Sample, Sample),
}

/// `day`'s readings (oldest first) as step runs and the gaps between them,
/// from $0 at 00:00, where every day's running total starts: a reading more
/// than [`GAP_AFTER`] after the one before (or after midnight) follows a gap.
fn pieces(day: NaiveDate, readings: &[Sample]) -> Vec<Piece> {
    if readings.is_empty() {
        return Vec::new();
    }
    let start = Sample { at: day_start(day), total: Decimal::ZERO };
    let mut out = Vec::new();
    let mut run = vec![start];
    let mut prev = start;
    for &r in readings {
        if r.at - prev.at > GAP_AFTER {
            if run != [start] {
                out.push(Piece::Steps(std::mem::take(&mut run)));
            }
            out.push(Piece::Gap(prev, r));
            run = vec![r];
        } else {
            run.push(r);
        }
        prev = r;
    }
    out.push(Piece::Steps(run));
    out
}

/// The total held at `secs` into a day with `samples`: the last reading at
/// or before then, for up to [`GAP_AFTER`]; `None` before the first and in a gap.
fn held_at(samples: &[Sample], secs: i64) -> Option<Decimal> {
    let i = samples.partition_point(|s| day_secs(s.at) <= secs);
    let s = samples.get(i.checked_sub(1)?)?;
    (secs - day_secs(s.at) <= GAP_AFTER.num_seconds()).then_some(s.total)
}

/// What a day's line (its `pieces`) shows `secs` into the day: the total a
/// step holds there, and after the day's last reading that one, for up to
/// [`GAP_AFTER`] ([`held_at`]). `None` before the line starts and in a gap:
/// no total is read into a stretch drawn without readings.
fn drawn_at(pieces: &[Piece], secs: i64) -> Option<Decimal> {
    let last = pieces.len().checked_sub(1)?;
    let within = |run: &[Sample], open: bool| {
        run.first().is_some_and(|a| day_secs(a.at) <= secs)
            && (open || run.last().is_some_and(|b| secs <= day_secs(b.at)))
    };
    pieces.iter().enumerate().find_map(|(i, p)| match p {
        Piece::Steps(run) if within(run, i == last) => held_at(run, secs),
        _ => None,
    })
}

/// The even pace `secs` into the day: `average` spread evenly from $0 at 00:00.
fn pace_at(average: Decimal, secs: i64) -> Option<Decimal> {
    average.checked_mul(Decimal::from(secs))?.checked_div(Decimal::from(DAY_SECS))
}

/// A day back on the Today range.
#[derive(Debug, Clone, PartialEq)]
struct Back {
    day: NaiveDate,
    /// Its readings and the line drawn through them; `None` when its file
    /// couldn't be read.
    read: Option<(Vec<Sample>, Vec<Piece>)>,
}

impl Back {
    fn has_gap(&self) -> bool {
        self.read.iter().flat_map(|(_, line)| line).any(|p| matches!(p, Piece::Gap(..)))
    }
}

/// The days back before `day`, newest first and at most [`MAX_PRIOR`]: those
/// with readings in `prior`, and those whose files couldn't be read.
fn backs(day: NaiveDate, prior: &[(NaiveDate, Vec<Sample>)], unreadable: &[NaiveDate]) -> Vec<Back> {
    let read = prior
        .iter()
        .filter(|(d, _)| *d < day)
        .map(|(d, s)| (*d, readings_on(s, *d)))
        .filter(|(_, s)| !s.is_empty())
        .map(|(d, s)| Back { day: d, read: Some((s.clone(), pieces(d, &s))) });
    let failed = unreadable.iter().filter(|d| **d < day).map(|d| Back { day: *d, read: None });
    let mut out: Vec<Back> = read.chain(failed).collect();
    out.sort_by_key(|b| std::cmp::Reverse(b.day));
    out.dedup_by_key(|b| b.day);
    out.truncate(MAX_PRIOR);
    out
}

/// The Today range's data: today's readings, the days back and the pace.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct TodaySeries {
    pub day: NaiveDate,
    /// Today's readings, oldest first.
    pub readings: Vec<Sample>,
    pieces: Vec<Piece>,
    /// The latest reading: Now, or the last reading once stale.
    pub latest: Option<Sample>,
    /// The 7D daily average: the even pace reaches it at 24:00.
    pub average: Option<Decimal>,
    /// The even pace at the latest reading.
    pub pace_now: Option<Decimal>,
    /// How far the latest reading is ahead of the pace (behind: negative).
    pub vs_pace: Option<Decimal>,
    /// Up to [`MAX_PRIOR`] days back, newest first.
    prior: Vec<Back>,
    /// Where the stretch without samples after a stale latest reading ends
    /// ([`TodayRead`]); `None` while it is fresh.
    stale_until: Option<DateTime<Utc>>,
}

fn series(
    day: NaiveDate,
    samples: &[Sample],
    prior: Vec<Back>,
    average: Option<Decimal>,
    stale_until: Option<DateTime<Utc>>,
) -> TodaySeries {
    let readings = readings_on(samples, day);
    let latest = readings.last().copied();
    let pace_now = latest.zip(average).and_then(|(l, a)| pace_at(a, day_secs(l.at)));
    let vs_pace = latest.zip(pace_now).and_then(|(l, p)| l.total.checked_sub(p));
    TodaySeries {
        pieces: pieces(day, &readings),
        day,
        readings,
        latest,
        average,
        pace_now,
        vs_pace,
        prior,
        stale_until,
    }
}

/// A step line through `run` in the nested 1000-unit box: across at each
/// reading's total until the next, up or down to it (a lower reading is
/// drawn as it is).
fn step_path(run: &[Sample], scale: &Scale) -> String {
    let mut d = String::new();
    let mut held: Option<(f64, Decimal)> = None;
    for s in run {
        let x = x_at(s.at) * 10.0;
        match held {
            None => d += &format!("M{x:.1} {:.1}", scale.y(s.total) * 10.0),
            Some((_, total)) if total == s.total => {}
            Some(_) => d += &format!("H{x:.1}V{:.1}", scale.y(s.total) * 10.0),
        }
        held = Some((x, s.total));
    }
    match held {
        Some((x, _)) => d + &format!("H{x:.1}"),
        None => d,
    }
}

fn gap_path(a: &Sample, b: &Sample, scale: &Scale) -> String {
    format!(
        "M{:.1} {:.1}L{:.1} {:.1}",
        x_at(a.at) * 10.0,
        scale.y(a.total) * 10.0,
        x_at(b.at) * 10.0,
        scale.y(b.total) * 10.0
    )
}

/// A day's pieces as one path of steps and one of gaps.
fn piece_paths(pieces: &[Piece], scale: &Scale) -> (String, String) {
    let (mut steps, mut gaps) = (String::new(), String::new());
    for p in pieces {
        match p {
            Piece::Steps(run) => steps += &step_path(run, scale),
            Piece::Gap(a, b) => gaps += &gap_path(a, b, scale),
        }
    }
    (steps, gaps)
}

/// Today's curves: the days back dashed (the first shown, the rest off
/// until asked for), the even pace dashed, and the accrued steps green over
/// their fading fill, gaps dotted (the stretch since a stale latest reading
/// too).
fn today_marks(id: &str, t: &TodaySeries, prior: &[Back], scale: &Scale) -> String {
    let mut s = format!(
        "<svg class=\"rc-curves\" viewBox=\"0 0 1000 1000\" preserveAspectRatio=\"none\" width=\"100%\" height=\"100%\">\
         <defs><linearGradient id=\"{id}\" x1=\"0\" y1=\"0\" x2=\"0\" y2=\"1\">\
         <stop offset=\"0\" class=\"rc-shade-top rc-accrued\"/><stop offset=\"1\" class=\"rc-shade-end rc-accrued\"/>\
         </linearGradient></defs>"
    );
    for (k, back) in prior.iter().enumerate() {
        let Some((_, line)) = &back.read else { continue };
        let off = if k == 0 { "" } else { " rc-off" };
        let n = k + 1;
        let (steps, gaps) = piece_paths(line, scale);
        for (d, gap) in [(steps, ""), (gaps, " rc-gap")] {
            if !d.is_empty() {
                s += &format!(
                    "<path class=\"rc-prior p{n}{gap}{off}\" data-prior-n=\"{n}\" d=\"{d}\" vector-effect=\"non-scaling-stroke\"/>"
                );
            }
        }
    }
    if let Some(avg) = t.average {
        s += &format!(
            "<path class=\"rc-pace\" d=\"M0 {:.1}L1000 {:.1}\" vector-effect=\"non-scaling-stroke\"/>",
            scale.zero() * 10.0,
            scale.y(avg) * 10.0
        );
    }
    let zero = scale.zero() * 10.0;
    for p in &t.pieces {
        if let Piece::Steps(run) = p {
            if let (Some(a), true) = (run.first(), run.len() > 1) {
                s += &format!(
                    "<path class=\"rc-fill\" fill=\"url(#{id})\" d=\"{}V{zero:.1}H{:.1}Z\"/>",
                    step_path(run, scale),
                    x_at(a.at) * 10.0
                );
            }
        }
    }
    let (steps, mut gaps) = piece_paths(&t.pieces, scale);
    if let (Some(l), Some(end)) = (t.latest, t.stale_until) {
        let y = scale.y(l.total) * 10.0;
        gaps += &format!("M{:.1} {y:.1}L{:.1} {y:.1}", x_at(l.at) * 10.0, x_on(t.day, end) * 10.0);
    }
    if !gaps.is_empty() {
        s += &format!("<path class=\"rc-gap\" d=\"{gaps}\" vector-effect=\"non-scaling-stroke\"/>");
    }
    if !steps.is_empty() {
        s += &format!("<path class=\"rc-line rc-accrued\" d=\"{steps}\" vector-effect=\"non-scaling-stroke\"/>");
    }
    s + "</svg>"
}

/// The readout's line for each day back at `secs` into the day: what its
/// line shows there, "no samples" where it shows none.
fn prior_notes(prior: &[Back], secs: i64) -> Vec<String> {
    prior
        .iter()
        .map(|b| {
            let name = b.day.format("%a, %b %-d");
            match &b.read {
                None => format!("{name} · couldn't read"),
                Some((_, line)) => match drawn_at(line, secs) {
                    Some(v) => format!("{name} · {}", dollars(v)),
                    None => format!("{name} · no samples"),
                },
            }
        })
        .collect()
}

/// A scrub point in the middle of a stretch without readings, from `a` to
/// `b` (named `b_name`).
fn gap_point(t: &TodaySeries, scale: &Scale, a: Sample, b: Sample, b_name: &str, note: &str) -> Point {
    let mid = a.at + (b.at - a.at) / 2;
    Point {
        x: (x_at(a.at) + x_on(t.day, b.at)) / 2.0,
        y: (scale.y(a.total) + scale.y(b.total)) / 2.0,
        name: format!("{} – {b_name} UTC", hhmm(a.at)),
        value: "No samples".into(),
        note: note.into(),
        prior: prior_notes(&t.prior, day_secs(mid)),
        kind: "gap",
    }
}

/// Today's scrub points (and each one's even pace, for the table): the
/// readings the readout reads, a point in the middle of each gap saying no
/// samples, and the latest reading as Now; once stale, as the last reading,
/// followed by the stretch without samples since.
fn today_points(t: &TodaySeries, scale: &Scale) -> Vec<(Point, String)> {
    let midnight = Sample { at: day_start(t.day), total: Decimal::ZERO };
    let pace = |at: DateTime<Utc>| t.average.and_then(|a| pace_at(a, day_secs(at)));
    let n = t.readings.len();
    let mut out = Vec::new();
    for (i, r) in t.readings.iter().enumerate() {
        let before = if i == 0 { midnight } else { t.readings[i - 1] };
        let gap_before = r.at - before.at > GAP_AFTER;
        if gap_before {
            let note = "No readings: the bot was off or Polymarket didn't answer";
            out.push((gap_point(t, scale, before, *r, &hhmm(r.at), note), String::new()));
        }
        let next = t.readings.get(i + 1);
        let gap_after = next.is_some_and(|nx| nx.at - r.at > GAP_AFTER);
        let slot_end = next.is_none_or(|nx| day_secs(nx.at) / SLOT_SECS != day_secs(r.at) / SLOT_SECS);
        if !(gap_before || gap_after || slot_end) {
            continue;
        }
        let pace_text = pace(r.at).map(dollars).unwrap_or_default();
        let even = if pace_text.is_empty() { String::new() } else { format!(" · even pace {pace_text}") };
        let (name, note, kind) = match (i + 1 == n, t.stale_until.is_some()) {
            (true, false) => {
                (format!("Today so far · {} UTC", hhmm(r.at)), format!("Provisional, not paid yet{even}"), "now")
            }
            (true, true) => {
                (format!("Last reading · {} UTC", hhmm(r.at)), format!("Accrued, not paid yet{even}"), "last")
            }
            (false, _) => (format!("{} UTC", hhmm(r.at)), format!("Accrued{even}"), "accrued"),
        };
        out.push((
            Point {
                x: x_at(r.at),
                y: scale.y(r.total),
                name,
                value: dollars(r.total),
                note,
                prior: prior_notes(&t.prior, day_secs(r.at)),
                kind,
            },
            pace_text,
        ));
    }
    if let (Some(l), Some(end)) = (t.latest, t.stale_until) {
        let note = format!("No readings since {}: the bot is off or Polymarket isn't answering", hhmm(l.at));
        let to = Sample { at: end, total: l.total };
        out.push((gap_point(t, scale, l, to, &clock(t.day, end), &note), String::new()));
    }
    out
}

/// A label placed with the others in its plot: what it says, where, its
/// baseline offsets above and below its point, and its class.
struct Free<'a> {
    tag: Tag<'a>,
    above: f64,
    below: f64,
    class: &'static str,
}

/// Where `labels` go at the size `f`, the first having priority: each above
/// its point or below it, inside the plot box and clear of the others at
/// every width and height of `f`. The placing that shows the most labels
/// wins, then the first's preference; a later label with no room is left
/// out, the first never is.
fn place_free(f: &Fit, labels: &[Free]) -> Vec<Option<Spot>> {
    let options = |l: &Free| -> Vec<Spot> {
        let anchor = anchor_within(l.tag.x, text_width(l.tag.text), f.widths[0]);
        let above = f.heights.iter().all(|h| l.tag.y / 100.0 * h + l.above - LABEL_ASCENT >= -LABEL_ROOM);
        let below = f.heights.iter().all(|h| l.tag.y / 100.0 * h + l.below + LABEL_DESCENT <= *h);
        let mut spots: Vec<Spot> = [(above, l.above), (below, l.below)]
            .into_iter()
            .filter(|(fits, _)| *fits)
            .map(|(_, dy)| Spot { anchor, dy })
            .collect();
        if spots.is_empty() {
            spots.push(Spot { anchor, dy: l.above });
        }
        spots
    };
    let clear = |a: (&Free, Spot), b: (&Free, Spot)| {
        let widths = [f.widths[0], (f.widths[0] + f.widths[1]) / 2.0, f.widths[1]];
        widths.iter().all(|w| {
            f.heights
                .iter()
                .all(|h| !rects_meet(label_rect(&a.0.tag, a.1, 0.0, *w, *h), label_rect(&b.0.tag, b.1, 0.0, *w, *h)))
        })
    };
    // Every placing, best first: each label's options in order, then none
    // (not for the first).
    let mut placings: Vec<Vec<Option<Spot>>> = vec![Vec::new()];
    for (i, l) in labels.iter().enumerate() {
        let mut choices: Vec<Option<Spot>> = options(l).into_iter().map(Some).collect();
        if i > 0 {
            choices.push(None);
        }
        placings = placings
            .into_iter()
            .flat_map(|p| choices.iter().map(move |c| p.iter().copied().chain([*c]).collect()))
            .collect();
    }
    placings.sort_by_key(|p| std::cmp::Reverse(p.iter().flatten().count()));
    let fine = |p: &Vec<Option<Spot>>| {
        let shown: Vec<(&Free, Spot)> = labels.iter().zip(p).filter_map(|(l, s)| s.map(|s| (l, s))).collect();
        shown.iter().enumerate().all(|(i, a)| shown[i + 1..].iter().all(|b| clear(*a, *b)))
    };
    let first_alone = || labels.iter().enumerate().map(|(i, l)| (i == 0).then(|| options(l)[0])).collect();
    placings.into_iter().find(fine).unwrap_or_else(first_alone)
}

/// `labels` at both sizes ([`place_free`]), one string each: one label when
/// both sizes place it alike, else one per size, shown by its class.
fn placed_free_labels(frame: &Frame, labels: &[Free]) -> Vec<String> {
    let [narrow, wide] = fits(frame);
    let (ns, ws) = (place_free(&narrow, labels), place_free(&wide, labels));
    labels
        .iter()
        .zip(ns)
        .zip(ws)
        .map(|((l, a), b)| {
            let one = |s: Spot, fit: &str| {
                value_label(l.tag.x, l.tag.y, l.tag.text, &format!("{}{fit}", l.class), s.dy, s.anchor)
            };
            match (a, b) {
                (Some(a), Some(b)) if a == b => one(a, ""),
                (a, b) => {
                    a.map(|a| one(a, &format!(" {}", narrow.fit))).unwrap_or_default()
                        + &b.map(|b| one(b, &format!(" {}", wide.fit))).unwrap_or_default()
                }
            }
        })
        .collect()
}

/// The Today plot: the accrued steps to Now, the even pace, the days back
/// (Rewards page) and the rest of the day hatched. Now's marks (its label,
/// line, ring and point) are grouped `data-rc-today-now`, for app.js to hide
/// while the page's day is ahead of the plot's.
fn today_plot(t: &TodaySeries, surface: Surface) -> (Plot, Vec<(Point, String)>) {
    let mini = surface == Surface::Overview;
    let drawn_prior: &[Back] = if mini { &[] } else { &t.prior };
    let prior_totals = drawn_prior.iter().flat_map(|b| b.read.iter().flat_map(|(s, _)| s)).map(|s| s.total);
    let scale = Scale::new(t.readings.iter().map(|s| s.total).chain(prior_totals).chain(t.average));
    let points = today_points(t, &scale);
    let id = format!("rc-shade-{}-today", surface_key(surface));
    let gutter = scale.gutter_px(Grid::of(mini));
    let mut body = scale.grid(Grid::of(mini));
    if let Some(latest) = t.latest {
        let x = t.stale_until.map_or_else(|| x_at(latest.at), |end| x_on(t.day, end));
        if x < 100.0 {
            let hatch = format!("rc-future-{}", surface_key(surface));
            body += &format!(
                "<defs><pattern id=\"{hatch}\" width=\"7\" height=\"7\" patternUnits=\"userSpaceOnUse\">\
                 <path class=\"rc-hatch\" d=\"M0 7L7 0\"/></pattern></defs>\
                 <rect class=\"rc-future\" fill=\"url(#{hatch})\" x=\"{x:.3}%\" y=\"{TOP_PAD}%\" width=\"{:.3}%\" height=\"{:.3}%\"/>",
                100.0 - x,
                100.0 - TOP_PAD
            );
        }
    }
    body += &today_marks(&id, t, drawn_prior, &scale);
    if t.readings.is_empty() {
        body += "<text class=\"rc-note-text\" x=\"50%\" y=\"50%\" text-anchor=\"middle\">No readings yet today</text>";
    }
    let frame = Frame { surface, gutter, lane: false, bars: false };
    let live = points.iter().map(|(p, _)| p).find(|p| p.kind == "now" || p.kind == "last");
    let live_text = t.latest.map(|l| hhmm(l.at)).unwrap_or_default();
    let pace_text = t.average.map(dollars).unwrap_or_default();
    let mut labels = Vec::new();
    if let Some(p) = live {
        labels.push(Free {
            tag: Tag { x: p.x, y: p.y, text: &p.value },
            above: DY_NOW_ABOVE,
            below: DY_NOW_BELOW,
            class: " rc-mint",
        });
    }
    if let Some(avg) = t.average {
        labels.push(Free {
            tag: Tag { x: 100.0, y: scale.y(avg), text: &pace_text },
            above: DY_ABOVE,
            below: DY_BELOW,
            class: " rc-ref",
        });
    }
    let mut placed = placed_free_labels(&frame, &labels).into_iter();
    if let Some(p) = live {
        let mut marks = placed.next().unwrap_or_default();
        if p.kind == "now" {
            marks += &format!(
                "<line class=\"rc-now-line\" x1=\"{x:.3}%\" x2=\"{x:.3}%\" y1=\"{TOP_PAD}%\" y2=\"100%\"/>\
                 <circle class=\"rc-ring\" cx=\"{x:.3}%\" cy=\"{y:.3}%\" r=\"10\"/>",
                x = p.x,
                y = p.y
            );
        }
        body += &format!("<g data-rc-today-now>{marks}</g>");
    }
    body += &placed.collect::<String>();
    // The latest reading and, once stale, the stretch since (the last point).
    let hides =
        |i: usize, p: &Point| matches!(p.kind, "now" | "last") || (t.stale_until.is_some() && i + 1 == points.len());
    for (i, (p, _)) in points.iter().enumerate() {
        let r = if matches!(p.kind, "now" | "last") { 6.0 } else { 0.0 };
        let circle = p.circle(r, if r > 0.0 { "rc-now" } else { "" });
        body += &if hides(i, p) { format!("<g data-rc-today-now>{circle}</g>") } else { circle };
    }
    let x = |i: usize| i as f64 / 24.0 * 100.0;
    let row = TickRow { frame, n: 25, x: &x, most: [8, 8], even: true };
    body += &row.marks(&|i, _| format!("{i:02}:00"));
    let day = t.day.format("%b %-d").to_string();
    // Nothing to read by key before the first reading: the plot is a picture.
    let mut aria_label = if points.is_empty() {
        format!("Accrued today in UTC, {day}: no readings yet today.")
    } else {
        keyboard_hint("Accrued today", &day)
    };
    // While app.js hides the latest reading: what is left, a picture when nothing is.
    let label_without_now = live.map(|_| {
        if points.iter().enumerate().all(|(i, (p, _))| hides(i, p)) {
            format!("Accrued today in UTC, {day}.")
        } else {
            aria_label.clone()
        }
    });
    match live.map(|p| p.kind) {
        Some("now") => aria_label += " The last point, Now, is the latest reading: provisional, not paid yet.",
        Some(_) => aria_label += &format!(" No readings since {live_text} UTC: the last point is the stretch since."),
        None => {}
    }
    let plot = Plot {
        svg: svg("rc-svg", "", &body),
        lane: None,
        bars: false,
        label_without_now,
        aria_label,
        points: points.len(),
        valuetext: points.last().map(|(p, _)| p.text()).unwrap_or_default(),
        gutter: gutter_style(gutter),
    };
    (plot, points)
}

/// The Today range: accrued so far against the even pace of the 7D daily
/// average (`week`, when anything has been paid), or what couldn't be read.
fn today_view(read: &TodayRead, day: NaiveDate, surface: Surface, week: Option<&Span>) -> View {
    let mini = surface == Surface::Overview;
    let fig = Figures { mini };
    let Readings::Read(samples) = &read.input.readings else {
        return View {
            key: "today",
            kicker: format!("Today · {} · UTC", day.format("%b %-d")),
            total: "—".into(),
            chip: None,
            total_note: String::new(),
            stats: Vec::new(),
            plots: Vec::new(),
            per_label: "",
            modes: false,
            hero: true,
            error: Some("Couldn't read today's samples.".into()),
            heading: "Today so far",
            legend: Legend::default(),
            table: Table::default(),
        };
    };
    let prior = backs(day, &read.input.prior, &read.unreadable);
    let t = series(day, samples, prior, week.and_then(|w| w.average), read.stale_until(day));
    let (plot, points) = today_plot(&t, surface);
    let chip = t.vs_pace.filter(|v| !v.is_zero()).map(|v| {
        let up = v > Decimal::ZERO;
        Chip { text: format!("{}{}", if up { "+" } else { "−" }, fig.of(v.abs())), up }
    });
    let yesterday = match week {
        Some(w) => fig.of(w.days.last().and_then(|d| d.amount).unwrap_or_default()),
        None => "—".into(),
    };
    let stats = if mini {
        vec![
            stat("Pace so far", fig.opt(t.pace_now)),
            stat("7D daily avg.", fig.opt(t.average)),
            stat("Yesterday", yesterday),
        ]
    } else {
        vec![stat("Even pace so far", fig.opt(t.pace_now)), stat("7D daily average", fig.opt(t.average))]
    };
    let drawn = if mini { &[][..] } else { &t.prior[..] };
    View {
        key: "today",
        kicker: match (t.latest, t.stale_until) {
            (Some(l), None) => format!("Accrued · {} UTC", hhmm(l.at)),
            (Some(l), Some(_)) => format!("Last reading · {} UTC", hhmm(l.at)),
            (None, _) => format!("Today · {} · UTC", day.format("%b %-d")),
        },
        total: t.latest.map_or("—".into(), |l| fig.of(l.total)),
        total_note: match (t.vs_pace, t.latest) {
            (Some(v), _) if v.is_zero() => "on pace".into(),
            (Some(v), _) if v > Decimal::ZERO => "ahead of pace".into(),
            (Some(_), _) => "behind pace".into(),
            (None, Some(_)) => "so far today".into(),
            (None, None) => "No readings yet today".into(),
        },
        chip,
        stats,
        plots: vec![ModePlot { mode: "today", title: "Today so far", plot }],
        per_label: "",
        modes: false,
        hero: true,
        error: None,
        heading: "Today so far",
        legend: Legend {
            main: "Accrued so far".into(),
            prior: drawn.iter().map(|b| span_label(b.day, b.day)).collect(),
            prior_control: "Days back",
            prior_unit: "day",
            accrued: true,
            pace: t.average.is_some(),
            gaps: t.stale_until.is_some() || t.pieces.iter().any(|p| matches!(p, Piece::Gap(..))),
            gap_priors: drawn
                .iter()
                .enumerate()
                .filter(|(_, b)| b.has_gap())
                .map(|(k, _)| (k + 1).to_string())
                .collect::<Vec<_>>()
                .join(" "),
            unreadable: drawn.iter().enumerate().filter(|(_, b)| b.read.is_none()).map(|(k, _)| k + 1).collect(),
            latest: t.latest.is_some() && t.stale_until.is_none(),
            last_reading: t.stale_until.and(t.latest).map(|l| hhmm(l.at)),
            ..Legend::default()
        },
        table: Table {
            first: "Time (UTC)",
            value_head: "Accrued",
            extra: t.average.map(|_| "Even pace"),
            rows: points
                .into_iter()
                .rev()
                .map(|(p, pace)| TableRow { name: p.name, value: p.value, extra: pace })
                .collect(),
        },
    }
}

/// A paid range before any payout: what it will show, once there is one.
fn no_payouts_view(key: &'static str) -> View {
    View {
        key,
        kicker: String::new(),
        total: String::new(),
        chip: None,
        total_note: String::new(),
        stats: Vec::new(),
        plots: Vec::new(),
        per_label: "",
        modes: false,
        hero: false,
        error: Some(NO_PAYOUTS.into()),
        heading: "Daily payouts",
        legend: Legend::default(),
        table: Table::default(),
    }
}

fn surface_key(surface: Surface) -> &'static str {
    match surface {
        Surface::Rewards => "rewards",
        Surface::Overview => "overview",
    }
}

fn stat(label: impl Into<String>, value: String) -> Stat {
    Stat { label: label.into(), value }
}

/// Newest first, days with data only.
fn day_rows(days: &[Day], extra: impl Fn(usize) -> String) -> Vec<TableRow> {
    days.iter()
        .enumerate()
        .rev()
        .filter_map(|(i, d)| d.amount.map(|v| TableRow { name: day_name(d.date), value: dollars(v), extra: extra(i) }))
        .collect()
}

/// "+151.9%" or "−12.5%" against the prior period.
fn chip(change: Decimal) -> Chip {
    let pct = change.round_dp_with_strategy(1, rust_decimal::RoundingStrategy::MidpointAwayFromZero);
    let up = pct >= Decimal::ZERO;
    let abs = format!("{:.1}", pct.abs());
    Chip { text: if up { format!("+{abs}%") } else { format!("−{abs}%") }, up }
}

/// How a view states a figure: in full on the Rewards page, and in the
/// Overview's short form ("$1.2k") on the card; "—" when too large to add up.
struct Figures {
    mini: bool,
}

impl Figures {
    fn of(&self, v: Decimal) -> String {
        if self.mini {
            super::dashboard::usd(v)
        } else {
            dollars(v)
        }
    }

    fn opt(&self, v: Option<Decimal>) -> String {
        v.map_or("—".into(), |v| self.of(v))
    }

    fn best(&self, label: &str, best: Option<Paid>) -> Stat {
        match best {
            Some(b) => stat(format!("{label} · {}", b.date.format("%b %-d")), self.of(b.amount)),
            None => stat(label, "—".into()),
        }
    }
}

/// A line view (7D or 30D) with its stats, plots, legend and table. `other`
/// is the other line view, for the Overview's stats.
fn line_view(s: &Span, key: &'static str, surface: Surface, now: Option<(NaiveDate, Decimal)>, other: &Span) -> View {
    let mini = surface == Surface::Overview;
    let fig = Figures { mini };
    let len = s.days.len();
    let range = span_label(s.days[0].date, s.days[len - 1].date);
    let week = len <= 7;
    let yesterday = fig.of(s.days[len - 1].amount.unwrap_or_default());
    let stats = match (mini, week) {
        (true, true) => vec![
            stat("Yesterday", yesterday),
            stat("Daily avg.", fig.opt(s.average)),
            stat("Last 30 days", fig.opt(other.total)),
        ],
        (true, false) => vec![
            stat("Yesterday", yesterday),
            stat("Daily avg.", fig.opt(s.average)),
            stat("Last 7 days", fig.opt(other.total)),
        ],
        (false, _) => vec![stat("Daily average", fig.opt(s.average)), fig.best("Best day", s.best)],
    };
    let chip = s.change.map(chip);
    let mut plots = vec![
        ModePlot { mode: "per", title: "Daily payouts", plot: line_plot(s, key, surface, Mode::Per, now) },
        ModePlot { mode: "total", title: "Running total", plot: line_plot(s, key, surface, Mode::Running, now) },
    ];
    if !week {
        plots.push(ModePlot { mode: "bars", title: "Daily payouts", plot: bars_plot(s, surface) });
    }
    View {
        key,
        kicker: format!("Paid · {range} · UTC"),
        total: fig.opt(s.total),
        total_note: match (chip.is_some(), week) {
            (true, true) => "vs prior 7d".into(),
            (true, false) => "vs prior 30d".into(),
            (false, _) => format!("in {len} days"),
        },
        chip,
        stats,
        plots,
        per_label: "Per day",
        modes: true,
        hero: true,
        error: None,
        heading: "",
        legend: Legend {
            main: range,
            prior: if mini {
                Vec::new()
            } else {
                s.prior.iter().map(|w| span_label(w[0].date, w[len - 1].date)).collect()
            },
            prior_control: if week { "Weeks back" } else { "Months back" },
            prior_unit: if week { "week" } else { "30-day period" },
            now: now.is_some(),
            bars_main: (!week).then(|| span_label(s.days[0].date, s.days[len.saturating_sub(8)].date)),
            ..Legend::default()
        },
        table: Table {
            first: "Earned (UTC)",
            value_head: "Paid",
            extra: Some(if week { "Prior week" } else { "Prior 30 days" }),
            rows: day_rows(&s.days, |i| s.prior.first().and_then(|w| w[i].amount).map_or("—".into(), dollars)),
        },
    }
}

/// The paid ranges alone (7D, 30D, All): [`chart_with_readings`] without Today.
#[cfg(test)]
pub(super) fn chart(payouts: &[DailyPayout], last: NaiveDate, surface: Surface, now: Option<Decimal>) -> Chart {
    chart_with_readings(payouts, last, surface, now, None)
}

/// The chart for `payouts` up to `last` (yesterday). `now`, today so far, is
/// drawn on the 7D and 30D lines in its own lane, apart from every paid total;
/// `today`'s readings, when given, make the Today range, first on the switch
/// (before any payout too).
pub(super) fn chart_with_readings(
    payouts: &[DailyPayout],
    last: NaiveDate,
    surface: Surface,
    now: Option<Decimal>,
    today: Option<&TodayRead>,
) -> Chart {
    let paid = paid_key(payouts, last);
    let day = last.succ_opt().unwrap_or(last);
    let samples = today.map_or_else(|| "-".to_string(), |t| t.key(day));
    let h = History::new(payouts, last);
    let mini = surface == Surface::Overview;
    let Some(all) = all_time(&h) else {
        // Nothing paid: no lane for today's figure, so it isn't in the key.
        let views = today.map_or_else(Vec::new, |t| {
            [today_view(t, day, surface, None)].into_iter().chain(["7", "30", "all"].map(no_payouts_view)).collect()
        });
        return Chart {
            surface: surface_key(surface),
            mini,
            empty: true,
            today: day.to_string(),
            paid: paid.clone(),
            key: format!("{last}|{paid}|-|{samples}"),
            samples,
            has_today: today.is_some(),
            views,
        };
    };
    let key = format!("{last}|{paid}|{}|{samples}", now.map_or("-".into(), |v| v.normalize().to_string()));
    let fig = Figures { mini };
    let w = week(&h);
    let m = month(&h);
    let now = now.map(|v| (day, v));
    let week_view = line_view(&w, "7", surface, now, &m);
    let month_view = line_view(&m, "30", surface, now, &w);

    let all_span = if all.first.year() == all.last.year() {
        span_label_year(all.first, all.last)
    } else {
        span_label(all.first, all.last)
    };
    let duration = match all.bucket_days {
        7 if all.days % 7 == 0 => format!("paid · {} weeks", all.periods.len()),
        _ => format!(
            "paid · {} day{}",
            super::rewards::thousands(all.days.unsigned_abs()),
            if all.days == 1 { "" } else { "s" }
        ),
    };
    let mut all_stats = vec![fig.best("Best day", all.best_day)];
    if let Some(bw) = all.best_week {
        all_stats.push(stat(format!("Best week · {}", span_label(bw.start, bw.end)), fig.opt(bw.amount)));
    }
    let weekly = all.bucket_days > 1;
    let all_view = View {
        key: "all",
        kicker: format!("All time · {all_span}"),
        total: fig.opt(all.total),
        chip: None,
        total_note: duration,
        stats: all_stats,
        plots: vec![
            ModePlot {
                mode: "per",
                title: match all.bucket_days {
                    1 => "Daily payouts",
                    7 => "Weekly payouts",
                    _ => "Payouts",
                },
                plot: all_plot(&all, surface, Mode::Per),
            },
            ModePlot { mode: "total", title: "Total paid over time", plot: all_plot(&all, surface, Mode::Running) },
        ],
        per_label: match all.bucket_days {
            1 => "Per day",
            7 => "Per week",
            _ => "Per period",
        },
        modes: true,
        hero: true,
        error: None,
        heading: "",
        legend: Legend {
            main: match all.bucket_days {
                1 => "Daily totals · UTC".into(),
                7 => format!(
                    "Weekly totals · {} – {} · UTC",
                    (all.last - Duration::days(6)).format("%a"),
                    all.last.format("%a")
                ),
                n => format!("{}-week totals · UTC", n / 7),
            },
            ..Legend::default()
        },
        table: Table {
            first: if weekly { "Period (UTC)" } else { "Earned (UTC)" },
            value_head: "Paid",
            extra: weekly.then_some("Best day"),
            rows: all
                .periods
                .iter()
                .rev()
                .map(|p| TableRow {
                    name: period_name(&all, p),
                    value: p.amount.map_or("—".into(), dollars),
                    extra: if weekly {
                        format!("{} · {}", p.top.date.format("%b %-d"), dollars(p.top.amount))
                    } else {
                        String::new()
                    },
                })
                .collect(),
        },
    };

    let today_view = today.map(|t| today_view(t, day, surface, Some(&w)));
    Chart {
        surface: surface_key(surface),
        mini,
        empty: false,
        today: day.to_string(),
        paid,
        key,
        samples,
        has_today: today_view.is_some(),
        views: today_view.into_iter().chain([week_view, month_view, all_view]).collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal_macros::dec;

    fn d(y: i32, m: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, day).unwrap()
    }

    fn payout(day: NaiveDate, amount: Decimal) -> DailyPayout {
        let paid_at = (day + Duration::days(1)).and_hms_opt(0, 0, 10).unwrap().and_utc();
        DailyPayout { earned_day: day, paid_at, amount }
    }

    /// One payout a day from `first` to `last`, each `amount`.
    fn every_day(first: NaiveDate, last: NaiveDate, amount: Decimal) -> Vec<DailyPayout> {
        first.iter_days().take_while(|day| *day <= last).map(|day| payout(day, amount)).collect()
    }

    const LAST: fn() -> NaiveDate = || d(2026, 12, 15);

    /// The view's plot for `mode` ("per", "total" or "bars").
    fn plot<'a>(v: &'a View, mode: &str) -> &'a Plot {
        &v.plots.iter().find(|p| p.mode == mode).unwrap().plot
    }

    /// The `data-<key>` of the point named `name`.
    fn point_attr(svg: &str, name: &str, key: &str) -> String {
        let (_, rest) = svg.split_once(&format!("data-name=\"{name}\"")).unwrap();
        let (_, rest) = rest.split_once(&format!("data-{key}=\"")).unwrap();
        rest.split('"').next().unwrap().to_string()
    }

    #[test]
    fn empty_history_has_no_data_and_no_all_time() {
        let h = History::new(&[], LAST());
        let w = week(&h);
        assert_eq!(w.days.len(), 7);
        assert!(w.days.iter().all(|day| day.amount.is_none()), "no data, not $0");
        assert!(w.prior.is_empty());
        assert_eq!((w.total, w.average, w.best, w.change), (Some(Decimal::ZERO), None, None, None));
        assert!(w.running.iter().all(Option::is_none));
        let m = month(&h);
        assert_eq!(m.days.len(), 30);
        assert_eq!((m.total, m.average, m.best), (Some(Decimal::ZERO), None, None));
        assert_eq!(all_time(&h), None);
        assert!(chart(&[], LAST(), Surface::Rewards, Some(dec!(5))).empty);
    }

    #[test]
    fn a_single_day() {
        let h = History::new(&[payout(LAST(), dec!(3.25))], LAST());
        let w = week(&h);
        assert_eq!(w.days.last(), Some(&Day { date: LAST(), amount: Some(dec!(3.25)) }));
        assert_eq!(w.days.iter().filter(|day| day.amount.is_some()).count(), 1);
        assert_eq!((w.total, w.average), (Some(dec!(3.25)), Some(dec!(3.25))));
        assert_eq!(w.best, Some(Paid { date: LAST(), amount: dec!(3.25) }));
        assert!(w.prior.is_empty() && w.change.is_none());
        assert_eq!(w.running, vec![None, None, None, None, None, None, Some(dec!(3.25))]);
        let a = all_time(&h).unwrap();
        assert_eq!((a.days, a.bucket_days, a.total, a.first, a.last), (1, 1, Some(dec!(3.25)), LAST(), LAST()));
        assert_eq!(a.periods.len(), 1);
        assert_eq!(a.running, vec![Some(dec!(3.25))]);
        assert_eq!(a.best_week, None, "no full week yet");
        assert_eq!(a.best_day, Some(Paid { date: LAST(), amount: dec!(3.25) }));
    }

    #[test]
    fn missing_days_after_the_first_payout_are_zero_and_before_it_no_data() {
        let first = LAST() - Duration::days(3);
        let h = History::new(&[payout(first, dec!(2)), payout(LAST(), dec!(5))], LAST());
        let amounts: Vec<Option<Decimal>> = week(&h).days.iter().map(|day| day.amount).collect();
        assert_eq!(amounts, vec![None, None, None, Some(dec!(2)), Some(dec!(0)), Some(dec!(0)), Some(dec!(5))]);
        assert_eq!(week(&h).average, Some(dec!(1.75)), "averaged over the four days with data");
    }

    #[test]
    fn days_after_the_last_day_never_enter_a_total() {
        let today = LAST() + Duration::days(1);
        let h = History::new(&[payout(LAST(), dec!(1)), payout(today, dec!(100))], LAST());
        assert_eq!(week(&h).total, Some(dec!(1)));
        assert_eq!(month(&h).total, Some(dec!(1)));
        assert_eq!(all_time(&h).unwrap().total, Some(dec!(1)));
        assert_eq!(week(&h).days.last().unwrap().date, LAST());
    }

    #[test]
    fn week_totals_best_day_and_change_against_the_prior_week() {
        let mut payouts = every_day(LAST() - Duration::days(13), LAST() - Duration::days(7), dec!(1));
        payouts.extend(every_day(LAST() - Duration::days(6), LAST(), dec!(2)));
        payouts.push(payout(LAST() - Duration::days(4), dec!(3)));
        let w = week(&History::new(&payouts, LAST()));
        assert_eq!(w.total, Some(dec!(17)));
        assert_eq!(w.best, Some(Paid { date: LAST() - Duration::days(4), amount: dec!(5) }));
        assert_eq!(w.prior.len(), 1, "only weeks with data");
        assert_eq!(w.change, Some((dec!(17) - dec!(7)) / dec!(7) * dec!(100)));
    }

    #[test]
    fn best_day_ties_go_to_the_earliest_and_a_zero_day_counts() {
        let a = LAST() - Duration::days(5);
        let b = LAST() - Duration::days(2);
        let w = week(&History::new(&[payout(a, dec!(4)), payout(b, dec!(4))], LAST()));
        assert_eq!(w.best, Some(Paid { date: a, amount: dec!(4) }));
        // Only $0 days: the best day is the first of them, at $0.00.
        let zero = week(&History::new(&[payout(a, dec!(0))], LAST()));
        assert_eq!(zero.best, Some(Paid { date: a, amount: dec!(0) }));
    }

    #[test]
    fn an_all_zero_history_has_a_zero_best_day_and_best_week() {
        let payouts = every_day(LAST() - Duration::days(99), LAST(), dec!(0));
        let a = all_time(&History::new(&payouts, LAST())).unwrap();
        assert_eq!(a.best_day, Some(Paid { date: LAST() - Duration::days(99), amount: dec!(0) }));
        let c = chart(&payouts, LAST(), Surface::Rewards, None);
        let stats: Vec<(&str, &str)> = c.views[2].stats.iter().map(|s| (s.label.as_str(), s.value.as_str())).collect();
        assert_eq!(stats, vec![("Best day · Sep 7", "$0.00"), ("Best week · Sep 9 – 15", "$0.00")]);
    }

    #[test]
    fn amounts_too_large_to_add_up_show_no_total_rather_than_panic() {
        let huge = vec![payout(LAST(), Decimal::MAX), payout(LAST() - Duration::days(1), Decimal::MAX)];
        for surface in [Surface::Rewards, Surface::Overview] {
            let c = chart(&huge, LAST(), surface, Some(Decimal::MAX));
            assert_eq!(c.views[0].total, "—", "7D");
            assert_eq!(c.views[1].total, "—", "30D");
            assert_eq!(c.views[2].total, "—", "All");
        }
        // The same day twice can't be added either.
        let twice = vec![payout(LAST(), Decimal::MAX), payout(LAST(), Decimal::MAX)];
        let _ = chart(&twice, LAST(), Surface::Rewards, None);
        // A change against a tiny prior week overflows: no chip.
        let mut payouts = every_day(LAST() - Duration::days(13), LAST() - Duration::days(7), Decimal::new(1, 28));
        payouts.extend(every_day(LAST() - Duration::days(6), LAST(), Decimal::from(10_000_000_000_i64)));
        let c = chart(&payouts, LAST(), Surface::Rewards, None);
        assert!(c.views[0].chip.is_none());
        assert_eq!(c.views[0].total, "$70,000,000,000.00");
    }

    #[test]
    fn running_totals_stop_rather_than_overflow() {
        assert_eq!(running([Some(Decimal::MAX), Some(dec!(1)), None]), vec![Some(Decimal::MAX), None, None]);
        assert_eq!(running([None, Some(dec!(1)), Some(dec!(-3))]), vec![None, Some(dec!(1)), Some(dec!(-2))]);
        assert_eq!(running(std::iter::empty()), Vec::<Option<Decimal>>::new());
        // Today on top of a running total too large to add: no Now point.
        let huge = vec![payout(LAST(), Decimal::MAX)];
        let c = chart(&huge, LAST(), Surface::Rewards, Some(dec!(1)));
        assert!(plot(&c.views[0], "total").lane.is_none());
    }

    #[test]
    fn a_receipt_dated_far_in_the_past_does_not_cost_a_point_per_day() {
        for first in [d(1, 1, 1), NaiveDate::from_ymd_opt(-200_000, 1, 1).unwrap()] {
            let payouts = vec![payout(first, dec!(2)), payout(LAST(), dec!(3))];
            let c = chart(&payouts, LAST(), Surface::Rewards, None);
            let all = &c.views[2];
            let points = plot(all, "per").points;
            assert!(points <= 600, "{first}: {points} points");
            assert_eq!(all.total, "$5.00");
            assert!(all.kicker.starts_with(&format!("All time · {}", first.format("%b %-d, %Y"))), "{}", all.kicker);
            assert!(all.kicker.ends_with("Dec 15, 2026"), "{}", all.kicker);
            // Each receipt is in one point, and the points add up to the total.
            let values: Vec<&str> = all.table.rows.iter().map(|r| r.value.as_str()).filter(|v| *v != "$0.00").collect();
            assert_eq!(values, vec!["$3.00", "$2.00"], "{first}");
            let a = all_time(&History::new(&payouts, LAST())).unwrap();
            assert_eq!(a.running.last(), Some(&Some(dec!(5))));
        }
    }

    /// The `y` of the `circle` whose readout is named `name`, and of the $0 gridline.
    fn point_and_zero_y(svg: &str, name: &str) -> (f64, f64) {
        let attr = |from: &str, key: &str| -> f64 {
            let (_, rest) = from.split_once(&format!("{key}=\"")).unwrap();
            rest.split(['"', '%']).next().unwrap().parse().unwrap()
        };
        let (before, _) = svg.split_once(&format!("data-name=\"{name}\"")).unwrap();
        let point = &before[before.rfind("<circle").unwrap()..];
        let zero = &svg[svg.find("class=\"rc-base\"").unwrap()..];
        (attr(point, "data-y"), attr(zero, "y1"))
    }

    #[test]
    fn a_negative_amount_is_drawn_below_zero_as_its_readout_says() {
        let payouts = vec![payout(LAST() - Duration::days(1), dec!(5)), payout(LAST(), dec!(-1))];
        let c = chart(&payouts, LAST(), Surface::Rewards, None);
        let per = &plot(&c.views[0], "per").svg;
        let (y, zero) = point_and_zero_y(per, "Tue, Dec 15");
        assert!(y > zero + 1.0, "-$1.00 sits below the $0 line: {y} vs {zero}");
        let (y5, _) = point_and_zero_y(per, "Mon, Dec 14");
        assert!(y5 < zero, "$5 sits above it");
        assert!(per.contains("data-value=\"-$1.00\""));
        let (bar, zero) = point_and_zero_y(&plot(&c.views[1], "bars").svg, "Tue, Dec 15");
        assert!(bar > zero + 1.0, "30D bars: {bar} vs {zero}");
        // The running total dips with it: $5 then $4.
        let total = &plot(&c.views[0], "total").svg;
        assert_eq!(point_attr(total, "Tue, Dec 15", "value"), "$4.00");
    }

    #[test]
    fn no_change_when_the_prior_week_is_partly_without_data_or_paid_nothing() {
        let partial = every_day(LAST() - Duration::days(9), LAST(), dec!(1));
        assert_eq!(week(&History::new(&partial, LAST())).change, None);
        let mut nothing = every_day(LAST() - Duration::days(6), LAST(), dec!(1));
        nothing.push(payout(LAST() - Duration::days(13), dec!(0)));
        let w = week(&History::new(&nothing, LAST()));
        assert_eq!(w.prior.len(), 1);
        assert_eq!(w.change, None, "no percentage against $0");
    }

    #[test]
    fn prior_weeks_align_by_day_and_stop_at_four() {
        let payouts = every_day(LAST() - Duration::days(69), LAST(), dec!(1));
        let w = week(&History::new(&payouts, LAST()));
        assert_eq!(w.prior.len(), MAX_PRIOR);
        for (k, prior) in w.prior.iter().enumerate() {
            let back = Duration::days(7 * (k as i64 + 1));
            let dates: Vec<NaiveDate> = prior.iter().map(|day| day.date).collect();
            let expected: Vec<NaiveDate> = w.days.iter().map(|day| day.date - back).collect();
            assert_eq!(dates, expected, "week {k} lines up with the current week");
        }
        // Two and a half prior weeks of data: the third is partial, the fourth absent.
        let short = every_day(LAST() - Duration::days(24), LAST(), dec!(1));
        let w = week(&History::new(&short, LAST()));
        assert_eq!(w.prior.len(), 3);
        let third: Vec<bool> = w.prior[2].iter().map(|day| day.amount.is_some()).collect();
        assert_eq!(third, vec![false, false, false, true, true, true, true]);
    }

    #[test]
    fn prior_months_align_by_day_of_the_window_with_partial_coverage() {
        // 100 days: two full prior 30-day periods and 10 days of a third.
        let payouts = every_day(LAST() - Duration::days(99), LAST(), dec!(1));
        let m = month(&History::new(&payouts, LAST()));
        assert_eq!(m.days.first().unwrap().date, LAST() - Duration::days(29));
        assert_eq!(m.prior.len(), 3, "only as far back as there is data");
        for (k, prior) in m.prior.iter().enumerate() {
            let back = Duration::days(30 * (k as i64 + 1));
            assert_eq!(prior.len(), 30);
            assert!(prior.iter().zip(&m.days).all(|(p, c)| p.date == c.date - back), "period {k}: day 1 with day 1");
        }
        let covered: Vec<usize> = m.prior.iter().map(|w| w.iter().filter(|d| d.amount.is_some()).count()).collect();
        assert_eq!(covered, vec![30, 30, 10], "the oldest only from the first payout on");
        let partial = every_day(LAST() - Duration::days(44), LAST(), dec!(1));
        let m = month(&History::new(&partial, LAST()));
        assert_eq!(m.prior.len(), 1);
        assert_eq!(m.prior[0].iter().filter(|d| d.amount.is_some()).count(), 15);
        assert_eq!(m.change, None, "the prior 30 days aren't fully covered");
        assert_eq!(m.prior_running[0][14], None);
        assert_eq!(m.prior_running[0][15], Some(dec!(1)), "a partial period runs from its first day with data");
        assert_eq!(m.prior_running[0][29], Some(dec!(15)));
    }

    #[test]
    fn the_30_day_change_needs_a_fully_covered_prior_period_that_paid() {
        let mut payouts = every_day(LAST() - Duration::days(59), LAST() - Duration::days(30), dec!(1));
        payouts.extend(every_day(LAST() - Duration::days(29), LAST(), dec!(2)));
        let m = month(&History::new(&payouts, LAST()));
        assert_eq!(m.change, Some(dec!(100)));
        let c = chart(&payouts, LAST(), Surface::Rewards, None);
        assert_eq!(c.views[1].chip.as_ref().map(|c| c.text.as_str()), Some("+100.0%"));
        assert_eq!(c.views[1].total_note, "vs prior 30d");
        let zero = every_day(LAST() - Duration::days(59), LAST() - Duration::days(30), dec!(0));
        let m = month(&History::new(&[zero, every_day(LAST() - Duration::days(29), LAST(), dec!(2))].concat(), LAST()));
        assert_eq!(m.change, None, "no percentage against $0");
    }

    #[test]
    fn running_totals_rise_from_zero_and_end_on_the_range_total() {
        let payouts: Vec<DailyPayout> =
            (0..7).map(|i| payout(LAST() - Duration::days(6 - i), Decimal::from(i + 1))).collect();
        let h = History::new(&payouts, LAST());
        let w = week(&h);
        let expected: Vec<Option<Decimal>> =
            [1, 3, 6, 10, 15, 21, 28].iter().map(|v| Some(Decimal::from(*v))).collect();
        assert_eq!(w.running, expected);
        assert_eq!(w.running.last().copied().flatten(), w.total);
        let m = month(&h);
        assert_eq!(m.running.last().copied().flatten(), m.total);
        let a = all_time(&h).unwrap();
        assert_eq!(a.running.last().copied().flatten(), a.total, "the last point is the all-time total");
        // Over weekly points too.
        let long = every_day(LAST() - Duration::days(120), LAST(), dec!(1.5));
        let a = all_time(&History::new(&long, LAST())).unwrap();
        assert_eq!(a.bucket_days, 7);
        assert_eq!(a.running.last().copied().flatten(), Some(dec!(181.5)));
        assert!(a.running.windows(2).all(|p| p[0] <= p[1]), "it only rises");
    }

    #[test]
    fn prior_periods_run_from_zero_at_their_own_day_one() {
        let mut payouts = every_day(LAST() - Duration::days(13), LAST() - Duration::days(7), dec!(2));
        payouts.extend(every_day(LAST() - Duration::days(6), LAST(), dec!(1)));
        let w = week(&History::new(&payouts, LAST()));
        let prior: Vec<Option<Decimal>> = (1..=7).map(|i| Some(Decimal::from(2 * i))).collect();
        assert_eq!(w.prior_running, vec![prior]);
        let c = chart(&payouts, LAST(), Surface::Rewards, None);
        let total = &plot(&c.views[0], "total").svg;
        assert_eq!(point_attr(total, "Thu, Dec 10", "value"), "$2.00");
        assert_eq!(point_attr(total, "Thu, Dec 10", "prior"), "Dec 2 – 8 · Dec 3 so far · $4.00");
        assert_eq!(point_attr(total, "Thu, Dec 10", "note"), "Running total · that day $1.00");
    }

    #[test]
    fn now_is_todays_figure_on_its_own_or_on_top_of_the_running_total() {
        let payouts = every_day(LAST() - Duration::days(40), LAST(), dec!(1));
        for surface in [Surface::Rewards, Surface::Overview] {
            let c = chart(&payouts, LAST(), surface, Some(dec!(2.5)));
            let today = "Today so far · Dec 16";
            for (view, per, total) in [(0, "$2.50", "$9.50"), (1, "$2.50", "$32.50")] {
                let v = &c.views[view];
                assert_eq!(point_attr(plot(v, "per").lane.as_ref().unwrap(), today, "value"), per);
                assert_eq!(point_attr(plot(v, "total").lane.as_ref().unwrap(), today, "value"), total);
                assert!(plot(v, "total").lane.as_ref().unwrap().contains("provisional"));
            }
            assert!(plot(&c.views[1], "bars").lane.is_none(), "bars stay per day, without Now");
            assert!(c.views[2].plots.iter().all(|p| p.plot.lane.is_none()), "All: today is not paid");
            assert_eq!(c.views[0].total, "$7.00", "Now never enters the paid total");
            assert_eq!(c.today, "2026-12-16");
        }
        let without = chart(&payouts, LAST(), Surface::Rewards, None);
        assert!(without.views.iter().flat_map(|v| &v.plots).all(|p| p.plot.lane.is_none()));
    }

    #[test]
    fn month_is_thirty_days_ending_on_the_last_day() {
        let payouts = every_day(LAST() - Duration::days(40), LAST(), dec!(0.5));
        let m = month(&History::new(&payouts, LAST()));
        assert_eq!(m.days.len(), 30);
        assert_eq!(m.days.first().unwrap().date, LAST() - Duration::days(29));
        assert_eq!(m.days.last().unwrap().date, LAST());
        assert_eq!((m.total, m.average), (Some(dec!(15)), Some(dec!(0.5))));
    }

    #[test]
    fn all_time_is_daily_up_to_ninety_days() {
        let payouts = every_day(LAST() - Duration::days(89), LAST(), dec!(1));
        let a = all_time(&History::new(&payouts, LAST())).unwrap();
        assert_eq!(a.bucket_days, 1);
        assert_eq!((a.days, a.periods.len(), a.total), (90, 90, Some(dec!(90))));
        assert!(a.periods.iter().all(|p| p.start == p.end));
        assert_eq!(a.best_week.map(|w| w.amount), Some(Some(dec!(7))));
    }

    #[test]
    fn all_time_past_ninety_days_is_weekly_ending_on_the_last_day() {
        // 100 days: a 2-day first bucket, then 14 full weeks.
        let first = LAST() - Duration::days(99);
        let mut payouts = every_day(first, LAST(), dec!(1));
        payouts.push(payout(LAST() - Duration::days(50), dec!(10)));
        let h = History::new(&payouts, LAST());
        let a = all_time(&h).unwrap();
        assert_eq!(a.bucket_days, 7);
        assert_eq!((a.days, a.periods.len()), (100, 15));
        assert_eq!((a.periods[0].start, a.periods[0].end), (first, first + Duration::days(1)));
        assert_eq!(a.periods[0].amount, Some(dec!(2)));
        let latest = a.periods.last().unwrap();
        assert_eq!((latest.start, latest.end), (LAST() - Duration::days(6), LAST()));
        assert_eq!(latest.amount, week(&h).total, "the last point is the 7D total");
        assert_eq!(a.total, Some(dec!(110)));
        assert_eq!(a.periods.iter().filter_map(|p| p.amount).sum::<Decimal>(), dec!(110));
        assert_eq!(a.best_day, Some(Paid { date: LAST() - Duration::days(50), amount: dec!(11) }));
        let bw = a.best_week.unwrap();
        assert_eq!(bw.amount, Some(dec!(17)));
        assert!(bw.start <= LAST() - Duration::days(50) && LAST() - Duration::days(50) <= bw.end);
        assert_eq!(bw.top, Paid { date: LAST() - Duration::days(50), amount: dec!(11) });
    }

    #[test]
    fn a_short_first_bucket_is_never_the_best_week() {
        // 92 days: the first bucket has one day, which paid the most.
        let first = LAST() - Duration::days(91);
        let mut payouts = every_day(first, LAST(), dec!(1));
        payouts.push(payout(first, dec!(50)));
        let a = all_time(&History::new(&payouts, LAST())).unwrap();
        assert_eq!(a.bucket_days, 7);
        assert_eq!(a.periods[0].amount, Some(dec!(51)));
        assert_eq!(a.best_week.map(|w| w.amount), Some(Some(dec!(7))));
    }

    #[test]
    fn dollars_round_to_cents_with_separators_and_never_hide_dust() {
        assert_eq!(dollars(dec!(6221.705)), "$6,221.71");
        assert_eq!(dollars(dec!(1.235)), "$1.24", "half away from zero");
        assert_eq!(dollars(dec!(0)), "$0.00");
        assert_eq!(dollars(dec!(0.004)), "<$0.01");
        assert_eq!(dollars(dec!(-2.5)), "-$2.50");
    }

    #[test]
    fn gridlines_step_in_round_amounts() {
        assert_eq!(grid_step(dec!(64.01)), dec!(20), "$0 – $80, as drawn in the design");
        assert_eq!(grid_step(dec!(358.41)), dec!(100));
        assert_eq!(grid_step(dec!(9)), dec!(2.5));
        assert_eq!(grid_step(dec!(0.3)), dec!(0.1));
        assert_eq!(grid_step(dec!(0)), dec!(1), "an all-zero range still has a scale");
        assert_eq!(axis_label(dec!(20)), "$20");
        assert_eq!(axis_label(dec!(2.5)), "$2.50");
        assert_eq!(axis_label(dec!(1000)), "$1,000");
    }

    #[test]
    fn readout_text_is_escaped() {
        let h = History::new(&[payout(LAST(), dec!(0.001))], LAST());
        let p = line_plot(&week(&h), "7", Surface::Rewards, Mode::Per, None);
        assert!(p.svg.contains("data-value=\"&lt;$0.01\""), "{}", p.svg);
        assert!(!p.svg.contains("\"<$0.01"));
    }

    #[test]
    fn each_range_has_its_modes() {
        let payouts = every_day(LAST() - Duration::days(120), LAST(), dec!(1));
        let c = chart(&payouts, LAST(), Surface::Rewards, Some(dec!(5)));
        let modes = |v: &View| v.plots.iter().map(|p| (p.mode, p.title)).collect::<Vec<_>>();
        assert_eq!(modes(&c.views[0]), vec![("per", "Daily payouts"), ("total", "Running total")]);
        assert_eq!(
            modes(&c.views[1]),
            vec![("per", "Daily payouts"), ("total", "Running total"), ("bars", "Daily payouts")]
        );
        assert_eq!(modes(&c.views[2]), vec![("per", "Weekly payouts"), ("total", "Total paid over time")]);
        assert_eq!((c.views[0].per_label, c.views[2].per_label), ("Per day", "Per week"));
    }

    #[test]
    fn the_overview_has_no_prior_lines_and_its_own_stats() {
        let payouts = every_day(LAST() - Duration::days(40), LAST(), dec!(1));
        let c = chart(&payouts, LAST(), Surface::Overview, Some(dec!(5)));
        assert!(c.mini && !c.empty);
        let keys: Vec<&str> = c.views.iter().map(|v| v.key).collect();
        assert_eq!(keys, vec!["7", "30", "all"]);
        let w = &c.views[0];
        assert!(plot(w, "per").lane.is_some(), "today so far on the card too");
        assert!(!plot(w, "per").svg.contains("rc-prior"));
        let labels: Vec<&str> = w.stats.iter().map(|s| s.label.as_str()).collect();
        assert_eq!(labels, vec!["Yesterday", "Daily avg.", "Last 30 days"]);
        assert_eq!(c.views[1].stats[2].label, "Last 7 days");
        assert_eq!(w.table.rows.len(), 7);
        assert_eq!(w.table.rows[0].name, "Tue, Dec 15", "newest first");
    }

    #[test]
    fn the_overview_keeps_the_short_form_for_large_figures() {
        let payouts = every_day(LAST() - Duration::days(40), LAST(), dec!(1234.5));
        let c = chart(&payouts, LAST(), Surface::Overview, None);
        assert_eq!(c.views[0].total, "$8.6k");
        assert_eq!(c.views[0].stats[0].value, "$1.2k");
        let full = chart(&payouts, LAST(), Surface::Rewards, None);
        assert_eq!(full.views[0].total, "$8,641.50");
    }

    #[test]
    fn the_rewards_page_shows_prior_periods_and_weekly_all() {
        let payouts = every_day(LAST() - Duration::days(120), LAST(), dec!(1));
        let c = chart(&payouts, LAST(), Surface::Rewards, Some(dec!(5)));
        assert_eq!(plot(&c.views[0], "per").points, 8, "seven days and Now");
        assert_eq!(c.views[0].total, "$7.00");
        assert_eq!(c.views[0].legend.prior.len(), 4);
        assert_eq!(c.views[0].legend.prior[0], "Dec 2 – 8");
        assert_eq!(c.views[1].legend.prior.len(), 4, "the fourth holds the first payout only");
        assert_eq!(c.views[1].legend.prior[0], "Oct 17 – Nov 15");
        assert_eq!(c.views[1].legend.prior_control, "Months back");
        assert_eq!(c.views[2].total, "$121.00");
        assert_eq!(c.views[2].kicker, "All time · Aug 17 – Dec 15, 2026");
        assert_eq!(c.views[2].legend.main, "Weekly totals · Wed – Tue · UTC");
    }

    #[test]
    fn all_time_names_carry_the_year_across_years() {
        let payouts = every_day(d(2025, 10, 1), LAST(), dec!(1));
        let c = chart(&payouts, LAST(), Surface::Rewards, None);
        let all = &c.views[2];
        assert!(all.table.rows.last().unwrap().name.contains("2025"), "{}", all.table.rows.last().unwrap().name);
        assert!(all.table.rows[0].name.ends_with("2026"), "{}", all.table.rows[0].name);
    }

    #[test]
    fn the_change_chip_is_signed() {
        let up = chip(dec!(151.875));
        assert_eq!((up.text.as_str(), up.up), ("+151.9%", true));
        let down = chip(dec!(-12.34));
        assert_eq!((down.text.as_str(), down.up), ("−12.3%", false));
    }

    #[test]
    fn a_receipt_on_the_first_representable_day_does_not_panic() {
        let first = NaiveDate::MIN.succ_opt().unwrap();
        for day in [NaiveDate::MIN, first] {
            let payouts = vec![
                DailyPayout { earned_day: day, paid_at: payout(LAST(), dec!(0)).paid_at, amount: dec!(1) },
                payout(LAST(), dec!(2)),
            ];
            for surface in [Surface::Rewards, Surface::Overview] {
                let c = chart(&payouts, LAST(), surface, Some(dec!(1)));
                assert_eq!(c.views[2].total, "$3.00", "{day}");
            }
        }
    }

    #[test]
    fn the_paid_key_moves_when_a_payout_lands_and_only_then() {
        let mut payouts = every_day(LAST() - Duration::days(9), LAST() - Duration::days(1), dec!(1));
        let before = chart(&payouts, LAST(), Surface::Rewards, None).paid;
        assert_eq!(before, paid_key(&payouts, LAST()));
        assert!(!before.is_empty());
        // Today's receipt (after the last day) changes nothing paid.
        payouts.push(payout(LAST() + Duration::days(1), dec!(5)));
        assert_eq!(paid_key(&payouts, LAST()), before);
        // Yesterday's lands: a $0 day becomes paid.
        payouts.push(payout(LAST(), dec!(0.5)));
        let after = paid_key(&payouts, LAST());
        assert_ne!(after, before);
        assert_eq!(chart(&payouts, LAST(), Surface::Overview, None).paid, after);
        // A correction to an earlier day too, even one that keeps the total.
        payouts.push(payout(LAST() - Duration::days(4), dec!(0.25)));
        let corrected = paid_key(&payouts, LAST());
        assert_ne!(corrected, after);
        let mut moved = payouts.clone();
        moved.retain(|p| p.earned_day != LAST() - Duration::days(4) || p.amount != dec!(0.25));
        moved.push(payout(LAST() - Duration::days(5), dec!(0.25)));
        assert_ne!(paid_key(&moved, LAST()), corrected, "same days and total, other amounts");
        assert_eq!(paid_key(&[], LAST()), paid_key(&[], LAST()));
    }

    /// `attr` of the first element with class `class` in `svg`.
    fn class_attr(svg: &str, class: &str, attr: &str) -> Option<String> {
        let (_, rest) = svg.split_once(&format!("class=\"{class}\""))?;
        let tag = rest.split('>').next()?;
        let (_, v) = tag.split_once(&format!(" {attr}=\""))?;
        v.split('"').next().map(str::to_string)
    }

    #[test]
    fn the_now_point_is_joined_to_the_last_paid_point_by_a_dotted_line() {
        let payouts = every_day(LAST() - Duration::days(40), LAST(), dec!(1));
        for surface in [Surface::Rewards, Surface::Overview] {
            let c = chart(&payouts, LAST(), surface, Some(dec!(2.5)));
            for view in &c.views[..2] {
                for mode in ["per", "total"] {
                    let p = plot(view, mode);
                    let lane = p.lane.as_ref().unwrap();
                    let last_y = format!("{:.3}", point_and_zero_y(&p.svg, "Tue, Dec 15").0);
                    let now_y = format!("{:.3}", point_and_zero_y(lane, "Today so far · Dec 16").0);
                    assert_eq!(class_attr(lane, "rc-link", "x1").as_deref(), Some("0"), "{} {mode}", view.key);
                    assert_eq!(
                        class_attr(lane, "rc-link", "y1"),
                        Some(format!("{last_y}%")),
                        "from the last paid point"
                    );
                    assert_eq!(class_attr(lane, "rc-link", "y2"), Some(format!("{now_y}%")), "to Now");
                    assert_eq!(class_attr(lane, "rc-link", "x2").as_deref(), Some("62%"));
                }
            }
            assert!(!plot(&c.views[1], "bars").svg.contains("rc-link"), "none on the bars");
            assert!(
                c.views[2].plots.iter().all(|p| !p.plot.svg.contains("rc-link") && p.plot.lane.is_none()),
                "none on All"
            );
        }
        let without = chart(&payouts, LAST(), Surface::Rewards, None);
        assert!(without.views.iter().flat_map(|v| &v.plots).all(|p| !p.plot.svg.contains("rc-link")));
    }

    #[test]
    fn a_plot_with_now_says_how_it_reads_without_it() {
        let payouts = every_day(LAST() - Duration::days(10), LAST(), dec!(1));
        let c = chart(&payouts, LAST(), Surface::Rewards, Some(dec!(2)));
        let p = plot(&c.views[0], "per");
        assert!(p.aria_label.ends_with("provisional, not paid yet."), "{}", p.aria_label);
        assert_eq!(
            p.label_without_now.as_deref(),
            Some("Daily payouts in UTC, Dec 9 – 15. Use the left and right arrow keys to read each amount.")
        );
        assert!(plot(&chart(&payouts, LAST(), Surface::Rewards, None).views[0], "per").label_without_now.is_none());
    }

    // ── Label geometry ────────────────────────────────────────────────────
    //
    // Value labels sit at a point (percent of the plot) plus a pixel offset,
    // so whether they fit depends on the plot's size in pixels. These tests
    // read that size from app.css and model each label's box conservatively
    // (wider and taller than Geist Mono 12px with its halo draws it).

    const CSS: &str = include_str!("../../assets/app.css");
    const CHAR_W: f64 = 7.5;
    const HALO: f64 = 2.0;
    const ASCENT: f64 = 9.5 + HALO;
    const DESCENT: f64 = 2.7 + HALO;

    /// `(height, padding-top, padding-bottom)` set by the rule starting with
    /// `rule` (`None` where it doesn't set them).
    fn css_box(rule: &str) -> (Option<f64>, Option<f64>, Option<f64>) {
        let (h, t, b, _) = css_rule(rule);
        (h, t, b)
    }

    /// [`css_box`] and the rule's width.
    fn css_rule(rule: &str) -> (Option<f64>, Option<f64>, Option<f64>, Option<f64>) {
        let line = CSS.lines().map(str::trim).find(|l| l.starts_with(rule)).unwrap_or_else(|| panic!("no rule {rule}"));
        let body = line.split_once('{').unwrap().1.trim_end_matches('}');
        // px values only (a height of 100% sets nothing here).
        let px = |v: &str| {
            v.trim().strip_suffix("px").and_then(|n| n.parse::<f64>().ok()).or((v.trim() == "0").then_some(0.0))
        };
        let (mut h, mut t, mut b, mut w) = (None, None, None, None);
        for decl in body.split(';').map(str::trim).filter(|d| !d.is_empty()) {
            let (k, v) = decl.split_once(':').unwrap();
            match k.trim() {
                "height" => h = px(v).or(h),
                "width" => w = px(v).or(w),
                "padding-top" => t = px(v),
                "padding-bottom" => b = px(v),
                "padding" => {
                    let parts: Vec<&str> = v.split_whitespace().collect();
                    t = px(parts[0]);
                    b = px(parts.get(2).copied().unwrap_or(parts[0]));
                }
                _ => {}
            }
        }
        (h, t, b, w)
    }

    /// The drawing area's height and the room above it inside the plot box,
    /// in px, for each width the surface is drawn at: `[wide, narrow]`.
    fn plot_boxes(surface: Surface) -> Vec<(f64, f64)> {
        let rules: [&str; 2] = match surface {
            Surface::Rewards => [".rc-plot { position", ".rc-plot { height"],
            Surface::Overview => [".rc.mini .rc-plot, .rc.mini .rc-plot.has-lane {", ".rc.mini .rc-plot { height"],
        };
        let (h0, t0, b0) = css_box(rules[0]);
        let (h1, t1, b1) = css_box(rules[1]);
        let (t0, b0) = (t0.unwrap_or(0.0), b0.unwrap_or(0.0));
        let wide = (h0.unwrap() - t0 - b0, t0);
        let (t1, b1) = (t1.unwrap_or(t0), b1.unwrap_or(b0));
        vec![wide, (h1.unwrap() - t1 - b1, t1)]
    }

    /// The sizes the plot is drawn at, as app.css sets them: which labels
    /// show ("n" or "w"), the lane's width and `(height, room above)` pairs.
    type Size = (&'static str, f64, Vec<(f64, f64)>);

    fn sizes(surface: Surface) -> Vec<Size> {
        let lane = |rule: &str| css_rule(rule).3.unwrap();
        let boxes = plot_boxes(surface);
        let narrow = match surface {
            // Below 520 px the Rewards plot takes the narrow height; the card
            // keeps its own until 420 px, then the narrower one.
            Surface::Rewards => vec![boxes[1]],
            Surface::Overview => vec![boxes[0], boxes[1]],
        };
        vec![("n", lane(".rc-lane { width"), narrow), ("w", lane(".rc-lane { flex"), vec![boxes[0]])]
    }

    #[test]
    fn the_label_geometry_matches_app_css() {
        let payouts = every_day(LAST() - Duration::days(59), LAST(), dec!(4));
        for surface in [Surface::Rewards, Surface::Overview] {
            // A plot with the Now lane and app.css's default gutter.
            let c = chart(&payouts, LAST(), surface, Some(dec!(0.5)));
            let p = plot(&c.views[1], "per");
            assert!(p.lane.is_some() && p.gutter.is_empty());
            let frame = Frame { surface, gutter: AXIS_GUTTER, lane: true, bars: false };
            let [narrow, wide] = fits(&frame);
            for (fit, lane, boxes) in sizes(surface) {
                let f = if fit == "n" { &narrow } else { &wide };
                assert_eq!(f.lane, lane, "{surface:?} {fit}: lane");
                assert_eq!(f.widths[0], drawing_min(surface, fit, p), "{surface:?} {fit}: narrowest drawing width");
                for (h, room) in boxes {
                    assert_eq!(room, LABEL_ROOM, "{surface:?} {fit}: room above the plot");
                    assert!(f.heights[0] <= h && h <= f.heights[1], "{surface:?} {fit}: height {h} vs {:?}", f.heights);
                }
            }
            // The dates' widths, with the lane, without it, and for bars.
            let bare = chart(&payouts, LAST(), surface, None);
            let plots = [
                (p, true, false),
                (plot(&bare.views[1], "per"), false, false),
                (plot(&bare.views[1], "bars"), false, true),
            ];
            for (p, lane, bars) in plots {
                assert!(p.gutter.is_empty() && p.lane.is_some() == lane && p.bars == bars);
                let frame = Frame { surface, gutter: AXIS_GUTTER, lane, bars };
                for size in tick_sizes(&frame) {
                    let fit = size.class.split_whitespace().next().unwrap();
                    let at = format!("{surface:?} {fit} lane={lane} bars={bars}");
                    assert_eq!(size.width, drawing_min(surface, fit, p), "{at}: narrowest drawing width");
                    assert_eq!((size.left, size.right), plot_sides(surface, fit, p), "{at}: padding");
                    assert_eq!(size.lane, if lane { css_lane(fit) } else { 0.0 }, "{at}: lane");
                }
            }
        }
    }

    /// A value label as drawn: where (percent of its SVG plus a px offset),
    /// how it is anchored and what it says.
    #[derive(Debug)]
    struct Label {
        /// "n" or "w" when it shows at one size only.
        fit: String,
        x: f64,
        y: f64,
        dy: f64,
        anchor: String,
        text: String,
    }

    fn labels(svg: &str) -> Vec<Label> {
        svg.split("<text class=\"rc-value")
            .skip(1)
            .map(|t| {
                let attr =
                    |k: &str| t.split_once(&format!(" {k}=\"")).unwrap().1.split('"').next().unwrap().to_string();
                let pct = |k: &str| attr(k).trim_end_matches('%').parse::<f64>().unwrap();
                let text = t
                    .split_once('>')
                    .unwrap()
                    .1
                    .split("</text>")
                    .next()
                    .unwrap()
                    .replace("&lt;", "<")
                    .replace("&amp;", "&");
                let class = t.split('"').next().unwrap();
                let fit = class.split_whitespace().find(|c| *c == "n" || *c == "w").unwrap_or("").to_string();
                Label {
                    fit,
                    x: pct("x"),
                    y: pct("y"),
                    dy: attr("dy").parse().unwrap(),
                    anchor: attr("text-anchor"),
                    text,
                }
            })
            .collect()
    }

    /// A label's box in px: `x0` is where its SVG starts and `w` how wide the
    /// SVG is; y from the drawing area's top.
    fn label_box(l: &Label, x0: f64, w: f64, h: f64) -> (f64, f64, f64, f64) {
        let tw = l.text.chars().count() as f64 * CHAR_W + 2.0 * HALO;
        let at = x0 + l.x / 100.0 * w;
        let left = match l.anchor.as_str() {
            "start" => at,
            "end" => at - tw,
            _ => at - tw / 2.0,
        };
        let base = l.y / 100.0 * h + l.dy;
        (left, base - ASCENT, left + tw, base + DESCENT)
    }

    fn overlap(a: (f64, f64, f64, f64), b: (f64, f64, f64, f64)) -> bool {
        a.0 < b.2 && b.0 < a.2 && a.1 < b.3 && b.1 < a.3
    }

    /// Payout shapes that have broken label placement, or could: the owner's
    /// (steady growth, the last day the highest, today just above it) first.
    type Shape = (&'static str, Vec<DailyPayout>, Vec<Option<Decimal>>);

    fn shapes() -> Vec<Shape> {
        let day = |ago: i64, v: Decimal| payout(LAST() - Duration::days(ago), v);
        let span = |days: i64, f: &dyn Fn(i64) -> Decimal| (0..days).map(|ago| day(ago, f(ago))).collect::<Vec<_>>();
        let nows =
            vec![None, Some(dec!(0)), Some(dec!(2.25)), Some(dec!(3.42)), Some(dec!(500)), Some(dec!(1234567.89))];
        vec![
            ("owner", span(60, &|ago| if ago < 30 { Decimal::from(44 - ago) } else { dec!(2.7) }), nows.clone()),
            ("one day", vec![day(0, dec!(3.25))], nows.clone()),
            ("all zero", span(60, &|_| dec!(0)), nows.clone()),
            ("flat", span(120, &|_| dec!(10)), nows.clone()),
            ("spike last", span(60, &|ago| if ago == 0 { dec!(300) } else { dec!(2) }), nows.clone()),
            ("spike first", span(60, &|ago| if ago == 59 { dec!(300) } else { dec!(2) }), nows.clone()),
            ("spike before last", span(40, &|ago| if ago == 1 { dec!(90) } else { dec!(2) }), nows.clone()),
            ("huge", span(60, &|_| dec!(1234567.89)), nows.clone()),
            ("tiny", span(60, &|_| dec!(0.01)), nows.clone()),
            ("negative", span(40, &|ago| if ago == 3 { dec!(-12.5) } else { dec!(5) }), nows.clone()),
            ("negative last", span(40, &|ago| if ago == 0 { dec!(-30) } else { dec!(5) }), nows.clone()),
            ("decline", span(60, &|ago| Decimal::from(ago + 1)), nows.clone()),
            ("two years", span(730, &|ago| Decimal::from(ago % 17 + 3)), nows),
        ]
    }

    /// A date tick's width in px at `px`: Geist's advances in em, rounded
    /// up (checked against every month and day label in Chromium).
    fn tick_text_width(text: &str, px: f64) -> f64 {
        let em: f64 = text
            .chars()
            .map(|c| match c {
                '0'..='9' => 0.67,
                ' ' => 0.3,
                'w' | 'm' => 0.82,
                c if c.is_uppercase() => 0.78,
                _ => 0.6,
            })
            .sum();
        em * px
    }

    /// The horizontal padding (left, right) a `.rc-plot` rule starting with
    /// `rule` sets in app.css, where it sets them in px.
    fn css_sides(rule: &str) -> (Option<f64>, Option<f64>) {
        css_sides_nth(rule, 0)
    }

    /// [`css_sides`] for the `nth` rule starting with `rule` (0: the first).
    fn css_sides_nth(rule: &str, nth: usize) -> (Option<f64>, Option<f64>) {
        let line = CSS
            .lines()
            .map(str::trim)
            .filter(|l| l.starts_with(rule))
            .nth(nth)
            .unwrap_or_else(|| panic!("no rule {rule}"));
        let body = line.split_once('{').unwrap().1.trim_end_matches('}');
        let px = |v: &str| {
            let v = v.trim();
            v.strip_suffix("px").and_then(|n| n.parse::<f64>().ok()).or((v == "0").then_some(0.0))
        };
        let (mut l, mut r) = (None, None);
        for decl in body.split(';').map(str::trim).filter(|d| !d.is_empty()) {
            let (k, v) = decl.split_once(':').unwrap();
            match k.trim() {
                "padding-right" => r = px(v),
                "padding" => {
                    let parts: Vec<&str> = v.split_whitespace().collect();
                    let side = parts.get(1).copied().unwrap_or(parts[0]);
                    r = px(side);
                    l = px(parts.get(3).copied().unwrap_or(side));
                }
                _ => {}
            }
        }
        (l, r)
    }

    /// The Now lane's width at size `fit`, from app.css.
    fn css_lane(fit: &str) -> f64 {
        css_rule(if fit == "n" { ".rc-lane { width" } else { ".rc-lane { flex" }).3.unwrap()
    }

    /// The left gutter plot `p` asks for (`--rc-axis` or `--rc-axis-n`).
    fn plot_gutter(p: &Plot, var: &str) -> Option<f64> {
        p.gutter
            .split(';')
            .find_map(|d| d.strip_prefix(&format!("{var}:")))
            .map(|v| v.trim_end_matches("px").parse::<f64>().unwrap())
    }

    /// Plot `p`'s box padding left and right of its drawing area at size
    /// `fit` ("n", "w" or "x"), from app.css and the gutter it asks for.
    fn plot_sides(surface: Surface, fit: &str, p: &Plot) -> (f64, f64) {
        let narrow = fit == "n";
        match surface {
            Surface::Rewards => {
                let left = if narrow {
                    plot_gutter(p, "--rc-axis-n").unwrap_or(31.0)
                } else {
                    plot_gutter(p, "--rc-axis").unwrap_or(43.0)
                };
                let right = if p.lane.is_some() {
                    css_sides_nth(".rc-plot.has-lane {", usize::from(narrow)).1.unwrap()
                } else if p.bars {
                    css_sides_nth(".rc-plot.bars {", usize::from(narrow)).1.unwrap()
                } else if narrow {
                    css_sides(".rc-plot { height").1.unwrap()
                } else {
                    css_sides(".rc-plot { position").1.unwrap()
                };
                (left, right)
            }
            Surface::Overview => {
                let rule =
                    if p.bars { ".rc.mini .rc-plot.bars {" } else { ".rc.mini .rc-plot, .rc.mini .rc-plot.has-lane {" };
                let (l, r) = css_sides(rule);
                (l.unwrap(), r.unwrap())
            }
        }
    }

    /// Plot `p`'s narrowest drawing width at size `fit`: the chart's
    /// narrowest width (a 320 px phone, measured in Chromium: 286 px on the
    /// Rewards page, 258 on the card; then app.css's 520 and 900 px
    /// breakpoints), less the panel body's padding inside it (Rewards), the
    /// plot box's padding and the Now lane.
    fn drawing_min(surface: Surface, fit: &str, p: &Plot) -> f64 {
        assert!(CSS.contains("@container rc (width < 520px)") && CSS.contains("@container rc (width >= 900px)"));
        let chart = match (surface, fit) {
            (Surface::Rewards, "n") => 286.0,
            (Surface::Overview, "n") => 258.0,
            (_, "w") => 520.0,
            _ => 900.0,
        };
        let inset = if surface == Surface::Rewards { 2.0 * css_sides(".panel-body {").1.unwrap() } else { 0.0 };
        let (left, right) = plot_sides(surface, fit, p);
        let lane = if p.lane.is_some() { css_lane(fit) } else { 0.0 };
        chart - inset - left - right - lane
    }

    /// Without a Now point, the dates are spaced for the plot's whole width:
    /// all seven days of a Rewards 7D from 520 px, four on a phone-wide card.
    #[test]
    fn a_plot_without_now_spaces_its_dates_for_the_full_width() {
        let payouts = every_day(LAST() - Duration::days(39), LAST(), dec!(1.5));
        let shown = |svg: &str, fit: &str| {
            svg.split("<text class=\"rc-tick")
                .skip(1)
                .filter(|t| {
                    let class = t.split('"').next().unwrap();
                    let sizes: Vec<&str> = class.split_whitespace().filter(|c| ["n", "w", "x"].contains(c)).collect();
                    sizes.is_empty() || sizes.contains(&fit)
                })
                .count()
        };
        let rewards = chart(&payouts, LAST(), Surface::Rewards, None);
        assert_eq!(shown(&plot(&rewards.views[0], "per").svg, "w"), 7, "Rewards 7D, 520 px up");
        let card = chart(&payouts, LAST(), Surface::Overview, None);
        assert_eq!(shown(&plot(&card.views[1], "per").svg, "n"), 4, "the card's 30D on a phone");
    }

    /// For every history length up to 800 days, every view, mode and style,
    /// both surfaces, at the narrowest width of each size: the date ticks
    /// shown (anchoring included) never meet each other or the Now tick,
    /// and stay inside the plot box.
    #[test]
    fn date_ticks_never_overlap_at_any_history_length() {
        let mut failures = Vec::new();
        for len in 1..=800_i64 {
            let payouts = every_day(LAST() - Duration::days(len - 1), LAST(), dec!(1.5));
            for surface in [Surface::Rewards, Surface::Overview] {
                let c = chart(&payouts, LAST(), surface, Some(dec!(0.75)));
                for view in &c.views {
                    for mp in &view.plots {
                        let p = &mp.plot;
                        let sizes: &[&str] = match surface {
                            Surface::Rewards => &["n", "w", "x"],
                            Surface::Overview => &["n", "w"],
                        };
                        for &fit in sizes {
                            let px = if surface == Surface::Rewards && fit != "n" { 12.0 } else { 11.0 };
                            let (left, right) = plot_sides(surface, fit, p);
                            let (w, lane_w) = (drawing_min(surface, fit, p), css_lane(fit));
                            let mut boxes = Vec::new();
                            let mut read = |svg: &str, x0: f64, width: f64| {
                                for t in svg.split("<text class=\"rc-tick").skip(1) {
                                    let class = t.split('"').next().unwrap();
                                    let sizes: Vec<&str> =
                                        class.split_whitespace().filter(|c| ["n", "w", "x"].contains(c)).collect();
                                    let shown = sizes.is_empty() || sizes.contains(&fit);
                                    if !shown {
                                        continue;
                                    }
                                    let attr = |k: &str| {
                                        t.split_once(&format!(" {k}=\""))
                                            .unwrap()
                                            .1
                                            .split('"')
                                            .next()
                                            .unwrap()
                                            .to_string()
                                    };
                                    let text =
                                        t.split_once('>').unwrap().1.split("</text>").next().unwrap().to_string();
                                    let tw = tick_text_width(&text, px);
                                    let at =
                                        x0 + attr("x").trim_end_matches('%').parse::<f64>().unwrap() / 100.0 * width;
                                    let l = match attr("text-anchor").as_str() {
                                        "start" => at,
                                        "end" => at - tw,
                                        _ => at - tw / 2.0,
                                    };
                                    boxes.push((l, l + tw, text));
                                }
                            };
                            read(&p.svg, 0.0, w);
                            let edge = match &p.lane {
                                Some(lane) => {
                                    read(lane, w, lane_w);
                                    w + lane_w
                                }
                                None => w + right,
                            };
                            boxes.sort_by(|a, b| a.0.total_cmp(&b.0));
                            let at = format!("{len}d {surface:?} {} {} {fit} w={w}", view.key, mp.mode);
                            for b in &boxes {
                                if b.0 < -left - 0.01 || b.1 > edge + 0.01 {
                                    failures.push(format!("{at}: {} leaves the plot ({:.1}..{:.1})", b.2, b.0, b.1));
                                }
                            }
                            for pair in boxes.windows(2) {
                                if pair[0].1 + 1.0 > pair[1].0 {
                                    failures.push(format!(
                                        "{at}: {} ({:.1}..{:.1}) meets {} ({:.1}..{:.1})",
                                        pair[0].2, pair[0].0, pair[0].1, pair[1].2, pair[1].0, pair[1].1
                                    ));
                                }
                            }
                        }
                    }
                }
            }
        }
        assert!(
            failures.is_empty(),
            "{} failures, e.g.:\n{}",
            failures.len(),
            failures[..failures.len().min(30)].join("\n")
        );
    }

    #[test]
    fn axis_labels_below_10k_are_exact() {
        assert_eq!(axis_label(dec!(0.075)), "$0.075");
        assert_eq!(axis_label(dec!(0.025)), "$0.025");
        assert_eq!(axis_label(dec!(-0.075)), "-$0.075");
        assert_eq!(axis_label(dec!(0.05)), "$0.05");
        assert_eq!(axis_label(dec!(7.5)), "$7.50");
    }

    #[test]
    fn axis_labels_are_short_and_exact_from_10k() {
        assert_eq!(axis_label(dec!(9999)), "$9,999");
        assert_eq!(axis_label(dec!(10000)), "$10k");
        assert_eq!(axis_label(dec!(12500)), "$12.5k");
        assert_eq!(axis_label(dec!(-25000)), "-$25k");
        assert_eq!(axis_label(dec!(1250000)), "$1.25M");
        assert_eq!(axis_label(dec!(80000000)), "$80M");
    }

    /// Every dollar label fits the gutter its plot asks app.css for (Geist
    /// Mono advances 0.6 em: 6.9 px at 11.5 px, 6 px at 10 px).
    #[test]
    fn every_axis_label_fits_its_gutter() {
        assert!(CSS.contains("var(--rc-axis, 43px)") && CSS.contains("var(--rc-axis-n, 31px)"), "app.css gutters");
        let mut failures = Vec::new();
        for (name, payouts, nows) in shapes() {
            for now in nows {
                let c = chart(&payouts, LAST(), Surface::Rewards, now);
                for view in &c.views {
                    for mp in &view.plots {
                        let g = &mp.plot.gutter;
                        let var = |k: &str| {
                            g.split(';')
                                .find_map(|d| d.strip_prefix(&format!("{k}:")))
                                .map(|v| v.trim_end_matches("px").parse::<f64>().unwrap())
                        };
                        let (wide, narrow) = (var("--rc-axis").unwrap_or(43.0), var("--rc-axis-n").unwrap_or(31.0));
                        for t in mp.plot.svg.split("<text class=\"rc-axis\"").skip(1) {
                            let text = t.split_once('>').unwrap().1.split("</text>").next().unwrap();
                            let n = text.chars().count() as f64;
                            if 10.0 + n * 6.9 > wide || 10.0 + n * 6.0 > narrow {
                                failures.push(format!("{name} {} {}: {text} in {wide}/{narrow}px", view.key, mp.mode));
                            }
                        }
                    }
                }
            }
        }
        failures.dedup();
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    /// The owner's card: 30D running total, steady growth to $781.15 on the
    /// last day, today's $3.42 putting Now at $784.57, just above it.
    #[test]
    fn the_owners_30d_running_total_keeps_both_labels_inside_and_apart() {
        let mut payouts: Vec<DailyPayout> =
            (0..30).map(|ago| payout(LAST() - Duration::days(ago), Decimal::from(41 - ago) * dec!(0.9557))).collect();
        payouts.extend((30..60).map(|ago| payout(LAST() - Duration::days(ago), dec!(2.7))));
        let c = chart(&payouts, LAST(), Surface::Overview, Some(dec!(3.42)));
        let p = plot(&c.views[1], "total");
        let lane = p.lane.as_deref().unwrap();
        let (main, now) = (labels(&p.svg), labels(lane));
        assert!(main.iter().any(|l| l.text == c.views[1].total), "the last point keeps its label");
        assert!(!now.is_empty());
        for (fit, lane_w, heights) in sizes(Surface::Overview) {
            let narrowest = drawing_min(Surface::Overview, fit, p);
            let widths = [narrowest, narrowest + 400.0];
            let shown = |l: &&Label| l.fit.is_empty() || l.fit == fit;
            for &(h, room) in &heights {
                for w in widths {
                    let m: Vec<_> = main.iter().filter(shown).map(|l| label_box(l, 0.0, w, h)).collect();
                    let n: Vec<_> = now.iter().filter(shown).map(|l| label_box(l, w, lane_w, h)).collect();
                    for b in m.iter().chain(&n) {
                        assert!(b.1 >= -room, "{fit} w={w} h={h}: a label above the plot, over the switches: {b:?}");
                        assert!(b.2 <= w + lane_w, "{fit} w={w}: a label past the plot: {b:?}");
                    }
                    for a in &m {
                        for b in &n {
                            assert!(!overlap(*a, *b), "{fit} w={w} h={h}: the last label and Now's meet: {a:?} {b:?}");
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn every_value_label_stays_inside_its_plot_and_clear_of_the_others() {
        let mut failures = Vec::new();
        for (name, payouts, nows) in shapes() {
            for surface in [Surface::Rewards, Surface::Overview] {
                for now in &nows {
                    let c = chart(&payouts, LAST(), surface, *now);
                    for view in &c.views {
                        for mp in &view.plots {
                            let main = labels(&mp.plot.svg);
                            let lane = mp.plot.lane.as_deref().map(labels).unwrap_or_default();
                            for (fit, lane_w, heights) in sizes(surface) {
                                let narrowest = drawing_min(surface, fit, &mp.plot);
                                let widths = [narrowest, narrowest + 400.0];
                                let shown = |l: &&Label| l.fit.is_empty() || l.fit == fit;
                                for &(h, room) in &heights {
                                    for w in widths {
                                        let mut boxes = Vec::new();
                                        for l in main.iter().filter(shown) {
                                            boxes.push(("value", label_box(l, 0.0, w, h), (0.0, w)));
                                        }
                                        for l in lane.iter().filter(shown) {
                                            // The Now label may reach back over the plot, never past the lane.
                                            boxes.push(("now", label_box(l, w, lane_w, h), (0.0, w + lane_w)));
                                        }
                                        let at = format!("{name} {surface:?} now={now:?} {} {} {fit} h={h} room={room} w={w} lane={lane_w}", view.key, mp.mode);
                                        for (kind, b, (lo, hi)) in &boxes {
                                            if b.1 < -room || b.3 > h || b.0 < *lo || b.2 > *hi {
                                                failures.push(format!("{at}: {kind} label leaves the plot: {b:?}"));
                                            }
                                        }
                                        for (i, a) in boxes.iter().enumerate() {
                                            for b in &boxes[i + 1..] {
                                                if overlap(a.1, b.1) {
                                                    failures.push(format!("{at}: {} and {} labels overlap", a.0, b.0));
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        failures.dedup_by(|a, b| a.split(':').next() == b.split(':').next());
        assert!(
            failures.is_empty(),
            "{} failures, e.g.:\n{}",
            failures.len(),
            failures[..failures.len().min(25)].join("\n")
        );
    }

    /// The px value of `prop` in the app.css line starting with `rule`
    /// (`nth`: which of the lines starting so; 0 the first).
    fn css_px(rule: &str, nth: usize, prop: &str) -> f64 {
        let line = CSS
            .lines()
            .map(str::trim)
            .filter(|l| l.starts_with(rule))
            .nth(nth)
            .unwrap_or_else(|| panic!("no rule {rule} #{nth}"));
        let v = line.split(&format!("{prop}:")).nth(1).unwrap_or_else(|| panic!("no {prop} in {line}"));
        let v = v.split(';').next().unwrap().split_whitespace().next().unwrap();
        v.trim_end_matches("px").parse().unwrap_or_else(|_| panic!("{prop} in {line}"))
    }

    /// How app.css lays out the Rewards page's calendar + chart row: the
    /// chart's width (`.rc`, the panel inside its border) at viewport `vw`
    /// with the sidebar open or folded and a classic scrollbar of `bar` px.
    fn rewards_chart_width(vw: f64, folded: bool, bar: f64) -> f64 {
        let laptop = vw <= 1279.0;
        assert!(CSS.contains("@media (max-width: 1279px) {") && CSS.contains("@media (max-width: 1023px) {"));
        let side = match (folded, laptop) {
            (true, _) => css_px("html[data-collapsed~=\"sidebar\"] .app {", 0, "--side-w"),
            (false, true) => css_px(":root { --side-w:", 0, "--side-w"),
            (false, false) => css_px("--side-w:", 0, "--side-w"),
        };
        let page_pad = |nth| {
            let line = CSS.lines().map(str::trim).filter(|l| l.starts_with(".page { padding:")).nth(nth).unwrap();
            let v: Vec<&str> =
                line.split("padding:").nth(1).unwrap().split(';').next().unwrap().split_whitespace().collect();
            v[1].trim_end_matches("px").parse::<f64>().unwrap()
        };
        let pad = page_pad(usize::from(laptop));
        let max = css_px(".page { padding:", 0, "max-width");
        let ratio = |nth| {
            let line = CSS.lines().map(str::trim).filter(|l| l.starts_with(".rw-row {")).nth(nth).unwrap();
            let cols = line.split("grid-template-columns:").nth(1).unwrap().split(';').next().unwrap();
            let fr: Vec<f64> =
                cols.split("minmax(0, ").skip(1).map(|c| c.split("fr").next().unwrap().parse().unwrap()).collect();
            assert_eq!(fr.len(), 2, "{line}");
            fr[1] / (fr[0] + fr[1])
        };
        let share = ratio(usize::from(laptop));
        let gap = css_px(".rw-row {", 0, "gap");
        let border = css_px(".panel {", 0, "border");
        let content = (vw - bar - side).min(max) - 2.0 * pad;
        (content - gap) * share - 2.0 * border
    }

    /// The desktop widths the owner checks (side by side at each): the
    /// chart's column never gets narrower than the narrowest width the label
    /// and date geometry is modelled for ([`chart_widths`]), and at each real
    /// width every value label stays inside its plot and clear of the
    /// others, and the dates never meet.
    #[test]
    fn the_chart_column_beside_the_calendar_keeps_its_labels_at_every_desktop_width() {
        let desktop = [1024.0, 1152.0, 1280.0, 1366.0, 1440.0, 1470.0, 1536.0, 1680.0, 1920.0, 2560.0];
        let [phone, wide, wider] = chart_widths(Surface::Rewards);
        let mut widths = Vec::new();
        for vw in desktop {
            for folded in [false, true] {
                for bar in [0.0, 17.0] {
                    let w = rewards_chart_width(vw, folded, bar);
                    assert!(
                        w >= phone,
                        "{vw} folded={folded} bar={bar}: chart {w} px, narrower than the model's {phone}"
                    );
                    widths.push((format!("{vw} folded={folded} bar={bar}"), w));
                }
            }
        }
        // The narrowest: 1024 px with the sidebar open and a scrollbar; the widest stays under 900.
        let min = widths.iter().map(|(_, w)| *w).fold(f64::MAX, f64::min);
        let max = widths.iter().map(|(_, w)| *w).fold(0.0, f64::max);
        assert!(min < wide && max < wider, "{min}..{max}");
        let (h_narrow, h_wide) = (plot_boxes(Surface::Rewards)[1], plot_boxes(Surface::Rewards)[0]);
        let mut failures = Vec::new();
        for (name, payouts, nows) in shapes() {
            for now in &nows {
                let c = chart(&payouts, LAST(), Surface::Rewards, *now);
                for view in &c.views {
                    for mp in &view.plots {
                        let p = &mp.plot;
                        for (at, w_rc) in &widths {
                            let fit = if *w_rc < wide {
                                "n"
                            } else if *w_rc < wider {
                                "w"
                            } else {
                                "x"
                            };
                            let (left, right) = plot_sides(Surface::Rewards, fit, p);
                            let lane_w = if p.lane.is_some() { css_lane(fit) } else { 0.0 };
                            let w = w_rc - 2.0 * css_sides(".panel-body {").1.unwrap() - left - right - lane_w;
                            let (h, room) = if fit == "n" { h_narrow } else { h_wide };
                            let label_fit = if fit == "n" { "n" } else { "w" };
                            let shown = |l: &&Label| l.fit.is_empty() || l.fit == label_fit;
                            let tag = format!("{name} now={now:?} {} {} at {at} ({fit}, w={w:.1})", view.key, mp.mode);
                            let mut boxes: Vec<(f64, f64, f64, f64)> =
                                labels(&p.svg).iter().filter(shown).map(|l| label_box(l, 0.0, w, h)).collect();
                            let lane = p.lane.as_deref().map(labels).unwrap_or_default();
                            boxes.extend(lane.iter().filter(shown).map(|l| label_box(l, w, lane_w, h)));
                            for b in &boxes {
                                if b.1 < -room || b.3 > h || b.0 < 0.0 || b.2 > w + lane_w {
                                    failures.push(format!("{tag}: a label leaves the plot: {b:?}"));
                                }
                            }
                            for (i, a) in boxes.iter().enumerate() {
                                if boxes[i + 1..].iter().any(|b| overlap(*a, *b)) {
                                    failures.push(format!("{tag}: labels overlap"));
                                }
                            }
                            // The dates shown at this size, left to right, apart and inside.
                            let px = if fit == "n" { 11.0 } else { 12.0 };
                            let mut ticks = Vec::new();
                            let mut read = |svg: &str, x0: f64, width: f64| {
                                for t in svg.split("<text class=\"rc-tick").skip(1) {
                                    let class = t.split('"').next().unwrap();
                                    let sizes: Vec<&str> =
                                        class.split_whitespace().filter(|c| ["n", "w", "x"].contains(c)).collect();
                                    if !(sizes.is_empty() || sizes.contains(&fit)) {
                                        continue;
                                    }
                                    let attr = |k: &str| {
                                        t.split_once(&format!(" {k}=\""))
                                            .unwrap()
                                            .1
                                            .split('"')
                                            .next()
                                            .unwrap()
                                            .to_string()
                                    };
                                    let text =
                                        t.split_once('>').unwrap().1.split("</text>").next().unwrap().to_string();
                                    let tw = tick_text_width(&text, px);
                                    let x =
                                        x0 + attr("x").trim_end_matches('%').parse::<f64>().unwrap() / 100.0 * width;
                                    let l = match attr("text-anchor").as_str() {
                                        "start" => x,
                                        "end" => x - tw,
                                        _ => x - tw / 2.0,
                                    };
                                    ticks.push((l, l + tw, text));
                                }
                            };
                            read(&p.svg, 0.0, w);
                            if let Some(lane) = &p.lane {
                                read(lane, w, lane_w);
                            }
                            ticks.sort_by(|a, b| a.0.total_cmp(&b.0));
                            let edge = if p.lane.is_some() { w + lane_w } else { w + right };
                            for t in &ticks {
                                if t.0 < -left - 0.01 || t.1 > edge + 0.01 {
                                    failures.push(format!("{tag}: date {} leaves the plot", t.2));
                                }
                            }
                            for pair in ticks.windows(2) {
                                if pair[0].1 + 1.0 > pair[1].0 {
                                    failures.push(format!("{tag}: dates {} and {} meet", pair[0].2, pair[1].2));
                                }
                            }
                        }
                    }
                }
            }
        }
        failures.dedup();
        assert!(
            failures.is_empty(),
            "{} failures, e.g.:\n{}",
            failures.len(),
            failures[..failures.len().min(25)].join("\n")
        );
    }

    const WIDE_CSS: &str = include_str!("../../assets/wide.css");

    /// The last column's share of a two-column grid: `rule`'s `minmax(0, Nfr)`
    /// columns in `css`.
    fn last_column_share(css: &str, rule: &str) -> f64 {
        let line = css.lines().map(str::trim).find(|l| l.starts_with(rule)).unwrap_or_else(|| panic!("no rule {rule}"));
        let cols = line.split("grid-template-columns:").nth(1).unwrap().split(';').next().unwrap();
        let fr: Vec<f64> =
            cols.split("minmax(0, ").skip(1).map(|c| c.split("fr").next().unwrap().parse().unwrap()).collect();
        assert_eq!(fr.len(), 2, "{line}");
        fr[1] / (fr[0] + fr[1])
    }

    /// [`rewards_chart_width`] from 1536 px up, where wide.css lifts the page's
    /// cap and, from 2200 px, puts today's table beside the calendar and chart.
    fn wide_rewards_chart_width(vw: f64, folded: bool, bar: f64) -> f64 {
        assert!(WIDE_CSS.contains(".page, .page:has(> .settings) { max-width: none; }"));
        assert!(WIDE_CSS.contains("@media (min-width: 2200px) {"));
        let side = css_px(if folded { "html[data-collapsed~=\"sidebar\"] .app {" } else { "--side-w:" }, 0, "--side-w");
        let content = vw - bar - side - 2.0 * css_sides(".page { padding:").0.unwrap();
        let row = if vw < 2200.0 {
            content
        } else {
            let table = last_column_share(WIDE_CSS, ".stack-lg:has(> .rw-row) {");
            (content - css_px(".stack-lg {", 0, "gap")) * (1.0 - table)
        };
        (row - css_px(".rw-row {", 0, "gap")) * last_column_share(CSS, ".rw-row {")
            - 2.0 * css_px(".panel {", 0, "border")
    }

    /// The dates of `svg` shown at size `fit`, each as (left, right, text) in
    /// px: `x0` is where the SVG starts and `width` how wide it is.
    fn date_boxes(svg: &str, fit: &str, x0: f64, width: f64) -> Vec<(f64, f64, String)> {
        let px = if fit == "n" { 11.0 } else { 12.0 };
        svg.split("<text class=\"rc-tick")
            .skip(1)
            .filter(|t| {
                let class = t.split('"').next().unwrap();
                let mut sizes = class.split_whitespace().filter(|c| ["n", "w", "x"].contains(c)).peekable();
                sizes.peek().is_none() || sizes.any(|c| c == fit)
            })
            .map(|t| {
                let attr = |k: &str| t.split_once(&format!(" {k}=\"")).unwrap().1.split('"').next().unwrap();
                let text = t.split_once('>').unwrap().1.split("</text>").next().unwrap().to_string();
                let tw = tick_text_width(&text, px);
                let x = x0 + attr("x").trim_end_matches('%').parse::<f64>().unwrap() / 100.0 * width;
                let left = match attr("text-anchor") {
                    "start" => x,
                    "end" => x - tw,
                    _ => x - tw / 2.0,
                };
                (left, left + tw, text)
            })
            .collect()
    }

    /// Big screens, either side of each of wide.css's steps: at the chart's
    /// real widths there every value label stays inside its plot and clear of
    /// the others, and the dates never meet.
    #[test]
    fn the_chart_keeps_its_labels_at_every_big_screen_width() {
        // Measured in Chromium, so the model can't drift from what is drawn.
        for (vw, folded, measured) in
            [(1536.0, false, 710.2), (1920.0, true, 1013.1), (2200.0, false, 641.5), (2560.0, false, 763.5)]
        {
            let w = wide_rewards_chart_width(vw, folded, 0.0);
            assert!((w - measured).abs() < 0.1, "{vw} folded={folded}: chart {w} px, measured {measured}");
        }
        let [_, wide, wider] = chart_widths(Surface::Rewards);
        let mut widths = Vec::new();
        for vw in [1536.0, 1680.0, 1920.0, 2199.0, 2200.0, 2560.0, 3000.0, 3440.0, 3840.0] {
            for folded in [false, true] {
                for bar in [0.0, 17.0] {
                    let w = wide_rewards_chart_width(vw, folded, bar);
                    assert!(w >= wide, "{vw} folded={folded} bar={bar}: chart {w} px is drawn at the phone's size");
                    widths.push((format!("{vw} folded={folded} bar={bar}"), w));
                }
            }
        }
        let (h, room) = plot_boxes(Surface::Rewards)[0];
        let inset = 2.0 * css_sides(".panel-body {").1.unwrap();
        let mut failures = Vec::new();
        for (name, payouts, nows) in shapes() {
            for now in &nows {
                let c = chart(&payouts, LAST(), Surface::Rewards, *now);
                for view in &c.views {
                    for mp in &view.plots {
                        let p = &mp.plot;
                        let lane = p.lane.as_deref().unwrap_or_default();
                        for (at, w_rc) in &widths {
                            let fit = if *w_rc < wider { "w" } else { "x" };
                            let (left, right) = plot_sides(Surface::Rewards, fit, p);
                            let lane_w = if p.lane.is_some() { css_lane(fit) } else { 0.0 };
                            let w = w_rc - inset - left - right - lane_w;
                            let tag = format!("{name} now={now:?} {} {} at {at} ({fit}, w={w:.1})", view.key, mp.mode);
                            // Value labels know two sizes: "w" is every width from 520 px.
                            let shown = |l: &&Label| l.fit.is_empty() || l.fit == "w";
                            let mut boxes: Vec<(f64, f64, f64, f64)> =
                                labels(&p.svg).iter().filter(shown).map(|l| label_box(l, 0.0, w, h)).collect();
                            boxes.extend(labels(lane).iter().filter(shown).map(|l| label_box(l, w, lane_w, h)));
                            for (i, a) in boxes.iter().enumerate() {
                                if a.1 < -room || a.3 > h || a.0 < 0.0 || a.2 > w + lane_w {
                                    failures.push(format!("{tag}: a label leaves the plot: {a:?}"));
                                }
                                if boxes[i + 1..].iter().any(|b| overlap(*a, *b)) {
                                    failures.push(format!("{tag}: labels overlap"));
                                }
                            }
                            let mut dates = date_boxes(&p.svg, fit, 0.0, w);
                            dates.extend(date_boxes(lane, fit, w, lane_w));
                            dates.sort_by(|a, b| a.0.total_cmp(&b.0));
                            let edge = if p.lane.is_some() { w + lane_w } else { w + right };
                            for d in &dates {
                                if d.0 < -left - 0.01 || d.1 > edge + 0.01 {
                                    failures.push(format!("{tag}: date {} leaves the plot", d.2));
                                }
                            }
                            for pair in dates.windows(2) {
                                if pair[0].1 + 1.0 > pair[1].0 {
                                    failures.push(format!("{tag}: dates {} and {} meet", pair[0].2, pair[1].2));
                                }
                            }
                        }
                    }
                }
            }
        }
        assert!(
            failures.is_empty(),
            "{} failures, e.g.:\n{}",
            failures.len(),
            failures[..failures.len().min(25)].join("\n")
        );
    }

    #[test]
    fn span_labels() {
        assert_eq!(span_label(d(2026, 12, 9), d(2026, 12, 15)), "Dec 9 – 15");
        assert_eq!(span_label(d(2026, 11, 16), d(2026, 12, 15)), "Nov 16 – Dec 15");
        assert_eq!(span_label(d(2026, 12, 28), d(2027, 1, 3)), "Dec 28, 2026 – Jan 3, 2027");
        assert_eq!(span_label(d(2026, 12, 9), d(2026, 12, 9)), "Dec 9");
    }

    // ── Today ─────────────────────────────────────────────────────────────

    /// The day after [`LAST`]: today for the Today range.
    const TODAY: fn() -> NaiveDate = || d(2026, 12, 16);

    fn at_on(day: NaiveDate, h: u32, m: u32) -> DateTime<Utc> {
        day.and_hms_opt(h, m, 0).unwrap().and_utc()
    }

    fn reading(day: NaiveDate, h: u32, m: u32, total: Decimal) -> Sample {
        Sample { at: at_on(day, h, m), total }
    }

    /// A reading a minute on `day` from minute `from` to `to` of the day
    /// (both included), totals from `f(minute)`.
    fn minutes(day: NaiveDate, from: u32, to: u32, f: &dyn Fn(u32) -> Decimal) -> Vec<Sample> {
        (from..=to).map(|m| reading(day, m / 60, m % 60, f(m))).collect()
    }

    /// A week paying `avg` a day: the even pace reaches `avg` at 24:00.
    fn week_paying(avg: Decimal) -> Vec<DailyPayout> {
        every_day(LAST() - Duration::days(29), LAST(), avg)
    }

    /// A minute after the latest reading of `readings` on [`TODAY`] (00:01
    /// before the first): drawn then, the latest reading is Now.
    fn a_minute_after_the_latest(readings: &Readings) -> DateTime<Utc> {
        let latest = match readings {
            Readings::Read(samples) => readings_on(samples, TODAY()).last().map(|s| s.at),
            Readings::Failed => None,
        };
        latest.unwrap_or(at_on(TODAY(), 0, 0)) + Duration::minutes(1)
    }

    /// The chart with Today drawn from `readings` and `prior` (every day
    /// back readable), a minute after the latest reading.
    fn today_chart(
        payouts: &[DailyPayout],
        readings: Readings,
        prior: Vec<(NaiveDate, Vec<Sample>)>,
        surface: Surface,
    ) -> Chart {
        let at = a_minute_after_the_latest(&readings);
        let read = TodayRead { input: TodayInput { readings, prior }, at, unreadable: Vec::new() };
        chart_with_readings(payouts, LAST(), surface, None, Some(&read))
    }

    fn today_of(c: &Chart) -> &View {
        c.views.iter().find(|v| v.key == "today").unwrap()
    }

    fn today_svg(c: &Chart) -> &str {
        &today_of(c).plots[0].plot.svg
    }

    /// Every `data-<key>` of the scrub points, in order.
    fn point_attrs(svg: &str, key: &str) -> Vec<String> {
        svg.split("<circle class=\"rc-pt")
            .skip(1)
            .map(|t| t.split_once(&format!(" data-{key}=\"")).unwrap().1.split('"').next().unwrap().to_string())
            .collect()
    }

    #[test]
    fn today_is_first_and_holds_each_reading_until_the_next() {
        let samples = minutes(TODAY(), 0, 600, &|m| Decimal::from(m / 7) * dec!(0.05));
        let c = today_chart(&week_paying(dec!(40)), Readings::Read(samples), Vec::new(), Surface::Rewards);
        let keys: Vec<&str> = c.views.iter().map(|v| v.key).collect();
        assert_eq!(keys, vec!["today", "7", "30", "all"]);
        assert!(c.has_today);
        let t = today_of(&c);
        assert_eq!((t.plots.len(), t.plots[0].mode, t.modes), (1, "today", false), "one plot, no mode switch");
        let line = class_attr(today_svg(&c), "rc-line rc-accrued", "d").unwrap();
        assert!(line.starts_with("M0.0 "), "from $0 at 00:00: {line}");
        assert!(!line.contains('L') && !line.contains('C'), "only steps across and up: {line}");
        // A step up wherever the total changes (every 7 minutes), not at each reading.
        assert_eq!(line.matches('V').count(), 600 / 7, "{line}");
        assert!(!today_svg(&c).contains("class=\"rc-gap\""), "readings a minute apart have no gap");
        // The readout reads the last reading of each quarter hour and the latest.
        let names = point_attrs(today_svg(&c), "name");
        assert_eq!(names.first().map(String::as_str), Some("00:14 UTC"));
        assert_eq!(names.last().map(String::as_str), Some("Today so far · 10:00 UTC"));
        assert_eq!(names.len(), 41);
    }

    #[test]
    fn now_is_the_latest_reading_and_the_headline() {
        let samples = vec![reading(TODAY(), 9, 0, dec!(1)), reading(TODAY(), 9, 1, dec!(1.5))];
        for surface in [Surface::Rewards, Surface::Overview] {
            let c = today_chart(&week_paying(dec!(24)), Readings::Read(samples.clone()), Vec::new(), surface);
            let svg = today_svg(&c);
            assert_eq!(svg.matches("data-kind=\"now\"").count(), 1, "{surface:?}");
            assert_eq!(point_attr(svg, "Today so far · 09:01 UTC", "value"), "$1.50");
            assert_eq!(point_attr(svg, "Today so far · 09:01 UTC", "kind"), "now");
            let t = today_of(&c);
            assert_eq!((t.kicker.as_str(), t.total.as_str()), ("Accrued · 09:01 UTC", "$1.50"));
            assert!(t.plots[0].plot.valuetext.starts_with("Today so far · 09:01 UTC, $1.50, Provisional"));
            // The rest of the day is hatched from Now, where a dashed line marks it.
            assert_eq!(
                class_attr(svg, "rc-future", "x").as_deref(),
                Some(format!("{:.3}%", 541.0 / 1440.0 * 100.0).as_str())
            );
            assert!(svg.contains("class=\"rc-now-line\""));
        }
    }

    #[test]
    fn before_the_first_reading_no_line_but_the_pace() {
        for surface in [Surface::Rewards, Surface::Overview] {
            let c = today_chart(&week_paying(dec!(24)), Readings::Read(Vec::new()), Vec::new(), surface);
            let t = today_of(&c);
            let svg = today_svg(&c);
            assert!(!svg.contains("rc-line rc-accrued") && !svg.contains("rc-fill"), "{svg}");
            assert!(svg.contains(">No readings yet today</text>"));
            assert!(svg.contains("class=\"rc-pace\""), "the even pace still shows");
            assert!(!svg.contains("data-kind=\"now\"") && !svg.contains("rc-future") && !svg.contains("rc-now-line"));
            assert_eq!((t.total.as_str(), t.chip.is_none()), ("—", true));
            assert_eq!(t.total_note, "No readings yet today");
            assert!(!t.legend.latest && t.legend.pace);
            let p = &t.plots[0].plot;
            assert_eq!((p.points, p.aria_label.as_str()), (0, "Accrued today in UTC, Dec 16: no readings yet today."));
        }
    }

    #[test]
    fn readings_of_another_day_are_never_today_and_have_no_now() {
        let yesterday = minutes(LAST(), 600, 700, &|m| Decimal::from(m));
        let c = today_chart(&week_paying(dec!(24)), Readings::Read(yesterday.clone()), Vec::new(), Surface::Rewards);
        let svg = today_svg(&c);
        assert!(svg.contains(">No readings yet today</text>") && !svg.contains("data-kind=\"now\""), "{svg}");
        assert_eq!(samples_key(&Readings::Read(yesterday.clone()), TODAY()), "none");
        // A day back is drawn whole, without a Now point of its own.
        let today = vec![reading(TODAY(), 10, 0, dec!(2))];
        let c = today_chart(&week_paying(dec!(24)), Readings::Read(today), vec![(LAST(), yesterday)], Surface::Rewards);
        let svg = today_svg(&c);
        assert_eq!(svg.matches("data-kind=\"now\"").count(), 1);
        assert_eq!(svg.matches("class=\"rc-ring\"").count(), 1, "one live point");
        assert!(svg.contains("class=\"rc-prior p1\" data-prior-n=\"1\""));
    }

    #[test]
    fn a_stretch_without_readings_is_a_dotted_join_never_a_value() {
        let mut samples = minutes(TODAY(), 8 * 60, 10 * 60, &|m| Decimal::from(m - 480) * dec!(0.01));
        samples.extend(minutes(TODAY(), 12 * 60 + 5, 13 * 60, &|m| Decimal::from(m - 480) * dec!(0.01)));
        let c = today_chart(&week_paying(dec!(24)), Readings::Read(samples), Vec::new(), Surface::Rewards);
        let svg = today_svg(&c);
        let gaps = class_attr(svg, "rc-gap", "d").unwrap();
        // From 00:00 ($0) to the first reading, and over the bot's two hours off.
        assert_eq!(gaps.matches('M').count(), 2, "{gaps}");
        assert_eq!(gaps.matches('L').count(), 2, "straight joins, not steps: {gaps}");
        let line = class_attr(svg, "rc-line rc-accrued", "d").unwrap();
        assert_eq!(line.matches('M').count(), 2, "two runs of steps: {line}");
        assert!(
            line.starts_with(&format!("M{:.1} ", 480.0 / 1440.0 * 1000.0)),
            "no step drawn before the first reading"
        );
        // The readout names each gap and reads nothing inside it.
        assert_eq!(point_attr(svg, "10:00 – 12:05 UTC", "value"), "No samples");
        assert_eq!(point_attr(svg, "10:00 – 12:05 UTC", "kind"), "gap");
        assert_eq!(point_attr(svg, "00:00 – 08:00 UTC", "value"), "No samples");
        let names = point_attrs(svg, "name");
        let inside = |n: &String| !n.contains('–') && n.as_str() > "10:00 UTC" && n.as_str() < "12:05 UTC";
        assert!(!names.iter().any(inside), "{names:?}");
        assert!(names.contains(&"12:05 UTC".to_string()), "the first reading after the gap");
        assert!(today_of(&c).legend.gaps);
        // Exactly three minutes apart is no gap (as `today_samples::gaps` has it).
        let close = vec![reading(TODAY(), 0, 2, dec!(0)), reading(TODAY(), 0, 5, dec!(1))];
        let c = today_chart(&week_paying(dec!(24)), Readings::Read(close), Vec::new(), Surface::Rewards);
        assert!(!today_svg(&c).contains("class=\"rc-gap\"") && !today_of(&c).legend.gaps);
    }

    #[test]
    fn a_reading_revised_down_is_drawn_as_it_is() {
        let samples =
            vec![reading(TODAY(), 6, 0, dec!(1)), reading(TODAY(), 6, 1, dec!(2)), reading(TODAY(), 6, 2, dec!(1.5))];
        let t = series(TODAY(), &samples, Vec::new(), Some(dec!(24)), None);
        assert_eq!(t.latest.map(|l| l.total), Some(dec!(1.5)));
        let scale = Scale::new([dec!(0), dec!(2)]);
        let path = step_path(&samples, &scale);
        let ys: Vec<f64> = path.split('V').skip(1).map(|v| v.split('H').next().unwrap().parse().unwrap()).collect();
        let tenths = |v: Decimal| (scale.y(v) * 100.0).round() / 10.0;
        assert_eq!(ys, [tenths(dec!(2)), tenths(dec!(1.5))]);
        assert!(ys[1] > ys[0], "down, not clamped at $2: {path}");
        let c = today_chart(&week_paying(dec!(24)), Readings::Read(samples), Vec::new(), Surface::Rewards);
        assert_eq!(today_of(&c).total, "$1.50");
    }

    #[test]
    fn the_even_pace_runs_from_zero_to_the_7d_average_and_says_ahead_or_behind() {
        let at6 = |total| vec![reading(TODAY(), 6, 0, total)];
        let c = today_chart(&week_paying(dec!(24)), Readings::Read(at6(dec!(8))), Vec::new(), Surface::Rewards);
        let svg = today_svg(&c);
        let pace = class_attr(svg, "rc-pace", "d").unwrap();
        let scale_zero = point_and_zero_y(svg, "Today so far · 06:00 UTC").1;
        assert!(pace.starts_with(&format!("M0 {:.1}L1000 ", scale_zero * 10.0)), "{pace}");
        let t = today_of(&c);
        let chip = t.chip.as_ref().unwrap();
        assert_eq!((chip.text.as_str(), chip.up, t.total_note.as_str()), ("+$2.00", true, "ahead of pace"));
        let stats: Vec<(&str, &str)> = t.stats.iter().map(|s| (s.label.as_str(), s.value.as_str())).collect();
        assert_eq!(stats, vec![("Even pace so far", "$6.00"), ("7D daily average", "$24.00")]);
        assert!(svg.contains(">$24.00</text>"), "the pace's end is labelled");
        let c = today_chart(&week_paying(dec!(24)), Readings::Read(at6(dec!(5))), Vec::new(), Surface::Rewards);
        let chip = today_of(&c).chip.as_ref().unwrap();
        assert_eq!((chip.text.as_str(), chip.up, today_of(&c).total_note.as_str()), ("−$1.00", false, "behind pace"));
        let t = series(TODAY(), &at6(dec!(5)), Vec::new(), Some(dec!(24)), None);
        assert_eq!((t.pace_now, t.vs_pace), (Some(dec!(6)), Some(dec!(-1))));
        assert_eq!(series(TODAY(), &at6(dec!(5)), Vec::new(), None, None).vs_pace, None, "no average, no pace");
        // The card: its own short stats.
        let c = today_chart(&week_paying(dec!(24)), Readings::Read(at6(dec!(8))), Vec::new(), Surface::Overview);
        let labels: Vec<&str> = today_of(&c).stats.iter().map(|s| s.label.as_str()).collect();
        assert_eq!(labels, vec!["Pace so far", "7D daily avg.", "Yesterday"]);
    }

    #[test]
    fn days_back_line_up_by_time_of_day_and_only_days_with_readings() {
        let today = vec![reading(TODAY(), 10, 0, dec!(2))];
        let back = |k: i64| TODAY() - Duration::days(k);
        let prior = vec![
            (back(1), vec![reading(back(1), 10, 0, dec!(3)), reading(back(1), 10, 1, dec!(3.5))]),
            (back(2), Vec::new()),
            (back(3), vec![reading(back(3), 9, 59, dec!(5)), reading(back(2), 10, 0, dec!(99))]),
            (back(4), vec![reading(back(4), 1, 0, dec!(1))]),
            (back(5), vec![reading(back(5), 1, 0, dec!(1))]),
            (back(6), vec![reading(back(6), 1, 0, dec!(1))]),
        ];
        let c = today_chart(&week_paying(dec!(24)), Readings::Read(today), prior, Surface::Rewards);
        let t = today_of(&c);
        assert_eq!(t.legend.prior, vec!["Dec 15", "Dec 13", "Dec 12", "Dec 11"], "days with readings, four at most");
        assert_eq!((t.legend.prior_control, t.legend.prior_unit), ("Days back", "day"));
        let svg = today_svg(&c);
        assert_eq!(
            point_attr(svg, "Today so far · 10:00 UTC", "prior"),
            "Tue, Dec 15 · $3.00|Sun, Dec 13 · $5.00|Sat, Dec 12 · no samples|Fri, Dec 11 · no samples"
        );
        // Dec 15's 10:00 is at today's 10:00.
        let p1 = class_attr(svg, "rc-prior p1", "d").unwrap();
        assert!(p1.starts_with(&format!("M{:.1} ", 600.0 / 1440.0 * 1000.0)), "{p1}");
        assert!(svg.contains("class=\"rc-prior p2 rc-gap rc-off\" data-prior-n=\"2\""), "{svg}");
        assert!(!svg.contains("data-prior-n=\"5\""));
        // The card draws none, but its readout names the day before.
        let today = vec![reading(TODAY(), 10, 0, dec!(2))];
        let prior = vec![(back(1), vec![reading(back(1), 10, 0, dec!(3))])];
        let c = today_chart(&week_paying(dec!(24)), Readings::Read(today), prior, Surface::Overview);
        assert!(!today_svg(&c).contains("rc-prior") && today_of(&c).legend.prior.is_empty());
        assert_eq!(point_attr(today_svg(&c), "Today so far · 10:00 UTC", "prior"), "Tue, Dec 15 · $3.00");
    }

    #[test]
    fn a_held_total_lasts_until_the_next_reading_or_a_gap() {
        let day = TODAY();
        let s = [reading(day, 1, 0, dec!(1)), reading(day, 1, 2, dec!(2)), reading(day, 2, 0, dec!(3))];
        let secs = |h: i64, m: i64| h * 3600 + m * 60;
        assert_eq!(held_at(&s, secs(0, 59)), None, "before the first reading");
        assert_eq!(held_at(&s, secs(1, 1)), Some(dec!(1)));
        assert_eq!(held_at(&s, secs(1, 5)), Some(dec!(2)), "three minutes on, still held");
        assert_eq!(held_at(&s, secs(1, 6)), None, "in the gap");
        assert_eq!(held_at(&s, secs(23, 0)), None, "long after the last");
    }

    #[test]
    fn a_read_error_is_an_error_not_an_empty_chart() {
        for surface in [Surface::Rewards, Surface::Overview] {
            let c = today_chart(&week_paying(dec!(24)), Readings::Failed, Vec::new(), surface);
            let t = today_of(&c);
            assert_eq!(t.error.as_deref(), Some("Couldn't read today's samples."));
            assert!(t.plots.is_empty() && t.total == "—" && t.chip.is_none());
            assert!(c.key.ends_with("|failed"), "{}", c.key);
        }
    }

    #[test]
    fn the_key_moves_with_each_new_reading_and_only_then() {
        let mut samples = minutes(TODAY(), 60, 70, &|_| dec!(1));
        let key = |s: &[Sample]| {
            today_chart(&week_paying(dec!(24)), Readings::Read(s.to_vec()), Vec::new(), Surface::Overview).key
        };
        let before = key(&samples);
        assert_eq!(key(&samples), before, "the same readings, the same chart");
        samples.push(reading(TODAY(), 1, 11, dec!(1)));
        let after = key(&samples);
        assert_ne!(after, before, "a new reading of the same total still moves Now");
        samples.push(reading(TODAY(), 1, 12, dec!(1.25)));
        assert_ne!(key(&samples), after);
        assert_ne!(key(&[]), before);
        assert_eq!(samples_key(&Readings::Read(Vec::new()), TODAY()), "none");
        assert_eq!(samples_key(&Readings::Failed, TODAY()), "failed");
        assert_eq!(
            samples_key(&Readings::Read(samples.clone()), TODAY()),
            format!("13/{}/1.25", at_on(TODAY(), 1, 12).timestamp())
        );
        // The paid ranges alone carry no readings.
        assert!(chart(&week_paying(dec!(24)), LAST(), Surface::Overview, None).key.ends_with("|-"));
    }

    #[test]
    fn todays_hours_are_ticked_evenly_by_fit() {
        let c = today_chart(&week_paying(dec!(24)), Readings::Read(Vec::new()), Vec::new(), Surface::Rewards);
        let ticks: Vec<String> = today_svg(&c)
            .split("<text class=\"rc-tick")
            .skip(1)
            .map(|t| t.split_once('>').unwrap().1.split("</text>").next().unwrap().to_string())
            .collect();
        for t in &ticks {
            let h: u32 = t[..2].parse().unwrap();
            assert!(t.ends_with(":00") && h <= 24, "a whole hour of the day: {t}");
        }
        assert!(ticks.contains(&"00:00".to_string()) && ticks.contains(&"24:00".to_string()), "{ticks:?}");
        assert!(ticks.contains(&"03:00".to_string()), "every 3 h where it fits: {ticks:?}");
        // On a phone, every 8 h (the most whole-hour steps that fit).
        let narrow: Vec<&str> = today_svg(&c)
            .split("<text class=\"rc-tick")
            .skip(1)
            .filter(|t| t.split('"').next().unwrap().split_whitespace().any(|c| c == "n") || !t.starts_with(' '))
            .map(|t| t.split_once('>').unwrap().1.split("</text>").next().unwrap())
            .collect();
        assert_eq!(narrow, vec!["00:00", "08:00", "16:00", "24:00"]);
    }

    /// Readings shapes for the layout checks: Now anywhere, totals tiny to
    /// huge, a pace far above or below the line.
    fn today_shapes() -> Vec<(&'static str, Vec<Sample>)> {
        let day = TODAY();
        let lin = |k: Decimal| move |m: u32| Decimal::from(m) * k;
        vec![
            ("none", Vec::new()),
            ("first minute", vec![reading(day, 0, 1, dec!(0))]),
            ("last minute", minutes(day, 1438, 1439, &|_| dec!(30))),
            ("steady to noon", minutes(day, 0, 720, &lin(dec!(0.03)))),
            ("steady all day", minutes(day, 0, 1439, &lin(dec!(0.03)))),
            ("flat zero", minutes(day, 0, 900, &|_| dec!(0))),
            ("bursty", minutes(day, 0, 1000, &|m| Decimal::from((m / 90) * (m / 90)) * dec!(0.4))),
            ("huge", minutes(day, 0, 800, &|m| Decimal::from(m) * dec!(1543.21))),
            ("tiny", minutes(day, 0, 800, &|m| Decimal::from(m / 100) * dec!(0.001))),
            ("revised down", vec![reading(day, 5, 0, dec!(9)), reading(day, 5, 1, dec!(3))]),
            ("on the pace's end", minutes(day, 1430, 1439, &|_| dec!(24))),
            ("gap", [minutes(day, 0, 300, &lin(dec!(0.02))), minutes(day, 420, 600, &lin(dec!(0.02)))].concat()),
            ("few", vec![reading(day, 3, 0, dec!(1)), reading(day, 9, 0, dec!(4)), reading(day, 14, 0, dec!(9))]),
        ]
    }

    /// For every readings shape, average (none paid, small, huge, negative)
    /// and days back, both surfaces, every size and width: Today's labels
    /// (Now's time and the pace's end) stay inside the plot and clear of
    /// each other, and its hours never meet each other or leave the plot box.
    #[test]
    fn todays_labels_and_hours_stay_inside_and_clear_at_every_size() {
        let mut failures = Vec::new();
        let averages = [dec!(0), dec!(24), dec!(98765.43), dec!(-3)];
        for (name, samples) in today_shapes() {
            for avg in averages {
                let payouts = week_paying(avg);
                let prior = vec![(LAST(), minutes(LAST(), 0, 1439, &|m| Decimal::from(m) * dec!(0.02)))];
                for surface in [Surface::Rewards, Surface::Overview] {
                    let c = today_chart(&payouts, Readings::Read(samples.clone()), prior.clone(), surface);
                    let p = &today_of(&c).plots[0].plot;
                    let main = labels(&p.svg);
                    for (fit, _, heights) in sizes(surface) {
                        let narrowest = drawing_min(surface, fit, p);
                        let shown = |l: &&Label| l.fit.is_empty() || l.fit == fit;
                        for &(h, room) in &heights {
                            for w in [narrowest, narrowest + 100.0, narrowest + 400.0, narrowest + 1200.0] {
                                let at = format!("{name} avg={avg} {surface:?} {fit} h={h} w={w}");
                                let boxes: Vec<_> = main
                                    .iter()
                                    .filter(shown)
                                    .map(|l| (l.text.clone(), label_box(l, 0.0, w, h)))
                                    .collect();
                                for (text, b) in &boxes {
                                    if b.1 < -room || b.3 > h || b.0 < 0.0 || b.2 > w {
                                        failures.push(format!("{at}: {text} leaves the plot: {b:?}"));
                                    }
                                }
                                for (i, a) in boxes.iter().enumerate() {
                                    for b in &boxes[i + 1..] {
                                        if overlap(a.1, b.1) {
                                            failures.push(format!("{at}: {} and {} overlap", a.0, b.0));
                                        }
                                    }
                                }
                            }
                        }
                    }
                    let fits: &[&str] = if surface == Surface::Rewards { &["n", "w", "x"] } else { &["n", "w"] };
                    for &fit in fits {
                        let px = if surface == Surface::Rewards && fit != "n" { 12.0 } else { 11.0 };
                        let (left, right) = plot_sides(surface, fit, p);
                        let w = drawing_min(surface, fit, p);
                        let mut boxes: Vec<(f64, f64, String)> = p
                            .svg
                            .split("<text class=\"rc-tick")
                            .skip(1)
                            .filter(|t| {
                                let class = t.split('"').next().unwrap();
                                let sizes: Vec<&str> =
                                    class.split_whitespace().filter(|c| ["n", "w", "x"].contains(c)).collect();
                                sizes.is_empty() || sizes.contains(&fit)
                            })
                            .map(|t| {
                                let attr = |k: &str| {
                                    t.split_once(&format!(" {k}=\"")).unwrap().1.split('"').next().unwrap().to_string()
                                };
                                let text = t.split_once('>').unwrap().1.split("</text>").next().unwrap().to_string();
                                let tw = tick_text_width(&text, px);
                                let at = attr("x").trim_end_matches('%').parse::<f64>().unwrap() / 100.0 * w;
                                let l = match attr("text-anchor").as_str() {
                                    "start" => at,
                                    "end" => at - tw,
                                    _ => at - tw / 2.0,
                                };
                                (l, l + tw, text)
                            })
                            .collect();
                        boxes.sort_by(|a, b| a.0.total_cmp(&b.0));
                        let at = format!("{name} avg={avg} {surface:?} {fit} w={w}");
                        if boxes.len() < 2 {
                            failures.push(format!("{at}: only {} hour(s)", boxes.len()));
                        }
                        for b in &boxes {
                            if b.0 < -left - 0.01 || b.1 > w + right + 0.01 {
                                failures.push(format!("{at}: {} leaves the plot ({:.1}..{:.1})", b.2, b.0, b.1));
                            }
                        }
                        for pair in boxes.windows(2) {
                            if pair[0].1 + 1.0 > pair[1].0 {
                                failures.push(format!("{at}: {} meets {}", pair[0].2, pair[1].2));
                            }
                        }
                    }
                }
            }
        }
        failures.dedup();
        assert!(
            failures.is_empty(),
            "{} failures, e.g.:\n{}",
            failures.len(),
            failures[..failures.len().min(25)].join("\n")
        );
    }

    /// Now's label (its amount) is kept: where the pace's end would meet it,
    /// the pace label moves or goes.
    #[test]
    fn now_keeps_its_label_beside_the_paces_end() {
        let samples = minutes(TODAY(), 1430, 1439, &|_| dec!(24));
        for surface in [Surface::Rewards, Surface::Overview] {
            let c = today_chart(&week_paying(dec!(24)), Readings::Read(samples.clone()), Vec::new(), surface);
            let ls = now_labels(today_svg(&c));
            for fit in ["n", "w"] {
                assert!(
                    ls.iter().any(|(f, t)| t == "$24.00" && (f.is_empty() || f == fit)),
                    "{surface:?} {fit}: {ls:?}"
                );
            }
        }
    }

    // ── Today: review round 1 ─────────────────────────────────────────────

    const NO_PAYOUTS_YET: &str = "No payouts yet. Each UTC day is paid shortly after the following midnight UTC.";

    /// A wallet earns before its first payout lands: Today is drawn (its
    /// readings, none yet, or the read error) while the paid ranges say no
    /// payouts yet, on both surfaces.
    #[test]
    fn a_wallet_before_its_first_payout_still_has_today() {
        let samples = vec![reading(TODAY(), 9, 0, dec!(0.25)), reading(TODAY(), 9, 1, dec!(0.5))];
        for surface in [Surface::Rewards, Surface::Overview] {
            for readings in [Readings::Read(samples.clone()), Readings::Read(Vec::new()), Readings::Failed] {
                let c = today_chart(&[], readings.clone(), Vec::new(), surface);
                assert!(c.has_today, "{surface:?} {readings:?}");
                let keys: Vec<&str> = c.views.iter().map(|v| v.key).collect();
                assert_eq!(keys, vec!["today", "7", "30", "all"], "{surface:?} {readings:?}");
                for v in &c.views[1..] {
                    assert_eq!(v.error.as_deref(), Some(NO_PAYOUTS_YET), "{surface:?} {}", v.key);
                    assert!(v.plots.is_empty() && v.chip.is_none(), "{surface:?} {}", v.key);
                }
                let t = today_of(&c);
                match readings {
                    Readings::Read(ref s) if s.is_empty() => assert_eq!(t.total_note, "No readings yet today"),
                    Readings::Read(_) => {
                        assert_eq!((t.total.as_str(), t.total_note.as_str()), ("$0.50", "so far today"));
                        assert!(today_svg(&c).contains("data-kind=\"now\""));
                        assert!(!today_svg(&c).contains("rc-pace"), "no paid week, no even pace");
                    }
                    Readings::Failed => assert_eq!(t.error.as_deref(), Some("Couldn't read today's samples.")),
                }
            }
            // Without readings to draw it stays the one message.
            let c = chart(&[], LAST(), surface, Some(dec!(1)));
            assert!(c.empty && !c.has_today && c.views.is_empty());
        }
    }

    /// The Overview card's key moves only when what it draws changes:
    /// without payouts today's figure has no lane to be drawn in.
    #[test]
    fn without_payouts_the_key_moves_only_with_what_is_drawn() {
        for surface in [Surface::Rewards, Surface::Overview] {
            let key = |now| chart(&[], LAST(), surface, now).key;
            assert_eq!(key(Some(dec!(1))), key(None), "{surface:?}");
            assert_eq!(key(Some(dec!(1))), key(Some(dec!(2))), "{surface:?}");
            let today = |now, n: u32| {
                let readings = Readings::Read(minutes(TODAY(), 60, 60 + n, &|_| dec!(1)));
                let at = a_minute_after_the_latest(&readings);
                let read = TodayRead { input: TodayInput { readings, prior: Vec::new() }, at, unreadable: Vec::new() };
                chart_with_readings(&[], LAST(), surface, now, Some(&read)).key
            };
            assert_eq!(today(Some(dec!(1)), 2), today(Some(dec!(3)), 2), "{surface:?}");
            assert_ne!(today(None, 2), today(None, 3), "{surface:?}: a new reading is drawn");
        }
        // With payouts the figure is drawn (the 7D and 30D lanes) and moves it.
        let key = |now| chart(&week_paying(dec!(24)), LAST(), Surface::Overview, now).key;
        assert_ne!(key(Some(dec!(1))), key(Some(dec!(2))));
    }

    /// Exactly on the even pace (a zero-earning wallet, or 00:00) is "on
    /// pace": no arrow, no sign, no "+$0.00 ahead".
    #[test]
    fn exactly_on_pace_says_so_without_an_arrow() {
        let cases = [
            (dec!(24), reading(TODAY(), 6, 0, dec!(6))),
            (dec!(0), reading(TODAY(), 13, 0, dec!(0))),
            (dec!(24), reading(TODAY(), 0, 0, dec!(0))),
        ];
        for (avg, r) in cases {
            let c = today_chart(&week_paying(avg), Readings::Read(vec![r]), Vec::new(), Surface::Rewards);
            let t = today_of(&c);
            assert!(t.chip.is_none(), "{avg} {r:?}");
            assert_eq!(t.total_note, "on pace", "{avg} {r:?}");
        }
    }

    /// Where a day's line is drawn as a gap (two readings more than
    /// `GAP_AFTER` apart) the readout says no samples for it: no total is
    /// held into it. After the day's last reading it is held as long as a
    /// reading is (`GAP_AFTER`).
    #[test]
    fn the_readout_holds_no_value_where_a_line_is_drawn_as_a_gap() {
        let back = TODAY() - Duration::days(1);
        let prior = vec![(back, vec![reading(back, 6, 0, dec!(1)), reading(back, 8, 0, dec!(2))])];
        let today = vec![
            reading(TODAY(), 6, 0, dec!(0.5)),
            reading(TODAY(), 6, 2, dec!(0.75)),
            reading(TODAY(), 8, 0, dec!(1.25)),
            reading(TODAY(), 8, 2, dec!(1.5)),
        ];
        for surface in [Surface::Rewards, Surface::Overview] {
            let c = today_chart(&week_paying(dec!(24)), Readings::Read(today.clone()), prior.clone(), surface);
            let svg = today_svg(&c);
            assert_eq!(point_attr(svg, "06:00 UTC", "prior"), "Tue, Dec 15 · $1.00", "{surface:?}: at its reading");
            assert_eq!(point_attr(svg, "06:02 UTC", "prior"), "Tue, Dec 15 · no samples", "{surface:?}: in its gap");
            assert_eq!(point_attr(svg, "08:00 UTC", "prior"), "Tue, Dec 15 · $2.00", "{surface:?}");
            assert_eq!(point_attr(svg, "Today so far · 08:02 UTC", "prior"), "Tue, Dec 15 · $2.00", "{surface:?}");
            // Today's own gap reads as one, never as a held total.
            assert_eq!(point_attr(svg, "06:02 – 08:00 UTC", "value"), "No samples", "{surface:?}");
            assert_eq!(point_attr(svg, "06:02 – 08:00 UTC", "prior"), "Tue, Dec 15 · no samples", "{surface:?}");
        }
    }

    fn read_at(readings: Vec<Sample>, at: DateTime<Utc>) -> TodayRead {
        TodayRead {
            input: TodayInput { readings: Readings::Read(readings), prior: Vec::new() },
            at,
            unreadable: Vec::new(),
        }
    }

    /// A latest reading older than `GAP_AFTER` when the page is drawn (the
    /// bot stopped, or the sampler backs off) is the last reading, not Now:
    /// the stretch since is no samples up to now, where the future begins.
    #[test]
    fn a_reading_older_than_the_gap_is_the_last_reading_not_now() {
        let samples = vec![reading(TODAY(), 9, 0, dec!(1)), reading(TODAY(), 9, 1, dec!(1.5))];
        let draw = |at: DateTime<Utc>, surface| {
            let read = read_at(samples.clone(), at);
            chart_with_readings(&week_paying(dec!(24)), LAST(), surface, None, Some(&read))
        };
        for surface in [Surface::Rewards, Surface::Overview] {
            let c = draw(at_on(TODAY(), 9, 4), surface);
            assert_eq!(today_svg(&c).matches("data-kind=\"now\"").count(), 1, "{surface:?}: 3 minutes on, still Now");
            assert!(today_of(&c).legend.latest);
            let c = draw(at_on(TODAY(), 11, 1) + Duration::seconds(30), surface);
            let svg = today_svg(&c);
            assert!(!svg.contains("data-kind=\"now\"") && !svg.contains("rc-now-line"), "{surface:?}: {svg}");
            assert_eq!(point_attr(svg, "Last reading · 09:01 UTC", "value"), "$1.50");
            assert_eq!(point_attr(svg, "Last reading · 09:01 UTC", "kind"), "last");
            assert_eq!(point_attr(svg, "09:01 – 11:01 UTC", "value"), "No samples");
            assert_eq!(point_attr(svg, "09:01 – 11:01 UTC", "kind"), "gap");
            let now_x = 661.0 / 1440.0;
            assert_eq!(class_attr(svg, "rc-future", "x").as_deref(), Some(format!("{:.3}%", now_x * 100.0).as_str()));
            let gaps = class_attr(svg, "rc-gap", "d").unwrap();
            assert!(gaps.contains(&format!("L{:.1} ", now_x * 1000.0)), "the dotted stretch runs to now: {gaps}");
            assert!(svg.contains(">$1.50</text>"), "the dot keeps its amount: {svg}");
            let t = today_of(&c);
            assert!(!t.legend.latest && t.legend.gaps, "{surface:?}");
            assert_eq!(t.legend.last_reading.as_deref(), Some("09:01"));
            assert!(!t.plots[0].plot.valuetext.contains("Provisional"), "{}", t.plots[0].plot.valuetext);
            assert!(!t.plots[0].plot.aria_label.contains("Now"), "{}", t.plots[0].plot.aria_label);
        }
        // Stale, the key moves with the minute; fresh, with the readings alone.
        let key = |at| read_at(samples.clone(), at).key(TODAY());
        assert_eq!(key(at_on(TODAY(), 9, 4)), samples_key(&Readings::Read(samples.clone()), TODAY()));
        assert_eq!(key(at_on(TODAY(), 11, 1)), key(at_on(TODAY(), 11, 1) + Duration::seconds(59)));
        assert_ne!(key(at_on(TODAY(), 11, 1)), key(at_on(TODAY(), 11, 2)));
        assert_eq!(read_at(Vec::new(), at_on(TODAY(), 11, 1)).key(TODAY()), "none", "nothing to go stale");
        // Read once the day is over: the stretch runs to 24:00, nothing is future.
        let c = draw(at_on(TODAY() + Duration::days(1), 0, 5), Surface::Rewards);
        assert_eq!(point_attr(today_svg(&c), "09:01 – 24:00 UTC", "value"), "No samples");
        assert!(!today_svg(&c).contains("rc-future"), "{}", today_svg(&c));
    }

    // ── Today: review round 2 ─────────────────────────────────────────────

    /// While app.js hides Today's latest reading (the page's UTC day is
    /// ahead of the plot's), the plot's label promises no Now point; with
    /// nothing else to read it describes a picture.
    #[test]
    fn todays_plot_has_a_label_for_while_its_latest_reading_hides() {
        let several = minutes(TODAY(), 0, 20, &|m| Decimal::from(m));
        let one = vec![reading(TODAY(), 0, 0, dec!(0.25))];
        for surface in [Surface::Rewards, Surface::Overview] {
            let c = today_chart(&week_paying(dec!(24)), Readings::Read(several.clone()), Vec::new(), surface);
            let p = &today_of(&c).plots[0].plot;
            assert!(p.aria_label.contains("Now"), "{}", p.aria_label);
            assert_eq!(p.label_without_now.as_deref(), Some(keyboard_hint("Accrued today", "Dec 16").as_str()));
            let c = today_chart(&week_paying(dec!(24)), Readings::Read(one.clone()), Vec::new(), surface);
            let p = &today_of(&c).plots[0].plot;
            assert_eq!(p.points, 1, "the latest reading alone: {surface:?}");
            assert_eq!(p.label_without_now.as_deref(), Some("Accrued today in UTC, Dec 16."), "{surface:?}");
            let c = today_chart(&week_paying(dec!(24)), Readings::Read(Vec::new()), Vec::new(), surface);
            assert_eq!(today_of(&c).plots[0].plot.label_without_now, None, "nothing hides before the first reading");
        }
        // Stale, the last reading and the stretch since hide the same way.
        let read = read_at(several.clone(), at_on(TODAY(), 9, 0));
        let c = chart_with_readings(&week_paying(dec!(24)), LAST(), Surface::Rewards, None, Some(&read));
        let p = &today_of(&c).plots[0].plot;
        assert!(p.aria_label.contains("No readings since 00:20"), "{}", p.aria_label);
        assert_eq!(p.label_without_now.as_deref(), Some(keyboard_hint("Accrued today", "Dec 16").as_str()));
        assert_eq!(today_svg(&c).matches("<g data-rc-today-now><circle").count(), 2, "{}", today_svg(&c));
        let read = read_at(one.clone(), at_on(TODAY(), 9, 0));
        let c = chart_with_readings(&week_paying(dec!(24)), LAST(), Surface::Rewards, None, Some(&read));
        assert_eq!(today_of(&c).plots[0].plot.label_without_now.as_deref(), Some("Accrued today in UTC, Dec 16."));
    }

    /// Stale, the headline names the last reading on both surfaces (the
    /// card has no legend to say it).
    #[test]
    fn a_stale_headline_names_the_last_reading() {
        let samples = vec![reading(TODAY(), 9, 0, dec!(1)), reading(TODAY(), 9, 1, dec!(1.5))];
        for surface in [Surface::Rewards, Surface::Overview] {
            let draw = |at| {
                let read = read_at(samples.clone(), at);
                chart_with_readings(&week_paying(dec!(24)), LAST(), surface, None, Some(&read))
            };
            assert_eq!(today_of(&draw(at_on(TODAY(), 9, 2))).kicker, "Accrued · 09:01 UTC", "{surface:?}");
            assert_eq!(today_of(&draw(at_on(TODAY(), 11, 0))).kicker, "Last reading · 09:01 UTC", "{surface:?}");
        }
    }

    // ── Today: Now's label ────────────────────────────────────────────────

    /// Today's labels over its latest reading (Now's class): each one's size
    /// ("n" or "w" when it shows at one size only) and text.
    fn now_labels(svg: &str) -> Vec<(String, String)> {
        svg.split("<text class=\"rc-value rc-mint")
            .skip(1)
            .map(|t| {
                let fit = t.split('"').next().unwrap().trim().to_string();
                (fit, t.split_once('>').unwrap().1.split("</text>").next().unwrap().to_string())
            })
            .collect()
    }

    /// Like every other range, Today labels its latest reading with the
    /// amount, fresh (Now) or stale (the last reading); its time is in the
    /// headline.
    #[test]
    fn todays_latest_reading_is_labelled_with_its_amount() {
        let samples = vec![reading(TODAY(), 16, 8, dec!(30.5)), reading(TODAY(), 16, 9, dec!(30.86))];
        for surface in [Surface::Rewards, Surface::Overview] {
            let c = today_chart(&week_paying(dec!(46.21)), Readings::Read(samples.clone()), Vec::new(), surface);
            let ls = now_labels(today_svg(&c));
            assert!(!ls.is_empty() && ls.iter().all(|(_, t)| t == "$30.86"), "{surface:?}: {ls:?}");
            assert_eq!(today_of(&c).kicker, "Accrued · 16:09 UTC", "{surface:?}");
            let read = read_at(samples.clone(), at_on(TODAY(), 18, 30));
            let c = chart_with_readings(&week_paying(dec!(46.21)), LAST(), surface, None, Some(&read));
            let ls = now_labels(today_svg(&c));
            assert!(!ls.is_empty() && ls.iter().all(|(_, t)| t == "$30.86"), "{surface:?} stale: {ls:?}");
            assert_eq!(today_of(&c).kicker, "Last reading · 16:09 UTC", "{surface:?}");
        }
    }

    /// Long amounts on Now's label, fresh and stale, wherever the latest
    /// reading is and whatever the pace: on both surfaces, at every size and
    /// width, it stays inside the plot and clear of the pace's end label.
    #[test]
    fn todays_amount_label_stays_inside_and_clear_at_every_size() {
        let day = TODAY();
        let up_to = |top: Decimal, last: u32| move |m: u32| top * Decimal::from(m) / Decimal::from(last);
        let shapes: Vec<(&str, Vec<Sample>)> = vec![
            ("first minutes", minutes(day, 0, 2, &|_| dec!(12345.67))),
            ("to noon", minutes(day, 0, 720, &up_to(dec!(12345.67), 720))),
            ("to 16:09", minutes(day, 0, 969, &up_to(dec!(12345.67), 969))),
            ("last minutes", minutes(day, 1430, 1439, &|_| dec!(12345.67))),
            ("a million", minutes(day, 0, 800, &up_to(dec!(1234567.89), 800))),
            ("negative", minutes(day, 0, 600, &|_| dec!(-12345.67))),
        ];
        let mut failures = Vec::new();
        for (name, samples) in shapes {
            let (last, amount) = samples.last().map(|s| (s.at, dollars(s.total))).unwrap();
            for avg in [dec!(0), dec!(46.21), dec!(12345.67), dec!(98765.43), dec!(-3)] {
                for surface in [Surface::Rewards, Surface::Overview] {
                    for (stale, at) in [(false, last + Duration::minutes(1)), (true, last + Duration::minutes(150))] {
                        let read = read_at(samples.clone(), at);
                        let c = chart_with_readings(&week_paying(avg), LAST(), surface, None, Some(&read));
                        let p = &today_of(&c).plots[0].plot;
                        let ls = labels(&p.svg);
                        for (fit, _, heights) in sizes(surface) {
                            let shown: Vec<&Label> = ls.iter().filter(|l| l.fit.is_empty() || l.fit == fit).collect();
                            let at = format!("{name} avg={avg} stale={stale} {surface:?} {fit}");
                            if !shown.iter().any(|l| l.text == amount) {
                                failures.push(format!("{at}: no amount label: {ls:?}"));
                            }
                            let narrowest = drawing_min(surface, fit, p);
                            for &(h, room) in &heights {
                                for w in [narrowest, narrowest + 100.0, narrowest + 400.0, narrowest + 1200.0] {
                                    let boxes: Vec<_> =
                                        shown.iter().map(|l| (l.text.clone(), label_box(l, 0.0, w, h))).collect();
                                    for (text, b) in &boxes {
                                        if b.1 < -room || b.3 > h || b.0 < 0.0 || b.2 > w {
                                            failures.push(format!("{at} h={h} w={w}: {text} leaves the plot: {b:?}"));
                                        }
                                    }
                                    for (i, a) in boxes.iter().enumerate() {
                                        for b in &boxes[i + 1..] {
                                            if overlap(a.1, b.1) {
                                                failures.push(format!("{at} h={h} w={w}: {} and {} overlap", a.0, b.0));
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        assert!(
            failures.is_empty(),
            "{} failures, e.g.:\n{}",
            failures.len(),
            failures[..failures.len().min(25)].join("\n")
        );
    }
}

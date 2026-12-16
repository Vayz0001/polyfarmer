//! The rewards charts (7D, 30D and All) on the Rewards page and the Overview
//! card. Days are UTC earned days ending yesterday: today is not paid until
//! after midnight UTC, so it never enters a paid total. Money stays `Decimal`;
//! `f64` is only for drawing coordinates.

use std::collections::BTreeMap;

use chrono::{Datelike, Duration, NaiveDate};
use rust_decimal::prelude::ToPrimitive;
use rust_decimal::Decimal;

use crate::rewards::portfolio::DailyPayout;

/// Up to this many days of history the All view plots each day; past it, it
/// plots seven-day totals.
const DAILY_UP_TO: usize = 90;
/// How many prior weeks the 7D view can compare with.
pub(super) const MAX_PRIOR_WEEKS: usize = 4;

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
}

impl History {
    /// The payouts earned on or before `last`; later ones (today, before it is
    /// over) are left out of every total.
    pub fn new(payouts: &[DailyPayout], last: NaiveDate) -> Self {
        let mut by_day = BTreeMap::new();
        for p in payouts.iter().filter(|p| p.earned_day <= last) {
            *by_day.entry(p.earned_day).or_insert(Decimal::ZERO) += p.amount;
        }
        let first = by_day.keys().next().copied();
        History { by_day, first, last }
    }

    fn on(&self, date: NaiveDate) -> Day {
        let amount = match self.first {
            Some(first) if date >= first && date <= self.last => {
                Some(self.by_day.get(&date).copied().unwrap_or_default())
            }
            _ => None,
        };
        Day { date, amount }
    }

    /// The `days` days ending on `end`, oldest first.
    fn window(&self, days: i64, end: NaiveDate) -> Vec<Day> {
        (0..days).rev().map(|i| self.on(end - Duration::days(i))).collect()
    }
}

/// The paid total of `days` (no data counts as nothing).
fn total(days: &[Day]) -> Decimal {
    days.iter().filter_map(|d| d.amount).sum()
}

/// The earliest day that paid the most, if any day paid anything.
fn best(days: &[Day]) -> Option<Paid> {
    let mut top: Option<Paid> = None;
    for d in days {
        if let Some(amount) = d.amount {
            if amount > Decimal::ZERO && top.is_none_or(|t| amount > t.amount) {
                top = Some(Paid { date: d.date, amount });
            }
        }
    }
    top
}

/// What a range of days paid on average, over the days with data.
fn average(days: &[Day]) -> Option<Decimal> {
    let covered = days.iter().filter(|d| d.amount.is_some()).count();
    (covered > 0).then(|| total(days) / Decimal::from(covered))
}

/// The 7D view: the last seven days and up to [`MAX_PRIOR_WEEKS`] weeks before
/// them, each aligned day by day with the current week.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Week {
    pub days: Vec<Day>,
    /// Prior weeks, newest first; only weeks with some data, at most four.
    pub prior: Vec<Vec<Day>>,
    pub total: Decimal,
    pub average: Option<Decimal>,
    pub best: Option<Paid>,
    /// Percent change against the week before, when that week is fully
    /// covered and paid something.
    pub change: Option<Decimal>,
}

pub(super) fn week(h: &History) -> Week {
    let days = h.window(7, h.last);
    let prior: Vec<Vec<Day>> = (1..=MAX_PRIOR_WEEKS as i64)
        .map(|k| h.window(7, h.last - Duration::days(7 * k)))
        .take_while(|w| w.iter().any(|d| d.amount.is_some()))
        .collect();
    let total = total(&days);
    let change = prior.first().filter(|w| w.iter().all(|d| d.amount.is_some())).and_then(|w| {
        let before = self::total(w);
        (before > Decimal::ZERO).then(|| (total - before) / before * Decimal::ONE_HUNDRED)
    });
    Week { average: average(&days), best: best(&days), days, prior, total, change }
}

/// The 30D view: the last thirty days.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Month {
    pub days: Vec<Day>,
    pub total: Decimal,
    pub average: Option<Decimal>,
    pub best: Option<Paid>,
}

pub(super) fn month(h: &History) -> Month {
    let days = h.window(30, h.last);
    Month { total: total(&days), average: average(&days), best: best(&days), days }
}

/// One point of the All view: a day, or seven days ending on `end`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Period {
    pub start: NaiveDate,
    pub end: NaiveDate,
    pub amount: Decimal,
    /// The period's best day (its first day when nothing was paid).
    pub top: Paid,
}

/// The All view: every day since the first payout, by day up to
/// [`DAILY_UP_TO`] days, then as seven-day totals.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct AllTime {
    pub periods: Vec<Period>,
    pub weekly: bool,
    pub first: NaiveDate,
    pub last: NaiveDate,
    /// Days from the first payout to the last day, both included.
    pub days: usize,
    pub total: Decimal,
    pub best_day: Option<Paid>,
    /// The best full seven days, aligned like the weekly totals.
    pub best_week: Option<Period>,
}

/// `None` before the first payout.
pub(super) fn all_time(h: &History) -> Option<AllTime> {
    let first = h.first?;
    let span = (h.last - first).num_days() + 1;
    let days = h.window(span, h.last);
    let weekly = days.len() > DAILY_UP_TO;
    // Weeks end on the last day, so the last point is the 7D total; the first
    // week holds what is left over.
    let lead = match days.len() % 7 {
        0 => 7,
        n => n,
    };
    let weeks = std::iter::once(&days[..lead.min(days.len())]).chain(days[lead.min(days.len())..].chunks(7));
    let mut best_week: Option<Period> = None;
    let mut weekly_periods = Vec::new();
    for w in weeks.filter(|w| !w.is_empty()) {
        let p = period(w);
        if w.len() == 7 && best_week.is_none_or(|b| p.amount > b.amount) {
            best_week = Some(p);
        }
        weekly_periods.push(p);
    }
    let periods = if weekly { weekly_periods } else { days.iter().map(|d| period(std::slice::from_ref(d))).collect() };
    Some(AllTime {
        periods,
        weekly,
        first,
        last: h.last,
        days: days.len(),
        total: total(&days),
        best_day: best(&days),
        best_week,
    })
}

/// `days` (not empty) as one period.
fn period(days: &[Day]) -> Period {
    let start = days.first().map_or(NaiveDate::MIN, |d| d.date);
    let end = days.last().map_or(NaiveDate::MIN, |d| d.date);
    let top = best(days).unwrap_or(Paid { date: start, amount: Decimal::ZERO });
    Period { start, end, amount: total(days), top }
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

// ── Drawing ─────────────────────────────────────────────────────────────────
//
// Each plot is an SVG whose marks sit at percentages of the plot box, so it
// fits any width without a script: circles and text keep their size, and the
// curves live in a nested 1000×1000 box stretched to fit, with strokes that
// don't scale. app.js only reads the points (`.rc-pt`) for the scrub readout.

/// Space above the top gridline, in percent of the plot height.
const TOP_PAD: f64 = 4.0;

/// Where the chart is shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Surface {
    /// The Rewards page: axis labels, the Now lane and prior weeks.
    Rewards,
    /// The Overview card: compact, stats under the plot, its own table.
    Overview,
}

/// The rewards chart: one view per range, 7D first (the default).
#[derive(Default)]
pub(super) struct Chart {
    /// The browser keeps the last range picked per surface under this name.
    pub surface: &'static str,
    pub mini: bool,
    /// No payout yet: one message instead of the views.
    pub empty: bool,
    pub views: Vec<View>,
}

/// One range: its headline, plot, legend and (Overview) table.
pub(super) struct View {
    /// "7", "30" or "all", as the switch names it.
    pub key: &'static str,
    pub title: &'static str,
    pub kicker: String,
    pub total: String,
    pub chip: Option<Chip>,
    pub total_note: String,
    pub stats: Vec<Stat>,
    pub plot: Plot,
    pub legend: Legend,
    pub table: Table,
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
    pub points: usize,
    /// What a screen reader hears before any key is pressed: the last point.
    pub valuetext: String,
}

/// The legend under the plot (Rewards page).
#[derive(Default)]
pub(super) struct Legend {
    /// The solid line's label (7D, All), or the earlier bars' label (30D).
    pub main: String,
    /// 30D: the latest seven days are drawn wider and lighter.
    pub bars: bool,
    /// 7D: each prior week's dates, newest first.
    pub prior: Vec<String>,
    pub now: bool,
}

/// The Overview's "Show as table" for one range.
#[derive(Default)]
pub(super) struct Table {
    /// The first column's heading; the second is "Paid".
    pub first: &'static str,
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
    let s = dollars(v);
    if v.fract().is_zero() {
        s.trim_end_matches(".00").to_string()
    } else {
        s
    }
}

/// The gridline step: four steps of 1, 2, 2.5 or 5 × a power of ten reach `max`.
fn grid_step(max: Decimal) -> Decimal {
    let raw = max / Decimal::from(4);
    if raw <= Decimal::ZERO {
        return Decimal::ONE;
    }
    let mut magnitude = Decimal::new(1, 2);
    for _ in 0..24 {
        for c in [Decimal::ONE, Decimal::TWO, Decimal::new(25, 1), Decimal::from(5)] {
            if c * magnitude >= raw {
                return c * magnitude;
            }
        }
        magnitude *= Decimal::TEN;
    }
    raw
}

/// Vertical scale: the top gridline and a point's height in percent.
struct Scale {
    step: Decimal,
}

impl Scale {
    fn new(max: Decimal) -> Self {
        Scale { step: grid_step(max) }
    }

    fn top(&self) -> Decimal {
        self.step * Decimal::from(4)
    }

    fn y(&self, v: Decimal) -> f64 {
        let f = (v / self.top()).to_f64().unwrap_or(0.0).clamp(0.0, 1.0);
        TOP_PAD + (1.0 - f) * (100.0 - TOP_PAD)
    }

    /// Gridlines: all five labelled in dollars, five unlabelled (`Grid::Lines`),
    /// or the base and middle ones (`Grid::Mini`).
    fn grid(&self, grid: Grid) -> String {
        let mini = grid == Grid::Mini;
        let mut s = String::from("<g class=\"rc-grid\">");
        for k in (0..=4).filter(|k| !mini || *k == 0 || *k == 2) {
            let v = self.step * Decimal::from(k);
            let y = self.y(v);
            let class = if k == 0 { "rc-base" } else { "rc-gl" };
            s += &format!("<line class=\"{class}\" x1=\"0\" x2=\"100%\" y1=\"{y:.2}%\" y2=\"{y:.2}%\"/>");
            if grid == Grid::Labelled {
                s += &format!(
                    "<text class=\"rc-axis\" x=\"-10\" y=\"{y:.2}%\" dy=\"4\" text-anchor=\"end\">{}</text>",
                    axis_label(v)
                );
            }
        }
        s + "</g>"
    }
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
    /// One readout line per prior week ("" where that day has no data).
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

/// The paid line with its fading fill, plus dashed `prior` lines behind it.
fn line_marks(id: &str, pts: &[(f64, f64)], prior: &[Vec<(f64, f64)>]) -> String {
    let mut s = format!(
        "<svg class=\"rc-curves\" viewBox=\"0 0 1000 1000\" preserveAspectRatio=\"none\" width=\"100%\" height=\"100%\">\
         <defs><linearGradient id=\"{id}\" x1=\"0\" y1=\"0\" x2=\"0\" y2=\"1\">\
         <stop offset=\"0\" class=\"rc-shade-top\"/><stop offset=\"1\" class=\"rc-shade-end\"/></linearGradient></defs>"
    );
    for (k, w) in prior.iter().enumerate().filter(|(_, w)| w.len() > 1) {
        let off = if k == 0 { "" } else { " rc-off" };
        s += &format!(
            "<path class=\"rc-prior p{}{off}\" data-week=\"{}\" d=\"{}\" vector-effect=\"non-scaling-stroke\"/>",
            k + 1,
            k + 1,
            curve(w)
        );
    }
    if let (Some(first), Some(last), true) = (pts.first(), pts.last(), pts.len() > 1) {
        let d = curve(pts);
        s += &format!(
            "<path class=\"rc-fill\" fill=\"url(#{id})\" d=\"{d}L{:.1} 1000L{:.1} 1000Z\"/>",
            last.0 * 10.0,
            first.0 * 10.0
        );
        s += &format!("<path class=\"rc-line\" d=\"{d}\" vector-effect=\"non-scaling-stroke\"/>");
    }
    s + "</svg>"
}

/// A value label above the point at `x`, `y`, kept inside the plot at the ends.
fn value_label(x: f64, y: f64, text: &str, class: &str) -> String {
    let anchor = if x < 6.0 {
        "start"
    } else if x > 94.0 {
        "end"
    } else {
        "middle"
    };
    format!(
        "<text class=\"rc-value{class}\" x=\"{x:.3}%\" y=\"{y:.3}%\" dy=\"-12\" text-anchor=\"{anchor}\">{}</text>",
        esc(text)
    )
}

/// A date under the plot. `fit`: "" for every width, "w" wide only, "n" narrow only.
fn tick(x: f64, text: &str, anchor: &str, fit: &str) -> String {
    let class = if fit.is_empty() { "rc-tick".to_string() } else { format!("rc-tick {fit}") };
    format!("<text class=\"{class}\" x=\"{x:.3}%\" y=\"100%\" dy=\"21\" text-anchor=\"{anchor}\">{text}</text>")
}

fn day_name(d: NaiveDate) -> String {
    d.format("%a, %b %-d").to_string()
}

fn svg(class: &str, body: &str) -> String {
    format!("<svg class=\"{class}\" aria-hidden=\"true\" focusable=\"false\">{body}</svg>")
}

/// "Prior week $20.69", "2 weeks ago $15.00"…
fn prior_text(k: usize, amount: Decimal) -> String {
    match k {
        0 => format!("Prior week {}", dollars(amount)),
        k => format!("{} weeks ago {}", k + 1, dollars(amount)),
    }
}

fn keyboard_hint(unit: &str, span: &str) -> String {
    format!("{unit} payouts in UTC, {span}. Use the left and right arrow keys to read each amount.")
}

/// The 7D plot: the week's line, prior weeks dashed (Rewards), and today so
/// far in its own lane, never joined to the paid line.
fn week_plot(w: &Week, surface: Surface, now: Option<(NaiveDate, Decimal)>) -> Plot {
    let mini = surface == Surface::Overview;
    let prior_shown: &[Vec<Day>] = if mini { &[] } else { &w.prior };
    let max = w
        .days
        .iter()
        .chain(prior_shown.iter().flatten())
        .filter_map(|d| d.amount)
        .chain(now.map(|(_, v)| v))
        .max()
        .unwrap_or_default();
    let scale = Scale::new(max);
    let x = |i: usize| i as f64 / 6.0 * 100.0;
    let points: Vec<Point> = w
        .days
        .iter()
        .enumerate()
        .filter_map(|(i, d)| {
            let amount = d.amount?;
            Some(Point {
                x: x(i),
                y: scale.y(amount),
                name: day_name(d.date),
                value: dollars(amount),
                note: "Paid · UTC".into(),
                prior: w
                    .prior
                    .iter()
                    .enumerate()
                    .map(|(k, pw)| pw[i].amount.map(|v| prior_text(k, v)).unwrap_or_default())
                    .collect(),
                kind: "paid",
            })
        })
        .collect();
    let line: Vec<(f64, f64)> = points.iter().map(|p| (p.x, p.y)).collect();
    let prior: Vec<Vec<(f64, f64)>> = prior_shown
        .iter()
        .map(|pw| pw.iter().enumerate().filter_map(|(i, d)| d.amount.map(|v| (x(i), scale.y(v)))).collect())
        .collect();
    let mut body =
        scale.grid(Grid::of(mini)) + &line_marks(&format!("rc-shade-{}-7", surface_key(surface)), &line, &prior);
    if let Some(b) = w.best {
        if let Some(p) = points.iter().find(|p| p.name == day_name(b.date)) {
            body += &value_label(p.x, p.y, &p.value, "");
        }
    }
    let r = if mini { 3.0 } else { 4.0 };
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
    for (i, d) in w.days.iter().enumerate() {
        let wide = d.date.format("%b %-d").to_string();
        if mini {
            body += &tick(x(i), &wide, "middle", "");
        } else {
            body += &tick(x(i), &wide, "middle", "w");
            body += &tick(x(i), &d.date.format("%-d").to_string(), "middle", "n");
        }
    }

    let span = span_label(w.days[0].date, w.days[6].date);
    let mut aria_label = keyboard_hint("Daily", &span);
    let mut lane = None;
    let mut last_text = points.last().map(Point::text);
    if let (false, Some((date, amount))) = (mini, now) {
        let now_point = Point {
            x: 62.0,
            y: scale.y(amount),
            name: format!("Today so far · {}", date.format("%b %-d")),
            value: dollars(amount),
            note: "Accrued, not paid yet · provisional".into(),
            prior: Vec::new(),
            kind: "now",
        };
        let ring = format!("<circle class=\"rc-ring\" cx=\"62%\" cy=\"{y:.3}%\" r=\"10\"/>", y = now_point.y);
        let lane_body = format!(
            "{grid}<rect class=\"rc-lane-bg\" x=\"24%\" y=\"0\" width=\"76%\" height=\"100%\"/>\
             <line class=\"rc-split\" x1=\"24%\" x2=\"24%\" y1=\"0\" y2=\"100%\"/>{ring}{dot}{label}\
             <text class=\"rc-tick rc-mint\" x=\"62%\" y=\"100%\" dy=\"21\" text-anchor=\"middle\">Now</text>",
            grid = scale.grid(Grid::Lines),
            dot = now_point.circle(6.0, "rc-now"),
            label = value_label(62.0, now_point.y, &now_point.value, " rc-mint").replace("dy=\"-12\"", "dy=\"-17\""),
        );
        aria_label += " The last point, Now, is today so far: provisional, not paid yet.";
        last_text = Some(now_point.text());
        lane = Some(svg("rc-lane", &lane_body));
    }
    Plot {
        svg: svg("rc-svg", &body),
        points: points.len() + usize::from(lane.is_some()),
        lane,
        bars: false,
        aria_label,
        valuetext: last_text.unwrap_or_default(),
    }
}

/// The 30D plot: quiet bars, the latest seven wider and lighter after a divider.
fn month_plot(m: &Month, surface: Surface) -> Plot {
    let mini = surface == Surface::Overview;
    let scale = Scale::new(m.days.iter().filter_map(|d| d.amount).max().unwrap_or_default());
    let n = m.days.len();
    let slot = 100.0 / n as f64;
    let split = n.saturating_sub(7);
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
        if amount > Decimal::ZERO {
            let w = slot * if recent { 0.74 } else { 0.56 };
            body += &format!(
                "<rect class=\"rc-bar{}\" x=\"{:.3}%\" y=\"{y:.3}%\" width=\"{w:.3}%\" height=\"{:.3}%\" rx=\"2\"/>",
                if recent { " recent" } else { "" },
                x - w / 2.0,
                100.0 - y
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
    const WIDE: [usize; 9] = [0, 4, 8, 12, 15, 19, 23, 26, 29];
    const NARROW: [usize; 5] = [0, 7, 15, 22, 29];
    for (i, d) in m.days.iter().enumerate() {
        let fit = match (WIDE.contains(&i), NARROW.contains(&i), mini) {
            (_, true, true) | (true, true, false) => "",
            (true, false, false) => "w",
            (false, true, false) => "n",
            _ => continue,
        };
        let anchor = if i == 0 {
            "start"
        } else if i == n - 1 {
            "end"
        } else {
            "middle"
        };
        body += &tick(slot * (i as f64 + 0.5), &d.date.format("%b %-d").to_string(), anchor, fit);
    }
    let span = span_label(m.days[0].date, m.days[n - 1].date);
    Plot {
        svg: svg("rc-svg", &body),
        lane: None,
        bars: true,
        aria_label: keyboard_hint("Daily", &span),
        points: points.len(),
        valuetext: points.last().map(Point::text).unwrap_or_default(),
    }
}

/// The All plot: every day, or seven-day totals past [`DAILY_UP_TO`] days.
fn all_plot(a: &AllTime, surface: Surface) -> Plot {
    let mini = surface == Surface::Overview;
    let peak = a.periods.iter().fold(None::<&Period>, |top, p| match top {
        Some(t) if t.amount >= p.amount => Some(t),
        _ => Some(p),
    });
    let scale = Scale::new(peak.map_or(Decimal::ZERO, |p| p.amount));
    let n = a.periods.len();
    let x = |i: usize| if n < 2 { 50.0 } else { i as f64 / (n - 1) as f64 * 100.0 };
    let points: Vec<Point> = a
        .periods
        .iter()
        .enumerate()
        .map(|(i, p)| Point {
            x: x(i),
            y: scale.y(p.amount),
            name: if a.weekly { span_label(p.start, p.end) } else { day_name(p.start) },
            value: dollars(p.amount),
            note: if a.weekly && p.top.amount > Decimal::ZERO {
                format!("Best: {} · {}", p.top.date.format("%b %-d"), dollars(p.top.amount))
            } else {
                "Paid · UTC".into()
            },
            prior: Vec::new(),
            kind: "paid",
        })
        .collect();
    let line: Vec<(f64, f64)> = points.iter().map(|p| (p.x, p.y)).collect();
    let mut body =
        scale.grid(Grid::of(mini)) + &line_marks(&format!("rc-shade-{}-all", surface_key(surface)), &line, &[]);
    for p in &points {
        body += &p.circle(0.0, "");
    }
    if let Some(i) = peak.and_then(|pk| a.periods.iter().position(|p| std::ptr::eq(p, pk))) {
        let p = &points[i];
        body += &format!("<circle class=\"rc-peak\" cx=\"{:.3}%\" cy=\"{:.3}%\" r=\"4\"/>", p.x, p.y);
        body += &value_label(p.x, p.y, &p.value, "");
    }
    if let Some(p) = points.last() {
        body += &format!("<circle class=\"rc-end\" cx=\"{:.3}%\" cy=\"{:.3}%\" r=\"5\"/>", p.x, p.y);
    }
    let long = a.days >= 365;
    let label = |p: &Period| {
        if a.weekly && long {
            p.end.format("%b %Y").to_string()
        } else {
            p.end.format("%b %-d").to_string()
        }
    };
    let picks = |intervals: usize| -> Vec<usize> {
        let k = intervals.min(n.saturating_sub(1));
        if k == 0 {
            return vec![0];
        }
        (0..=k).map(|j| ((j * (n - 1)) as f64 / k as f64).round() as usize).collect()
    };
    let wide = picks(9);
    let narrow = picks(if long { 3 } else { 4 });
    for (i, p) in a.periods.iter().enumerate() {
        let fit = match (wide.contains(&i), narrow.contains(&i), mini) {
            (_, true, true) | (true, true, false) => "",
            (true, false, false) => "w",
            (false, true, false) => "n",
            _ => continue,
        };
        let anchor = if n < 2 {
            "middle"
        } else if i == 0 {
            "start"
        } else if i == n - 1 {
            "end"
        } else {
            "middle"
        };
        body += &tick(x(i), &label(p), anchor, fit);
    }
    let unit = if a.weekly { "Weekly" } else { "Daily" };
    Plot {
        svg: svg("rc-svg", &body),
        lane: None,
        bars: false,
        aria_label: keyboard_hint(unit, &span_label(a.first, a.last)),
        points: points.len(),
        valuetext: points.last().map(Point::text).unwrap_or_default(),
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

fn best_stat(label: &str, best: Option<Paid>) -> Stat {
    match best {
        Some(b) => stat(format!("{label} · {}", b.date.format("%b %-d")), dollars(b.amount)),
        None => stat(label, "—".into()),
    }
}

fn average_stat(label: &str, average: Option<Decimal>) -> Stat {
    stat(label, average.map_or("—".into(), dollars))
}

/// Newest first, days with data only.
fn day_rows(days: &[Day], extra: impl Fn(usize) -> String) -> Vec<TableRow> {
    days.iter()
        .enumerate()
        .rev()
        .filter_map(|(i, d)| d.amount.map(|v| TableRow { name: day_name(d.date), value: dollars(v), extra: extra(i) }))
        .collect()
}

/// "+151.9%" or "−12.5%" against the prior week.
fn chip(change: Decimal) -> Chip {
    let pct = change.round_dp_with_strategy(1, rust_decimal::RoundingStrategy::MidpointAwayFromZero);
    let up = pct >= Decimal::ZERO;
    let abs = format!("{:.1}", pct.abs());
    Chip { text: if up { format!("+{abs}%") } else { format!("−{abs}%") }, up }
}

/// The chart for `payouts` up to `last` (yesterday). `now`, today so far, is
/// drawn on the Rewards page's 7D view only, apart from every paid total.
pub(super) fn chart(
    payouts: &[DailyPayout],
    last: NaiveDate,
    surface: Surface,
    now: Option<(NaiveDate, Decimal)>,
) -> Chart {
    let h = History::new(payouts, last);
    let mini = surface == Surface::Overview;
    let Some(all) = all_time(&h) else {
        return Chart { surface: surface_key(surface), mini, empty: true, views: Vec::new() };
    };
    let w = week(&h);
    let m = month(&h);
    let yesterday = || dollars(w.days[6].amount.unwrap_or_default());

    let week_span = span_label(w.days[0].date, w.days[6].date);
    let week_view = View {
        key: "7",
        title: "Daily payouts",
        kicker: format!("Paid · {week_span} · UTC"),
        total: dollars(w.total),
        chip: w.change.map(chip),
        total_note: if w.change.is_some() { "vs prior 7d" } else { "in 7 days" }.into(),
        stats: if mini {
            vec![
                stat("Yesterday", yesterday()),
                average_stat("Daily avg.", w.average),
                stat("Last 30 days", dollars(m.total)),
            ]
        } else {
            vec![average_stat("Daily average", w.average), best_stat("Best day", w.best)]
        },
        plot: week_plot(&w, surface, now),
        legend: Legend {
            main: week_span,
            bars: false,
            prior: if mini {
                Vec::new()
            } else {
                w.prior.iter().map(|pw| span_label(pw[0].date, pw[6].date)).collect()
            },
            now: !mini && now.is_some(),
        },
        table: Table {
            first: "Earned (UTC)",
            extra: Some("Prior week"),
            rows: day_rows(&w.days, |i| w.prior.first().and_then(|pw| pw[i].amount).map_or("—".into(), dollars)),
        },
    };

    let month_span = span_label(m.days[0].date, m.days[29].date);
    let month_view = View {
        key: "30",
        title: "Daily payouts",
        kicker: format!("Paid · {month_span} · UTC"),
        total: dollars(m.total),
        chip: None,
        total_note: "in 30 days".into(),
        stats: if mini {
            vec![
                stat("Yesterday", yesterday()),
                average_stat("Daily avg.", m.average),
                stat("Last 7 days", dollars(w.total)),
            ]
        } else {
            vec![average_stat("Daily average", m.average), best_stat("Best day", m.best)]
        },
        plot: month_plot(&m, surface),
        legend: Legend { main: span_label(m.days[0].date, m.days[22].date), bars: true, prior: Vec::new(), now: false },
        table: Table { first: "Earned (UTC)", extra: None, rows: day_rows(&m.days, |_| String::new()) },
    };

    let all_span = if all.first.year() == all.last.year() {
        format!("{}, {}", span_label(all.first, all.last), all.last.year())
    } else {
        span_label(all.first, all.last)
    };
    let duration = if all.weekly && all.days % 7 == 0 {
        format!("paid · {} weeks", all.periods.len())
    } else {
        format!("paid · {} day{}", super::rewards::thousands(all.days as u64), if all.days == 1 { "" } else { "s" })
    };
    let mut all_stats = vec![best_stat("Best day", all.best_day)];
    if let Some(bw) = all.best_week {
        all_stats.push(stat(format!("Best week · {}", span_label(bw.start, bw.end)), dollars(bw.amount)));
    }
    let all_view = View {
        key: "all",
        title: if all.weekly { "Weekly payouts" } else { "Daily payouts" },
        kicker: format!("All time · {all_span}"),
        total: dollars(all.total),
        chip: None,
        total_note: duration,
        stats: all_stats,
        plot: all_plot(&all, surface),
        legend: Legend {
            main: if all.weekly {
                format!(
                    "Weekly totals · {} – {} · UTC",
                    (all.last - Duration::days(6)).format("%a"),
                    all.last.format("%a")
                )
            } else {
                "Daily totals · UTC".into()
            },
            ..Legend::default()
        },
        table: Table {
            first: if all.weekly { "Week (UTC)" } else { "Earned (UTC)" },
            extra: all.weekly.then_some("Best day"),
            rows: all
                .periods
                .iter()
                .rev()
                .map(|p| TableRow {
                    name: if all.weekly { span_label(p.start, p.end) } else { day_name(p.start) },
                    value: dollars(p.amount),
                    extra: if all.weekly && p.top.amount > Decimal::ZERO {
                        format!("{} · {}", p.top.date.format("%b %-d"), dollars(p.top.amount))
                    } else {
                        String::new()
                    },
                })
                .collect(),
        },
    };

    Chart { surface: surface_key(surface), mini, empty: false, views: vec![week_view, month_view, all_view] }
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

    #[test]
    fn empty_history_has_no_data_and_no_all_time() {
        let h = History::new(&[], LAST());
        let w = week(&h);
        assert_eq!(w.days.len(), 7);
        assert!(w.days.iter().all(|day| day.amount.is_none()), "no data, not $0");
        assert!(w.prior.is_empty());
        assert_eq!((w.total, w.average, w.best, w.change), (Decimal::ZERO, None, None, None));
        let m = month(&h);
        assert_eq!(m.days.len(), 30);
        assert_eq!((m.total, m.average, m.best), (Decimal::ZERO, None, None));
        assert_eq!(all_time(&h), None);
    }

    #[test]
    fn a_single_day() {
        let h = History::new(&[payout(LAST(), dec!(3.25))], LAST());
        let w = week(&h);
        assert_eq!(w.days.last(), Some(&Day { date: LAST(), amount: Some(dec!(3.25)) }));
        assert_eq!(w.days.iter().filter(|day| day.amount.is_some()).count(), 1);
        assert_eq!((w.total, w.average), (dec!(3.25), Some(dec!(3.25))));
        assert_eq!(w.best, Some(Paid { date: LAST(), amount: dec!(3.25) }));
        assert!(w.prior.is_empty() && w.change.is_none());
        let a = all_time(&h).unwrap();
        assert_eq!((a.days, a.weekly, a.total, a.first, a.last), (1, false, dec!(3.25), LAST(), LAST()));
        assert_eq!(a.periods.len(), 1);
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
        assert_eq!(week(&h).total, dec!(1));
        assert_eq!(month(&h).total, dec!(1));
        assert_eq!(all_time(&h).unwrap().total, dec!(1));
        assert_eq!(week(&h).days.last().unwrap().date, LAST());
    }

    #[test]
    fn week_totals_best_day_and_change_against_the_prior_week() {
        let mut payouts = every_day(LAST() - Duration::days(13), LAST() - Duration::days(7), dec!(1));
        payouts.extend(every_day(LAST() - Duration::days(6), LAST(), dec!(2)));
        payouts.push(payout(LAST() - Duration::days(4), dec!(3)));
        let w = week(&History::new(&payouts, LAST()));
        assert_eq!(w.total, dec!(17));
        assert_eq!(w.best, Some(Paid { date: LAST() - Duration::days(4), amount: dec!(5) }));
        assert_eq!(w.prior.len(), 1, "only weeks with data");
        assert_eq!(w.change, Some((dec!(17) - dec!(7)) / dec!(7) * dec!(100)));
    }

    #[test]
    fn best_day_ties_go_to_the_earliest_and_zero_is_no_best_day() {
        let a = LAST() - Duration::days(5);
        let b = LAST() - Duration::days(2);
        let w = week(&History::new(&[payout(a, dec!(4)), payout(b, dec!(4))], LAST()));
        assert_eq!(w.best, Some(Paid { date: a, amount: dec!(4) }));
        let zero = week(&History::new(&[payout(a, dec!(0))], LAST()));
        assert_eq!(zero.best, None);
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
        assert_eq!(w.prior.len(), MAX_PRIOR_WEEKS);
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
    fn month_is_thirty_days_ending_on_the_last_day() {
        let payouts = every_day(LAST() - Duration::days(40), LAST(), dec!(0.5));
        let m = month(&History::new(&payouts, LAST()));
        assert_eq!(m.days.len(), 30);
        assert_eq!(m.days.first().unwrap().date, LAST() - Duration::days(29));
        assert_eq!(m.days.last().unwrap().date, LAST());
        assert_eq!((m.total, m.average), (dec!(15), Some(dec!(0.5))));
    }

    #[test]
    fn all_time_is_daily_up_to_ninety_days() {
        let payouts = every_day(LAST() - Duration::days(89), LAST(), dec!(1));
        let a = all_time(&History::new(&payouts, LAST())).unwrap();
        assert!(!a.weekly);
        assert_eq!((a.days, a.periods.len(), a.total), (90, 90, dec!(90)));
        assert!(a.periods.iter().all(|p| p.start == p.end));
        assert_eq!(a.best_week.map(|w| w.amount), Some(dec!(7)));
    }

    #[test]
    fn all_time_past_ninety_days_is_weekly_ending_on_the_last_day() {
        // 100 days: a 2-day first bucket, then 14 full weeks.
        let first = LAST() - Duration::days(99);
        let mut payouts = every_day(first, LAST(), dec!(1));
        payouts.push(payout(LAST() - Duration::days(50), dec!(10)));
        let h = History::new(&payouts, LAST());
        let a = all_time(&h).unwrap();
        assert!(a.weekly);
        assert_eq!((a.days, a.periods.len()), (100, 15));
        assert_eq!((a.periods[0].start, a.periods[0].end), (first, first + Duration::days(1)));
        assert_eq!(a.periods[0].amount, dec!(2));
        let latest = a.periods.last().unwrap();
        assert_eq!((latest.start, latest.end), (LAST() - Duration::days(6), LAST()));
        assert_eq!(latest.amount, week(&h).total, "the last point is the 7D total");
        assert_eq!(a.total, dec!(110));
        assert_eq!(a.periods.iter().map(|p| p.amount).sum::<Decimal>(), a.total);
        assert_eq!(a.best_day, Some(Paid { date: LAST() - Duration::days(50), amount: dec!(11) }));
        let bw = a.best_week.unwrap();
        assert_eq!(bw.amount, dec!(17));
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
        assert!(a.weekly);
        assert_eq!(a.periods[0].amount, dec!(51));
        assert_eq!(a.best_week.map(|w| w.amount), Some(dec!(7)));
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
        let plot = week_plot(&week(&h), Surface::Rewards, None);
        assert!(plot.svg.contains("data-value=\"&lt;$0.01\""), "{}", plot.svg);
        assert!(!plot.svg.contains("\"<$0.01"));
    }

    #[test]
    fn the_overview_has_no_now_lane_or_prior_lines_and_its_own_stats() {
        let payouts = every_day(LAST() - Duration::days(40), LAST(), dec!(1));
        let c = chart(&payouts, LAST(), Surface::Overview, Some((LAST() + Duration::days(1), dec!(5))));
        assert!(c.mini && !c.empty);
        let keys: Vec<&str> = c.views.iter().map(|v| v.key).collect();
        assert_eq!(keys, vec!["7", "30", "all"]);
        let w = &c.views[0];
        assert!(w.plot.lane.is_none() && !w.plot.svg.contains("rc-prior"));
        let labels: Vec<&str> = w.stats.iter().map(|s| s.label.as_str()).collect();
        assert_eq!(labels, vec!["Yesterday", "Daily avg.", "Last 30 days"]);
        assert_eq!(c.views[1].stats[2].label, "Last 7 days");
        assert_eq!(w.table.rows.len(), 7);
        assert_eq!(w.table.rows[0].name, "Tue, Dec 15", "newest first");
    }

    #[test]
    fn the_rewards_page_shows_now_only_on_7d_and_weekly_all_is_titled_so() {
        let payouts = every_day(LAST() - Duration::days(120), LAST(), dec!(1));
        let c = chart(&payouts, LAST(), Surface::Rewards, Some((LAST() + Duration::days(1), dec!(5))));
        assert!(c.views[0].plot.lane.is_some() && c.views[0].legend.now);
        assert!(c.views[1].plot.lane.is_none() && c.views[2].plot.lane.is_none());
        assert_eq!(c.views[0].plot.points, 8, "seven days and Now");
        assert_eq!(c.views[0].total, "$7.00");
        assert_eq!(c.views[0].legend.prior.len(), 4);
        assert_eq!(c.views[0].legend.prior[0], "Dec 2 – 8");
        assert_eq!((c.views[2].title, c.views[2].total.as_str()), ("Weekly payouts", "$121.00"));
        assert_eq!(c.views[2].kicker, "All time · Aug 17 – Dec 15, 2026");
        assert_eq!(c.views[2].legend.main, "Weekly totals · Wed – Tue · UTC");
        let empty = chart(&[], LAST(), Surface::Rewards, Some((LAST() + Duration::days(1), dec!(5))));
        assert!(empty.empty && empty.views.is_empty());
    }

    #[test]
    fn the_change_chip_is_signed() {
        let up = chip(dec!(151.875));
        assert_eq!((up.text.as_str(), up.up), ("+151.9%", true));
        let down = chip(dec!(-12.34));
        assert_eq!((down.text.as_str(), down.up), ("−12.3%", false));
    }

    #[test]
    fn span_labels() {
        assert_eq!(span_label(d(2026, 12, 9), d(2026, 12, 15)), "Dec 9 – 15");
        assert_eq!(span_label(d(2026, 11, 16), d(2026, 12, 15)), "Nov 16 – Dec 15");
        assert_eq!(span_label(d(2026, 12, 28), d(2027, 1, 3)), "Dec 28, 2026 – Jan 3, 2027");
        assert_eq!(span_label(d(2026, 12, 9), d(2026, 12, 9)), "Dec 9");
    }
}

//! Positions: what the wallet actually holds and what recently traded, from
//! Polymarket's public Data API. Read-only — a filled farming bid shows up
//! here as inventory on a tracked market.

use std::collections::HashSet;
use std::time::Duration;

use askama::Template;
use axum::extract::{Query, State};
use axum::response::Html;
use polymarket_client_sdk_v2::clob::types::SignatureType;
use rust_decimal::{Decimal, RoundingStrategy};
use serde::Deserialize;
use tower_sessions::Session;

use crate::redeem::job::{self, JobRecord, JobStatus, RowOutcome};
use crate::redeem::plan::{self, PositionId};
use crate::redeem::{self, RedeemError};
use crate::rewards::{market_data, portfolio};

use super::closeout::{is_wallets, signed_in_kind};
use super::dashboard::{cents, fill_rows, load_failed, recent_activity, usd, FillRow};
use super::shell::{render, shell, Shell};
use super::state::WebState;

const TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Template)]
#[template(path = "positions.html")]
struct PositionsPageTemplate {
    shell: Shell,
    has_wallet: bool,
    wallet: String,
    /// Shown instead of the close-out bar when this wallet can't close out from here.
    closeout_note: Option<String>,
}

pub async fn page(State(state): State<WebState>, session: Session) -> Html<String> {
    let wallet = state.wallet_address().unwrap_or_default();
    let (shell, kind) = tokio::join!(shell(&session, "positions"), signed_in_kind(&state));
    render(&PositionsPageTemplate { shell, has_wallet: !wallet.is_empty(), wallet, closeout_note: closeout_note(kind) })
}

/// Why this page offers no close-out, for a wallet the bot signs orders for as `kind`; `None` when it does, or when
/// the kind isn't known yet (the dry run decides then).
fn closeout_note(kind: Option<SignatureType>) -> Option<String> {
    let kind = kind.filter(|&k| !redeem::closeout_supported(k))?;
    Some(RedeemError::UnsupportedWallet(redeem::wallet_is(kind)).to_string())
}

/// What a row is, for grouping and tags. Never from the title text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowKind {
    Open,
    Won,
    Lost,
}

/// Resolved when either the flag or the row's own status says so (they have
/// been seen to disagree); a resolved row won if it is still worth something.
fn row_kind(p: &portfolio::Position) -> RowKind {
    if !(p.redeemable || p.status == "REDEEMABLE") {
        RowKind::Open
    } else if p.current_value > Decimal::ZERO {
        RowKind::Won
    } else {
        RowKind::Lost
    }
}

pub struct PositionRow {
    pub token_id: String,
    pub title: String,
    pub slug: String,
    pub outcome: String,
    pub size: String,
    pub avg: String,
    pub current: String,
    pub value: String,
    pub pnl: String,
    pub pnl_pct: String,
    pub pnl_tone: &'static str,
    pub tracked: bool,
    pub kind: RowKind,
    /// False for shares Polymarket has no entry price for (from a split): avg
    /// and P&L show "—" instead of a made-up 0¢ and +$0.00.
    pub cost_known: bool,
    /// `group_item_title`, else the title: what the pick's label names.
    pub bucket: String,
    /// Whether its checkbox can be ticked for a close-out; if not, why.
    pub selectable: Result<(), String>,
    /// Its part in the latest close-out job, if it was in it.
    pub job: Option<RowOutcome>,
}

/// The pick of a row that isn't resolved.
const NOT_RESOLVED: &str = "Market not resolved yet";
/// The pick of a row whose close-out batch hasn't finished.
const CLOSING: &str = "Closing…";
/// Every pick while `data/closeout.json` can't be read.
const JOB_UNREADABLE: &str = "Close-out unavailable: data/closeout.json can't be read";

impl PositionRow {
    /// Why its pick is disabled, or `None` when it can be ticked.
    pub fn refusal(&self) -> Option<&str> {
        self.selectable.as_ref().err().map(String::as_str)
    }

    /// Its batch is still on its way: the pick stays ticked and disabled.
    pub fn closing(&self) -> bool {
        self.job == Some(RowOutcome::Closing)
    }

    /// The line under the title about the row's close-out, and its tone.
    pub fn job_note(&self) -> Option<(String, &'static str)> {
        match self.job.as_ref()? {
            RowOutcome::Failed { reason } => Some((format!("Close-out failed: {reason}"), "neg")),
            RowOutcome::NotSent => Some(("Not sent: an earlier batch failed".into(), "faint")),
            RowOutcome::Unknown => Some(("Unknown: check polymarket.com before trying again".into(), "neg")),
            RowOutcome::Closing | RowOutcome::Closed { .. } => None,
        }
    }

    /// With its pick disabled for `why`, unless it already is.
    fn locked(mut self, why: Option<&str>) -> Self {
        if let (Some(why), Ok(())) = (why, &self.selectable) {
            self.selectable = Err(why.to_owned());
        }
        self
    }

    /// Its outcome in the latest job; a row still closing can't be picked again.
    fn with_job(mut self, outcome: Option<&RowOutcome>) -> Self {
        self.job = outcome.cloned();
        if self.closing() {
            self.selectable = Err(CLOSING.into());
        }
        self
    }
}

/// One event's lost rows. More than one collapses into a single line.
pub struct LostEvent {
    pub event_slug: String,
    pub event_title: String,
    pub shares: String,
    pub value: String,
    /// The ids of the rows its "Show N" button reveals.
    pub row_ids: String,
    pub rows: Vec<PositionRow>,
    /// The token ids its one pick stands for (the selectable rows), space-separated.
    pub pick_ids: String,
    pub pick_count: usize,
    /// Why its pick is disabled (no row is selectable).
    pub pick_refusal: String,
    /// Every row is closing.
    pub closing: bool,
}

#[derive(Template)]
#[template(path = "_positions_table.html")]
struct PositionsTableTemplate {
    open: Vec<PositionRow>,
    won: Vec<PositionRow>,
    lost: Vec<LostEvent>,
    lost_count: usize,
    total_value: String,
    total_pnl: String,
    pnl_tone: &'static str,
    to_collect: Option<String>,
    tracked_count: usize,
    /// Rows have picks at all: not for a wallet that can't close out from here.
    picks: bool,
    /// Rows whose pick can be ticked: "Select all resolved (N)".
    selectable_count: usize,
    /// A close-out job is running: no "Select all resolved".
    job_running: bool,
    /// The close-out record can't be read.
    job_error: Option<String>,
    error: Option<String>,
}

impl PositionsTableTemplate {
    /// For a wallet the bot signs orders for as `kind` (`None`: not known yet).
    fn for_wallet(mut self, kind: Option<SignatureType>) -> Self {
        self.picks = kind.is_none_or(redeem::closeout_supported);
        self
    }

    fn failed(error: String) -> Self {
        Self {
            open: Vec::new(),
            won: Vec::new(),
            lost: Vec::new(),
            lost_count: 0,
            total_value: "—".into(),
            total_pnl: "—".into(),
            pnl_tone: "flat",
            to_collect: None,
            tracked_count: 0,
            picks: true,
            selectable_count: 0,
            job_running: false,
            job_error: None,
            error: Some(error),
        }
    }
}

#[derive(Template)]
#[template(path = "_fills_table.html")]
struct FillsTemplate {
    rows: Vec<FillRow>,
    error: Option<String>,
    compact: bool,
}

#[derive(Deserialize)]
pub struct TabParams {
    #[serde(default)]
    pub tab: String,
}

fn tone(v: Decimal) -> &'static str {
    if v > Decimal::ZERO {
        "pos"
    } else if v < Decimal::ZERO {
        "neg"
    } else {
        "flat"
    }
}

/// "+12.3%" / "-0.0%": 1 decimal, rounded half away from zero. The sign comes
/// from the unrounded value because rounding a tiny loss to zero drops its sign.
fn pnl_percent(v: Decimal) -> String {
    let sign = if v < Decimal::ZERO { "-" } else { "+" };
    format!("{sign}{:.1}%", v.abs().round_dp_with_strategy(1, RoundingStrategy::MidpointAwayFromZero))
}

fn is_tracked(p: &portfolio::Position, tracked: &[String]) -> bool {
    tracked.iter().any(|c| c.eq_ignore_ascii_case(&p.condition_id))
}

fn signed_usd(v: Decimal) -> String {
    format!("{}{}", if v >= Decimal::ZERO { "+" } else { "−" }, usd(v.abs()))
}

/// One row of the positions table, outside any close-out job.
fn position_row(p: &portfolio::Position, tracked: &[String]) -> PositionRow {
    let kind = row_kind(p);
    let selectable = match kind {
        RowKind::Open => Err(NOT_RESOLVED.into()),
        RowKind::Won | RowKind::Lost => plan::precheck(p, tracked).map(|_| ()).map_err(|refusal| refusal.to_string()),
    };
    PositionRow {
        token_id: p.token_id.clone(),
        title: p.title.clone(),
        slug: p.slug.clone(),
        outcome: p.outcome.clone(),
        size: market_data::fmt_shares(p.current_size),
        avg: cents(p.avg_price),
        current: cents(p.current_price),
        value: usd(p.current_value),
        pnl: signed_usd(p.unrealized_pnl),
        pnl_pct: pnl_percent(p.percent_pnl),
        pnl_tone: tone(p.unrealized_pnl),
        tracked: is_tracked(p, tracked),
        kind,
        cost_known: !(p.total_cost_usdc.is_zero() && p.avg_price.is_zero()),
        bucket: if p.group_item_title.is_empty() { p.title.clone() } else { p.group_item_title.clone() },
        selectable,
        job: None,
    }
}

/// Lost rows by event, events in the order they first appear, rows in the
/// order given (Polymarket's).
fn lost_events(lost: &[&portfolio::Position], row: impl Fn(&portfolio::Position) -> PositionRow) -> Vec<LostEvent> {
    let mut groups: Vec<Vec<&portfolio::Position>> = Vec::new();
    for &p in lost {
        match groups.iter_mut().find(|g| g.first().is_some_and(|f| f.event_slug == p.event_slug)) {
            Some(g) => g.push(p),
            None => groups.push(vec![p]),
        }
    }
    groups
        .into_iter()
        .filter_map(|g| {
            let first = *g.first()?;
            let rows: Vec<PositionRow> = g.iter().map(|p| row(p)).collect();
            let picks: Vec<&str> = rows.iter().filter(|r| r.selectable.is_ok()).map(|r| r.token_id.as_str()).collect();
            Some(LostEvent {
                event_slug: first.event_slug.clone(),
                event_title: first.event_title.clone(),
                shares: market_data::fmt_shares(g.iter().map(|p| p.current_size).sum()),
                value: usd(g.iter().map(|p| p.current_value).sum()),
                row_ids: g.iter().map(|p| format!("pos-{}", p.token_id)).collect::<Vec<_>>().join(" "),
                pick_ids: picks.join(" "),
                pick_count: picks.len(),
                pick_refusal: group_refusal(&rows),
                closing: rows.iter().all(PositionRow::closing),
                rows,
            })
        })
        .collect()
}

/// Why none of a lost line's rows can be picked: their one reason, or a pointer to the rows.
fn group_refusal(rows: &[PositionRow]) -> String {
    let mut reasons = rows.iter().filter_map(PositionRow::refusal);
    match reasons.next() {
        Some(first) if reasons.all(|r| r == first) => first.to_owned(),
        _ => "None of these can be closed out now. Show them to see why".to_owned(),
    }
}

/// The table for `positions` (largest value first, as fetched): open, won,
/// then lost rows, with the same header totals as one flat list. Rows of the
/// latest close-out `job` show their part in it; those it closed are left
/// out, as the Data API still lists them for a few minutes.
fn positions_table(
    positions: &[portfolio::Position],
    tracked: &[String],
    job: Option<&JobRecord>,
) -> PositionsTableTemplate {
    build_table(positions, tracked, job, None)
}

/// [`positions_table`], with every pick disabled for `locked` when it is given.
fn build_table(
    positions: &[portfolio::Position],
    tracked: &[String],
    job: Option<&JobRecord>,
    locked: Option<&str>,
) -> PositionsTableTemplate {
    let outcomes = job.map(job::row_outcomes).unwrap_or_default();
    let outcome = |p: &portfolio::Position| PositionId::parse(&p.token_id).ok().and_then(|id| outcomes.get(&id));
    // The Data API has been seen to repeat a row across pages: keep the first.
    // A row without a token id can't be matched, so it is never dropped.
    let mut seen = HashSet::new();
    let unique: Vec<&portfolio::Position> = positions
        .iter()
        .filter(|p| p.token_id.is_empty() || seen.insert(p.token_id.as_str()))
        .filter(|p| !matches!(outcome(p), Some(RowOutcome::Closed { .. })))
        .collect();
    let row = |p: &portfolio::Position| position_row(p, tracked).with_job(outcome(p)).locked(locked);

    let total_value: Decimal = unique.iter().map(|p| p.current_value).sum();
    let total_pnl: Decimal = unique.iter().map(|p| p.unrealized_pnl).sum();
    let (mut open, mut won, mut lost) = (Vec::new(), Vec::new(), Vec::new());
    for &p in &unique {
        match row_kind(p) {
            RowKind::Open => open.push(p),
            RowKind::Won => won.push(p),
            RowKind::Lost => lost.push(p),
        }
    }
    won.sort_by_key(|p| std::cmp::Reverse(p.current_value));
    let to_collect: Decimal = won.iter().map(|p| p.current_value).sum();

    let open: Vec<PositionRow> = open.iter().map(|p| row(p)).collect();
    let won: Vec<PositionRow> = won.iter().map(|p| row(p)).collect();
    let lost_rows = lost_events(&lost, row);
    let all_rows = open.iter().chain(&won).chain(lost_rows.iter().flat_map(|e| &e.rows));
    let selectable_count = all_rows.filter(|r| r.selectable.is_ok()).count();

    PositionsTableTemplate {
        open,
        won,
        lost: lost_rows,
        lost_count: lost.len(),
        total_value: usd(total_value),
        total_pnl: signed_usd(total_pnl),
        pnl_tone: tone(total_pnl),
        to_collect: (to_collect > Decimal::ZERO).then(|| usd(to_collect)),
        tracked_count: unique.iter().filter(|p| is_tracked(p, tracked)).count(),
        picks: true,
        selectable_count,
        job_running: job.is_some_and(|j| j.status == JobStatus::Running),
        job_error: None,
        error: None,
    }
}

/// The table with the close-out record as `read` from the data directory. Only the configured `wallet`'s record
/// counts. One that can't be read is shown, and no row can be picked: a close-out would refuse to start anyway.
fn table_for(
    positions: &[portfolio::Position],
    tracked: &[String],
    read: Result<Option<JobRecord>, RedeemError>,
    wallet: &str,
) -> PositionsTableTemplate {
    match read {
        Ok(job) => positions_table(positions, tracked, job.as_ref().filter(|j| is_wallets(j, Some(wallet)))),
        Err(e) => {
            let mut table = build_table(positions, tracked, None, Some(JOB_UNREADABLE));
            table.job_error = Some(e.to_string());
            table
        }
    }
}

/// GET /positions/table?tab=open|trades
pub async fn table(State(state): State<WebState>, Query(p): Query<TabParams>) -> Html<String> {
    let tracked: Vec<String> = state.engine.read().await.configs.iter().map(|c| c.condition_id.clone()).collect();

    if p.tab == "trades" {
        return match recent_activity(&state).await {
            Ok(acts) => render(&FillsTemplate { rows: fill_rows(&acts, &tracked, 100), error: None, compact: false }),
            Err(e) => render(&FillsTemplate { rows: Vec::new(), error: Some(e), compact: false }),
        };
    }

    let Some(user) = state.wallet_address() else {
        return render(&PositionsTableTemplate::failed("No wallet configured yet.".into()));
    };
    let owner = user.clone();
    let fetch = state.caches.positions.get_swr_or_fetch(&user, move || async move {
        tokio::time::timeout(TIMEOUT, portfolio::positions(&owner, 200)).await.map_err(|_| eyre::eyre!("timeout"))?
    });
    let (res, job, kind) = tokio::join!(fetch, job::status(state.store.dir()), signed_in_kind(&state));
    match res {
        Ok(positions) => render(&table_for(&positions, &tracked, job, &user).for_wallet(kind)),
        Err(e) => render(&PositionsTableTemplate::failed(load_failed("Could not load positions", &e))),
    }
}

#[cfg(test)]
mod tests {
    use rust_decimal_macros::dec;

    use super::*;

    fn position(size: &str) -> portfolio::Position {
        serde_json::from_value(serde_json::json!({ "condition_id": "0xabc", "current_size": size })).unwrap()
    }

    #[test]
    fn size_shows_shares_rounded_like_the_book() {
        let size = |s: &str| position_row(&position(s), &[]).size;
        assert_eq!(size("12.99"), "12.99", "not truncated to 12.9");
        assert_eq!(size("12.995"), "13.00", "half away from zero");
        assert_eq!(size("12.994"), "12.99");
        assert_eq!(size("16013.5"), "16,013.50");
        assert_eq!(size("5"), "5.00");
        assert_eq!(size("0"), "0.00");
    }

    #[test]
    fn other_row_fields_are_unchanged() {
        let mut p = position("10");
        p.current_value = dec!(4.2);
        p.unrealized_pnl = dec!(-1.5);
        p.percent_pnl = dec!(-26.3);
        let row = position_row(&p, &["0xABC".to_string()]);
        assert_eq!(
            (row.value.as_str(), row.pnl.as_str(), row.pnl_pct.as_str(), row.pnl_tone),
            ("$4.20", "−$1.50", "-26.3%", "neg")
        );
        assert!(row.tracked);
        assert!(!position_row(&p, &[]).tracked);
    }

    #[test]
    fn pnl_percent_is_rounded_with_its_sign() {
        let pct = |v: Decimal| {
            let mut p = position("10");
            p.percent_pnl = v;
            position_row(&p, &[]).pnl_pct
        };
        assert_eq!(pct(dec!(-26.39)), "-26.4%", "not truncated to -26.3%");
        assert_eq!(pct(dec!(26.35)), "+26.4%", "half away from zero");
        assert_eq!(pct(dec!(-26.35)), "-26.4%");
        assert_eq!(pct(dec!(26.34)), "+26.3%");
        assert_eq!(pct(dec!(-26.3)), "-26.3%");
        assert_eq!(pct(dec!(0)), "+0.0%");
    }

    #[test]
    fn a_tiny_loss_keeps_its_minus_sign() {
        let pct = |v: Decimal| {
            let mut p = position("10");
            p.percent_pnl = v;
            position_row(&p, &[]).pnl_pct
        };
        assert_eq!(pct(dec!(-0.04)), "-0.0%", "a loss never shows a plus sign");
        assert_eq!(pct(dec!(-0.05)), "-0.1%");
        assert_eq!(pct(dec!(0)), "+0.0%");
        assert_eq!(pct(dec!(0.04)), "+0.0%");
        assert_eq!(pct(dec!(-26.39)), "-26.4%");
    }

    fn resolved(token: &str, event: &str, value: Decimal) -> portfolio::Position {
        let mut p = position("10");
        p.token_id = token.into();
        p.event_slug = event.into();
        p.event_title = format!("{event} title");
        p.title = format!("Market {token}");
        p.redeemable = true;
        p.status = "REDEEMABLE".into();
        p.current_value = value;
        p
    }

    fn open(token: &str, value: Decimal, pnl: Decimal) -> portfolio::Position {
        let mut p = position("10");
        p.token_id = token.into();
        p.title = format!("Market {token}");
        p.status = "OPEN".into();
        p.avg_price = dec!(0.5);
        p.total_cost_usdc = dec!(5);
        p.current_price = dec!(0.5);
        p.current_value = value;
        p.unrealized_pnl = pnl;
        p
    }

    fn html(positions: &[portfolio::Position]) -> String {
        positions_table(positions, &[], None).render().unwrap()
    }

    #[test]
    fn row_kind_comes_from_redeemable_status_and_value() {
        assert_eq!(row_kind(&position("10")), RowKind::Open);
        assert_eq!(row_kind(&open("1", dec!(5), dec!(0))), RowKind::Open);
        let mut p = position("10");
        p.redeemable = true;
        assert_eq!(row_kind(&p), RowKind::Lost);
        p.current_value = dec!(5);
        assert_eq!(row_kind(&p), RowKind::Won);
    }

    #[test]
    fn status_redeemable_resolves_a_row_even_if_the_flag_disagrees() {
        let mut p = position("10");
        p.status = "REDEEMABLE".into();
        assert!(!p.redeemable);
        assert_eq!(row_kind(&p), RowKind::Lost);
        p.current_value = dec!(1);
        assert_eq!(row_kind(&p), RowKind::Won);
    }

    #[test]
    fn unknown_cost_shows_a_dash_not_zero_cents() {
        let mut p = open("1", dec!(5), dec!(0));
        p.avg_price = dec!(0);
        p.total_cost_usdc = dec!(0);
        assert!(!position_row(&p, &[]).cost_known);
        let out = html(&[p]);
        assert!(out.contains(r#"<td class="num"><span class="faint">—</span></td>"#), "avg is a dash: {out}");
        assert!(
            out.contains(r#"title="Cost unknown: Polymarket has no entry price for these shares"><span class="faint">—</span> <small class="faint">—</small></td>"#),
            "P&L is a dash: {out}"
        );
        assert!(!out.contains(">0¢<"), "no 0¢ avg: {out}");
        assert!(!out.contains("+0.0%"), "no zero P&L percent: {out}");
    }

    #[test]
    fn a_tiny_average_price_is_not_unknown_cost() {
        let mut p = open("1", dec!(5), dec!(0));
        p.avg_price = dec!(0.002);
        p.total_cost_usdc = dec!(0);
        let row = position_row(&p, &[]);
        assert!(row.cost_known);
        assert_eq!(row.avg, "0.2", "0.2¢, not 0¢ and not a dash");
        // A known total cost alone is enough too.
        p.avg_price = dec!(0);
        p.total_cost_usdc = dec!(0.02);
        assert!(position_row(&p, &[]).cost_known);
    }

    #[test]
    fn lost_rows_collapse_per_event_unless_alone() {
        let rows = [
            resolved("1", "ev-a", dec!(0)),
            resolved("2", "ev-b", dec!(0)),
            resolved("3", "ev-a", dec!(0)),
            resolved("4", "ev-a", dec!(0)),
        ];
        let t = positions_table(&rows, &[], None);
        let shape: Vec<(&str, Vec<&str>)> = t
            .lost
            .iter()
            .map(|e| (e.event_slug.as_str(), e.rows.iter().map(|r| r.token_id.as_str()).collect()))
            .collect();
        assert_eq!(shape, [("ev-a", vec!["1", "3", "4"]), ("ev-b", vec!["2"])], "by event, then Polymarket's order");
        assert_eq!(t.lost_count, 4);
        let out = t.render().unwrap();
        assert_eq!(out.matches("lost positions").count(), 1, "one collapsed line: {out}");
        assert!(out.contains("3 lost positions"));
        assert!(out.contains(r#"data-pos-group="ev-a""#));
        assert!(!out.contains(r#"data-pos-group="ev-b""#), "a lone lost row shows directly: {out}");
        assert_eq!(out.matches(r#"data-pos="2""#).count(), 1);
        assert_eq!(out.matches(" hidden").count(), 3, "only ev-a's rows start hidden: {out}");
        assert!(out.contains("Show 3 ▾"));
    }

    #[test]
    fn no_positions_keeps_the_empty_state() {
        let out = html(&[]);
        assert!(out.contains("No open positions"));
        assert!(!out.contains("tbl-group"));
    }

    #[test]
    fn all_open_has_no_resolved_sections() {
        let t = positions_table(&[open("1", dec!(5), dec!(1)), open("2", dec!(3), dec!(0))], &[], None);
        assert!(t.won.is_empty() && t.lost.is_empty());
        let out = t.render().unwrap();
        assert!(out.contains(r#"Open <span class="num">2</span>"#));
        assert!(!out.contains("Resolved"));
        assert!(!out.contains("To collect"));
    }

    #[test]
    fn a_duplicated_token_shows_once_keeping_the_first() {
        let t = positions_table(&[open("1", dec!(5), dec!(1)), open("1", dec!(9), dec!(2))], &[], None);
        assert_eq!(t.open.len(), 1);
        assert_eq!(t.open[0].value, "$5.00");
    }

    #[test]
    fn header_totals_are_unchanged_by_grouping() {
        let rows = [
            open("1", dec!(155.03), dec!(4.88)),
            resolved("2", "ev", dec!(500)),
            open("3", dec!(357.9), dec!(-0.46)),
            resolved("4", "ev", dec!(0)),
        ];
        let t = positions_table(&rows, &[], None);
        let value: Decimal = rows.iter().map(|p| p.current_value).sum();
        let pnl: Decimal = rows.iter().map(|p| p.unrealized_pnl).sum();
        assert_eq!(t.total_value, usd(value));
        assert_eq!(t.total_pnl, format!("+{}", usd(pnl)));
        assert_eq!(t.pnl_tone, "pos");
    }

    #[test]
    fn to_collect_sums_won_rows_only() {
        let rows = [
            open("1", dec!(100), dec!(0)),
            resolved("2", "ev", dec!(5)),
            resolved("3", "ev", dec!(0)),
            resolved("4", "ev", dec!(7.5)),
        ];
        let t = positions_table(&rows, &[], None);
        assert_eq!(t.to_collect.as_deref(), Some("$12.50"));
        let won: Vec<&str> = t.won.iter().map(|r| r.token_id.as_str()).collect();
        assert_eq!(won, ["4", "2"], "value, descending");
        assert_eq!(positions_table(&[open("1", dec!(100), dec!(0))], &[], None).to_collect, None);
    }

    #[test]
    fn table_groups_open_won_and_collapsed_lost_rows() {
        let mut rows =
            vec![open("o1", dec!(155), dec!(4)), open("o2", dec!(357), dec!(-1)), resolved("w", "ev", dec!(500))];
        rows.extend((0..10).map(|i| resolved(&format!("l{i}"), "ev", dec!(0))));
        let out = html(&rows);
        assert!(out.contains(r#"Open <span class="num">2</span>"#), "{out}");
        assert!(out.contains(r#"Resolved · won <span class="num">1</span>"#), "{out}");
        assert!(out.contains(r#"Resolved · lost <span class="num">10</span>"#), "{out}");
        assert_eq!(out.matches("10 lost positions").count(), 1, "{out}");
        assert!(out.contains("nothing to collect · ev title"), "{out}");
        assert!(out.contains(r#"<span class="tag ok" title="This outcome won">Won</span>"#), "{out}");
        assert!(out.contains(r#"<span class="pos">$500.00 to collect</span>"#), "{out}");
        assert!(out.contains(r#"To collect <b class="num pos">$500.00</b>"#), "{out}");
        assert!(out.contains(r#"data-action="lost-expand""#) && out.contains(r#"aria-expanded="false""#), "{out}");
        assert_eq!(out.matches("data-pos=\"").count(), 13, "every position row carries its token: {out}");
        assert!(!out.to_lowercase().contains("redeemable"), "{out}");
        assert!(!out.contains(r#"class="bulk-pick" data-pos"#), "no V2 module, so nothing can be picked: {out}");
    }

    // ── close-out selection and job state ──────────────────────────────────

    use alloy::primitives::U256;

    use super::super::closeout::fixtures::{self, v2_id, v2_row};
    use crate::redeem::job::{BatchState, JobStatus};

    const EV: &str = "Tweets event";

    /// The `<input>` tag of the pick whose attributes contain `marker`.
    fn pick<'a>(html: &'a str, marker: &str) -> &'a str {
        html.split("<input ")
            .skip(1)
            .map(|t| t.split('>').next().unwrap())
            .find(|t| t.contains(marker))
            .unwrap_or_else(|| panic!("no pick with {marker}: {html}"))
    }

    #[test]
    fn open_rows_have_a_disabled_pick() {
        let out = html(&[open("1", dec!(5), dec!(0))]);
        let tag = pick(&out, "Market not resolved yet");
        assert!(tag.contains(r#"class="bulk-pick""#) && tag.contains(" disabled"), "{tag}");
        assert!(tag.contains(r#"title="Market not resolved yet""#), "{tag}");
        assert!(tag.contains(r#"aria-label="Market 1: Market not resolved yet""#), "{tag}");
        assert!(!tag.contains("data-pos"), "{tag}");
        assert!(out.contains(r#"<div class="bulk-heading"><input type="checkbox" class="bulk-all" id="positions-bulk-all" aria-label="Select all resolved positions""#), "{out}");
        assert!(!out.contains("positions-select-resolved"), "nothing to select: {out}");
    }

    #[test]
    fn a_resolved_v2_row_is_selectable_by_its_token() {
        let row = v2_row(3, EV, dec!(0));
        let out = html(&[row.clone(), v2_row(4, "Other", dec!(2))]);
        let tag = pick(&out, &format!(r#"data-pos="{}""#, row.token_id));
        assert!(!tag.contains("disabled"), "{tag}");
        assert!(tag.contains(r#"aria-label="Select 60-79 · Yes""#), "{tag}");
        assert!(out.contains(r#"<button type="button" class="btn sm book-act" id="positions-select-resolved">Select all resolved (2)</button>"#), "{out}");
    }

    #[test]
    fn a_legacy_ctf_row_has_a_disabled_pick_with_the_reason() {
        let mut row = v2_row(3, EV, dec!(0));
        row.metadata.module_id = Some(0);
        let out = html(&[row]);
        let tag = pick(&out, "legacy");
        assert!(tag.contains(" disabled"), "{tag}");
        assert!(tag.contains(r#"title="Not supported yet: a legacy (pre-V2) position""#), "{tag}");
        assert!(!out.contains("positions-select-resolved"), "{out}");
    }

    #[test]
    fn a_farmed_resolved_row_cannot_be_picked() {
        let row = v2_row(3, EV, dec!(0));
        let tracked = [row.condition_id.clone()];
        let out = positions_table(&[row], &tracked, None).render().unwrap();
        let tag = pick(&out, "A farm still targets this market");
        assert!(tag.contains(" disabled"), "{tag}");
    }

    #[test]
    fn rows_of_a_running_job_show_closing() {
        let job = fixtures::job(JobStatus::Running, &[BatchState::Submitted], 2, U256::ZERO);
        let rows = [v2_row(0, EV, dec!(0)), v2_row(1, EV, dec!(3)), v2_row(5, EV, dec!(1))];
        let out = positions_table(&rows, &[], Some(&job)).render().unwrap();
        assert_eq!(out.matches(r#"<span class="pill busy">Closing…</span>"#).count(), 2, "{out}");
        let tag = pick(&out, r#"aria-label="Will Elon post 20-39 tweets?: Closing…""#);
        assert!(tag.contains(" checked disabled"), "{tag}");
        assert!(!out.contains("positions-select-resolved"), "hidden while a job runs: {out}");
        assert!(out.contains(&format!(r#"data-pos="{}""#, v2_id(5, 0))), "other rows stay selectable: {out}");
    }

    #[test]
    fn rows_a_finished_job_closed_are_gone_from_rows_and_totals() {
        let job = fixtures::job(JobStatus::Done, &[BatchState::Confirmed], 1, U256::from(3_000_000u64));
        let rows = [open("o", dec!(5), dec!(0)), v2_row(0, EV, dec!(3)), v2_row(7, EV, dec!(7))];
        let before = positions_table(&rows, &[], None);
        assert_eq!(before.total_value, "$15.00");
        let t = positions_table(&rows, &[], Some(&job));
        assert_eq!((t.total_value.as_str(), t.to_collect.as_deref()), ("$12.00", Some("$7.00")));
        let out = t.render().unwrap();
        assert!(!out.contains(&v2_id(0, 0).to_string()), "{out}");
        assert!(out.contains(&v2_id(7, 0).to_string()), "{out}");
        assert!(out.contains("Select all resolved (1)"), "{out}");
    }

    #[test]
    fn rows_of_a_failed_batch_say_why() {
        let job = fixtures::job(
            JobStatus::Failed,
            &[BatchState::Confirmed, BatchState::Failed, BatchState::Planned],
            31,
            U256::ZERO,
        );
        let rows = [v2_row(1, EV, dec!(0)), v2_row(20, "Ev 2", dec!(0)), v2_row(30, "Ev 3", dec!(0))];
        let out = positions_table(&rows, &[], Some(&job)).render().unwrap();
        assert!(!out.contains(&format!(r#"data-pos="{}""#, v2_id(1, 0))), "confirmed: gone: {out}");
        assert!(
            out.contains(r#"<span class="neg">Close-out failed: Batch 2 failed (STATE_FAILED): reverted</span>"#),
            "{out}"
        );
        assert!(out.contains("Not sent: an earlier batch failed"), "{out}");
        assert!(!out.contains("Closing…"), "{out}");
        let failed = pick(&out, &format!(r#"data-pos="{}""#, v2_id(20, 0)));
        assert!(!failed.contains("disabled"), "a failed row can be tried again: {failed}");
    }

    #[test]
    fn an_unknown_batch_says_check_polymarket() {
        let job = fixtures::job(JobStatus::Unknown, &[BatchState::Unknown], 1, U256::ZERO);
        let out = positions_table(&[v2_row(0, EV, dec!(0))], &[], Some(&job)).render().unwrap();
        assert!(out.contains("Unknown: check polymarket.com before trying again"), "{out}");
    }

    #[test]
    fn ten_lost_rows_of_one_event_get_one_group_pick() {
        let rows: Vec<_> = (0..10).map(|n| v2_row(n, EV, dec!(0))).collect();
        let out = html(&rows);
        let ids: Vec<String> = (0..10).map(|n| v2_id(n, 0).to_string()).collect();
        let tag = pick(&out, &format!(r#"data-pos="{}""#, ids.join(" ")));
        assert!(tag.contains(&format!(r#"aria-label="Select all 10 lost positions in {EV}""#)), "{tag}");
        assert!(!tag.contains("disabled"), "{tag}");
        assert_eq!(out.matches(r#"class="bulk-pick" data-pos"#).count(), 11, "the line and its 10 rows: {out}");
        assert!(out.contains("Select all resolved (10)"), "{out}");
    }

    #[test]
    fn a_group_pick_leaves_out_disabled_rows_and_is_disabled_when_all_are() {
        let mut rows: Vec<_> = (0..3).map(|n| v2_row(n, EV, dec!(0))).collect();
        rows[1].metadata.module_id = Some(3);
        let out = html(&rows);
        let ids = format!("{} {}", v2_id(0, 0), v2_id(2, 0));
        let tag = pick(&out, &format!(r#"data-pos="{ids}""#));
        assert!(tag.contains("Select all 2 lost positions in"), "{tag}");

        let job = fixtures::job(JobStatus::Running, &[BatchState::Submitted], 3, U256::ZERO);
        let rows: Vec<_> = (0..3).map(|n| v2_row(n, EV, dec!(0))).collect();
        let out = positions_table(&rows, &[], Some(&job)).render().unwrap();
        let tag = pick(&out, &format!(r#"aria-label="{EV}: Closing…""#));
        assert!(tag.contains(" checked disabled") && !tag.contains("data-pos"), "{tag}");
    }

    #[test]
    fn another_wallets_job_hides_nothing() {
        let rows = [open("o", dec!(5), dec!(0)), v2_row(0, EV, dec!(3)), v2_row(7, EV, dec!(7))];
        let mut job = fixtures::job(JobStatus::Done, &[BatchState::Confirmed], 1, U256::from(3_000_000u64));
        let own = fixtures::WALLET.to_string();
        let mine = table_for(&rows, &[], Ok(Some(job.clone())), &own);
        assert_eq!(mine.total_value, "$12.00", "this wallet's job hides its closed row");

        job.wallet = alloy::primitives::Address::repeat_byte(0x99);
        let t = table_for(&rows, &[], Ok(Some(job)), &own);
        assert_eq!((t.total_value.as_str(), t.to_collect.as_deref()), ("$15.00", Some("$10.00")));
        let out = t.render().unwrap();
        assert!(out.contains(&format!(r#"data-pos="{}""#, v2_id(0, 0))), "{out}");
        assert!(out.contains("Select all resolved (2)"), "{out}");
    }

    #[test]
    fn an_unreadable_job_file_locks_every_pick() {
        let rows =
            [open("o", dec!(5), dec!(0)), v2_row(0, EV, dec!(3)), v2_row(7, EV, dec!(0)), v2_row(8, EV, dec!(0))];
        let read = Err(RedeemError::JobFile("expected value".into()));
        let out = table_for(&rows, &[], read, &fixtures::WALLET.to_string()).render().unwrap();
        assert!(out.contains("The close-out record (data/closeout.json) can&#39;t be used: expected value"), "{out}");
        assert!(!out.contains(r#"class="bulk-pick" data-pos"#), "no pick is enabled: {out}");
        assert!(!out.contains("positions-select-resolved"), "{out}");
        assert!(out.contains(r#"aria-label="Select all resolved positions" disabled"#), "{out}");
    }

    // ── a wallet that can't close out from here ────────────────────────────

    fn wallet_rows() -> Vec<portfolio::Position> {
        let mut rows = vec![open("o", dec!(5), dec!(0)), v2_row(0, EV, dec!(3))];
        rows.extend((1..4).map(|n| v2_row(n, EV, dec!(0))));
        rows
    }

    #[test]
    fn a_plain_wallet_gets_no_picks_and_no_select_all() {
        let t = positions_table(&wallet_rows(), &[], None).for_wallet(Some(SignatureType::Eoa));
        let out = t.render().unwrap();
        assert!(!out.contains("<input"), "no row picks and no header select-all: {out}");
        assert!(!out.contains("bulk-all"), "{out}");
        assert!(!out.contains("positions-select-resolved"), "{out}");
        assert!(out.contains(r#"<th>Market</th>"#), "{out}");
        assert!(out.contains("3 lost positions"), "rows still show: {out}");
        assert!(out.contains(r#"<span class="tag ok" title="This outcome won">Won</span>"#), "{out}");
    }

    #[test]
    fn a_deposit_wallet_or_an_unknown_kind_keeps_the_picks() {
        for kind in [Some(SignatureType::Poly1271), None] {
            let out = positions_table(&wallet_rows(), &[], None).for_wallet(kind).render().unwrap();
            assert!(out.contains("Select all resolved (4)"), "{kind:?}: {out}");
            assert!(out.contains(&format!(r#"class="bulk-pick" data-pos="{}""#, v2_id(0, 0))), "{kind:?}: {out}");
            assert!(out.contains(r#"id="positions-bulk-all""#), "{kind:?}: {out}");
        }
    }

    const EOA_NOTE: &str = "Closing out from here works with a Polymarket Deposit Wallet, Gnosis Safe or Proxy \
                            wallet. This wallet is a plain wallet (EOA).";

    #[test]
    fn the_note_names_a_wallet_that_cant_close_out() {
        assert_eq!(closeout_note(Some(SignatureType::Eoa)).as_deref(), Some(EOA_NOTE));
        assert_eq!(closeout_note(Some(SignatureType::GnosisSafe)), None);
        assert_eq!(closeout_note(Some(SignatureType::Proxy)), None);
        assert_eq!(closeout_note(Some(SignatureType::Poly1271)), None);
        assert_eq!(closeout_note(None), None, "not signed in yet: the dry run decides");
    }

    fn page_html(closeout_note: Option<String>) -> String {
        let shell = Shell { active: "positions", csrf: "t".into() };
        PositionsPageTemplate { shell, has_wallet: true, wallet: "0xabc".into(), closeout_note }.render().unwrap()
    }

    #[test]
    fn a_plain_wallets_page_has_the_note_instead_of_the_close_out_bar() {
        let out = page_html(super::closeout_note(Some(SignatureType::Eoa)));
        assert!(out.contains(EOA_NOTE), "{out}");
        assert!(!out.contains(r#"id="positions-bulk""#), "{out}");
        assert!(!out.contains(r#"id="positions-closeout""#), "{out}");

        let out = page_html(None);
        assert!(!out.contains(EOA_NOTE), "{out}");
        assert!(out.contains(r#"id="positions-bulk""#), "{out}");
    }
    // ── what the sign-in proves, and keeping the page in step ──────────────

    const SIGNER: alloy::primitives::Address = alloy::primitives::Address::repeat_byte(0x44);

    #[test]
    fn a_proven_safe_gets_the_picks_and_the_close_out_bar() {
        let safe = polymarket_client_sdk_v2::derive_safe_wallet(SIGNER, polymarket_client_sdk_v2::POLYGON).unwrap();
        let kind = redeem::verified_kind(SignatureType::GnosisSafe, safe, SIGNER);
        assert_eq!(kind, Some(SignatureType::GnosisSafe));
        assert_eq!(closeout_note(kind), None);
        let out = positions_table(&wallet_rows(), &[], None).for_wallet(kind).render().unwrap();
        assert!(out.contains("Select all resolved (4)"), "{out}");
        assert!(out.contains(&format!(r#"class="bulk-pick" data-pos="{}""#, v2_id(0, 0))), "{out}");
        assert!(out.contains(r#"id="positions-bulk-all""#), "{out}");
        assert!(out.contains(r#"data-closeout="on""#), "{out}");
        let page = page_html(closeout_note(kind));
        assert!(page.contains(r#"id="positions-bulk""#) && page.contains(r#"id="positions-closeout""#), "{page}");
        assert!(page.contains(r#"data-closeout="on""#), "{page}");
    }

    #[test]
    fn a_proven_proxy_gets_the_picks_and_the_close_out_bar() {
        let proxy = polymarket_client_sdk_v2::derive_proxy_wallet(SIGNER, polymarket_client_sdk_v2::POLYGON).unwrap();
        let kind = redeem::verified_kind(SignatureType::Proxy, proxy, SIGNER);
        assert_eq!(kind, Some(SignatureType::Proxy));
        assert_eq!(closeout_note(kind), None);
        let out = positions_table(&wallet_rows(), &[], None).for_wallet(kind).render().unwrap();
        assert!(out.contains("Select all resolved (4)"), "{out}");
        assert!(out.contains(&format!(r#"class="bulk-pick" data-pos="{}""#, v2_id(0, 0))), "{out}");
        assert!(out.contains(r#"id="positions-bulk-all""#), "{out}");
        assert!(out.contains(r#"data-closeout="on""#), "{out}");
        let page = page_html(closeout_note(kind));
        assert!(page.contains(r#"id="positions-bulk""#) && page.contains(r#"id="positions-closeout""#), "{page}");
        assert!(page.contains(r#"data-closeout="on""#), "{page}");
    }

    #[test]
    fn a_safe_only_by_the_sign_in_fallback_keeps_the_picks() {
        let kind =
            redeem::verified_kind(SignatureType::GnosisSafe, alloy::primitives::Address::repeat_byte(0x33), SIGNER);
        assert_eq!(closeout_note(kind), None, "no note: the dry run decides");
        let out = positions_table(&wallet_rows(), &[], None).for_wallet(kind).render().unwrap();
        assert!(out.contains("Select all resolved (4)"), "{out}");
        assert!(out.contains(&format!(r#"class="bulk-pick" data-pos="{}""#, v2_id(0, 0))), "{out}");
    }

    #[test]
    fn the_table_says_whether_it_offers_close_out() {
        let table =
            |rows: &[portfolio::Position], kind| positions_table(rows, &[], None).for_wallet(kind).render().unwrap();
        let rows = wallet_rows();
        assert!(table(&rows, Some(SignatureType::Eoa)).contains(r#"<div class="book-info" data-closeout="off">"#));
        assert!(table(&rows, Some(SignatureType::Poly1271)).contains(r#"<div class="book-info" data-closeout="on">"#));
        assert!(table(&rows, None).contains(r#"<div class="book-info" data-closeout="on">"#));
        assert!(table(&[], Some(SignatureType::Eoa)).contains(r#"data-closeout="off""#), "with no rows too");
        let failed = PositionsTableTemplate::failed("Could not load positions".into()).render().unwrap();
        assert!(!failed.contains("data-closeout"), "a failed load doesn't know: {failed}");
    }

    #[test]
    fn the_page_says_what_it_was_rendered_with() {
        let off = page_html(super::closeout_note(Some(SignatureType::Eoa)));
        assert!(
            off.contains(r#"<section class="panel" id="positions-panel" tabindex="-1" data-closeout="off">"#),
            "{off}"
        );
        let on = page_html(None);
        assert!(
            on.contains(r#"<section class="panel" id="positions-panel" tabindex="-1" data-closeout="on">"#),
            "{on}"
        );
    }
}

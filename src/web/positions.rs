//! Positions: what the wallet actually holds and what recently traded, from
//! Polymarket's public Data API. Read-only — a filled farming bid shows up
//! here as inventory on a tracked market.

use std::collections::HashSet;
use std::time::Duration;

use askama::Template;
use axum::extract::{Query, State};
use axum::response::Html;
use rust_decimal::{Decimal, RoundingStrategy};
use serde::Deserialize;
use tower_sessions::Session;

use crate::rewards::{market_data, portfolio};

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
}

pub async fn page(State(state): State<WebState>, session: Session) -> Html<String> {
    let wallet = state.wallet_address().unwrap_or_default();
    render(&PositionsPageTemplate { shell: shell(&session, "positions").await, has_wallet: !wallet.is_empty(), wallet })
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
    error: Option<String>,
}

impl PositionsTableTemplate {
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

/// One row of the positions table.
fn position_row(p: &portfolio::Position, tracked: &[String]) -> PositionRow {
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
        kind: row_kind(p),
        cost_known: !(p.total_cost_usdc.is_zero() && p.avg_price.is_zero()),
    }
}

/// Lost rows by event, events in the order they first appear, rows in the
/// order given (Polymarket's).
fn lost_events(lost: &[&portfolio::Position], tracked: &[String]) -> Vec<LostEvent> {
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
            Some(LostEvent {
                event_slug: first.event_slug.clone(),
                event_title: first.event_title.clone(),
                shares: market_data::fmt_shares(g.iter().map(|p| p.current_size).sum()),
                value: usd(g.iter().map(|p| p.current_value).sum()),
                row_ids: g.iter().map(|p| format!("pos-{}", p.token_id)).collect::<Vec<_>>().join(" "),
                rows: g.iter().map(|p| position_row(p, tracked)).collect(),
            })
        })
        .collect()
}

/// The table for `positions` (largest value first, as fetched): open, won,
/// then lost rows, with the same header totals as one flat list.
fn positions_table(positions: &[portfolio::Position], tracked: &[String]) -> PositionsTableTemplate {
    // The Data API has been seen to repeat a row across pages: keep the first.
    // A row without a token id can't be matched, so it is never dropped.
    let mut seen = HashSet::new();
    let unique: Vec<&portfolio::Position> =
        positions.iter().filter(|p| p.token_id.is_empty() || seen.insert(p.token_id.as_str())).collect();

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

    PositionsTableTemplate {
        open: open.iter().map(|p| position_row(p, tracked)).collect(),
        won: won.iter().map(|p| position_row(p, tracked)).collect(),
        lost: lost_events(&lost, tracked),
        lost_count: lost.len(),
        total_value: usd(total_value),
        total_pnl: signed_usd(total_pnl),
        pnl_tone: tone(total_pnl),
        to_collect: (to_collect > Decimal::ZERO).then(|| usd(to_collect)),
        tracked_count: unique.iter().filter(|p| is_tracked(p, tracked)).count(),
        error: None,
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
    let res = state
        .caches
        .positions
        .get_swr_or_fetch(&user, move || async move {
            tokio::time::timeout(TIMEOUT, portfolio::positions(&owner, 200))
                .await
                .map_err(|_| eyre::eyre!("timeout"))?
        })
        .await;
    match res {
        Ok(positions) => render(&positions_table(&positions, &tracked)),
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
        positions_table(positions, &[]).render().unwrap()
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
        let t = positions_table(&rows, &[]);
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
        let t = positions_table(&[open("1", dec!(5), dec!(1)), open("2", dec!(3), dec!(0))], &[]);
        assert!(t.won.is_empty() && t.lost.is_empty());
        let out = t.render().unwrap();
        assert!(out.contains(r#"Open <span class="num">2</span>"#));
        assert!(!out.contains("Resolved"));
        assert!(!out.contains("To collect"));
    }

    #[test]
    fn a_duplicated_token_shows_once_keeping_the_first() {
        let t = positions_table(&[open("1", dec!(5), dec!(1)), open("1", dec!(9), dec!(2))], &[]);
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
        let t = positions_table(&rows, &[]);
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
        let t = positions_table(&rows, &[]);
        assert_eq!(t.to_collect.as_deref(), Some("$12.50"));
        let won: Vec<&str> = t.won.iter().map(|r| r.token_id.as_str()).collect();
        assert_eq!(won, ["4", "2"], "value, descending");
        assert_eq!(positions_table(&[open("1", dec!(100), dec!(0))], &[]).to_collect, None);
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
        assert!(!out.contains(r#"<input type="checkbox""#), "{out}");
    }
}

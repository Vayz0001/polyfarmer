//! Positions: what the wallet actually holds and what recently traded, from
//! Polymarket's public Data API. Read-only — a filled farming bid shows up
//! here as inventory on a tracked market.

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

pub struct PositionRow {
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
    pub redeemable: bool,
}

#[derive(Template)]
#[template(path = "_positions_table.html")]
struct PositionsTableTemplate {
    rows: Vec<PositionRow>,
    total_value: String,
    total_pnl: String,
    pnl_tone: &'static str,
    tracked_count: usize,
    error: Option<String>,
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

/// One row of the open positions table.
fn position_row(p: &portfolio::Position, tracked: &[String]) -> PositionRow {
    PositionRow {
        title: p.title.clone(),
        slug: p.slug.clone(),
        outcome: p.outcome.clone(),
        size: market_data::fmt_shares(p.current_size),
        avg: cents(p.avg_price),
        current: cents(p.current_price),
        value: usd(p.current_value),
        pnl: format!("{}{}", if p.unrealized_pnl >= Decimal::ZERO { "+" } else { "−" }, usd(p.unrealized_pnl.abs())),
        pnl_pct: pnl_percent(p.percent_pnl),
        pnl_tone: tone(p.unrealized_pnl),
        tracked: tracked.iter().any(|c| c.eq_ignore_ascii_case(&p.condition_id)),
        redeemable: p.redeemable,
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
        return render(&PositionsTableTemplate {
            rows: Vec::new(),
            total_value: "—".into(),
            total_pnl: "—".into(),
            pnl_tone: "flat",
            tracked_count: 0,
            error: Some("No wallet configured yet.".into()),
        });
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
        Ok(positions) => {
            let total_value: Decimal = positions.iter().map(|p| p.current_value).sum();
            let total_pnl: Decimal = positions.iter().map(|p| p.unrealized_pnl).sum();
            let rows: Vec<PositionRow> = positions.iter().map(|p| position_row(p, &tracked)).collect();
            render(&PositionsTableTemplate {
                tracked_count: rows.iter().filter(|r| r.tracked).count(),
                rows,
                total_value: usd(total_value),
                total_pnl: format!("{}{}", if total_pnl >= Decimal::ZERO { "+" } else { "−" }, usd(total_pnl.abs())),
                pnl_tone: tone(total_pnl),
                error: None,
            })
        }
        Err(e) => render(&PositionsTableTemplate {
            rows: Vec::new(),
            total_value: "—".into(),
            total_pnl: "—".into(),
            pnl_tone: "flat",
            tracked_count: 0,
            error: Some(load_failed("Could not load positions", &e)),
        }),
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
}

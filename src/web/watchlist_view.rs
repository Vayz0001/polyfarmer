//! The Watchlist tab of Find Markets: `GET /markets/browse/watchlist`, the
//! rows of the starred markets (`WebState::watchlist`).
//!
//! Each row is Find Markets' own (`to_browse_row`, `_browse_row.html`), built
//! from the saved snapshot (question, image, slug, outcome names) and the
//! figures read now (`rewards::watchlist_data`). A row never depends on a
//! read: a figure that isn't known is "—".
//!   * Out of the reward program (Polymarket's clean empty answer): the row
//!     is flagged `rewards_ended`, has no reward figures and its Ends cell
//!     reads "Rewards ended"; what Gamma still knows is shown.
//!   * Polymarket didn't answer: the same dashes, but never "Rewards ended";
//!     the markets it happened to are counted in a note under the table.
//!   * Closed on Gamma: no spread (there is no book). Out of the program,
//!     as a closed market usually is, it reads "Rewards ended"; still listed,
//!     its Ends cell reads "ended", Find Markets' word for a listed market
//!     past its end date.

use std::cmp::Ordering;
use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;

use askama::Template;
use axum::extract::{Query, State};
use axum::http::HeaderValue;
use axum::response::{Html, IntoResponse, Response};
use chrono::{DateTime, Utc};
use rust_decimal::Decimal;
use tokio::time::Instant;

use crate::rewards::markets_browse::{RewardsMultiMarket, RewardsMultiToken};
use crate::rewards::watchlist_data::{self, Figures, Gamma, Read, Rewards};

use super::markets::{liquidity_label, to_browse_row, BrowseParams, BrowseRow, BROWSE_TIMEOUT};
use super::shell::render;
use super::state::WebState;
use super::watchlist::{WatchedMarket, WatchlistUnavailable};

/// What stands in a cell for a figure that isn't known.
const UNKNOWN: &str = "—";
/// The Ends cell of a market Polymarket no longer pays rewards on.
const REWARDS_ENDED: &str = "Rewards ended";

/// The figure the rows are ordered by: Find Markets' sort choices.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum SortBy {
    DailyRewards,
    Competition,
    Spread,
    Volume,
    EndDate,
}

impl SortBy {
    /// The choice Find Markets' sort box names `key`; the daily rewards for
    /// anything else, as there.
    fn read(key: &str) -> Self {
        match key {
            "competitiveness" => Self::Competition,
            "spread" => Self::Spread,
            "volume_24hr" => Self::Volume,
            "end_date" => Self::EndDate,
            _ => Self::DailyRewards,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Direction {
    HighToLow,
    LowToHigh,
}

/// The tab's rows, in order, and how many of them miss figures because
/// Polymarket didn't answer.
struct Shown {
    rows: Vec<BrowseRow>,
    unread: usize,
}

/// One market's row, the figure it is sorted by (when known) and whether a
/// read about it went unanswered.
struct Entry {
    row: BrowseRow,
    key: Option<Decimal>,
    unread: bool,
}

/// The rows of `markets`, each with what `figures` (by condition id) knows
/// about it, ordered by `by`; a market whose figure isn't known comes last
/// either way, and equals stay in the watchlist's order.
fn shown(
    markets: &[&WatchedMarket],
    figures: &HashMap<String, Figures>,
    farmed: &[String],
    by: SortBy,
    direction: Direction,
) -> Shown {
    let nothing = Figures { rewards: Read::Unread, gamma: Read::Unread };
    let now = Utc::now();
    let mut entries: Vec<Entry> = markets
        .iter()
        .map(|market| entry(market, figures.get(market.condition_id().as_str()).unwrap_or(&nothing), farmed, by, now))
        .collect();
    // Stable: equals keep the watchlist's order.
    entries.sort_by(|a, b| match (a.key, b.key) {
        (Some(a), Some(b)) => match direction {
            Direction::HighToLow => b.cmp(&a),
            Direction::LowToHigh => a.cmp(&b),
        },
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
    });
    let unread = entries.iter().filter(|e| e.unread).count();
    Shown { rows: entries.into_iter().map(|e| e.row).collect(), unread }
}

/// The row of `watched` with `figures`: Find Markets' row for the market as
/// Polymarket's listing would give it, then "—" over each cell whose figure
/// isn't known.
fn entry(watched: &WatchedMarket, figures: &Figures, farmed: &[String], by: SortBy, now: DateTime<Utc>) -> Entry {
    let listed = match &figures.rewards {
        Read::Known(Rewards::Listed(listed)) => Some(listed),
        Read::Known(Rewards::Ended) | Read::Unread => None,
    };
    let ended = matches!(figures.rewards, Read::Known(Rewards::Ended));
    let gamma = match &figures.gamma {
        Read::Known(Gamma::Found(market)) => Some(market),
        Read::Known(Gamma::Missing) | Read::Unread => None,
    };
    // A closed market has no book: its last spread says nothing now.
    let spread = gamma.filter(|g| !g.closed).and_then(|g| g.spread);
    // The program's own prices are the ones Find Markets shows; Gamma's
    // stand in for a market out of the program.
    let tokens: Vec<RewardsMultiToken> = match (listed, gamma) {
        (Some(listed), _) if !listed.tokens.is_empty() => listed.tokens.clone(),
        (_, Some(gamma)) => gamma.outcomes.iter().map(|(outcome, price)| token(outcome, *price)).collect(),
        _ => Vec::new(),
    };
    let priced = !tokens.is_empty();
    // A closed market is over, whatever its end date says: no later than now.
    let ends_at = gamma.and_then(|g| if g.closed { Some(g.ends_at.map_or(now, |t| t.min(now))) } else { g.ends_at });
    let market = RewardsMultiMarket {
        condition_id: watched.condition_id().to_string(),
        event_slug: String::new(),
        market_slug: watched.slug().to_string(),
        image: watched.image().map(str::to_string),
        one_day_price_change: None,
        question: watched.question().to_string(),
        rewards_max_spread: listed.map(|l| l.rewards_max_spread).unwrap_or_default(),
        rewards_min_size: listed.map(|l| l.rewards_min_size).unwrap_or_default(),
        spread: spread.unwrap_or_default(),
        end_date: ends_at.map(|t| t.to_rfc3339()),
        volume_24hr: gamma.and_then(|g| g.volume_24hr),
        tokens,
        rewards_config: listed.map(|l| l.rewards_config.clone()).unwrap_or_default(),
    };
    let key = match by {
        SortBy::DailyRewards => listed.map(|_| market.daily_pool()),
        SortBy::Competition => listed.and_then(|l| l.market_competitiveness),
        SortBy::Spread => spread,
        SortBy::Volume => market.volume_24hr,
        SortBy::EndDate => gamma.and_then(|g| g.ends_at).map(|t| Decimal::from(t.timestamp())),
    };
    let mut row = to_browse_row(market, farmed);
    row.watched = true;
    row.liquidity = liquidity_label(gamma.map(|g| g.liquidity));
    if listed.is_none() {
        for cell in [&mut row.daily_pool, &mut row.max_spread, &mut row.min_size] {
            *cell = UNKNOWN.to_string();
        }
        row.needs_two_sided = false;
    }
    if spread.is_none() {
        row.spread_now = UNKNOWN.to_string();
    }
    row.qualifies_now = row.qualifies_now && listed.is_some() && spread.is_some();
    if !priced {
        row.outcomes = watched.outcomes().to_vec();
        row.prices_cents = vec![UNKNOWN.to_string(); row.outcomes.len()];
    }
    if ended {
        row.rewards_ended = true;
        row.ends = REWARDS_ENDED.to_string();
    }
    let unread = matches!(figures.rewards, Read::Unread) || matches!(figures.gamma, Read::Unread);
    Entry { row, key, unread }
}

fn token(outcome: &str, price: Decimal) -> RewardsMultiToken {
    RewardsMultiToken { token_id: String::new(), outcome: outcome.to_string(), price }
}

/// What the tab shows.
enum Body {
    /// The watchlist file couldn't be loaded: why.
    Unavailable(String),
    NothingWatched,
    Table(Table),
}

struct Table {
    /// Empty when the search matches nothing.
    rows: Vec<BrowseRow>,
    /// "4 on your watchlist", or "1 of 4 on your watchlist" under a search.
    tally: String,
    /// How many markets Polymarket didn't answer for, when any.
    unread: Option<String>,
}

#[derive(Template)]
#[template(path = "_watchlist_results.html")]
struct WatchlistResultsTemplate {
    body: Body,
}

/// GET /markets/browse/watchlist: htmx target for the Watchlist tab's
/// search and sort. The figures are read now, like Find Markets' own. Over
/// a usable watchlist the answer also says how many markets are on it (all
/// of them, whatever the search): `HX-Trigger: {"pf-watch-count": {"count"}}`,
/// which keeps the tab switch's count right in a browser tab that didn't
/// make the change.
pub async fn results(State(state): State<WebState>, Query(pairs): Query<Vec<(String, String)>>) -> Response {
    let params = BrowseParams::read(&pairs);
    let farmed: Vec<String> = state.engine.read().await.configs.iter().map(|c| c.condition_id.to_lowercase()).collect();
    let list = state.watchlist.list();
    let size = list.as_ref().ok().map(|markets| markets.len());
    let fragment = results_from(&params, &farmed, list, Instant::now(), |ids, deadline| async move {
        watchlist_data::load(&ids, deadline).await
    })
    .await;
    match size {
        Some(size) => with_size(fragment, size),
        None => fragment.into_response(),
    }
}

/// `fragment` with the watchlist's `size` as the `pf-watch-count` event.
fn with_size(fragment: Html<String>, size: usize) -> Response {
    let event = serde_json::json!({ "pf-watch-count": { "count": size } });
    match HeaderValue::from_str(&event.to_string()) {
        Ok(value) => ([("HX-Trigger", value)], fragment).into_response(),
        Err(e) => {
            tracing::error!("Watchlist: the list's size couldn't be sent with its rows: {e}");
            fragment.into_response()
        }
    }
}

/// [`results`] with the watchlist, the time and the figures' source passed
/// in. The search is over the saved questions, before anything is read, so
/// only the matches are read; they get Find Markets' time limit as a whole.
async fn results_from<L, LF>(
    params: &BrowseParams,
    farmed: &[String],
    list: Result<Arc<[WatchedMarket]>, &WatchlistUnavailable>,
    now: Instant,
    load: L,
) -> Html<String>
where
    L: FnOnce(Vec<String>, Instant) -> LF,
    LF: Future<Output = HashMap<String, Figures>>,
{
    let (q, sort, dir) = (params.q(), params.sort_or_default(), params.dir_or_default());
    let body = match list {
        Err(why) => Body::Unavailable(why.to_string()),
        Ok(markets) if markets.is_empty() => Body::NothingWatched,
        Ok(markets) => {
            let words: Vec<String> = q.split_whitespace().map(str::to_lowercase).collect();
            let matches: Vec<&WatchedMarket> = markets
                .iter()
                .filter(|market| {
                    let question = market.question().to_lowercase();
                    words.iter().all(|word| question.contains(word))
                })
                .collect();
            let figures = if matches.is_empty() {
                HashMap::new()
            } else {
                load(matches.iter().map(|m| m.condition_id().to_string()).collect(), now + BROWSE_TIMEOUT).await
            };
            let direction = if dir == "ASC" { Direction::LowToHigh } else { Direction::HighToLow };
            let shown = shown(&matches, &figures, farmed, SortBy::read(&sort), direction);
            let tally = match (shown.rows.len(), markets.len()) {
                (_, all) if words.is_empty() => format!("{all} on your watchlist"),
                (matching, all) => format!("{matching} of {all} on your watchlist"),
            };
            let unread = match shown.unread {
                0 => None,
                1 => Some("Polymarket didn't answer for 1 market: figures missing".to_string()),
                n => Some(format!("Polymarket didn't answer for {n} markets: figures missing")),
            };
            Body::Table(Table { rows: shown.rows, tally, unread })
        }
    };
    render(&WatchlistResultsTemplate { body })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use std::time::Duration;

    use axum::body::Body;
    use axum::http::{header, Request, StatusCode};
    use chrono::{DateTime, Utc};
    use rust_decimal::Decimal;
    use rust_decimal_macros::dec;
    use tower::ServiceExt;
    use tower_sessions::Session;

    use crate::creds::CredentialStore;
    use crate::engine::ws_manager::AppState;
    use crate::rewards::market_liquidity::Liquidity;
    use crate::rewards::markets_browse::{RewardsMultiConfig, RewardsMultiMarket, RewardsMultiToken};
    use crate::rewards::watchlist_data::{Gamma, GammaMarket, Listed, Read, Rewards};
    use crate::web::markets::{liquidity_label, to_browse_row, BROWSE_SORTS, BROWSE_TIMEOUT};
    use crate::web::watchlist::{ConditionId, Watchlist, MAX_MARKETS};

    /// Condition id `n`, in a range no other test's markets use (the
    /// figures' cache is shared by the whole test run).
    fn cid(n: usize) -> String {
        format!("0x7ab1e{n:059x}")
    }

    fn watched(n: usize, question: &str) -> WatchedMarket {
        WatchedMarket::new(
            ConditionId::parse(&cid(n)).unwrap(),
            &format!("market-{n}"),
            question,
            Some(&format!("https://img.example/{n}.png")),
            &["Yes".to_string(), "No".to_string()],
            Utc::now(),
        )
        .unwrap()
    }

    fn token(outcome: &str, price: Decimal) -> RewardsMultiToken {
        RewardsMultiToken { token_id: String::new(), outcome: outcome.to_string(), price }
    }

    /// In the reward program at `rate` a day, Yes at `yes`.
    fn listed(n: usize, rate: Decimal, yes: Decimal) -> Read<Rewards> {
        Read::Known(Rewards::Listed(Listed {
            condition_id: cid(n),
            tokens: vec![token("Yes", yes), token("No", Decimal::ONE - yes)],
            rewards_config: vec![RewardsMultiConfig { rate_per_day: rate }],
            rewards_max_spread: dec!(4.5),
            rewards_min_size: dec!(200),
            market_competitiveness: Some(rate / dec!(100)),
        }))
    }

    fn ended() -> Read<Rewards> {
        Read::Known(Rewards::Ended)
    }

    fn in_days(days: i64) -> DateTime<Utc> {
        Utc::now() + chrono::Duration::days(days) + chrono::Duration::minutes(5)
    }

    fn gamma_market(spread: Decimal, volume: Decimal, ends: Option<DateTime<Utc>>) -> GammaMarket {
        GammaMarket {
            outcomes: vec![("Yes".to_string(), dec!(0.225)), ("No".to_string(), dec!(0.775))],
            spread: Some(spread),
            volume_24hr: Some(volume),
            liquidity: Liquidity::Known(dec!(21200)),
            ends_at: ends,
            closed: false,
        }
    }

    fn gamma(spread: Decimal, volume: Decimal, ends: Option<DateTime<Utc>>) -> Read<Gamma> {
        Read::Known(Gamma::Found(gamma_market(spread, volume, ends)))
    }

    fn figures(entries: Vec<(usize, Read<Rewards>, Read<Gamma>)>) -> HashMap<String, Figures> {
        entries.into_iter().map(|(n, rewards, gamma)| (cid(n), Figures { rewards, gamma })).collect()
    }

    /// The one row of market 1 with these figures.
    fn row_of(rewards: Read<Rewards>, gamma: Read<Gamma>, farmed: &[String]) -> (BrowseRow, usize) {
        let market = watched(1, "Will France hold a snap election before June 2027?");
        let known = figures(vec![(1, rewards, gamma)]);
        let mut shown = shown(&[&market], &known, farmed, SortBy::DailyRewards, Direction::HighToLow);
        assert_eq!(shown.rows.len(), 1, "a watched market always has its row");
        (shown.rows.remove(0), shown.unread)
    }

    /// The cells Find Markets' columns show, left to right.
    fn cells(row: &BrowseRow) -> [&str; 7] {
        [&row.daily_pool, &row.max_spread, &row.min_size, &row.spread_now, &row.volume_24hr, &row.liquidity, &row.ends]
    }

    fn prices(row: &BrowseRow) -> Vec<(&str, &str)> {
        row.outcomes.iter().map(String::as_str).zip(row.prices_cents.iter().map(String::as_str)).collect()
    }

    /// A market in the program with every figure known reads exactly as
    /// Find Markets' own row for the same market in Polymarket's listing.
    #[test]
    fn a_market_with_every_figure_reads_as_its_find_markets_row() {
        let ends = in_days(41);
        let farmed = [cid(1)];
        let (row, unread) =
            row_of(listed(1, dec!(1250.4), dec!(0.325)), gamma(dec!(0.01), dec!(621500), Some(ends)), &farmed);
        let listing: RewardsMultiMarket = serde_json::from_value(serde_json::json!({
            "condition_id": cid(1).to_uppercase(),
            "event_slug": "",
            "market_slug": "market-1",
            "image": "https://img.example/1.png",
            "question": "Will France hold a snap election before June 2027?",
            "rewards_max_spread": "4.5",
            "rewards_min_size": "200",
            "spread": "0.01",
            "end_date": ends.to_rfc3339(),
            "volume_24hr": "621500",
            "tokens": [{"token_id": "", "outcome": "Yes", "price": "0.325"}, {"token_id": "", "outcome": "No", "price": "0.675"}],
            "rewards_config": [{ "rate_per_day": "1250.4" }]
        }))
        .unwrap();
        let theirs = to_browse_row(listing, &farmed);
        assert_eq!(cells(&row), ["$1,250", "±4.5¢", "200", "1¢", "$621.5k", "$21.2k", "41d 0h"]);
        assert_eq!(cells(&row)[..5], cells(&theirs)[..5]);
        assert_eq!(row.ends, theirs.ends);
        assert_eq!(row.liquidity, liquidity_label(Some(Liquidity::Known(dec!(21200)))));
        assert_eq!(prices(&row), [("Yes", "32.5"), ("No", "67.5")]);
        assert_eq!(prices(&row), prices(&theirs));
        assert_eq!((row.condition_id.as_str(), row.market_slug.as_str()), (cid(1).as_str(), "market-1"));
        assert_eq!((row.question, row.image), (theirs.question, theirs.image));
        assert_eq!((row.qualifies_now, row.needs_two_sided, row.farming), (true, false, true));
        assert_eq!((theirs.qualifies_now, theirs.needs_two_sided, theirs.farming), (true, false, true));
        assert!(row.watched && !row.rewards_ended);
        assert_eq!(unread, 0);
    }

    #[test]
    fn a_market_you_do_not_farm_has_no_farming_badge_and_a_one_sided_price_its_tag() {
        let (row, _) = row_of(listed(1, dec!(95), dec!(0.05)), gamma(dec!(0.06), dec!(10), None), &[cid(2)]);
        assert!(!row.farming);
        assert!(row.needs_two_sided, "Yes at 5¢ scores two-sided only, as on Find Markets");
        assert!(!row.qualifies_now, "a 6¢ spread is outside the 4.5¢ zone");
        assert_eq!(row.ends, UNKNOWN, "no end date");
    }

    /// Out of the program: the row stays, flagged, with no reward figures
    /// and what Gamma still knows.
    #[test]
    fn a_market_out_of_the_program_keeps_its_row_without_reward_figures() {
        let (row, unread) = row_of(ended(), gamma(dec!(0.02), dec!(8500), Some(in_days(30))), &[]);
        assert!(row.rewards_ended && row.watched);
        assert_eq!(cells(&row), [UNKNOWN, UNKNOWN, UNKNOWN, "2¢", "$8.5k", "$21.2k", REWARDS_ENDED]);
        assert_eq!(prices(&row), [("Yes", "22.5"), ("No", "77.5")], "Gamma's prices");
        assert!(!row.qualifies_now && !row.needs_two_sided, "no zone to be inside of");
        assert_eq!(row.question, "Will France hold a snap election before June 2027?");
        assert_eq!(unread, 0, "an ended program is an answer, not a failure");
    }

    /// The reward read failed: no reward figures, but never "Rewards ended".
    #[test]
    fn a_failed_reward_read_shows_dashes_never_rewards_ended() {
        let (row, unread) = row_of(Read::Unread, gamma(dec!(0.02), dec!(8500), Some(in_days(30))), &[]);
        assert!(!row.rewards_ended);
        assert_eq!(cells(&row), [UNKNOWN, UNKNOWN, UNKNOWN, "2¢", "$8.5k", "$21.2k", "30d 0h"]);
        assert_eq!(prices(&row), [("Yes", "22.5"), ("No", "77.5")]);
        assert!(!row.qualifies_now && !row.needs_two_sided);
        assert_eq!(unread, 1);
    }

    #[test]
    fn a_failed_gamma_read_keeps_the_reward_figures_and_dashes_the_rest() {
        let (row, unread) = row_of(listed(1, dec!(320), dec!(0.445)), Read::Unread, &[]);
        assert_eq!(cells(&row), ["$320", "±4.5¢", "200", UNKNOWN, UNKNOWN, UNKNOWN, UNKNOWN]);
        assert_eq!(prices(&row), [("Yes", "44.5"), ("No", "55.5")], "the program's own prices");
        assert!(!row.qualifies_now, "an unknown spread is not inside the zone");
        assert!(!row.rewards_ended);
        assert_eq!(unread, 1);
    }

    /// Nothing answered: the saved snapshot still makes the row.
    #[test]
    fn when_nothing_was_read_the_saved_snapshot_still_makes_the_row() {
        let (row, unread) = row_of(Read::Unread, Read::Unread, &[cid(1)]);
        assert_eq!(row.question, "Will France hold a snap election before June 2027?");
        assert_eq!(row.image.as_deref(), Some("https://img.example/1.png"));
        assert_eq!((row.market_slug.as_str(), row.condition_id.as_str()), ("market-1", cid(1).as_str()));
        assert_eq!(prices(&row), [("Yes", UNKNOWN), ("No", UNKNOWN)], "the saved outcomes, no prices");
        assert_eq!(cells(&row), [UNKNOWN; 7]);
        assert!(row.watched && row.farming && !row.rewards_ended && !row.qualifies_now && !row.needs_two_sided);
        assert_eq!(unread, 1, "one market, however many of its reads failed");
    }

    #[test]
    fn a_market_gamma_does_not_have_misses_gammas_figures_without_counting_as_unanswered() {
        let (row, unread) = row_of(listed(1, dec!(320), dec!(0.445)), Read::Known(Gamma::Missing), &[]);
        assert_eq!(cells(&row), ["$320", "±4.5¢", "200", UNKNOWN, UNKNOWN, UNKNOWN, UNKNOWN]);
        assert_eq!(unread, 0);
        let (row, unread) = row_of_missing_everywhere();
        assert!(row.rewards_ended);
        assert_eq!(cells(&row), [UNKNOWN, UNKNOWN, UNKNOWN, UNKNOWN, UNKNOWN, UNKNOWN, REWARDS_ENDED]);
        assert_eq!(prices(&row), [("Yes", UNKNOWN), ("No", UNKNOWN)]);
        assert_eq!(unread, 0);
    }

    fn row_of_missing_everywhere() -> (BrowseRow, usize) {
        row_of(ended(), Read::Known(Gamma::Missing), &[])
    }

    /// A closed market has no book, so no spread; its last prices, volume
    /// and liquidity stand. Out of the program (the usual case) it reads
    /// "Rewards ended"; still listed, it reads "ended" like a market past
    /// its end date on Find Markets, even when its end date is yet to come.
    #[test]
    fn a_closed_market_reads_rewards_ended_or_ended_and_has_no_spread() {
        let closed = |ends: Option<DateTime<Utc>>| {
            Read::Known(Gamma::Found(GammaMarket {
                outcomes: vec![("Yes".to_string(), dec!(1)), ("No".to_string(), dec!(0))],
                liquidity: Liquidity::Known(dec!(0)),
                closed: true,
                ..gamma_market(dec!(0.001), dec!(10), ends)
            }))
        };
        let (row, unread) = row_of(ended(), closed(Some(in_days(-1))), &[]);
        assert!(row.rewards_ended);
        assert_eq!(cells(&row), [UNKNOWN, UNKNOWN, UNKNOWN, UNKNOWN, "$10", "$0", REWARDS_ENDED]);
        assert_eq!(prices(&row), [("Yes", "100"), ("No", "0")]);
        assert_eq!(unread, 0);
        for ends in [Some(in_days(-1)), Some(in_days(9)), None] {
            let (row, _) = row_of(listed(1, dec!(320), dec!(0.445)), closed(ends), &[]);
            assert!(!row.rewards_ended);
            assert_eq!(cells(&row), ["$320", "±4.5¢", "200", UNKNOWN, "$10", "$0", "ended"], "{ends:?}");
            assert!(!row.qualifies_now);
        }
        // An open market past its end date (a game still being played) reads the same.
        let (row, _) = row_of(listed(1, dec!(320), dec!(0.445)), gamma(dec!(0.01), dec!(10), Some(in_days(-1))), &[]);
        assert_eq!((row.ends.as_str(), row.spread_now.as_str(), row.qualifies_now), ("ended", "1¢", true));
    }

    /// Four markets whose figures differ on every sort key, one of them out
    /// of the program and one unread: for each key and direction, the known
    /// ones in order and the unknown ones last, in the watchlist's order.
    #[test]
    fn each_sort_orders_the_known_figures_and_puts_the_unknown_last_both_ways() {
        let markets = [watched(1, "A?"), watched(2, "B?"), watched(3, "C?"), watched(4, "D?"), watched(5, "E?")];
        let markets: Vec<&WatchedMarket> = markets.iter().collect();
        let known = figures(vec![
            // rate (and competition = rate / 100), spread, volume, end date
            (1, listed(1, dec!(300), dec!(0.5)), gamma(dec!(0.03), dec!(100), Some(in_days(2)))),
            (2, Read::Unread, Read::Unread),
            (3, listed(3, dec!(100), dec!(0.5)), gamma(dec!(0.01), dec!(300), Some(in_days(3)))),
            (4, ended(), gamma(dec!(0.02), dec!(200), None)),
            (5, listed(5, dec!(200), dec!(0.5)), Read::Known(Gamma::Missing)),
        ]);
        let order = |by: SortBy, direction: Direction| -> String {
            let shown = shown(&markets, &known, &[], by, direction);
            assert_eq!(shown.unread, 1);
            shown.rows.iter().map(|r| r.question.trim_end_matches('?')).collect()
        };
        use Direction::{HighToLow, LowToHigh};
        for by in [SortBy::DailyRewards, SortBy::Competition] {
            assert_eq!(order(by, HighToLow), "AECBD", "{by:?}");
            assert_eq!(order(by, LowToHigh), "CEABD", "{by:?}");
        }
        assert_eq!(order(SortBy::Spread, HighToLow), "ADCBE");
        assert_eq!(order(SortBy::Spread, LowToHigh), "CDABE");
        assert_eq!(order(SortBy::Volume, HighToLow), "CDABE");
        assert_eq!(order(SortBy::Volume, LowToHigh), "ADCBE");
        assert_eq!(order(SortBy::EndDate, HighToLow), "CABDE");
        assert_eq!(order(SortBy::EndDate, LowToHigh), "ACBDE");
    }

    #[test]
    fn equal_figures_keep_the_watchlists_order() {
        let markets = [watched(1, "A?"), watched(2, "B?"), watched(3, "C?")];
        let markets: Vec<&WatchedMarket> = markets.iter().collect();
        let same = |n| (n, listed(n, dec!(50), dec!(0.5)), gamma(dec!(0.01), dec!(7), None));
        let known = figures(vec![same(1), same(2), same(3)]);
        for direction in [Direction::HighToLow, Direction::LowToHigh] {
            let shown = shown(&markets, &known, &[], SortBy::DailyRewards, direction);
            let order: String = shown.rows.iter().map(|r| r.question.trim_end_matches('?')).collect();
            assert_eq!(order, "ABC", "{direction:?}");
        }
    }

    /// Every sort Find Markets offers has an order of its own here.
    #[test]
    fn every_find_markets_sort_is_a_sort_of_the_watchlist() {
        let sorts: std::collections::HashSet<SortBy> = BROWSE_SORTS.iter().map(|key| SortBy::read(key)).collect();
        assert_eq!(sorts.len(), BROWSE_SORTS.len());
        assert_eq!(SortBy::read("rate_per_day"), SortBy::DailyRewards);
        assert_eq!(SortBy::read("end_date"), SortBy::EndDate);
    }

    // ── The fragment ────────────────────────────────────────────────────────

    /// The tab's query string as the browser sends it.
    fn params(query: &str) -> BrowseParams {
        let url = reqwest::Url::parse(&format!("http://dashboard/markets/browse/watchlist?{query}")).unwrap();
        BrowseParams::read(&url.query_pairs().map(|(k, v)| (k.into_owned(), v.into_owned())).collect::<Vec<_>>())
    }

    /// The fragment for `query` over `markets` (newest first), every market
    /// with `known`'s figures, and the condition ids the figures were asked
    /// for (`None`: nothing was asked).
    async fn fragment(
        query: &str,
        markets: Vec<WatchedMarket>,
        known: HashMap<String, Figures>,
    ) -> (String, Option<Vec<String>>) {
        let asked = Mutex::new(None);
        let Html(html) = results_from(&params(query), &[], Ok(markets.into()), Instant::now(), |ids, _| {
            *asked.lock().unwrap() = Some(ids);
            async { known }
        })
        .await;
        (unescaped(&html), asked.into_inner().unwrap())
    }

    /// `html` with its escaped `&` and `'` read back, as a browser shows them.
    fn unescaped(html: &str) -> String {
        html.replace("&#39;", "'").replace("&#38;", "&")
    }

    /// Which of `questions` the fragment shows, in the order it shows them.
    fn order<'a>(html: &str, questions: &[&'a str]) -> Vec<&'a str> {
        let mut found: Vec<(usize, &str)> = questions.iter().filter_map(|q| html.find(q).map(|at| (at, *q))).collect();
        found.sort_unstable();
        found.into_iter().map(|(_, q)| q).collect()
    }

    fn three() -> (Vec<WatchedMarket>, HashMap<String, Figures>) {
        let markets = vec![
            watched(1, "Will Ethereum hit $4,000 before February?"),
            watched(2, "Will the Oklahoma City Thunder win the 2027 NBA Finals?"),
            watched(3, "Will France hold a snap election before June 2027?"),
        ];
        let known = figures(vec![
            (1, listed(1, dec!(320), dec!(0.445)), gamma(dec!(0.01), dec!(276400), Some(in_days(41)))),
            (2, listed(2, dec!(1250), dec!(0.325)), gamma(dec!(0.01), dec!(621500), Some(in_days(181)))),
            (3, ended(), gamma(dec!(0.02), dec!(8500), None)),
        ]);
        (markets, known)
    }

    const ETH: &str = "Will Ethereum hit $4,000 before February?";
    const OKC: &str = "Will the Oklahoma City Thunder win the 2027 NBA Finals?";
    const FRANCE: &str = "Will France hold a snap election before June 2027?";
    const EMPTY: &str = "No markets on your watchlist. Star a market in All markets to keep it here.";

    #[tokio::test]
    async fn the_tab_lists_every_watched_market_under_find_markets_columns() {
        let (markets, known) = three();
        let (html, asked) = fragment("", markets, known).await;
        assert_eq!(asked, Some(vec![cid(1), cid(2), cid(3)]), "figures are asked for once, for the whole list");
        let head: String = html.split("<thead>").nth(1).unwrap().split("</thead>").next().unwrap().to_string();
        let columns: Vec<&str> =
            head.split("<th").skip(1).filter_map(|th| th.split_once('>')).map(|(_, text)| text).collect();
        let names: Vec<&str> = columns.iter().map(|c| c.split('<').next().unwrap()).collect();
        assert_eq!(
            names,
            ["Market", "Daily rewards", "Zone", "Min size", "Spread now", "24h vol", "Liquidity", "Ends", ""]
        );
        assert_eq!(order(&html, &[ETH, OKC, FRANCE]), [OKC, ETH, FRANCE], "daily rewards, high to low, ended last");
        for cell in ["$1,250", "$320", "$621.5k", "$276.4k", "$8.5k", "$21.2k", "181d 0h", "41d 0h", REWARDS_ENDED] {
            assert!(html.contains(cell), "{cell}: {html}");
        }
        assert!(html.contains(r#"<span class="browse-tally" role="status">3 on your watchlist</span>"#), "{html}");
        assert!(!html.contains("didn't answer") && !html.contains(EMPTY) && !html.contains("alert err"), "{html}");
        let (_, foot) = html.split_once(r#"<tr id="browse-more">"#).expect("footer row");
        assert!(!foot.contains("<button") && !foot.contains("hx-get"), "every row at once, no Load more: {foot}");
        assert!(html.contains(r#"<table class="tbl" id="browse-table">"#), "the row styles hang on the id: {html}");
        assert!(!html.contains("browse-state"), "the page keeps the address bar on this tab: {html}");
        // The ended market's row is the dimmed one.
        let rows: Vec<&str> = html.split("<tr").filter(|tr| tr.contains("/markets/view?slug=")).collect();
        let dimmed: Vec<bool> =
            rows.iter().map(|row| row.split('>').next().is_some_and(|tag| tag.contains("dim"))).collect();
        assert_eq!(dimmed, [false, false, true], "{html}");
    }

    #[tokio::test]
    async fn markets_polymarket_did_not_answer_for_are_counted_under_the_table() {
        let (markets, mut known) = three();
        known.insert(cid(1), Figures { rewards: Read::Unread, gamma: Read::Unread });
        let (html, _) = fragment("", markets.clone(), known.clone()).await;
        assert!(html.contains("Polymarket didn't answer for 1 market: figures missing"), "{html}");
        assert_eq!(order(&html, &[ETH, OKC, FRANCE]), [OKC, ETH, FRANCE], "the row is kept, after the known ones");
        assert!(html.contains("3 on your watchlist"), "{html}");

        known.insert(cid(2), Figures { rewards: Read::Unread, gamma: gamma(dec!(0.01), dec!(1), None) });
        let (html, _) = fragment("", markets.clone(), known).await;
        assert!(html.contains("Polymarket didn't answer for 2 markets: figures missing"), "{html}");

        // Nothing answered at all, or a loader that left markets out: every row still shows.
        let (html, _) = fragment("", markets, HashMap::new()).await;
        assert!(html.contains("Polymarket didn't answer for 3 markets: figures missing"), "{html}");
        assert_eq!(order(&html, &[ETH, OKC, FRANCE]), [ETH, OKC, FRANCE], "in the watchlist's order");
        assert!(!html.contains(REWARDS_ENDED), "unread is never ended: {html}");
        assert!(html.contains("3 on your watchlist"), "{html}");
    }

    /// A price that isn't known is a bare dash, never "—¢"; a known price
    /// reads as it always has.
    #[tokio::test]
    async fn an_unknown_price_is_a_dash_without_a_cent_sign() {
        let (markets, mut known) = three();
        known.insert(cid(1), Figures { rewards: Read::Unread, gamma: Read::Unread });
        let (html, _) = fragment("", markets, known).await;
        assert!(!html.contains("—¢"), "{html}");
        let row = |question: &str| html.split("<tr").find(|tr| tr.contains(question)).expect("the market's row");
        assert!(
            row(ETH).contains(r#"Yes <span class="num">—</span> · No <span class="num">—</span>"#),
            "the saved outcomes, each with a dash: {html}"
        );
        assert!(
            row(OKC).contains(r#"Yes <span class="num">32.5¢</span> · No <span class="num">67.5¢</span>"#),
            "known prices keep their cent sign: {html}"
        );
    }

    #[tokio::test]
    async fn search_narrows_the_list_by_question_before_any_figure_is_read() {
        let (markets, known) = three();
        let (html, asked) = fragment("q=+WILL++thunder+", markets.clone(), known.clone()).await;
        assert_eq!(order(&html, &[ETH, OKC, FRANCE]), [OKC], "every word, in any case and order");
        assert_eq!(asked, Some(vec![cid(2)]), "only the matches are read");
        assert!(html.contains("1 of 3 on your watchlist"), "{html}");

        let (html, asked) = fragment("q=before&sort=volume_24hr&dir=ASC", markets.clone(), known.clone()).await;
        assert_eq!(order(&html, &[ETH, OKC, FRANCE]), [FRANCE, ETH], "the sort applies to the matches");
        assert_eq!(asked, Some(vec![cid(1), cid(3)]));
        assert!(html.contains("2 of 3 on your watchlist"), "{html}");

        let (html, asked) = fragment("q=nothing+like+it", markets, known).await;
        assert_eq!(asked, None, "no match, no read");
        assert!(html.contains("No markets on your watchlist match your search."), "{html}");
        assert!(html.contains("0 of 3 on your watchlist"), "{html}");
        assert!(!html.contains(EMPTY), "not the empty watchlist's words: {html}");
        assert!(order(&html, &[ETH, OKC, FRANCE]).is_empty());
    }

    #[tokio::test]
    async fn an_empty_watchlist_says_how_to_fill_it_and_links_back_to_all_markets() {
        for query in ["", "q=thunder&sort=spread"] {
            let (html, asked) = fragment(query, Vec::new(), HashMap::new()).await;
            assert_eq!(asked, None);
            assert!(html.contains(&format!("<div>{EMPTY}</div>")), "{html}");
            assert!(html.contains(r#"<a class="btn sm" href="/markets/browse">All markets</a>"#), "{html}");
            assert!(!html.contains("<table") && !html.contains("on your watchlist match"), "{html}");
            assert!(!html.contains("alert err"), "{html}");
        }
    }

    #[tokio::test]
    async fn a_watchlist_that_could_not_be_loaded_is_an_error_not_an_empty_list() {
        let broken = Watchlist::unavailable("/data/watchlist.json is not a watchlist (line 1, column 2)".to_string());
        let Html(html) = results_from(&params(""), &[], broken.list(), Instant::now(), |_, _| async {
            panic!("nothing to read figures for")
        })
        .await;
        assert!(html.contains(r#"class="alert err" role="alert""#), "{html}");
        assert!(
            html.contains(
                "Your watchlist couldn't be loaded, so it can't be shown or changed until the bot is restarted: \
                 /data/watchlist.json is not a watchlist (line 1, column 2)"
            ),
            "{html}"
        );
        assert!(!html.contains(EMPTY) && !html.contains("<table"), "{html}");
    }

    #[tokio::test]
    async fn a_full_watchlist_shows_all_its_rows_at_once() {
        let markets: Vec<WatchedMarket> = (0..MAX_MARKETS).map(|n| watched(n, &format!("Market {n:03}?"))).collect();
        let known = (0..MAX_MARKETS)
            .map(|n| (cid(n), Figures { rewards: listed(n, Decimal::from(n + 1), dec!(0.5)), gamma: Read::Unread }))
            .collect();
        let (html, asked) = fragment("", markets, known).await;
        assert_eq!(asked.map(|ids| ids.len()), Some(MAX_MARKETS), "one read for the whole list");
        assert_eq!(html.split("<tr").filter(|tr| tr.contains("/markets/view?slug=")).count(), MAX_MARKETS);
        assert!(html.find("Market 199?").unwrap() < html.find("Market 000?").unwrap(), "sorted: {}", html.len());
        assert!(html.contains("200 on your watchlist"), "{}", html.len());
        assert!(html.contains("Polymarket didn't answer for 200 markets: figures missing"), "{}", html.len());
    }

    #[tokio::test]
    async fn a_question_is_shown_as_text() {
        let markets = vec![watched(1, r#"<script>alert("x")</script> & co?"#)];
        let (html, _) = fragment("", markets, HashMap::new()).await;
        assert!(!html.contains("<script>"), "{html}");
        assert!(html.contains("script") && html.contains("co?"), "{html}");
    }

    #[tokio::test]
    async fn the_figures_are_given_find_markets_time_limit_and_the_farmed_markets_their_badge() {
        let (markets, known) = three();
        let now = Instant::now();
        let deadline = Mutex::new(None);
        let Html(html) = results_from(&params(""), &[cid(2)], Ok(markets.into()), now, |_, by| {
            *deadline.lock().unwrap() = Some(by);
            async { known }
        })
        .await;
        assert_eq!(deadline.into_inner().unwrap(), Some(now + BROWSE_TIMEOUT));
        assert_eq!(BROWSE_TIMEOUT, Duration::from_secs(15));
        assert_eq!(html.matches("farming").count(), 1, "{html}");
    }

    // ── Through the router ──────────────────────────────────────────────────

    /// A data directory removed when the test ends.
    struct TempDir(std::path::PathBuf);
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// A dashboard over a fresh data directory with its password set.
    fn dashboard() -> (WebState, TempDir) {
        let dir = TempDir(std::env::temp_dir().join(format!("pf-watchlist-view-{}", uuid::Uuid::new_v4())));
        let store = CredentialStore::open(dir.0.join("data")).unwrap();
        store.set_password("test-password-123").unwrap();
        let engine = Arc::new(tokio::sync::RwLock::new(AppState::new(dir.0.join("data").join("markets.json"))));
        (WebState::new(Arc::new(store), engine), dir)
    }

    async fn signed_in(state: &WebState) -> String {
        let session = Session::new(None, Arc::new(state.sessions.clone()), None);
        crate::web::auth::begin_session(&session, state).await;
        session.save().await.unwrap();
        format!("polyfarmer_session={}", session.id().unwrap())
    }

    async fn get(state: &WebState, uri: &str, cookie: Option<&str>, htmx: bool) -> axum::response::Response {
        let mut request = Request::builder().uri(uri);
        if let Some(cookie) = cookie {
            request = request.header(header::COOKIE, cookie);
        }
        if htmx {
            request = request.header("HX-Request", "true");
        }
        crate::web::router(state.clone()).oneshot(request.body(Body::empty()).unwrap()).await.unwrap()
    }

    async fn body(response: axum::response::Response) -> String {
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 20).await.unwrap();
        unescaped(std::str::from_utf8(&bytes).unwrap())
    }

    /// The owner's watchlist through the real route: the markets saved in
    /// the dashboard's own store, their figures from the shared cache (put
    /// there as if just read, so nothing is asked of Polymarket).
    #[tokio::test]
    async fn the_route_shows_a_signed_in_owner_the_saved_watchlist() {
        let (state, _dir) = dashboard();
        let cookie = signed_in(&state).await;

        let empty = get(&state, "/markets/browse/watchlist", Some(&cookie), true).await;
        assert_eq!(empty.status(), StatusCode::OK);
        assert!(body(empty).await.contains(EMPTY));

        // Ids of this test alone: the cache is shared.
        let (first, second) = (900_001, 900_002);
        for (n, question) in [(first, "Will the route test pass?"), (second, "Will the route sort its rows?")] {
            state.watchlist.add(watched(n, question)).await.unwrap();
        }
        let known = figures(vec![
            (first, listed(first, dec!(40), dec!(0.5)), gamma(dec!(0.01), dec!(900), Some(in_days(3)))),
            (second, ended(), Read::Known(Gamma::Missing)),
        ]);
        for (id, read) in &known {
            watchlist_data::seed(id, read);
        }
        state.engine.write().await.configs.push(crate::types::MarketConfig {
            condition_id: cid(first).to_uppercase(),
            ..crate::engine::test_support::leg("route", dec!(0.01))
        });

        let response = get(&state, "/markets/browse/watchlist?sort=rate_per_day&dir=DESC", Some(&cookie), true).await;
        assert_eq!(response.status(), StatusCode::OK);
        let html = body(response).await;
        let questions = ["Will the route test pass?", "Will the route sort its rows?"];
        assert_eq!(order(&html, &questions), questions, "{html}");
        for text in ["$40", "$900", "3d 0h", REWARDS_ENDED, "2 on your watchlist", "farming"] {
            assert!(html.contains(text), "{text}: {html}");
        }
        assert!(!html.contains("didn't answer"), "{html}");

        let searched = get(&state, "/markets/browse/watchlist?q=SORT", Some(&cookie), true).await;
        let html = body(searched).await;
        assert_eq!(order(&html, &questions), ["Will the route sort its rows?"], "{html}");
        assert!(html.contains("1 of 2 on your watchlist"), "{html}");
    }

    #[tokio::test]
    async fn the_route_says_so_when_the_watchlist_file_could_not_be_loaded() {
        let (state, _dir) = dashboard();
        let state = state.with_watchlist(Watchlist::unavailable("watchlist.json is version 7".to_string()));
        let cookie = signed_in(&state).await;
        let response = get(&state, "/markets/browse/watchlist", Some(&cookie), true).await;
        assert_eq!(response.status(), StatusCode::OK, "htmx swaps the message in");
        let html = body(response).await;
        assert!(html.contains("watchlist.json is version 7") && html.contains("alert err"), "{html}");
        assert!(!html.contains(EMPTY), "{html}");
    }

    /// What the answer's `HX-Trigger` carries, when it has one.
    fn triggered(response: &axum::response::Response) -> Option<serde_json::Value> {
        let header = response.headers().get("HX-Trigger")?;
        Some(serde_json::from_str(header.to_str().unwrap()).unwrap())
    }

    /// Every answer over a usable watchlist says how many markets are on it
    /// (all of them, not the search's matches), so the tab switch's count is
    /// right in a browser tab that didn't make the change.
    #[tokio::test]
    async fn every_answer_over_a_usable_watchlist_carries_its_size() {
        let (state, _dir) = dashboard();
        let cookie = signed_in(&state).await;
        let size = |n: u64| Some(serde_json::json!({ "pf-watch-count": { "count": n } }));

        let empty = get(&state, "/markets/browse/watchlist", Some(&cookie), true).await;
        assert_eq!(triggered(&empty), size(0));
        assert!(body(empty).await.contains(EMPTY));

        // Ids of this test alone: the cache is shared.
        let (first, second, third) = (900_011, 900_012, 900_013);
        let questions = ["Will the count be sent?", "Will the count ignore the search?", "Will a third market count?"];
        for (n, question) in [first, second, third].into_iter().zip(questions) {
            state.watchlist.add(watched(n, question)).await.unwrap();
        }
        let known = figures(vec![
            (first, listed(first, dec!(40), dec!(0.5)), gamma(dec!(0.01), dec!(900), Some(in_days(3)))),
            (second, ended(), Read::Known(Gamma::Missing)),
            (third, listed(third, dec!(7), dec!(0.2)), gamma(dec!(0.02), dec!(50), None)),
        ]);
        for (id, read) in &known {
            watchlist_data::seed(id, read);
        }

        let table = get(&state, "/markets/browse/watchlist?sort=rate_per_day&dir=DESC", Some(&cookie), true).await;
        assert_eq!(triggered(&table), size(3));
        assert!(body(table).await.contains("3 on your watchlist"));

        let searched = get(&state, "/markets/browse/watchlist?q=search", Some(&cookie), true).await;
        assert_eq!(triggered(&searched), size(3), "the whole list, not the one match");
        assert!(body(searched).await.contains("1 of 3 on your watchlist"));

        let no_match = get(&state, "/markets/browse/watchlist?q=nothing+like+this", Some(&cookie), true).await;
        assert_eq!(triggered(&no_match), size(3));
        assert!(body(no_match).await.contains("0 of 3 on your watchlist"));
    }

    #[tokio::test]
    async fn an_answer_without_a_usable_watchlist_carries_no_size() {
        let (state, _dir) = dashboard();
        let state = state.with_watchlist(Watchlist::unavailable("watchlist.json is version 7".to_string()));
        let cookie = signed_in(&state).await;
        let response = get(&state, "/markets/browse/watchlist", Some(&cookie), true).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(triggered(&response), None, "no count is known, so none is sent");
        assert!(body(response).await.contains("watchlist.json is version 7"));

        let (state, _dir) = dashboard();
        let stranger = get(&state, "/markets/browse/watchlist", Some("polyfarmer_session=not-a-session"), true).await;
        assert_eq!(stranger.status(), StatusCode::NO_CONTENT);
        assert_eq!(triggered(&stranger), None, "nor to a visitor who is not signed in");
    }

    #[tokio::test]
    async fn the_route_sends_a_visitor_who_is_not_signed_in_to_the_login_page() {
        let (state, _dir) = dashboard();
        state.watchlist.add(watched(900_003, "Will a stranger see this?")).await.unwrap();
        let plain = get(&state, "/markets/browse/watchlist", None, false).await;
        assert_eq!(plain.status(), StatusCode::SEE_OTHER);
        assert_eq!(plain.headers().get(header::LOCATION).unwrap(), "/login");
        assert!(!body(plain).await.contains("stranger"));
        let htmx = get(&state, "/markets/browse/watchlist", Some("polyfarmer_session=not-a-session"), true).await;
        assert_eq!(htmx.status(), StatusCode::NO_CONTENT);
        assert_eq!(htmx.headers().get("hx-redirect").unwrap(), "/login");
        assert!(!body(htmx).await.contains("stranger"));
    }
}

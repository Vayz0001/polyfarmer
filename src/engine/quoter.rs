use crate::engine::orderbook::TokenBook;
use crate::engine::zone::{Zone, ZoneTerms};
use crate::types::{MarketConfig, OrderStatus};
use chrono::Utc;
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use std::time::Duration;
use tokio::time::Instant;

/// How long a higher protected fallback must stand, without a break, before a
/// fallback order below it moves up there ([`evaluate_climbing`]).
pub const CLIMB_AFTER: Duration = Duration::from_secs(5);

/// Since when a leg's live order has had a higher protected fallback above
/// it, without a break ([`evaluate_climbing`]). The engine keeps one per leg
/// between evaluations (`AppState::climb_since`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClimbClock {
    /// The order it runs for: any other order starts afresh.
    pub order_id: String,
    pub since: Instant,
}

impl ClimbClock {
    /// When the order moves up, if the higher fallback still stands then.
    pub fn due(&self) -> Instant {
        self.since + CLIMB_AFTER
    }
}

/// The action the quoter wants to take for a single market config this cycle.
#[derive(Debug, Clone, PartialEq)]
pub enum QuoteAction {
    /// Place a new GTC BUY at this price (no active order exists)
    Place { price: Decimal },
    /// Cancel existing order — reason included for alerts
    Cancel { order_id: String, reason: CancelReason },
    /// Cancel existing order then immediately re-place at new price
    Replace { order_id: String, new_price: Decimal },
    /// Do nothing — conditions still met and order price is still valid
    Hold,
    /// Market expired or paused — cancel if active, then do nothing
    Deactivate { order_id: Option<String>, reason: DeactivateReason },
}

#[derive(Debug, Clone, PartialEq)]
pub enum CancelReason {
    DepthDropped,
    /// Two-sided-only market and the other outcome's order isn't up
    /// (`engine::pairing`).
    OtherSideDown,
    /// Two-sided-only market and only this outcome is farmed (`engine::pairing`).
    OneSidedNotRewarded,
    /// Reward-zone fallback on: a protected order below a thin target no
    /// longer earns (the midpoint moved away) and the zone has no protected
    /// price to move it to.
    OutOfZone,
}

impl CancelReason {
    /// Why the order was cancelled, for the Activity alert.
    pub fn describe(&self) -> &'static str {
        match self {
            CancelReason::DepthDropped => "depth ahead fell below your minimum",
            CancelReason::OtherSideDown => {
                "the other side has no live order, and below 10¢ or above 90¢ Polymarket only rewards both sides together"
            }
            CancelReason::OneSidedNotRewarded => {
                "below 10¢ or above 90¢ Polymarket only rewards both sides together, and only this side is farmed"
            }
            CancelReason::OutOfZone => "the price left the reward zone",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum DeactivateReason {
    Expired,
    Paused,
    Volatility,
}

/// Evaluate what action to take for a single config given the current book state.
///
/// Called:
///   - On every price_change event for the token (primary trigger)
///   - On a 30s fallback timer for all active configs
///
/// `own` lists our own orders resting on this token (price, USD), this leg's
/// included: they are in the public book, but depth ahead must be other
/// people's money, or a re-peg could count its own old order as protection.
///
/// Does NOT perform any I/O — pure logic, returns an action for the caller to execute.
///
/// Without the reward zone: [`evaluate_zoned`] with none.
pub fn evaluate(
    config: &MarketConfig,
    book: &TokenBook,
    status: &OrderStatus,
    own: &[(Decimal, Decimal)],
) -> QuoteAction {
    evaluate_zoned(config, book, status, own, None)
}

/// What a leg whose market has the reward-zone fallback on, and whose
/// program's terms are known, brings to [`evaluate_zoned`].
#[derive(Debug, Clone, Copy)]
pub struct ZoneInput<'a> {
    pub terms: ZoneTerms,
    /// Our orders on the market's other outcome (price, USD). They show in
    /// this book as asks, and are no evidence of the midpoint.
    pub other_outcome: &'a [(Decimal, Decimal)],
}

/// [`evaluate`], with the reward-zone fallback when `zone` is given and this
/// book gives a zone ([`Zone::estimate`]); without either it is exactly
/// [`evaluate`]. The zone never grants a placement [`evaluate`] wouldn't make:
/// it only offers another price where [`evaluate`] holds. An idle leg whose
/// target is thin places at the fallback ([`Zone::fallback`]: the highest
/// protected price in the zone below the target). A protected order below a
/// thin target that no longer earns moves to the fallback, or comes off
/// ([`CancelReason::OutOfZone`]) when there is none. One that still earns
/// holds, even below a higher fallback: that move needs a climb clock
/// ([`evaluate_climbing`]).
pub fn evaluate_zoned(
    config: &MarketConfig,
    book: &TokenBook,
    status: &OrderStatus,
    own: &[(Decimal, Decimal)],
    zone: Option<ZoneInput<'_>>,
) -> QuoteAction {
    quote_zoned(config, book, status, own, zone, |_, _| QuoteAction::Hold)
}

/// [`evaluate_zoned`] at `now` for a leg whose climb clock is `clock`, and the
/// leg's clock after it. A live order below a thin target, protected and
/// still earning, with a higher protected fallback above it (the price an
/// idle leg would take now: [`Zone::fallback`]) holds while the clock runs,
/// then moves straight up to that fallback (a Replace, several ticks at once
/// if need be) once the clock has run [`CLIMB_AFTER`]. The clock starts on
/// the first evaluation that finds such a fallback and is dropped (`None`) on
/// the first that doesn't, whatever the reason, so a fallback that flickers
/// starts it again; another order starts its own. Every other decision is
/// [`evaluate_zoned`]'s, at once: a pull for lost depth, the gap check, a move
/// or pull for leaving the zone, a move back up to the target.
pub fn evaluate_climbing(
    config: &MarketConfig,
    book: &TokenBook,
    status: &OrderStatus,
    own: &[(Decimal, Decimal)],
    zone: Option<ZoneInput<'_>>,
    clock: Option<&ClimbClock>,
    now: Instant,
) -> (QuoteAction, Option<ClimbClock>) {
    let mut kept = None;
    let action = quote_zoned(config, book, status, own, zone, |order_id, higher| {
        let since = clock.filter(|c| c.order_id == order_id).map_or(now, |c| c.since);
        kept = Some(ClimbClock { order_id: order_id.to_string(), since });
        if now.saturating_duration_since(since) >= CLIMB_AFTER {
            QuoteAction::Replace { order_id: order_id.to_string(), new_price: higher }
        } else {
            QuoteAction::Hold
        }
    });
    (action, kept)
}

/// [`evaluate_zoned`], with `climb` deciding for a live order below a higher
/// protected fallback, which [`evaluate_zoned`] holds: given the order's id
/// and that fallback.
fn quote_zoned(
    config: &MarketConfig,
    book: &TokenBook,
    status: &OrderStatus,
    own: &[(Decimal, Decimal)],
    zone: Option<ZoneInput<'_>>,
    climb: impl FnOnce(&str, Decimal) -> QuoteAction,
) -> QuoteAction {
    // ── 1. Deactivate checks (highest priority) ────────────────────────────
    // Paused or expired with nothing to cancel (Idle): hold, so the alert fires
    // once, not on every book update. Cancelling: hold, its cancel is in flight
    // or retried by the timer (placer::confirm_stuck_cancel). A volatility trip
    // on an unpaused leg fires whatever the status, even with no order, so the
    // pause is saved; the leg then holds as paused.
    if matches!(status, OrderStatus::Cancelling { .. }) {
        if !config.paused && volatility_tripped(config, book) {
            return QuoteAction::Deactivate { order_id: live_order_id(status), reason: DeactivateReason::Volatility };
        }
        return QuoteAction::Hold;
    }
    if config.paused {
        let order_id = live_order_id(status);
        if order_id.is_none() && matches!(status, OrderStatus::Idle) {
            return QuoteAction::Hold;
        }
        return QuoteAction::Deactivate { order_id, reason: DeactivateReason::Paused };
    }
    if Utc::now() >= config.expires_at {
        let order_id = live_order_id(status);
        if order_id.is_none() && matches!(status, OrderStatus::Idle) {
            return QuoteAction::Hold;
        }
        return QuoteAction::Deactivate { order_id, reason: DeactivateReason::Expired };
    }
    if volatility_tripped(config, book) {
        // Idle too: holding would leave an unpaused leg waiting silently until
        // the price came back, which auto-pause promises not to do.
        return QuoteAction::Deactivate { order_id: live_order_id(status), reason: DeactivateReason::Volatility };
    }

    // ── 2. Skip while a placement is in flight (Cancelling held above) ─────
    if matches!(status, OrderStatus::Placing { .. }) {
        return QuoteAction::Hold;
    }

    let Some(best_bid) = book.best_bid else {
        // No bids: nothing is ahead of a live order, so one that needs depth
        // ahead is unprotected. With no order there is no price to quote from.
        return match status {
            OrderStatus::Live { order_id, .. } if config.min_depth_between > dec!(0) => {
                QuoteAction::Cancel { order_id: order_id.clone(), reason: CancelReason::DepthDropped }
            }
            _ => QuoteAction::Hold,
        };
    };

    // ── 3. Compute target price (snapped to tick, always ≤ best_bid - distance) ──
    let raw_target = best_bid - config.distance;
    if raw_target <= dec!(0) {
        // Degenerate market — best_bid is too low to quote below it. Pull a
        // live order; with none, hold (a Cancel needs an order id).
        return match live_order_id(status) {
            Some(order_id) => QuoteAction::Cancel { order_id, reason: CancelReason::DepthDropped },
            None => QuoteAction::Hold,
        };
    }
    let target = TokenBook::snap_to_tick(raw_target, config.tick_size);
    // Worked out only where a decision would otherwise hold.
    let zone_of_book = || zone.and_then(|z| Zone::estimate(book, own, z.other_outcome, &z.terms, config.tick_size));
    let fallback = |z: Zone| z.fallback(book, own, config.min_depth_between, config.order_size, target);

    match status {
        OrderStatus::Idle => {
            let depth = book.others_depth_between(target, best_bid, own);
            if depth >= config.min_depth_between {
                QuoteAction::Place { price: target }
            } else if let Some(price) = zone_of_book().and_then(fallback) {
                QuoteAction::Place { price }
            } else {
                QuoteAction::Hold // wait for depth to build up
            }
        }

        OrderStatus::Live { order_id, price: current_price } => {
            // ── Is our EXISTING order still protected? Checked first ───────
            // Check depth between the current order price and best_bid, not the
            // target: using the target would cancel a still-protected order just
            // because depth is thin at a position we haven't moved to yet. An
            // unprotected order is pulled with a verified cancel whatever the
            // target offers: a re-peg can be skipped (heartbeat lost, re-peg
            // back-off, a failing tick read) and would leave it on the book.
            let current_depth = book.others_depth_between(*current_price, best_bid, own);
            if current_depth < config.min_depth_between {
                return QuoteAction::Cancel { order_id: order_id.clone(), reason: CancelReason::DepthDropped };
            }

            // ── Gap check: if best_bid moved into our order we MUST move ──
            // Still protected, but the position is invalid: we can't stay here.
            // No depth check needed for the target: it is below our current
            // price, so it has at least the depth ahead our order has (enough,
            // checked above).
            let gap = best_bid - *current_price;
            if gap < config.distance {
                return QuoteAction::Replace { order_id: order_id.clone(), new_price: target };
            }

            // ── Should we move to follow best_bid? ────────────────────────
            // best_bid moved away — target shifted. Only replace if the new position
            // is safe. If depth at target is thin, keep the existing protected order.
            if target != *current_price {
                let target_depth = book.others_depth_between(target, best_bid, own);
                if target_depth >= config.min_depth_between {
                    return QuoteAction::Replace { order_id: order_id.clone(), new_price: target };
                }
                // Below a thin target, an order that earns nothing moves to
                // the fallback, which is above the exit floor and so above
                // the order; with no fallback it comes off. One that still
                // earns stays, unless there is a higher fallback: then
                // `climb` decides. The order is protected, so a Replace that
                // stops before its cancel leaves nothing unprotected.
                if *current_price < target {
                    if let Some(z) = zone_of_book() {
                        let best = fallback(z);
                        if !z.still_earns(*current_price) {
                            return match best {
                                Some(new_price) => QuoteAction::Replace { order_id: order_id.clone(), new_price },
                                None => {
                                    QuoteAction::Cancel { order_id: order_id.clone(), reason: CancelReason::OutOfZone }
                                }
                            };
                        }
                        if let Some(higher) = best.filter(|p| p > current_price) {
                            return climb(order_id, higher);
                        }
                    }
                }
                return QuoteAction::Hold;
            }

            QuoteAction::Hold
        }

        OrderStatus::Cancelling { .. } | OrderStatus::Placing { .. } => QuoteAction::Hold, // handled above
    }
}

/// The best bid has moved at least `max_volatility` from where the leg started.
fn volatility_tripped(config: &MarketConfig, book: &TokenBook) -> bool {
    match (config.benchmark_bid, config.max_volatility, book.best_bid) {
        (Some(benchmark), Some(max_move), Some(bb)) => (bb - benchmark).abs() >= max_move,
        _ => false,
    }
}

fn live_order_id(status: &OrderStatus) -> Option<String> {
    match status {
        OrderStatus::Live { order_id, .. } => Some(order_id.clone()),
        OrderStatus::Cancelling { order_id, .. } => Some(order_id.clone()),
        OrderStatus::Placing { .. } | OrderStatus::Idle => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The quoter on its own: no orders of ours in the book.
    fn ev(c: &MarketConfig, b: &TokenBook, s: &OrderStatus) -> QuoteAction {
        evaluate(c, b, s, &[])
    }

    /// Best bid moves into our order. A re-peg needs enough of other people's
    /// money ahead of the order itself; our own ~$500 rests at the order's
    /// price, so it is never ahead of it (re-pegging to 0.18 would have counted
    /// it). With $100 of others it is cancelled, with $500 it re-pegs.
    #[test]
    fn a_re_peg_needs_enough_other_peoples_money_ahead_of_the_order_itself() {
        let cfg = config(dec!(0.02), dec!(400)); // need $400 ahead
        let mut book = TokenBook { best_bid: Some(dec!(0.20)), best_ask: Some(dec!(0.21)), ..Default::default() };
        book.bids.insert(dec!(0.20), dec!(500)); // $100 of other people's bids
        book.bids.insert(dec!(0.19), dec!(2631.58)); // ~$500: our own resting order
        let live = OrderStatus::Live { order_id: "ord1".to_string(), price: dec!(0.19) };
        // Whether or not our own orders are passed in, only the $100 at 0.20 is ahead.
        assert!(
            matches!(ev(&cfg, &book, &live), QuoteAction::Cancel { reason: CancelReason::DepthDropped, .. }),
            "without our own orders listed"
        );
        let own = [(dec!(0.19), dec!(500))];
        assert!(matches!(
            evaluate(&cfg, &book, &live, &own),
            QuoteAction::Cancel { reason: CancelReason::DepthDropped, .. }
        ));
        // With enough other people's money ahead, it still re-pegs.
        book.bids.insert(dec!(0.20), dec!(2500)); // $500 of others
        assert!(
            matches!(evaluate(&cfg, &book, &live, &own), QuoteAction::Replace { new_price, .. } if new_price == dec!(0.18))
        );
    }
    use crate::engine::orderbook::TokenBook;
    use crate::engine::zone::ZoneTerms;
    use crate::types::{MarketConfig, OrderStatus};
    use chrono::{Duration, Utc};
    use rust_decimal_macros::dec;

    fn config(distance: Decimal, min_depth: Decimal) -> MarketConfig {
        MarketConfig {
            id: "mar_test_aaaaaa".to_string(),
            url: "https://polymarket.com".to_string(),
            label: "test".to_string(),
            condition_id: "0x".to_string(),
            token_id: "abc".to_string(),
            token_label: "YES".to_string(),
            tick_size: dec!(0.01),
            distance,
            min_depth_between: min_depth,
            order_size: dec!(100),
            expires_at: Utc::now() + Duration::hours(1),
            paused: false,
            benchmark_bid: None,
            max_volatility: None,
        }
    }

    fn book_with_depth(best_bid: Decimal, depth_usdc: Decimal, distance: Decimal) -> TokenBook {
        let mut book =
            TokenBook { best_bid: Some(best_bid), best_ask: Some(best_bid + dec!(0.01)), ..Default::default() };
        // Place depth at best_bid - distance/2 (between target and best_bid)
        let mid_price = best_bid - distance / dec!(2);
        let size = depth_usdc / mid_price;
        book.bids.insert(mid_price, size);
        book
    }

    #[test]
    fn places_when_conditions_met() {
        let cfg = config(dec!(0.02), dec!(100));
        let book = book_with_depth(dec!(0.21), dec!(500), dec!(0.02));
        let action = ev(&cfg, &book, &OrderStatus::Idle);
        assert!(matches!(action, QuoteAction::Place { price } if price == dec!(0.19)));
    }

    #[test]
    fn holds_when_depth_insufficient() {
        let cfg = config(dec!(0.02), dec!(1000));
        let book = book_with_depth(dec!(0.21), dec!(50), dec!(0.02)); // only $50 depth
        let action = ev(&cfg, &book, &OrderStatus::Idle);
        assert_eq!(action, QuoteAction::Hold);
    }

    #[test]
    fn cancels_when_depth_drops_between_order_and_best_bid() {
        // best_bid=0.21, order at 0.19, gap=0.02 (ok), but depth between 0.19 and 0.21 is thin
        let cfg = config(dec!(0.02), dec!(500));
        let book = book_with_depth(dec!(0.21), dec!(50), dec!(0.02)); // only $50 depth at mid
        let status = OrderStatus::Live { order_id: "ord1".to_string(), price: dec!(0.19) };
        let action = ev(&cfg, &book, &status);
        assert!(matches!(action, QuoteAction::Cancel { reason: CancelReason::DepthDropped, .. }));
    }

    #[test]
    fn cancels_when_best_bid_moves_into_an_order_with_nothing_ahead() {
        // best_bid moved to 0.20 — gap = 0.20 - 0.19 = 0.01 < distance 0.02 → can't stay here
        // book_with_depth places level at best_bid - distance/2 = 0.20 - 0.01 = 0.19, the order's own price
        // others_depth_between(0.19, best_bid=0.20) is $0: unprotected, so cancelled (0.18 would have had $500)
        let cfg = config(dec!(0.02), dec!(100));
        let book = book_with_depth(dec!(0.20), dec!(500), dec!(0.02));
        let status = OrderStatus::Live { order_id: "ord1".to_string(), price: dec!(0.19) };
        let action = ev(&cfg, &book, &status);
        assert!(matches!(action, QuoteAction::Cancel { reason: CancelReason::DepthDropped, .. }));
    }

    /// Best bid 30¢ with `others_at_best` of other people's money; our $100
    /// order at 29¢ beside $500 of others (same price, so not ahead of it); the
    /// leg needs $400 ahead, 2¢ below the best bid.
    fn bid_moved_into_our_order(
        others_at_best: Decimal,
    ) -> (MarketConfig, TokenBook, OrderStatus, [(Decimal, Decimal); 1]) {
        let mut book = TokenBook { best_bid: Some(dec!(0.30)), best_ask: Some(dec!(0.31)), ..Default::default() };
        book.bids.insert(dec!(0.30), others_at_best / dec!(0.30));
        book.bids.insert(dec!(0.29), (dec!(500) + dec!(100)) / dec!(0.29));
        let live = OrderStatus::Live { order_id: "ord1".to_string(), price: dec!(0.29) };
        (config(dec!(0.02), dec!(400)), book, live, [(dec!(0.29), dec!(100))])
    }

    /// The order itself has only $100 ahead: it is unprotected and is pulled
    /// with a verified cancel. 28¢ would have $600 ahead, but a Replace can be
    /// skipped (heartbeat lost, re-peg back-off, tick read failing) and would
    /// leave the unprotected order on the book.
    #[test]
    fn an_unprotected_order_is_cancelled_even_when_the_next_price_is_protected() {
        let (cfg, book, live, own) = bid_moved_into_our_order(dec!(100));
        assert_eq!(
            evaluate(&cfg, &book, &live, &own),
            QuoteAction::Cancel { order_id: "ord1".to_string(), reason: CancelReason::DepthDropped }
        );
    }

    /// Unchanged next to it: a protected order the best bid moved into still
    /// re-pegs, and so does any order of a leg with no minimum; a protected
    /// order at the right distance holds, follows the bid up where the new
    /// price is protected and holds where it isn't; an idle leg places where
    /// depth allows.
    #[test]
    fn decisions_for_a_protected_order_or_an_idle_leg_are_unchanged() {
        let replace = |p: Decimal| QuoteAction::Replace { order_id: "ord1".to_string(), new_price: p };
        let (cfg, book, live, own) = bid_moved_into_our_order(dec!(500));
        assert_eq!(evaluate(&cfg, &book, &live, &own), replace(dec!(0.28)), "$500 ahead: protected, 1¢ too close");
        let (mut no_minimum, book, live, own) = bid_moved_into_our_order(dec!(100));
        no_minimum.min_depth_between = dec!(0);
        assert_eq!(evaluate(&no_minimum, &book, &live, &own), replace(dec!(0.28)));

        // Our order 2¢ below a 30¢ best bid with $500 of others there.
        let at_distance = OrderStatus::Live { order_id: "ord1".to_string(), price: dec!(0.28) };
        let own = [(dec!(0.28), dec!(100))];
        let mut book = TokenBook { best_bid: Some(dec!(0.30)), best_ask: Some(dec!(0.31)), ..Default::default() };
        book.bids.insert(dec!(0.30), dec!(500) / dec!(0.30));
        book.bids.insert(dec!(0.28), dec!(100) / dec!(0.28));
        assert_eq!(evaluate(&cfg, &book, &at_distance, &own), QuoteAction::Hold);
        // The bid moves up to 32¢: followed with $500 there, held with $100.
        (book.best_bid, book.best_ask) = (Some(dec!(0.32)), Some(dec!(0.33)));
        book.bids.insert(dec!(0.32), dec!(500) / dec!(0.32));
        assert_eq!(evaluate(&cfg, &book, &at_distance, &own), replace(dec!(0.30)));
        book.bids.insert(dec!(0.32), dec!(100) / dec!(0.32));
        assert_eq!(evaluate(&cfg, &book, &at_distance, &own), QuoteAction::Hold);

        // Idle: places 2¢ below the best bid with $400 ahead, else waits.
        let mut book = TokenBook { best_bid: Some(dec!(0.30)), best_ask: Some(dec!(0.31)), ..Default::default() };
        book.bids.insert(dec!(0.30), dec!(100) / dec!(0.30));
        assert_eq!(evaluate(&cfg, &book, &OrderStatus::Idle, &[]), QuoteAction::Hold);
        book.bids.insert(dec!(0.29), dec!(500) / dec!(0.29));
        assert_eq!(evaluate(&cfg, &book, &OrderStatus::Idle, &[]), QuoteAction::Place { price: dec!(0.28) });
    }

    /// No bids at all: nothing is ahead of a live order. One that needs depth
    /// ahead is pulled. A leg with no minimum keeps its order, and a leg with
    /// no order waits: there is no price to quote from.
    #[test]
    fn an_empty_bid_side_pulls_a_live_order_that_needs_depth_ahead() {
        let book = TokenBook { best_bid: None, best_ask: Some(dec!(0.31)), ..Default::default() };
        let cfg = config(dec!(0.02), dec!(400));
        let live = OrderStatus::Live { order_id: "ord1".to_string(), price: dec!(0.28) };
        assert_eq!(
            ev(&cfg, &book, &live),
            QuoteAction::Cancel { order_id: "ord1".to_string(), reason: CancelReason::DepthDropped }
        );
        assert_eq!(ev(&config(dec!(0.02), dec!(0)), &book, &live), QuoteAction::Hold, "no minimum");
        for status in [OrderStatus::Idle, OrderStatus::Placing { price: dec!(0.28) }] {
            assert_eq!(ev(&cfg, &book, &status), QuoteAction::Hold, "{status:?}");
        }
    }

    #[test]
    fn replaces_when_best_bid_moves_away() {
        // best_bid moved from 0.21 to 0.25 — our order at 0.19 is now too far out.
        // target = 0.23, depth at (0.23, 0.25] = $144, current_depth at (0.19, 0.25] = $276,
        // both above the $100 minimum.
        // Expects Replace to 0.23 (move closer to maintain spread).
        let cfg = config(dec!(0.02), dec!(100));
        // Place depth at 0.24 (between new target 0.23 and best_bid 0.25) and at 0.22 (between old 0.19 and 0.25)
        let mut book = TokenBook { best_bid: Some(dec!(0.25)), best_ask: Some(dec!(0.26)), ..Default::default() };
        book.bids.insert(dec!(0.24), dec!(600)); // $144 depth between 0.23 and 0.25
        book.bids.insert(dec!(0.22), dec!(600)); // also between 0.19 and 0.25
        let status = OrderStatus::Live { order_id: "ord1".to_string(), price: dec!(0.19) };
        let action = ev(&cfg, &book, &status);
        assert!(matches!(action, QuoteAction::Replace { new_price, .. } if new_price == dec!(0.23)));
    }

    #[test]
    fn holds_when_best_bid_moves_away_but_target_depth_thin() {
        // best_bid moved to 0.25, our order at 0.19 still protected by depth at 0.22.
        // But target (0.23) has no depth yet — should Hold, keep existing order.
        let cfg = config(dec!(0.02), dec!(100));
        let mut book = TokenBook { best_bid: Some(dec!(0.25)), best_ask: Some(dec!(0.26)), ..Default::default() };
        // depth only between 0.19 and 0.23 (protects current order), NOT between 0.23 and 0.25
        book.bids.insert(dec!(0.22), dec!(600));
        let status = OrderStatus::Live { order_id: "ord1".to_string(), price: dec!(0.19) };
        let action = ev(&cfg, &book, &status);
        assert_eq!(action, QuoteAction::Hold);
    }

    #[test]
    fn expired_config_deactivates() {
        let mut cfg = config(dec!(0.02), dec!(100));
        cfg.expires_at = Utc::now() - Duration::seconds(1);
        let book = book_with_depth(dec!(0.21), dec!(500), dec!(0.02));
        let status = OrderStatus::Live { order_id: "ord1".to_string(), price: dec!(0.19) };
        let action = ev(&cfg, &book, &status);
        assert!(matches!(action, QuoteAction::Deactivate { reason: DeactivateReason::Expired, .. }));
    }

    #[test]
    fn a_market_too_low_to_quote_cancels_a_live_order_and_otherwise_holds() {
        // best bid 1¢ with a 2¢ distance: there is no price to quote at.
        let cfg = config(dec!(0.02), dec!(0));
        let book = TokenBook { best_bid: Some(dec!(0.01)), best_ask: Some(dec!(0.02)), ..Default::default() };
        let live = OrderStatus::Live { order_id: "ord1".to_string(), price: dec!(0.01) };
        assert_eq!(
            ev(&cfg, &book, &live),
            QuoteAction::Cancel { order_id: "ord1".to_string(), reason: CancelReason::DepthDropped }
        );
        assert_eq!(ev(&cfg, &book, &OrderStatus::Idle), QuoteAction::Hold, "no order, nothing to cancel");
        for status in [OrderStatus::Idle, OrderStatus::Placing { price: dec!(0.01) }] {
            assert!(
                !matches!(ev(&cfg, &book, &status), QuoteAction::Cancel { ref order_id, .. } if order_id.is_empty()),
                "never a Cancel with an empty order id ({status:?})"
            );
        }
    }

    #[test]
    fn a_leg_already_cancelling_holds_even_when_paused_expired_or_volatile() {
        let book = TokenBook { best_bid: Some(dec!(0.30)), best_ask: Some(dec!(0.31)), ..Default::default() };
        let cancelling = OrderStatus::Cancelling { order_id: "ord1".to_string(), since: std::time::Instant::now() };
        let mut paused = config(dec!(0.02), dec!(0));
        paused.paused = true;
        let mut expired = config(dec!(0.02), dec!(0));
        expired.expires_at = Utc::now() - Duration::seconds(1);
        let mut volatile = config(dec!(0.02), dec!(0));
        volatile.benchmark_bid = Some(dec!(0.20));
        volatile.max_volatility = Some(dec!(0.05));
        for cfg in [&paused, &expired] {
            assert_eq!(ev(cfg, &book, &cancelling), QuoteAction::Hold, "no repeat Deactivate while cancelling");
        }
        // A volatility trip still pauses the leg once (keeping the order being
        // cancelled); once paused it holds like the others.
        assert_eq!(
            ev(&volatile, &book, &cancelling),
            QuoteAction::Deactivate { order_id: Some("ord1".to_string()), reason: DeactivateReason::Volatility }
        );
        volatile.paused = true;
        assert_eq!(ev(&volatile, &book, &cancelling), QuoteAction::Hold);
        // With a live order they still deactivate, and a Placing leg is still reset.
        let live = OrderStatus::Live { order_id: "ord1".to_string(), price: dec!(0.28) };
        assert!(matches!(ev(&paused, &book, &live), QuoteAction::Deactivate { order_id: Some(_), .. }));
        assert!(matches!(
            ev(&paused, &book, &OrderStatus::Placing { price: dec!(0.28) }),
            QuoteAction::Deactivate { order_id: None, .. }
        ));
    }

    #[test]
    fn a_volatility_trip_pauses_a_leg_even_with_no_order() {
        let book = TokenBook { best_bid: Some(dec!(0.30)), best_ask: Some(dec!(0.31)), ..Default::default() };
        let mut cfg = config(dec!(0.02), dec!(0));
        cfg.benchmark_bid = Some(dec!(0.20));
        cfg.max_volatility = Some(dec!(0.05));
        // Waiting with no order: it pauses (and alerts) instead of holding silently.
        assert_eq!(
            ev(&cfg, &book, &OrderStatus::Idle),
            QuoteAction::Deactivate { order_id: None, reason: DeactivateReason::Volatility }
        );
        assert_eq!(
            ev(&cfg, &book, &OrderStatus::Placing { price: dec!(0.28) }),
            QuoteAction::Deactivate { order_id: None, reason: DeactivateReason::Volatility }
        );
        // Once paused it holds: one alert, not one per book update.
        cfg.paused = true;
        assert_eq!(ev(&cfg, &book, &OrderStatus::Idle), QuoteAction::Hold);
        // Inside the limit (exactly at it trips; just under doesn't).
        cfg.paused = false;
        cfg.benchmark_bid = Some(dec!(0.2501));
        assert!(!matches!(ev(&cfg, &book, &OrderStatus::Idle), QuoteAction::Deactivate { .. }));
        cfg.benchmark_bid = Some(dec!(0.25));
        assert!(matches!(ev(&cfg, &book, &OrderStatus::Idle), QuoteAction::Deactivate { .. }));
        // No limit or no reference: never trips.
        cfg.max_volatility = None;
        assert!(!matches!(ev(&cfg, &book, &OrderStatus::Idle), QuoteAction::Deactivate { .. }));
        // An expired leg with no order still just holds (expiry is checked first).
        let mut expired = config(dec!(0.02), dec!(0));
        expired.benchmark_bid = Some(dec!(0.20));
        expired.max_volatility = Some(dec!(0.05));
        expired.expires_at = Utc::now() - Duration::seconds(1);
        assert_eq!(ev(&expired, &book, &OrderStatus::Idle), QuoteAction::Hold);
    }

    /// The zoned tests' leg: 1¢ below the best bid, $100 ahead, $50 orders.
    fn zone_leg() -> MarketConfig {
        MarketConfig { order_size: dec!(50), ..config(dec!(0.01), dec!(100)) }
    }

    /// Other people's bids (price, USD) and asks (price, shares).
    fn zbook(bids: &[(Decimal, Decimal)], asks: &[(Decimal, Decimal)]) -> TokenBook {
        let mut b = TokenBook::default();
        b.bids.extend(bids.iter().map(|&(p, usd)| (p, usd / p)));
        b.asks.extend(asks.iter().copied());
        (b.best_bid, b.best_ask) = (b.bids.keys().max().copied(), b.asks.keys().min().copied());
        b
    }

    /// A reward program with a `cents` max spread and no min size.
    fn program(cents: Decimal) -> Option<ZoneInput<'static>> {
        Some(ZoneInput { terms: ZoneTerms::new(cents, dec!(0)).unwrap(), other_outcome: &[] })
    }

    fn live_at(price: Decimal) -> OrderStatus {
        OrderStatus::Live { order_id: "ord1".to_string(), price }
    }

    /// Best bid 0.50 with `at_best` USD of others, $49 at 0.49, $480 at 0.48,
    /// ask 0.52: mid 0.51, so a 4¢ program pays above 0.47 and takes new
    /// orders from 0.48. The target is 0.49, `at_best` ahead of it; 0.48 has
    /// `at_best` + $49 ahead.
    fn thin_at_target(at_best: Decimal) -> TokenBook {
        zbook(&[(dec!(0.50), at_best), (dec!(0.49), dec!(49)), (dec!(0.48), dec!(480))], &[(dec!(0.52), dec!(1000))])
    }

    /// Rule 2: an idle leg places at the target where it is protected, as
    /// today. Where it isn't, it places at the highest protected price in the
    /// reward zone below it, our own orders never counted; with none it holds.
    #[test]
    fn an_idle_leg_with_a_thin_target_places_at_the_fallback() {
        let (c, idle) = (zone_leg(), OrderStatus::Idle);
        let thin = thin_at_target(dec!(60));
        assert_eq!(
            evaluate_zoned(&c, &thin_at_target(dec!(150)), &idle, &[], program(dec!(4))),
            ev(&c, &thin_at_target(dec!(150)), &idle)
        );
        assert_eq!(ev(&c, &thin, &idle), QuoteAction::Hold, "today");
        assert_eq!(evaluate_zoned(&c, &thin, &idle, &[], program(dec!(4))), QuoteAction::Place { price: dec!(0.48) });
        // The $49 at 0.49 is ours: only $60 ahead of 0.48.
        assert_eq!(evaluate_zoned(&c, &thin, &idle, &[(dec!(0.49), dec!(49))], program(dec!(4))), QuoteAction::Hold);
        // $200 needed; a 3¢ zone that takes new orders from 0.49 only; a
        // program whose min size $50 at 0.48 doesn't buy.
        let needs_more = MarketConfig { min_depth_between: dec!(200), ..zone_leg() };
        assert_eq!(evaluate_zoned(&needs_more, &thin, &idle, &[], program(dec!(4))), QuoteAction::Hold);
        assert_eq!(evaluate_zoned(&c, &thin, &idle, &[], program(dec!(3))), QuoteAction::Hold);
        let big = ZoneInput { terms: ZoneTerms::new(dec!(4), dec!(200)).unwrap(), other_outcome: &[] };
        assert_eq!(evaluate_zoned(&c, &thin, &idle, &[], Some(big)), QuoteAction::Hold);
    }

    /// Rule 3a: an unprotected order is pulled with a verified cancel, as
    /// today, even with a protected fallback below it: a Replace can stop
    /// before its cancel and leave it on the book. Once the cancel lands the
    /// leg is idle, and rule 2 places the fallback.
    #[test]
    fn an_unprotected_order_is_cancelled_even_with_a_fallback() {
        let pulled = QuoteAction::Cancel { order_id: "ord1".to_string(), reason: CancelReason::DepthDropped };
        let at_target = live_at(dec!(0.49));
        assert_eq!(evaluate_zoned(&zone_leg(), &thin_at_target(dec!(60)), &at_target, &[], program(dec!(4))), pulled);
    }

    /// Rules 3b and 3d: an order below the target moves back up the moment
    /// the target is protected again. While it isn't, the order holds at the
    /// best fallback where it still earns; below a higher protected price in
    /// the zone it moves up there once that price has stood for CLIMB_AFTER.
    #[test]
    fn a_fallback_order_moves_back_up_at_once_and_climbs_once_a_higher_price_holds() {
        let c = zone_leg();
        let at_fallback = live_at(dec!(0.48));
        assert_eq!(
            evaluate_zoned(&c, &thin_at_target(dec!(60)), &at_fallback, &[], program(dec!(4))),
            QuoteAction::Hold
        );
        assert_eq!(
            evaluate_zoned(&c, &thin_at_target(dec!(150)), &at_fallback, &[], program(dec!(4))),
            QuoteAction::Replace { order_id: "ord1".to_string(), new_price: dec!(0.49) }
        );
        // A 5¢ program pays above 0.46: an order at 0.47 holds while 0.48 has
        // been protected for under 5 s, then moves up to it.
        let (at_lower, t0) = (live_at(dec!(0.47)), Instant::now());
        let climb = |clock: Option<&ClimbClock>, now| {
            evaluate_climbing(&c, &thin_at_target(dec!(60)), &at_lower, &[], program(dec!(5)), clock, now)
        };
        let started = ClimbClock { order_id: "ord1".to_string(), since: t0 };
        assert_eq!(climb(None, t0), (QuoteAction::Hold, Some(started.clone())));
        assert_eq!(
            climb(Some(&started), t0 + CLIMB_AFTER),
            (QuoteAction::Replace { order_id: "ord1".to_string(), new_price: dec!(0.48) }, Some(started.clone()))
        );
    }

    /// An 8¢ program pays above 0.43 and takes new orders from 0.44. An order
    /// at 0.45 below the thin target 0.49, with 0.48 protected: three ticks
    /// up, where an idle leg would place now.
    fn three_ticks_below_the_best_fallback(
        clock: Option<&ClimbClock>,
        now: Instant,
    ) -> (QuoteAction, Option<ClimbClock>) {
        evaluate_climbing(
            &zone_leg(),
            &thin_at_target(dec!(60)),
            &live_at(dec!(0.45)),
            &[],
            program(dec!(8)),
            clock,
            now,
        )
    }

    /// The clock starts on the first evaluation that finds a higher protected
    /// fallback and runs on: the order holds for 4.999 s and at 5 s moves
    /// straight to the best fallback, three ticks at once. A clock another
    /// order left starts afresh.
    #[test]
    fn a_climb_waits_five_seconds_then_jumps_to_the_best_fallback() {
        let t0 = Instant::now();
        let ms = |n: u64| t0 + std::time::Duration::from_millis(n);
        let started = ClimbClock { order_id: "ord1".to_string(), since: t0 };
        assert_eq!(three_ticks_below_the_best_fallback(None, t0), (QuoteAction::Hold, Some(started.clone())));
        assert_eq!(
            three_ticks_below_the_best_fallback(Some(&started), ms(4999)),
            (QuoteAction::Hold, Some(started.clone()))
        );
        let climbed = QuoteAction::Replace { order_id: "ord1".to_string(), new_price: dec!(0.48) };
        assert_eq!(
            three_ticks_below_the_best_fallback(Some(&started), ms(5000)),
            (climbed.clone(), Some(started.clone()))
        );
        assert_eq!(three_ticks_below_the_best_fallback(Some(&started), ms(60_000)), (climbed, Some(started)));
        assert_eq!(
            evaluate_zoned(&zone_leg(), &thin_at_target(dec!(60)), &OrderStatus::Idle, &[], program(dec!(8))),
            QuoteAction::Place { price: dec!(0.48) },
            "where an idle leg places"
        );
        let other = ClimbClock { order_id: "ord0".to_string(), since: t0 };
        assert_eq!(
            three_ticks_below_the_best_fallback(Some(&other), ms(9000)),
            (QuoteAction::Hold, Some(ClimbClock { order_id: "ord1".to_string(), since: ms(9000) }))
        );
    }

    /// With no higher protected fallback the clock is dropped, however long
    /// it ran: an order at the best fallback, one whose next price up turns
    /// thin (0.48 down to $89 ahead), an idle leg, a paused one, a market
    /// without the zone.
    #[test]
    fn a_climb_clock_is_dropped_whenever_no_higher_fallback_stands() {
        let (c, t0) = (zone_leg(), Instant::now());
        let ran = ClimbClock { order_id: "ord1".to_string(), since: t0 };
        let now = t0 + CLIMB_AFTER * 12;
        let climbing = |c: &MarketConfig, b: &TokenBook, st: &OrderStatus, zone| {
            evaluate_climbing(c, b, st, &[], zone, Some(&ran), now)
        };
        let paused = MarketConfig { paused: true, ..zone_leg() };
        for (cfg, book, status, cents) in [
            (&c, thin_at_target(dec!(60)), live_at(dec!(0.48)), Some(dec!(4))),
            (&c, thin_at_target(dec!(40)), live_at(dec!(0.47)), Some(dec!(5))),
            (&c, thin_at_target(dec!(60)), OrderStatus::Idle, Some(dec!(8))),
            (&paused, thin_at_target(dec!(60)), live_at(dec!(0.45)), Some(dec!(8))),
            (&c, thin_at_target(dec!(60)), live_at(dec!(0.45)), None),
        ] {
            let zone = cents.and_then(program);
            let at = format!("{status:?} {cents:?} paused {}", cfg.paused);
            assert_eq!(
                climbing(cfg, &book, &status, zone),
                (evaluate_zoned(cfg, &book, &status, &[], zone), None),
                "{at}"
            );
        }
    }

    /// Every move down, out of the zone or back to the target is
    /// evaluate_zoned's, at once, even with a clock that ran long past
    /// CLIMB_AFTER, and drops the clock: a pull for lost depth, the gap
    /// check, a move or pull for leaving the zone, a move up to the target.
    #[test]
    fn moves_down_out_of_the_zone_or_to_the_target_stay_immediate() {
        let t0 = Instant::now();
        let ran = ClimbClock { order_id: "ord1".to_string(), since: t0 };
        let replace = |p: Decimal| QuoteAction::Replace { order_id: "ord1".to_string(), new_price: p };
        let two_cents = MarketConfig { distance: dec!(0.02), ..zone_leg() };
        // Best bid 0.53, ask 0.55 (mid 0.54): a 4¢ program pays above 0.50.
        let moved = zbook(&[(dec!(0.53), dec!(60)), (dec!(0.52), dec!(49))], &[(dec!(0.55), dec!(1000))]);
        let no_fallback = zbook(&[(dec!(0.53), dec!(60)), (dec!(0.50), dec!(60))], &[(dec!(0.55), dec!(1000))]);
        let cases = [
            (
                "depth",
                zone_leg(),
                thin_at_target(dec!(60)),
                dec!(0.49),
                QuoteAction::Cancel { order_id: "ord1".to_string(), reason: CancelReason::DepthDropped },
            ),
            ("gap", two_cents, thin_at_target(dec!(150)), dec!(0.49), replace(dec!(0.48))),
            ("out of zone", zone_leg(), moved, dec!(0.48), replace(dec!(0.51))),
            (
                "out of zone, no fallback",
                zone_leg(),
                no_fallback,
                dec!(0.48),
                QuoteAction::Cancel { order_id: "ord1".to_string(), reason: CancelReason::OutOfZone },
            ),
            ("target", zone_leg(), thin_at_target(dec!(150)), dec!(0.48), replace(dec!(0.49))),
        ];
        for (case, c, book, price, expected) in cases {
            let status = live_at(price);
            assert_eq!(evaluate_zoned(&c, &book, &status, &[], program(dec!(4))), expected, "{case}");
            for now in [t0, t0 + CLIMB_AFTER * 12] {
                let climbing = evaluate_climbing(&c, &book, &status, &[], program(dec!(4)), Some(&ran), now);
                assert_eq!(climbing, (expected.clone(), None), "{case}");
            }
        }
    }

    /// Climbing only adds a move to what evaluate_zoned decides: where it
    /// holds a live order, a climb clock runs for that order (from the clock
    /// passed in, if it was this order's, else from now), towards the price
    /// an idle leg would place at now, above the order and below the target;
    /// once the clock has run CLIMB_AFTER the order moves there. Everywhere
    /// else the decision is evaluate_zoned's and no clock runs.
    #[test]
    fn a_climb_only_moves_a_held_order_up_to_where_an_idle_leg_would_place() {
        let mut seed = 0x9E37_79B9_7F4A_7C15_u64;
        let mut next = |n: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % n
        };
        let cents = |n: u64| Decimal::new(i64::try_from(n).unwrap(), 2);
        let t0 = Instant::now();
        let (mut climbed, mut waiting) = (0, 0);
        for _ in 0..40_000 {
            // A minimum above zero and a book with both sides: without them
            // no fallback is ever needed or found (the test above covers those).
            let mut c = MarketConfig {
                order_size: Decimal::from(10 + next(90)),
                ..config(cents(1 + next(3)), Decimal::from((1 + next(3)) * 50))
            };
            match next(12) {
                0 => c.paused = true,
                1 => c.expires_at = Utc::now() - Duration::seconds(1),
                2 => (c.benchmark_bid, c.max_volatility) = (Some(dec!(0.40)), Some(dec!(0.05))),
                _ => {}
            }
            let mid = 1 + next(98);
            let bids: Vec<_> = (0..1 + next(7))
                .map(|_| (cents(mid.saturating_sub(1 + next(8)).max(1)), Decimal::from(1 + next(300))))
                .collect();
            let asks: Vec<_> =
                (0..1 + next(2)).map(|_| (cents((mid + next(8)).min(99)), Decimal::from(1 + next(500)))).collect();
            let b = zbook(&bids, &asks);
            let price = cents(mid.saturating_sub(1 + next(10)).max(1));
            let status = match next(6) {
                0 => OrderStatus::Idle,
                _ => live_at(price),
            };
            let own: Vec<_> = bids.iter().filter(|_| next(4) == 0).map(|&(p, usd)| (p, usd / Decimal::TWO)).collect();
            let terms = ZoneTerms::new(Decimal::from(1 + next(8)), Decimal::from(next(3) * 40)).unwrap();
            let zone = Some(ZoneInput { terms, other_outcome: &[] });
            let clock = match next(4) {
                0 => None,
                1 => Some(ClimbClock { order_id: "ord0".to_string(), since: t0 }),
                _ => Some(ClimbClock { order_id: "ord1".to_string(), since: t0 }),
            };
            let now = t0 + std::time::Duration::from_millis(next(20_000));

            let plain = evaluate_zoned(&c, &b, &status, &own, zone);
            let (action, kept) = evaluate_climbing(&c, &b, &status, &own, zone, clock.as_ref(), now);
            let at = format!("{c:?} {b:?} {status:?} own {own:?} {terms:?} {clock:?}: {plain:?}, {action:?} {kept:?}");
            let Some(kept) = kept else {
                assert_eq!(action, plain, "{at}");
                continue;
            };
            assert_eq!(plain, QuoteAction::Hold, "{at}");
            let since = clock.filter(|c| c.order_id == "ord1").map_or(now, |c| c.since);
            assert_eq!(kept, ClimbClock { order_id: "ord1".to_string(), since }, "{at}");
            let QuoteAction::Place { price: higher } = evaluate_zoned(&c, &b, &OrderStatus::Idle, &own, zone) else {
                panic!("an idle leg places nowhere: {at}");
            };
            let target = TokenBook::snap_to_tick(b.best_bid.unwrap() - c.distance, c.tick_size);
            assert!(price < higher && higher < target, "{at}");
            if now.saturating_duration_since(since) >= CLIMB_AFTER {
                assert_eq!(action, QuoteAction::Replace { order_id: "ord1".to_string(), new_price: higher }, "{at}");
                climbed += 1;
            } else {
                assert_eq!(action, QuoteAction::Hold, "{at}");
                waiting += 1;
            }
        }
        assert!(climbed > 20 && waiting > 20, "too few climbs ({climbed}) or clocks still running ({waiting})");
    }

    /// Rule 3c: a protected order below a thin target that no longer earns
    /// (the midpoint moved up) moves to the fallback, always above it; with
    /// no fallback it comes off.
    #[test]
    fn an_order_that_no_longer_earns_moves_to_the_fallback_or_comes_off() {
        let c = zone_leg();
        // Best bid 0.53 ($60), $49 at 0.52, ask 0.55: mid 0.54, so a 4¢
        // program pays above 0.50 and takes new orders from 0.51. Target 0.52.
        let moved = zbook(&[(dec!(0.53), dec!(60)), (dec!(0.52), dec!(49))], &[(dec!(0.55), dec!(1000))]);
        let replace = |p: Decimal| QuoteAction::Replace { order_id: "ord1".to_string(), new_price: p };
        for p in [dec!(0.48), dec!(0.50)] {
            assert_eq!(ev(&c, &moved, &live_at(p)), QuoteAction::Hold, "today, {p}");
            assert_eq!(evaluate_zoned(&c, &moved, &live_at(p), &[], program(dec!(4))), replace(dec!(0.51)), "{p}");
        }
        assert_eq!(evaluate_zoned(&c, &moved, &live_at(dec!(0.51)), &[], program(dec!(4))), QuoteAction::Hold);
        // Only $60 ahead of 0.51: no fallback, so it comes off.
        let no_fallback = zbook(&[(dec!(0.53), dec!(60)), (dec!(0.50), dec!(60))], &[(dec!(0.55), dec!(1000))]);
        assert_eq!(
            evaluate_zoned(&c, &no_fallback, &live_at(dec!(0.48)), &[], program(dec!(4))),
            QuoteAction::Cancel { order_id: "ord1".to_string(), reason: CancelReason::OutOfZone }
        );
    }

    #[test]
    fn an_order_out_of_the_zone_says_why_it_came_off() {
        assert_eq!(CancelReason::OutOfZone.describe(), "the price left the reward zone");
    }

    /// The zone never grants a placement today wouldn't make: it only offers
    /// another price where today holds (an idle leg's Place below the
    /// target, a Replace up to below the target, or a pull for an order that
    /// no longer earns). Without a zone, or with one this book can't give,
    /// the decision is today's, ahead of quoting too (pause, expiry,
    /// volatility, a placement or cancel in flight, no bid, too low to quote).
    #[test]
    fn the_zone_only_offers_another_price_where_today_holds() {
        use crate::engine::zone::Zone;
        let mut seed = 0x2545_F491_4F6C_DD1D_u64;
        let mut next = |n: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % n
        };
        let cents = |n: u64| Decimal::new(i64::try_from(n).unwrap(), 2);
        // Places, moves and pulls the zone offered.
        let mut offered = [0; 3];
        for _ in 0..40_000 {
            let mut c = MarketConfig {
                order_size: Decimal::from(10 + next(90)),
                ..config(cents(1 + next(3)), Decimal::from(next(4) * 50))
            };
            match next(12) {
                0 => c.paused = true,
                1 => c.expires_at = Utc::now() - Duration::seconds(1),
                2 => (c.benchmark_bid, c.max_volatility) = (Some(dec!(0.40)), Some(dec!(0.05))),
                _ => {}
            }
            let mid = 1 + next(98);
            let bids: Vec<_> = (0..next(6))
                .map(|_| (cents(mid.saturating_sub(1 + next(8)).max(1)), Decimal::from(1 + next(300))))
                .collect();
            let asks: Vec<_> =
                (0..next(3)).map(|_| (cents((mid + next(8)).min(99)), Decimal::from(1 + next(500)))).collect();
            let mut b = zbook(&bids, &asks);
            if next(15) == 0 {
                b.best_ask = b.best_bid; // locked
            }
            let near = |n: u64| cents(mid.saturating_sub(n).max(1));
            let status = match next(5) {
                0 => OrderStatus::Idle,
                1 => OrderStatus::Placing { price: near(2) },
                2 => OrderStatus::Cancelling { order_id: "ord1".to_string(), since: std::time::Instant::now() },
                _ => live_at(near(1 + next(10))),
            };
            let own: Vec<_> = bids.iter().filter(|_| next(4) == 0).map(|&(p, usd)| (p, usd / Decimal::TWO)).collect();
            let other: Vec<_> = asks
                .iter()
                .filter(|_| next(3) == 0)
                .map(|&(p, s)| (Decimal::ONE - p, s * (Decimal::ONE - p)))
                .collect();
            let terms = ZoneTerms::new(Decimal::from(1 + next(8)), Decimal::from(next(3) * 40)).unwrap();
            let zone = ZoneInput { terms, other_outcome: &other };

            let today = evaluate(&c, &b, &status, &own);
            assert_eq!(evaluate_zoned(&c, &b, &status, &own, None), today);
            let zoned = evaluate_zoned(&c, &b, &status, &own, Some(zone));
            if Zone::estimate(&b, &own, &other, &terms, c.tick_size).is_none() {
                assert_eq!(zoned, today, "no zone from {b:?}");
            }
            if zoned == today {
                continue;
            }
            let at = format!(
                "{c:?} {b:?} {status:?} own {own:?} other {other:?} {terms:?}: today {today:?}, zoned {zoned:?}"
            );
            assert_eq!(today, QuoteAction::Hold, "{at}");
            let target = TokenBook::snap_to_tick(b.best_bid.unwrap() - c.distance, c.tick_size);
            match (&status, &zoned) {
                (OrderStatus::Idle, QuoteAction::Place { price }) => {
                    assert!(*price < target, "{at}");
                    offered[0] += 1;
                }
                (OrderStatus::Live { price, .. }, QuoteAction::Replace { new_price, .. }) => {
                    assert!(price < new_price && *new_price < target, "{at}");
                    offered[1] += 1;
                }
                (OrderStatus::Live { .. }, QuoteAction::Cancel { reason: CancelReason::OutOfZone, .. }) => {
                    offered[2] += 1
                }
                _ => panic!("{at}"),
            }
        }
        assert!(offered.iter().all(|n| *n > 20), "too few cases of each kind the zone offers: {offered:?}");
    }
}

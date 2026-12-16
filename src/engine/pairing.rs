//! Polymarket's two-sided rule, applied to quoting.
//!
//! While a market's midpoint is under 10¢ or over 90¢, Polymarket only rewards
//! liquidity on *both* outcomes: a bid on one side alone scores nothing but can
//! still be filled. Each leg is quoted on its own by [`quoter::evaluate`] (with
//! the reward zone where its market has the fallback on: [`evaluate_leg`]);
//! this module looks at the market's legs together and, in that range only:
//!
//! * lets a leg **place** only when the other side is up too (live or being
//!   placed, and not coming down in the same pass; or placing in the same
//!   pass), so both go up together;
//! * **pulls** a leg that has been up alone (no live order on the other side
//!   that stays up) for [`PAIR_GRACE`], which rides out re-pegs and placements
//!   in flight. Its own cancels and re-places don't restart that clock;
//! * after a pull, holds that leg back for a growing delay (30 s doubling to
//!   10 min, reset once both sides are live together or the midpoint is well
//!   inside 10–90¢), so a side that keeps failing can't drive a
//!   place-and-cancel loop;
//! * keeps a leg farmed without the other outcome off the book.
//!
//! Inside 10–90¢ one side alone still earns a third of the score and quoting is
//! unchanged. Near the edges (10–11¢ and 89–90¢), or with no midpoint, the rule
//! neither acts nor forgets: a price flickering across 90¢ can't keep resetting
//! it. Pure decision logic: no I/O.

use crate::engine::orderbook::TokenBook;
use crate::engine::quoter::{self, CancelReason, ClimbClock, DeactivateReason, QuoteAction, ZoneInput};
use crate::engine::ws_manager::{AppState, PlacedOrder};
use crate::engine::zone::ZoneTerms;
use crate::engine::zone_data::ZoneInfo;
use crate::rewards::market_data::single_sided_allowed;
use crate::types::{MarketConfig, OrderStatus};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use std::collections::{HashMap, HashSet};
use std::time::Duration;
use tokio::time::Instant;

/// How long a leg may stay up without the other side before it is pulled.
pub const PAIR_GRACE: Duration = Duration::from_secs(30);
const PAIR_BACKOFF_BASE: Duration = Duration::from_secs(30);
const PAIR_BACKOFF_MAX: Duration = Duration::from_secs(600);
/// A grace clock not refreshed for this long is stale: the leg has been off the
/// book (or the rule out of force) long enough for a fresh start. Twice the
/// grace period, so the 30 s fallback timer alone still pulls a lone leg.
const PAIR_STALE: Duration = Duration::from_secs(60);
/// Midpoints in this range are "well inside": the rule's state is cleared.
const CLEARLY_INSIDE: (Decimal, Decimal) = (dec!(0.11), dec!(0.89));
/// How long an order of ours that no leg holds any more (its cancel confirmed)
/// is still left out of the depth ahead while the feed's book may show it (any
/// bids left at its price). The feed normally shows a cancel well within a
/// second; ten seconds covers a slow feed several times over, and bounds how
/// long a price level we shared with other people's bids is under-counted.
/// That holds legs on the token back, and can pull a live one for lost depth
/// (`CancelReason::DepthDropped`). Nothing wakes when it runs out: a leg held
/// back checks again on the next book update, nudge or 30 s tick. The cap
/// itself is not new: a feed more than ten seconds behind can still show the
/// order after it, and a pass then counts it as other people's.
const RELEASED_ORDER_LIMIT: Duration = Duration::from_secs(10);

/// Why a leg is held off the book by the two-sided rule (dashboard display).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PairWait {
    /// The other outcome is farmed but isn't up.
    OtherSide,
    /// Only this outcome is farmed.
    NoOtherSide,
}

/// Grace clock of a leg that has been up without the other side.
#[derive(Debug, Clone, Copy)]
pub struct AloneClock {
    /// When it first went up alone.
    pub since: Instant,
    /// When it was last seen with an order (still alone).
    pub last: Instant,
    /// Started by a Place decision, not yet seen with an order: renewed by the
    /// next decision, so a placement that never happened costs no grace.
    pub pending: bool,
}

/// One leg's decision, as the engine's runner (`engine::runner`) takes it. The
/// order size is read when the placement claims the leg, not here, and a Place
/// is only claimed while it still stands ([`place_stands`]).
#[derive(Debug, Clone, PartialEq)]
pub struct Decision {
    pub config_id: String,
    pub action: QuoteAction,
    pub token_id: String,
    pub tick_size: Decimal,
}

/// Evaluate the selected legs and apply the two-sided rule. Updates the rule's
/// bookkeeping in `s` (grace clocks, back-off, display reasons). Legs without a
/// book yet are skipped.
pub fn decide(s: &mut AppState, select: impl Fn(&MarketConfig) -> bool, now: Instant) -> Vec<Decision> {
    // Drop bookkeeping for removed legs.
    let ids: HashSet<String> = s.configs.iter().map(|c| c.id.clone()).collect();
    s.pair_alone_since.retain(|id, _| ids.contains(id));
    s.pair_pulls.retain(|id, _| ids.contains(id));
    s.pair_retry_at.retain(|id, _| ids.contains(id));
    s.pair_wait.retain(|id, _| ids.contains(id));
    s.low_balance_since.retain(|id, _| ids.contains(id));
    s.low_balance_paused.retain(|id| ids.contains(id));
    s.repegging.retain(|id| ids.contains(id));
    s.repeg_retry_at.retain(|id, _| ids.contains(id));
    s.climb_since.retain(|id, _| ids.contains(id));
    s.place_outage.retain(|id, _| ids.contains(id));
    s.placing_usd.retain(|id, _| ids.contains(id));
    let tokens: HashSet<String> = s.configs.iter().map(|c| c.token_id.clone()).collect();
    s.reconcile_tokens.retain(|t| tokens.contains(t));
    // An order no leg holds any more (cancel confirmed, filled, leg removed),
    // whichever path let go of it, may still show in the feed's book: it is
    // kept until the book has no bids at its price, for RELEASED_ORDER_LIMIT
    // at most, and only while a leg farms its token. With the reward zone in
    // play it also shows in the other outcome's book, as an ask the zone must
    // not take for someone else's (`evaluate_leg`), and the two books needn't
    // drop it in the same update: kept until both show it gone.
    let mirrors: HashMap<String, Vec<String>> = s
        .configs
        .iter()
        .filter(|c| zone_terms(s, c, now).is_some())
        .map(|c| (c.token_id.clone(), partners(s, c).map(|p| p.token_id.clone()).collect()))
        .collect();
    let held = held_orders(&s.order_status);
    let books = &s.books;
    s.placed_orders.retain(|order_id, o| {
        if held.contains(order_id.as_str()) {
            return true;
        }
        let since = *o.released_at.get_or_insert(now);
        let mirrored = mirrors.get(&o.token_id).is_some_and(|others| others.iter().any(|t| mirror_shown(books, t, o)));
        tokens.contains(&o.token_id)
            && now.saturating_duration_since(since) < RELEASED_ORDER_LIMIT
            && (!gone_from_book(books, o) || mirrored)
    });

    let mut out = Vec::new();
    for i in 0..s.configs.len() {
        if !select(&s.configs[i]) {
            continue;
        }
        let c = &s.configs[i];
        let Some(book) = s.books.get(&c.token_id) else {
            let id = c.id.clone();
            s.pair_wait.remove(&id);
            s.climb_since.remove(&id);
            continue;
        };
        let status = s.order_status.get(&c.id).cloned().unwrap_or_default();
        let (raw, climb) = evaluate_leg_climbing(s, c, book, &status, now);
        let raw = match raw {
            // A placement called off for a pause or an expiry
            // (`AppState::cancel_on_landing`) has had it carried out: it holds
            // until its BUY is answered, like a cancel in flight, rather than
            // being stopped (and alerted) again on every pass.
            QuoteAction::Deactivate { reason: DeactivateReason::Paused | DeactivateReason::Expired, .. }
                if s.cancel_on_landing.contains(&c.id) =>
            {
                QuoteAction::Hold
            }
            raw => raw,
        };
        let (id, token, tick) = (c.id.clone(), c.token_id.clone(), c.tick_size);
        keep_climb(s, &id, climb);
        let action = gate(s, i, &status, raw, now);
        if let QuoteAction::Deactivate { order_id, reason: DeactivateReason::Volatility } = &action {
            // Record the auto-pause now, under the lock (the runner saves it),
            // so the timer and the feed can't both fire it: a racing evaluation
            // sees a paused leg with a cancelling order, or none, and holds.
            s.configs[i].paused = true;
            match (&status, order_id) {
                (OrderStatus::Live { .. }, Some(oid)) => {
                    s.order_status.insert(
                        id.clone(),
                        OrderStatus::Cancelling { order_id: oid.clone(), since: std::time::Instant::now() },
                    );
                }
                // A placement in flight is called off and keeps the leg (its
                // BUY may be on its way): if this comes before its last check
                // before sending, it sends nothing, and otherwise the order it
                // gets back is cancelled (placer::settle_unplaced).
                (OrderStatus::Placing { .. }, _) => {
                    s.cancel_on_landing.insert(id.clone());
                }
                _ => {}
            }
        }
        out.push(Decision { config_id: id, action, token_id: token, tick_size: tick });
    }
    out
}

/// `c`'s own decision for `status`, from `book` and our own orders on its
/// token: [`quoter::evaluate_zoned`], with the reward zone where `c`'s market
/// has the fallback on (`AppState::zone_fallback`) and the program's terms
/// are known (`AppState::zone_cache`); off, with no program or with the
/// terms unknown, that is [`quoter::evaluate`]. With the zone, `c`'s climb
/// clock (`AppState::climb_since`) is read too ([`quoter::evaluate_climbing`]).
/// Every evaluation of a leg here goes through it, so [`decide`], the partner
/// probes and [`place_stands`] agree.
fn evaluate_leg(s: &AppState, c: &MarketConfig, book: &TokenBook, status: &OrderStatus, now: Instant) -> QuoteAction {
    evaluate_leg_climbing(s, c, book, status, now).0
}

/// [`evaluate_leg`], with `c`'s climb clock after it, which only [`decide`]
/// keeps (`None` without the zone).
fn evaluate_leg_climbing(
    s: &AppState,
    c: &MarketConfig,
    book: &TokenBook,
    status: &OrderStatus,
    now: Instant,
) -> (QuoteAction, Option<ClimbClock>) {
    let own = own_orders(s, &c.token_id);
    let Some(terms) = zone_terms(s, c, now) else {
        return (quoter::evaluate(c, book, status, &own), None);
    };
    // Our orders on the market's other outcome show in this book as asks.
    let tokens: HashSet<&str> = partners(s, c).map(|p| p.token_id.as_str()).collect();
    let other_outcome: Vec<_> = tokens.into_iter().flat_map(|t| own_orders(s, t)).collect();
    let zone = ZoneInput { terms, other_outcome: &other_outcome };
    quoter::evaluate_climbing(c, book, status, &own, zone, s.climb_since.get(&c.id), now)
}

/// Keep leg `id`'s climb clock as its evaluation left it. One that starts
/// (or starts again) wakes the quote loop (`AppState::climb_wake`), so the
/// leg is decided again when the clock is due even if the book goes quiet.
fn keep_climb(s: &mut AppState, id: &str, clock: Option<ClimbClock>) {
    let Some(clock) = clock else {
        s.climb_since.remove(id);
        return;
    };
    if s.climb_since.get(id) != Some(&clock) {
        s.climb_since.insert(id.to_string(), clock);
        s.climb_wake.notify_one();
    }
}

/// When the quote loop must next decide for a climb (`app::quote_loop`): the
/// earliest climb clock due after `after`, when it last decided. One due by
/// then was decided on in that pass, so is not waited for again: a move the
/// runner skipped then (heartbeat lost, re-peg back-off, a re-peg in flight)
/// is decided again on the next book update or 30 s tick, as any re-peg.
pub fn next_climb_due(s: &AppState, after: Instant) -> Option<Instant> {
    s.climb_since.values().map(ClimbClock::due).filter(|due| *due > after).min()
}

/// The reward terms of `c`'s market, when it has the fallback on and they
/// are known.
fn zone_terms(s: &AppState, c: &MarketConfig, now: Instant) -> Option<ZoneTerms> {
    if s.zone_fallback.is_empty() || !s.zone_fallback.contains(&c.condition_id.to_ascii_lowercase()) {
        return None;
    }
    match s.zone_cache.get(&c.condition_id, now) {
        ZoneInfo::Known(terms) => Some(terms),
        ZoneInfo::NoProgram | ZoneInfo::Unknown => None,
    }
}

/// The ids of the orders a leg holds: live, or being cancelled.
fn held_orders(statuses: &HashMap<String, OrderStatus>) -> HashSet<&str> {
    statuses
        .values()
        .filter_map(|st| match st {
            OrderStatus::Live { order_id, .. } | OrderStatus::Cancelling { order_id, .. } => Some(order_id.as_str()),
            _ => None,
        })
        .collect()
}

/// Our own orders resting on `token` (price, USD): live ones, ones being
/// placed (the order may already be on the book), and ones being cancelled
/// (a cancel can stay unconfirmed for 30 s and more, and the order rests in
/// the book until it is confirmed). Each at the price it was placed at and
/// the USD it was sent for, the price times the shares sent
/// (`AppState::placing_usd`, then `AppState::placed_orders`), not the leg's
/// size: an Edit saves a new size before it settles the order, and the
/// exchange takes shares to two decimals. A leg holding an order with no such
/// record (the engine records each with its status) counts it at its size.
/// Also ones no leg holds any more (cancel confirmed) that the feed's book may
/// still show (or, with the reward zone in play, the other outcome's book, as
/// an ask), for whichever leg quotes on `token` (see [`decide`]): those
/// [`decide`] stamped released, and one let go of since the last pass, which
/// the next pass stamps (a claim between the two must count it as ours too).
/// Inside [`decide`], which stamps every one no leg holds first, both are the
/// stamped ones.
pub fn own_orders(s: &AppState, token: &str) -> Vec<(Decimal, Decimal)> {
    let held = s.configs.iter().filter(|c| c.token_id == token).filter_map(|c| match s.order_status.get(&c.id) {
        Some(OrderStatus::Placing { price }) => {
            Some((*price, s.placing_usd.get(&c.id).copied().unwrap_or(c.order_size)))
        }
        Some(OrderStatus::Live { order_id, price }) => {
            Some(s.placed_orders.get(order_id).map_or((*price, c.order_size), |o| (o.price, o.usd)))
        }
        Some(OrderStatus::Cancelling { order_id, .. }) => s.placed_orders.get(order_id).map(|o| (o.price, o.usd)),
        _ => None,
    });
    let held_ids = held_orders(&s.order_status);
    let released = s
        .placed_orders
        .iter()
        .filter(|(id, o)| (o.released_at.is_some() || !held_ids.contains(id.as_str())) && o.token_id == token)
        .map(|(_, o)| (o.price, o.usd));
    held.chain(released).collect()
}

/// The feed's book shows `o` gone: no bids at its price. Bids still there,
/// however few, prove nothing: they may be what a fill left of it (its USD is
/// never reduced) or other people's. No book for the token (the feed is down)
/// proves nothing either.
fn gone_from_book(books: &HashMap<String, TokenBook>, o: &PlacedOrder) -> bool {
    books.get(&o.token_id).is_some_and(|book| !book.bids.contains_key(&o.price))
}

/// The other outcome's book, `token`, still shows `o` as the ask it makes
/// there: asks at 1 - its price, however few (as in [`gone_from_book`]: what
/// a fill left of it, or other people's). No book shows nothing: no zone is
/// worked out from it.
fn mirror_shown(books: &HashMap<String, TokenBook>, token: &str, o: &PlacedOrder) -> bool {
    books.get(token).is_some_and(|book| book.asks.contains_key(&(Decimal::ONE - o.price)))
}

/// The legs farming the other outcome of `c`'s market.
fn partners<'a>(s: &'a AppState, c: &MarketConfig) -> impl Iterator<Item = &'a MarketConfig> {
    let (cid, token) = (c.condition_id.clone(), c.token_id.clone());
    s.configs
        .iter()
        .filter(move |p| !cid.is_empty() && p.condition_id.eq_ignore_ascii_case(&cid) && p.token_id != token)
}

/// The market's midpoint from this leg's book, or else a partner's (the two
/// outcomes' books mirror each other, and 10–90¢ is symmetric).
fn midpoint(s: &AppState, c: &MarketConfig) -> Option<Decimal> {
    let mid = |token: &str| {
        let b = s.books.get(token)?;
        Some((b.best_bid? + b.best_ask?) / Decimal::TWO)
    };
    mid(&c.token_id).or_else(|| partners(s, c).find_map(|p| mid(&p.token_id)))
}

/// Held back after a pull (its back-off hasn't run out).
fn held_back(s: &AppState, id: &str, now: Instant) -> bool {
    s.pair_retry_at.get(id).is_some_and(|at| now < *at)
}

/// Alone past the grace period (and not since reset by a whole grace period
/// off the book).
fn overdue(s: &AppState, id: &str, now: Instant) -> bool {
    s.pair_alone_since.get(id).is_some_and(|c| {
        !c.pending
            && now.saturating_duration_since(c.since) >= PAIR_GRACE
            && now.saturating_duration_since(c.last) < PAIR_STALE
    })
}

/// A partner with no order that would place one now — on its own terms and
/// under this rule (not held back, not overdue), and with its claim taken: not
/// while its market waits on an open-orders check (`placer::begin_place`).
fn could_place(s: &AppState, p: &MarketConfig, now: Instant) -> bool {
    let idle = matches!(s.order_status.get(&p.id), None | Some(OrderStatus::Idle));
    idle && !s.heartbeat_paused
        && !s.reconcile_tokens.contains(&p.token_id)
        && !s.place_retry_at.get(&p.id).is_some_and(|at| now < *at)
        && !held_back(s, &p.id, now)
        && !overdue(s, &p.id, now)
        && s.books
            .get(&p.token_id)
            .is_some_and(|b| matches!(evaluate_leg(s, p, b, &OrderStatus::Idle, now), QuoteAction::Place { .. }))
}

fn backoff(pulls: u32) -> Duration {
    let shift = pulls.saturating_sub(1).min(16);
    PAIR_BACKOFF_BASE.saturating_mul(1u32 << shift).min(PAIR_BACKOFF_MAX)
}

/// Forget the rule's state for a leg (the rule doesn't apply to it now).
fn reset(s: &mut AppState, id: &str) {
    s.pair_alone_since.remove(id);
    s.pair_pulls.remove(id);
    s.pair_retry_at.remove(id);
    s.pair_wait.remove(id);
}

/// Book a pull: count it, start the back-off, and say why the leg waits.
fn pull(s: &mut AppState, id: &str, wait: PairWait, now: Instant) {
    s.pair_alone_since.remove(id);
    let pulls = s.pair_pulls.entry(id.to_string()).or_insert(0);
    *pulls = pulls.saturating_add(1);
    let until = now + backoff(*pulls);
    s.pair_retry_at.insert(id.to_string(), until);
    s.pair_wait.insert(id.to_string(), wait);
}

/// A partner's order, live or being placed, that stays up through this pass:
/// its token has a book, its own decision isn't a cancel or a deactivation
/// (paused, expired, auto-paused, depth gone under it), this rule isn't
/// pulling it, and it isn't a placement called off
/// (`AppState::cancel_on_landing`), whose order is cancelled when it lands.
/// Read from the state as the pass found it, so the answer is the same
/// whichever leg [`decide`] takes first.
fn stays_up(s: &AppState, p: &MarketConfig, status: &OrderStatus, now: Instant) -> bool {
    !s.cancel_on_landing.contains(&p.id)
        && keeps_its_order(s, p, status, now)
        && !(matches!(status, OrderStatus::Live { .. }) && pulled(s, p, now))
}

/// `p`'s own decision leaves its order up (or re-pegs it). One with no book
/// (just after a reconnect, before its snapshot) gets no decision and can't
/// be evaluated: a placement there sends nothing (`placer::run_place`), and a
/// live order there may be coming down for depth, volatility or expiry, or be
/// gone already after a bulk cancel with no answer. It doesn't count.
fn keeps_its_order(s: &AppState, p: &MarketConfig, status: &OrderStatus, now: Instant) -> bool {
    s.books.get(&p.token_id).is_some_and(|b| {
        !matches!(evaluate_leg(s, p, b, status, now), QuoteAction::Cancel { .. } | QuoteAction::Deactivate { .. })
    })
}

/// What [`gate`] does with `p`'s live order, which its own decision keeps,
/// without recording anything: pulls it (`true`) when, outside 10–90¢, it has
/// been up alone past the grace period (a clock a Place decision started counts
/// once the order is up; a stale one restarts) and no live order opposite stays
/// on its own terms. Such an order has `p`'s live one opposite it, so this rule
/// keeps it up too: its own decision is all there is to read.
fn pulled(s: &AppState, p: &MarketConfig, now: Instant) -> bool {
    let late = s.pair_alone_since.get(&p.id).is_some_and(|c| {
        now.saturating_duration_since(c.since) >= PAIR_GRACE && now.saturating_duration_since(c.last) < PAIR_STALE
    });
    late && s.books.contains_key(&p.token_id)
        && midpoint(s, p).is_some_and(|m| !single_sided_allowed(m))
        && !partners(s, p).any(
            |q| matches!(s.order_status.get(&q.id), Some(st @ OrderStatus::Live { .. }) if keeps_its_order(s, q, st, now)),
        )
}

/// The other outcome's legs, as the two-sided rule sees them.
struct OtherSide {
    /// A leg farms it.
    farmed: bool,
    /// One of them has a live order that stays up this pass.
    live: bool,
    /// One of them is up or about to be: live or being placed and staying so
    /// (a placement only while it still stands: [`placement_stands`]), or
    /// would place now.
    ready: bool,
}

fn other_side(s: &AppState, c: &MarketConfig, now: Instant) -> OtherSide {
    let mut side = OtherSide { farmed: false, live: false, ready: false };
    for p in partners(s, c) {
        side.farmed = true;
        match s.order_status.get(&p.id) {
            Some(st @ OrderStatus::Live { .. }) => {
                let up = stays_up(s, p, st, now);
                side.live |= up;
                side.ready |= up;
            }
            Some(st @ OrderStatus::Placing { price }) => {
                side.ready |= stays_up(s, p, st, now) && placement_stands(s, p, *price, now);
            }
            _ => side.ready |= could_place(s, p, now),
        }
    }
    side
}

/// With the reward zone in play for `p`'s market, its placement in flight at
/// `price` counts as up only while it still stands on its own terms: decided
/// afresh as if Idle, `p` places at `price`, as its claim checked
/// ([`place_stands`]). One whose depth went under it before the last check
/// is not sent; one whose zone moved, or whose depth went while it was being
/// sent, lands and is pulled then. With the zone not in play, today's rule:
/// it counts.
fn placement_stands(s: &AppState, p: &MarketConfig, price: Decimal, now: Instant) -> bool {
    zone_terms(s, p, now).is_none()
        || s.books
            .get(&p.token_id)
            .is_some_and(|b| evaluate_leg(s, p, b, &OrderStatus::Idle, now) == QuoteAction::Place { price })
}

/// Whether a Place decided a moment ago still stands, for the claim that sends
/// it (`engine::runner`): re-made from the book, the leg's settings and our own
/// orders as they are now, it places at `price`, and the two-sided rule still
/// lets it go up. The decision step releases the state lock before the claim,
/// so a book update or an Edit can come in between. Only reads the state: a
/// refused claim leaves the rule's clocks and back-offs as the decision left
/// them. A token with no book (just after a reconnect, before its snapshot)
/// can't be re-checked, and a decision made before the disconnect is as old as
/// the outage: it doesn't stand. The snapshot, once in, is decided afresh.
pub fn place_stands(s: &AppState, config_id: &str, price: Decimal, now: Instant) -> bool {
    let Some(c) = s.configs.iter().find(|c| c.id == config_id) else { return false };
    let Some(book) = s.books.get(&c.token_id) else { return false };
    let status = s.order_status.get(config_id).cloned().unwrap_or_default();
    evaluate_leg(s, c, book, &status, now) == QuoteAction::Place { price } && admits_place(s, c, now)
}

/// What [`gate`] does with an Idle leg's Place, without recording anything:
/// lets it go up (`true`) or holds it. A grace clock that `gate` drops first
/// (stale, or only started by a decision) is never overdue, so reading it
/// as it is gives the same answer.
fn admits_place(s: &AppState, c: &MarketConfig, now: Instant) -> bool {
    let mid = midpoint(s, c);
    if mid.is_some_and(|m| m >= CLEARLY_INSIDE.0 && m <= CLEARLY_INSIDE.1) {
        return true;
    }
    let other = other_side(s, c, now);
    if other.live {
        return true;
    }
    let held = held_back(s, &c.id, now);
    if !mid.is_some_and(|m| !single_sided_allowed(m)) {
        return !held;
    }
    other.ready && !held && !overdue(s, &c.id, now)
}

fn gate(s: &mut AppState, i: usize, status: &OrderStatus, raw: QuoteAction, now: Instant) -> QuoteAction {
    let c = &s.configs[i];
    let id = c.id.clone();
    let mid = midpoint(s, c);

    let OtherSide { farmed: has_partner, live: partner_live, ready: partner_ready } = other_side(s, c, now);
    let wait = if has_partner { PairWait::OtherSide } else { PairWait::NoOtherSide };

    if mid.is_some_and(|m| m >= CLEARLY_INSIDE.0 && m <= CLEARLY_INSIDE.1) {
        reset(s, &id);
        return raw;
    }
    if partner_live {
        // The other side is live: the rule is satisfied (and it is fine to join
        // it even during a back-off, which only guards against a failing side).
        s.pair_alone_since.remove(&id);
        s.pair_wait.remove(&id);
        if matches!(status, OrderStatus::Live { .. }) {
            s.pair_pulls.remove(&id);
            s.pair_retry_at.remove(&id);
        }
        return raw;
    }
    let two_sided_only = mid.is_some_and(|m| !single_sided_allowed(m));
    if !two_sided_only {
        // Near the edges, or no midpoint: one side may rest (or we can't tell),
        // so quote as usual — but keep the clock and honour a back-off.
        if matches!(raw, QuoteAction::Place { .. }) && held_back(s, &id, now) {
            s.pair_wait.insert(id, wait);
            return QuoteAction::Hold;
        }
        s.pair_wait.remove(&id);
        return raw;
    }

    // Outside 10–90¢. The grace clock runs while this leg has an order and the
    // other side has none live. A stale clock (off the book, or the rule out of
    // force, for a while) is a fresh start; so is one only a decision started.
    if s.pair_alone_since.get(&id).is_some_and(|c| {
        now.saturating_duration_since(c.last) >= PAIR_STALE || (c.pending && matches!(status, OrderStatus::Idle))
    }) {
        s.pair_alone_since.remove(&id);
    }
    match status {
        OrderStatus::Live { .. } | OrderStatus::Placing { .. } => {
            let clock =
                s.pair_alone_since.entry(id.clone()).or_insert(AloneClock { since: now, last: now, pending: false });
            clock.last = now;
            clock.pending = false;
        }
        // Cancelling (its own cancel, a pull, a pause): keeps a running clock
        // going but never starts one.
        OrderStatus::Cancelling { .. } => {
            if let Some(clock) = s.pair_alone_since.get_mut(&id) {
                clock.last = now;
            }
        }
        OrderStatus::Idle => {}
    }
    let late = overdue(s, &id, now);

    match status {
        OrderStatus::Idle => match raw {
            QuoteAction::Place { .. } if late => {
                // Alone past the grace period already (it cancelled on its own
                // and wants back in): held back as if pulled.
                pull(s, &id, wait, now);
                QuoteAction::Hold
            }
            QuoteAction::Place { .. } if !partner_ready || held_back(s, &id, now) => {
                if s.heartbeat_paused {
                    s.pair_wait.remove(&id); // the heartbeat holds everything; not this rule
                } else {
                    s.pair_wait.insert(id, wait);
                }
                QuoteAction::Hold
            }
            QuoteAction::Place { price } => {
                // Going up while the other side isn't live yet: the clock starts now.
                s.pair_wait.remove(&id);
                s.pair_alone_since.entry(id).or_insert(AloneClock { since: now, last: now, pending: true });
                QuoteAction::Place { price }
            }
            other => {
                s.pair_wait.remove(&id);
                other
            }
        },
        OrderStatus::Live { order_id, .. } => {
            if !late || matches!(raw, QuoteAction::Cancel { .. } | QuoteAction::Deactivate { .. }) {
                return raw;
            }
            pull(s, &id, wait, now);
            // Marked Cancelling right away (as the action runners will), so an
            // evaluation racing this one sees the cancel and holds.
            s.order_status
                .insert(id, OrderStatus::Cancelling { order_id: order_id.clone(), since: std::time::Instant::now() });
            let reason = if has_partner { CancelReason::OtherSideDown } else { CancelReason::OneSidedNotRewarded };
            QuoteAction::Cancel { order_id: order_id.clone(), reason }
        }
        // An order in flight: its outcome decides; the clock keeps running.
        OrderStatus::Placing { .. } | OrderStatus::Cancelling { .. } => raw,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::executor::Executor;
    use crate::engine::orderbook::TokenBook;
    use crate::engine::placer;
    use crate::engine::runner;
    use crate::engine::test_support::{alerts, env, read_terms, read_terms_of, Env, Fake};
    use crate::engine::zone::ZoneTerms;
    use crate::engine::zone_data::RewardTerms;
    use chrono::Utc;
    use rust_decimal_macros::dec;
    use std::collections::HashMap;
    use std::path::PathBuf;
    use std::sync::Arc;
    use tokio::sync::Notify;

    const CID: &str = "0xMarket";

    fn leg(id: &str, token: &str, cid: &str) -> MarketConfig {
        MarketConfig {
            id: id.to_string(),
            url: String::new(),
            label: format!("leg {id}"),
            condition_id: cid.to_string(),
            token_id: token.to_string(),
            token_label: token.to_string(),
            tick_size: dec!(0.01),
            distance: dec!(0.01),
            min_depth_between: dec!(10),
            order_size: dec!(50),
            expires_at: Utc::now() + chrono::Duration::hours(1),
            paused: false,
            benchmark_bid: None,
            max_volatility: None,
            expiry_told: None,
        }
    }

    /// A book with best bid/ask around `mid`, and `depth` USD between the
    /// best bid and one tick below it (where a 1¢-distance leg quotes).
    fn book(bid: Decimal, ask: Decimal, depth: Decimal) -> TokenBook {
        let mut b = TokenBook { best_bid: Some(bid), best_ask: Some(ask), ..Default::default() };
        if depth > dec!(0) {
            b.bids.insert(bid, depth / bid);
        }
        b
    }

    /// Yes at 95–96¢ (two-sided only), No mirrored at 4–5¢.
    fn state(yes_depth: Decimal, no_depth: Decimal) -> AppState {
        let mut s = AppState::new(PathBuf::from("unused.json"));
        s.configs = vec![leg("y", "YES", CID), leg("n", "NO", CID)];
        s.books.insert("YES".into(), book(dec!(0.95), dec!(0.96), yes_depth));
        s.books.insert("NO".into(), book(dec!(0.04), dec!(0.05), no_depth));
        s
    }

    fn live(s: &mut AppState, id: &str, price: Decimal) {
        s.order_status.insert(id.into(), OrderStatus::Live { order_id: format!("ord-{id}"), price });
    }

    fn action_of(d: &[Decision], id: &str) -> QuoteAction {
        d.iter().find(|x| x.config_id == id).map(|x| x.action.clone()).expect("leg evaluated")
    }

    /// Through the engine's real decision step: a leg's own order, and another
    /// leg of ours on the same outcome, are never counted as depth ahead.
    #[test]
    fn our_own_orders_never_count_as_depth_ahead() {
        let mut s = AppState::new(PathBuf::from("unused.json"));
        let mut a = leg("a", "YES", CID);
        a.min_depth_between = dec!(400);
        a.order_size = dec!(500);
        let mut b = a.clone();
        b.id = "b".into();
        s.configs = vec![a];
        // Best bid 50¢ ($100 of others); our order rests at 49¢ ($500).
        let resting = || {
            let mut bk = TokenBook { best_bid: Some(dec!(0.50)), best_ask: Some(dec!(0.51)), ..Default::default() };
            bk.bids.insert(dec!(0.50), dec!(200));
            bk.bids.insert(dec!(0.49), dec!(500) / dec!(0.49));
            bk
        };
        s.books.insert("YES".into(), resting());
        live(&mut s, "a", dec!(0.49));
        assert_eq!(own_orders(&s, "YES"), vec![(dec!(0.49), dec!(500))]);
        // Best bid steps down onto our order's level (someone joins at 49¢ with
        // $100): our order is now 0¢ behind it and must move to 48¢, but only
        // that $100 of others would be ahead.
        let mut moved = TokenBook { best_bid: Some(dec!(0.49)), best_ask: Some(dec!(0.50)), ..Default::default() };
        moved.bids.insert(dec!(0.49), (dec!(100) + dec!(500)) / dec!(0.49));
        s.books.insert("YES".into(), moved);
        let d = all(&mut s, Instant::now());
        assert!(
            matches!(action_of(&d, "a"), QuoteAction::Cancel { reason: CancelReason::DepthDropped, .. }),
            "{:?}",
            action_of(&d, "a")
        );

        // A second leg of ours on the same outcome: the first one's order at 49¢
        // is no protection for it either.
        s.configs.push(b);
        s.books.insert("YES".into(), resting());
        let d = all(&mut s, Instant::now());
        assert_eq!(action_of(&d, "b"), QuoteAction::Hold, "only $100 of others ahead of 49¢, needs $400");
        // And `a` itself, with only $100 of others ahead of its 49¢ order, comes off.
        assert!(matches!(action_of(&d, "a"), QuoteAction::Cancel { reason: CancelReason::DepthDropped, .. }));
    }

    fn all(s: &mut AppState, now: Instant) -> Vec<Decision> {
        decide(s, |_| true, now)
    }

    /// A placed order's price is kept while a leg holds that order (live or
    /// being cancelled). Once no leg does (its cancel confirmed by any path, or
    /// its leg removed) the next pass forgets it when, as here, the feed's book
    /// no longer shows it or no leg farms its token; otherwise it lingers a few
    /// seconds (`a_released_order_stays_ours_until_the_feed_shows_it_gone`).
    #[test]
    fn a_placed_order_is_forgotten_once_no_leg_holds_it() {
        use crate::engine::ws_manager::PlacedOrder;
        let mut s = state(dec!(100), dec!(100));
        for (order, price) in [("ord-y", dec!(0.94)), ("ord-n", dec!(0.03)), ("confirmed", dec!(0.93))] {
            s.placed_orders.insert(
                order.into(),
                PlacedOrder {
                    token_id: (if order == "ord-n" { "NO" } else { "YES" }).into(),
                    price,
                    usd: dec!(50),
                    released_at: None,
                },
            );
        }
        live(&mut s, "y", dec!(0.94));
        s.order_status
            .insert("n".into(), OrderStatus::Cancelling { order_id: "ord-n".into(), since: std::time::Instant::now() });
        all(&mut s, Instant::now());
        let kept: HashSet<&str> = s.placed_orders.keys().map(String::as_str).collect();
        assert_eq!(kept, HashSet::from(["ord-y", "ord-n"]), "only orders a leg holds");

        // n's cancel is confirmed; y's leg is removed.
        s.order_status.insert("n".into(), OrderStatus::Idle);
        s.configs.retain(|c| c.id != "y");
        s.order_status.remove("y");
        all(&mut s, Instant::now());
        assert!(s.placed_orders.is_empty());
    }

    /// An order of ours no leg holds any more (its cancel confirmed) is still
    /// ours while the feed's book may show it, for every leg on its token. It
    /// goes on the first of: the book shows it gone (its level missing; a level
    /// with fewer shares than the order had may still hold what is left of it),
    /// RELEASED_ORDER_LIMIT, or no leg farming its token. A restart starts with none.
    #[test]
    fn a_released_order_stays_ours_until_the_feed_shows_it_gone() {
        assert!(AppState::new(PathBuf::from("unused.json")).placed_orders.is_empty(), "restart: none");
        let mut s = state(dec!(100), dec!(100));
        let mut yes = TokenBook { best_bid: Some(dec!(0.95)), best_ask: Some(dec!(0.96)), ..Default::default() };
        yes.bids.insert(dec!(0.95), dec!(100)); // $95 of other people's
        yes.bids.insert(dec!(0.90), dec!(50)); // all of it "alone"
        yes.bids.insert(dec!(0.91), dec!(110)); // "shared", and 60 shares of other people's
        yes.bids.insert(dec!(0.93), dec!(50)); // all of it "shrinks"
        s.books.insert("YES".into(), yes);
        s.books.remove("NO"); // the feed is down for NO: nothing proves "no-book" gone
        for (order, token, price) in [
            ("alone", "YES", dec!(0.90)),
            ("shared", "YES", dec!(0.91)),
            ("gone", "YES", dec!(0.92)), // the feed already shows it gone
            ("shrinks", "YES", dec!(0.93)),
            ("no-book", "NO", dec!(0.03)),
            ("unfarmed", "OLD", dec!(0.50)),
        ] {
            // 50 shares each.
            let o = PlacedOrder { token_id: token.into(), price, usd: price * dec!(50), released_at: None };
            s.placed_orders.insert(order.into(), o);
        }
        let kept = |s: &AppState| -> HashSet<String> { s.placed_orders.keys().cloned().collect() };
        let t0 = Instant::now();
        all(&mut s, t0);
        assert_eq!(kept(&s), HashSet::from(["alone", "shared", "shrinks", "no-book"].map(String::from)));
        assert!(s.placed_orders.values().all(|o| o.released_at == Some(t0)));
        // Ours for any leg quoting YES: only other people's money is depth.
        let own = own_orders(&s, "YES");
        assert_eq!(own.len(), 3);
        let depth = s.books["YES"].others_depth_between(dec!(0.89), dec!(0.95), &own);
        assert_eq!(depth, dec!(95) + dec!(0.91) * dec!(60), "$95 at 95¢ and the others' 60 shares at 91¢");

        // The feed catches up: 90¢ goes, 93¢ drops below the order's 50 shares
        // (what a fill left of it could still rest there: kept), and 91¢ is
        // back to the others' 60 (which could still hold ours: kept).
        let yes = s.books.get_mut("YES").unwrap();
        yes.bids.remove(&dec!(0.90));
        yes.bids.insert(dec!(0.93), dec!(20));
        yes.bids.insert(dec!(0.91), dec!(60));
        all(&mut s, t0 + RELEASED_ORDER_LIMIT - Duration::from_millis(1));
        assert_eq!(kept(&s), HashSet::from(["shared", "shrinks", "no-book"].map(String::from)));
        // The time limit: the rest go.
        all(&mut s, t0 + RELEASED_ORDER_LIMIT);
        assert!(s.placed_orders.is_empty());
    }

    /// A released order at a price where another leg of ours (or other people)
    /// also bids takes off at most what that level holds: other levels' money
    /// still counts in full, and depth never goes negative.
    #[test]
    fn a_released_order_never_takes_more_than_its_level_holds() {
        let mut s = state(dec!(100), dec!(100));
        let mut yes = TokenBook { best_bid: Some(dec!(0.95)), best_ask: Some(dec!(0.96)), ..Default::default() };
        yes.bids.insert(dec!(0.95), dec!(100)); // $95 of other people's
                                                // y's live $47 (50 shares) at 94¢. Our cancelled $47 there has already
                                                // left the book, but the 50 shares left could still be it: kept.
        yes.bids.insert(dec!(0.94), dec!(50));
        s.books.insert("YES".into(), yes);
        s.configs[0].order_size = dec!(47);
        live(&mut s, "y", dec!(0.94));
        let old = PlacedOrder { token_id: "YES".into(), price: dec!(0.94), usd: dec!(47), released_at: None };
        s.placed_orders.insert("old".into(), old);
        all(&mut s, Instant::now());
        let own = own_orders(&s, "YES");
        assert_eq!(own, vec![(dec!(0.94), dec!(47)), (dec!(0.94), dec!(47))]);
        // $94 of ours against a $47 level: that level counts nothing, the $95 above all of it.
        assert_eq!(s.books["YES"].others_depth_between(dec!(0.93), dec!(0.95), &own), dec!(95));
        // Other people join at 94¢ ($28.20): under-counted while ours may linger, never below the rest.
        s.books.get_mut("YES").unwrap().bids.insert(dec!(0.94), dec!(80));
        assert_eq!(s.books["YES"].others_depth_between(dec!(0.93), dec!(0.95), &own), dec!(95));
    }

    /// Two legs of ours on YES, quoting 1¢ under the best bid. `a`'s order
    /// (100 shares at 50¢) filled 40 and its cancel is confirmed; the feed
    /// still shows the 60 left at 50¢. Those are ours, not depth: neither leg
    /// (nor `a` itself, its fill report not in yet) places at 49¢ with $0 of
    /// other people's money ahead. Once the feed drops the level, the order is
    /// forgotten and the legs quote as usual.
    #[test]
    fn what_a_fill_left_of_a_cancelled_order_is_never_depth_ahead() {
        let mut s = AppState::new(PathBuf::from("unused.json"));
        s.configs = vec![leg("a", "YES", CID), leg("b", "YES", CID)];
        let mut yes = TokenBook { best_bid: Some(dec!(0.50)), best_ask: Some(dec!(0.51)), ..Default::default() };
        yes.bids.insert(dec!(0.50), dec!(60)); // all ours
        yes.bids.insert(dec!(0.48), dec!(250)); // $120 of other people's
        s.books.insert("YES".into(), yes);
        let o = PlacedOrder { token_id: "YES".into(), price: dec!(0.50), usd: dec!(50), released_at: None };
        s.placed_orders.insert("ord-a".into(), o);
        s.order_status.insert("a".into(), OrderStatus::Idle);
        let t0 = Instant::now();
        let d = all(&mut s, t0);
        assert_eq!((action_of(&d, "a"), action_of(&d, "b")), (QuoteAction::Hold, QuoteAction::Hold));

        let yes = s.books.get_mut("YES").unwrap();
        yes.bids.remove(&dec!(0.50));
        yes.best_bid = Some(dec!(0.48));
        let d = all(&mut s, t0 + Duration::from_secs(1));
        assert!(s.placed_orders.is_empty(), "the level is gone: so is the order");
        assert_eq!(action_of(&d, "b"), QuoteAction::Place { price: dec!(0.47) });
    }

    /// Our cancelled 100 shares shared 50¢ with other people's 50; the feed
    /// shows the 50 left. Those could be ours as well: until the level goes or
    /// RELEASED_ORDER_LIMIT runs out, the order is still left out (other
    /// people's $25 is under-counted, so the leg holds); the first pass after
    /// that quotes.
    #[test]
    fn a_released_order_on_a_shared_level_stays_ours_until_the_time_limit() {
        let mut s = AppState::new(PathBuf::from("unused.json"));
        s.configs = vec![leg("b", "YES", CID)];
        let mut yes = TokenBook { best_bid: Some(dec!(0.50)), best_ask: Some(dec!(0.51)), ..Default::default() };
        yes.bids.insert(dec!(0.50), dec!(50));
        s.books.insert("YES".into(), yes);
        let o = PlacedOrder { token_id: "YES".into(), price: dec!(0.50), usd: dec!(50), released_at: None };
        s.placed_orders.insert("ord-a".into(), o);
        let t0 = Instant::now();
        assert_eq!(action_of(&all(&mut s, t0), "b"), QuoteAction::Hold);
        let d = all(&mut s, t0 + RELEASED_ORDER_LIMIT - Duration::from_millis(1));
        assert_eq!(action_of(&d, "b"), QuoteAction::Hold);
        let d = all(&mut s, t0 + RELEASED_ORDER_LIMIT);
        assert!(s.placed_orders.is_empty());
        assert_eq!(action_of(&d, "b"), QuoteAction::Place { price: dec!(0.49) });
    }

    /// Orders a leg holds (being placed, live, being cancelled) count as ours,
    /// at what they were sent for, whatever the book shows at their price.
    #[test]
    fn held_orders_count_as_ours_whatever_the_book_shows() {
        let mut s = AppState::new(PathBuf::from("unused.json"));
        s.configs = vec![leg("p", "YES", CID), leg("l", "YES", CID), leg("c", "YES", CID)];
        let mut yes = TokenBook { best_bid: Some(dec!(0.50)), best_ask: Some(dec!(0.51)), ..Default::default() };
        yes.bids.insert(dec!(0.50), dec!(100));
        yes.bids.insert(dec!(0.48), dec!(1)); // shrunk under l's order; c's level is gone
        s.books.insert("YES".into(), yes);
        for (order, price, usd) in [("ord-l", dec!(0.48), dec!(30)), ("ord-c", dec!(0.49), dec!(40))] {
            s.placed_orders.insert(order.into(), PlacedOrder { token_id: "YES".into(), price, usd, released_at: None });
        }
        s.order_status.insert("p".into(), OrderStatus::Placing { price: dec!(0.47) });
        s.placing_usd.insert("p".into(), dec!(20));
        s.order_status.insert("l".into(), OrderStatus::Live { order_id: "ord-l".into(), price: dec!(0.48) });
        s.order_status
            .insert("c".into(), OrderStatus::Cancelling { order_id: "ord-c".into(), since: std::time::Instant::now() });
        all(&mut s, Instant::now());
        let own = vec![(dec!(0.47), dec!(20)), (dec!(0.48), dec!(30)), (dec!(0.49), dec!(40))];
        assert_eq!(own_orders(&s, "YES"), own);
        assert!(s.placed_orders.values().all(|o| o.released_at.is_none()));
    }

    /// An auto-pause is recorded when it is decided, so a second evaluation
    /// (the timer racing the feed) holds instead of alerting and cancelling again.
    #[test]
    fn an_auto_pause_is_decided_once() {
        for live_order in [true, false] {
            let mut s = AppState::new(PathBuf::from("unused.json"));
            let mut c = leg("y", "YES", CID);
            c.benchmark_bid = Some(dec!(0.40));
            c.max_volatility = Some(dec!(0.05));
            s.configs = vec![c];
            s.books.insert("YES".into(), book(dec!(0.50), dec!(0.51), dec!(100)));
            if live_order {
                live(&mut s, "y", dec!(0.49));
            }
            let now = Instant::now();
            let first = action_of(&all(&mut s, now), "y");
            let QuoteAction::Deactivate { order_id, reason: DeactivateReason::Volatility } = first else {
                panic!("expected an auto-pause, got {first:?}");
            };
            assert_eq!(order_id.is_some(), live_order);
            assert!(s.configs[0].paused, "paused at decision time");
            if live_order {
                assert!(matches!(s.order_status.get("y"), Some(OrderStatus::Cancelling { .. })));
            }
            assert_eq!(action_of(&all(&mut s, now), "y"), QuoteAction::Hold, "no second alert or cancel");
        }
    }

    /// A trip while an order is being placed: the placement keeps the leg but
    /// is called off (it sends nothing, or what it gets back is cancelled if it
    /// was already past its last check before sending), and a racing
    /// evaluation holds rather than sending a second, "Paused", alert.
    #[test]
    fn an_auto_pause_during_a_placement_releases_it() {
        let mut s = AppState::new(PathBuf::from("unused.json"));
        let mut c = leg("y", "YES", CID);
        c.benchmark_bid = Some(dec!(0.40));
        c.max_volatility = Some(dec!(0.05));
        s.configs = vec![c];
        s.books.insert("YES".into(), book(dec!(0.50), dec!(0.51), dec!(100)));
        let now = Instant::now();
        placer::begin_place(&mut s, "y", dec!(0.49), now).expect("slot claimed");
        assert!(matches!(s.order_status.get("y"), Some(OrderStatus::Placing { .. })));
        assert_eq!(
            action_of(&all(&mut s, now), "y"),
            QuoteAction::Deactivate { order_id: None, reason: DeactivateReason::Volatility }
        );
        assert!(s.configs[0].paused);
        assert!(matches!(s.order_status.get("y"), Some(OrderStatus::Placing { .. })), "kept: its BUY may land");
        assert_eq!(action_of(&all(&mut s, now), "y"), QuoteAction::Hold, "no second alert");
    }

    #[test]
    fn both_sides_ready_place_together() {
        let mut s = state(dec!(100), dec!(100));
        let d = all(&mut s, Instant::now());
        assert!(matches!(action_of(&d, "y"), QuoteAction::Place { .. }));
        assert!(matches!(action_of(&d, "n"), QuoteAction::Place { .. }));
        assert!(s.pair_wait.is_empty());
    }

    #[test]
    fn a_side_that_can_place_waits_for_the_other() {
        // No's depth is thin: it waits on its own terms, so Yes waits for it.
        let mut s = state(dec!(100), dec!(0));
        let d = all(&mut s, Instant::now());
        assert_eq!(action_of(&d, "y"), QuoteAction::Hold);
        assert_eq!(action_of(&d, "n"), QuoteAction::Hold);
        assert_eq!(s.pair_wait.get("y"), Some(&PairWait::OtherSide));
        assert_eq!(s.pair_wait.get("n"), None, "No waits for its own depth, not for Yes");
    }

    #[test]
    fn a_side_placing_or_live_lets_the_other_place() {
        for other in
            [OrderStatus::Placing { price: dec!(0.03) }, OrderStatus::Live { order_id: "o".into(), price: dec!(0.03) }]
        {
            let mut s = state(dec!(100), dec!(100));
            s.order_status.insert("n".into(), other.clone());
            let d = all(&mut s, Instant::now());
            assert!(matches!(action_of(&d, "y"), QuoteAction::Place { .. }), "{other:?}");
        }
    }

    #[test]
    fn a_lone_live_leg_is_pulled_after_the_grace_period_and_backs_off() {
        let mut s = state(dec!(100), dec!(0));
        live(&mut s, "y", dec!(0.94));
        let t0 = Instant::now();
        assert_eq!(action_of(&all(&mut s, t0), "y"), QuoteAction::Hold, "alone, but inside the grace period");
        let almost = t0 + PAIR_GRACE - Duration::from_millis(1);
        assert_eq!(action_of(&all(&mut s, almost), "y"), QuoteAction::Hold);
        let t1 = t0 + PAIR_GRACE;
        assert_eq!(
            action_of(&all(&mut s, t1), "y"),
            QuoteAction::Cancel { order_id: "ord-y".into(), reason: CancelReason::OtherSideDown }
        );
        assert_eq!(s.pair_wait.get("y"), Some(&PairWait::OtherSide));
        assert_eq!(s.pair_retry_at.get("y"), Some(&(t1 + Duration::from_secs(30))));
        assert!(!s.place_retry_at.contains_key("y"), "placement back-off untouched");
        assert!(matches!(s.order_status.get("y"), Some(OrderStatus::Cancelling { .. })), "marked at once");

        // Cancelled; No becomes placeable, but Yes is held back for 30s, so both wait.
        s.order_status.insert("y".into(), OrderStatus::Idle);
        s.books.insert("NO".into(), book(dec!(0.04), dec!(0.05), dec!(100)));
        let d = all(&mut s, t1 + Duration::from_secs(1));
        assert_eq!(action_of(&d, "y"), QuoteAction::Hold);
        assert_eq!(action_of(&d, "n"), QuoteAction::Hold, "Yes is held back, so No waits too");
        // After the back-off both go up together.
        let d = all(&mut s, t1 + Duration::from_secs(30));
        assert!(matches!(action_of(&d, "y"), QuoteAction::Place { .. }));
        assert!(matches!(action_of(&d, "n"), QuoteAction::Place { .. }));
    }

    #[test]
    fn back_off_doubles_up_to_ten_minutes_and_resets_once_both_sides_are_live() {
        assert_eq!(backoff(1), Duration::from_secs(30));
        assert_eq!(backoff(2), Duration::from_secs(60));
        assert_eq!(backoff(5), Duration::from_secs(480));
        assert_eq!(backoff(6), Duration::from_secs(600));
        assert_eq!(backoff(u32::MAX), Duration::from_secs(600));

        let mut s = state(dec!(100), dec!(100));
        s.pair_pulls.insert("y".into(), 4);
        live(&mut s, "y", dec!(0.94));
        live(&mut s, "n", dec!(0.03));
        all(&mut s, Instant::now());
        assert!(!s.pair_pulls.contains_key("y"));
    }

    #[test]
    fn re_pegging_does_not_restart_the_grace_clock() {
        let mut s = state(dec!(100), dec!(0));
        live(&mut s, "y", dec!(0.94));
        let t0 = Instant::now();
        all(&mut s, t0);
        // A re-peg: Cancelling, then Placing, then Live again.
        s.order_status
            .insert("y".into(), OrderStatus::Cancelling { order_id: "ord-y".into(), since: std::time::Instant::now() });
        all(&mut s, t0 + Duration::from_secs(10));
        s.order_status.insert("y".into(), OrderStatus::Placing { price: dec!(0.94) });
        all(&mut s, t0 + Duration::from_secs(12));
        live(&mut s, "y", dec!(0.94));
        assert!(matches!(action_of(&all(&mut s, t0 + PAIR_GRACE), "y"), QuoteAction::Cancel { .. }));
    }

    #[test]
    fn its_own_cancels_and_re_places_do_not_restart_the_clock() {
        // The other side can place on paper but never gets live (say its
        // orders keep bouncing for lack of balance); this side's depth flickers,
        // so it cancels and re-places on its own. It must still come off.
        let mut s = state(dec!(100), dec!(100));
        live(&mut s, "y", dec!(0.94));
        let t0 = Instant::now();
        all(&mut s, t0);
        s.order_status
            .insert("y".into(), OrderStatus::Cancelling { order_id: "ord-y".into(), since: std::time::Instant::now() });
        all(&mut s, t0 + Duration::from_secs(20));
        s.order_status.insert("y".into(), OrderStatus::Idle);
        assert!(matches!(action_of(&all(&mut s, t0 + Duration::from_secs(21)), "y"), QuoteAction::Place { .. }));
        live(&mut s, "y", dec!(0.94));
        assert!(
            matches!(action_of(&all(&mut s, t0 + PAIR_GRACE), "y"), QuoteAction::Cancel { .. }),
            "30s after it first went up alone"
        );

        // Same, but it is idle when the grace period runs out: held back instead.
        let mut s = state(dec!(100), dec!(100));
        live(&mut s, "y", dec!(0.94));
        all(&mut s, t0);
        all(&mut s, t0 + Duration::from_secs(25));
        s.order_status.insert("y".into(), OrderStatus::Idle);
        assert_eq!(action_of(&all(&mut s, t0 + PAIR_GRACE), "y"), QuoteAction::Hold);
        assert_eq!(s.pair_pulls.get("y"), Some(&1));
        assert_eq!(s.pair_retry_at.get("y"), Some(&(t0 + PAIR_GRACE + Duration::from_secs(30))));
    }

    #[test]
    fn a_while_off_the_book_is_a_fresh_start() {
        let mut s = state(dec!(100), dec!(100));
        live(&mut s, "y", dec!(0.94));
        let t0 = Instant::now();
        all(&mut s, t0 + Duration::from_secs(10));
        s.order_status.insert("y".into(), OrderStatus::Idle);
        // Off the book from t0+10; at t0+70 that is PAIR_STALE.
        let d = all(&mut s, t0 + Duration::from_secs(70));
        assert!(matches!(action_of(&d, "y"), QuoteAction::Place { .. }));
        // A new clock from this placement, not the old one.
        assert_eq!(s.pair_alone_since.get("y").map(|c| c.since), Some(t0 + Duration::from_secs(70)));
        assert!(!s.pair_pulls.contains_key("y"));
    }

    #[test]
    fn the_fallback_timer_alone_still_pulls_a_lone_leg() {
        // A quiet market: evaluations only every 30 s.
        let mut s = state(dec!(100), dec!(0));
        live(&mut s, "y", dec!(0.94));
        let t0 = Instant::now();
        all(&mut s, t0);
        assert!(matches!(action_of(&all(&mut s, t0 + Duration::from_secs(30)), "y"), QuoteAction::Cancel { .. }));
    }

    #[test]
    fn a_placement_that_never_happened_costs_no_grace() {
        // Yes keeps being told to place but the placer refuses (its own
        // failure back-off) until t+29; then both sides go up.
        let mut s = state(dec!(100), dec!(100));
        let t = Instant::now();
        for secs in 0..29 {
            let d = all(&mut s, t + Duration::from_secs(secs));
            assert!(matches!(action_of(&d, "y"), QuoteAction::Place { .. }));
            // refused: stays Idle
        }
        all(&mut s, t + Duration::from_secs(29));
        live(&mut s, "y", dec!(0.94));
        s.order_status.insert("n".into(), OrderStatus::Placing { price: dec!(0.03) });
        assert_eq!(
            action_of(&all(&mut s, t + Duration::from_millis(30_500)), "y"),
            QuoteAction::Hold,
            "a full grace period from when it actually went up"
        );
        assert!(matches!(action_of(&all(&mut s, t + Duration::from_secs(59)), "y"), QuoteAction::Cancel { .. }));
    }

    #[test]
    fn a_clock_left_from_before_a_long_spell_at_the_edge_restarts() {
        let mut s = state(dec!(100), dec!(0));
        live(&mut s, "y", dec!(0.94));
        let t0 = Instant::now();
        all(&mut s, t0);
        all(&mut s, t0 + Duration::from_secs(20));
        // An hour at 89.5¢ (one side allowed): the rule stands aside.
        s.books.insert("YES".into(), book(dec!(0.89), dec!(0.90), dec!(100)));
        all(&mut s, t0 + Duration::from_secs(1800));
        // Back over 90¢ with No being placed: the full grace again, not an instant pull.
        s.books.insert("YES".into(), book(dec!(0.95), dec!(0.96), dec!(100)));
        s.order_status.insert("n".into(), OrderStatus::Placing { price: dec!(0.03) });
        let back = t0 + Duration::from_secs(3600);
        assert_eq!(action_of(&all(&mut s, back), "y"), QuoteAction::Hold);
        assert!(matches!(action_of(&all(&mut s, back + PAIR_GRACE), "y"), QuoteAction::Cancel { .. }));
    }

    #[test]
    fn a_back_off_holding_a_leg_at_the_edge_says_why() {
        let mut s = state(dec!(100), dec!(0));
        live(&mut s, "y", dec!(0.94));
        let t0 = Instant::now();
        all(&mut s, t0);
        all(&mut s, t0 + PAIR_GRACE);
        s.order_status.insert("y".into(), OrderStatus::Idle);
        s.books.insert("YES".into(), book(dec!(0.89), dec!(0.90), dec!(100)));
        assert_eq!(action_of(&all(&mut s, t0 + PAIR_GRACE + Duration::from_secs(5)), "y"), QuoteAction::Hold);
        assert_eq!(s.pair_wait.get("y"), Some(&PairWait::OtherSide));
    }

    #[test]
    fn a_pull_leaves_the_placement_back_off_alone() {
        let mut s = state(dec!(100), dec!(0));
        live(&mut s, "y", dec!(0.94));
        let t0 = Instant::now();
        let later = t0 + Duration::from_secs(3600);
        s.place_retry_at.insert("y".into(), later);
        all(&mut s, t0);
        all(&mut s, t0 + PAIR_GRACE);
        assert_eq!(s.place_retry_at.get("y"), Some(&later));
        assert!(s.pair_retry_at.contains_key("y"));
    }

    #[test]
    fn a_side_held_back_or_overdue_does_not_count_as_ready() {
        // No was up alone from t0 (Yes had no depth), cancelled itself at t0+20.
        let mut s = state(dec!(0), dec!(100));
        live(&mut s, "n", dec!(0.03));
        let t0 = Instant::now();
        all(&mut s, t0);
        s.order_status
            .insert("n".into(), OrderStatus::Cancelling { order_id: "ord-n".into(), since: std::time::Instant::now() });
        all(&mut s, t0 + Duration::from_secs(20));
        s.order_status.insert("n".into(), OrderStatus::Idle);
        // At t0+31 both have depth. No is overdue, so it is held back — and Yes
        // must not go up alone on the strength of No "being able to place".
        s.books.insert("YES".into(), book(dec!(0.95), dec!(0.96), dec!(100)));
        let d = all(&mut s, t0 + Duration::from_secs(31));
        assert_eq!(action_of(&d, "n"), QuoteAction::Hold);
        assert_eq!(action_of(&d, "y"), QuoteAction::Hold);
        // Held back No still doesn't count while its back-off runs.
        let d = all(&mut s, t0 + Duration::from_secs(40));
        assert_eq!(action_of(&d, "y"), QuoteAction::Hold);
        // Afterwards both go up together.
        let d = all(&mut s, t0 + Duration::from_secs(61));
        assert!(matches!(action_of(&d, "y"), QuoteAction::Place { .. }));
        assert!(matches!(action_of(&d, "n"), QuoteAction::Place { .. }));
    }

    #[test]
    fn a_pulled_leg_cancelling_does_not_start_a_new_clock() {
        let mut s = state(dec!(100), dec!(0));
        live(&mut s, "y", dec!(0.94));
        let t0 = Instant::now();
        all(&mut s, t0);
        let t1 = t0 + PAIR_GRACE;
        assert!(matches!(action_of(&all(&mut s, t1), "y"), QuoteAction::Cancel { .. }));
        // The pull's cancel takes a while (or gets stuck for a bit).
        for ms in [200, 1500, 20_000] {
            all(&mut s, t1 + Duration::from_millis(ms));
        }
        assert!(!s.pair_alone_since.contains_key("y"));
        s.order_status.insert("y".into(), OrderStatus::Idle);
        s.books.insert("NO".into(), book(dec!(0.04), dec!(0.05), dec!(100)));
        let d = all(&mut s, t1 + Duration::from_millis(30_300));
        assert!(matches!(action_of(&d, "y"), QuoteAction::Place { .. }), "back-off over: no second pull");
        assert_eq!(s.pair_pulls.get("y"), Some(&1));
    }

    #[test]
    fn well_inside_ten_to_ninety_clears_the_back_off() {
        let mut s = state(dec!(100), dec!(0));
        live(&mut s, "y", dec!(0.94));
        let t0 = Instant::now();
        all(&mut s, t0);
        all(&mut s, t0 + PAIR_GRACE);
        s.order_status.insert("y".into(), OrderStatus::Idle);
        s.books.insert("YES".into(), book(dec!(0.50), dec!(0.51), dec!(100)));
        let d = all(&mut s, t0 + PAIR_GRACE + Duration::from_secs(1));
        assert!(matches!(action_of(&d, "y"), QuoteAction::Place { .. }), "one side alone is fine at 50¢");
        assert!(s.pair_retry_at.is_empty() && s.pair_pulls.is_empty() && s.pair_wait.is_empty());
    }

    #[test]
    fn a_price_flickering_across_ninety_cents_still_gets_a_lone_leg_pulled() {
        // 1¢ tick, 1¢ spread: the midpoint flips between 90.5¢ and 89.5¢.
        let mut s = state(dec!(100), dec!(0));
        live(&mut s, "y", dec!(0.89));
        let t0 = Instant::now();
        let out = || book(dec!(0.90), dec!(0.91), dec!(100));
        let edge = || book(dec!(0.89), dec!(0.90), dec!(100));
        for (secs, b) in [(0, out()), (8, edge()), (16, out()), (24, edge())] {
            s.books.insert("YES".into(), b);
            assert!(!matches!(
                action_of(&all(&mut s, t0 + Duration::from_secs(secs)), "y"),
                QuoteAction::Cancel { reason: CancelReason::OtherSideDown | CancelReason::OneSidedNotRewarded, .. }
            ));
        }
        s.books.insert("YES".into(), out());
        assert!(matches!(
            action_of(&all(&mut s, t0 + Duration::from_secs(31)), "y"),
            QuoteAction::Cancel { reason: CancelReason::OtherSideDown, .. }
        ));
        // And while held back, an edge reading doesn't let it straight back in.
        s.order_status.insert("y".into(), OrderStatus::Idle);
        s.books.insert("YES".into(), edge());
        assert_eq!(action_of(&all(&mut s, t0 + Duration::from_secs(35)), "y"), QuoteAction::Hold);
    }

    #[test]
    fn no_midpoint_for_a_while_neither_acts_nor_forgets() {
        let mut s = state(dec!(100), dec!(0));
        live(&mut s, "y", dec!(0.94));
        let t0 = Instant::now();
        all(&mut s, t0);
        s.books.get_mut("YES").unwrap().best_ask = None;
        s.books.get_mut("NO").unwrap().best_ask = None;
        assert_eq!(action_of(&all(&mut s, t0 + Duration::from_secs(20)), "y"), QuoteAction::Hold);
        s.books.insert("YES".into(), book(dec!(0.95), dec!(0.96), dec!(100)));
        s.books.insert("NO".into(), book(dec!(0.04), dec!(0.05), dec!(0)));
        assert!(matches!(action_of(&all(&mut s, t0 + PAIR_GRACE), "y"), QuoteAction::Cancel { .. }));
    }

    #[test]
    fn an_evaluation_racing_a_pull_sees_the_cancel() {
        let mut s = state(dec!(100), dec!(0));
        live(&mut s, "y", dec!(0.94));
        let t0 = Instant::now();
        all(&mut s, t0);
        assert!(matches!(action_of(&all(&mut s, t0 + PAIR_GRACE), "y"), QuoteAction::Cancel { .. }));
        // Before the runner gets to it, the best bid moves into the order: a
        // second evaluation must not re-peg (re-place) the leg being pulled.
        s.books.insert("YES".into(), book(dec!(0.94), dec!(0.95), dec!(100)));
        assert_eq!(action_of(&all(&mut s, t0 + PAIR_GRACE), "y"), QuoteAction::Hold);
    }

    #[test]
    fn a_leg_without_a_book_drops_its_waiting_reason() {
        let mut s = state(dec!(100), dec!(0));
        all(&mut s, Instant::now());
        assert!(s.pair_wait.contains_key("y"));
        s.books.remove("YES");
        all(&mut s, Instant::now());
        assert!(!s.pair_wait.contains_key("y"));
    }

    #[test]
    fn the_other_side_going_live_stops_the_clock() {
        let mut s = state(dec!(100), dec!(100));
        live(&mut s, "y", dec!(0.94));
        let t0 = Instant::now();
        all(&mut s, t0);
        live(&mut s, "n", dec!(0.03));
        all(&mut s, t0 + Duration::from_secs(20));
        s.order_status.insert("n".into(), OrderStatus::Idle);
        // Alone again from t0+40: a fresh 30s.
        assert_eq!(action_of(&all(&mut s, t0 + Duration::from_secs(40)), "y"), QuoteAction::Hold);
        assert_eq!(action_of(&all(&mut s, t0 + Duration::from_secs(69)), "y"), QuoteAction::Hold);
        assert!(matches!(action_of(&all(&mut s, t0 + Duration::from_secs(70)), "y"), QuoteAction::Cancel { .. }));
    }

    #[test]
    fn a_paused_expired_or_failing_other_side_leaves_this_side_waiting() {
        let now = Instant::now();
        let mut paused = state(dec!(100), dec!(100));
        paused.configs[1].paused = true;
        let mut expired = state(dec!(100), dec!(100));
        expired.configs[1].expires_at = Utc::now() - chrono::Duration::seconds(1);
        let mut retrying = state(dec!(100), dec!(100));
        retrying.place_retry_at.insert("n".into(), now + Duration::from_secs(5));
        let mut no_book = state(dec!(100), dec!(100));
        no_book.books.remove("NO");
        let mut cancelling = state(dec!(100), dec!(100));
        cancelling
            .order_status
            .insert("n".into(), OrderStatus::Cancelling { order_id: "x".into(), since: std::time::Instant::now() });
        for (name, mut s) in [
            ("paused", paused),
            ("expired", expired),
            ("retrying", retrying),
            ("no book", no_book),
            ("cancelling", cancelling),
        ] {
            let d = all(&mut s, now);
            assert_eq!(action_of(&d, "y"), QuoteAction::Hold, "{name}");
            assert_eq!(s.pair_wait.get("y"), Some(&PairWait::OtherSide), "{name}");
        }
    }

    fn cfg<'a>(s: &'a mut AppState, id: &str) -> &'a mut MarketConfig {
        s.configs.iter_mut().find(|c| c.id == id).expect("leg")
    }

    fn status_of(s: &AppState, id: &str) -> OrderStatus {
        s.order_status.get(id).cloned().unwrap_or_default()
    }

    /// Carry out a pass's decisions in order, as far as the runner does under
    /// the lock before any call to Polymarket (`runner::execute`): a Place is
    /// claimed only if it still stands, a cancel claims the leg's order, and a
    /// deactivation claims it or frees a placement in flight.
    fn claim(s: &mut AppState, d: &[Decision], now: Instant) {
        for x in d {
            let id = x.config_id.as_str();
            match &x.action {
                QuoteAction::Place { price } => {
                    if place_stands(s, id, *price, now) {
                        placer::begin_place(s, id, *price, now);
                    }
                }
                QuoteAction::Cancel { order_id, .. } => {
                    placer::begin_cancel(s, id, order_id);
                }
                QuoteAction::Deactivate { order_id, .. } => {
                    if !order_id.as_ref().is_some_and(|oid| placer::begin_cancel(s, id, oid)) {
                        placer::settle_unplaced(s, id);
                    }
                }
                QuoteAction::Hold | QuoteAction::Replace { .. } => {}
            }
        }
    }

    /// A side whose market waits on an open-orders check (a placement there
    /// went unclear) has its own claim refused (`placer::begin_place`), so it
    /// is not placing in this pass: the other side must not go up on its
    /// strength, whichever leg comes first. Once the check clears, both go up
    /// together.
    #[test]
    fn a_side_waiting_on_an_order_check_does_not_let_the_other_go_up() {
        let mut wrong = Vec::new();
        for flip in [false, true] {
            let mut s = state(dec!(100), dec!(100));
            if flip {
                s.configs.reverse();
            }
            s.reconcile_tokens.insert("NO".into());
            let t0 = Instant::now();
            let d = all(&mut s, t0);
            claim(&mut s, &d, t0);
            let (y, n) = (status_of(&s, "y"), status_of(&s, "n"));
            if y != OrderStatus::Idle
                || action_of(&d, "y") != QuoteAction::Hold
                || s.pair_wait.get("y") != Some(&PairWait::OtherSide)
            {
                wrong.push(format!("flip {flip}: Yes decided {:?}, now {y:?}; No now {n:?}", action_of(&d, "y")));
            }

            s.reconcile_tokens.clear();
            let t1 = t0 + Duration::from_secs(1);
            let d = all(&mut s, t1);
            claim(&mut s, &d, t1);
            for id in ["y", "n"] {
                assert!(matches!(s.order_status.get(id), Some(OrderStatus::Placing { .. })), "flip {flip}: {id}");
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// The other side has an order, but its own decision in this same pass
    /// takes it down: paused, expired, auto-paused, depth gone under it, or
    /// pulled by this rule. It isn't up for this side to join, whichever leg
    /// comes first, so this side doesn't go up alone.
    #[test]
    fn a_side_coming_down_this_pass_does_not_let_the_other_go_up() {
        type Setup = Box<dyn Fn(&mut AppState, Instant) -> Instant>;
        type Stop = fn(&mut MarketConfig);
        let mut cases: Vec<(String, Setup)> = Vec::new();
        let stops: [(&str, Stop); 3] = [
            ("paused", |c| c.paused = true),
            ("expired", |c| c.expires_at = Utc::now() - chrono::Duration::seconds(1)),
            ("auto-paused", |c| (c.benchmark_bid, c.max_volatility) = (Some(dec!(0.10)), Some(dec!(0.05)))),
        ];
        for (why, stop) in stops {
            for order in [
                OrderStatus::Live { order_id: "ord-n".into(), price: dec!(0.03) },
                OrderStatus::Placing { price: dec!(0.03) },
            ] {
                let name = format!("{why}, {order:?}");
                cases.push((
                    name,
                    Box::new(move |s, t| {
                        s.order_status.insert("n".into(), order.clone());
                        stop(cfg(s, "n"));
                        t
                    }),
                ));
            }
        }
        cases.push((
            "depth gone under its live order".into(),
            Box::new(|s, t| {
                live(s, "n", dec!(0.03));
                s.books.insert("NO".into(), book(dec!(0.04), dec!(0.05), dec!(0)));
                t
            }),
        ));
        cases.push((
            "live, pulled by the rule".into(),
            Box::new(|s, t| {
                // No has been up alone (Yes had no depth) for the grace period.
                s.books.insert("YES".into(), book(dec!(0.95), dec!(0.96), dec!(0)));
                live(s, "n", dec!(0.03));
                all(s, t);
                s.books.insert("YES".into(), book(dec!(0.95), dec!(0.96), dec!(100)));
                t + PAIR_GRACE
            }),
        ));
        let mut wrong = Vec::new();
        for (name, setup) in cases {
            for flip in [false, true] {
                let mut s = state(dec!(100), dec!(100));
                if flip {
                    s.configs.reverse();
                }
                let now = setup(&mut s, Instant::now());
                let d = all(&mut s, now);
                let n = action_of(&d, "n");
                assert!(
                    matches!(n, QuoteAction::Cancel { .. } | QuoteAction::Deactivate { .. }),
                    "{name}, flip {flip}: No must be coming down, got {n:?}"
                );
                claim(&mut s, &d, now);
                let y = status_of(&s, "y");
                if y != OrderStatus::Idle
                    || action_of(&d, "y") != QuoteAction::Hold
                    || s.pair_wait.get("y") != Some(&PairWait::OtherSide)
                {
                    wrong.push(format!("{name}, flip {flip}: Yes decided {:?}, now {y:?}", action_of(&d, "y")));
                }
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// No's BUY is out when both legs are paused: its placement is called off
    /// (its order is cancelled when it lands). The depth under No then goes,
    /// and both are resumed before No's BUY is answered. No's placement won't
    /// stay up, and No could not place now: Yes must not go up on its strength,
    /// whichever leg comes first.
    #[test]
    fn a_side_whose_placement_was_called_off_does_not_let_the_other_go_up() {
        let mut wrong = Vec::new();
        for flip in [false, true] {
            let mut s = state(dec!(100), dec!(100));
            if flip {
                s.configs.reverse();
            }
            let now = Instant::now();
            placer::begin_place(&mut s, "n", dec!(0.03), now).expect("No's slot claimed");
            for id in ["y", "n"] {
                cfg(&mut s, id).paused = true; // Pause both, as the dashboard does
                placer::settle_unplaced(&mut s, id);
            }
            s.books.insert("NO".into(), book(dec!(0.04), dec!(0.05), dec!(0)));
            for id in ["y", "n"] {
                cfg(&mut s, id).paused = false; // Resume both
            }
            let d = all(&mut s, now);
            claim(&mut s, &d, now);
            let y = status_of(&s, "y");
            if y != OrderStatus::Idle || action_of(&d, "y") != QuoteAction::Hold {
                wrong.push(format!("flip {flip}: Yes decided {:?}, now {y:?}", action_of(&d, "y")));
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// A live side is up alone from the pass in which the other side's order
    /// starts coming down: its grace period runs from then, and its back-off
    /// isn't cleared as if both were up together, whichever leg comes first.
    #[test]
    fn a_side_coming_down_does_not_keep_the_other_up() {
        type Setup = fn(&mut AppState);
        let cases: [(&str, Setup); 2] = [
            ("paused", |s| cfg(s, "n").paused = true),
            ("depth gone", |s| {
                s.books.insert("NO".into(), book(dec!(0.04), dec!(0.05), dec!(0)));
            }),
        ];
        let mut wrong = Vec::new();
        for (name, setup) in cases {
            for flip in [false, true] {
                let mut s = state(dec!(100), dec!(100));
                if flip {
                    s.configs.reverse();
                }
                live(&mut s, "y", dec!(0.94));
                live(&mut s, "n", dec!(0.03));
                s.pair_pulls.insert("y".into(), 2);
                setup(&mut s);
                let t0 = Instant::now();
                let d = all(&mut s, t0);
                let n = action_of(&d, "n");
                assert!(
                    matches!(n, QuoteAction::Cancel { .. } | QuoteAction::Deactivate { .. }),
                    "{name}, flip {flip}: No must be coming down, got {n:?}"
                );
                assert_eq!(action_of(&d, "y"), QuoteAction::Hold, "{name}, flip {flip}");
                claim(&mut s, &d, t0);
                // No's cancel is confirmed.
                s.order_status.insert("n".into(), OrderStatus::Idle);
                let almost = action_of(&all(&mut s, t0 + PAIR_GRACE - Duration::from_millis(1)), "y");
                let due = action_of(&all(&mut s, t0 + PAIR_GRACE), "y");
                let retry = s.pair_retry_at.get("y").map(|at| at.saturating_duration_since(t0));
                let pulled = QuoteAction::Cancel { order_id: "ord-y".into(), reason: CancelReason::OtherSideDown };
                // The third pull: 30 s doubled twice.
                if almost != QuoteAction::Hold || due != pulled || retry != Some(PAIR_GRACE + Duration::from_secs(120))
                {
                    wrong.push(format!("{name}, flip {flip}: Yes {almost:?} then {due:?}, retry after {retry:?}"));
                }
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// Just after a feed reconnect one outcome's snapshot can come in before
    /// the other's. A side whose token has no book yet can't be evaluated: a
    /// placement there sends nothing (`placer::run_place`), and a live order
    /// there may be coming down or already gone. Being placed or live, it
    /// isn't up for the side that has its book to join, whichever leg comes
    /// first.
    #[test]
    fn a_side_with_no_book_does_not_let_the_other_go_up() {
        let mut wrong = Vec::new();
        for order in [
            OrderStatus::Placing { price: dec!(0.03) },
            OrderStatus::Live { order_id: "ord-n".into(), price: dec!(0.03) },
        ] {
            for flip in [false, true] {
                let mut s = state(dec!(100), dec!(100));
                if flip {
                    s.configs.reverse();
                }
                s.books.remove("NO");
                s.order_status.insert("n".into(), order.clone());
                let t0 = Instant::now();
                let d = all(&mut s, t0);
                claim(&mut s, &d, t0);
                let y = status_of(&s, "y");
                if y != OrderStatus::Idle
                    || action_of(&d, "y") != QuoteAction::Hold
                    || s.pair_wait.get("y") != Some(&PairWait::OtherSide)
                {
                    wrong.push(format!("{order:?}, flip {flip}: Yes decided {:?}, now {y:?}", action_of(&d, "y")));
                }
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// A live side whose partner's token has no book is up alone as far as
    /// the rule can tell, whichever leg comes first: its grace clock runs and
    /// its back-off isn't cleared, so a book still missing after the grace
    /// period gets it pulled (here its third pull: 30 s doubled twice).
    #[test]
    fn a_side_with_no_book_does_not_keep_the_other_up() {
        let mut wrong = Vec::new();
        for flip in [false, true] {
            let mut s = state(dec!(100), dec!(100));
            if flip {
                s.configs.reverse();
            }
            live(&mut s, "y", dec!(0.94));
            live(&mut s, "n", dec!(0.03));
            s.pair_pulls.insert("y".into(), 2);
            s.books.remove("NO");
            let t0 = Instant::now();
            let first = action_of(&all(&mut s, t0), "y");
            let almost = action_of(&all(&mut s, t0 + PAIR_GRACE - Duration::from_millis(1)), "y");
            let due = action_of(&all(&mut s, t0 + PAIR_GRACE), "y");
            let retry = s.pair_retry_at.get("y").map(|at| at.saturating_duration_since(t0));
            let pulled = QuoteAction::Cancel { order_id: "ord-y".into(), reason: CancelReason::OtherSideDown };
            if first != QuoteAction::Hold
                || almost != QuoteAction::Hold
                || due != pulled
                || retry != Some(PAIR_GRACE + Duration::from_secs(120))
            {
                wrong.push(format!("flip {flip}: Yes {first:?}, {almost:?} then {due:?}, retry after {retry:?}"));
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// Unchanged once the missing book is in: in the pass its snapshot starts,
    /// a side being placed or live lets the other go up, and a live pair keeps
    /// no clock or back-off, whichever leg comes first. A snapshot coming a
    /// moment after the other's costs nothing.
    #[test]
    fn once_its_book_is_in_a_side_being_placed_or_live_counts_as_up_again() {
        for flip in [false, true] {
            for order in [
                OrderStatus::Placing { price: dec!(0.03) },
                OrderStatus::Live { order_id: "ord-n".into(), price: dec!(0.03) },
            ] {
                let mut s = state(dec!(100), dec!(100));
                if flip {
                    s.configs.reverse();
                }
                s.order_status.insert("n".into(), order.clone());
                s.books.remove("NO");
                let t0 = Instant::now();
                all(&mut s, t0);
                s.books.insert("NO".into(), book(dec!(0.04), dec!(0.05), dec!(100)));
                let t1 = t0 + Duration::from_secs(1);
                let d = all(&mut s, t1);
                claim(&mut s, &d, t1);
                assert_eq!(action_of(&d, "y"), QuoteAction::Place { price: dec!(0.94) }, "{order:?}, flip {flip}");
                assert_eq!(status_of(&s, "y"), OrderStatus::Placing { price: dec!(0.94) }, "{order:?}, flip {flip}");
                assert!(!s.pair_wait.contains_key("y"), "{order:?}, flip {flip}");
            }

            let mut s = state(dec!(100), dec!(100));
            if flip {
                s.configs.reverse();
            }
            live(&mut s, "y", dec!(0.94));
            live(&mut s, "n", dec!(0.03));
            s.pair_pulls.insert("y".into(), 2);
            s.books.remove("NO");
            let t0 = Instant::now();
            assert_eq!(action_of(&all(&mut s, t0), "y"), QuoteAction::Hold, "flip {flip}");
            s.books.insert("NO".into(), book(dec!(0.04), dec!(0.05), dec!(100)));
            let d = all(&mut s, t0 + Duration::from_secs(1));
            assert_eq!((action_of(&d, "y"), action_of(&d, "n")), (QuoteAction::Hold, QuoteAction::Hold), "flip {flip}");
            assert!(s.pair_alone_since.is_empty() && s.pair_pulls.is_empty() && s.pair_retry_at.is_empty());
            assert_eq!(action_of(&all(&mut s, t0 + PAIR_GRACE), "y"), QuoteAction::Hold, "flip {flip}: not pulled");
        }
    }

    /// Unchanged: well inside 10–90¢, and at the edges with no back-off, a
    /// side with no book holds nothing back, whichever leg comes first.
    #[test]
    fn well_inside_or_at_the_edge_a_side_with_no_book_holds_nothing_back() {
        for (bid, price) in [(dec!(0.50), dec!(0.49)), (dec!(0.89), dec!(0.88))] {
            for order in [
                OrderStatus::Placing { price: dec!(0.03) },
                OrderStatus::Live { order_id: "ord-n".into(), price: dec!(0.03) },
            ] {
                for flip in [false, true] {
                    let mut s = state(dec!(100), dec!(100));
                    if flip {
                        s.configs.reverse();
                    }
                    s.books.insert("YES".into(), book(bid, bid + dec!(0.01), dec!(100)));
                    s.books.remove("NO");
                    s.order_status.insert("n".into(), order.clone());
                    let now = Instant::now();
                    let d = all(&mut s, now);
                    claim(&mut s, &d, now);
                    let case = format!("{price}, {order:?}, flip {flip}");
                    assert_eq!(action_of(&d, "y"), QuoteAction::Place { price }, "{case}");
                    assert_eq!(status_of(&s, "y"), OrderStatus::Placing { price }, "{case}");
                }
            }
        }
    }

    /// The whole flow, through the runner and the placer against a fake
    /// exchange: No's placement is in its tick read when the feed drops, the
    /// bulk cancel gets no answer (every status kept), and the feed comes back
    /// with Yes's snapshot first. Yes must not be sent: No's placement, with no
    /// book, sends nothing, so Yes would rest alone. Once No's snapshot is in,
    /// both go up together. Either leg order.
    #[tokio::test]
    async fn a_reconnect_with_one_snapshot_in_sends_no_side_alone() {
        use crate::engine::runner;
        use crate::engine::test_support::{env, Fake};
        use std::sync::Arc;
        use tokio::sync::Notify;

        for flip in [false, true] {
            let mut legs = vec![leg("y", "YES", CID), leg("n", "NO", CID)];
            if flip {
                legs.reverse();
            }
            let (e, api, nudge) = (env(legs), Fake::new(dec!(0.01), dec!(0.01)), Arc::new(Notify::new()));
            let yes = || book(dec!(0.95), dec!(0.96), dec!(100));
            let no = || book(dec!(0.04), dec!(0.05), dec!(100));
            {
                let mut s = e.state.write().await;
                s.books.insert("YES".into(), yes());
                s.books.insert("NO".into(), no());
            }
            let tick = Arc::new(Notify::new());
            *api.tick_gate.lock().unwrap() = Some(Arc::clone(&tick));
            let d = decide(&mut *e.state.write().await, |c| c.id == "n", Instant::now());
            runner::execute(d, &api, &e.state, &e.alerter, &nudge).await;
            let started = tokio::time::timeout(Duration::from_secs(5), api.tick_entered.notified()).await;
            assert!(started.is_ok(), "flip {flip}: No's placement never reached its tick read");
            *api.tick_gate.lock().unwrap() = None;
            {
                let mut s = e.state.write().await;
                (s.feed_down, s.ws_connected) = (true, false);
                s.books.clear();
                s.snapshotted.clear();
            }
            {
                let mut s = e.state.write().await;
                (s.feed_down, s.ws_connected) = (false, true);
                s.books.insert("YES".into(), yes());
            }
            let d = decide(&mut *e.state.write().await, |_| true, Instant::now());
            runner::execute(d, &api, &e.state, &e.alerter, &nudge).await;
            tick.notify_one();
            tokio::time::sleep(Duration::from_millis(60)).await;
            let sent = api.placed.lock().unwrap().clone();
            assert!(sent.is_empty(), "flip {flip}: sent {sent:?} with No's book still missing");
            {
                let s = e.state.read().await;
                assert_eq!((status_of(&s, "y"), status_of(&s, "n")), (OrderStatus::Idle, OrderStatus::Idle));
            }

            e.state.write().await.books.insert("NO".into(), no());
            let d = decide(&mut *e.state.write().await, |_| true, Instant::now());
            runner::execute(d, &api, &e.state, &e.alerter, &nudge).await;
            tokio::time::sleep(Duration::from_millis(60)).await;
            let mut placed = api.placed.lock().unwrap().clone();
            placed.sort();
            assert_eq!(placed, vec![dec!(0.03), dec!(0.94)], "flip {flip}: both go up together");
        }
    }

    /// No's order filled (or was cancelled by hand on Polymarket) while its leg
    /// still showed it live. Once the order check has confirmed it gone by its
    /// id (`placer::reconcile`), No is paused until resumed and no longer
    /// counts as up: Yes's grace clock runs and Yes is pulled after the grace
    /// period. Before, No stayed Live on an order that no longer existed, and
    /// Yes rested alone for good. Either leg order.
    #[tokio::test]
    async fn a_side_whose_order_vanished_stops_counting_as_up_once_checked() {
        use crate::engine::test_support::{env, Fake};

        for flip in [false, true] {
            let mut legs = vec![leg("y", "YES", CID), leg("n", "NO", CID)];
            if flip {
                legs.reverse();
            }
            let (e, api) = (env(legs), Fake::new(dec!(0.01), dec!(0.01)));
            {
                let mut s = e.state.write().await;
                s.books.insert("YES".into(), book(dec!(0.95), dec!(0.96), dec!(100)));
                s.books.insert("NO".into(), book(dec!(0.04), dec!(0.05), dec!(100)));
                live(&mut s, "y", dec!(0.94));
                live(&mut s, "n", dec!(0.03));
            }
            api.open.lock().unwrap().insert("YES".into(), vec!["ord-y".into()]);
            api.open.lock().unwrap().insert("NO".into(), vec!["ord-n".into()]);
            let t0 = Instant::now();
            all(&mut *e.state.write().await, t0);
            assert!(!e.state.read().await.pair_alone_since.contains_key("y"), "flip {flip}: both up");

            api.take_off_book("ord-n"); // filled
            placer::reconcile(&*api, &e.state, &e.alerter, "NO").await;
            let mut s = e.state.write().await;
            let t1 = t0 + Duration::from_secs(1);
            let d = all(&mut s, t1);
            assert!(s.pair_alone_since.contains_key("y"), "flip {flip}: Yes is up alone, No's order is gone");
            assert_eq!(action_of(&d, "y"), QuoteAction::Hold, "flip {flip}: inside the grace period");
            assert_eq!((status_of(&s, "n"), cfg(&mut s, "n").paused), (OrderStatus::Idle, true), "flip {flip}");
            assert_eq!(action_of(&d, "n"), QuoteAction::Hold, "flip {flip}: No waits for a Resume");
            assert_eq!(
                action_of(&all(&mut s, t1 + PAIR_GRACE), "y"),
                QuoteAction::Cancel { order_id: "ord-y".into(), reason: CancelReason::OtherSideDown },
                "flip {flip}"
            );
        }
    }

    /// Unchanged: a healthy pair goes up together and stays up past the grace
    /// period with no clock, back-off or waiting reason, whichever leg comes
    /// first; a re-peg on one side (not a safety pull) still counts as up.
    #[test]
    fn a_healthy_pair_goes_up_together_and_stays_up_in_either_order() {
        for flip in [false, true] {
            let mut s = state(dec!(100), dec!(100));
            if flip {
                s.configs.reverse();
            }
            let t0 = Instant::now();
            let d = all(&mut s, t0);
            claim(&mut s, &d, t0);
            for id in ["y", "n"] {
                assert!(matches!(s.order_status.get(id), Some(OrderStatus::Placing { .. })), "flip {flip}: {id}");
            }
            live(&mut s, "y", dec!(0.94));
            live(&mut s, "n", dec!(0.03));
            for secs in [1, 30, 90, 600] {
                let d = all(&mut s, t0 + Duration::from_secs(secs));
                assert_eq!(action_of(&d, "y"), QuoteAction::Hold, "flip {flip}, {secs}s");
                assert_eq!(action_of(&d, "n"), QuoteAction::Hold, "flip {flip}, {secs}s");
            }
            assert!(s.pair_alone_since.is_empty() && s.pair_pulls.is_empty() && s.pair_wait.is_empty());
            // No's best bid moves up: it re-pegs, and still counts as up.
            s.books.insert("NO".into(), book(dec!(0.05), dec!(0.06), dec!(100)));
            let d = all(&mut s, t0 + Duration::from_secs(601));
            assert_eq!(
                action_of(&d, "n"),
                QuoteAction::Replace { order_id: "ord-n".into(), new_price: dec!(0.04) },
                "flip {flip}"
            );
            assert_eq!(action_of(&d, "y"), QuoteAction::Hold, "flip {flip}");
            assert!(s.pair_alone_since.is_empty(), "flip {flip}");
        }
    }

    /// Unchanged: well inside 10–90¢ the other side isn't consulted, so one
    /// coming down or waiting on an order check holds nothing back.
    #[test]
    fn well_inside_ten_to_ninety_the_other_side_holds_nothing_back() {
        for blocked in [false, true] {
            for flip in [false, true] {
                let mut s = state(dec!(100), dec!(100));
                if flip {
                    s.configs.reverse();
                }
                s.books.insert("YES".into(), book(dec!(0.50), dec!(0.51), dec!(100)));
                s.books.insert("NO".into(), book(dec!(0.49), dec!(0.50), dec!(100)));
                if blocked {
                    s.reconcile_tokens.insert("NO".into());
                } else {
                    live(&mut s, "n", dec!(0.48));
                    cfg(&mut s, "n").paused = true;
                }
                let d = all(&mut s, Instant::now());
                assert_eq!(action_of(&d, "y"), QuoteAction::Place { price: dec!(0.49) }, "{blocked} {flip}");
            }
        }
    }

    #[test]
    fn a_single_outcome_farm_stays_off_the_book_while_two_sided_only() {
        let mut s = state(dec!(100), dec!(100));
        s.configs.retain(|c| c.id == "y");
        let t0 = Instant::now();
        assert_eq!(action_of(&all(&mut s, t0), "y"), QuoteAction::Hold);
        assert_eq!(s.pair_wait.get("y"), Some(&PairWait::NoOtherSide));
        live(&mut s, "y", dec!(0.94));
        all(&mut s, t0);
        assert_eq!(
            action_of(&all(&mut s, t0 + PAIR_GRACE), "y"),
            QuoteAction::Cancel { order_id: "ord-y".into(), reason: CancelReason::OneSidedNotRewarded }
        );
    }

    #[test]
    fn inside_ten_to_ninety_cents_nothing_changes() {
        let mut s = state(dec!(100), dec!(0));
        s.books.insert("YES".into(), book(dec!(0.50), dec!(0.51), dec!(100)));
        s.books.insert("NO".into(), book(dec!(0.49), dec!(0.50), dec!(0)));
        let t0 = Instant::now();
        assert!(matches!(action_of(&all(&mut s, t0), "y"), QuoteAction::Place { .. }), "one side alone places");
        live(&mut s, "y", dec!(0.49));
        for secs in [0, 31, 3600] {
            assert_eq!(action_of(&all(&mut s, t0 + Duration::from_secs(secs)), "y"), QuoteAction::Hold);
        }
        assert!(s.pair_alone_since.is_empty() && s.pair_wait.is_empty());
        // Exactly 10¢ / 90¢ still allows one side (same rule as the dashboard).
        // The quoter re-pegs to the new best bid as usual; the rule adds nothing.
        s.books.insert("YES".into(), book(dec!(0.89), dec!(0.91), dec!(100)));
        assert_eq!(
            action_of(&all(&mut s, t0 + Duration::from_secs(7200)), "y"),
            QuoteAction::Replace { order_id: "ord-y".into(), new_price: dec!(0.88) }
        );
        assert!(s.pair_alone_since.is_empty());
    }

    #[test]
    fn the_midpoint_moving_back_inside_clears_the_clock() {
        let mut s = state(dec!(100), dec!(0));
        live(&mut s, "y", dec!(0.94));
        let t0 = Instant::now();
        all(&mut s, t0);
        s.books.insert("YES".into(), book(dec!(0.85), dec!(0.86), dec!(100)));
        all(&mut s, t0 + Duration::from_secs(10));
        assert!(s.pair_alone_since.is_empty());
        s.books.insert("YES".into(), book(dec!(0.95), dec!(0.96), dec!(100)));
        assert_eq!(action_of(&all(&mut s, t0 + PAIR_GRACE), "y"), QuoteAction::Hold, "clock restarted at the crossing");
    }

    #[test]
    fn the_midpoint_comes_from_the_other_side_when_this_book_is_one_sided() {
        let mut s = state(dec!(100), dec!(0));
        s.books.get_mut("YES").unwrap().best_ask = None;
        assert_eq!(action_of(&all(&mut s, Instant::now()), "y"), QuoteAction::Hold);
        assert_eq!(s.pair_wait.get("y"), Some(&PairWait::OtherSide));
        // No midpoint anywhere: the rule can't tell, so it doesn't hold the leg.
        s.books.get_mut("NO").unwrap().best_ask = None;
        assert!(matches!(action_of(&all(&mut s, Instant::now()), "y"), QuoteAction::Place { .. }));
    }

    #[test]
    fn own_cancels_and_deactivations_pass_through() {
        let now = Instant::now();
        // Paused with a live order: deactivates, alone or not.
        let mut s = state(dec!(100), dec!(0));
        s.configs[0].paused = true;
        live(&mut s, "y", dec!(0.94));
        assert!(matches!(action_of(&all(&mut s, now), "y"), QuoteAction::Deactivate { .. }));
        // Depth gone under a live order: its own cancel.
        let mut s = state(dec!(0), dec!(0));
        live(&mut s, "y", dec!(0.94));
        assert!(matches!(
            action_of(&all(&mut s, now), "y"),
            QuoteAction::Cancel { reason: CancelReason::DepthDropped, .. }
        ));
        // Both live, best bid moved onto our order (nothing ahead of it): its own cancel.
        let mut s = state(dec!(100), dec!(100));
        live(&mut s, "y", dec!(0.95));
        live(&mut s, "n", dec!(0.03));
        assert!(matches!(
            action_of(&all(&mut s, now), "y"),
            QuoteAction::Cancel { reason: CancelReason::DepthDropped, .. }
        ));
    }

    #[test]
    fn only_the_same_market_and_the_other_outcome_pair_up() {
        let now = Instant::now();
        let mut s = state(dec!(100), dec!(100));
        // Another market's No is live; ours is not farmed.
        s.configs[1].condition_id = "0xOther".into();
        live(&mut s, "n", dec!(0.03));
        assert_eq!(action_of(&all(&mut s, now), "y"), QuoteAction::Hold);
        assert_eq!(s.pair_wait.get("y"), Some(&PairWait::NoOtherSide));
        // A second Yes leg on the same market is not "the other side".
        let mut s = state(dec!(100), dec!(100));
        s.configs[1] = leg("y2", "YES", CID);
        live(&mut s, "y2", dec!(0.94));
        assert_eq!(action_of(&all(&mut s, now), "y"), QuoteAction::Hold);
        // Market ids compare without case; an empty id never pairs.
        let mut s = state(dec!(100), dec!(100));
        s.configs[1].condition_id = CID.to_lowercase();
        assert!(matches!(action_of(&all(&mut s, now), "y"), QuoteAction::Place { .. }));
        let mut s = state(dec!(100), dec!(100));
        s.configs[0].condition_id.clear();
        s.configs[1].condition_id.clear();
        assert_eq!(action_of(&all(&mut s, now), "y"), QuoteAction::Hold);
    }

    #[test]
    fn heartbeat_failure_blocks_pairing_like_it_blocks_placing() {
        let mut s = state(dec!(100), dec!(100));
        s.heartbeat_paused = true;
        let d = all(&mut s, Instant::now());
        assert_eq!(action_of(&d, "y"), QuoteAction::Hold);
        assert_eq!(action_of(&d, "n"), QuoteAction::Hold);
        assert!(s.pair_wait.is_empty(), "the heartbeat holds them, not the two-sided rule");
    }

    #[test]
    fn selection_limits_what_is_evaluated_and_bookkeeping_follows_removals() {
        let mut s = state(dec!(100), dec!(0));
        live(&mut s, "y", dec!(0.94));
        let d = decide(&mut s, |c| c.id == "n", Instant::now());
        assert_eq!(d.len(), 1);
        assert_eq!(d[0].config_id, "n");
        all(&mut s, Instant::now());
        assert!(s.pair_alone_since.contains_key("y"));
        s.configs.retain(|c| c.id != "y");
        s.pair_pulls.insert("y".into(), 2);
        s.pair_wait.insert("y".into(), PairWait::OtherSide);
        all(&mut s, Instant::now());
        assert!(s.pair_alone_since.is_empty() && s.pair_pulls.is_empty() && !s.pair_wait.contains_key("y"));
    }

    #[test]
    fn bookkeeping_stays_bounded_over_many_cycles() {
        let mut s = state(dec!(100), dec!(0));
        let t0 = Instant::now();
        for i in 0..20_000u64 {
            let now = t0 + Duration::from_secs(i);
            // Churn: legs come and go, orders go up and down.
            let k = i % 7;
            s.configs.push(leg(&format!("x{i}"), &format!("T{k}"), &format!("0x{k}")));
            if s.configs.len() > 12 {
                s.configs.remove(2);
            }
            if i % 3 == 0 {
                live(&mut s, "y", dec!(0.94));
            } else if i % 3 == 1 {
                s.order_status.insert("y".into(), OrderStatus::Idle);
            }
            all(&mut s, now);
            assert!(s.pair_alone_since.len() <= s.configs.len());
            assert!(s.pair_pulls.len() <= s.configs.len());
            assert!(s.pair_wait.len() <= s.configs.len());
        }
    }

    /// A randomized run of the engine loop: books drift across the 10¢/90¢
    /// boundary, depth comes and goes, placements succeed or fail (sometimes
    /// persistently, like an empty balance), legs get paused and resumed, and
    /// every action is carried out with a second of latency. Checked each step:
    /// * outside 10–90¢ no order stays up without a live order on the other
    ///   side for longer than the grace period plus the cancel's latency;
    /// * inside 10–90¢ every decision is exactly the plain quoter's;
    /// * pulls are rate-limited by the back-off (no place-and-cancel loop).
    #[test]
    fn randomized_engine_loop_keeps_the_two_sided_guarantees() {
        let pulls: usize = (1..=24u64).map(|seed| run_sim(seed, 4 * 3600)).sum();
        assert!(pulls > 50, "the runs must exercise the pull path ({pulls} pulls)");
    }

    /// Returns how many times the rule pulled an order.
    fn run_sim(seed: u64, steps: u64) -> usize {
        let mut rng = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        let mut next = move |n: u64| {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            rng % n
        };
        let mut s = state(dec!(100), dec!(100));
        let t0 = Instant::now();
        // In-flight work finishing next step: (leg, outcome).
        enum Done {
            Placed(String, Decimal),
            Failed(String),
            Cancelled(String),
            Replaced(String, Decimal),
        }
        let mut pending: Vec<Done> = Vec::new();
        let mut yes_mid = dec!(0.95);
        let mut fail_no_until = 0u64; // the No side can't place (e.g. no balance)
        let (mut thin_y, mut thin_n) = (false, false);
        let mut order_since: HashMap<String, u64> = HashMap::new(); // own tracker
        let mut pulls_at: Vec<u64> = Vec::new();
        let mut pulls_seen = 0usize;

        for t in 0..steps {
            let now = t0 + Duration::from_secs(t);
            // 1. Finish last step's work.
            for d in pending.drain(..) {
                match d {
                    Done::Placed(id, p) => {
                        if matches!(s.order_status.get(&id), Some(OrderStatus::Placing { .. })) {
                            s.order_status
                                .insert(id.clone(), OrderStatus::Live { order_id: format!("o{id}{t}"), price: p });
                        }
                    }
                    Done::Failed(id) => {
                        s.order_status.insert(id.clone(), OrderStatus::Idle);
                        if next(2) == 0 {
                            s.place_retry_at.insert(id, now + Duration::from_secs(2 + next(30)));
                        }
                    }
                    Done::Cancelled(id) => {
                        s.order_status.insert(id, OrderStatus::Idle);
                    }
                    Done::Replaced(id, p) => {
                        s.order_status
                            .insert(id.clone(), OrderStatus::Live { order_id: format!("o{id}{t}"), price: p });
                    }
                }
            }
            // 2. The market moves.
            if next(20) == 0 {
                let step = Decimal::from(next(5) as i64 - 2) / dec!(100);
                yes_mid = (yes_mid + step).clamp(dec!(0.03), dec!(0.97));
            }
            if next(400) == 0 {
                yes_mid = if next(2) == 0 { dec!(0.50) } else { dec!(0.95) };
            }
            // Depth on each side changes every few minutes, with brief flickers.
            if next(180) == 0 {
                thin_y = !thin_y;
            }
            if next(120) == 0 {
                thin_n = !thin_n;
            }
            let flicker = next(50) == 0;
            let depth = |thin: bool| if thin { dec!(0) } else { dec!(100) };
            let (dy, dn) = (depth(thin_y || flicker), depth(thin_n));
            let bid = yes_mid - dec!(0.005);
            s.books.insert("YES".into(), book(bid, bid + dec!(0.01), dy));
            let nbid = Decimal::ONE - (bid + dec!(0.01));
            s.books.insert("NO".into(), book(nbid, nbid + dec!(0.01), dn));
            if next(1500) == 0 {
                fail_no_until = t + 600 + next(1800);
            }
            if next(2000) == 0 {
                let i = next(2) as usize;
                s.configs[i].paused = !s.configs[i].paused;
            }

            // 3. Decide.
            let raw: Vec<(String, QuoteAction)> = s
                .configs
                .iter()
                .map(|c| {
                    let st = s.order_status.get(&c.id).cloned().unwrap_or_default();
                    (c.id.clone(), quoter::evaluate(c, &s.books[&c.token_id], &st, &own_orders(&s, &c.token_id)))
                })
                .collect();
            let gated = !single_sided_allowed(yes_mid);
            let decisions = all(&mut s, now);
            let well_inside = yes_mid >= CLEARLY_INSIDE.0 && yes_mid <= CLEARLY_INSIDE.1;
            for (id, a) in &raw {
                let got = action_of(&decisions, id);
                if well_inside {
                    assert_eq!(&got, a, "seed {seed} t {t}: well inside 10–90¢ the quoter decides");
                } else if !gated {
                    // At the edges only a back-off can hold a placement.
                    assert!(
                        &got == a || (matches!(a, QuoteAction::Place { .. }) && got == QuoteAction::Hold),
                        "seed {seed} t {t}"
                    );
                }
            }

            // 4. Execute, as the engine does.
            for Decision { config_id: id, action, .. } in decisions {
                match action {
                    QuoteAction::Hold => {}
                    QuoteAction::Place { price } => {
                        if placer::begin_place(&mut s, &id, price, now).is_some() {
                            let fails = (id == "n" && t < fail_no_until) || next(10) == 0;
                            pending.push(if fails { Done::Failed(id) } else { Done::Placed(id, price) });
                        }
                    }
                    QuoteAction::Cancel { order_id, reason } => {
                        if reason != CancelReason::DepthDropped {
                            pulls_at.push(t);
                            pulls_seen += 1;
                        }
                        s.order_status
                            .insert(id.clone(), OrderStatus::Cancelling { order_id, since: std::time::Instant::now() });
                        pending.push(Done::Cancelled(id));
                    }
                    QuoteAction::Replace { order_id, new_price } => {
                        s.order_status
                            .insert(id.clone(), OrderStatus::Cancelling { order_id, since: std::time::Instant::now() });
                        pending.push(Done::Replaced(id, new_price));
                    }
                    QuoteAction::Deactivate { order_id, .. } => match order_id {
                        Some(oid) => {
                            s.order_status.insert(
                                id.clone(),
                                OrderStatus::Cancelling { order_id: oid, since: std::time::Instant::now() },
                            );
                            pending.push(Done::Cancelled(id));
                        }
                        None => {
                            s.order_status.insert(id, OrderStatus::Idle);
                        }
                    },
                }
            }

            // 5. Invariant: outside 10–90¢, an order (live or in flight) without a
            // live order on the other side is gone within grace + latency.
            for (me, other) in [("y", "n"), ("n", "y")] {
                let has_order = !matches!(s.order_status.get(me), None | Some(OrderStatus::Idle));
                let other_live = matches!(s.order_status.get(other), Some(OrderStatus::Live { .. }));
                if gated && has_order && !other_live {
                    let since = *order_since.entry(me.to_string()).or_insert(t);
                    assert!(
                        t - since <= PAIR_GRACE.as_secs() + 3,
                        "seed {seed} t {t}: {me} alone since {since} ({:?} / {:?})",
                        s.order_status.get(me),
                        s.order_status.get(other)
                    );
                } else {
                    order_since.remove(me);
                }
            }
        }
        // 6. Back-off: no window of 10 minutes has more than a handful of pulls
        // (30 + 60 + 120 + 240 s of back-off fit in 10 min, plus the grace).
        for (i, &t) in pulls_at.iter().enumerate() {
            let in_window = pulls_at[i..].iter().take_while(|&&u| u < t + 600).count();
            assert!(in_window <= 6, "seed {seed}: {in_window} pulls within 10 min from t={t}");
        }
        pulls_seen
    }

    // ── Reward-zone fallback, behind the per-market switch ───────────────────

    /// A condition id as Polymarket gives it (0x and 64 hex): the reward
    /// terms of no other shape are ever read.
    const ZCID: &str = "0x4c325469d9b516ef4e6b8f73a81a12607dec075e3c2fd454f91765aaeafc4760";

    /// A 5¢ program with no min size, as read from Polymarket.
    fn five_cents() -> RewardTerms {
        RewardTerms::Active(ZoneTerms::new(dec!(5), dec!(0)).unwrap())
    }

    /// A feed's book: other people's bids (price, USD), asks (price, shares),
    /// and our own orders it shows (price, shares).
    fn zbook(bids: &[(Decimal, Decimal)], asks: &[(Decimal, Decimal)], ours: &[(Decimal, Decimal)]) -> TokenBook {
        let mut b = TokenBook::default();
        for &(p, usd) in bids {
            *b.bids.entry(p).or_default() += usd / p;
        }
        for &(p, shares) in ours {
            *b.bids.entry(p).or_default() += shares;
        }
        b.asks.extend(asks.iter().copied());
        (b.best_bid, b.best_ask) = (b.bids.keys().max().copied(), b.asks.keys().min().copied());
        b
    }

    /// How the reward zone stands for the market in
    /// [`off_unknown_or_no_program_decides_as_today`].
    #[derive(Clone, Copy, Debug)]
    enum ZoneCase {
        OffTermsRead,
        OnUnknown,
        OnNoProgram,
        OnKnown,
    }

    /// Yes (50–52¢ or 95–96¢) and No of one market; Yes idle or live
    /// `yes_below` under the best bid, No idle or live.
    async fn zone_case(
        (bid, ask, at_best): (Decimal, Decimal, Decimal),
        yes_below: Option<Decimal>,
        no_live: bool,
        zone: Option<ZoneCase>,
    ) -> AppState {
        let mut s = AppState::new(PathBuf::from("unused.json"));
        s.configs = vec![MarketConfig { min_depth_between: dec!(100), ..leg("y", "YES", ZCID) }, leg("n", "NO", ZCID)];
        let bids = [(bid, at_best), (bid - dec!(0.01), dec!(45)), (bid - dec!(0.03), dec!(500))];
        s.books.insert("YES".into(), zbook(&bids, &[(ask, dec!(1000))], &[]));
        let no_bids = [(Decimal::ONE - ask, dec!(30))];
        s.books.insert("NO".into(), zbook(&no_bids, &[(Decimal::ONE - bid, dec!(1000))], &[]));
        if let Some(below) = yes_below {
            live(&mut s, "y", bid - below);
        }
        if no_live {
            live(&mut s, "n", dec!(0.99) - ask);
        }
        let on = |s: &mut AppState| s.zone_fallback.insert(ZCID.to_ascii_lowercase());
        match zone {
            None => {}
            Some(ZoneCase::OffTermsRead) => read_terms(&s, ZCID, five_cents()).await,
            Some(ZoneCase::OnUnknown) => {
                on(&mut s);
            }
            Some(ZoneCase::OnNoProgram) => {
                on(&mut s);
                read_terms(&s, ZCID, RewardTerms::NoProgram).await;
            }
            Some(ZoneCase::OnKnown) => {
                on(&mut s);
                read_terms(&s, ZCID, five_cents()).await;
            }
        }
        s
    }

    /// Rule 4 and the switch: with the market off (its terms read or not),
    /// or on with no program or its terms unknown, every evaluation (decide,
    /// the partner probes, place_stands) is today's. On with the terms known,
    /// the same table offers fallbacks.
    #[tokio::test]
    async fn off_unknown_or_no_program_decides_as_today() {
        let now = Instant::now();
        let mut offered = 0;
        for (bid, ask) in [(dec!(0.50), dec!(0.52)), (dec!(0.95), dec!(0.96))] {
            for at_best in [dec!(5), dec!(60), dec!(150)] {
                for yes_below in [None, Some(dec!(0.01)), Some(dec!(0.03)), Some(dec!(0.06))] {
                    for no_live in [false, true] {
                        let book = (bid, ask, at_best);
                        let mut today = zone_case(book, yes_below, no_live, None).await;
                        let decided = all(&mut today, now);
                        for zone in
                            [ZoneCase::OffTermsRead, ZoneCase::OnUnknown, ZoneCase::OnNoProgram, ZoneCase::OnKnown]
                        {
                            let mut s = zone_case(book, yes_below, no_live, Some(zone)).await;
                            let d = all(&mut s, now);
                            if matches!(zone, ZoneCase::OnKnown) {
                                offered += usize::from(d != decided);
                                continue;
                            }
                            let at = format!("{zone:?} {book:?} y {yes_below:?} n {no_live}");
                            assert_eq!(d, decided, "{at}");
                            for (id, p) in [("y", bid - dec!(0.01)), ("y", bid - dec!(0.02)), ("n", dec!(0.99) - ask)] {
                                assert_eq!(place_stands(&s, id, p, now), place_stands(&today, id, p, now), "{at} {id}");
                            }
                        }
                    }
                }
            }
        }
        assert!(offered > 3, "the table never reached the zone: {offered}");
    }

    /// The fake exchange's orders resting on `token`: (id, price, shares).
    fn resting(api: &Fake, token: &str) -> Vec<(String, Decimal, Decimal)> {
        let open = api.open.lock().unwrap().get(token).cloned().unwrap_or_default();
        let (placed, shares) = (api.placed.lock().unwrap().clone(), api.placed_shares.lock().unwrap().clone());
        let nth = |id: &str| id.trim_start_matches("0xorder-").parse::<usize>().unwrap() - 1;
        open.into_iter().map(|id| (id.clone(), placed[nth(&id)], shares[nth(&id)])).collect()
    }

    /// The feed's book changes to other people's `bids` (price, USD), an ask
    /// at `ask` and our orders resting on the exchange right now, and the
    /// engine decides as on a book message; then it decides again on each
    /// nudge the runner sends (the book unchanged: the feed is late), until
    /// none comes for 200 ms. Nothing else triggers a decision: no timer.
    async fn book_update(e: &Env, api: &Arc<Fake>, nudge: &Arc<Notify>, bids: &[(Decimal, Decimal)], ask: Decimal) {
        let ours: Vec<_> = resting(api, "YES").into_iter().map(|(_, p, n)| (p, n)).collect();
        e.state.write().await.books.insert("YES".into(), zbook(bids, &[(ask, dec!(1000))], &ours));
        let mut decisions = decide(&mut *e.state.write().await, |_| true, Instant::now());
        loop {
            runner::execute(decisions, api, &e.state, &e.alerter, nudge).await;
            if tokio::time::timeout(Duration::from_millis(200), nudge.notified()).await.is_err() {
                return;
            }
            decisions = decide(&mut *e.state.write().await, |_| true, Instant::now());
        }
    }

    /// After every step: each order resting on the exchange is held by the
    /// leg, and is ours to leave out of the depth ahead.
    async fn assert_tracked(e: &Env, api: &Fake) {
        let s = e.state.read().await;
        let (held, own) = (held_orders(&s.order_status), own_orders(&s, "YES"));
        for (id, price, shares) in resting(api, "YES") {
            assert!(held.contains(id.as_str()), "{id} rests on the exchange untracked");
            assert!(own.contains(&(price, price * shares)), "{id} would count as depth ahead: {own:?}");
        }
    }

    /// The exchange took `placed` (prices, in order), the first `cancelled`
    /// orders were cancelled, and the leg is `status`; every order is tracked.
    async fn assert_flow(e: &Env, api: &Fake, placed: &[Decimal], cancelled: usize, status: OrderStatus) {
        assert_eq!(*api.placed.lock().unwrap(), placed);
        let gone: Vec<String> = (1..=cancelled).map(|n| format!("0xorder-{n}")).collect();
        assert_eq!(*api.cancelled.lock().unwrap(), gone);
        assert_eq!(status_of(&*e.state.read().await, "a"), status);
        assert_tracked(e, api).await;
    }

    /// Rules 2 and 3 end to end with the switch on and a 5¢ program known:
    /// decide, the runner and the fake exchange, through the runner's nudge.
    /// The leg is 1¢ below the best bid, needs $100 ahead, $50 orders.
    #[tokio::test(start_paused = true)]
    async fn with_the_switch_on_a_thin_target_falls_back_and_comes_back_after_five_seconds() {
        let a = MarketConfig { min_depth_between: dec!(100), ..leg("a", "YES", ZCID) };
        let (e, api, nudge) = (env(vec![a]), Fake::new(dec!(0.01), dec!(0.01)), Arc::new(Notify::new()));
        *api.keeps_book.lock().unwrap() = true;
        {
            let mut s = e.state.write().await;
            s.zone_fallback.insert(ZCID.to_ascii_lowercase());
            read_terms(&s, ZCID, five_cents()).await;
        }
        // Best bid 50¢ with `at_best`, `at_49` at 49¢, $20 at 48¢, $500 at 47¢.
        let bids = |at_best: Decimal, at_49: Decimal| {
            [(dec!(0.50), at_best), (dec!(0.49), at_49), (dec!(0.48), dec!(20)), (dec!(0.47), dec!(500))]
        };
        let live_at = |n: usize, price: Decimal| OrderStatus::Live { order_id: format!("0xorder-{n}"), price };
        let (p47, p48, p49) = (dec!(0.47), dec!(0.48), dec!(0.49));

        // $150 ahead of the target 49¢: placed there.
        book_update(&e, &api, &nudge, &bids(dec!(150), dec!(30)), dec!(0.52)).await;
        assert_flow(&e, &api, &[p49], 0, live_at(1, p49)).await;
        // $60 ahead: pulled with a verified cancel, and the moment it lands
        // placed at 47¢, the highest price in the zone (mid 51¢, new orders
        // from 47¢) with $100 ahead. 48¢ has $90: our own $50 at 49¢, still
        // in the feed's book, is no protection.
        book_update(&e, &api, &nudge, &bids(dec!(60), dec!(30)), dec!(0.52)).await;
        assert_flow(&e, &api, &[p49, p47], 1, live_at(2, p47)).await;
        // $150 ahead of 49¢ again: back up once that has held for 5 s.
        book_update(&e, &api, &nudge, &bids(dec!(150), dec!(30)), dec!(0.52)).await;
        tokio::time::advance(crate::engine::quoter::CLIMB_AFTER).await;
        book_update(&e, &api, &nudge, &bids(dec!(150), dec!(30)), dec!(0.52)).await;
        assert_flow(&e, &api, &[p49, p47, p49], 2, live_at(3, p49)).await;
        // Thin again: back down to 47¢. From here each step comes once our
        // last cancelled 49¢ order, at a level other people share, no longer
        // counts as ours (RELEASED_ORDER_LIMIT).
        tokio::time::advance(RELEASED_ORDER_LIMIT).await;
        book_update(&e, &api, &nudge, &bids(dec!(60), dec!(30)), dec!(0.52)).await;
        assert_flow(&e, &api, &[p49, p47, p49, p47], 3, live_at(4, p47)).await;
        // The ask moves to 54¢ (mid 52¢): 47¢ earns nothing, new orders from
        // 48¢, which now has $105 ahead. The order moves up to it.
        tokio::time::advance(RELEASED_ORDER_LIMIT).await;
        book_update(&e, &api, &nudge, &bids(dec!(60), dec!(45)), dec!(0.54)).await;
        assert_flow(&e, &api, &[p49, p47, p49, p47, p48], 4, live_at(5, p48)).await;
        // The ask moves to 56¢ (mid 53¢): 48¢ earns nothing and new orders
        // start at the target: no protected price in the zone. The order
        // comes off and nothing is placed.
        book_update(&e, &api, &nudge, &bids(dec!(60), dec!(45)), dec!(0.56)).await;
        assert_flow(&e, &api, &[p49, p47, p49, p47, p48], 5, OrderStatus::Idle).await;
        assert!(alerts(&e).contains("the price left the reward zone"));
    }

    #[tokio::test(start_paused = true)]
    async fn a_zone_flip_while_placing_is_applied_when_the_order_lands() {
        let a = MarketConfig { min_depth_between: dec!(100), ..leg("a", "YES", ZCID) };
        let (e, api, nudge) = (env(vec![a]), Fake::new(dec!(0.01), dec!(0.01)), Arc::new(Notify::new()));
        *api.keeps_book.lock().unwrap() = true;
        let reply = Arc::new(Notify::new());
        *api.place_gate.lock().unwrap() = Some(Arc::clone(&reply));
        let book = |depth| zbook(&[(dec!(0.50), depth), (dec!(0.48), dec!(45))], &[(dec!(0.52), dec!(1000))], &[]);
        let pass = || async {
            let decisions = decide(&mut *e.state.write().await, |_| true, Instant::now());
            runner::execute(decisions, &api, &e.state, &e.alerter, &nudge).await;
        };
        e.state.write().await.books.insert("YES".into(), book(dec!(150)));
        pass().await;
        tokio::time::sleep(Duration::from_millis(1)).await;
        assert_eq!(*api.placed.lock().unwrap(), vec![dec!(0.49)]);
        let cache = {
            let mut s = e.state.write().await;
            assert_eq!(status_of(&s, "a"), OrderStatus::Placing { price: dec!(0.49) });
            s.books.insert("YES".into(), book(dec!(60)));
            assert!(crate::engine::zone_data::set_zone(&mut s, ZCID, true).unwrap());
            Arc::clone(&s.zone_cache)
        };
        read_terms_of(&cache, &[ZCID], five_cents()).await;
        nudge.notify_one(); // as on save: the quote pass runs before the reply
        nudge.notified().await;
        pass().await;
        *api.place_gate.lock().unwrap() = None;
        reply.notify_one();
        let live = OrderStatus::Live { order_id: "0xorder-2".into(), price: dec!(0.47) };
        tokio::time::timeout(Duration::from_millis(200), async {
            loop {
                nudge.notified().await;
                if status_of(&*e.state.read().await, "a") == live {
                    break;
                }
                pass().await;
            }
        })
        .await
        .expect("the landing nudge must lead to the fallback without a timer or book update");
        assert_flow(&e, &api, &[dec!(0.49), dec!(0.47)], 1, live).await;
    }

    /// W1: our order on the other outcome at q shows in this book as an ask
    /// at 1 - q. It is no evidence of the market's midpoint, so it doesn't
    /// move this side's zone.
    #[tokio::test]
    async fn our_order_on_the_other_outcome_does_not_move_the_zone() {
        // Yes: $60 at 50¢ and $45 at 49¢ (the target, thin), asks of 100
        // shares at 51¢ and 1000 at 54¢; a 4¢ program.
        let mut s = AppState::new(PathBuf::from("unused.json"));
        s.configs = vec![MarketConfig { min_depth_between: dec!(100), ..leg("y", "YES", ZCID) }, leg("n", "NO", ZCID)];
        let asks = [(dec!(0.51), dec!(100)), (dec!(0.54), dec!(1000))];
        s.books.insert("YES".into(), zbook(&[(dec!(0.50), dec!(60)), (dec!(0.49), dec!(45))], &asks, &[]));
        s.books.insert("NO".into(), book(dec!(0.50), dec!(0.52), dec!(100)));
        s.zone_fallback.insert(ZCID.to_ascii_lowercase());
        read_terms(&s, ZCID, RewardTerms::Active(ZoneTerms::new(dec!(4), dec!(0)).unwrap())).await;
        // Someone else's ask at 51¢: mid 50.5¢, new orders from 48¢, which
        // has $105 ahead.
        assert_eq!(action_of(&all(&mut s, Instant::now()), "y"), QuoteAction::Place { price: dec!(0.48) });
        // Our No bid at 49¢ for 100 shares is that ask: mid 52¢, new orders
        // from 49¢, the target itself. Nothing to fall back to.
        live(&mut s, "n", dec!(0.49));
        let o = PlacedOrder { token_id: "NO".into(), price: dec!(0.49), usd: dec!(49), released_at: None };
        s.placed_orders.insert("ord-n".into(), o);
        assert_eq!(action_of(&all(&mut s, Instant::now()), "y"), QuoteAction::Hold);
    }

    /// Rule 5: outside 10–90¢ the two-sided rule treats a fallback Place as
    /// a Place at the target: held while the other side can't go up, both up
    /// together when it can, and a lone order at the fallback pulled after
    /// the grace period. The zone never lets a side go up alone.
    #[tokio::test]
    async fn the_two_sided_rule_holds_and_pulls_a_fallback_as_at_the_target() {
        // Yes 95–96¢: $5 at 95¢ and $10 at 94¢. The target 94¢ has $5 ahead
        // of the $10 needed; a 5¢ program takes new orders from 92¢, and 93¢
        // has $15 ahead.
        async fn build(no_depth: Decimal) -> AppState {
            let mut s = state(dec!(0), no_depth);
            for c in &mut s.configs {
                c.condition_id = ZCID.into();
            }
            let bids = [(dec!(0.95), dec!(5)), (dec!(0.94), dec!(10))];
            s.books.insert("YES".into(), zbook(&bids, &[(dec!(0.96), dec!(1000))], &[]));
            s.zone_fallback.insert(ZCID.to_ascii_lowercase());
            read_terms(&s, ZCID, five_cents()).await;
            s
        }
        let t0 = Instant::now();
        // No can't go up: Yes waits for it.
        let mut s = build(dec!(0)).await;
        let d = all(&mut s, t0);
        assert_eq!((action_of(&d, "y"), action_of(&d, "n")), (QuoteAction::Hold, QuoteAction::Hold));
        assert_eq!(s.pair_wait.get("y"), Some(&PairWait::OtherSide));
        assert!(!place_stands(&s, "y", dec!(0.93), t0));
        // No can: both go up together, Yes at the fallback.
        let mut s = build(dec!(100)).await;
        let d = all(&mut s, t0);
        assert_eq!(action_of(&d, "y"), QuoteAction::Place { price: dec!(0.93) });
        assert_eq!(action_of(&d, "n"), QuoteAction::Place { price: dec!(0.03) });
        assert!(place_stands(&s, "y", dec!(0.93), t0));
        // Yes rests at the fallback, No can't go up: pulled after the grace period.
        let mut s = build(dec!(0)).await;
        live(&mut s, "y", dec!(0.93));
        assert_eq!(action_of(&all(&mut s, t0), "y"), QuoteAction::Hold);
        assert_eq!(
            action_of(&all(&mut s, t0 + PAIR_GRACE), "y"),
            QuoteAction::Cancel { order_id: "ord-y".into(), reason: CancelReason::OtherSideDown }
        );
    }

    // ── Reward zone: pairs and the edge cases of the switch on ───────────────

    /// A second market's condition id.
    const ZCID2: &str = "0x00000000000000000000000000000000000000000000000000000000000000aa";

    /// The market's switch on, with `terms` read for it.
    async fn zone_on(s: &mut AppState, cid: &str, terms: RewardTerms) {
        s.zone_fallback.insert(cid.to_ascii_lowercase());
        read_terms(s, cid, terms).await;
    }

    /// The feed's two books of one market (`tokens`: Yes, No) from each
    /// outcome's bids (price, USD; other people's and ours alike). Each
    /// outcome's bids show in the other's book as asks at 1 - price, for the
    /// same shares, as in Polymarket's book.
    fn mirrored(s: &mut AppState, tokens: [&str; 2], yes: &[(Decimal, Decimal)], no: &[(Decimal, Decimal)]) {
        let book = |bids: &[(Decimal, Decimal)], other: &[(Decimal, Decimal)]| {
            let mut b = TokenBook::default();
            for &(p, usd) in bids.iter().filter(|l| l.1 > dec!(0)) {
                *b.bids.entry(p).or_default() += usd / p;
            }
            for &(q, usd) in other.iter().filter(|l| l.1 > dec!(0)) {
                *b.asks.entry(Decimal::ONE - q).or_default() += usd / q;
            }
            (b.best_bid, b.best_ask) = (b.bids.keys().max().copied(), b.asks.keys().min().copied());
            b
        };
        s.books.insert(tokens[0].into(), book(yes, no));
        s.books.insert(tokens[1].into(), book(no, yes));
    }

    /// `id`'s order at `price` has landed: live, and recorded as the placer
    /// records it (the USD its shares came to).
    fn landed(s: &mut AppState, id: &str, price: Decimal) {
        let c = cfg(s, id);
        let (token, shares) = (c.token_id.clone(), Executor::shares_from_usd(c.order_size, price).unwrap());
        let order_id = format!("ord-{id}");
        let o = PlacedOrder { token_id: token, price, usd: price * shares, released_at: None };
        s.placed_orders.insert(order_id.clone(), o);
        s.order_status.insert(id.into(), OrderStatus::Live { order_id, price });
        s.placing_usd.remove(id);
    }

    /// P1 (A5): one pass over the state `build` makes, with the legs in
    /// config order and reversed, decides the same for every leg and leaves
    /// the two-sided rule's waiting reasons and back-offs the same. The
    /// decisions, by leg.
    async fn either_order(build: impl AsyncFn() -> AppState, now: Instant) -> HashMap<String, QuoteAction> {
        let mut runs = Vec::new();
        for flip in [false, true] {
            let mut s = build().await;
            if flip {
                s.configs.reverse();
            }
            let d: HashMap<String, QuoteAction> =
                all(&mut s, now).into_iter().map(|x| (x.config_id, x.action)).collect();
            runs.push((d, s.pair_wait.clone(), s.pair_retry_at.clone()));
        }
        let reversed = runs.pop().unwrap();
        let in_order = runs.pop().unwrap();
        assert_eq!(in_order, reversed, "the config order changed the pass");
        in_order.0
    }

    /// One two-sided market (mid 5.5¢): Yes bids `yes_5c` at 5¢ and
    /// `yes_3c` at 3¢, No `no_94c` at 94¢ and $500 at 90¢. Legs 1¢ below
    /// the best bid with $10 ahead: with $5 at 5¢ Yes's target 4¢ is thin,
    /// and with $10 at 3¢ and a 5¢ program (new orders from 2¢) Yes has the
    /// fallback 2¢ ($15 ahead). No's target 93¢ has `no_94c` ahead.
    fn low_books(s: &mut AppState, tokens: [&str; 2], yes_5c: Decimal, yes_3c: Decimal, no_94c: Decimal) {
        let (yes, no) = ([(dec!(0.05), yes_5c), (dec!(0.03), yes_3c)], [(dec!(0.94), no_94c), (dec!(0.90), dec!(500))]);
        mirrored(s, tokens, &yes, &no);
    }

    async fn low_market(yes_3c: Decimal, no_94c: Decimal, on: bool) -> AppState {
        let mut s = AppState::new(PathBuf::from("unused.json"));
        s.configs = vec![leg("y", "YES", ZCID), leg("n", "NO", ZCID)];
        low_books(&mut s, ["YES", "NO"], dec!(5), yes_3c, no_94c);
        if on {
            zone_on(&mut s, ZCID, five_cents()).await;
        }
        s
    }

    /// P3: two-sided, Yes can only fall back and No is at its target: both
    /// go up together and stay up. With no protected price in Yes's zone,
    /// the two-sided rule holds, pulls and backs off exactly as with the
    /// switch off.
    #[tokio::test]
    async fn a_two_sided_pair_with_one_side_on_a_fallback_is_ruled_as_at_the_target() {
        let t0 = Instant::now();
        let d = either_order(async || low_market(dec!(10), dec!(100), true).await, t0).await;
        let both = (QuoteAction::Place { price: dec!(0.02) }, QuoteAction::Place { price: dec!(0.93) });
        assert_eq!((d["y"].clone(), d["n"].clone()), both);
        let mut s = low_market(dec!(10), dec!(100), true).await;
        let d = all(&mut s, t0);
        claim(&mut s, &d, t0);
        assert!(["y", "n"].iter().all(|id| matches!(status_of(&s, id), OrderStatus::Placing { .. })));
        landed(&mut s, "y", dec!(0.02));
        landed(&mut s, "n", dec!(0.93));
        for secs in [1, 30, 90, 600] {
            let d = all(&mut s, t0 + Duration::from_secs(secs));
            assert_eq!((action_of(&d, "y"), action_of(&d, "n")), (QuoteAction::Hold, QuoteAction::Hold), "{secs}s");
        }
        assert!(s.pair_alone_since.is_empty() && s.pair_pulls.is_empty() && s.pair_wait.is_empty());

        // Nothing at 3¢: no fallback for Yes. Every pass as with the switch off.
        let mut runs = Vec::new();
        for on in [false, true] {
            let mut s = low_market(dec!(0), dec!(100), on).await;
            let mut seen = Vec::new();
            let mut pass = |s: &mut AppState, t: Instant| {
                let d = all(s, t);
                let clocks: HashMap<String, (Instant, Instant, bool)> =
                    s.pair_alone_since.iter().map(|(k, c)| (k.clone(), (c.since, c.last, c.pending))).collect();
                seen.push((d, s.pair_wait.clone(), s.pair_retry_at.clone(), s.pair_pulls.clone(), clocks));
            };
            pass(&mut s, t0);
            landed(&mut s, "n", dec!(0.93)); // up alone
            pass(&mut s, t0 + Duration::from_secs(1));
            pass(&mut s, t0 + PAIR_GRACE + Duration::from_secs(1));
            s.order_status.insert("n".into(), OrderStatus::Idle); // the pull's cancel landed
            pass(&mut s, t0 + PAIR_GRACE + Duration::from_secs(2));
            pass(&mut s, t0 + PAIR_GRACE * 3);
            runs.push(seen);
        }
        assert_eq!(runs[0], runs[1]);
        assert_eq!(action_of(&runs[1][0].0, "n"), QuoteAction::Hold, "No waits for Yes");
        let pulled = QuoteAction::Cancel { order_id: "ord-n".into(), reason: CancelReason::OtherSideDown };
        assert_eq!(action_of(&runs[1][2].0, "n"), pulled);
    }

    /// P4 (A5): with the zone in play, a placement in flight counts as up for
    /// the other side only while it still stands: decided afresh, its leg
    /// would place at the same price. One whose depth or zone went under it
    /// (refused at the last check, or pulled when it lands) lets the other side
    /// neither go up nor be claimed, whichever leg comes first.
    #[tokio::test]
    async fn a_doomed_placement_does_not_count_as_up_for_the_other_side() {
        let now = Instant::now();
        let placing = async |yes_3c: Decimal, no_94c: Decimal, id: &str, price: Decimal| {
            let mut s = low_market(dec!(10), dec!(100), true).await;
            placer::begin_place(&mut s, id, price, now).expect("claimed");
            low_books(&mut s, ["YES", "NO"], dec!(5), yes_3c, no_94c);
            s
        };
        // No placing at 93¢, its $10 ahead down to $5: Yes, with its fallback, waits.
        let d = either_order(async || placing(dec!(10), dec!(5), "n", dec!(0.93)).await, now).await;
        assert_eq!(d["y"], QuoteAction::Hold);
        assert!(!place_stands(&placing(dec!(10), dec!(5), "n", dec!(0.93)).await, "y", dec!(0.02), now));
        // Still standing: Yes goes up beside it.
        let d = either_order(async || placing(dec!(10), dec!(100), "n", dec!(0.93)).await, now).await;
        assert_eq!(d["y"], QuoteAction::Place { price: dec!(0.02) });
        // Yes placing at its fallback 2¢: the depth at 3¢ went, or No's bid at
        // 94¢ (Yes's best ask) went and the zone moved up to the target.
        for (yes_3c, no_94c) in [(dec!(0), dec!(100)), (dec!(10), dec!(0))] {
            let d = either_order(async || placing(yes_3c, no_94c, "y", dec!(0.02)).await, now).await;
            assert_eq!(d["n"], QuoteAction::Hold, "{yes_3c} {no_94c}");
        }
        let d = either_order(async || placing(dec!(10), dec!(100), "y", dec!(0.02)).await, now).await;
        assert_eq!(d["n"], QuoteAction::Place { price: dec!(0.93) });
    }

    /// N2: after our No order's cancel is confirmed the No book can drop the
    /// bid before the Yes book drops its mirrored ask. That ask is still ours
    /// (no evidence of the midpoint) until the Yes book shows it gone, for
    /// RELEASED_ORDER_LIMIT at most. With the switch off, as today.
    #[tokio::test]
    async fn our_released_order_on_the_other_outcome_stays_out_of_the_zone_until_this_book_drops_it() {
        // Yes: $60 at 50¢, $45 at 49¢ (its target, thin); No: $460 at 46¢,
        // which shows as 1000 shares asked at 54¢; a 4¢ program. Our released
        // No bid of $49 at 49¢ is 100 shares asked at 51¢ while the Yes book
        // still shows it: counted as someone else's, the mid would be 50.5¢
        // and 48¢ ($105 ahead) a fallback; it is 52¢, with none.
        let build = async |on: bool, shown: bool| {
            let mut s = AppState::new(PathBuf::from("unused.json"));
            s.configs =
                vec![MarketConfig { min_depth_between: dec!(100), ..leg("y", "YES", ZCID) }, leg("n", "NO", ZCID)];
            mirrored(
                &mut s,
                ["YES", "NO"],
                &[(dec!(0.50), dec!(60)), (dec!(0.49), dec!(45))],
                &[(dec!(0.46), dec!(460))],
            );
            if shown {
                let yes = s.books.get_mut("YES").unwrap();
                yes.asks.insert(dec!(0.51), dec!(100));
                yes.best_ask = Some(dec!(0.51));
            }
            let o = PlacedOrder { token_id: "NO".into(), price: dec!(0.49), usd: dec!(49), released_at: None };
            s.placed_orders.insert("ord-n".into(), o);
            if on {
                zone_on(&mut s, ZCID, RewardTerms::Active(ZoneTerms::new(dec!(4), dec!(0)).unwrap())).await;
            }
            s
        };
        let t0 = Instant::now();
        let d = either_order(async || build(true, true).await, t0).await;
        assert_eq!(d["y"], QuoteAction::Hold);
        let mut s = build(true, true).await;
        all(&mut s, t0);
        assert!(s.placed_orders.contains_key("ord-n"), "kept while the Yes book shows it");
        all(&mut s, t0 + RELEASED_ORDER_LIMIT);
        assert!(s.placed_orders.is_empty(), "time limit");
        // The Yes book drops it too: forgotten.
        let mut s = build(true, false).await;
        assert_eq!(action_of(&all(&mut s, t0), "y"), QuoteAction::Hold);
        assert!(s.placed_orders.is_empty());
        // Switch off: forgotten as soon as the No book drops it, as today.
        let mut s = build(false, true).await;
        all(&mut s, t0);
        assert!(s.placed_orders.is_empty());
    }

    /// N2 after a partial fill: 40 of our No order's 100 shares were filled
    /// before the cancel of the rest was confirmed. The No book has dropped
    /// the bid; the Yes book still shows the 60 left as an ask. That ask is
    /// still ours, though fewer shares than the order had (its USD is never
    /// reduced on a fill): kept until the Yes book drops it, as in N2.
    #[tokio::test]
    async fn a_partly_filled_released_order_stays_out_of_the_other_outcomes_zone_while_its_ask_shows() {
        // N2's books, with 60 shares asked at 51¢. Counted as someone else's,
        // the mid would be 50.5¢ and 48¢ ($105 ahead) a fallback.
        let build = async || {
            let mut s = AppState::new(PathBuf::from("unused.json"));
            s.configs =
                vec![MarketConfig { min_depth_between: dec!(100), ..leg("y", "YES", ZCID) }, leg("n", "NO", ZCID)];
            mirrored(
                &mut s,
                ["YES", "NO"],
                &[(dec!(0.50), dec!(60)), (dec!(0.49), dec!(45))],
                &[(dec!(0.46), dec!(460))],
            );
            let yes = s.books.get_mut("YES").unwrap();
            yes.asks.insert(dec!(0.51), dec!(60));
            yes.best_ask = Some(dec!(0.51));
            let o = PlacedOrder { token_id: "NO".into(), price: dec!(0.49), usd: dec!(49), released_at: None };
            s.placed_orders.insert("ord-n".into(), o);
            zone_on(&mut s, ZCID, RewardTerms::Active(ZoneTerms::new(dec!(4), dec!(0)).unwrap())).await;
            s
        };
        let t0 = Instant::now();
        let d = either_order(async || build().await, t0).await;
        assert_eq!(d["y"], QuoteAction::Hold);
        let mut s = build().await;
        all(&mut s, t0);
        assert!(s.placed_orders.contains_key("ord-n"), "kept while the Yes book shows what is left of it");
        assert!(!place_stands(&s, "y", dec!(0.48), t0));
        all(&mut s, t0 + RELEASED_ORDER_LIMIT);
        assert!(s.placed_orders.is_empty(), "time limit");
    }

    async fn live_of(e: &Env, id: &str) -> (String, Decimal) {
        match status_of(&*e.state.read().await, id) {
            OrderStatus::Live { order_id, price } => (order_id, price),
            other => panic!("{id} is {other:?}"),
        }
    }

    /// The feed's books change to other people's bids `yes` and `no` (price,
    /// USD) and our orders resting on the exchange, each outcome's bids
    /// mirrored as the other's asks; the engine decides, then again on each
    /// nudge (the feed late) until none comes for 200 ms. Then, on both
    /// outcomes: at most one order resting, each held by its leg and ours to
    /// leave out of the depth ahead.
    async fn pair_update(
        e: &Env,
        api: &Arc<Fake>,
        nudge: &Arc<Notify>,
        yes: &[(Decimal, Decimal)],
        no: &[(Decimal, Decimal)],
    ) {
        let with_ours = |others: &[(Decimal, Decimal)], token: &str| -> Vec<(Decimal, Decimal)> {
            others.iter().copied().chain(resting(api, token).into_iter().map(|(_, p, n)| (p, p * n))).collect()
        };
        mirrored(&mut *e.state.write().await, ["YES", "NO"], &with_ours(yes, "YES"), &with_ours(no, "NO"));
        let mut decisions = decide(&mut *e.state.write().await, |_| true, Instant::now());
        loop {
            runner::execute(decisions, api, &e.state, &e.alerter, nudge).await;
            if tokio::time::timeout(Duration::from_millis(200), nudge.notified()).await.is_err() {
                break;
            }
            decisions = decide(&mut *e.state.write().await, |_| true, Instant::now());
        }
        let s = e.state.read().await;
        let held = held_orders(&s.order_status);
        for token in ["YES", "NO"] {
            let (rest, own) = (resting(api, token), own_orders(&s, token));
            assert!(rest.len() <= 1, "{token}: {rest:?}");
            for (id, price, shares) in rest {
                assert!(held.contains(id.as_str()), "{id} rests on the exchange untracked");
                assert!(own.contains(&(price, price * shares)), "{id} would count as depth ahead: {own:?}");
            }
        }
    }

    /// P2: switch on, a 5¢ program, both legs 1¢ below the best bid with $100
    /// ahead, through the runner and the fake exchange, in either config
    /// order. Yes rests at its target and No at a fallback; each side then
    /// moves on its own book and the other is left alone.
    #[tokio::test(start_paused = true)]
    async fn in_a_mixed_pair_each_side_moves_on_its_own_book() {
        // Yes: `at_50` at 50¢, $45 at 48¢, $500 at 46¢. No: `at_48` at 48¢, $30
        // at 47¢, $20 at 46¢, $500 at 44¢. Mids 51¢ and 49¢: new orders from
        // 47¢ and 45¢.
        let yes = |at_50: Decimal| [(dec!(0.50), at_50), (dec!(0.48), dec!(45)), (dec!(0.46), dec!(500))];
        let no = |at_48: Decimal| {
            [(dec!(0.48), at_48), (dec!(0.47), dec!(30)), (dec!(0.46), dec!(20)), (dec!(0.44), dec!(500))]
        };
        for flip in [false, true] {
            let mut legs: Vec<_> = [("y", "YES"), ("n", "NO")]
                .map(|(id, t)| MarketConfig { min_depth_between: dec!(100), ..leg(id, t, ZCID) })
                .into();
            if flip {
                legs.reverse();
            }
            let (e, api, nudge) = (env(legs), Fake::new(dec!(0.01), dec!(0.01)), Arc::new(Notify::new()));
            *api.keeps_book.lock().unwrap() = true;
            e.state.write().await.zone_fallback.insert(ZCID.to_ascii_lowercase());
            let cache = Arc::clone(&e.state.read().await.zone_cache);
            read_terms_of(&cache, &[ZCID], five_cents()).await;
            // Yes at its target 49¢ ($150 ahead). No's target 47¢ has $60:
            // No at 45¢, the highest price in its zone with $100 ahead.
            pair_update(&e, &api, &nudge, &yes(dec!(150)), &no(dec!(60))).await;
            let (y1, n1) = (live_of(&e, "y").await, live_of(&e, "n").await);
            assert_eq!((y1.1, n1.1), (dec!(0.49), dec!(0.45)), "flip {flip}");
            // No's target thickens: No moves up to it once that has held for
            // 5 s, Yes is left alone.
            pair_update(&e, &api, &nudge, &yes(dec!(150)), &no(dec!(150))).await;
            tokio::time::advance(crate::engine::quoter::CLIMB_AFTER).await;
            pair_update(&e, &api, &nudge, &yes(dec!(150)), &no(dec!(150))).await;
            let n2 = live_of(&e, "n").await;
            assert_eq!((live_of(&e, "y").await, n2.1), (y1.clone(), dec!(0.47)), "flip {flip}");
            assert_eq!(*api.cancelled.lock().unwrap(), std::slice::from_ref(&n1.0));
            // Yes's target thins: pulled, and once the cancel lands placed at
            // its fallback 47¢ ($105 ahead). No is left alone.
            pair_update(&e, &api, &nudge, &yes(dec!(60)), &no(dec!(150))).await;
            assert_eq!((live_of(&e, "y").await.1, live_of(&e, "n").await), (dec!(0.47), n2), "flip {flip}");
            assert_eq!(*api.cancelled.lock().unwrap(), [n1.0, y1.0]);
            assert_eq!(api.placed.lock().unwrap().len(), 4, "flip {flip}");
        }
    }

    /// N5: a market switched off, its terms read, while another market is
    /// on, decides exactly as with no switch on anywhere: no fallback, a
    /// placement in flight that no longer stands still counts as up, and a
    /// released order goes when its own book drops it. The other market
    /// does use the zone in the same pass.
    #[tokio::test]
    async fn a_market_switched_off_decides_as_today_while_another_is_on() {
        let now = Instant::now();
        let build = async |case: u8, others_on: bool| {
            let mut s = AppState::new(PathBuf::from("unused.json"));
            let (a, b) = (["AYES", "ANO"], ["YES", "NO"]);
            s.configs =
                vec![leg("ay", a[0], ZCID2), leg("an", a[1], ZCID2), leg("y", b[0], ZCID), leg("n", b[1], ZCID)];
            low_books(&mut s, b, dec!(5), dec!(10), dec!(100));
            match case {
                // Yes's target thin, a fallback in its zone.
                0 => low_books(&mut s, a, dec!(5), dec!(10), dec!(100)),
                // No placing at 93¢ with its depth gone; Yes's target 4¢ protected.
                1 => {
                    low_books(&mut s, a, dec!(20), dec!(0), dec!(100));
                    placer::begin_place(&mut s, "an", dec!(0.93), now).expect("claimed");
                    low_books(&mut s, a, dec!(20), dec!(0), dec!(5));
                }
                // No's cancelled order at 93¢ gone from its book, still asked at 7¢ in Yes's.
                _ => {
                    low_books(&mut s, a, dec!(5), dec!(10), dec!(100));
                    let o =
                        PlacedOrder { token_id: a[1].into(), price: dec!(0.93), usd: dec!(46.5), released_at: None };
                    s.placed_orders.insert("ord-an".into(), o);
                    s.books.get_mut(a[0]).unwrap().asks.insert(dec!(0.07), dec!(50));
                }
            }
            if others_on {
                s.zone_fallback.insert(ZCID.to_ascii_lowercase());
                read_terms_of(&s.zone_cache, &[ZCID, ZCID2], five_cents()).await;
            }
            s
        };
        for case in 0..3 {
            let today = either_order(async || build(case, false).await, now).await;
            let d = either_order(async || build(case, true).await, now).await;
            for id in ["ay", "an"] {
                assert_eq!(d[id], today[id], "case {case}: {id}");
            }
            assert_eq!(d["y"], QuoteAction::Place { price: dec!(0.02) }, "the other market is on");
            assert_eq!(today["y"], QuoteAction::Hold);
            let (mut s, mut t) = (build(case, true).await, build(case, false).await);
            for (id, p) in [("ay", dec!(0.04)), ("ay", dec!(0.02)), ("an", dec!(0.93))] {
                assert_eq!(place_stands(&s, id, p, now), place_stands(&t, id, p, now), "case {case}: {id} {p}");
            }
            all(&mut s, now);
            all(&mut t, now);
            let kept = |s: &AppState| s.placed_orders.keys().cloned().collect::<HashSet<_>>();
            assert_eq!(kept(&s), kept(&t), "case {case}");
        }
    }

    // ── Reward zone: a fallback order climbs to the best fallback ────────────

    /// The owner's leg (Yes, one side): 2¢ below the best bid, $225k ahead,
    /// $3.9k orders, a 0.1¢ tick.
    fn owners_leg() -> MarketConfig {
        MarketConfig {
            tick_size: dec!(0.001),
            distance: dec!(0.02),
            min_depth_between: dec!(225000),
            order_size: dec!(3900),
            ..leg("y", "YES", ZCID)
        }
    }

    /// The owner's book from the screenshots: other people's bids (price,
    /// shares), best bid 42.6¢, best ask 42.9¢ (mid 42.75¢), and our $3.9k
    /// order at `ours` on its level. Above 40.8¢ only the total is known: it
    /// sits at the best bid, so the target 40.6¢ has $65.9k ahead, 39.9¢
    /// $208.2k, 39.8¢ $228.5k and 38.8¢ $382.0k.
    fn owners_book(ours: Option<Decimal>) -> TokenBook {
        let known = [
            (dec!(0.408), dec!(32465.31)),
            (dec!(0.407), dec!(70)),
            (dec!(0.406), dec!(380)),
            (dec!(0.404), dec!(21828.61)),
            (dec!(0.403), dec!(3715.78)),
            (dec!(0.402), dec!(77232)),
            (dec!(0.401), dec!(6095.44)),
            (dec!(0.400), dec!(245621.15)),
            (dec!(0.399), dec!(51025)),
            (dec!(0.397), dec!(46258.12)),
            (dec!(0.396), dec!(108387)),
            (dec!(0.395), dec!(1800)),
            (dec!(0.393), dec!(21)),
            (dec!(0.392), dec!(5193.73)),
            (dec!(0.391), dec!(50000)),
            (dec!(0.390), dec!(656.92)),
            (dec!(0.389), dec!(179001.63)),
            (dec!(0.388), dec!(60326)),
            (dec!(0.386), dec!(11521.76)),
            (dec!(0.385), dec!(640)),
            (dec!(0.384), dec!(15300)),
            (dec!(0.381), dec!(40000)),
            (dec!(0.380), dec!(1359.73)),
            (dec!(0.379), dec!(46070.75)),
        ];
        let above_408 = dec!(65942.30) - dec!(0.408) * dec!(32465.31) - dec!(0.407) * dec!(70);
        let mut b = TokenBook::default();
        b.bids.insert(dec!(0.426), (above_408 / dec!(0.426)).round_dp(2));
        b.bids.extend(known);
        if let Some(p) = ours {
            *b.bids.entry(p).or_default() += (dec!(3900) / p).round_dp(2);
        }
        b.asks.extend([(dec!(0.429), dec!(5000)), (dec!(0.430), dec!(20000))]);
        (b.best_bid, b.best_ask) = (Some(dec!(0.426)), Some(dec!(0.429)));
        b
    }

    /// The owner's market with the switch on and its 6.5¢, 200-share program
    /// known, the leg idle.
    async fn owners_market() -> AppState {
        let mut s = AppState::new(PathBuf::from("unused.json"));
        s.configs = vec![owners_leg()];
        s.zone_fallback.insert(ZCID.to_ascii_lowercase());
        read_terms(&s, ZCID, RewardTerms::Active(ZoneTerms::new(dec!(6.5), dec!(200)).unwrap())).await;
        s.books.insert("YES".into(), owners_book(None));
        s
    }

    /// The owner's case: the order rested at 38.8¢ for most of an hour while
    /// 39.8¢, where a pause and resume placed it, had the $225k ahead it
    /// needs. It now moves straight up to 39.8¢ (ten ticks) once 39.8¢ has
    /// been protected for five seconds.
    #[tokio::test]
    async fn owners_case_a_fallback_at_38_8_climbs_to_39_8_after_five_seconds() {
        let t0 = Instant::now();
        let mut s = owners_market().await;
        assert_eq!(action_of(&all(&mut s, t0), "y"), QuoteAction::Place { price: dec!(0.398) }, "idle: 39.8¢");

        s.books.insert("YES".into(), owners_book(Some(dec!(0.388))));
        live(&mut s, "y", dec!(0.388));
        assert_eq!(action_of(&all(&mut s, t0), "y"), QuoteAction::Hold);
        assert_eq!(action_of(&all(&mut s, t0 + Duration::from_millis(4999)), "y"), QuoteAction::Hold);
        assert_eq!(
            action_of(&all(&mut s, t0 + Duration::from_secs(5)), "y"),
            QuoteAction::Replace { order_id: "ord-y".into(), new_price: dec!(0.398) }
        );
    }

    /// Leg "a": 1¢ below the best bid, $100 ahead, $50 orders, a 5¢ program
    /// known, its order at 47¢. The book as [`set_climb_book`] makes it, with
    /// $60 at the best bid: the target 49¢ is thin.
    async fn climb_market(at_49: Decimal) -> AppState {
        let mut s = AppState::new(PathBuf::from("unused.json"));
        s.configs = vec![MarketConfig { min_depth_between: dec!(100), ..leg("a", "YES", ZCID) }];
        s.zone_fallback.insert(ZCID.to_ascii_lowercase());
        read_terms(&s, ZCID, five_cents()).await;
        set_climb_book(&mut s, dec!(60), at_49);
        live(&mut s, "a", dec!(0.47));
        s
    }

    /// `at_50` at the best bid 50¢, `at_49` at 49¢, $480 at 48¢, our order at
    /// 47¢, ask 52¢ (mid 51¢: new orders from 47¢). The target 49¢ has
    /// `at_50` ahead; 48¢ has `at_50` + `at_49`.
    fn set_climb_book(s: &mut AppState, at_50: Decimal, at_49: Decimal) {
        let bids = [(dec!(0.50), at_50), (dec!(0.49), at_49), (dec!(0.48), dec!(480))];
        s.books.insert("YES".into(), zbook(&bids, &[(dec!(0.52), dec!(1000))], &[(dec!(0.47), dec!(50) / dec!(0.47))]));
    }

    /// The five seconds run only while a higher protected fallback stands
    /// without a break: one pass without it (48¢ down to $90 ahead) starts
    /// them again.
    #[tokio::test]
    async fn a_higher_fallback_that_flickers_restarts_the_five_seconds() {
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let mut s = climb_market(dec!(49)).await;
        assert_eq!(action_of(&all(&mut s, at(0)), "a"), QuoteAction::Hold);
        set_climb_book(&mut s, dec!(60), dec!(30));
        assert_eq!(action_of(&all(&mut s, at(3000)), "a"), QuoteAction::Hold, "48¢ thin");
        set_climb_book(&mut s, dec!(60), dec!(49));
        assert_eq!(action_of(&all(&mut s, at(4000)), "a"), QuoteAction::Hold, "48¢ protected again");
        assert_eq!(action_of(&all(&mut s, at(8999)), "a"), QuoteAction::Hold, "4.999 s since it came back");
        assert_eq!(
            action_of(&all(&mut s, at(9000)), "a"),
            QuoteAction::Replace { order_id: "ord-a".into(), new_price: dec!(0.48) }
        );
    }

    /// One climb clock per leg at most. It starts on the first pass that
    /// finds a higher protected fallback, waking the quote loop once, and
    /// runs on through later passes; the loop waits for it until it is due.
    /// Another order starts its own. It goes on the first pass with the
    /// order coming down, with no book for the leg, or with the leg removed.
    #[tokio::test]
    async fn a_climb_clock_is_kept_per_leg_and_dropped_once_it_stops() {
        use crate::engine::quoter::CLIMB_AFTER;
        use futures_util::FutureExt as _;
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let mut s = climb_market(dec!(49)).await;
        let clock = |s: &AppState| s.climb_since.get("a").cloned();
        let woken = |s: &AppState| s.climb_wake.notified().now_or_never().is_some();
        let running = |order: &str, since| Some(ClimbClock { order_id: order.into(), since });

        all(&mut s, t0);
        assert_eq!(clock(&s), running("ord-a", t0));
        assert!(woken(&s), "a clock that starts wakes the quote loop");
        assert_eq!(next_climb_due(&s, t0), Some(t0 + CLIMB_AFTER));
        assert_eq!(next_climb_due(&s, t0 + CLIMB_AFTER), None, "decided on when due");
        all(&mut s, at(1));
        assert_eq!(clock(&s), running("ord-a", t0), "runs on");
        assert!(!woken(&s), "no new wake for a clock that runs on");

        s.order_status.insert("a".into(), OrderStatus::Live { order_id: "ord-b".into(), price: dec!(0.47) });
        all(&mut s, at(2));
        assert_eq!(clock(&s), running("ord-b", at(2)), "another order");
        assert!(woken(&s));
        s.order_status
            .insert("a".into(), OrderStatus::Cancelling { order_id: "ord-b".into(), since: std::time::Instant::now() });
        all(&mut s, at(3));
        assert_eq!(clock(&s), None, "the order coming down");

        live(&mut s, "a", dec!(0.47));
        all(&mut s, at(4));
        s.books.remove("YES");
        all(&mut s, at(5));
        assert_eq!(clock(&s), None, "no book");
        set_climb_book(&mut s, dec!(60), dec!(49));
        all(&mut s, at(6));
        assert_eq!(clock(&s), running("ord-a", at(6)));
        s.configs.clear();
        all(&mut s, at(7));
        assert!(s.climb_since.is_empty(), "the leg removed");
        assert_eq!(next_climb_due(&s, t0), None);
    }

    /// With the switch on, a move back up to the leg's own price waits the
    /// same five seconds: the order at the fallback 47¢ moves up once the
    /// target 49¢ ($150 ahead) has stayed safe for 5 s. One clock per leg:
    /// it runs on while some higher price is safe, first the fallback 48¢,
    /// then the target, and the order goes to the best of them.
    #[tokio::test]
    async fn with_the_switch_on_a_move_back_up_to_the_target_waits_five_seconds_too() {
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let to = |p: Decimal| QuoteAction::Replace { order_id: "ord-a".into(), new_price: p };
        let mut s = climb_market(dec!(49)).await;
        set_climb_book(&mut s, dec!(150), dec!(49));
        assert_eq!(action_of(&all(&mut s, at(0)), "a"), QuoteAction::Hold, "49¢ safe");
        assert_eq!(action_of(&all(&mut s, at(4999)), "a"), QuoteAction::Hold);
        assert_eq!(action_of(&all(&mut s, at(5000)), "a"), to(dec!(0.49)));

        let mut s = climb_market(dec!(49)).await;
        assert_eq!(action_of(&all(&mut s, at(0)), "a"), QuoteAction::Hold, "48¢ safe");
        set_climb_book(&mut s, dec!(150), dec!(49));
        assert_eq!(action_of(&all(&mut s, at(3000)), "a"), QuoteAction::Hold, "49¢ safe too");
        assert_eq!(action_of(&all(&mut s, at(5000)), "a"), to(dec!(0.49)));
    }

    /// An order at its target, 49¢, when the best bid moves up to 51¢ with
    /// $150 there: the new target 50¢ is safe. With the switch on the order
    /// follows after 5 s; with it off, at once, as before.
    #[tokio::test]
    async fn following_the_bid_up_waits_with_the_switch_on_and_not_with_it_off() {
        let t0 = Instant::now();
        let follow = QuoteAction::Replace { order_id: "ord-a".into(), new_price: dec!(0.50) };
        let market = async |on: bool| {
            let mut s = climb_market(dec!(49)).await;
            let bids = [(dec!(0.51), dec!(150)), (dec!(0.50), dec!(60))];
            let ours = [(dec!(0.49), dec!(50) / dec!(0.49))];
            s.books.insert("YES".into(), zbook(&bids, &[(dec!(0.53), dec!(1000))], &ours));
            live(&mut s, "a", dec!(0.49));
            if !on {
                s.zone_fallback.clear();
            }
            s
        };
        let mut s = market(true).await;
        assert_eq!(action_of(&all(&mut s, t0), "a"), QuoteAction::Hold);
        assert_eq!(action_of(&all(&mut s, t0 + Duration::from_millis(4999)), "a"), QuoteAction::Hold);
        assert_eq!(action_of(&all(&mut s, t0 + Duration::from_secs(5)), "a"), follow);
        let mut s = market(false).await;
        assert_eq!(action_of(&all(&mut s, t0), "a"), follow, "switch off");
        assert!(s.climb_since.is_empty());
    }
}

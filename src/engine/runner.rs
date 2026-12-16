//! Carry out the engine's decisions: the one place where a [`Decision`] turns
//! into calls to Polymarket. Used by both triggers — book updates
//! (`ws_manager`) and the 30 s timer (`app`) — so they can't drift apart, and
//! generic over [`OrderApi`] so it runs against the test fake too.
//!
//! Every state change here is a compare-and-set: a placement only claims an
//! Idle leg whose decision still stands (`pairing::place_stands`,
//! `placer::begin_place`), a cancel only claims the order the leg still holds
//! (`placer::begin_cancel`). A decision made a moment ago that no longer
//! matches the leg does nothing.
//!
//! A re-peg (Replace) cancels the old order and, once Polymarket confirms it
//! gone, hands the leg back to the normal decision path (Idle + a nudge), so the
//! new order goes through every check a first placement does: depth ahead, the
//! two-sided rule, tick handling, retries and "not enough balance".

use std::sync::Arc;

use tokio::sync::{Notify, RwLock};
use tracing::{error, info, warn};

use crate::engine::alerts::{Alerter, LegAlert};
use crate::engine::pairing::{self, Decision};
use crate::engine::placer::{self, Fate, OrderApi};
use crate::engine::quoter::{CancelReason, DeactivateReason, QuoteAction};
use crate::engine::ws_manager::AppState;
use crate::types::{AlertKind, AlertLevel, MarketConfig, OrderStatus};

/// Run one batch of decisions. Placements and cancels are spawned; the
/// function returns once each decision has claimed (or skipped) its leg.
pub async fn execute<A: OrderApi>(
    decisions: Vec<Decision>,
    api: &Arc<A>,
    state: &Arc<RwLock<AppState>>,
    alerter: &Arc<Alerter>,
    nudge: &Arc<Notify>,
) {
    for d in decisions {
        let Decision { config_id, action, token_id, tick_size } = d;
        match action {
            QuoteAction::Hold => {}
            QuoteAction::Place { price } => {
                if let Some((attempt, order_size, in_flight)) = claim_place(state, &config_id, price).await {
                    let (api, state, alerter, nudge) =
                        (Arc::clone(api), Arc::clone(state), Arc::clone(alerter), Arc::clone(nudge));
                    tokio::spawn(async move {
                        // Counted until the call ends, even if the leg is released meanwhile.
                        let _in_flight = in_flight;
                        let outcome = placer::run_place(
                            api, state, alerter, config_id, attempt, token_id, order_size, price, tick_size,
                        )
                        .await;
                        // While the leg was placing, its evaluations checked pause,
                        // expiry and volatility but skipped the depth and price
                        // checks, and the book may have moved under the new order:
                        // check it now, not on the next book message or the 30 s timer.
                        // So for one not sent because the depth ahead went
                        // meanwhile: the leg quotes again from the book as it is.
                        if matches!(outcome, placer::Outcome::Placed | placer::Outcome::DepthGone) {
                            nudge.notify_one();
                        }
                    });
                }
            }
            QuoteAction::Cancel { order_id, reason } => {
                cancel(api, state, alerter, nudge, config_id, order_id, reason).await;
            }
            QuoteAction::Replace { order_id, new_price } => {
                replace(api, state, alerter, nudge, config_id, order_id, token_id, new_price, tick_size).await;
            }
            QuoteAction::Deactivate { order_id, reason } => {
                deactivate(api, state, alerter, config_id, order_id, reason).await;
            }
        }
    }
}

/// Claim the slot (Idle, heartbeat healthy, no retry delay) so concurrent
/// events never place twice, and read the leg's size at that moment.
/// The decision was made under a lock released since: it is only claimed if,
/// re-made from the book and settings as they are now, it still stands.
/// Otherwise nothing is sent and the leg stays Idle for the next decision.
/// Returns the attempt, the size and the placement call's in-flight count.
async fn claim_place(
    state: &RwLock<AppState>,
    config_id: &str,
    price: rust_decimal::Decimal,
) -> Option<(u64, rust_decimal::Decimal, placer::InFlight)> {
    let mut s = state.write().await;
    let now = tokio::time::Instant::now();
    if !pairing::place_stands(&s, config_id, price, now) {
        if s.order_status.get(config_id).is_none_or(|st| *st == OrderStatus::Idle) {
            info!("Place at {price} for leg {config_id} not sent: the book, settings or other side changed");
        }
        return None;
    }
    let size = s.configs.iter().find(|c| c.id == config_id).map(|c| c.order_size);
    match (size, placer::begin_place(&mut s, config_id, price, now)) {
        (Some(size), Some(attempt)) => Some((attempt, size, placer::InFlight::start(&s))),
        _ => None,
    }
}

/// Cancel the leg's order (only if it still holds it) and free the leg once
/// Polymarket confirms it gone. Unconfirmed cancels stay `Cancelling`; the
/// timer retries them (`placer::confirm_stuck_cancel`). A leg freed after a
/// cancel for lost depth, or for leaving the reward zone, gets a nudge, as
/// after a re-peg, so it quotes again at once where depth allows (an order
/// the best bid moved into is pulled this way, not re-pegged, when it is no
/// longer protected). An order found
/// filled stops the leg instead (`placer::pause_for_fill`): no "cancelled"
/// alert and no nudge.
async fn cancel<A: OrderApi>(
    api: &Arc<A>,
    state: &Arc<RwLock<AppState>>,
    alerter: &Arc<Alerter>,
    nudge: &Arc<Notify>,
    config_id: String,
    order_id: String,
    reason: CancelReason,
) {
    let leg = {
        let mut s = state.write().await;
        // For its alert: `placed_orders` keeps it while the order is `Live` or already `Cancelling`.
        let price = s.placed_orders.get(&order_id).map(|o| o.price);
        if !placer::begin_cancel(&mut s, &config_id, &order_id) {
            return;
        }
        s.configs.iter().find(|c| c.id == config_id).map(|c| (LegAlert::from(c).priced(price), c.order_size))
    };
    let (api, state, alerter, nudge) = (Arc::clone(api), Arc::clone(state), Arc::clone(alerter), Arc::clone(nudge));
    tokio::spawn(async move {
        match api.cancel_verified(&order_id).await {
            Ok(Fate::Gone) => {
                if let Some((leg, size)) = leg {
                    let detail = format!("${size} of {} — {}", leg.side(), reason.describe());
                    leg.headed(&alerter, AlertLevel::Info, AlertKind::OrderCancelled, "Order cancelled", detail);
                }
                let freed = placer::free_if_cancelling(&mut *state.write().await, &config_id, &order_id);
                if freed && matches!(reason, CancelReason::DepthDropped | CancelReason::OutOfZone) {
                    nudge.notify_one();
                }
            }
            Ok(Fate::Filled) => placer::pause_for_fill(&state, &alerter, &config_id, &order_id).await,
            Ok(Fate::Open) => {
                warn!("Order {order_id} still on the book after a verified cancel — the timer retries it");
                let leg = leg.map_or_else(|| LegAlert::unavailable("", None), |(leg, _)| leg);
                leg.headed(
                    &alerter,
                    AlertLevel::Warn,
                    AlertKind::Rejected,
                    "Cancel not confirmed",
                    format!("Order {order_id} is still live. Retrying every 30 s."),
                );
            }
            Err(e) => error!("Cancel order {order_id} failed (the timer retries it): {e}"),
        }
    });
}

/// After a tick-size read fails during a re-peg, wait this long before the leg
/// tries to re-peg again (it keeps its working order meanwhile).
const REPEG_TICK_RETRY: std::time::Duration = std::time::Duration::from_secs(10);

/// Re-peg. First check the new price fits the order library's tick while the
/// old order still stands (with a stale tick, cancelling would leave the leg
/// with no order) — nothing is claimed yet, so a failed check has nothing to
/// undo and can't disturb a cancel someone else started. Then claim the order
/// (only if the leg still holds it), cancel it, and once it's confirmed gone
/// hand the leg back to the decision path: Idle, marked as a re-peg (the
/// "Order moved" alert), and a nudge so the engine decides — and places —
/// straight away. One re-peg per leg at a time; a failed tick read waits
/// [`REPEG_TICK_RETRY`] before the next. An old order found filled stops the
/// leg instead (`placer::pause_for_fill`): nothing is re-placed.
#[allow(clippy::too_many_arguments)]
async fn replace<A: OrderApi>(
    api: &Arc<A>,
    state: &Arc<RwLock<AppState>>,
    alerter: &Arc<Alerter>,
    nudge: &Arc<Notify>,
    config_id: String,
    order_id: String,
    token_id: String,
    new_price: rust_decimal::Decimal,
    tick_size: rust_decimal::Decimal,
) {
    {
        let mut s = state.write().await;
        if s.heartbeat_paused {
            return; // Polymarket unreachable: don't take a working order down
        }
        if s.repeg_retry_at.get(&config_id).is_some_and(|t| tokio::time::Instant::now() < *t) {
            return; // the last tick read failed moments ago
        }
        if !s.repegging_now.insert(config_id.clone()) {
            return; // already re-pegging this leg
        }
    }
    let (api, state, alerter, nudge) = (Arc::clone(api), Arc::clone(state), Arc::clone(alerter), Arc::clone(nudge));
    tokio::spawn(async move {
        repeg(&*api, &state, &alerter, &nudge, &config_id, &order_id, &token_id, new_price, tick_size).await;
        state.write().await.repegging_now.remove(&config_id);
    });
}

#[allow(clippy::too_many_arguments)]
async fn repeg<A: OrderApi>(
    api: &A,
    state: &Arc<RwLock<AppState>>,
    alerter: &Alerter,
    nudge: &Notify,
    config_id: &str,
    order_id: &str,
    token_id: &str,
    new_price: rust_decimal::Decimal,
    tick_size: rust_decimal::Decimal,
) {
    match placer::check_tick(api, state, alerter, token_id, tick_size, new_price).await {
        placer::TickCheck::Ok => {}
        // The tick changed and the config adopted it: the next decision re-quotes.
        placer::TickCheck::Requote => return,
        placer::TickCheck::Error(e) => {
            warn!("Replace skipped (keeping the current order): {e}");
            state
                .write()
                .await
                .repeg_retry_at
                .insert(config_id.to_string(), tokio::time::Instant::now() + REPEG_TICK_RETRY);
            return;
        }
    }
    // Claim the order now, only if the leg still holds it.
    if !placer::begin_cancel(&mut *state.write().await, config_id, order_id) {
        return;
    }
    match api.cancel_verified(order_id).await {
        Ok(Fate::Gone) => {
            let freed = {
                let mut s = state.write().await;
                let freed = placer::free_if_cancelling(&mut s, config_id, order_id);
                if freed {
                    s.repegging.insert(config_id.to_string());
                    s.repeg_retry_at.remove(config_id);
                }
                freed
            };
            if freed {
                nudge.notify_one();
            }
        }
        Ok(Fate::Filled) => placer::pause_for_fill(state, alerter, config_id, order_id).await,
        // Still on the book, or unknown: stay Cancelling; the timer retries
        // until Polymarket confirms, and nothing is placed beside it.
        Ok(Fate::Open) => warn!("Replace: {order_id} still on the book after a verified cancel — the timer retries it"),
        Err(e) => error!("Replace: cancel of {order_id} failed (the timer retries it): {e}"),
    }
}

/// Paused, expired or auto-paused: cancel the order the leg holds (or settle
/// a placement in flight), then alert once. An expiry is told once per
/// expiry time ([`first_telling`]), marked under the claim's lock; the mark
/// is saved by the quote loop's next pass ([`tell_waiting_expiries`]), so no
/// claim or cancel waits on a disk write. A leg removed since is not told.
/// An auto-pause is saved after its cancel is dispatched, so a slow disk
/// never holds up pulling the order, and only while the leg is still
/// paused; a crash between the two leaves the leg unpaused on disk (an
/// accepted trade-off). A decision the leg has moved
/// past by the time its order is claimed (resumed after an auto-pause,
/// extended after an expiry) only finishes the cancel already claimed for its
/// order: it pauses, saves, settles and alerts nothing. An auto-pause resumed
/// after the claim but before its save is not saved or alerted either. A
/// Resume that lands after the auto-pause's save saves again itself, so
/// markets.json still ends as memory does.
async fn deactivate<A: OrderApi>(
    api: &Arc<A>,
    state: &Arc<RwLock<AppState>>,
    alerter: &Arc<Alerter>,
    config_id: String,
    order_id: Option<String>,
    reason: DeactivateReason,
) {
    let leg = LegAlert::find(&state.read().await.configs, &config_id, &config_id);
    let label = leg.label.clone();

    // Mark Cancelling now, so later book events hold instead of alerting again.
    // Claim the decided order if the leg still holds it; otherwise settle what
    // it holds now: an in-flight placement is called off (it sends nothing,
    // or, if already past its last check before sending, its order is
    // cancelled when it lands), one that landed meanwhile is cancelled —
    // never left untracked.
    let (stands, target, newly_told) = {
        let mut s = state.write().await;
        if superseded(&s, &config_id, &reason) {
            // Finish only a cancel already claimed for the decided order (an
            // auto-pause claims it at decision time): whatever else the leg
            // holds now belongs to the resumed or extended leg.
            let claimed = order_id.filter(|oid| {
                matches!(s.order_status.get(&config_id), Some(OrderStatus::Cancelling { order_id: o, .. }) if o == oid)
            });
            (false, claimed, false)
        } else {
            let target = match &order_id {
                Some(oid) if placer::begin_cancel(&mut s, &config_id, oid) => Some(oid.clone()),
                _ => placer::settle_unplaced(&mut s, &config_id),
            };
            // Marked under the claim's lock, so two passes can't both tell it.
            // A leg removed meanwhile needs no Expired: the owner removed it.
            let newly_told = matches!(reason, DeactivateReason::Expired)
                && s.configs.iter_mut().find(|c| c.id == config_id).is_some_and(first_telling);
            s.expiry_marks_unsaved |= newly_told;
            (true, target, newly_told)
        }
    };
    // Whether an order was taken down: not when a placement was called off
    // before its answer, nor when the order was already gone.
    let detail = if target.is_some() { ORDER_CANCELLED } else { NO_ORDER };
    if let Some(oid) = target {
        let (api, state, alerter) = (Arc::clone(api), Arc::clone(state), Arc::clone(alerter));
        let config_id = config_id.clone();
        tokio::spawn(async move { placer::cancel_deactivated(&*api, &state, &alerter, &config_id, &oid).await });
    }
    // Save the auto-pause so the bot doesn't re-place after a restart while
    // the market is swinging.
    let saved = match reason {
        DeactivateReason::Volatility if stands => placer::auto_pause(state, &config_id).await,
        DeactivateReason::Volatility | DeactivateReason::Paused | DeactivateReason::Expired => None,
    };
    // A Resume can take the lock between the claim and the save: the leg is
    // running again and is told nothing, as when resumed before the claim. A
    // leg removed meanwhile is not superseded, so its auto-pause is still told.
    let stands = match reason {
        DeactivateReason::Volatility if stands => !superseded(&*state.read().await, &config_id, &reason),
        DeactivateReason::Volatility | DeactivateReason::Paused | DeactivateReason::Expired => stands,
    };
    match reason {
        _ if !stands => info!("{reason:?} of '{label}' not carried out: the leg was resumed or extended since"),
        DeactivateReason::Volatility => {
            if let Some((_, Err(e))) = saved {
                error!("Failed to save markets after volatility pause of '{label}': {e}");
                let detail = "It is paused now but would resume after a restart.";
                let message = format!("Auto-pause of '{label}' could not be saved: {e}\n{detail}");
                leg.clone().emit(
                    alerter,
                    AlertLevel::Error,
                    AlertKind::Paused,
                    "Auto-pause could not be saved",
                    format!("{e}\n{detail}"),
                    message,
                );
            }
            leg.headed(
                alerter,
                AlertLevel::Warn,
                AlertKind::Paused,
                "Auto-paused: price moved",
                "Best bid moved past your auto-pause limit. Resume it from Farms to restart from the current price.",
            );
        }
        DeactivateReason::Paused => {
            leg.headed(
                alerter,
                AlertLevel::Info,
                AlertKind::Paused,
                "Paused",
                "Order cancelled. Resume it from Farms.",
            );
        }
        DeactivateReason::Expired if !newly_told => info!("Expiry of '{label}' already told, or the leg removed"),
        DeactivateReason::Expired => tell_expired(leg, alerter, detail),
    }
}

const ORDER_CANCELLED: &str = "Order cancelled — edit the leg to extend it";
const NO_ORDER: &str = "No order was resting — edit the leg to extend it";

/// Tell the expiry of each leg past it with nothing to cancel: waiting
/// (Idle) and not paused. A leg with an order is told by [`deactivate`] as
/// its order is taken down; a paused leg is told once resumed, if still
/// expired. Each expiry is told once ([`first_telling`]): marked and told
/// under one lock. Then every mark made since the last save, here or by
/// [`deactivate`], is saved: one markets.json write per pass at most, after
/// the pass's cancels went out. A failed save is only logged and not
/// retried (the next save of markets.json, for any change, writes the
/// marks too); a leg whose mark never reached the disk, like one told just
/// before a crash, is told again after a restart.
pub async fn tell_waiting_expiries(state: &Arc<RwLock<AppState>>, alerter: &Alerter) {
    let mut guard = Arc::clone(state).write_owned().await;
    let now = chrono::Utc::now();
    let s = &mut *guard;
    for c in &mut s.configs {
        let waiting = s.order_status.get(&c.id).is_none_or(|st| *st == OrderStatus::Idle);
        if waiting && !c.paused && c.expires_at <= now && first_telling(c) {
            tell_expired(LegAlert::from(&*c), alerter, NO_ORDER);
            s.expiry_marks_unsaved = true;
        }
    }
    if !std::mem::take(&mut s.expiry_marks_unsaved) {
        return;
    }
    if let Err(e) = placer::save_held(guard).await {
        error!("Failed to save markets after telling expiries: {e}");
    }
}

/// Save the expiry marks not on disk yet (`AppState::expiry_marks_unsaved`):
/// at shutdown, as the quote loop's next pass won't come. One write at most,
/// under the caller's lock; a failure is only logged (the next start then
/// tells those expiries again).
pub fn save_expiry_marks(s: &mut AppState) {
    if !std::mem::take(&mut s.expiry_marks_unsaved) {
        return;
    }
    if let Err(e) = (s.markets_writer)(&s.markets_file, &s.configs) {
        error!("Failed to save markets with the expiries told at shutdown: {e}");
    }
}

/// Mark `c`'s expiry told (`MarketConfig::expiry_told`). Returns whether it
/// was untold until now, i.e. whether to tell it.
fn first_telling(c: &mut MarketConfig) -> bool {
    let fresh = c.expiry_told != Some(c.expires_at);
    c.expiry_told = Some(c.expires_at);
    fresh
}

fn tell_expired(leg: LegAlert, alerter: &Alerter, detail: &str) {
    leg.headed(alerter, AlertLevel::Info, AlertKind::Expired, "Expired", detail);
}

/// The leg has moved past a deactivation decided for it: resumed since an
/// auto-pause (the decision step paused it, and only a Resume unpauses it) or
/// extended since an expiry. A pause, or a leg removed since, is carried out
/// as decided.
fn superseded(s: &AppState, config_id: &str, reason: &DeactivateReason) -> bool {
    s.configs.iter().find(|c| c.id == config_id).is_some_and(|c| match reason {
        DeactivateReason::Volatility => !c.paused,
        DeactivateReason::Expired => c.expires_at > chrono::Utc::now(),
        DeactivateReason::Paused => false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::quoter::CancelReason;
    use crate::engine::test_support::*;
    use crate::types::MarketConfig;
    use crate::types::OrderStatus;
    use rust_decimal_macros::dec;
    use std::time::Duration;

    fn d(id: &str, action: QuoteAction) -> Decision {
        Decision { config_id: id.into(), action, token_id: TOKEN.into(), tick_size: dec!(0.01) }
    }
    fn live(o: &str, p: rust_decimal::Decimal) -> OrderStatus {
        OrderStatus::Live { order_id: o.into(), price: p }
    }
    /// Let the spawned placement/cancel tasks finish.
    async fn settle() {
        tokio::time::sleep(Duration::from_millis(60)).await;
    }
    /// Wait until a placement's tick read reaches the fake's tick gate. Fails
    /// the test, rather than hanging it, if none does (say, a refused claim).
    async fn tick_read_started(api: &Fake) {
        let started = tokio::time::timeout(Duration::from_secs(5), api.tick_entered.notified()).await;
        assert!(started.is_ok(), "no tick read reached the gate within 5 s: the placement never started");
    }
    async fn run(e: &Env, api: &Arc<Fake>, nudge: &Arc<Notify>, decisions: Vec<Decision>) {
        execute(decisions, api, &e.state, &e.alerter, nudge).await;
        settle().await;
    }
    fn setup(legs: Vec<MarketConfig>) -> (Env, Arc<Fake>, Arc<Notify>) {
        (env(legs), Fake::new(dec!(0.01), dec!(0.01)), Arc::new(Notify::new()))
    }

    #[tokio::test]
    async fn place_claims_an_idle_leg_and_sizes_at_claim_time() {
        let (e, api, n) = setup(vec![leg("a", dec!(0.01))]);
        e.state.write().await.books.insert(TOKEN.into(), book_at(dec!(0.23), dec!(600)));
        e.state.write().await.configs[0].order_size = dec!(30); // edited after the decision
        run(&e, &api, &n, vec![d("a", QuoteAction::Place { price: dec!(0.20) })]).await;
        assert_eq!(*api.placed.lock().unwrap(), vec![dec!(0.20)]);
        assert_eq!(*api.placed_shares.lock().unwrap(), vec![dec!(150)], "$30 / 20¢, read when claimed");
        assert!(matches!(e.state.read().await.order_status.get("a"), Some(OrderStatus::Live { .. })));
        assert!(alerts(&e).contains("Order placed · leg a"));

        // A second Place for a leg that is no longer Idle does nothing.
        run(&e, &api, &n, vec![d("a", QuoteAction::Place { price: dec!(0.21) })]).await;
        assert_eq!(api.placed.lock().unwrap().len(), 1);
    }

    /// Each placement the runner starts is counted while its call is out (for
    /// shutdown) and released when the call ends, whatever the outcome.
    #[tokio::test]
    async fn placement_calls_are_counted_until_they_end_whatever_the_outcome() {
        let (e, api, n) = setup(vec![leg("a", dec!(0.01)), leg("b", dec!(0.01)), leg("c", dec!(0.01))]);
        e.state.write().await.books.insert(TOKEN.into(), book_at(dec!(0.23), dec!(600)));
        let answer = Arc::new(Notify::new());
        *api.place_gate.lock().unwrap() = Some(Arc::clone(&answer));
        api.script(Ok(()));
        api.script(Err("invalid order size"));
        api.script(Err("Internal: error sending request"));
        let place = |id: &str| d(id, QuoteAction::Place { price: dec!(0.20) });
        run(&e, &api, &n, vec![place("a"), place("b"), place("c")]).await;
        assert_eq!(e.state.read().await.placements_in_flight.load(std::sync::atomic::Ordering::SeqCst), 3);
        answer.notify_waiters(); // Polymarket answers all three
        settle().await;
        let s = e.state.read().await;
        assert!(matches!(s.order_status.get("a"), Some(OrderStatus::Live { .. })), "placed");
        assert_eq!(s.place_failures.get("b"), Some(&1), "rejected");
        assert_eq!(s.place_outage.get("c"), Some(&1), "outage");
        assert_eq!(s.placements_in_flight.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    /// An order that lands nudges the engine; on a book that hasn't moved, the
    /// pass that follows holds it: nothing else is placed, cancelled or nudged.
    #[tokio::test]
    async fn an_order_that_lands_on_an_unchanged_book_is_held() {
        let mut a = leg("a", dec!(0.01));
        (a.distance, a.min_depth_between) = (dec!(0.02), dec!(400));
        let (e, api, n) = setup(vec![a]);
        e.state.write().await.books.insert(TOKEN.into(), book_at(dec!(0.30), dec!(500)));
        let decide = |s: &mut AppState| crate::engine::pairing::decide(s, |_| true, tokio::time::Instant::now());
        let first = decide(&mut *e.state.write().await);
        assert_eq!(first[0].action, QuoteAction::Place { price: dec!(0.28) });
        run(&e, &api, &n, first).await;
        assert_eq!(e.state.read().await.order_status.get("a"), Some(&live("0xorder", dec!(0.28))));
        assert!(tokio::time::timeout(Duration::from_millis(50), n.notified()).await.is_ok(), "nudged on landing");

        let next = decide(&mut *e.state.write().await);
        assert_eq!(next[0].action, QuoteAction::Hold);
        run(&e, &api, &n, next).await;
        assert_eq!(*api.placed.lock().unwrap(), vec![dec!(0.28)]);
        assert!(api.cancelled.lock().unwrap().is_empty());
        assert!(tokio::time::timeout(Duration::from_millis(30), n.notified()).await.is_err(), "no further nudge");
    }

    /// Unchanged: a placement that doesn't land Live nudges nothing (refused,
    /// an outage, not enough balance), nor does one that lands after its leg
    /// was let go of (paused meanwhile): it is cancelled as an orphan.
    #[tokio::test]
    async fn placements_that_do_not_land_live_do_not_nudge_the_engine() {
        for refusal in ["invalid order size", "Internal: error sending request", "not enough balance"] {
            let (e, api, n) = setup(vec![leg("a", dec!(0.01))]);
            e.state.write().await.books.insert(TOKEN.into(), book_at(dec!(0.23), dec!(600)));
            api.script(Err(refusal));
            run(&e, &api, &n, vec![d("a", QuoteAction::Place { price: dec!(0.20) })]).await;
            assert_eq!(e.state.read().await.order_status.get("a"), Some(&OrderStatus::Idle), "{refusal}");
            assert!(tokio::time::timeout(Duration::from_millis(30), n.notified()).await.is_err(), "{refusal}");
        }

        let (e, api, n) = setup(vec![leg("a", dec!(0.01))]);
        e.state.write().await.books.insert(TOKEN.into(), book_at(dec!(0.23), dec!(600)));
        let reply = Arc::new(Notify::new());
        *api.place_gate.lock().unwrap() = Some(Arc::clone(&reply));
        run(&e, &api, &n, vec![d("a", QuoteAction::Place { price: dec!(0.20) })]).await;
        e.state.write().await.configs[0].paused = true;
        let off = QuoteAction::Deactivate { order_id: None, reason: DeactivateReason::Paused };
        run(&e, &api, &n, vec![d("a", off)]).await; // frees the placing leg
        reply.notify_one(); // the order lands for an attempt that no longer owns the leg
        settle().await;
        assert_eq!(*api.cancelled.lock().unwrap(), vec!["0xorder".to_string()], "the orphan is cancelled");
        assert_eq!(e.state.read().await.order_status.get("a"), Some(&OrderStatus::Idle));
        assert!(tokio::time::timeout(Duration::from_millis(30), n.notified()).await.is_err(), "orphan");
    }

    #[tokio::test]
    async fn cancel_frees_the_leg_and_a_stale_cancel_touches_nothing() {
        let (e, api, n) = setup(vec![leg("a", dec!(0.01))]);
        e.state.write().await.order_status.insert("a".into(), live("o1", dec!(0.2)));
        let cancel = |o: &str| QuoteAction::Cancel { order_id: o.into(), reason: CancelReason::DepthDropped };
        run(&e, &api, &n, vec![d("a", cancel("o1"))]).await;
        assert_eq!(e.state.read().await.order_status.get("a"), Some(&OrderStatus::Idle));
        assert!(alerts(&e).contains("Order cancelled · leg a"));

        // The leg now holds a newer order: a decision about the old one is dropped.
        e.state.write().await.order_status.insert("a".into(), live("o2", dec!(0.2)));
        run(&e, &api, &n, vec![d("a", cancel("o1"))]).await;
        assert_eq!(e.state.read().await.order_status.get("a"), Some(&live("o2", dec!(0.2))));
        assert_eq!(*api.cancelled.lock().unwrap(), vec!["o1".to_string()], "no call for the stale decision");
    }

    /// A re-peg takes the old order down, then hands the leg back to the normal
    /// placement path (Idle + nudge); that placement is announced as a replace.
    #[tokio::test]
    async fn replace_cancels_then_hands_back_to_normal_placement() {
        let (e, api, n) = setup(vec![leg("a", dec!(0.01))]);
        e.state.write().await.books.insert(TOKEN.into(), book_at(dec!(0.21), dec!(600)));
        e.state.write().await.order_status.insert("a".into(), live("o1", dec!(0.20)));
        run(&e, &api, &n, vec![d("a", QuoteAction::Replace { order_id: "o1".into(), new_price: dec!(0.18) })]).await;
        {
            let s = e.state.read().await;
            assert_eq!(s.order_status.get("a"), Some(&OrderStatus::Idle));
            assert!(s.repegging.contains("a"));
        }
        assert!(api.placed.lock().unwrap().is_empty(), "nothing placed by the replace itself");
        assert!(tokio::time::timeout(Duration::from_millis(50), n.notified()).await.is_ok(), "engine nudged");

        // The engine's next decision places it, through every normal check.
        run(&e, &api, &n, vec![d("a", QuoteAction::Place { price: dec!(0.18) })]).await;
        assert_eq!(*api.placed.lock().unwrap(), vec![dec!(0.18)]);
        assert!(alerts(&e).contains("Order moved · leg a"));
        assert!(!e.state.read().await.repegging.contains("a"));
    }

    #[tokio::test]
    async fn replace_keeps_cancelling_when_the_cancel_is_unconfirmed_or_the_feed_is_down() {
        let (e, api, n) = setup(vec![leg("a", dec!(0.01))]);
        e.state.write().await.order_status.insert("a".into(), live("o1", dec!(0.20)));
        api.verify.lock().unwrap().push_back(Ok(false)); // still on the book
        run(&e, &api, &n, vec![d("a", QuoteAction::Replace { order_id: "o1".into(), new_price: dec!(0.18) })]).await;
        {
            let s = e.state.read().await;
            assert!(
                matches!(s.order_status.get("a"), Some(OrderStatus::Cancelling { order_id, .. }) if order_id == "o1")
            );
            assert!(s.repegging.is_empty());
        }
        assert!(tokio::time::timeout(Duration::from_millis(30), n.notified()).await.is_err(), "no nudge");

        // Heartbeat lost: a working order is not taken down.
        let (e, api, n) = setup(vec![leg("a", dec!(0.01))]);
        {
            let mut s = e.state.write().await;
            s.order_status.insert("a".into(), live("o1", dec!(0.20)));
            s.heartbeat_paused = true;
        }
        run(&e, &api, &n, vec![d("a", QuoteAction::Replace { order_id: "o1".into(), new_price: dec!(0.18) })]).await;
        assert_eq!(e.state.read().await.order_status.get("a"), Some(&live("o1", dec!(0.20))));
        assert!(api.cancelled.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn deactivate_cancels_whatever_the_leg_holds_now() {
        // Paused with a live order: cancelled, freed once confirmed, one alert.
        let (e, api, n) = setup(vec![leg("a", dec!(0.01))]);
        e.state.write().await.order_status.insert("a".into(), live("o1", dec!(0.2)));
        let off = |o: Option<&str>| QuoteAction::Deactivate {
            order_id: o.map(str::to_string),
            reason: DeactivateReason::Paused,
        };
        run(&e, &api, &n, vec![d("a", off(Some("o1")))]).await;
        assert_eq!(e.state.read().await.order_status.get("a"), Some(&OrderStatus::Idle));
        assert_eq!(*api.cancelled.lock().unwrap(), vec!["o1".to_string()]);
        assert_eq!(alerts(&e).matches("Paused · leg a").count(), 1);

        // Decided with no order, but one landed meanwhile: it is cancelled, not dropped.
        e.state.write().await.order_status.insert("a".into(), live("landed", dec!(0.2)));
        run(&e, &api, &n, vec![d("a", off(None))]).await;
        assert!(api.cancelled.lock().unwrap().contains(&"landed".to_string()));
        assert_eq!(e.state.read().await.order_status.get("a"), Some(&OrderStatus::Idle));
    }

    #[tokio::test]
    async fn an_auto_pause_is_saved_and_alerted() {
        let (e, api, n) = setup(vec![leg("a", dec!(0.01))]);
        e.state.write().await.order_status.insert("a".into(), live("o1", dec!(0.2)));
        e.state.write().await.configs[0].paused = true; // as the decision step leaves it, in memory only
        let trip = QuoteAction::Deactivate { order_id: Some("o1".into()), reason: DeactivateReason::Volatility };
        run(&e, &api, &n, vec![d("a", trip)]).await;
        assert!(e.state.read().await.configs[0].paused);
        let saved: Vec<MarketConfig> =
            serde_json::from_str(&std::fs::read_to_string(e.dir.join("markets.json")).unwrap()).unwrap();
        assert!(saved[0].paused, "saved");
        assert!(alerts(&e).contains("Auto-paused: price moved · leg a"));
        assert_eq!(e.state.read().await.order_status.get("a"), Some(&OrderStatus::Idle));
    }

    /// An auto-pause's cancel goes out before markets.json is written: a slow
    /// disk never holds up pulling the order. The save waits (up to 2 s) to
    /// see whether the cancel went out first, and still saves the pause.
    #[tokio::test]
    async fn an_auto_pause_cancels_before_it_saves() {
        let (e, api, n) = setup(vec![leg("a", dec!(0.01))]);
        e.state.write().await.order_status.insert("a".into(), live("o1", dec!(0.2)));
        e.state.write().await.configs[0].paused = true; // as the decision step leaves it, in memory only
        let cancel_first = Arc::new(std::sync::Mutex::new(None));
        let (exchange, seen) = (Arc::clone(&api), Arc::clone(&cancel_first));
        e.state.write().await.markets_writer = Arc::new(move |path, configs| {
            let until = std::time::Instant::now() + Duration::from_secs(2);
            while exchange.cancelled.lock().unwrap().is_empty() && std::time::Instant::now() < until {
                std::thread::sleep(Duration::from_millis(5));
            }
            *seen.lock().unwrap() = Some(!exchange.cancelled.lock().unwrap().is_empty());
            crate::storage::save_markets(path, configs)
        });
        let trip = QuoteAction::Deactivate { order_id: Some("o1".into()), reason: DeactivateReason::Volatility };
        run(&e, &api, &n, vec![d("a", trip)]).await;
        assert_eq!(*cancel_first.lock().unwrap(), Some(true), "the pause was saved before the cancel went out");
        assert!(saved_leg(&e).paused, "saved");
        assert_eq!(*api.cancelled.lock().unwrap(), vec!["o1".to_string()]);
        assert_eq!(e.state.read().await.order_status.get("a"), Some(&OrderStatus::Idle));
        assert_eq!(alerts(&e).matches("Auto-paused: price moved · leg a").count(), 1);
        assert!(!alerts(&e).contains("could not be saved"));
    }

    /// A failed auto-pause save is told, and the leg stays paused in memory
    /// with its order cancelled.
    #[tokio::test]
    async fn an_auto_pause_whose_save_fails_is_told_and_stays_paused() {
        let (e, api, n) = setup(vec![leg("a", dec!(0.01))]);
        e.state.write().await.order_status.insert("a".into(), live("o1", dec!(0.2)));
        e.state.write().await.configs[0].paused = true; // as the decision step leaves it, in memory only
        e.state.write().await.markets_writer = Arc::new(|_, _| Err(eyre::eyre!("disk full")));
        let trip = QuoteAction::Deactivate { order_id: Some("o1".into()), reason: DeactivateReason::Volatility };
        run(&e, &api, &n, vec![d("a", trip)]).await;
        assert!(e.state.read().await.configs[0].paused);
        assert_eq!(*api.cancelled.lock().unwrap(), vec!["o1".to_string()]);
        assert_eq!(e.state.read().await.order_status.get("a"), Some(&OrderStatus::Idle));
        assert!(alerts(&e).contains("Auto-pause of 'leg a' could not be saved: disk full"));
        assert_eq!(alerts(&e).matches("Auto-paused: price moved · leg a").count(), 1);
    }

    /// A Resume that wins the lock between the auto-pause's claim and its
    /// save stands: the claimed order is cancelled once, nothing is saved
    /// over the Resume, and no "Auto-paused: price moved" alert or save warning goes out.
    /// The engine lock is fair, so a Resume queued while the claim waits
    /// takes the lock right after it, ahead of the save.
    #[tokio::test]
    async fn a_resume_between_the_auto_pause_claim_and_its_save_stands() {
        let (e, api, n) = setup(vec![leg("a", dec!(0.01))]);
        e.state.write().await.order_status.insert("a".into(), live("o1", dec!(0.2)));
        e.state.write().await.configs[0].paused = true; // as the decision step leaves it, in memory only
        let held = e.state.read().await; // holds up the claim
        let trip = QuoteAction::Deactivate { order_id: Some("o1".into()), reason: DeactivateReason::Volatility };
        let runner = {
            let (api, state, alerter, n) =
                (Arc::clone(&api), Arc::clone(&e.state), Arc::clone(&e.alerter), Arc::clone(&n));
            tokio::spawn(async move { execute(vec![d("a", trip)], &api, &state, &alerter, &n).await })
        };
        settle().await; // the claim now waits for the lock
        let resumed = {
            let state = Arc::clone(&e.state);
            tokio::spawn(async move {
                let mut s = state.write().await;
                s.configs[0].paused = false;
                crate::storage::save_markets(&s.markets_file, &s.configs).unwrap();
            })
        };
        settle().await; // the Resume now waits behind the claim
        drop(held);
        runner.await.unwrap();
        resumed.await.unwrap();
        settle().await;
        assert_eq!(*api.cancelled.lock().unwrap(), vec!["o1".to_string()], "the order the trip claimed");
        assert_eq!(e.state.read().await.order_status.get("a"), Some(&OrderStatus::Idle));
        assert!(!e.state.read().await.configs[0].paused && !saved_leg(&e).paused, "the Resume was undone");
        assert!(!alerts(&e).contains("Auto-paused: price moved · leg a"), "the leg is running");
        assert!(!alerts(&e).contains("could not be saved"));
    }

    fn decide_now(s: &mut AppState) -> Vec<Decision> {
        crate::engine::pairing::decide(s, |_| true, tokio::time::Instant::now())
    }
    /// Leg a as `markets.json` holds it now.
    fn saved_leg(e: &Env) -> MarketConfig {
        let saved: Vec<MarketConfig> =
            serde_json::from_str(&std::fs::read_to_string(e.dir.join("markets.json")).unwrap()).unwrap();
        saved[0].clone()
    }
    /// Leg a, auto-pausing 5¢ from a 30¢ benchmark, on a 36¢ best bid with
    /// $600 ahead: past its limit. From a fresh start there it quotes at 34¢.
    async fn tripped() -> (Env, Arc<Fake>, Arc<Notify>) {
        let mut a = leg("a", dec!(0.01));
        (a.distance, a.min_depth_between) = (dec!(0.02), dec!(400));
        (a.benchmark_bid, a.max_volatility) = (Some(dec!(0.30)), Some(dec!(0.05)));
        let (e, api, n) = setup(vec![a]);
        e.state.write().await.books.insert(TOKEN.into(), book_at(dec!(0.36), dec!(600)));
        (e, api, n)
    }
    /// The dashboard's Resume of leg a (`web::markets`): unpaused, its limit
    /// restarted from today's best bid, saved.
    async fn resume(e: &Env, bid: rust_decimal::Decimal) {
        let mut s = e.state.write().await;
        (s.configs[0].paused, s.configs[0].benchmark_bid) = (false, Some(bid));
        crate::storage::save_markets(&s.markets_file, &s.configs).unwrap();
    }
    /// Leg a past its expiry with a live order at 28¢ (best bid 30¢, $500 ahead).
    async fn expired() -> (Env, Arc<Fake>, Arc<Notify>) {
        let mut a = leg("a", dec!(0.01));
        (a.distance, a.min_depth_between) = (dec!(0.02), dec!(400));
        a.expires_at = chrono::Utc::now() - chrono::Duration::seconds(1);
        let (e, api, n) = setup(vec![a]);
        {
            let mut s = e.state.write().await;
            s.books.insert(TOKEN.into(), book_at(dec!(0.30), dec!(500)));
            s.order_status.insert("a".into(), live("o1", dec!(0.28)));
        }
        (e, api, n)
    }
    fn a_day_from_now() -> chrono::DateTime<chrono::Utc> {
        chrono::Utc::now() + chrono::Duration::days(1)
    }

    /// An auto-pause is decided (the leg paused and its order claimed under
    /// the decision lock), then the owner resumes the leg from today's bid
    /// before the runner carries the decision out. The Resume stands, in
    /// memory and on disk, and the leg quotes again from it; the order the
    /// trip claimed is still cancelled. Before, the runner paused the leg
    /// again and saved that.
    #[tokio::test]
    async fn an_auto_pause_carried_out_after_a_resume_leaves_the_resume_standing() {
        let (e, api, n) = tripped().await;
        e.state.write().await.order_status.insert("a".into(), live("o1", dec!(0.28)));
        let decided = decide_now(&mut *e.state.write().await);
        let trip = QuoteAction::Deactivate { order_id: Some("o1".into()), reason: DeactivateReason::Volatility };
        assert_eq!(decided[0].action, trip);
        resume(&e, dec!(0.36)).await;
        run(&e, &api, &n, decided).await;
        assert!(!e.state.read().await.configs[0].paused, "the Resume was undone");
        let on_disk = saved_leg(&e);
        assert_eq!((on_disk.paused, on_disk.benchmark_bid), (false, Some(dec!(0.36))), "undone on disk");
        assert_eq!(*api.cancelled.lock().unwrap(), vec!["o1".to_string()], "the order the trip claimed");
        assert_eq!(e.state.read().await.order_status.get("a"), Some(&OrderStatus::Idle));
        assert!(!alerts(&e).contains("Auto-paused: price moved · leg a"), "the leg is running");
        assert_eq!(decide_now(&mut *e.state.write().await)[0].action, QuoteAction::Place { price: dec!(0.34) });
    }

    /// The same race with no order up at the trip: resumed, the leg places a
    /// new order before the runner carries out the trip. That order is the
    /// resumed leg's: it stays up, and the leg stays resumed.
    #[tokio::test]
    async fn an_auto_pause_carried_out_after_a_resume_spares_the_order_placed_since() {
        let (e, api, n) = tripped().await;
        let decided = decide_now(&mut *e.state.write().await);
        assert_eq!(decided[0].action, QuoteAction::Deactivate { order_id: None, reason: DeactivateReason::Volatility });
        resume(&e, dec!(0.36)).await;
        let fresh = decide_now(&mut *e.state.write().await);
        run(&e, &api, &n, fresh).await;
        assert_eq!(e.state.read().await.order_status.get("a"), Some(&live("0xorder", dec!(0.34))));
        run(&e, &api, &n, decided).await;
        assert!(api.cancelled.lock().unwrap().is_empty(), "the order placed after the Resume was pulled");
        assert_eq!(e.state.read().await.order_status.get("a"), Some(&live("0xorder", dec!(0.34))));
        assert!(!e.state.read().await.configs[0].paused && !saved_leg(&e).paused, "the Resume was undone");
    }

    /// An expiry is decided, then an Edit extends the leg before the runner
    /// carries it out. The leg is no longer expired: it keeps its order, and
    /// no "Expired" alert goes out.
    #[tokio::test]
    async fn an_expiry_carried_out_after_an_extension_leaves_the_leg_quoting() {
        let (e, api, n) = expired().await;
        let decided = decide_now(&mut *e.state.write().await);
        let expiry = QuoteAction::Deactivate { order_id: Some("o1".into()), reason: DeactivateReason::Expired };
        assert_eq!(decided[0].action, expiry);
        e.state.write().await.configs[0].expires_at = a_day_from_now();
        run(&e, &api, &n, decided).await;
        assert!(api.cancelled.lock().unwrap().is_empty(), "the extended leg's order was cancelled");
        assert_eq!(e.state.read().await.order_status.get("a"), Some(&live("o1", dec!(0.28))));
        assert!(!alerts(&e).contains("Expired · leg a"));
    }

    /// The same race where the Edit also changes the size: the Edit takes the
    /// old order down itself (`web::markets`) and the leg places a new one
    /// before the runner carries out the expiry. That new order stays up.
    #[tokio::test]
    async fn an_expiry_carried_out_after_an_extension_spares_the_order_placed_since() {
        let (e, api, n) = expired().await;
        let decided = decide_now(&mut *e.state.write().await);
        assert!(matches!(decided[0].action, QuoteAction::Deactivate { reason: DeactivateReason::Expired, .. }));
        {
            let mut s = e.state.write().await;
            (s.configs[0].expires_at, s.configs[0].order_size) = (a_day_from_now(), dec!(100));
            assert_eq!(placer::settle_unplaced(&mut s, "a").as_deref(), Some("o1"));
            assert!(placer::free_if_cancelling(&mut s, "a", "o1"), "the Edit's cancel confirmed");
        }
        let fresh = decide_now(&mut *e.state.write().await);
        run(&e, &api, &n, fresh).await;
        assert_eq!(e.state.read().await.order_status.get("a"), Some(&live("0xorder", dec!(0.28))));
        run(&e, &api, &n, decided).await;
        assert!(api.cancelled.lock().unwrap().is_empty(), "the order placed after the extension was pulled");
        assert_eq!(e.state.read().await.order_status.get("a"), Some(&live("0xorder", dec!(0.28))));
    }

    /// Unchanged: an auto-pause nobody resumed is saved, alerted once and
    /// cancels its order, through the real decision step.
    #[tokio::test]
    async fn an_auto_pause_nobody_resumed_still_saves_alerts_and_cancels() {
        let (e, api, n) = tripped().await;
        e.state.write().await.order_status.insert("a".into(), live("o1", dec!(0.28)));
        let fresh = decide_now(&mut *e.state.write().await);
        run(&e, &api, &n, fresh).await;
        assert!(e.state.read().await.configs[0].paused);
        let on_disk = saved_leg(&e);
        assert_eq!((on_disk.paused, on_disk.benchmark_bid), (true, Some(dec!(0.30))), "saved");
        assert_eq!(*api.cancelled.lock().unwrap(), vec!["o1".to_string()]);
        assert_eq!(e.state.read().await.order_status.get("a"), Some(&OrderStatus::Idle));
        assert_eq!(alerts(&e).matches("Auto-paused: price moved · leg a").count(), 1);
    }

    /// Unchanged: an expiry nobody extended cancels the leg's order, alerted
    /// once, and the order of a placement that landed after the decision
    /// (none was up when it was made) is cancelled too, never left untracked.
    #[tokio::test]
    async fn an_expiry_nobody_extended_still_cancels_what_the_leg_holds() {
        let (e, api, n) = expired().await;
        let fresh = decide_now(&mut *e.state.write().await);
        run(&e, &api, &n, fresh).await;
        assert_eq!(*api.cancelled.lock().unwrap(), vec!["o1".to_string()]);
        assert_eq!(e.state.read().await.order_status.get("a"), Some(&OrderStatus::Idle));
        assert_eq!(alerts(&e).matches("Expired · leg a").count(), 1);

        e.state.write().await.order_status.insert("a".into(), OrderStatus::Placing { price: dec!(0.28) });
        let decided = decide_now(&mut *e.state.write().await);
        assert_eq!(decided[0].action, QuoteAction::Deactivate { order_id: None, reason: DeactivateReason::Expired });
        e.state.write().await.order_status.insert("a".into(), live("landed", dec!(0.28)));
        run(&e, &api, &n, decided).await;
        assert_eq!(*api.cancelled.lock().unwrap(), vec!["o1".to_string(), "landed".to_string()]);
        assert_eq!(e.state.read().await.order_status.get("a"), Some(&OrderStatus::Idle));
    }

    /// a's BUY at 28¢ is out, its reply slow, when its expiry passes; the
    /// engine takes the expiry in (one alert), and an Edit then extends the
    /// leg. No second BUY may go out before Polymarket answers the first,
    /// and that one, once it lands, is cancelled.
    #[tokio::test]
    async fn an_expiry_and_extension_while_a_post_is_out_send_no_second_buy() {
        async fn quote_pass(e: &Env, api: &Arc<Fake>, n: &Arc<Notify>) {
            let decided = decide_now(&mut *e.state.write().await);
            run(e, api, n, decided).await;
        }
        let mut a = leg("a", dec!(0.01));
        (a.distance, a.min_depth_between) = (dec!(0.02), dec!(400));
        let (e, api, n) = setup(vec![a]);
        *api.keeps_book.lock().unwrap() = true;
        e.state.write().await.books.insert(TOKEN.into(), book_at(dec!(0.30), dec!(500)));
        let reply = Arc::new(Notify::new());
        *api.place_gate.lock().unwrap() = Some(Arc::clone(&reply));
        quote_pass(&e, &api, &n).await;
        assert_eq!(*api.placed.lock().unwrap(), vec![dec!(0.28)], "taken by Polymarket, the reply held");
        *api.place_gate.lock().unwrap() = None;
        e.state.write().await.configs[0].expires_at = chrono::Utc::now() - chrono::Duration::seconds(1);
        for _ in 0..2 {
            quote_pass(&e, &api, &n).await;
        }
        assert_eq!(alerts(&e).matches("Expired · leg a").count(), 1);
        e.state.write().await.configs[0].expires_at = a_day_from_now();
        quote_pass(&e, &api, &n).await;
        assert_eq!(*api.placed.lock().unwrap(), vec![dec!(0.28)], "a second BUY went out beside the first");
        reply.notify_one();
        settle().await;
        assert_eq!(*api.cancelled.lock().unwrap(), vec!["0xorder-1".to_string()], "cancelled once it landed");
        assert_eq!(e.state.read().await.order_status.get("a"), Some(&OrderStatus::Idle));
    }

    /// End to end through the real decision step: a re-peg's new order goes
    /// through the depth check like any placement. Before, the replace placed at
    /// the new price straight after the cancel, even if the depth ahead had gone.
    #[tokio::test]
    async fn a_re_peg_only_re_places_when_depth_ahead_still_holds() {
        use crate::engine::orderbook::TokenBook;
        let mut a = leg("a", dec!(0.01));
        a.distance = dec!(0.02);
        a.min_depth_between = dec!(400);
        let (e, api, n) = setup(vec![a]);
        let book = |others_usd: rust_decimal::Decimal| {
            let mut b = TokenBook { best_bid: Some(dec!(0.30)), best_ask: Some(dec!(0.31)), ..Default::default() };
            b.bids.insert(dec!(0.30), others_usd / dec!(0.30));
            b
        };
        {
            let mut s = e.state.write().await;
            s.books.insert(TOKEN.into(), book(dec!(500)));
            s.order_status.insert("a".into(), live("o1", dec!(0.25))); // 5¢ below: too far, re-peg to 28¢
        }
        let decide = |s: &mut AppState| crate::engine::pairing::decide(s, |_| true, tokio::time::Instant::now());
        let first = decide(&mut *e.state.write().await);
        assert!(matches!(first[0].action, QuoteAction::Replace { new_price, .. } if new_price == dec!(0.28)));
        run(&e, &api, &n, first).await;
        assert_eq!(e.state.read().await.order_status.get("a"), Some(&OrderStatus::Idle));

        // The book thins out before the engine re-places: only $100 ahead now.
        e.state.write().await.books.insert(TOKEN.into(), book(dec!(100)));
        let second = decide(&mut *e.state.write().await);
        assert_eq!(second[0].action, QuoteAction::Hold, "waits for depth instead of placing unprotected");
        run(&e, &api, &n, second).await;
        assert!(api.placed.lock().unwrap().is_empty());

        // Depth comes back: it re-places, announced as a replace.
        e.state.write().await.books.insert(TOKEN.into(), book(dec!(500)));
        let third = decide(&mut *e.state.write().await);
        run(&e, &api, &n, third).await;
        assert_eq!(*api.placed.lock().unwrap(), vec![dec!(0.28)]);
        assert!(alerts(&e).contains("Order moved · leg a"));
    }

    /// The leg's order fills, and the book moves before the 30 s order check
    /// sees it: the re-peg's cancel is answered "order already matched". The
    /// leg must not buy again: it is freed and paused (saved) with an "Order
    /// filled" alert, and the engine places nothing for it.
    #[tokio::test]
    async fn a_re_peg_that_finds_its_order_filled_pauses_the_leg_and_buys_nothing() {
        let mut a = leg("a", dec!(0.01));
        (a.distance, a.min_depth_between) = (dec!(0.02), dec!(400));
        let (e, api, n) = setup(vec![a]);
        {
            let mut s = e.state.write().await;
            s.books.insert(TOKEN.into(), book_at(dec!(0.30), dec!(500)));
            s.order_status.insert("a".into(), live("o1", dec!(0.25))); // 5¢ below: re-peg to 28¢
        }
        api.fill("o1");
        let decide = |s: &mut AppState| crate::engine::pairing::decide(s, |_| true, tokio::time::Instant::now());
        let repeg = decide(&mut *e.state.write().await);
        assert!(matches!(repeg[0].action, QuoteAction::Replace { new_price, .. } if new_price == dec!(0.28)));
        run(&e, &api, &n, repeg).await;
        let next = decide(&mut *e.state.write().await);
        run(&e, &api, &n, next).await;
        assert_paused_for_fill(&e, "a", OrderStatus::Idle, None).await;
        assert!(api.placed.lock().unwrap().is_empty(), "no new BUY after the fill");
    }

    /// The leg's order fills, and the depth ahead goes with it: the pull's
    /// cancel is answered "order already matched". The leg is paused (saved)
    /// with an "Order filled" alert at its price, is not told its order was
    /// cancelled, and is not nudged to quote again.
    #[tokio::test]
    async fn a_pull_that_finds_its_order_filled_pauses_the_leg() {
        let (e, api, n) = setup(vec![leg("a", dec!(0.01))]);
        e.state.write().await.books.insert(TOKEN.into(), book_at(dec!(0.23), dec!(600)));
        run(&e, &api, &n, vec![d("a", QuoteAction::Place { price: dec!(0.20) })]).await;
        assert!(tokio::time::timeout(Duration::from_millis(50), n.notified()).await.is_ok(), "nudged on landing");
        api.fill("0xorder");
        let pull = QuoteAction::Cancel { order_id: "0xorder".into(), reason: CancelReason::DepthDropped };
        run(&e, &api, &n, vec![d("a", pull)]).await;
        assert_paused_for_fill(&e, "a", OrderStatus::Idle, Some("20")).await;
        assert!(!alerts(&e).contains("Order cancelled"), "{}", alerts(&e));
        assert!(tokio::time::timeout(Duration::from_millis(30), n.notified()).await.is_err(), "nudged after a fill");
    }

    /// The leg expires with its order up, and the order has filled: the
    /// expiry's cancel is answered "order already matched". The leg is paused
    /// (saved) with an "Order filled" alert, so extending it doesn't quote it
    /// again before the owner resumes it.
    #[tokio::test]
    async fn an_expiry_that_finds_its_order_filled_pauses_the_leg() {
        let (e, api, n) = expired().await;
        api.fill("o1");
        let decided = decide_now(&mut *e.state.write().await);
        run(&e, &api, &n, decided).await;
        assert_paused_for_fill(&e, "a", OrderStatus::Idle, None).await;
        e.state.write().await.configs[0].expires_at = a_day_from_now();
        assert_eq!(decide_now(&mut *e.state.write().await)[0].action, QuoteAction::Hold, "extended, not resumed");
    }

    /// a's BUY at 28¢ is out, its reply slow, when an Edit calls it off. It
    /// lands having filled at once, so its cancel is answered "order already
    /// matched". The leg is paused (saved) with an "Order filled" alert at
    /// 28¢: it doesn't buy again with its new settings.
    #[tokio::test]
    async fn an_order_called_off_that_filled_as_it_landed_pauses_the_leg() {
        let mut a = leg("a", dec!(0.01));
        (a.distance, a.min_depth_between) = (dec!(0.02), dec!(400));
        let (e, api, n) = setup(vec![a]);
        *api.keeps_book.lock().unwrap() = true;
        e.state.write().await.books.insert(TOKEN.into(), book_at(dec!(0.30), dec!(500)));
        let reply = Arc::new(Notify::new());
        *api.place_gate.lock().unwrap() = Some(Arc::clone(&reply));
        let decided = decide_now(&mut *e.state.write().await);
        run(&e, &api, &n, decided).await;
        assert_eq!(*api.placed.lock().unwrap(), vec![dec!(0.28)], "taken by Polymarket, the reply held");
        assert_eq!(placer::settle_unplaced(&mut *e.state.write().await, "a"), None, "called off, as an Edit does");
        api.fill("0xorder-1");
        reply.notify_one();
        settle().await;
        assert_paused_for_fill(&e, "a", OrderStatus::Idle, Some("28")).await;
    }

    /// The order check and a re-peg both learn of the same fill: the check's
    /// lookup is out when the re-peg's cancel is answered "order already
    /// matched". One "Order filled" alert, and a Resume made in between
    /// stands: the lookup's late answer pauses nothing again.
    #[tokio::test]
    async fn a_fill_seen_by_a_re_peg_and_the_order_check_is_reported_once() {
        let mut a = leg("a", dec!(0.01));
        (a.distance, a.min_depth_between) = (dec!(0.02), dec!(400));
        let (e, api, n) = setup(vec![a]);
        {
            let mut s = e.state.write().await;
            s.books.insert(TOKEN.into(), book_at(dec!(0.30), dec!(500)));
            s.order_status.insert("a".into(), live("o1", dec!(0.25))); // 5¢ below: re-peg to 28¢
        }
        api.fill("o1");
        let reply = Arc::new(Notify::new());
        *api.lookup_gate.lock().unwrap() = Some(Arc::clone(&reply));
        let check = tokio::spawn({
            let (api, state, alerter) = (Arc::clone(&api), Arc::clone(&e.state), Arc::clone(&e.alerter));
            async move { placer::reconcile(&*api, &state, &alerter, TOKEN).await }
        });
        settle().await;
        assert_eq!(*api.looked_up.lock().unwrap(), vec!["o1".to_string()], "the check's lookup is out");
        let repeg = decide_now(&mut *e.state.write().await);
        run(&e, &api, &n, repeg).await;
        e.state.write().await.configs[0].paused = false; // Resume, as the dashboard's does
        reply.notify_one();
        check.await.unwrap();
        assert_eq!(alerts(&e).matches("Order filled · leg a").count(), 1, "{}", alerts(&e));
        let s = e.state.read().await;
        assert_eq!((s.order_status.get("a"), s.configs[0].paused), (Some(&OrderStatus::Idle), false), "resumed");
    }

    /// Unchanged: a cancel confirmed plainly ("canceled") on a pull, a re-peg
    /// and an expiry frees the leg as before; nothing is paused or saved, and
    /// no fill is reported.
    #[tokio::test]
    async fn plainly_confirmed_cancels_free_the_leg_and_pause_nothing() {
        let (e, api, n) = setup(vec![leg("a", dec!(0.01))]);
        e.state.write().await.order_status.insert("a".into(), live("o1", dec!(0.2)));
        let pull = QuoteAction::Cancel { order_id: "o1".into(), reason: CancelReason::DepthDropped };
        run(&e, &api, &n, vec![d("a", pull)]).await;
        e.state.write().await.order_status.insert("a".into(), live("o2", dec!(0.2)));
        run(&e, &api, &n, vec![d("a", QuoteAction::Replace { order_id: "o2".into(), new_price: dec!(0.18) })]).await;
        {
            let mut s = e.state.write().await;
            s.configs[0].expires_at = chrono::Utc::now() - chrono::Duration::seconds(1);
            s.order_status.insert("a".into(), live("o3", dec!(0.2)));
        }
        let expiry = QuoteAction::Deactivate { order_id: Some("o3".into()), reason: DeactivateReason::Expired };
        run(&e, &api, &n, vec![d("a", expiry)]).await;
        assert_eq!(*api.cancelled.lock().unwrap(), ["o1", "o2", "o3"].map(String::from));
        let s = e.state.read().await;
        assert_eq!((s.order_status.get("a"), s.configs[0].paused), (Some(&OrderStatus::Idle), false));
        drop(s);
        assert!(!saved_leg(&e).paused);
        assert!(!alerts(&e).contains("Order filled"), "{}", alerts(&e));
    }

    /// Two legs on one outcome. Leg a's order is being cancelled, and
    /// Polymarket doesn't confirm it gone yet: it still rests in the book. It is
    /// ours, so it is no protection for leg b. Before, a leg being cancelled
    /// dropped out of our own orders, and b counted a's $500 as other people's
    /// depth ahead and placed with only $100 of others in front.
    #[tokio::test]
    async fn an_order_being_cancelled_is_never_depth_ahead_of_another_leg() {
        use crate::engine::orderbook::TokenBook;
        let mut a = leg("a", dec!(0.01));
        (a.distance, a.min_depth_between, a.order_size) = (dec!(0.01), dec!(50), dec!(500));
        let mut b = leg("b", dec!(0.01));
        (b.distance, b.min_depth_between) = (dec!(0.02), dec!(400));
        let (e, api, n) = setup(vec![a, b]);
        // Best bid 30¢ with $100 of other people's bids.
        let mut book = TokenBook { best_bid: Some(dec!(0.30)), best_ask: Some(dec!(0.31)), ..Default::default() };
        book.bids.insert(dec!(0.30), dec!(100) / dec!(0.30));
        e.state.write().await.books.insert(TOKEN.into(), book);
        let decide = |s: &mut AppState| crate::engine::pairing::decide(s, |_| true, tokio::time::Instant::now());
        let action = |d: &[Decision], id: &str| d.iter().find(|x| x.config_id == id).map(|x| x.action.clone());

        // a places $500 at 29¢; b (28¢, needs $400 ahead) waits.
        let first = decide(&mut *e.state.write().await);
        assert_eq!(action(&first, "a"), Some(QuoteAction::Place { price: dec!(0.29) }));
        assert_eq!(action(&first, "b"), Some(QuoteAction::Hold));
        run(&e, &api, &n, first).await;
        assert!(matches!(e.state.read().await.order_status.get("a"), Some(OrderStatus::Live { .. })));
        // The feed shows a's order at 29¢. Live, it is ours: b still waits.
        e.state.write().await.books.get_mut(TOKEN).unwrap().bids.insert(dec!(0.29), dec!(500) / dec!(0.29));
        assert_eq!(action(&decide(&mut *e.state.write().await), "b"), Some(QuoteAction::Hold));

        // a is paused; Polymarket says its order is still on the book.
        api.verify.lock().unwrap().push_back(Ok(false));
        e.state.write().await.configs[0].paused = true;
        let pause = decide(&mut *e.state.write().await);
        run(&e, &api, &n, pause).await;
        assert!(matches!(e.state.read().await.order_status.get("a"), Some(OrderStatus::Cancelling { .. })));
        let d = decide(&mut *e.state.write().await);
        assert_eq!(action(&d, "b"), Some(QuoteAction::Hold), "a's order still rests: only $100 of others ahead");

        // a's size edited while its cancel is pending: the order in the book is still $500.
        e.state.write().await.configs[0].order_size = dec!(50);
        let d = decide(&mut *e.state.write().await);
        assert_eq!(action(&d, "b"), Some(QuoteAction::Hold), "counted at the size it was placed with");
        run(&e, &api, &n, d).await;
        assert_eq!(*api.placed.lock().unwrap(), vec![dec!(0.29)], "b never placed");
    }

    /// Polymarket confirmed a cancel, but the feed's book still shows the order
    /// (its update hasn't arrived yet). That order is ours and gone: no
    /// protection for the leg re-placing behind it, nor for another leg on the
    /// outcome. Before, it counted as other people's depth the moment the leg
    /// let go of it, and both legs placed with only $100 of others ahead.
    #[tokio::test]
    async fn a_cancelled_order_is_never_depth_ahead_until_the_feed_shows_it_gone() {
        use crate::engine::orderbook::TokenBook;
        let mut a = leg("a", dec!(0.01));
        (a.distance, a.min_depth_between, a.order_size) = (dec!(0.02), dec!(400), dec!(500));
        let mut b = leg("b", dec!(0.01));
        (b.distance, b.min_depth_between) = (dec!(0.03), dec!(550));
        let (e, api, n) = setup(vec![a, b]);
        let book = |bid: rust_decimal::Decimal, others_usd: rust_decimal::Decimal| {
            let mut bk = TokenBook { best_bid: Some(bid), best_ask: Some(bid + dec!(0.01)), ..Default::default() };
            bk.bids.insert(bid, others_usd / bid);
            bk
        };
        e.state.write().await.books.insert(TOKEN.into(), book(dec!(0.30), dec!(450)));
        let decide = |s: &mut AppState| crate::engine::pairing::decide(s, |_| true, tokio::time::Instant::now());
        let action = |d: &[Decision], id: &str| d.iter().find(|x| x.config_id == id).map(|x| x.action.clone());

        // a places $500 at 28¢ ($450 ahead); b (27¢, needs $550) waits.
        let first = decide(&mut *e.state.write().await);
        assert_eq!(action(&first, "a"), Some(QuoteAction::Place { price: dec!(0.28) }));
        assert_eq!(action(&first, "b"), Some(QuoteAction::Hold));
        run(&e, &api, &n, first).await;
        let shares = api.placed_shares.lock().unwrap()[0];
        // The best bid drops to 29¢ with $100; the feed shows a's order at 28¢.
        let mut moved = book(dec!(0.29), dec!(100));
        moved.bids.insert(dec!(0.28), shares);
        e.state.write().await.books.insert(TOKEN.into(), moved);
        // a is now too close to the best bid, with too little ahead to move: cancelled, confirmed.
        let second = decide(&mut *e.state.write().await);
        assert!(matches!(action(&second, "a"), Some(QuoteAction::Cancel { reason: CancelReason::DepthDropped, .. })));
        run(&e, &api, &n, second).await;
        assert_eq!(e.state.read().await.order_status.get("a"), Some(&OrderStatus::Idle));

        // The feed still shows a's $500 at 28¢: only $100 of others ahead of 27¢ and 26¢.
        let d = decide(&mut *e.state.write().await);
        assert_eq!(action(&d, "a"), Some(QuoteAction::Hold), "a's own cancelled order is not depth");
        assert_eq!(action(&d, "b"), Some(QuoteAction::Hold), "nor is it for another leg");
        run(&e, &api, &n, d).await;
        // The feed catches up: still only $100 ahead.
        e.state.write().await.books.get_mut(TOKEN).unwrap().bids.remove(&dec!(0.28));
        let d = decide(&mut *e.state.write().await);
        assert_eq!((action(&d, "a"), action(&d, "b")), (Some(QuoteAction::Hold), Some(QuoteAction::Hold)));
        assert_eq!(*api.placed.lock().unwrap(), vec![dec!(0.28)], "nothing placed behind the ghost");
    }

    /// The race behind it: a Place is decided, then the leg is paused on the
    /// dashboard before the runner gets to it. Nothing may reach Polymarket.
    #[tokio::test]
    async fn a_place_decided_before_a_pause_places_nothing() {
        let (e, api, n) = setup(vec![leg("a", dec!(0.01))]);
        let decided = vec![d("a", QuoteAction::Place { price: dec!(0.20) })];
        e.state.write().await.configs[0].paused = true; // the pause lands in between
        run(&e, &api, &n, decided).await;
        assert!(api.placed.lock().unwrap().is_empty());
        assert_eq!(e.state.read().await.order_status.get("a"), None);
    }

    /// The same race through the real decision step, on a book that still
    /// backs the Place: the pause alone stops it. Nothing reaches Polymarket
    /// and the leg is never claimed; once resumed, it places as decided.
    #[tokio::test]
    async fn a_place_decided_before_a_pause_sends_nothing_while_its_book_still_backs_it() {
        let mut a = leg("a", dec!(0.01));
        (a.distance, a.min_depth_between) = (dec!(0.02), dec!(400));
        let (e, api, n) = setup(vec![a]);
        e.state.write().await.books.insert(TOKEN.into(), book_at(dec!(0.30), dec!(500)));
        let decide = |s: &mut AppState| crate::engine::pairing::decide(s, |_| true, tokio::time::Instant::now());
        let decided = decide(&mut *e.state.write().await);
        assert_eq!(decided[0].action, QuoteAction::Place { price: dec!(0.28) });
        e.state.write().await.configs[0].paused = true; // the pause lands in between
        run(&e, &api, &n, decided).await;
        assert!(api.placed.lock().unwrap().is_empty());
        assert_eq!(e.state.read().await.order_status.get("a"), None);

        e.state.write().await.configs[0].paused = false; // resumed, on the same book
        let fresh = decide(&mut *e.state.write().await);
        run(&e, &api, &n, fresh).await;
        assert_eq!(*api.placed.lock().unwrap(), vec![dec!(0.28)]);
    }

    /// What happens while a placement's tick read is slow.
    #[derive(Debug, Clone, Copy)]
    enum Stop {
        /// Paused from the dashboard: saved paused, the placing slot freed.
        Paused,
        /// Edited: the placing slot freed, the leg not paused.
        Edited,
        /// Removed: paused, freed, then deleted with its status.
        Removed,
        /// Shutting down: new placements refused, the leg still Placing.
        ShuttingDown,
        HeartbeatLost,
        FeedDown,
        /// Its expiry passed, the leg still Placing.
        Expired,
    }

    /// The claim is taken, then the tick read before the POST is slow and
    /// `stop` happens meanwhile. Nothing may reach Polymarket, the slot ends
    /// free and the call is over, with no failure charged.
    async fn a_placement_stopped_during_its_tick_read_sends_nothing(stop: Stop) {
        let (e, api, n) = setup(vec![leg("a", dec!(0.01))]);
        e.state.write().await.books.insert(TOKEN.into(), book_at(dec!(0.23), dec!(600)));
        let tick = Arc::new(Notify::new());
        *api.tick_gate.lock().unwrap() = Some(Arc::clone(&tick));
        execute(vec![d("a", QuoteAction::Place { price: dec!(0.20) })], &api, &e.state, &e.alerter, &n).await;
        tick_read_started(&api).await;
        assert!(matches!(e.state.read().await.order_status.get("a"), Some(OrderStatus::Placing { .. })));
        {
            let mut s = e.state.write().await;
            match stop {
                Stop::Paused => {
                    s.configs[0].paused = true;
                    assert_eq!(placer::settle_unplaced(&mut s, "a"), None);
                }
                Stop::Edited => assert_eq!(placer::settle_unplaced(&mut s, "a"), None),
                Stop::Removed => {
                    s.configs[0].paused = true;
                    assert_eq!(placer::settle_unplaced(&mut s, "a"), None);
                    s.configs.clear();
                    s.order_status.remove("a");
                    s.place_attempt.remove("a");
                }
                Stop::ShuttingDown => s.stopping = true,
                Stop::HeartbeatLost => s.heartbeat_paused = true,
                Stop::FeedDown => s.feed_down = true,
                Stop::Expired => s.configs[0].expires_at = chrono::Utc::now() - chrono::Duration::seconds(1),
            }
        }
        tick.notify_one();
        settle().await;
        let (placed, cancelled) = (api.placed.lock().unwrap().clone(), api.cancelled.lock().unwrap().clone());
        assert!(placed.is_empty(), "{stop:?}: POST sent: placed {placed:?}, then cancelled {cancelled:?}");
        let s = e.state.read().await;
        let free = if matches!(stop, Stop::Removed) { None } else { Some(&OrderStatus::Idle) };
        assert_eq!(s.order_status.get("a"), free, "{stop:?}");
        assert_eq!(s.placements_in_flight.load(std::sync::atomic::Ordering::SeqCst), 0, "{stop:?}");
        assert!(s.place_failures.is_empty() && s.place_retry_at.is_empty() && s.place_outage.is_empty(), "{stop:?}");
    }

    #[tokio::test]
    async fn a_leg_paused_during_the_tick_read_sends_no_post() {
        a_placement_stopped_during_its_tick_read_sends_nothing(Stop::Paused).await;
    }

    #[tokio::test]
    async fn a_leg_edited_during_the_tick_read_sends_no_post() {
        a_placement_stopped_during_its_tick_read_sends_nothing(Stop::Edited).await;
    }

    #[tokio::test]
    async fn a_leg_removed_during_the_tick_read_sends_no_post() {
        a_placement_stopped_during_its_tick_read_sends_nothing(Stop::Removed).await;
    }

    #[tokio::test]
    async fn a_shutdown_during_the_tick_read_sends_no_post() {
        a_placement_stopped_during_its_tick_read_sends_nothing(Stop::ShuttingDown).await;
    }

    #[tokio::test]
    async fn a_heartbeat_lost_during_the_tick_read_sends_no_post() {
        a_placement_stopped_during_its_tick_read_sends_nothing(Stop::HeartbeatLost).await;
    }

    #[tokio::test]
    async fn a_feed_lost_during_the_tick_read_sends_no_post() {
        a_placement_stopped_during_its_tick_read_sends_nothing(Stop::FeedDown).await;
    }

    #[tokio::test]
    async fn a_leg_expired_during_the_tick_read_sends_no_post() {
        a_placement_stopped_during_its_tick_read_sends_nothing(Stop::Expired).await;
    }

    /// Legs a and b on one token both hold claims; b's tick read is slow. a's
    /// POST comes back unclear (it may have reached Polymarket), which holds the
    /// token until its open orders are checked. b must not send meanwhile.
    #[tokio::test(start_paused = true)]
    async fn a_placement_whose_token_went_unclear_during_its_tick_read_sends_nothing() {
        let (e, api, n) = setup(vec![leg("a", dec!(0.01)), leg("b", dec!(0.01))]);
        {
            let mut s = e.state.write().await;
            s.books.insert(TOKEN.into(), book_at(dec!(0.23), dec!(600)));
            s.configs[0].distance = dec!(0.013); // a quotes a cent above b
        }
        let tick = Arc::new(Notify::new());
        *api.tick_gate.lock().unwrap() = Some(Arc::clone(&tick));
        execute(vec![d("b", QuoteAction::Place { price: dec!(0.20) })], &api, &e.state, &e.alerter, &n).await;
        tick_read_started(&api).await;
        *api.tick_gate.lock().unwrap() = None; // a's tick read is quick
        api.script(Err("Internal: error sending request"));
        run(&e, &api, &n, vec![d("a", QuoteAction::Place { price: dec!(0.21) })]).await;
        assert!(e.state.read().await.reconcile_tokens.contains(TOKEN), "a's placement went unclear");
        tick.notify_one();
        settle().await;
        let placed = api.placed.lock().unwrap().clone();
        assert!(placed.is_empty(), "b sent a POST before the token's open orders were checked: {placed:?}");
        let s = e.state.read().await;
        assert!(s.reconcile_tokens.contains(TOKEN), "still to be checked");
        assert_eq!(s.order_status.get("b"), Some(&OrderStatus::Idle));
        assert!(!s.place_failures.contains_key("b") && !s.place_retry_at.contains_key("b"), "no failure charged");
        assert!(!s.place_outage.contains_key("b"));
    }

    /// Unchanged: a placement whose leg is still its own and allowed after a
    /// slow tick read (another leg paused meanwhile) is sent as before, lands
    /// Live and nudges the engine.
    #[tokio::test]
    async fn a_placement_still_allowed_after_a_slow_tick_read_is_sent_as_before() {
        let (e, api, n) = setup(vec![leg("a", dec!(0.01)), leg("b", dec!(0.01))]);
        e.state.write().await.books.insert(TOKEN.into(), book_at(dec!(0.23), dec!(600)));
        let tick = Arc::new(Notify::new());
        *api.tick_gate.lock().unwrap() = Some(Arc::clone(&tick));
        execute(vec![d("a", QuoteAction::Place { price: dec!(0.20) })], &api, &e.state, &e.alerter, &n).await;
        tick_read_started(&api).await;
        e.state.write().await.configs[1].paused = true;
        tick.notify_one();
        settle().await;
        assert_eq!(*api.placed.lock().unwrap(), vec![dec!(0.20)]);
        assert_eq!(*api.placed_shares.lock().unwrap(), vec![dec!(750)]);
        assert_eq!(e.state.read().await.order_status.get("a"), Some(&live("0xorder", dec!(0.20))));
        assert!(alerts(&e).contains("Order placed · leg a"));
        assert!(tokio::time::timeout(Duration::from_millis(50), n.notified()).await.is_ok(), "nudged on landing");
    }

    fn replace_to(price: rust_decimal::Decimal) -> QuoteAction {
        QuoteAction::Replace { order_id: "o1".into(), new_price: price }
    }
    /// A decision for a leg on a 0.1¢ tick.
    fn d_fine(id: &str, action: QuoteAction) -> Decision {
        Decision { tick_size: dec!(0.001), ..d(id, action) }
    }

    /// A tick read that fails leaves the working order alone (nothing was
    /// claimed), and the leg waits before trying to re-peg again — before, it
    /// retried on every book update, re-reading the tick each time.
    #[tokio::test(start_paused = true)]
    async fn a_failed_tick_read_keeps_the_order_and_waits_before_retrying() {
        let (e, _, n) = setup(vec![leg("a", dec!(0.001))]);
        let api = Fake::new(dec!(0.01), dec!(0.001)); // the order library's tick is stale
        *api.refresh_fails.lock().unwrap() = true; // and can't be re-read right now
        e.state.write().await.order_status.insert("a".into(), live("o1", dec!(0.213)));
        run(&e, &api, &n, vec![d_fine("a", replace_to(dec!(0.211)))]).await;
        {
            let s = e.state.read().await;
            assert_eq!(s.order_status.get("a"), Some(&live("o1", dec!(0.213))), "never claimed");
            assert!(s.repeg_retry_at.contains_key("a") && s.repegging_now.is_empty());
        }
        assert!(api.cancelled.lock().unwrap().is_empty());
        // Within the wait: a new Replace is skipped outright (no tick read).
        *api.refresh_fails.lock().unwrap() = false;
        run(&e, &api, &n, vec![d_fine("a", replace_to(dec!(0.211)))]).await;
        assert_eq!(*api.refreshes.lock().unwrap(), 0, "no tick read while waiting");
        // After it: the re-peg goes ahead.
        tokio::time::sleep(REPEG_TICK_RETRY).await;
        run(&e, &api, &n, vec![d_fine("a", replace_to(dec!(0.211)))]).await;
        assert_eq!(*api.refreshes.lock().unwrap(), 1);
        assert_eq!(e.state.read().await.order_status.get("a"), Some(&OrderStatus::Idle), "cancelled for the re-peg");
    }

    /// Someone else (the two-sided rule, auto-pause, the dashboard) is already
    /// cancelling the order. A re-peg whose tick read fails must leave that
    /// cancel alone: setting the leg Idle would let it place a second order
    /// beside one still up.
    #[tokio::test]
    async fn a_failed_re_peg_never_drops_someone_elses_cancel() {
        let (e, _, n) = setup(vec![leg("a", dec!(0.001))]);
        let api = Fake::new(dec!(0.01), dec!(0.001));
        *api.refresh_fails.lock().unwrap() = true;
        let since = std::time::Instant::now();
        e.state.write().await.order_status.insert("a".into(), OrderStatus::Cancelling { order_id: "o1".into(), since });
        run(&e, &api, &n, vec![d_fine("a", replace_to(dec!(0.211)))]).await;
        assert_eq!(
            e.state.read().await.order_status.get("a"),
            Some(&OrderStatus::Cancelling { order_id: "o1".into(), since }),
            "the pending cancel is left to finish"
        );
    }

    /// Two book updates deciding a re-peg at once: one re-peg runs, one cancel.
    #[tokio::test]
    async fn one_re_peg_per_leg_at_a_time() {
        let (e, api, n) = setup(vec![leg("a", dec!(0.01))]);
        e.state.write().await.order_status.insert("a".into(), live("o1", dec!(0.20)));
        run(&e, &api, &n, vec![d("a", replace_to(dec!(0.18))), d("a", replace_to(dec!(0.18)))]).await;
        assert_eq!(*api.cancelled.lock().unwrap(), vec!["o1".to_string()]);
        assert!(e.state.read().await.repegging_now.is_empty(), "the slot is freed afterwards");
    }

    /// Why a re-peg of the leg would be skipped right now.
    #[derive(Debug, Clone, Copy)]
    enum RepegSkipped {
        HeartbeatLost,
        Backoff,
        TickReadFails,
    }

    /// The best bid moved into a live order that has too little of other
    /// people's money ahead of it. Through the real decision step it is pulled
    /// at once, even where a re-peg would be skipped. Nothing is placed until
    /// Polymarket confirms the cancel; then the engine is nudged to quote again.
    async fn an_unprotected_order_is_pulled_at_once(why: RepegSkipped) {
        use crate::engine::orderbook::TokenBook;
        let mut a = leg("a", dec!(0.001));
        (a.distance, a.min_depth_between, a.order_size) = (dec!(0.02), dec!(400), dec!(100));
        let (e, _, n) = setup(vec![a]);
        let api = Fake::new(dec!(0.001), dec!(0.001));
        // Best bid 30¢ with $100 of others; at 29¢ our $100 beside $500 of
        // others (not ahead of it). 28¢ would have $600 ahead.
        let mut book = TokenBook { best_bid: Some(dec!(0.30)), best_ask: Some(dec!(0.31)), ..Default::default() };
        book.bids.insert(dec!(0.30), dec!(100) / dec!(0.30));
        book.bids.insert(dec!(0.29), dec!(600) / dec!(0.29));
        {
            let mut s = e.state.write().await;
            s.books.insert(TOKEN.into(), book);
            s.order_status.insert("a".into(), live("o1", dec!(0.29)));
            match why {
                RepegSkipped::HeartbeatLost => s.heartbeat_paused = true,
                RepegSkipped::Backoff => {
                    s.repeg_retry_at.insert("a".into(), tokio::time::Instant::now() + REPEG_TICK_RETRY);
                }
                RepegSkipped::TickReadFails => {
                    *api.sdk.lock().unwrap() = dec!(0.01); // the order library's tick is stale
                    *api.refresh_fails.lock().unwrap() = true; // and can't be re-read now
                }
            }
        }
        let confirm = Arc::new(Notify::new());
        *api.verify_gate.lock().unwrap() = Some(Arc::clone(&confirm));
        let decide = |s: &mut AppState| crate::engine::pairing::decide(s, |_| true, tokio::time::Instant::now());

        let first = decide(&mut *e.state.write().await);
        run(&e, &api, &n, first).await;
        assert_eq!(*api.cancelled.lock().unwrap(), vec!["o1".to_string()], "{why:?}: pulled at once");
        // Unconfirmed: the leg keeps the order as Cancelling and places nothing.
        let again = decide(&mut *e.state.write().await);
        run(&e, &api, &n, again).await;
        let status = e.state.read().await.order_status.get("a").cloned();
        assert!(matches!(&status, Some(OrderStatus::Cancelling { order_id, .. }) if order_id == "o1"), "{why:?}");
        assert!(api.placed.lock().unwrap().is_empty(), "{why:?}: nothing placed beside it");
        assert!(tokio::time::timeout(Duration::from_millis(20), n.notified()).await.is_err(), "{why:?}: no nudge yet");
        // Confirmed: the leg is free and the engine quotes again at once.
        confirm.notify_one();
        settle().await;
        assert_eq!(e.state.read().await.order_status.get("a"), Some(&OrderStatus::Idle), "{why:?}");
        assert!(tokio::time::timeout(Duration::from_millis(50), n.notified()).await.is_ok(), "{why:?}: nudged");
    }

    #[tokio::test]
    async fn an_unprotected_order_is_pulled_at_once_with_the_heartbeat_lost() {
        an_unprotected_order_is_pulled_at_once(RepegSkipped::HeartbeatLost).await;
    }

    #[tokio::test]
    async fn an_unprotected_order_is_pulled_at_once_during_a_re_peg_back_off() {
        an_unprotected_order_is_pulled_at_once(RepegSkipped::Backoff).await;
    }

    #[tokio::test]
    async fn an_unprotected_order_is_pulled_at_once_while_tick_reads_fail() {
        an_unprotected_order_is_pulled_at_once(RepegSkipped::TickReadFails).await;
    }

    /// A confirmed cancel for an order that left the reward zone nudges the
    /// engine like one for lost depth: the leg places at a price that earns
    /// at once, where there is one, not on the next book update or the timer.
    #[tokio::test]
    async fn a_confirmed_cancel_for_leaving_the_reward_zone_nudges_the_engine() {
        let (e, api, n) = setup(vec![leg("a", dec!(0.01))]);
        e.state.write().await.order_status.insert("a".into(), live("o1", dec!(0.2)));
        let cancel = QuoteAction::Cancel { order_id: "o1".into(), reason: CancelReason::OutOfZone };
        run(&e, &api, &n, vec![d("a", cancel)]).await;
        assert_eq!(e.state.read().await.order_status.get("a"), Some(&OrderStatus::Idle));
        assert!(tokio::time::timeout(Duration::from_millis(50), n.notified()).await.is_ok(), "nudged");
        assert!(alerts(&e).contains("Order cancelled · leg a"));
        assert!(alerts(&e).contains("$150 of Yes — the price left the reward zone"));
    }

    /// A confirmed cancel for lost depth nudges the engine, as a re-peg does,
    /// so the leg quotes again at once where depth allows.
    #[tokio::test]
    async fn a_confirmed_cancel_for_lost_depth_nudges_the_engine() {
        let (e, api, n) = setup(vec![leg("a", dec!(0.01))]);
        e.state.write().await.order_status.insert("a".into(), live("o1", dec!(0.2)));
        let cancel = QuoteAction::Cancel { order_id: "o1".into(), reason: CancelReason::DepthDropped };
        run(&e, &api, &n, vec![d("a", cancel)]).await;
        assert_eq!(e.state.read().await.order_status.get("a"), Some(&OrderStatus::Idle));
        assert!(tokio::time::timeout(Duration::from_millis(50), n.notified()).await.is_ok(), "nudged");
    }

    /// Unchanged: an unconfirmed cancel nudges nothing (the leg stays
    /// Cancelling), nor does a confirmed pull by the two-sided rule.
    #[tokio::test]
    async fn other_cancels_do_not_nudge_the_engine() {
        let (e, api, n) = setup(vec![leg("a", dec!(0.01))]);
        e.state.write().await.order_status.insert("a".into(), live("o1", dec!(0.2)));
        api.verify.lock().unwrap().push_back(Ok(false)); // still on the book
        let cancel = |reason| QuoteAction::Cancel { order_id: "o1".into(), reason };
        run(&e, &api, &n, vec![d("a", cancel(CancelReason::DepthDropped))]).await;
        assert!(matches!(e.state.read().await.order_status.get("a"), Some(OrderStatus::Cancelling { .. })));
        assert!(tokio::time::timeout(Duration::from_millis(30), n.notified()).await.is_err(), "unconfirmed");

        for reason in [CancelReason::OtherSideDown, CancelReason::OneSidedNotRewarded] {
            let (e, api, n) = setup(vec![leg("a", dec!(0.01))]);
            e.state.write().await.order_status.insert("a".into(), live("o1", dec!(0.2)));
            run(&e, &api, &n, vec![d("a", cancel(reason.clone()))]).await;
            assert_eq!(e.state.read().await.order_status.get("a"), Some(&OrderStatus::Idle), "{reason:?}");
            assert!(tokio::time::timeout(Duration::from_millis(30), n.notified()).await.is_err(), "{reason:?}");
        }
    }

    /// Unchanged: a protected order whose best bid moved into it still re-pegs
    /// through the decision step (cancel, then Idle marked as a re-peg, and a
    /// nudge); with the heartbeat lost that re-peg is still skipped and the
    /// protected order kept.
    #[tokio::test]
    async fn a_protected_order_whose_bid_moved_into_it_still_re_pegs() {
        use crate::engine::orderbook::TokenBook;
        for heartbeat_lost in [false, true] {
            let mut a = leg("a", dec!(0.01));
            (a.distance, a.min_depth_between, a.order_size) = (dec!(0.02), dec!(400), dec!(100));
            let (e, api, n) = setup(vec![a]);
            // Best bid 30¢ with $500 of others: our $100 at 29¢ is protected, 1¢ too close.
            let mut book = TokenBook { best_bid: Some(dec!(0.30)), best_ask: Some(dec!(0.31)), ..Default::default() };
            book.bids.insert(dec!(0.30), dec!(500) / dec!(0.30));
            book.bids.insert(dec!(0.29), dec!(100) / dec!(0.29));
            {
                let mut s = e.state.write().await;
                s.books.insert(TOKEN.into(), book);
                s.order_status.insert("a".into(), live("o1", dec!(0.29)));
                s.heartbeat_paused = heartbeat_lost;
            }
            let now = tokio::time::Instant::now();
            let decided = crate::engine::pairing::decide(&mut *e.state.write().await, |_| true, now);
            assert_eq!(decided[0].action, replace_to(dec!(0.28)), "heartbeat lost: {heartbeat_lost}");
            run(&e, &api, &n, decided).await;
            let nudged = tokio::time::timeout(Duration::from_millis(30), n.notified()).await.is_ok();
            let s = e.state.read().await;
            if heartbeat_lost {
                assert_eq!(s.order_status.get("a"), Some(&live("o1", dec!(0.29))), "kept");
                assert!(api.cancelled.lock().unwrap().is_empty() && !nudged);
            } else {
                assert_eq!(s.order_status.get("a"), Some(&OrderStatus::Idle));
                assert!(s.repegging.contains("a"));
                assert_eq!(*api.cancelled.lock().unwrap(), vec!["o1".to_string()]);
                assert!(nudged);
            }
        }
    }

    /// What changes after a Place is decided and before the runner claims the
    /// leg (the lock is free in between: a book update or an Edit gets it).
    #[derive(Debug, Clone, Copy)]
    enum Meanwhile {
        /// Only $100 of others ahead now.
        DepthGone,
        /// Edit raises the minimum depth ahead to $600.
        MinDepthRaised,
        /// Edit widens the distance to 3¢: the leg now quotes at 27¢.
        DistanceWidened,
        /// Best bid 27¢, best ask 28¢: a BUY at 28¢ would take the ask.
        BookDropped,
    }

    /// A book: best bid `bid` with `others_usd` of other people's bids, ask a cent above.
    fn book_at(bid: rust_decimal::Decimal, others_usd: rust_decimal::Decimal) -> crate::engine::orderbook::TokenBook {
        let mut b = crate::engine::orderbook::TokenBook {
            best_bid: Some(bid),
            best_ask: Some(bid + dec!(0.01)),
            ..Default::default()
        };
        b.bids.insert(bid, others_usd / bid);
        b
    }

    /// Through the real decision step: a Place at 28¢ ($500 ahead, $400
    /// needed), then something changes before the claim. The old decision
    /// sends nothing and the leg stays Idle; the next decision quotes from
    /// what holds now.
    async fn a_stale_place_sends_nothing(meanwhile: Meanwhile) {
        let mut a = leg("a", dec!(0.01));
        (a.distance, a.min_depth_between) = (dec!(0.02), dec!(400));
        let (e, api, n) = setup(vec![a]);
        e.state.write().await.books.insert(TOKEN.into(), book_at(dec!(0.30), dec!(500)));
        let decide = |s: &mut AppState| crate::engine::pairing::decide(s, |_| true, tokio::time::Instant::now());
        let decided = decide(&mut *e.state.write().await);
        assert_eq!(decided[0].action, QuoteAction::Place { price: dec!(0.28) });
        let next = {
            let mut s = e.state.write().await;
            match meanwhile {
                Meanwhile::DepthGone => {
                    s.books.insert(TOKEN.into(), book_at(dec!(0.30), dec!(100)));
                    None
                }
                Meanwhile::MinDepthRaised => {
                    s.configs[0].min_depth_between = dec!(600);
                    None
                }
                Meanwhile::DistanceWidened => {
                    s.configs[0].distance = dec!(0.03);
                    Some(dec!(0.27))
                }
                Meanwhile::BookDropped => {
                    s.books.insert(TOKEN.into(), book_at(dec!(0.27), dec!(500)));
                    Some(dec!(0.25))
                }
            }
        };
        run(&e, &api, &n, decided).await;
        let placed = api.placed.lock().unwrap().clone();
        assert!(placed.is_empty(), "{meanwhile:?}: the old decision sent a BUY at {placed:?}");
        let status = e.state.read().await.order_status.get("a").cloned().unwrap_or_default();
        assert_eq!(status, OrderStatus::Idle, "{meanwhile:?}: left Idle");

        let fresh = decide(&mut *e.state.write().await);
        run(&e, &api, &n, fresh).await;
        assert_eq!(*api.placed.lock().unwrap(), next.into_iter().collect::<Vec<_>>(), "{meanwhile:?}");
    }

    #[tokio::test]
    async fn a_place_decided_before_the_depth_went_sends_nothing() {
        a_stale_place_sends_nothing(Meanwhile::DepthGone).await;
    }

    #[tokio::test]
    async fn a_place_decided_before_an_edit_raised_the_minimum_depth_sends_nothing() {
        a_stale_place_sends_nothing(Meanwhile::MinDepthRaised).await;
    }

    #[tokio::test]
    async fn a_place_decided_before_an_edit_widened_the_distance_sends_nothing() {
        a_stale_place_sends_nothing(Meanwhile::DistanceWidened).await;
    }

    #[tokio::test]
    async fn a_place_decided_before_the_book_dropped_onto_its_price_sends_nothing() {
        a_stale_place_sends_nothing(Meanwhile::BookDropped).await;
    }

    /// The read a claimed placement waits on before its last check.
    #[derive(Debug, Clone, Copy)]
    enum SlowRead {
        Tick,
        /// Whether the market takes token or position orders (`learn_asset`).
        Asset,
    }

    /// A placement that ran to its end, and whether the engine was nudged.
    struct Ended {
        e: Env,
        api: Arc<Fake>,
        nudged: bool,
    }

    /// Through the real decision step: leg a, 2¢ under a 30¢ best bid and
    /// needing `min` ahead, decides and claims a Place at 28¢ on $500 of
    /// others ahead. While its `read` is slow, `meanwhile` changes the state
    /// (a book update, say); then the read answers and the placement ends.
    async fn place_after_a_slow_read(
        min: rust_decimal::Decimal,
        read: SlowRead,
        meanwhile: impl FnOnce(&mut AppState),
    ) -> Ended {
        let mut a = leg("a", dec!(0.01));
        (a.distance, a.min_depth_between) = (dec!(0.02), min);
        let (e, api, n) = setup(vec![a]);
        e.state.write().await.books.insert(TOKEN.into(), book_at(dec!(0.30), dec!(500)));
        let decided =
            crate::engine::pairing::decide(&mut *e.state.write().await, |_| true, tokio::time::Instant::now());
        assert_eq!(decided[0].action, QuoteAction::Place { price: dec!(0.28) });
        let gate = Arc::new(Notify::new());
        let (slot, entered) = match read {
            SlowRead::Tick => (&api.tick_gate, &api.tick_entered),
            SlowRead::Asset => (&api.asset_gate, &api.asset_entered),
        };
        *slot.lock().unwrap() = Some(Arc::clone(&gate));
        execute(decided, &api, &e.state, &e.alerter, &n).await;
        let started = tokio::time::timeout(Duration::from_secs(5), entered.notified()).await;
        assert!(started.is_ok(), "{read:?}: no read reached the gate within 5 s");
        let placing = Some(OrderStatus::Placing { price: dec!(0.28) });
        assert_eq!(e.state.read().await.order_status.get("a").cloned(), placing, "{read:?}: claimed");
        meanwhile(&mut *e.state.write().await);
        gate.notify_one();
        settle().await;
        let nudged = tokio::time::timeout(Duration::from_millis(30), n.notified()).await.is_ok();
        Ended { e, api, nudged }
    }

    /// Nothing reached Polymarket: leg a is Idle with nothing left of the
    /// attempt, the call is over, no failure is charged, and the engine was
    /// nudged so the leg quotes again at once from the book as it is now.
    async fn assert_not_sent_and_requoted(end: &Ended, what: &str) {
        let placed = end.api.placed.lock().unwrap().clone();
        assert!(placed.is_empty(), "{what}: BUY sent: {placed:?}");
        assert!(end.api.cancelled.lock().unwrap().is_empty(), "{what}: nothing to cancel");
        let s = end.e.state.read().await;
        assert_eq!(s.order_status.get("a"), Some(&OrderStatus::Idle), "{what}");
        assert!(!s.place_attempt.contains_key("a") && !s.placing_usd.contains_key("a"), "{what}: slot released");
        assert_eq!(s.placements_in_flight.load(std::sync::atomic::Ordering::SeqCst), 0, "{what}");
        assert!(s.place_failures.is_empty() && s.place_retry_at.is_empty() && s.place_outage.is_empty(), "{what}");
        assert!(end.nudged, "{what}: the engine was not nudged to quote the leg again");
    }

    /// The placement went out at 28¢ and landed Live (and, as every landing
    /// does, nudged the engine).
    async fn assert_sent(end: &Ended, what: &str) {
        assert_eq!(*end.api.placed.lock().unwrap(), vec![dec!(0.28)], "{what}");
        assert_eq!(end.e.state.read().await.order_status.get("a"), Some(&live("0xorder", dec!(0.28))), "{what}");
        assert!(end.nudged, "{what}: nudged on landing");
    }

    /// The book thins to $100 ahead ($400 needed) while the tick read is out:
    /// the BUY is not sent with less than the minimum ahead.
    #[tokio::test]
    async fn depth_gone_during_the_tick_read_sends_nothing() {
        let log = Captured::default();
        let _logger = log.install();
        let end = place_after_a_slow_read(dec!(400), SlowRead::Tick, |s| {
            s.books.insert(TOKEN.into(), book_at(dec!(0.30), dec!(100)));
        })
        .await;
        assert_not_sent_and_requoted(&end, "tick read").await;
        let said = "Place at 0.28 for leg a not sent: depth ahead fell below the minimum while it waited";
        assert!(log.text().contains(said), "{}", log.text());
        let fresh = decide_now(&mut *end.e.state.write().await);
        assert_eq!(fresh[0].action, QuoteAction::Hold, "decided afresh: $100 ahead is too little");
    }

    /// The same while the market's order type is read (a token's first order).
    #[tokio::test]
    async fn depth_gone_during_the_market_read_sends_nothing() {
        let end = place_after_a_slow_read(dec!(400), SlowRead::Asset, |s| {
            s.books.insert(TOKEN.into(), book_at(dec!(0.30), dec!(100)));
        })
        .await;
        assert_not_sent_and_requoted(&end, "market read").await;
    }

    /// Thinned and back before the order is sent: what counts is the book at
    /// the last check, so it goes out.
    #[tokio::test]
    async fn depth_back_before_sending_still_sends() {
        let end = place_after_a_slow_read(dec!(400), SlowRead::Tick, |s| {
            s.books.insert(TOKEN.into(), book_at(dec!(0.30), dec!(100)));
            s.books.insert(TOKEN.into(), book_at(dec!(0.30), dec!(500)));
        })
        .await;
        assert_sent(&end, "recovered").await;
    }

    /// Exactly the minimum ahead at the last check is enough ($342 at 30¢ and
    /// $58 at 29¢); a hundredth of a share less is not.
    #[tokio::test]
    async fn exactly_the_minimum_ahead_at_sending_still_sends() {
        let book = |at_29: rust_decimal::Decimal| {
            let mut b = book_at(dec!(0.30), dec!(342));
            b.bids.insert(dec!(0.29), at_29);
            b
        };
        let exact = place_after_a_slow_read(dec!(400), SlowRead::Tick, |s| {
            s.books.insert(TOKEN.into(), book(dec!(200)));
        })
        .await;
        assert_sent(&exact, "$400 ahead").await;
        let short = place_after_a_slow_read(dec!(400), SlowRead::Tick, |s| {
            s.books.insert(TOKEN.into(), book(dec!(199.99)));
        })
        .await;
        assert_not_sent_and_requoted(&short, "$399.9971 ahead").await;
    }

    /// A book that no longer says where its best bid is shows nothing ahead
    /// of the order, whatever bids it still lists.
    #[tokio::test]
    async fn no_best_bid_at_sending_sends_nothing() {
        let end = place_after_a_slow_read(dec!(400), SlowRead::Tick, |s| {
            let mut b = book_at(dec!(0.30), dec!(5000));
            b.best_bid = None;
            s.books.insert(TOKEN.into(), b);
        })
        .await;
        assert_not_sent_and_requoted(&end, "no best bid").await;
    }

    /// Our own orders in the book are no protection at the last check either:
    /// $150 of the $500 at 30¢ turns out to be an order of ours (its cancel
    /// just confirmed, the feed still shows it), leaving $350 of others.
    #[tokio::test]
    async fn our_own_orders_ahead_are_no_depth_at_sending() {
        use crate::engine::ws_manager::PlacedOrder;
        let end = place_after_a_slow_read(dec!(400), SlowRead::Tick, |s| {
            let ours = PlacedOrder { token_id: TOKEN.into(), price: dec!(0.30), usd: dec!(150), released_at: None };
            s.placed_orders.insert("old".into(), ours);
        })
        .await;
        assert_not_sent_and_requoted(&end, "our own order ahead").await;
    }

    /// Unchanged: a leg with no minimum depth ahead is sent as before, even
    /// when the book empties while it waits.
    #[tokio::test]
    async fn a_leg_with_no_minimum_depth_sends_as_before() {
        let end = place_after_a_slow_read(dec!(0), SlowRead::Tick, |s| {
            s.books.insert(TOKEN.into(), crate::engine::orderbook::TokenBook::default());
        })
        .await;
        assert_sent(&end, "no minimum").await;
    }

    /// Unchanged: a placement called off while it waits (paused) sends
    /// nothing and nudges nothing; only lost depth asks for a new quote.
    #[tokio::test]
    async fn a_placement_called_off_during_its_read_does_not_nudge() {
        let end = place_after_a_slow_read(dec!(400), SlowRead::Tick, |s| {
            s.configs[0].paused = true;
            assert_eq!(placer::settle_unplaced(s, "a"), None);
        })
        .await;
        assert!(end.api.placed.lock().unwrap().is_empty());
        assert_eq!(end.e.state.read().await.order_status.get("a"), Some(&OrderStatus::Idle));
        assert!(!end.nudged, "a call-off is not a reason to quote again");
    }

    /// Two legs on one market's two outcomes, Yes at 95–96¢ and No at 4–5¢.
    fn pair() -> (Env, Arc<Fake>, Arc<Notify>) {
        let side = |id: &str, token: &str| {
            let mut c = leg(id, dec!(0.01));
            (c.token_id, c.distance, c.min_depth_between) = (token.into(), dec!(0.01), dec!(10));
            c
        };
        setup(vec![side("y", "YES"), side("n", "NO")])
    }

    /// Outside 10–90¢ the two-sided rule lets Yes place because No places in
    /// the same pass. No is paused before Yes claims its leg: Yes must not go
    /// up alone (it would earn nothing there and could still be filled).
    #[tokio::test]
    async fn a_place_the_other_side_no_longer_backs_sends_nothing() {
        let (e, api, n) = pair();
        {
            let mut s = e.state.write().await;
            s.books.insert("YES".into(), book_at(dec!(0.95), dec!(100)));
            s.books.insert("NO".into(), book_at(dec!(0.04), dec!(100)));
        }
        let decided =
            crate::engine::pairing::decide(&mut *e.state.write().await, |_| true, tokio::time::Instant::now());
        let actions: Vec<_> = decided.iter().map(|d| d.action.clone()).collect();
        assert_eq!(actions, vec![QuoteAction::Place { price: dec!(0.94) }, QuoteAction::Place { price: dec!(0.03) }]);
        e.state.write().await.configs[1].paused = true; // No paused from the dashboard meanwhile
        run(&e, &api, &n, decided).await;
        let placed = api.placed.lock().unwrap().clone();
        assert!(placed.is_empty(), "Yes went up alone: {placed:?}");
    }

    /// Unchanged: a Place that still holds when the runner claims the leg is
    /// sent at the decided price, even after book updates that don't change it.
    #[tokio::test]
    async fn a_place_that_still_holds_at_the_claim_is_sent_at_its_price() {
        let mut a = leg("a", dec!(0.01));
        (a.distance, a.min_depth_between) = (dec!(0.02), dec!(400));
        let (e, api, n) = setup(vec![a]);
        e.state.write().await.books.insert(TOKEN.into(), book_at(dec!(0.30), dec!(500)));
        let decided =
            crate::engine::pairing::decide(&mut *e.state.write().await, |_| true, tokio::time::Instant::now());
        let mut more = book_at(dec!(0.30), dec!(900)); // more depth ahead, the ask further away
        more.best_ask = Some(dec!(0.33));
        e.state.write().await.books.insert(TOKEN.into(), more);
        run(&e, &api, &n, decided).await;
        assert_eq!(*api.placed.lock().unwrap(), vec![dec!(0.28)]);
        assert!(matches!(e.state.read().await.order_status.get("a"), Some(OrderStatus::Live { .. })));
    }

    /// The two-sided rule's clocks, back-offs and reasons, to compare.
    fn rule_state(s: &AppState) -> Vec<String> {
        let mut v: Vec<String> = (s.pair_alone_since.iter().map(|(id, c)| format!("{id} {c:?}")))
            .chain(s.pair_pulls.iter().map(|(id, n)| format!("{id} pulls {n}")))
            .chain(s.pair_retry_at.iter().map(|(id, t)| format!("{id} retry {t:?}")))
            .chain(s.pair_wait.iter().map(|(id, w)| format!("{id} waits {w:?}")))
            .collect();
        v.sort();
        v
    }

    /// Unchanged: outside 10–90¢ both sides still go up together in one pass,
    /// and the claims leave the two-sided rule's state as the decision set it.
    #[tokio::test]
    async fn both_sides_of_a_pair_still_go_up_together() {
        let (e, api, n) = pair();
        {
            let mut s = e.state.write().await;
            s.books.insert("YES".into(), book_at(dec!(0.95), dec!(100)));
            s.books.insert("NO".into(), book_at(dec!(0.04), dec!(100)));
        }
        let decided =
            crate::engine::pairing::decide(&mut *e.state.write().await, |_| true, tokio::time::Instant::now());
        let decided_state = rule_state(&*e.state.read().await);
        run(&e, &api, &n, decided).await;
        assert_eq!(*api.placed.lock().unwrap(), vec![dec!(0.94), dec!(0.03)]);
        assert_eq!(rule_state(&*e.state.read().await), decided_state);
    }

    /// A claim the two-sided rule no longer backs (No paused after the
    /// decision) leaves the rule's grace clocks, back-offs and reasons exactly
    /// as the decision set them: the check at the claim only reads them.
    #[tokio::test]
    async fn a_claim_changes_none_of_the_two_sided_rules_state() {
        let (e, api, n) = pair();
        {
            let mut s = e.state.write().await;
            s.books.insert("YES".into(), book_at(dec!(0.95), dec!(100)));
            s.books.insert("NO".into(), book_at(dec!(0.04), dec!(100)));
        }
        let decided =
            crate::engine::pairing::decide(&mut *e.state.write().await, |_| true, tokio::time::Instant::now());
        let decided_state = rule_state(&*e.state.read().await);
        assert!(decided_state.iter().any(|c| c.starts_with("y ")), "the decision started Yes's grace clock");
        e.state.write().await.configs[1].paused = true;
        run(&e, &api, &n, decided).await;
        assert_eq!(rule_state(&*e.state.read().await), decided_state);
    }

    /// Two legs on one outcome. Leg a is cancelling its $500 order at 25¢;
    /// b (24¢) decides Place on the $100 of others at 30¢ ($50 needed). Before
    /// b claims, a's cancel is confirmed (the feed still shows the order) and
    /// an Edit raises b's minimum to $400. a's order is still ours, not depth:
    /// the claim must see $100, as a fresh decision does, and send nothing.
    #[tokio::test]
    async fn a_claim_counts_an_order_whose_cancel_was_just_confirmed_as_ours() {
        use crate::engine::ws_manager::PlacedOrder;
        let mut b = leg("b", dec!(0.01));
        (b.distance, b.min_depth_between) = (dec!(0.06), dec!(50));
        let (e, api, n) = setup(vec![leg("a", dec!(0.01)), b]);
        {
            let mut s = e.state.write().await;
            let mut book = book_at(dec!(0.30), dec!(100));
            book.bids.insert(dec!(0.25), dec!(2000)); // a's $500, as the feed shows it
            s.books.insert(TOKEN.into(), book);
            let order = PlacedOrder { token_id: TOKEN.into(), price: dec!(0.25), usd: dec!(500), released_at: None };
            s.placed_orders.insert("oa".into(), order);
            let since = std::time::Instant::now();
            s.order_status.insert("a".into(), OrderStatus::Cancelling { order_id: "oa".into(), since });
        }
        let decide = |s: &mut AppState| crate::engine::pairing::decide(s, |_| true, tokio::time::Instant::now());
        let decided = decide(&mut *e.state.write().await);
        let b_action = |d: &[Decision]| d.iter().find(|x| x.config_id == "b").map(|x| x.action.clone());
        assert_eq!(b_action(&decided), Some(QuoteAction::Place { price: dec!(0.24) }));

        let confirm = QuoteAction::Cancel { order_id: "oa".into(), reason: CancelReason::DepthDropped };
        run(&e, &api, &n, vec![d("a", confirm)]).await;
        assert_eq!(e.state.read().await.order_status.get("a"), Some(&OrderStatus::Idle), "a's cancel confirmed");
        e.state.write().await.configs[1].min_depth_between = dec!(400);
        run(&e, &api, &n, decided).await;
        let placed = api.placed.lock().unwrap().clone();
        assert!(placed.is_empty(), "b counted a's cancelled order as other people's depth: placed {placed:?}");
        assert_eq!(b_action(&decide(&mut *e.state.write().await)), Some(QuoteAction::Hold), "as a fresh decision");
    }

    /// Pinned: two legs on one outcome decide Place in one pass. a (25¢) sits
    /// between b's 20¢ and the 30¢ best bid, at a level with $200 of other
    /// people's money that b needs as depth. At b's claim a is Placing, and its
    /// $150 counts as ours there before the feed's book shows it: b waits. Once
    /// the book shows a's order, b places. ($150 at 25¢ is exactly 600 shares.)
    #[tokio::test]
    async fn a_second_leg_on_a_token_waits_until_the_feed_shows_the_first_legs_order() {
        let (mut a, mut b) = (leg("a", dec!(0.01)), leg("b", dec!(0.01)));
        (a.distance, a.min_depth_between) = (dec!(0.05), dec!(300));
        (b.distance, b.min_depth_between) = (dec!(0.10), dec!(400));
        let (e, api, n) = setup(vec![a, b]);
        let mut book = book_at(dec!(0.30), dec!(300));
        book.bids.insert(dec!(0.25), dec!(800)); // $200 of others at a's price
        e.state.write().await.books.insert(TOKEN.into(), book);
        let accept = Arc::new(Notify::new());
        *api.accept_gate.lock().unwrap() = Some(Arc::clone(&accept));
        let decide = |s: &mut AppState| crate::engine::pairing::decide(s, |_| true, tokio::time::Instant::now());
        let b_action = |d: &[Decision]| d.iter().find(|x| x.config_id == "b").map(|x| x.action.clone());
        let decided = decide(&mut *e.state.write().await);
        let actions: Vec<_> = decided.iter().map(|d| d.action.clone()).collect();
        assert_eq!(actions, vec![QuoteAction::Place { price: dec!(0.25) }, QuoteAction::Place { price: dec!(0.20) }]);
        run(&e, &api, &n, decided).await;
        {
            let s = e.state.read().await;
            assert_eq!(s.order_status.get("a"), Some(&OrderStatus::Placing { price: dec!(0.25) }));
            assert_eq!(s.order_status.get("b"), None, "b's claim refused: $350 ahead counting a's $150 as ours");
        }
        accept.notify_one(); // a's order lands; the feed hasn't shown it yet
        settle().await;
        *api.accept_gate.lock().unwrap() = None;
        assert_eq!(*api.placed_shares.lock().unwrap(), vec![dec!(600)], "a sent exactly its $150");
        assert_eq!(b_action(&decide(&mut *e.state.write().await)), Some(QuoteAction::Hold), "b still waits");

        e.state.write().await.books.get_mut(TOKEN).unwrap().bids.insert(dec!(0.25), dec!(1400)); // + a's 600
        let next = decide(&mut *e.state.write().await);
        assert_eq!(b_action(&next), Some(QuoteAction::Place { price: dec!(0.20) }));
        run(&e, &api, &n, next).await;
        assert_eq!(*api.placed.lock().unwrap(), vec![dec!(0.25), dec!(0.20)]);
    }

    /// Where leg a's order is when leg b decides.
    #[derive(Debug, Clone, Copy)]
    enum AOrder {
        /// Sent and taken by Polymarket; its reply is held.
        Placing,
        Live,
        /// Claimed for a cancel not confirmed yet.
        Cancelling,
        /// Its cancel confirmed; the feed's book still shows it.
        Released,
    }

    /// Two legs on one outcome, best bid `bid` with `others` of other people's
    /// money: a ($`a_size`) quotes a cent under it and needs $100 ahead, b
    /// quotes two cents under and needs `b_needs` ahead.
    fn a_and_b(
        a_size: rust_decimal::Decimal,
        bid: rust_decimal::Decimal,
        others: rust_decimal::Decimal,
        b_needs: rust_decimal::Decimal,
    ) -> (Env, Arc<Fake>, Arc<Notify>) {
        let (mut a, mut b) = (leg("a", dec!(0.01)), leg("b", dec!(0.01)));
        (a.distance, a.min_depth_between, a.order_size) = (dec!(0.01), dec!(100), a_size);
        (b.distance, b.min_depth_between) = (dec!(0.02), b_needs);
        let (e, api, n) = setup(vec![a, b]);
        e.state.try_write().unwrap().books.insert(TOKEN.into(), book_at(bid, others));
        (e, api, n)
    }

    /// Place a through the real decision, claim and placement (b holds: too
    /// little ahead yet), and leave its order `at`. Returns the shares sent.
    async fn place_a(e: &Env, api: &Arc<Fake>, n: &Arc<Notify>, at: AOrder) -> rust_decimal::Decimal {
        if matches!(at, AOrder::Placing) {
            *api.place_gate.lock().unwrap() = Some(Arc::new(Notify::new()));
        }
        let first = crate::engine::pairing::decide(&mut *e.state.write().await, |_| true, tokio::time::Instant::now());
        assert!(matches!(first[0].action, QuoteAction::Place { .. }) && first[1].action == QuoteAction::Hold);
        run(e, api, n, first).await;
        let mut s = e.state.write().await;
        let landed = matches!(s.order_status.get("a"), Some(OrderStatus::Live { .. }));
        assert_eq!(landed, !matches!(at, AOrder::Placing), "{at:?}");
        match at {
            AOrder::Placing | AOrder::Live => {}
            AOrder::Cancelling => assert!(placer::begin_cancel(&mut s, "a", "0xorder")),
            AOrder::Released => {
                assert!(placer::begin_cancel(&mut s, "a", "0xorder"));
                assert!(placer::free_if_cancelling(&mut s, "a", "0xorder"));
            }
        }
        api.placed_shares.lock().unwrap()[0]
    }

    /// b's decision alone, through the engine's decision step.
    fn decide_b(s: &mut AppState) -> Vec<Decision> {
        crate::engine::pairing::decide(s, |c| c.id == "b", tokio::time::Instant::now())
    }

    /// a's $500 order rests at 49¢ (1020.41 shares, $500.0009), the whole of
    /// that level: nobody else bids there. b (48¢) needs $400 ahead and only
    /// $100 of others at 50¢ is. An Edit takes a down to $50: it saves the
    /// size and settles a's order under one lock (`web::markets`). b is
    /// decided at each step, the new size saved with a's order still as sent,
    /// then that order being cancelled, then confirmed gone while the feed
    /// still shows it, and holds at each: a's order counts at what was sent.
    async fn an_edit_down_never_makes_our_order_depth(at: AOrder) {
        let (e, api, n) = a_and_b(dec!(500), dec!(0.50), dec!(100), dec!(400));
        let sent = place_a(&e, &api, &n, at).await;
        assert_eq!(sent, dec!(1020.41));
        e.state.write().await.books.get_mut(TOKEN).unwrap().bids.insert(dec!(0.49), sent);
        e.state.write().await.configs[0].order_size = dec!(50); // the Edit saves a's new size
        let b_holds = |d: &[Decision], when: &str| {
            let b = d.iter().find(|x| x.config_id == "b").map(|x| x.action.clone());
            assert_eq!(b, Some(QuoteAction::Hold), "{at:?}, {when}: b counts a's order as other people's money");
        };
        let d = crate::engine::pairing::decide(&mut *e.state.write().await, |_| true, tokio::time::Instant::now());
        b_holds(&d, "edited");
        run(&e, &api, &n, d).await;
        assert_eq!(*api.placed.lock().unwrap(), vec![dec!(0.49)], "{at:?}: b sent a BUY");
        if matches!(at, AOrder::Placing) {
            let reply = api.place_gate.lock().unwrap().clone().unwrap();
            reply.notify_one(); // a's reply arrives before the Edit settles it
            settle().await;
            b_holds(&decide_b(&mut *e.state.write().await), "landed");
        }
        let claimed = placer::settle_unplaced(&mut *e.state.write().await, "a");
        assert_eq!(claimed.as_deref(), Some("0xorder"), "{at:?}: the Edit claims a's order");
        b_holds(&decide_b(&mut *e.state.write().await), "cancelling");
        assert!(placer::free_if_cancelling(&mut *e.state.write().await, "a", "0xorder"));
        b_holds(&decide_b(&mut *e.state.write().await), "cancel confirmed");
    }

    #[tokio::test]
    async fn an_edit_down_never_makes_a_live_order_of_ours_depth() {
        an_edit_down_never_makes_our_order_depth(AOrder::Live).await;
    }

    #[tokio::test]
    async fn an_edit_down_never_makes_an_order_of_ours_being_placed_depth() {
        an_edit_down_never_makes_our_order_depth(AOrder::Placing).await;
    }

    /// The other way: a's $50 at 49¢ (102.04 shares, $49.9996) shares its
    /// level with $343 of other people's money. An Edit takes a up to $500;
    /// until its order is settled only $49.9996 of that level is ours, and b
    /// has $443 ahead of 48¢ ($400 needed): it places.
    #[tokio::test]
    async fn an_edit_up_never_counts_other_peoples_money_as_ours() {
        let (e, api, n) = a_and_b(dec!(50), dec!(0.50), dec!(100), dec!(400));
        let sent = place_a(&e, &api, &n, AOrder::Live).await;
        assert_eq!(sent, dec!(102.04));
        e.state.write().await.books.get_mut(TOKEN).unwrap().bids.insert(dec!(0.49), sent + dec!(700));
        e.state.write().await.configs[0].order_size = dec!(500);
        let d = decide_b(&mut *e.state.write().await);
        assert_eq!(d[0].action, QuoteAction::Place { price: dec!(0.48) });
        run(&e, &api, &n, d).await;
        assert_eq!(*api.placed.lock().unwrap(), vec![dec!(0.49), dec!(0.48)]);
    }

    /// a's $50 at 29¢ went out as 172.41 shares: $49.9989 in the book, not
    /// $50. Others join its level with 100 shares ($29); b (28¢) needs exactly
    /// the $300 at 30¢ and those $29. Counted at $50, a's order would hide
    /// $0.0011 of theirs and hold b back for as long as it rests.
    async fn b_places_on_the_exact_depth_beside_our_rounded_order(at: AOrder) {
        let (e, api, n) = a_and_b(dec!(50), dec!(0.30), dec!(300), dec!(329));
        let sent = place_a(&e, &api, &n, at).await;
        assert_eq!(sent, dec!(172.41));
        e.state.write().await.books.get_mut(TOKEN).unwrap().bids.insert(dec!(0.29), sent + dec!(100));
        let d = decide_b(&mut *e.state.write().await);
        assert_eq!(d[0].action, QuoteAction::Place { price: dec!(0.28) }, "{at:?}");
        run(&e, &api, &n, d).await;
        assert_eq!(*api.placed.lock().unwrap(), vec![dec!(0.29), dec!(0.28)], "{at:?}: b's claim refused");
    }

    #[tokio::test]
    async fn b_places_on_the_exact_depth_beside_our_rounded_order_being_placed() {
        b_places_on_the_exact_depth_beside_our_rounded_order(AOrder::Placing).await;
    }

    #[tokio::test]
    async fn b_places_on_the_exact_depth_beside_our_rounded_live_order() {
        b_places_on_the_exact_depth_beside_our_rounded_order(AOrder::Live).await;
    }

    #[tokio::test]
    async fn b_places_on_the_exact_depth_beside_our_rounded_order_being_cancelled() {
        b_places_on_the_exact_depth_beside_our_rounded_order(AOrder::Cancelling).await;
    }

    #[tokio::test]
    async fn b_places_on_the_exact_depth_beside_our_rounded_order_just_cancelled() {
        b_places_on_the_exact_depth_beside_our_rounded_order(AOrder::Released).await;
    }

    /// Unchanged: an order whose size buys a whole number of hundredths of a
    /// share ($150 at 25¢ is 600 shares) counts at exactly its size, as it
    /// always has, wherever it is, so every decision beside it is the same.
    /// b (24¢) needs the $200 at 26¢ and the $100 others add at 25¢: it
    /// places on exactly that, and holds a hundredth of a cent short of it.
    #[tokio::test]
    async fn an_order_sent_at_exactly_its_size_counts_as_before() {
        for at in [AOrder::Placing, AOrder::Live, AOrder::Cancelling, AOrder::Released] {
            let (e, api, n) = a_and_b(dec!(150), dec!(0.26), dec!(200), dec!(300));
            assert_eq!(place_a(&e, &api, &n, at).await, dec!(600));
            let mut s = e.state.write().await;
            s.books.get_mut(TOKEN).unwrap().bids.insert(dec!(0.25), dec!(1000));
            assert_eq!(pairing::own_orders(&s, TOKEN), vec![(dec!(0.25), dec!(150))], "{at:?}");
            assert_eq!(decide_b(&mut s)[0].action, QuoteAction::Place { price: dec!(0.24) }, "{at:?}");
            s.configs[1].min_depth_between = dec!(300.0001);
            assert_eq!(decide_b(&mut s)[0].action, QuoteAction::Hold, "{at:?}");
        }
    }

    /// A size too large to work out in shares: $1e28 at 10¢ (the quotient
    /// overflows). A saved leg that large loads paused
    /// (`MarketConfig::validate`), but should one reach a placement it sends
    /// nothing and frees its leg, rather than panicking in the task that runs
    /// the batch; a normal leg later in the same batch still places.
    #[tokio::test]
    async fn a_size_too_large_to_work_out_sends_nothing_and_the_batch_goes_on() {
        let (mut huge, mut a) = (leg("huge", dec!(0.01)), leg("a", dec!(0.01)));
        huge.order_size = rust_decimal::Decimal::from_i128_with_scale(10_i128.pow(28), 0);
        for c in [&mut huge, &mut a] {
            (c.distance, c.min_depth_between) = (dec!(0.01), dec!(100));
        }
        let (e, api, n) = setup(vec![huge, a]);
        e.state.write().await.books.insert(TOKEN.into(), book_at(dec!(0.11), dec!(600)));
        let decided =
            crate::engine::pairing::decide(&mut *e.state.write().await, |_| true, tokio::time::Instant::now());
        let ids: Vec<_> = decided.iter().map(|d| d.config_id.as_str()).collect();
        assert_eq!(ids, vec!["huge", "a"]);
        assert!(decided.iter().all(|d| d.action == QuoteAction::Place { price: dec!(0.10) }));
        run(&e, &api, &n, decided).await;
        assert_eq!(*api.placed_shares.lock().unwrap(), vec![dec!(1500)], "only a's $150 at 10¢ went out");
        let s = e.state.read().await;
        assert_eq!(s.order_status.get("huge"), Some(&OrderStatus::Idle), "freed, not left Placing");
        assert!(!s.placing_usd.contains_key("huge"));
        assert!(matches!(s.order_status.get("a"), Some(OrderStatus::Live { .. })));
    }

    // ── alert kinds ─────────────────────────────────────────────────────

    /// Leg `id` on a market whose condition id is written in mixed case.
    fn leg_on_market(id: &str) -> MarketConfig {
        MarketConfig { condition_id: "0xAbC1".into(), ..leg(id, dec!(0.01)) }
    }
    /// What an alert about that market carries: `kind`, and the condition id lowercased.
    fn on_market(kind: AlertKind) -> (AlertKind, Option<String>) {
        (kind, Some("0xabc1".into()))
    }

    /// A placement and a replacement are `OrderPlaced`, a confirmed cancel
    /// `OrderCancelled`, each about the leg's market.
    #[tokio::test]
    async fn place_replace_and_cancel_alerts_name_their_kind_and_market() {
        let (e, api, n) = setup(vec![leg_on_market("a")]);
        e.state.write().await.books.insert(TOKEN.into(), book_at(dec!(0.23), dec!(600)));
        run(&e, &api, &n, vec![d("a", QuoteAction::Place { price: dec!(0.20) })]).await;
        assert_eq!(kind_of(&e, "Order placed · leg a"), on_market(AlertKind::OrderPlaced));

        let pull = QuoteAction::Cancel { order_id: "0xorder".into(), reason: CancelReason::DepthDropped };
        run(&e, &api, &n, vec![d("a", pull)]).await;
        assert_eq!(kind_of(&e, "Order cancelled · leg a"), on_market(AlertKind::OrderCancelled));

        e.state.write().await.repegging.insert("a".into());
        run(&e, &api, &n, vec![d("a", QuoteAction::Place { price: dec!(0.20) })]).await;
        assert_eq!(kind_of(&e, "Order moved · leg a"), on_market(AlertKind::OrderPlaced));
    }

    /// The outcome and price the one alert titled `title` carries in the log,
    /// read as written (`None` for a key it doesn't have).
    fn outcome_and_price(e: &Env, title: &str) -> (Option<String>, Option<rust_decimal::Decimal>) {
        let text = alerts(e);
        let found: Vec<serde_json::Value> = text
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
            .filter(|a| a["message"].as_str().is_some_and(|m| m.starts_with(title)))
            .collect();
        assert_eq!(found.len(), 1, "one alert titled {title:?} in {text}");
        let outcome = found[0]["outcome"].as_str().map(str::to_string);
        (outcome, found[0]["price"].as_str().map(|p| p.parse().unwrap()))
    }

    /// A placement, a replacement and a routine cancel each tell the leg's
    /// outcome and the order's price: what the Activity page folds them by.
    #[tokio::test]
    async fn place_replace_and_cancel_alerts_carry_the_outcome_and_the_price() {
        let (e, api, n) = setup(vec![leg_on_market("a")]);
        e.state.write().await.books.insert(TOKEN.into(), book_at(dec!(0.23), dec!(600)));
        run(&e, &api, &n, vec![d("a", QuoteAction::Place { price: dec!(0.20) })]).await;
        assert_eq!(outcome_and_price(&e, "Order placed · leg a"), (Some("Yes".into()), Some(dec!(0.2))));

        let pull = QuoteAction::Cancel { order_id: "0xorder".into(), reason: CancelReason::DepthDropped };
        run(&e, &api, &n, vec![d("a", pull)]).await;
        assert_eq!(outcome_and_price(&e, "Order cancelled · leg a"), (Some("Yes".into()), Some(dec!(0.2))));

        {
            let mut s = e.state.write().await;
            s.repegging.insert("a".into());
            s.books.insert(TOKEN.into(), book_at(dec!(0.24), dec!(600)));
        }
        run(&e, &api, &n, vec![d("a", QuoteAction::Place { price: dec!(0.21) })]).await;
        assert_eq!(outcome_and_price(&e, "Order moved · leg a"), (Some("Yes".into()), Some(dec!(0.21))));
    }

    /// A placement and a move say what was bought: the shares, the outcome,
    /// the price in cents without trailing zeros, and the size in dollars.
    #[tokio::test]
    async fn place_and_move_alerts_say_shares_outcome_price_and_size() {
        let (e, api, n) = setup(vec![MarketConfig { order_size: dec!(85), ..leg_on_market("a") }]);
        e.state.write().await.books.insert(TOKEN.into(), book_at(dec!(0.43), dec!(600)));
        run(&e, &api, &n, vec![d("a", QuoteAction::Place { price: dec!(0.40) })]).await;
        assert_eq!(message_of(&e, "Order placed · leg a"), "Order placed · leg a\nBuy 212.5 Yes @ 40¢ · $85");

        let pull = QuoteAction::Cancel { order_id: "0xorder".into(), reason: CancelReason::DepthDropped };
        run(&e, &api, &n, vec![d("a", pull)]).await;
        {
            let mut s = e.state.write().await;
            s.repegging.insert("a".into());
            s.books.insert(TOKEN.into(), book_at(dec!(0.44), dec!(600)));
        }
        run(&e, &api, &n, vec![d("a", QuoteAction::Place { price: dec!(0.41) })]).await;
        let moved = message_of(&e, "Order moved · leg a");
        assert!(moved.starts_with("Order moved · leg a\nBuy ") && moved.ends_with(" Yes @ 41¢ · $85"), "{moved}");
    }

    /// A cancel Polymarket doesn't confirm (the order still rests) is told
    /// in the usual shape: the leg's title line, then the order and the retry.
    #[tokio::test]
    async fn an_unconfirmed_cancel_is_told_in_the_usual_shape() {
        let (e, api, n) = setup(vec![leg_on_market("a")]);
        e.state.write().await.order_status.insert("a".into(), live("o1", dec!(0.2)));
        api.verify.lock().unwrap().push_back(Ok(false)); // still on the book
        let cancel = QuoteAction::Cancel { order_id: "o1".into(), reason: CancelReason::DepthDropped };
        run(&e, &api, &n, vec![d("a", cancel)]).await;
        assert_eq!(
            message_of(&e, "Cancel not confirmed"),
            "Cancel not confirmed · leg a\nOrder o1 is still live. Retrying every 30 s."
        );
        assert_eq!(kind_of(&e, "Cancel not confirmed"), on_market(AlertKind::Rejected));
    }

    /// A cancel decided after the order was already marked `Cancelling` (the
    /// pairing rule, an auto-pause) still tells the order's price.
    #[tokio::test]
    async fn a_cancel_of_an_order_already_cancelling_tells_its_price() {
        let (e, api, n) = setup(vec![leg_on_market("a")]);
        e.state.write().await.books.insert(TOKEN.into(), book_at(dec!(0.23), dec!(600)));
        run(&e, &api, &n, vec![d("a", QuoteAction::Place { price: dec!(0.20) })]).await;
        assert!(placer::begin_cancel(&mut *e.state.write().await, "a", "0xorder"));
        let pull = QuoteAction::Cancel { order_id: "0xorder".into(), reason: CancelReason::DepthDropped };
        run(&e, &api, &n, vec![d("a", pull)]).await;
        assert_eq!(outcome_and_price(&e, "Order cancelled · leg a"), (Some("Yes".into()), Some(dec!(0.2))));
    }

    /// A fill found by a pull's cancel is `Fill`, about the leg's market.
    #[tokio::test]
    async fn a_fill_alert_is_a_fill_about_its_market() {
        let (e, api, n) = setup(vec![leg_on_market("a")]);
        e.state.write().await.books.insert(TOKEN.into(), book_at(dec!(0.23), dec!(600)));
        run(&e, &api, &n, vec![d("a", QuoteAction::Place { price: dec!(0.20) })]).await;
        api.fill("0xorder");
        let pull = QuoteAction::Cancel { order_id: "0xorder".into(), reason: CancelReason::DepthDropped };
        run(&e, &api, &n, vec![d("a", pull)]).await;
        assert_eq!(kind_of(&e, "Order filled · leg a"), on_market(AlertKind::Fill));
    }

    /// An auto-pause and a pause are `Paused`, an expiry `Expired`, each about
    /// the leg's market.
    #[tokio::test]
    async fn pause_auto_pause_and_expiry_alerts_name_their_kind_and_market() {
        let (e, api, n) = setup(vec![leg_on_market("a"), leg_on_market("b")]);
        {
            let mut s = e.state.write().await;
            s.order_status.insert("a".into(), live("o1", dec!(0.2)));
            s.configs[0].paused = true;
        }
        let trip = QuoteAction::Deactivate { order_id: Some("o1".into()), reason: DeactivateReason::Volatility };
        run(&e, &api, &n, vec![d("a", trip)]).await;
        assert_eq!(kind_of(&e, "Auto-paused: price moved · leg a"), on_market(AlertKind::Paused));

        e.state.write().await.configs[1].paused = true;
        let pause = QuoteAction::Deactivate { order_id: None, reason: DeactivateReason::Paused };
        run(&e, &api, &n, vec![d("b", pause)]).await;
        assert_eq!(kind_of(&e, "Paused · leg b"), on_market(AlertKind::Paused));

        let (e, api, n) = expired().await;
        e.state.write().await.configs[0].condition_id = "0xAbC1".into();
        let decided = decide_now(&mut *e.state.write().await);
        run(&e, &api, &n, decided).await;
        assert_eq!(kind_of(&e, "Expired · leg a"), on_market(AlertKind::Expired));
    }

    /// A rejected placement is `Rejected`; the pause after the last rejection
    /// allowed is `Paused`. Both are about the leg's market.
    #[tokio::test]
    async fn a_rejection_and_the_pause_it_ends_in_name_their_kind_and_market() {
        let (e, api, n) = setup(vec![leg_on_market("a")]);
        {
            let mut s = e.state.write().await;
            s.books.insert(TOKEN.into(), book_at(dec!(0.23), dec!(600)));
            s.place_failures.insert("a".into(), crate::engine::ws_manager::MAX_PLACE_FAILURES - 1);
        }
        api.script(Err("invalid order size"));
        run(&e, &api, &n, vec![d("a", QuoteAction::Place { price: dec!(0.20) })]).await;
        assert!(e.state.read().await.configs[0].paused);
        assert_eq!(kind_of(&e, "Order placement failed"), on_market(AlertKind::Rejected));
        assert_eq!(kind_of(&e, "Auto-paused: orders rejected · leg a"), on_market(AlertKind::Paused));
    }
}

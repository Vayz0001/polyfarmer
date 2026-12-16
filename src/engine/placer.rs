//! Order placement shared by the WebSocket path and the timer path.
//!
//! Three things live here so both callers behave the same:
//!
//! * **Tick size.** Polymarket can change a market's tick size while the bot
//!   runs (e.g. 1¢ → 0.1¢). The saved config and the SDK's per-process tick
//!   cache can then disagree, and the SDK refuses prices the market accepts.
//!   Before each order we compare the two; on a mismatch we read the real tick
//!   from Polymarket, adopt it, and either place or re-quote. A tick change is
//!   never counted as a placement failure.
//! * **Backoff.** A failure delays the next attempt (2 s, 4 s, … up to a
//!   minute) instead of retrying on the next book update, so a burst of book
//!   events cannot use up the failure budget in milliseconds. An outage
//!   (network, timeout, 5xx, 429) only backs off and is never counted.
//! * **Pause after rejections.** After `MAX_PLACE_FAILURES` real rejections in
//!   a row the leg is paused and saved, with an alert giving the reason. A leg
//!   is never deleted by the engine.
//!
//! It also holds the cancel and auto-pause steps both callers share: a leg is
//! freed (back to Idle, so it may quote again) only once Polymarket confirms
//! its old order is gone, a leg whose order is found filled is paused instead
//! (it buys nothing until the owner resumes it), and an auto-pause is saved
//! under the state lock.

use std::collections::HashSet;
use std::future::Future;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use eyre::Result;
use rust_decimal::Decimal;
use tokio::sync::{OwnedRwLockWriteGuard, RwLock};
use tokio::time::Instant;
use tracing::{error, info, warn};

use crate::engine::alerts::{Alerter, LegAlert};
use crate::engine::executor::Executor;
use crate::engine::order_asset;
use crate::engine::pairing;
use crate::engine::user_feed;
use crate::engine::ws_manager::{AppState, PlacedOrder, MAX_PLACE_FAILURES};
use crate::storage::save_markets;
use crate::types::{AlertKind, AlertLevel, MarketConfig, OrderStatus};

/// First retry delay after a failed placement; doubles per failure.
const RETRY_BASE: Duration = Duration::from_secs(2);
/// Longest delay between attempts.
const RETRY_MAX: Duration = Duration::from_secs(60);

/// What Polymarket says became of one of our orders, from a cancel's answer
/// or a lookup (`Executor` reads it from Polymarket's words and statuses).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fate {
    /// It may still rest on the book: still live, or the answer was unclear.
    Open,
    /// Off the book: cancelled, or no such order. Whether part of it filled
    /// first can't be told from this.
    Gone,
    /// Off the book because it filled (MATCHED, "order already matched").
    Filled,
}

/// A bulk cancel's answer: of the orders sent, those that may still rest and
/// those that filled. Any other is confirmed off the book.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Bulk {
    /// Not confirmed gone: refused, or missing from Polymarket's answer.
    pub open: Vec<String>,
    /// Off the book because they filled; never also in `open`.
    pub filled: Vec<String>,
}

/// Still-open orders alone, none found filled.
impl From<Vec<String>> for Bulk {
    fn from(open: Vec<String>) -> Self {
        Self { open, filled: Vec::new() }
    }
}

/// The exchange calls placement needs. `Executor` is the real one; tests use a
/// fake so the whole flow (tick refresh, backoff, pause after rejections) runs offline.
pub trait OrderApi: Send + Sync + 'static {
    /// Tick size the order library will validate against (may be cached).
    fn sdk_tick(&self, token_id: &str) -> impl Future<Output = Result<Decimal>> + Send;
    /// Drop cached tick data and read the current tick from Polymarket.
    fn refresh_tick(&self, token_id: &str) -> impl Future<Output = Result<Decimal>> + Send;
    /// Learn whether the token's market takes token or position orders
    /// (`Executor::learn_asset`), before the placement's last check. The
    /// test fakes take every order alike: nothing to learn.
    fn learn_asset(&self, _token_id: &str) -> impl Future<Output = Result<()>> + Send {
        async { Ok(()) }
    }
    fn place_buy(&self, token_id: &str, price: Decimal, shares: Decimal)
        -> impl Future<Output = Result<String>> + Send;
    fn cancel(&self, order_id: &str) -> impl Future<Output = Result<Fate>> + Send;
    /// Cancel and, when the reply is ambiguous, check Polymarket: `Gone` or
    /// `Filled` once the order is confirmed off the book, `Open` while it
    /// still rests, `Err` when that could not be established.
    fn cancel_verified(&self, order_id: &str) -> impl Future<Output = Result<Fate>> + Send;
    /// Look an order up by its id, without cancelling it: `Gone` or `Filled`
    /// once Polymarket says it is off the book, `Open` while it rests, `Err`
    /// when that could not be established.
    fn order_gone(&self, order_id: &str) -> impl Future<Output = Result<Fate>> + Send;
    /// IDs of our open orders on one token (all pages).
    fn open_orders(&self, token_id: &str) -> impl Future<Output = Result<Vec<String>>> + Send;
    /// Cancel several orders: which are still open afterwards, and which filled.
    fn cancel_many(&self, order_ids: &[String]) -> impl Future<Output = Result<Bulk>> + Send;
}

impl OrderApi for Executor {
    fn sdk_tick(&self, token_id: &str) -> impl Future<Output = Result<Decimal>> + Send {
        Executor::sdk_tick(self, token_id)
    }
    fn refresh_tick(&self, token_id: &str) -> impl Future<Output = Result<Decimal>> + Send {
        Executor::refresh_tick(self, token_id)
    }
    fn learn_asset(&self, token_id: &str) -> impl Future<Output = Result<()>> + Send {
        Executor::learn_asset(self, token_id)
    }
    fn place_buy(
        &self,
        token_id: &str,
        price: Decimal,
        shares: Decimal,
    ) -> impl Future<Output = Result<String>> + Send {
        self.place_buy_order(token_id, price, shares)
    }
    fn cancel(&self, order_id: &str) -> impl Future<Output = Result<Fate>> + Send {
        self.cancel_order(order_id)
    }
    fn cancel_verified(&self, order_id: &str) -> impl Future<Output = Result<Fate>> + Send {
        self.cancel_order_verified(order_id)
    }
    fn order_gone(&self, order_id: &str) -> impl Future<Output = Result<Fate>> + Send {
        Executor::order_gone(self, order_id)
    }
    fn open_orders(&self, token_id: &str) -> impl Future<Output = Result<Vec<String>>> + Send {
        self.fetch_open_order_ids(token_id)
    }
    fn cancel_many(&self, order_ids: &[String]) -> impl Future<Output = Result<Bulk>> + Send {
        self.cancel_orders(order_ids)
    }
}

/// A cancel still unconfirmed after this long is retried by the 30 s timer.
/// Below the timer's period so each tick picks it up, above
/// `CANCEL_CONFIRM_TIMEOUT` so attempts never overlap.
pub const CANCEL_RETRY_AFTER: Duration = Duration::from_secs(25);
/// Upper bound on one confirmation attempt, shorter than the retry period so
/// retries never overlap.
const CANCEL_CONFIRM_TIMEOUT: Duration = Duration::from_secs(20);
/// Unconfirmed retries in a row before the user is alerted (once per order).
pub const CANCEL_ALERT_AFTER: u32 = 3;
/// After an unclear placement, wait this long before checking the market's open
/// orders, so an order that was accepted has time to show up.
const RECONCILE_AFTER_UNCLEAR: Duration = Duration::from_secs(2);

/// Check one market's open orders against what the legs track, and cancel any
/// that no leg tracks: an order from an unclear placement, an orphan whose
/// cancel failed, or a leftover of a removed leg. (The startup check does the
/// same for every farmed market.) Never touches a market while a placement on
/// it is in flight, so an order that is just landing isn't mistaken for a
/// stray one. Clears the market's "check before placing" mark once it's clean
/// (`checked_clean`), unless a placement there went unclear after the check
/// began. Then, with the market's check freed (so a slow lookup never holds
/// up the check after an unclear placement there), pauses a leg whose live
/// order the listing left out once Polymarket confirms that order gone
/// (`pause_gone`). Returns how many orders it cancelled.
pub async fn reconcile<A: OrderApi>(api: &A, state: &RwLock<AppState>, alerter: &Alerter, token: &str) -> usize {
    {
        let mut s = state.write().await;
        if s.heartbeat_paused || s.reconciling.contains_key(token) {
            return 0; // Polymarket unreachable, or already being checked
        }
        s.reconciling.insert(token.to_string(), Check::Covers);
    }
    let (cancelled, unlisted) = reconcile_inner(api, state, alerter, token).await;
    state.write().await.reconciling.remove(token);
    pause_gone(api, state, alerter, unlisted).await;
    cancelled
}

/// The check itself: how many stray orders it cancelled, and the live orders
/// (leg, order) its listing left out.
async fn reconcile_inner<A: OrderApi>(
    api: &A,
    state: &RwLock<AppState>,
    alerter: &Alerter,
    token: &str,
) -> (usize, Vec<(String, String)>) {
    let placing = |s: &AppState| {
        s.configs
            .iter()
            .any(|c| c.token_id == token && matches!(s.order_status.get(&c.id), Some(OrderStatus::Placing { .. })))
    };
    if placing(&*state.read().await) {
        return (0, Vec::new());
    }
    let open = match api.open_orders(token).await {
        Ok(ids) => ids,
        Err(e) => {
            warn!("Order check for token {}…: couldn't list open orders: {e}", token.get(..8).unwrap_or(token));
            return (0, Vec::new());
        }
    };
    // Decide under the lock, after listing: an order that became tracked
    // meanwhile is excluded; a placement started meanwhile defers the check.
    let (stray, unlisted, leg) = {
        let mut s = state.write().await;
        if placing(&s) {
            return (0, Vec::new());
        }
        // Live orders the listing leaves out: filled, cancelled by hand, or
        // just placed and not listed yet. Each is looked up by its id. One
        // being cancelled is left to its cancel's confirmation.
        let unlisted: Vec<(String, String)> = s
            .configs
            .iter()
            .filter(|c| c.token_id == token)
            .filter_map(|c| match s.order_status.get(&c.id) {
                Some(OrderStatus::Live { order_id, .. }) if !open.contains(order_id) => {
                    Some((c.id.clone(), order_id.clone()))
                }
                _ => None,
            })
            .collect();
        let tracked: std::collections::HashSet<&str> = s
            .configs
            .iter()
            .filter(|c| c.token_id == token)
            .filter_map(|c| match s.order_status.get(&c.id) {
                Some(OrderStatus::Live { order_id, .. } | OrderStatus::Cancelling { order_id, .. }) => {
                    Some(order_id.as_str())
                }
                _ => None,
            })
            .collect();
        let stray: Vec<String> = open.into_iter().filter(|id| !tracked.contains(id.as_str())).collect();
        if stray.is_empty() {
            checked_clean(&mut s, token);
        }
        let leg = s.configs.iter().find(|c| c.token_id == token).map_or_else(
            || LegAlert::unavailable(format!("token {}…", token.get(..8).unwrap_or(token)), None),
            LegAlert::from,
        );
        (stray, unlisted, leg)
    };
    let cancelled = if stray.is_empty() { 0 } else { cancel_strays(api, state, alerter, token, &stray, leg).await };
    (cancelled, unlisted)
}

/// Look up each live order the listing left out (leg, order). The leg of each
/// one Polymarket confirms gone (it filled, or was cancelled outside the bot)
/// is freed (Idle) and paused, saved under the same lock: it places nothing
/// until the owner resumes it. Only while the leg still holds that very
/// order, so a newer one is never dropped, and never while one of the bot's
/// own sweeps runs. A listing can lag an order just placed, so the listing
/// alone frees nothing; a lookup that finds the order resting, or that fails,
/// changes nothing (the next check asks again). One Polymarket says filled
/// (MATCHED) stops its leg as any fill does ([`pause_for_fill`]), sweep or
/// not: a sweep cancels orders, it never fills one.
async fn pause_gone<A: OrderApi>(
    api: &A,
    state: &RwLock<AppState>,
    alerter: &Alerter,
    unlisted: Vec<(String, String)>,
) {
    let looked = futures_util::future::join_all(unlisted.iter().map(|(_, order_id)| api.order_gone(order_id))).await;
    for ((config_id, order_id), looked) in unlisted.into_iter().zip(looked) {
        match looked {
            Ok(Fate::Gone) => {}
            Ok(Fate::Filled) => {
                pause_for_fill(state, alerter, &config_id, &order_id).await;
                continue;
            }
            Ok(Fate::Open) => {
                info!("Order {order_id} is not listed yet but rests on Polymarket — kept");
                continue;
            }
            Err(e) => {
                warn!("Order check: couldn't confirm whether unlisted order {order_id} is gone — kept: {e}");
                continue;
            }
        }
        let mut s = state.write().await;
        // The feed's drop, the heartbeat's loss and shutdown each cancel every
        // order while its leg still shows it live, then settle the legs
        // themselves: an order found cancelled now may be the bot's own doing.
        if s.feed_down || s.heartbeat_paused || s.stopping {
            continue;
        }
        let price = match s.order_status.get(&config_id) {
            Some(OrderStatus::Live { order_id: o, price }) if *o == order_id => *price,
            _ => continue, // moved on meanwhile (cancelled, replaced, removed)
        };
        s.order_status.insert(config_id.clone(), OrderStatus::Idle);
        let Some(cfg) = s.configs.iter_mut().find(|c| c.id == config_id) else { continue }; // removed: nothing to pause
        cfg.paused = true;
        let leg = LegAlert::from(&*cfg);
        let saved = save_markets(&s.markets_file, &s.configs);
        drop(s);
        warn!("Order {order_id} of leg {config_id} is gone from Polymarket (filled or cancelled) — leg paused");
        if let Err(e) = &saved {
            error!("Could not save the pause of '{}' after its order {order_id} was found gone: {e}", leg.label);
            leg.clone().unsaved_pause(alerter, e);
        }
        // Gone is cancelled or not found: a fill confirmed as one takes
        // `pause_for_fill` above. What is sure is the pause.
        let detail = format!(
            "Order {order_id} (BUY @ {}) is no longer on Polymarket: it filled, or was \
             cancelled outside Polyfarmer. A fill shows in Positions. The leg is paused: resume it from Farms \
             when ready.",
            cents(price)
        );
        leg.headed(alerter, AlertLevel::Warn, AlertKind::Paused, "Order missing: leg paused", detail);
    }
}

/// What [`stop_for_fill`] did, for its alert ([`report_fill`]).
pub struct FillStop {
    leg: LegAlert,
    /// The order's price, while `AppState::placed_orders` still has it.
    price: Option<Decimal>,
    /// The save of the pause; `None` when the leg was removed (nothing to pause).
    saved: Option<Result<()>>,
    /// An earlier fill of the same order was told already.
    again: bool,
}

/// Order `order_id` of leg `config_id` filled: stop the leg, under the
/// caller's lock. After a fill a leg buys nothing until the owner resumes
/// it, so it is paused and saved even if it has moved on to a newer order;
/// that order stays tracked, and the paused leg's next decision takes it
/// down. The leg is freed (Idle) only while it still holds this very order,
/// and the order's cancel retries end. The order was found filled whole
/// ([`Fill::Whole`]): stopped and reported once (`AppState::fills_seen`),
/// and only if no fill of it was recorded before. A path that learns of it
/// later, perhaps after a Resume, gets `None` and changes nothing else,
/// except that a pause whose save failed is saved now
/// ([`save_unsaved_fill_pause`]).
pub fn stop_for_fill(s: &mut AppState, config_id: &str, order_id: &str) -> Option<FillStop> {
    let holds = matches!(s.order_status.get(config_id),
        Some(OrderStatus::Live { order_id: o, .. } | OrderStatus::Cancelling { order_id: o, .. }) if o == order_id);
    if holds {
        s.order_status.insert(config_id.to_string(), OrderStatus::Idle);
    }
    if s.cancel_failures.get(config_id).is_some_and(|(o, _)| o == order_id) {
        s.cancel_failures.remove(config_id);
    }
    pause_leg(s, config_id, order_id, &Fill::Whole)
}

/// A report that one of our orders filled.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Fill {
    /// It matched in these trades (the user channel, a lookup): each one
    /// not recorded yet is a fill.
    Trades(Vec<String>),
    /// It filled and is off the book ("order already matched", MATCHED),
    /// with no trade named: a fill only if none of the order was recorded.
    Whole,
}

/// The fills recorded for one of our orders (`AppState::fills_seen`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OrderFills {
    trades: HashSet<String>,
    /// It was found filled whole before any trade of it was recorded: that
    /// report covered every trade of it, so a trade reported later is none.
    whole: bool,
}

impl OrderFills {
    /// Record `fill`: whether it is a fill not recorded yet.
    fn record(&mut self, fill: &Fill) -> bool {
        match fill {
            Fill::Whole => {
                let first = !self.whole && self.trades.is_empty();
                self.whole |= first;
                first
            }
            Fill::Trades(_) if self.whole => false,
            Fill::Trades(trades) => {
                let mut new = false;
                for t in trades {
                    new |= self.trades.insert(t.clone());
                }
                new
            }
        }
    }

    /// Found filled whole: nothing more of it can fill.
    pub fn whole(&self) -> bool {
        self.whole
    }

    /// Trade `trade` of it was recorded as a fill.
    pub fn has_trade(&self, trade: &str) -> bool {
        self.trades.contains(trade)
    }

    /// An order found filled whole, as a test sets one up.
    #[cfg(test)]
    pub fn filled_whole() -> Self {
        Self { trades: HashSet::new(), whole: true }
    }
}

/// Record `fill` of order `order_id` (`AppState::fills_seen`): whether it
/// is a fill not recorded yet, and whether an earlier fill of the order was.
fn record_fill(s: &mut AppState, order_id: &str, fill: &Fill) -> (bool, bool) {
    let fills = s.fills_seen.entry(order_id.to_string()).or_default();
    let again = !fills.trades.is_empty();
    (fills.record(fill), again)
}

/// The pause [`stop_for_fill`] makes, whatever the leg holds: once per fill
/// ([`record_fill`]), the leg paused and saved, even if it was resumed
/// since an earlier fill of the same order.
fn pause_leg(s: &mut AppState, config_id: &str, order_id: &str, fill: &Fill) -> Option<FillStop> {
    let (new, again) = record_fill(s, order_id, fill);
    if !new {
        save_unsaved_fill_pause(s, config_id);
        return None;
    }
    let price = s.placed_orders.get(order_id).map(|o| o.price);
    let Some(cfg) = s.configs.iter_mut().find(|c| c.id == config_id) else {
        return Some(FillStop { leg: LegAlert::unavailable(config_id, None), price, saved: None, again });
    };
    cfg.paused = true;
    let leg = LegAlert::from(&*cfg);
    let saved = (s.markets_writer)(&s.markets_file, &s.configs);
    if saved.is_ok() {
        s.fill_pause_unsaved.remove(config_id);
    } else {
        s.fill_pause_unsaved.insert(config_id.to_string());
    }
    Some(FillStop { leg, price, saved: Some(saved), again })
}

/// A fill is learned again for leg `config_id`, whose pause for a fill
/// couldn't be saved then (`AppState::fill_pause_unsaved`): save it now,
/// with no second alert, while the leg is still paused. Once resumed, the
/// Resume stands (it saved the leg unpaused and cleared the entry).
fn save_unsaved_fill_pause(s: &mut AppState, config_id: &str) {
    if !s.fill_pause_unsaved.contains(config_id) {
        return;
    }
    if !s.configs.iter().any(|c| c.id == config_id && c.paused) {
        s.fill_pause_unsaved.remove(config_id);
        return;
    }
    match (s.markets_writer)(&s.markets_file, &s.configs) {
        Ok(()) => {
            s.fill_pause_unsaved.remove(config_id);
            info!("Pause of leg {config_id} after its fill saved on a second try");
        }
        Err(e) => error!("Pause of leg {config_id} after its fill still could not be saved: {e}"),
    }
}

/// Tell the owner about the fill [`stop_for_fill`] stopped a leg for.
pub fn report_fill(alerter: &Alerter, order_id: &str, stop: FillStop) {
    let FillStop { leg, price, saved, again } = stop;
    let label = &leg.label;
    let at = price.map(|p| format!(" @ {}", cents(p))).unwrap_or_default();
    // A second fill of an order says so: the alert is not the same one twice.
    let filled = if again { "filled again" } else { "filled" };
    let Some(saved) = saved else {
        warn!("Order {order_id} of removed leg {label} {filled}");
        let detail = format!("BUY{at} {filled}.");
        let message = format!("Order filled · {label}: {detail}");
        leg.emit(alerter, AlertLevel::Warn, AlertKind::Fill, "Order filled", detail, message);
        return;
    };
    warn!("Order {order_id} of '{label}' {filled} — leg paused");
    if let Err(e) = &saved {
        error!("Could not save the pause of '{label}' after its order {order_id} filled: {e}");
        leg.clone().unsaved_pause(alerter, e);
    }
    let detail = format!("BUY{at} {filled}. The leg is paused: resume it when ready.");
    let message = format!("Order filled · {label}: {detail}");
    leg.emit(alerter, AlertLevel::Warn, AlertKind::Fill, "Order filled", detail, message);
}

/// The dashboard removed `leg`, taken from the leg before it went, while its
/// order `order_id` filled: no leg is left to pause. The fill is noted
/// (`AppState::fills_seen`), so it is reported once ([`report_fill`]); `None`
/// if it already was.
pub(crate) fn removed_leg_fill(s: &mut AppState, leg: LegAlert, order_id: &str) -> Option<FillStop> {
    let price = s.placed_orders.get(order_id).map(|o| o.price);
    let (new, again) = record_fill(s, order_id, &Fill::Whole);
    new.then_some(FillStop { leg, price, saved: None, again })
}

/// Leg `config_id`'s order `order_id` filled: stop the leg
/// ([`stop_for_fill`], under the state lock), then tell the owner.
pub async fn pause_for_fill(state: &RwLock<AppState>, alerter: &Alerter, config_id: &str, order_id: &str) {
    let stop = stop_for_fill(&mut *state.write().await, config_id, order_id);
    if let Some(stop) = stop {
        report_fill(alerter, order_id, stop);
    }
}

/// Leg `config_id`'s order `order_id` matched in `trades`, in part or in
/// full, as the user channel reports it (`engine::user_feed`): what is left
/// of it may still rest. Each trade not recorded yet is a fill, and stops
/// the leg as any fill does (paused, saved, one alert per fill: even a leg
/// resumed after an earlier fill of the same order), but the order stays
/// tracked: one the leg still holds live is claimed for cancelling and
/// taken down on its own task ([`cancel_deactivated`]: the leg is freed
/// once Polymarket confirms it off the book, the timer retries a cancel
/// left unconfirmed). That cancel goes out before markets.json is written,
/// so a slow disk never holds up pulling a resting order; the claim and the
/// pause are made under the same lock. A newer order the leg holds is left
/// to the paused leg's next decision, as after any fill.
pub async fn pause_for_match<A: OrderApi>(
    api: &Arc<A>,
    state: &Arc<RwLock<AppState>>,
    alerter: &Arc<Alerter>,
    config_id: &str,
    order_id: &str,
    trades: Vec<String>,
) {
    let stop = {
        let mut s = state.write().await;
        let live = matches!(s.order_status.get(config_id),
            Some(OrderStatus::Live { order_id: o, .. }) if o == order_id);
        if live && begin_cancel(&mut s, config_id, order_id) {
            let (api, state, alerter) = (Arc::clone(api), Arc::clone(state), Arc::clone(alerter));
            let (leg, order) = (config_id.to_string(), order_id.to_string());
            tokio::spawn(async move { cancel_deactivated(&*api, &state, &alerter, &leg, &order).await });
        }
        pause_leg(&mut s, config_id, order_id, &Fill::Trades(trades))
    };
    if let Some(stop) = stop {
        report_fill(alerter, order_id, stop);
    }
}

/// [`pause_for_fill`] for each order of `filled` (a bulk cancel's fills), on
/// the leg `owners` named when the cancel was sent. One no leg held then is
/// only logged: there is no leg to pause.
pub async fn pause_for_fills(
    state: &RwLock<AppState>,
    alerter: &Alerter,
    filled: &[String],
    owners: &std::collections::HashMap<String, String>,
) {
    for order_id in filled {
        match owners.get(order_id) {
            Some(config_id) => pause_for_fill(state, alerter, config_id, order_id).await,
            None => warn!("Order {order_id} filled, and no leg held it"),
        }
    }
}

/// Cancel `stray`, the orders on `token`'s market (named by `leg`, a leg on
/// it, in alerts) that no leg tracks, and clear the market's mark once they
/// are all confirmed gone (`checked_clean`). Returns how many it cancelled.
async fn cancel_strays<A: OrderApi>(
    api: &A,
    state: &RwLock<AppState>,
    alerter: &Alerter,
    token: &str,
    stray: &[String],
    leg: LegAlert,
) -> usize {
    let label = leg.label.clone();
    match api.cancel_many(stray).await {
        Ok(Bulk { open: still_open, filled }) => {
            if !filled.is_empty() {
                // No leg holds these, so there is no leg to pause.
                warn!("Order check on '{label}': untracked order(s) {filled:?} had filled");
            }
            let n = stray.len() - still_open.len();
            if n > 0 {
                let why =
                    "that no leg was tracking (from a placement that timed out, a failed cancel, or placed by hand).";
                // A fill among them is real money: it is told as a fill.
                let (kind, title, counts) = match filled.len() {
                    0 => (AlertKind::OrderCancelled, "Untracked orders cancelled", String::new()),
                    k => (AlertKind::Fill, "Order filled", format!(" {k} of them had already filled.")),
                };
                let message = format!("Cancelled {n} order(s) on '{label}' {why}{counts}");
                let detail = format!("Cancelled {n} order(s) {why}{counts}");
                leg.emit(alerter, AlertLevel::Warn, kind, title, detail, message);
            }
            if still_open.is_empty() {
                checked_clean(&mut *state.write().await, token);
            } else {
                warn!(
                    "Order check on '{label}': {} order(s) still open — retrying on the next check",
                    still_open.len()
                );
            }
            n
        }
        Err(e) => {
            warn!("Order check on '{label}': cancelling {} untracked order(s) failed: {e}", stray.len());
            0
        }
    }
}

/// A running open-orders check on one token (`AppState::reconciling`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Check {
    /// No placement on the token went unclear since the check began.
    Covers,
    /// A placement there went unclear after the check began: its listing may
    /// be from before that order landed, so the mark is left to a later check.
    Outdated,
}

/// A market's open orders were found clean: clear its "check before placing"
/// mark, if this check still covers every unclear placement there. Not once
/// shutting down: an order of the unclear placement that lands after this
/// listing has no later check to catch it, so the mark stays for shutdown to
/// report (`app::shut_down`).
fn checked_clean(s: &mut AppState, token: &str) {
    if !s.stopping && s.reconciling.get(token) == Some(&Check::Covers) {
        s.reconcile_tokens.remove(token);
    }
}

/// Placement outages in a row for one leg before the user is told (once).
const OUTAGE_ALERT_AFTER: u32 = 5;
/// After a first "not enough balance", wait this long and try once more: a fill
/// that is still settling can lock collateral for a few seconds.
pub const LOW_BALANCE_RETRY: Duration = Duration::from_secs(15);

/// Polymarket refused an order for lack of funds.
pub fn is_low_balance(msg: &str) -> bool {
    msg.to_ascii_lowercase().contains("not enough balance")
}

/// Handle "not enough balance" for a leg that is now Idle (the caller released
/// it). The first time: retry once after [`LOW_BALANCE_RETRY`]. If the leg's
/// next attempt is refused for funds again — however long depth or the
/// two-sided rule delayed it — pause the leg (saved), mark it for the dashboard
/// ("No balance") and alert once. Any other outcome in between (placed,
/// another error, an outage, pause/resume) starts over. `cost` is the order's dollar value, for the
/// message. Never counts as a placement failure.
pub async fn low_balance(state: &RwLock<AppState>, alerter: &Alerter, config_id: &str, cost: Decimal) -> Outcome {
    let mut s = state.write().await;
    // Keyed on the previous attempt, not on time: with a time window, a retry
    // held back past it counted as a fresh "first" refusal and the leg looped.
    let repeat = s.low_balance_since.contains_key(config_id);
    if !repeat {
        s.low_balance_since.insert(config_id.to_string(), std::time::Instant::now());
        s.place_retry_at.insert(config_id.to_string(), Instant::now() + LOW_BALANCE_RETRY);
        warn!("[{config_id}] not enough balance — retrying once in {}s", LOW_BALANCE_RETRY.as_secs());
        return Outcome::Settling;
    }
    s.low_balance_since.remove(config_id);
    s.place_retry_at.remove(config_id);
    let Some(cfg) = s.configs.iter_mut().find(|c| c.id == config_id) else { return Outcome::Superseded };
    cfg.paused = true;
    let leg = LegAlert::from(&*cfg);
    s.low_balance_paused.insert(config_id.to_string());
    let saved = save_markets(&s.markets_file, &s.configs);
    drop(s);
    if let Err(e) = &saved {
        error!("Could not save the pause of '{}' after not enough balance: {e}", leg.label);
    }
    let detail = format!(
        "Not enough balance on Polymarket for this order (about ${}). Add funds or lower the size, then Resume.",
        cost.round_dp(2)
    );
    leg.headed(alerter, AlertLevel::Warn, AlertKind::Paused, "Auto-paused: low balance", detail);
    Outcome::PausedNoBalance
}

/// Cancel `order_id` and wait (bounded) for Polymarket to confirm it off the
/// book (`Gone` or `Filled`). `Open` while it may still rest: still live, an
/// error, or no answer in time.
async fn confirmed_gone<A: OrderApi>(api: &A, order_id: &str) -> Fate {
    match tokio::time::timeout(CANCEL_CONFIRM_TIMEOUT, api.cancel_verified(order_id)).await {
        Ok(Ok(fate)) => fate,
        Ok(Err(_)) | Err(_) => Fate::Open,
    }
}

/// Free the leg (Idle) if it is still cancelling exactly `order_id`.
pub fn free_if_cancelling(s: &mut AppState, config_id: &str, order_id: &str) -> bool {
    let still = matches!(s.order_status.get(config_id),
        Some(OrderStatus::Cancelling { order_id: o, .. }) if o == order_id);
    if still {
        s.order_status.insert(config_id.to_string(), OrderStatus::Idle);
    }
    still
}

/// Cancel the order of a leg that was just paused, expired or auto-paused, or
/// that landed while the feed or the heartbeat was down (`run_place`).
/// The leg goes back to Idle only once the cancel is confirmed. If it can't be
/// confirmed the leg stays Cancelling and the timer retries it
/// ([`retry_stuck_cancel`]); freeing it anyway would let the quoter forget an
/// order that may still be resting while the leg shows as paused. An order
/// found filled stops the leg instead ([`pause_for_fill`]).
pub async fn cancel_deactivated<A: OrderApi>(
    api: &A,
    state: &RwLock<AppState>,
    alerter: &Alerter,
    config_id: &str,
    order_id: &str,
) {
    match confirmed_gone(api, order_id).await {
        Fate::Gone => {
            free_if_cancelling(&mut *state.write().await, config_id, order_id);
        }
        Fate::Filled => pause_for_fill(state, alerter, config_id, order_id).await,
        Fate::Open => warn!("Cancel of order {order_id} not confirmed — the timer will retry it"),
    }
}

/// Legs whose cancel has been unconfirmed for longer than
/// [`CANCEL_RETRY_AFTER`]. Each one's clock is restarted, which claims the
/// retry so the next timer tick doesn't start a second one while it runs.
pub fn claim_stuck_cancels(s: &mut AppState) -> Vec<(String, String)> {
    let mut stuck = Vec::new();
    for (config_id, status) in s.order_status.iter_mut() {
        if let OrderStatus::Cancelling { order_id, since } = status {
            if since.elapsed() > CANCEL_RETRY_AFTER {
                *since = std::time::Instant::now();
                stuck.push((config_id.clone(), order_id.clone()));
            }
        }
    }
    stuck
}

/// Retry a stuck cancel. Only a confirmed cancel frees the leg; otherwise it
/// stays Cancelling (no new order is placed for it) and, after
/// [`CANCEL_ALERT_AFTER`] tries, the user is told once. Resetting it without
/// confirmation could leave the old order resting beside a new one. An order
/// found filled stops the leg instead ([`pause_for_fill`]), with no "Cancel
/// confirmed": the leg can't quote again until it is resumed.
pub async fn retry_stuck_cancel<A: OrderApi>(
    api: &A,
    state: &RwLock<AppState>,
    alerter: &Alerter,
    config_id: &str,
    order_id: &str,
) -> StuckCancel {
    let fate = confirmed_gone(api, order_id).await;
    if fate == Fate::Filled {
        pause_for_fill(state, alerter, config_id, order_id).await;
        return StuckCancel::Settled;
    }
    let gone = fate == Fate::Gone;
    let mut s = state.write().await;
    let alerted_before = matches!(s.cancel_failures.get(config_id),
        Some((o, n)) if o == order_id && *n >= CANCEL_ALERT_AFTER);
    if gone {
        s.cancel_failures.remove(config_id);
        // A leg still Live with this same (now cancelled) order is freed too,
        // or it would show a live order that no longer exists.
        let restored_live = matches!(s.order_status.get(config_id),
            Some(OrderStatus::Live { order_id: o, .. }) if o == order_id);
        if restored_live {
            s.order_status.insert(config_id.to_string(), OrderStatus::Idle);
        }
        let freed = free_if_cancelling(&mut s, config_id, order_id) || restored_live;
        let leg = (freed && alerted_before).then(|| LegAlert::find(&s.configs, config_id, ""));
        drop(s);
        info!("Cancel of order {order_id} confirmed on retry");
        if let Some(leg) = leg {
            // Resolves the "Cancel not confirmed" told before.
            leg.resolved(alerter, AlertKind::OrderCancelled, "Cancel confirmed", "The leg can place orders again.");
        }
        return if freed { StuckCancel::Freed } else { StuckCancel::Settled };
    }
    let still = matches!(s.order_status.get(config_id),
        Some(OrderStatus::Cancelling { order_id: o, .. }) if o == order_id);
    if !still {
        return StuckCancel::Unconfirmed; // resolved elsewhere (reconnect, removal) meanwhile
    }
    if s.heartbeat_paused {
        // Polymarket is unreachable and the user already has the heartbeat
        // alert: keep retrying, but don't count tries or add an alert per leg.
        return StuckCancel::Unconfirmed;
    }
    let tries = match s.cancel_failures.get_mut(config_id) {
        Some((o, n)) if o == order_id => {
            *n += 1;
            *n
        }
        _ => {
            s.cancel_failures.insert(config_id.to_string(), (order_id.to_string(), 1));
            1
        }
    };
    let leg = (tries == CANCEL_ALERT_AFTER).then(|| LegAlert::find(&s.configs, config_id, ""));
    drop(s);
    warn!("Cancel of order {order_id} still unconfirmed (try {tries}) — leg held until it is");
    if let Some(leg) = leg {
        let detail = format!(
            "Order {order_id} may still be resting on Polymarket. Polyfarmer keeps retrying and won't place a \
             new order for this leg until the old one is confirmed gone — check it on Polymarket."
        );
        leg.headed(alerter, AlertLevel::Error, AlertKind::Rejected, "Cancel not confirmed", detail);
    }
    StuckCancel::Unconfirmed
}

/// What a retry of a stuck cancel ([`retry_stuck_cancel`]) found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StuckCancel {
    /// Confirmed gone, and the retry freed the leg (Idle): it may quote again.
    Freed,
    /// Off the book, but no leg freed to quote: filled (the leg is paused),
    /// or the leg had already moved on.
    Settled,
    /// Not confirmed: a leg still cancelling it stays Cancelling.
    Unconfirmed,
}

/// [`retry_stuck_cancel`], as whether the order is confirmed off the book.
#[cfg(test)]
pub async fn confirm_stuck_cancel<A: OrderApi>(
    api: &A,
    state: &RwLock<AppState>,
    alerter: &Alerter,
    config_id: &str,
    order_id: &str,
) -> bool {
    retry_stuck_cancel(api, state, alerter, config_id, order_id).await != StuckCancel::Unconfirmed
}

/// Cancel an order placed after its leg `config_id` moved on (the "orphan" of
/// a Replace or placement that lost a race), and alert if Polymarket doesn't
/// confirm it. One found filled stops the leg ([`pause_for_fill`]): it was
/// the leg's BUY all the same.
pub async fn cancel_orphan<A: OrderApi>(
    api: &A,
    state: &RwLock<AppState>,
    alerter: &Alerter,
    config_id: &str,
    order_id: &str,
) {
    warn!("Cancelling orphan order {order_id}");
    match confirmed_gone(api, order_id).await {
        Fate::Gone => {}
        Fate::Filled => pause_for_fill(state, alerter, config_id, order_id).await,
        Fate::Open => {
            error!("Could not confirm cancel of orphan order {order_id}");
            let leg = LegAlert::find(&state.read().await.configs, config_id, "");
            leg.headed(
                alerter, AlertLevel::Error, AlertKind::Rejected, "Cancel not confirmed",
                format!("Order {order_id} was placed while the market was being changed. Check your open orders on Polymarket."),
            );
        }
    }
}

/// Save the pause of a leg whose volatility trip was decided (the decision
/// step, `pairing::decide`, pauses it under its lock): `markets.json` is
/// written while still holding the write lock, so the saved list always
/// includes the pause and a leg removed meanwhile is never brought back by
/// this save. A leg resumed since is neither paused again nor saved: that
/// would undo the Resume and the benchmark it restarted. Returns the leg's
/// label and the save result, or `None` if the leg no longer exists or was
/// resumed. The write runs on a blocking thread, so a cancel the caller
/// dispatched just before (`runner::deactivate`) goes out while it runs.
pub async fn auto_pause(state: &Arc<RwLock<AppState>>, config_id: &str) -> Option<(String, Result<()>)> {
    let s = Arc::clone(state).write_owned().await;
    let cfg = s.configs.iter().find(|c| c.id == config_id).filter(|c| c.paused)?;
    let label = cfg.label.clone();
    Some((label, save_held(s).await))
}

/// Write `markets.json` from `s` on a blocking thread, keeping the write lock
/// until it is written: no change can land between taking the list and
/// writing it, so an older list never lands over a newer one.
pub async fn save_held(s: OwnedRwLockWriteGuard<AppState>) -> Result<()> {
    tokio::task::spawn_blocking(move || (s.markets_writer)(&s.markets_file, &s.configs))
        .await
        .unwrap_or_else(|e| Err(eyre::eyre!("the save did not finish: {e}")))
}

/// Delay before the next attempt after `failures` consecutive failures.
pub fn retry_delay(failures: u32) -> Duration {
    let shift = failures.saturating_sub(1).min(16);
    RETRY_BASE.saturating_mul(1u32 << shift).min(RETRY_MAX)
}

/// `price` is a whole number of ticks.
pub fn aligned(price: Decimal, tick: Decimal) -> bool {
    tick > Decimal::ZERO && (price % tick).is_zero()
}

/// Claim the placement slot for a leg: it must be Idle, the heartbeat healthy
/// and any retry delay over. Marks it `Placing` so concurrent events do not
/// place twice, records what it sends (`AppState::placing_usd`), and returns
/// the attempt id that now owns it.
pub fn begin_place(s: &mut AppState, config_id: &str, price: Decimal, now: Instant) -> Option<u64> {
    // Re-check the leg itself at claim time: the decision may be a moment old,
    // and the leg paused (dashboard, auto-pause, "No balance"), expired or
    // removed since. Placing then would put an order on a stopped leg, and a
    // removed leg would be left with a "Placing" status nothing clears.
    let c = placeable(s, config_id)?;
    // A placement on this market went unclear: its open orders are checked first.
    if s.reconcile_tokens.contains(&c.token_id) {
        return None;
    }
    let size = c.order_size;
    if s.place_retry_at.get(config_id).is_some_and(|at| now < *at) {
        return None;
    }
    let status = s.order_status.entry(config_id.to_string()).or_default();
    if *status != OrderStatus::Idle {
        return None;
    }
    *status = OrderStatus::Placing { price };
    // Counted as ours until it lands (`pairing::own_orders`). `run_place`
    // sizes the order the same way, from the size the claim reads here. One
    // that can't be sized is never sent (`run_place` frees the leg and logs
    // why): it puts nothing in the book.
    let sent = sized(size, price).map_or(Decimal::ZERO, |(_, usd)| usd);
    s.placing_usd.insert(config_id.to_string(), sent);
    s.next_attempt = s.next_attempt.wrapping_add(1);
    let attempt = s.next_attempt;
    s.place_attempt.insert(config_id.to_string(), attempt);
    Some(attempt)
}

/// What an order of `order_size` USD at `price` is sent as: its shares
/// (`Executor::shares_from_usd`, two decimals) and the USD they come to.
/// `Err` when that can't be worked out (a price of zero or less, or a size
/// too large for the arithmetic): such an order is never sent.
fn sized(order_size: Decimal, price: Decimal) -> Result<(Decimal, Decimal)> {
    let shares = Executor::shares_from_usd(order_size, price)?;
    let usd = price
        .checked_mul(shares)
        .ok_or_else(|| eyre::eyre!("Cannot size the order: {shares} shares at price {price} is too large"))?;
    Ok((shares, usd))
}

/// The leg, if nothing stops it placing now: the heartbeat and the market
/// feed are up, the bot isn't shutting down, and the leg exists and isn't
/// paused, expired or stopped for lack of funds.
fn placeable<'a>(s: &'a AppState, config_id: &str) -> Option<&'a MarketConfig> {
    if s.heartbeat_paused || s.feed_down || s.stopping {
        return None;
    }
    let c = s.configs.iter().find(|c| c.id == config_id)?;
    let stopped = c.paused || c.expires_at <= chrono::Utc::now() || s.low_balance_paused.contains(config_id);
    (!stopped).then_some(c)
}

/// Other people's money ahead of a BUY at `price` on `token_id`'s book as it
/// is now is at least the leg's minimum: the bids above `price` up to the
/// best bid, our own orders left out (`pairing::own_orders`), as the quoter
/// counts it. A leg with no minimum needs nothing ahead and always passes;
/// with one, a book with no best bid shows nothing ahead. Depth only: the
/// claim (`pairing::place_stands`) decided the rest, and deciding again here
/// would see the leg Placing and hold.
fn depth_ahead_holds(s: &AppState, config_id: &str, token_id: &str, price: Decimal) -> bool {
    let Some(c) = s.configs.iter().find(|c| c.id == config_id) else { return false };
    if c.min_depth_between <= Decimal::ZERO {
        return true;
    }
    let Some(book) = s.books.get(token_id) else { return false };
    let Some(best_bid) = book.best_bid else { return false };
    book.others_depth_between(price, best_bid, &pairing::own_orders(s, token_id)) >= c.min_depth_between
}

/// One placement call counted in `AppState::placements_in_flight` for as long
/// as it lives. Dropped however the call ends: a reply, an error, a timeout,
/// or its task cancelled or unwinding from a panic.
pub struct InFlight(Arc<AtomicUsize>);

impl InFlight {
    /// Count a placement call now. Taken under the lock that claims the leg
    /// ([`begin_place`]), so no status change can hide the call from shutdown.
    pub fn start(s: &AppState) -> Self {
        s.placements_in_flight.fetch_add(1, Ordering::SeqCst);
        Self(Arc::clone(&s.placements_in_flight))
    }
}

impl Drop for InFlight {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Claim a leg's order for cancelling: only while the leg still holds that very
/// order (`Live` with this id, or already `Cancelling` it — the two-sided rule
/// and auto-pause mark it at decision time). Anything else means the state moved
/// on between the decision and now (a replace put up a new order, the leg was
/// removed…); then nothing is touched and the caller does nothing, so a newer
/// order is never overwritten and left untracked.
pub fn begin_cancel(s: &mut AppState, config_id: &str, order_id: &str) -> bool {
    match s.order_status.get(config_id) {
        Some(OrderStatus::Live { order_id: oid, .. }) if oid == order_id => {
            s.order_status.insert(
                config_id.to_string(),
                OrderStatus::Cancelling { order_id: order_id.to_string(), since: std::time::Instant::now() },
            );
            true
        }
        Some(OrderStatus::Cancelling { order_id: oid, .. }) => oid == order_id,
        _ => false,
    }
}

/// A paused, expired or edited leg that had no order when it was evaluated:
/// settle what it holds. If a placement finished in the meantime, its order is
/// claimed for cancelling and returned (marking it Idle would leave it
/// resting, untracked). A placement still in flight is called off
/// (`AppState::cancel_on_landing`) and keeps the leg: its BUY may be on its
/// way, and a freed leg would place a second one beside it. `run_place` then
/// sends nothing if this comes before its last check before sending, and
/// otherwise cancels the order it gets back; the leg is freed once
/// Polymarket confirms that order gone.
pub fn settle_unplaced(s: &mut AppState, config_id: &str) -> Option<String> {
    match s.order_status.get(config_id) {
        Some(OrderStatus::Placing { .. }) => {
            s.cancel_on_landing.insert(config_id.to_string());
            None
        }
        Some(OrderStatus::Live { order_id, .. }) => {
            let oid = order_id.clone();
            begin_cancel(s, config_id, &oid).then_some(oid)
        }
        _ => None,
    }
}

/// This attempt still owns the leg: it is `Placing` and nobody re-claimed it.
fn owns(s: &AppState, config_id: &str, attempt: u64) -> bool {
    matches!(s.order_status.get(config_id), Some(OrderStatus::Placing { .. }))
        && s.place_attempt.get(config_id) == Some(&attempt)
}

/// Back to Idle if this attempt still owns the leg. Returns whether how it
/// ended is the leg's to count (a failure, a backoff, a balance check): not
/// when it lost the leg, nor when it was called off
/// (`AppState::cancel_on_landing`), which frees the leg all the same.
fn release(s: &mut AppState, config_id: &str, attempt: u64) -> bool {
    if !owns(s, config_id, attempt) {
        return false;
    }
    s.order_status.insert(config_id.to_string(), OrderStatus::Idle);
    s.place_attempt.remove(config_id);
    s.placing_usd.remove(config_id);
    !s.cancel_on_landing.remove(config_id)
}

/// Adopt a new tick size for every leg on `token_id`: update memory, then save.
/// Returns the labels of the legs that changed. Memory is the source of truth:
/// if the save fails, the next start reads the old tick and corrects it again.
pub async fn apply_tick_change(
    state: &Arc<RwLock<AppState>>,
    alerter: &Alerter,
    token_id: &str,
    new_tick: Decimal,
) -> Vec<String> {
    let changed = {
        let mut s = state.write().await;
        let market = s.configs.iter().find(|c| c.token_id == token_id).map(|c| c.condition_id.clone());
        let mut changed = Vec::new();
        for c in s.configs.iter_mut().filter(|c| c.token_id == token_id && c.tick_size != new_tick) {
            let mut leg = LegAlert::from(&*c);
            if leg.market != market {
                leg.market.clone_from(&market);
            }
            changed.push((format!("{} ({} → {})", c.label, cents(c.tick_size), cents(new_tick)), leg));
            c.tick_size = new_tick;
        }
        if changed.is_empty() {
            return Vec::new();
        }
        // Save while still holding the lock, so this snapshot can never be
        // written after a newer change (e.g. a removal) and undo it. Tick
        // changes are rare and the file is small.
        if let Err(e) = save_markets(&s.markets_file, &s.configs) {
            error!("Tick size updated in memory but saving markets failed: {e}");
        }
        changed
    };
    changed
        .into_iter()
        .map(|(c, leg)| {
            info!("Tick size changed · {c}");
            let message = format!("Tick size changed · {c}. Prices now follow the new tick.");
            let detail =
                format!("{} — prices now follow the new tick.", c.strip_prefix(&leg.label).unwrap_or(&c).trim());
            leg.emit(alerter, AlertLevel::Info, AlertKind::Other, "Tick size changed", detail, message);
            c
        })
        .collect()
}

fn cents(tick: Decimal) -> String {
    format!("{}¢", (tick * Decimal::ONE_HUNDRED).normalize())
}

fn mentions_tick(err: &str) -> bool {
    let e = err.to_ascii_lowercase();
    e.contains("tick size") || e.contains("tick_size")
}

/// What one attempt ended in (returned for tests and logs).
#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    Placed,
    /// The tick changed and the price no longer fits: re-quote, no failure.
    Requote,
    /// Not enough balance for the first time: one retry after
    /// [`LOW_BALANCE_RETRY`] (collateral may be locked by a settling fill), no failure.
    Settling,
    /// Not enough balance again: the leg was paused and the user told.
    PausedNoBalance,
    Failed {
        failures: u32,
    },
    /// Rejected [`MAX_PLACE_FAILURES`] times in a row: the leg was paused.
    PausedAfterRejections,
    /// A network/Polymarket outage, not counted as a failure.
    Outage {
        tries: u32,
    },
    /// The placement was called off (pause, edit, remove, reconnect) or lost
    /// its slot while it ran, or the last check before sending found placing
    /// stopped for the leg, its market waiting on an open-orders check, or no
    /// book for its token. Also an order that landed after it was called off,
    /// or while the feed or the heartbeat was down: it is cancelled at once.
    Superseded,
    /// The last check before sending found less depth ahead than the leg's
    /// minimum ([`depth_ahead_holds`]): the book thinned while the tick or
    /// market read was out. Nothing was sent and the leg is free, with no
    /// failure counted; the runner nudges the engine to quote it again.
    DepthGone,
}

/// Result of making the order library and the config agree on the tick.
#[derive(Debug, PartialEq, Eq)]
pub enum TickCheck {
    /// The price is valid for the current tick: go ahead.
    Ok,
    /// The tick changed and the price no longer fits it: quote again.
    Requote,
    /// The tick could not be read.
    Error(String),
}

/// Compare the order library's tick with the config's. Only on a mismatch,
/// read the real tick from Polymarket, adopt it, and say whether `price`
/// still fits. Costs no request when they agree (the library's value is cached).
pub async fn check_tick<A: OrderApi>(
    api: &A,
    state: &Arc<RwLock<AppState>>,
    alerter: &Alerter,
    token_id: &str,
    cfg_tick: Decimal,
    price: Decimal,
) -> TickCheck {
    match api.sdk_tick(token_id).await {
        Ok(sdk) if sdk == cfg_tick => TickCheck::Ok,
        Ok(sdk) => {
            warn!("Tick mismatch on {token_id}: order library {sdk}, config {cfg_tick}; reading the current tick");
            match api.refresh_tick(token_id).await {
                Ok(real) => {
                    if real != cfg_tick {
                        apply_tick_change(state, alerter, token_id, real).await;
                    }
                    if aligned(price, real) {
                        TickCheck::Ok
                    } else {
                        TickCheck::Requote
                    }
                }
                Err(e) => TickCheck::Error(format!("could not read tick size: {e}")),
            }
        }
        Err(e) => TickCheck::Error(format!("could not read tick size: {e}")),
    }
}

/// Place one order for a leg that `begin_place` has claimed with `attempt`.
#[allow(clippy::too_many_arguments)]
pub async fn run_place<A: OrderApi>(
    api: Arc<A>,
    state: Arc<RwLock<AppState>>,
    alerter: Arc<Alerter>,
    config_id: String,
    attempt: u64,
    token_id: String,
    order_size: Decimal,
    price: Decimal,
    cfg_tick: Decimal,
) -> Outcome {
    // 1. Make sure the order library and the config agree on the tick.
    match check_tick(&*api, &state, &alerter, &token_id, cfg_tick, price).await {
        TickCheck::Ok => {}
        TickCheck::Requote => {
            let mut s = state.write().await;
            return if release(&mut s, &config_id, attempt) { Outcome::Requote } else { Outcome::Superseded };
        }
        TickCheck::Error(msg) => return fail(&state, &alerter, &config_id, attempt, msg, None).await,
    }

    // 2. Learn whether the market takes token or position orders (read once
    //    per token), before the last check below: the read can be slow too.
    //    A failed read sent nothing: an outage, as for the tick.
    if let Err(e) = api.learn_asset(&token_id).await {
        return fail(&state, &alerter, &config_id, attempt, e.to_string(), None).await;
    }

    // 3. Place.
    let (shares, sent_usd) = match sized(order_size, price) {
        Ok(s) => s,
        Err(e) => {
            error!("Place at {price} for leg {config_id} not sent: {e}");
            let mut s = state.write().await;
            release(&mut s, &config_id, attempt);
            return Outcome::Superseded;
        }
    };
    // The last check before the order is sent: still ours and still allowed.
    // The tick and market reads can be slow, and meanwhile the leg may have
    // been paused, edited, removed or claimed again, or the bot lost the
    // heartbeat or the feed, or began shutting down. Sent anyway, the order
    // would be cancelled when it lands or rest on a stopped leg. A placement
    // on this market that went unclear meanwhile holds it, as at the claim,
    // until its open orders are checked. So does a token with no book: the
    // feed dropped and came back during a read (a bulk cancel with no answer
    // keeps the slot), and the price was checked against the book from before
    // the drop. Nothing is awaited between this and `place_buy`. After it
    // (while the order library builds, signs and sends the order) only a
    // call-off or a lost slot counts: the order that comes back is then
    // cancelled (below). A feed drop doesn't call it off by itself; the bulk
    // cancel run at the disconnect, before reconnecting, does once Polymarket
    // answers. An order that comes back while the feed or the heartbeat is
    // down is tracked and cancelled at once (below). The book may also have
    // thinned during the reads, while the quoter held the Placing leg: an
    // order with less depth ahead than the leg's minimum is not sent, and the
    // leg is freed to be quoted again from the book as it is now.
    {
        let mut s = state.write().await;
        let refused = if !owns(&s, &config_id, attempt) {
            Some("it lost the slot (leg released or claimed again)")
        } else if placeable(&s, &config_id).is_none() {
            Some("placing stopped (paused, expired, removed, heartbeat, feed, shutting down or low balance)")
        } else if s.cancel_on_landing.contains(&config_id) {
            Some("it was called off (edited, or the feed dropped)")
        } else if s.reconcile_tokens.contains(&token_id) {
            Some("its market waits on an open-orders check")
        } else if !s.books.contains_key(&token_id) {
            Some("no book for its token")
        } else {
            None
        };
        if let Some(why) = refused {
            info!("Place at {price} for leg {config_id} not sent: {why}");
            release(&mut s, &config_id, attempt);
            return Outcome::Superseded;
        }
        if !depth_ahead_holds(&s, &config_id, &token_id, price) {
            info!("Place at {price} for leg {config_id} not sent: depth ahead fell below the minimum while it waited");
            release(&mut s, &config_id, attempt);
            return Outcome::DepthGone;
        }
    }
    match api.place_buy(&token_id, price, shares).await {
        Ok(order_id) => {
            let mut s = state.write().await;
            let still_ours = owns(&s, &config_id, attempt)
                && matches!(s.order_status.get(&config_id), Some(OrderStatus::Placing { price: p }) if *p == price);
            // A fill the user channel reported before this reply gave us the
            // order's id stops the leg now, and the order comes down.
            let early = user_feed::note_order(&mut s, &order_id, &config_id, Instant::now());
            if !still_ours {
                let stop = early.and_then(|trades| pause_leg(&mut s, &config_id, &order_id, &Fill::Trades(trades)));
                drop(s);
                if let Some(stop) = stop {
                    report_fill(&alerter, &order_id, stop);
                }
                warn!("State changed during placement — cancelling orphan {order_id}");
                // Verified (checks Polymarket on an ambiguous reply), one alert text.
                cancel_orphan(&*api, &state, &alerter, &config_id, &order_id).await;
                return Outcome::Superseded;
            }
            s.placed_orders.insert(order_id.clone(), PlacedOrder { token_id, price, usd: sent_usd, released_at: None });
            let filled_first = early.is_some();
            let stop = early.and_then(|trades| pause_leg(&mut s, &config_id, &order_id, &Fill::Trades(trades)));
            // Called off while the order was on its way (paused, edited,
            // removed...), or the feed dropped or the heartbeat was lost
            // meanwhile, and their sweep takes our orders down: nothing can
            // check this one now (no book, or Polymarket unreachable). Either
            // way it comes down. Only a confirmed cancel frees the leg; until
            // then the timer retries it (`retry_stuck_cancel`).
            let called_off = s.cancel_on_landing.remove(&config_id);
            let feed_lost = s.feed_down || s.heartbeat_paused;
            let pull = called_off || feed_lost || filled_first;
            let status = if pull {
                OrderStatus::Cancelling { order_id: order_id.clone(), since: std::time::Instant::now() }
            } else {
                OrderStatus::Live { order_id: order_id.clone(), price }
            };
            s.order_status.insert(config_id.clone(), status);
            s.place_attempt.remove(&config_id);
            s.placing_usd.remove(&config_id);
            s.place_failures.remove(&config_id);
            s.place_retry_at.remove(&config_id);
            s.low_balance_since.remove(&config_id);
            s.place_outage.remove(&config_id);
            let replaced = s.repegging.remove(&config_id);
            if pull {
                let leg = feed_lost.then(|| LegAlert::find(&s.configs, &config_id, &config_id));
                drop(s);
                if let Some(stop) = stop {
                    report_fill(&alerter, &order_id, stop);
                }
                if let Some(leg) = leg {
                    warn!("Order {order_id} landed while the feed or the heartbeat was down — cancelling it");
                    // Its cancel isn't confirmed yet: an order event, not a cancel.
                    leg.headed(
                        &alerter,
                        AlertLevel::Warn,
                        AlertKind::OrderPlaced,
                        "Cancelling order",
                        "It reached Polymarket after the price feed was lost or the heartbeat was lost, while every \
                         order is being cancelled. Cancelling it.",
                    );
                } else if called_off {
                    info!("Order {order_id} landed after its placement was called off — cancelling it");
                }
                cancel_deactivated(&*api, &state, &alerter, &config_id, &order_id).await;
                return Outcome::Superseded;
            }
            let leg = LegAlert::find(&s.configs, &config_id, &config_id);
            drop(s);
            let title = if replaced { "Order moved" } else { "Order placed" };
            let detail = format!("Buy {shares} {} @ {} · ${order_size}", leg.side(), cents(price));
            leg.priced(Some(price)).headed(&alerter, AlertLevel::Info, AlertKind::OrderPlaced, title, detail);
            Outcome::Placed
        }
        Err(e) => {
            let msg = e.to_string();
            // A network error, timeout or 5xx may come after the order reached
            // Polymarket. Check that market's open orders before any leg there
            // places again, so an order that did land isn't left untracked
            // beside a second one. Not when the market's kind couldn't be
            // learned: that fails before an order is built.
            if is_transient(&msg) && order_asset::lookup_failure(&msg).is_none() {
                {
                    let mut s = state.write().await;
                    s.reconcile_tokens.insert(token_id.clone());
                    if let Some(check) = s.reconciling.get_mut(&token_id) {
                        *check = Check::Outdated;
                    }
                }
                let (api, state, alerter, token) =
                    (Arc::clone(&api), Arc::clone(&state), Arc::clone(&alerter), token_id.clone());
                tokio::spawn(async move {
                    tokio::time::sleep(RECONCILE_AFTER_UNCLEAR).await;
                    reconcile(&*api, &state, &alerter, &token).await;
                });
            }
            // Not enough funds (or collateral briefly locked by a settling fill):
            // retry once, then pause the leg and say so. Never a "failure".
            if is_low_balance(&msg) {
                let released = {
                    let mut s = state.write().await;
                    release(&mut s, &config_id, attempt)
                };
                return if released {
                    low_balance(&state, &alerter, &config_id, shares * price).await
                } else {
                    Outcome::Superseded
                };
            }
            // The exchange rejected the price over the tick: re-read it once.
            if mentions_tick(&msg) {
                if let Ok(real) = api.refresh_tick(&token_id).await {
                    if real != cfg_tick {
                        apply_tick_change(&state, &alerter, &token_id, real).await;
                        let mut s = state.write().await;
                        return if release(&mut s, &config_id, attempt) {
                            Outcome::Requote
                        } else {
                            Outcome::Superseded
                        };
                    }
                }
            }
            fail(&state, &alerter, &config_id, attempt, msg, Some(shares)).await
        }
    }
}

/// The most characters of an error shown to the owner; the log keeps it all.
const MAX_SHOWN: usize = 300;
/// Hex digits after `0x` from which a run is an order hash (they have 64),
/// not a short id or a number in Polymarket's words.
const MIN_HASH_DIGITS: usize = 32;
/// Said when an answer is a web page or other markup.
const UNREADABLE: &str = "Polymarket's answer couldn't be read";

/// `msg` for the owner to read, by one policy whatever its source: order
/// hashes dropped, whitespace and line breaks folded to single spaces, at
/// most [`MAX_SHOWN`] characters, and never markup. An SDK HTTP error
/// ("Status: error(400 Bad Request) making POST call to /order with {json}")
/// becomes what Polymarket said: the JSON's "error" text or a plain answer,
/// else the status alone. That SDK error must run to the end of `msg`; text
/// before it is kept, under the same policy. Classification
/// ([`is_transient`], [`is_too_small`]) reads the raw text, and the logs keep it.
pub fn readable_error(msg: &str) -> String {
    let text = match sdk_status_error(msg) {
        Some((lead, status, body)) => {
            let said = match serde_json::from_str::<ErrorBody>(body) {
                Ok(ErrorBody { error }) => error,
                Err(_) if body.starts_with(['{', '[']) => None,
                Err(_) => Some(body.to_string()),
            };
            let said = said.filter(|s| !is_markup(s) && !without_order_hashes(s).trim().is_empty());
            format!("{lead}{}", said.unwrap_or_else(|| format!("Polymarket returned an error ({status})")))
        }
        None => msg.to_string(),
    };
    shown(&text).unwrap_or_else(|| UNREADABLE.to_string())
}

/// The text before an SDK HTTP error, its status, and the body it quotes.
fn sdk_status_error(msg: &str) -> Option<(&str, &str, &str)> {
    let (before, rest) = msg.split_once("error(")?;
    let (status, call) = rest.split_once(") making ")?;
    let body = call.split_once(" with ").map_or("", |(_, body)| body).trim();
    Some((before.strip_suffix("Status: ").unwrap_or(before), status, body))
}

/// Polymarket's JSON error body. Read into this struct, not a
/// `serde_json::Value`: parsing a `Value` from untrusted text can overflow the
/// stack in serde_json before 1.0.157 (RUSTSEC-2026-0650).
#[derive(serde::Deserialize)]
struct ErrorBody {
    error: Option<String>,
}

/// `said` as the owner sees it ([`readable_error`]'s policy), or `None` when
/// it is markup.
fn shown(said: &str) -> Option<String> {
    if is_markup(said) {
        return None;
    }
    let text = without_order_hashes(said).split_whitespace().collect::<Vec<_>>().join(" ");
    Some(match text.char_indices().nth(MAX_SHOWN) {
        Some(_) => format!("{}…", text.chars().take(MAX_SHOWN - 1).collect::<String>()),
        None => text,
    })
}

/// Whether `text` holds a tag ("<b", "</", "<!DOCTYPE"): a web page or other
/// markup. A bare "<" is a word ("price must be > 0 and < 1").
fn is_markup(text: &str) -> bool {
    text.as_bytes().windows(2).any(|w| matches!(w, [b'<', c] if c.is_ascii_alphabetic() || matches!(c, b'!' | b'/')))
}

/// `text` without its order hashes ("order 0x5c0e… is invalid" reads "order
/// is invalid"): they mean nothing to the owner and fill the line.
fn without_order_hashes(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some((head, tail)) = rest.split_once("0x") {
        out.push_str(head);
        let after = tail.trim_start_matches(|c: char| c.is_ascii_hexdigit());
        if tail.len() - after.len() >= MIN_HASH_DIGITS {
            rest = after;
        } else {
            out.push_str("0x");
            rest = tail;
        }
    }
    out.push_str(rest);
    out
}

/// Polymarket refused the order as under the market's minimum size (its
/// wording: "Size (4.88) lower than the minimum: 5").
pub fn is_too_small(msg: &str) -> bool {
    let m = msg.to_ascii_lowercase();
    m.contains("lower than the minimum") || m.contains("below minimum")
}

/// Why a leg was paused after [`MAX_PLACE_FAILURES`] rejections, for the
/// alert. A minimum-size rejection is said plainly first, with the order's
/// shares (`None` when no order was built), then in Polymarket's words. The
/// engine doesn't know the market's minimum, so it isn't named.
fn pause_reason(msg: &str, shares: Option<Decimal>) -> String {
    let said = readable_error(msg);
    match shares {
        Some(shares) if is_too_small(msg) => format!(
            "Order too small: {} shares, below Polymarket's minimum. Raise the size in Edit.\nPolymarket said: {said}",
            shares.normalize()
        ),
        _ => format!(
            "{MAX_PLACE_FAILURES} placements in a row were rejected. Last reason: {said}\nFix the leg (Edit) and Resume."
        ),
    }
}

/// A placement failure that says nothing about the order itself: the network,
/// a timeout, or Polymarket busy or down (5xx, 429, session sync), or the
/// market's version not learned (no order was sent). The SDK reports network
/// errors as `Internal: …` and HTTP ones as `Status: error(503 …)`; a 4xx or a
/// validation error is a real rejection.
pub fn is_transient(msg: &str) -> bool {
    let m = msg.to_ascii_lowercase();
    m.starts_with("internal:")
        || m.starts_with("synchronization")
        || order_asset::lookup_failure(msg).is_some()
        || m.contains("error(5")
        || m.contains("error(429")
        || m.contains("timed out")
        || m.contains("timeout")
        || m.contains("connection")
        || m.contains("error sending request")
}

/// An outage, not the order's fault: retry with a growing wait (2 s doubling
/// to a minute), never counted as a failure, so it can't pause the leg. One
/// alert if it keeps happening.
async fn outage(state: &Arc<RwLock<AppState>>, alerter: &Alerter, config_id: &str, attempt: u64, msg: &str) -> Outcome {
    let (n, leg) = {
        let mut s = state.write().await;
        if !release(&mut s, config_id, attempt) {
            return Outcome::Superseded;
        }
        s.low_balance_since.remove(config_id); // a different outcome: start over
        let n = {
            let n = s.place_outage.entry(config_id.to_string()).or_insert(0);
            *n += 1;
            *n
        };
        s.place_retry_at.insert(config_id.to_string(), Instant::now() + retry_delay(n));
        (n, LegAlert::find(&s.configs, config_id, config_id))
    };
    warn!("Placement for '{}' failed for a network/Polymarket reason ({n} in a row) — retrying: {msg}", leg.label);
    if n == OUTAGE_ALERT_AFTER {
        // What came back from the lookup is in the warning above, not here:
        // it can quote a web page.
        let detail = match order_asset::lookup_failure(msg) {
            Some(_) => "Couldn't learn whether this market takes token or position orders, so nothing is placed. \
                        Still retrying every minute."
                .to_string(),
            None => format!(
                "Polymarket or the network keeps failing ({}). Still retrying every minute.",
                readable_error(msg)
            ),
        };
        leg.headed(alerter, AlertLevel::Warn, AlertKind::Connection, "Can't place", detail);
    }
    Outcome::Outage { tries: n }
}

/// A real rejection: back off, and after [`MAX_PLACE_FAILURES`] in a row pause
/// the leg (saved, under the lock) and say why. Never deletes it: a leg's
/// settings are the user's, and a rejection is usually fixable (size, price,
/// funds) — before, three in a row removed the leg for good. `shares` is the
/// rejected order's size, `None` when it failed before an order was built.
async fn fail(
    state: &Arc<RwLock<AppState>>,
    alerter: &Alerter,
    config_id: &str,
    attempt: u64,
    msg: String,
    shares: Option<Decimal>,
) -> Outcome {
    if is_transient(&msg) {
        return outage(state, alerter, config_id, attempt, &msg).await;
    }
    error!("Place order failed: {msg}");
    let leg = LegAlert::find(&state.read().await.configs, config_id, "");
    let said = readable_error(&msg);
    let message = format!("Order placement failed: {said}");
    leg.emit(alerter, AlertLevel::Error, AlertKind::Rejected, "Order placement failed", said, message);
    let mut s = state.write().await;
    if !release(&mut s, config_id, attempt) {
        return Outcome::Superseded;
    }
    s.low_balance_since.remove(config_id); // a different outcome: start over
    let failures = {
        let f = s.place_failures.entry(config_id.to_string()).or_insert(0);
        *f += 1;
        *f
    };
    s.place_retry_at.insert(config_id.to_string(), Instant::now() + retry_delay(failures));
    if failures < MAX_PLACE_FAILURES {
        return Outcome::Failed { failures };
    }
    let Some(cfg) = s.configs.iter_mut().find(|c| c.id == config_id) else { return Outcome::Superseded };
    cfg.paused = true;
    let leg = LegAlert::from(&*cfg);
    s.place_failures.remove(config_id);
    s.place_retry_at.remove(config_id);
    let saved = save_markets(&s.markets_file, &s.configs);
    drop(s);
    if let Err(e) = &saved {
        error!("Could not save the pause of '{}' after {MAX_PLACE_FAILURES} rejected placements: {e}", leg.label);
        leg.clone().unsaved_pause(alerter, e);
    }
    leg.headed(
        alerter,
        AlertLevel::Error,
        AlertKind::Paused,
        "Auto-paused: orders rejected",
        pause_reason(&msg, shares),
    );
    Outcome::PausedAfterRejections
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::test_support::*;
    use crate::types::MarketConfig;
    use rust_decimal_macros::dec;

    async fn attempt(e: &Env, api: &Arc<Fake>, id: &str, price: Decimal, now: Instant) -> Option<Outcome> {
        let (claimed, tick) = {
            let mut s = e.state.write().await;
            let tick = s.configs.iter().find(|c| c.id == id).map(|c| c.tick_size).unwrap_or_default();
            (begin_place(&mut s, id, price, now), tick)
        };
        Some(run(e, api, id, claimed?, price, tick).await)
    }

    async fn run(e: &Env, api: &Arc<Fake>, id: &str, attempt: u64, price: Decimal, tick: Decimal) -> Outcome {
        run_place(
            Arc::clone(api),
            Arc::clone(&e.state),
            Arc::clone(&e.alerter),
            id.to_string(),
            attempt,
            TOKEN.to_string(),
            dec!(150),
            price,
            tick,
        )
        .await
    }

    /// [`env`] with a book for the token, as the market feed keeps one for
    /// every farmed token once its snapshot is in: [`protected_book`], deep
    /// enough ahead of every price these tests place at.
    fn env_with_book(legs: Vec<MarketConfig>) -> Env {
        let e = env(legs);
        e.state.try_write().unwrap().books.insert(TOKEN.into(), protected_book());
        e
    }

    fn saved_ticks(e: &Env) -> Vec<Decimal> {
        let file = e.dir.join("markets.json");
        let legs: Vec<MarketConfig> = serde_json::from_str(&std::fs::read_to_string(file).unwrap()).unwrap();
        legs.iter().map(|c| c.tick_size).collect()
    }

    // ── tick size ────────────────────────────────────────────────────────

    #[tokio::test]
    async fn fake_reproduces_the_reported_error_without_the_fix() {
        // Order library cached 0.01, market and config are on 0.001.
        let api = Fake::new(dec!(0.01), dec!(0.001));
        let err = api.place_buy(TOKEN, dec!(0.213), dec!(704)).await.unwrap_err().to_string();
        assert!(err.contains("Price 0.213 has 3 decimal places"), "{err}");
    }

    #[tokio::test]
    async fn stale_order_library_tick_is_refreshed_and_the_order_placed() {
        let e = env_with_book(vec![leg("a", dec!(0.001))]);
        let api = Fake::new(dec!(0.01), dec!(0.001));
        let out = attempt(&e, &api, "a", dec!(0.213), Instant::now()).await;
        assert_eq!(out, Some(Outcome::Placed));
        assert_eq!(*api.refreshes.lock().unwrap(), 1);
        assert_eq!(*api.placed.lock().unwrap(), vec![dec!(0.213)]);
        let s = e.state.read().await;
        assert!(matches!(s.order_status.get("a"), Some(OrderStatus::Live { .. })));
        assert!(!s.place_failures.contains_key("a"), "a tick refresh is not a failure");
        assert_eq!(s.configs[0].tick_size, dec!(0.001), "config was already right");
    }

    /// A fill is one per trade: the same trade told again is none, another
    /// trade of the same order is one. An order found filled whole with
    /// nothing recorded is one fill, which covers every trade of it told
    /// later; found filled whole after a trade was told, it is none.
    #[test]
    fn a_fill_is_recorded_once_per_trade_or_once_whole() {
        let trades = |t: &[&str]| Fill::Trades(t.iter().map(|t| t.to_string()).collect());
        let mut told = OrderFills::default();
        assert!(told.record(&trades(&["t1"])));
        assert!(!told.record(&trades(&["t1"])), "the same trade again");
        assert!(told.record(&trades(&["t1", "t2"])), "a new trade of the same order");
        assert!(!told.record(&Fill::Whole), "a cancel's 'already matched' after the channel told it");
        assert!(told.record(&trades(&["t3"])));

        let mut whole = OrderFills::default();
        assert!(whole.record(&Fill::Whole));
        assert!(!whole.record(&Fill::Whole));
        assert!(!whole.record(&trades(&["t1"])), "the channel's late report of what the cancel found");
        assert!(whole.whole());
    }

    /// Each order a placement gets back, kept or an orphan, is remembered
    /// with its leg: a fill the user channel reports after the leg let go of
    /// it still stops that leg (`user_feed`).
    #[tokio::test(start_paused = true)]
    async fn a_placed_order_and_an_orphan_are_remembered_with_their_leg() {
        let leg_of = |s: &AppState, order: &str| s.order_legs.get(order).map(|o| o.config_id.clone());
        let e = env_with_book(vec![leg("a", dec!(0.01))]);
        let api = Fake::new(dec!(0.01), dec!(0.01));
        assert_eq!(attempt(&e, &api, "a", dec!(0.21), Instant::now()).await, Some(Outcome::Placed));
        assert_eq!(leg_of(&*e.state.read().await, "0xorder").as_deref(), Some("a"));

        let e = env_with_book(vec![leg("a", dec!(0.01))]);
        assert_eq!(superseded_with_the_post_out(&e, &api).await.0, Outcome::Superseded);
        assert_eq!(leg_of(&*e.state.read().await, "0xorder").as_deref(), Some("a"), "the orphan too");
    }

    #[tokio::test]
    async fn matching_ticks_place_without_any_refresh() {
        let e = env_with_book(vec![leg("a", dec!(0.01))]);
        let api = Fake::new(dec!(0.01), dec!(0.01));
        assert_eq!(attempt(&e, &api, "a", dec!(0.21), Instant::now()).await, Some(Outcome::Placed));
        assert_eq!(*api.refreshes.lock().unwrap(), 0, "no extra request in the normal case");
    }

    #[tokio::test]
    async fn finer_tick_is_adopted_saved_and_the_order_placed() {
        // Config and library think 1¢; the library refetched 0.1¢ elsewhere.
        let e = env_with_book(vec![leg("a", dec!(0.01)), leg("b", dec!(0.01))]);
        let api = Fake::new(dec!(0.001), dec!(0.001));
        assert_eq!(attempt(&e, &api, "a", dec!(0.21), Instant::now()).await, Some(Outcome::Placed));
        let s = e.state.read().await;
        assert!(s.configs.iter().all(|c| c.tick_size == dec!(0.001)), "every leg on the token follows");
        drop(s);
        assert_eq!(saved_ticks(&e), vec![dec!(0.001), dec!(0.001)], "and it is saved");
    }

    #[tokio::test]
    async fn coarser_tick_rejected_by_the_exchange_requotes_without_a_failure() {
        // Everything local says 0.1¢, the market moved to 1¢: 0.213 is now invalid.
        let e = env_with_book(vec![leg("a", dec!(0.001))]);
        let api = Fake::new(dec!(0.001), dec!(0.01));
        assert_eq!(attempt(&e, &api, "a", dec!(0.213), Instant::now()).await, Some(Outcome::Requote));
        let s = e.state.read().await;
        assert_eq!(s.order_status.get("a"), Some(&OrderStatus::Idle), "free to quote again at once");
        assert!(!s.place_failures.contains_key("a"));
        assert!(!s.place_retry_at.contains_key("a"), "no backoff for a tick change");
        assert_eq!(s.configs[0].tick_size, dec!(0.01));
        drop(s);
        assert_eq!(saved_ticks(&e), vec![dec!(0.01)]);
        // The next quote is on the new tick and goes through.
        assert_eq!(attempt(&e, &api, "a", dec!(0.21), Instant::now()).await, Some(Outcome::Placed));
    }

    // ── backoff, outages and pause after rejections ─────────────────────

    #[test]
    fn retry_delay_doubles_and_is_capped() {
        assert_eq!(retry_delay(1), Duration::from_secs(2));
        assert_eq!(retry_delay(2), Duration::from_secs(4));
        assert_eq!(retry_delay(3), Duration::from_secs(8));
        assert_eq!(retry_delay(10), Duration::from_secs(60));
        assert_eq!(retry_delay(u32::MAX), Duration::from_secs(60), "no overflow");
        assert_eq!(retry_delay(0), Duration::from_secs(2));
    }

    /// Three real rejections in a row (spaced by the backoff) pause the leg and
    /// save that, never delete it. Other legs are untouched.
    #[tokio::test(start_paused = true)]
    async fn rejections_back_off_and_the_leg_is_paused_not_removed_after_three() {
        use tokio::time::advance;
        let e = env_with_book(vec![leg("a", dec!(0.01)), leg("keep", dec!(0.01))]);
        let api = Fake::new(dec!(0.01), dec!(0.01));
        for _ in 0..3 {
            api.script(Err("Status: error(400 Bad Request) making POST call to /order with invalid amount"));
        }
        let try_now = || attempt(&e, &api, "a", dec!(0.21), Instant::now());
        assert_eq!(try_now().await, Some(Outcome::Failed { failures: 1 }));
        // A burst of book updates in the next 2 s: all held back.
        for step in [0, 10, 490, 1400] {
            advance(Duration::from_millis(step)).await;
            assert_eq!(try_now().await, None);
        }
        advance(Duration::from_millis(200)).await; // 2.1 s after the failure
        assert_eq!(try_now().await, Some(Outcome::Failed { failures: 2 }));
        advance(Duration::from_secs(3)).await;
        assert_eq!(try_now().await, None, "the second delay is 4 s");
        advance(Duration::from_millis(1100)).await;
        assert_eq!(try_now().await, Some(Outcome::PausedAfterRejections));
        let s = e.state.read().await;
        assert_eq!(s.configs.iter().map(|c| c.id.as_str()).collect::<Vec<_>>(), vec!["a", "keep"], "nothing deleted");
        assert!(s.configs[0].paused && !s.configs[1].paused);
        assert!(!s.place_failures.contains_key("a") && !s.place_retry_at.contains_key("a"), "a fresh start on Resume");
        drop(s);
        let saved: Vec<MarketConfig> =
            serde_json::from_str(&std::fs::read_to_string(e.dir.join("markets.json")).unwrap()).unwrap();
        assert!(saved.len() == 2 && saved[0].paused, "the pause is saved");
        let text = alerts(&e);
        assert!(text.contains("Auto-paused: orders rejected · leg a") && text.contains("invalid amount"), "{text}");
    }

    /// The size is in dollars, so a re-peg to a higher price can take an order
    /// under Polymarket's minimum in shares ($2 at 41¢ is 4.88 shares). After
    /// three such rejections the pause alert says so plainly first, with the
    /// order's real shares, then keeps Polymarket's own words.
    #[tokio::test(start_paused = true)]
    async fn a_pause_for_an_order_under_the_minimum_says_so_plainly() {
        let mut a = leg("a", dec!(0.01));
        a.order_size = dec!(2);
        let e = env_with_book(vec![a]);
        let api = Fake::new(dec!(0.01), dec!(0.01));
        let raw = r#"Status: error(400 Bad Request) making POST call to /order with {"error":"order 0x1 is invalid. Size (4.88) lower than the minimum: 5"}"#;
        for _ in 0..3 {
            api.script(Err(raw));
        }
        // The `attempt` helper places $150; this leg's order is $2.
        for expected in
            [Outcome::Failed { failures: 1 }, Outcome::Failed { failures: 2 }, Outcome::PausedAfterRejections]
        {
            let claimed = begin_place(&mut *e.state.write().await, "a", dec!(0.41), Instant::now()).unwrap();
            let (state, alerter) = (Arc::clone(&e.state), Arc::clone(&e.alerter));
            let outcome = run_place(
                Arc::clone(&api),
                state,
                alerter,
                "a".into(),
                claimed,
                TOKEN.into(),
                dec!(2),
                dec!(0.41),
                dec!(0.01),
            )
            .await;
            assert_eq!(outcome, expected);
            tokio::time::advance(Duration::from_secs(61)).await;
        }
        let messages: Vec<String> =
            alerts(&e).lines().map(|l| serde_json::from_str::<crate::types::Alert>(l).unwrap().message).collect();
        assert_eq!(
            messages.last().map(String::as_str),
            Some(
                "Auto-paused: orders rejected · leg a\nOrder too small: 4.88 shares, below Polymarket's minimum. \
                 Raise the size in Edit.\nPolymarket said: order 0x1 is invalid. Size (4.88) lower than the minimum: 5"
            )
        );
    }

    /// A rejection's alert (Activity and Discord alike) says what Polymarket
    /// said, without the SDK's request line, the JSON around it or the order
    /// hash. It is still counted as a rejection: only the words change.
    #[tokio::test]
    async fn a_placement_failure_alert_says_what_polymarket_said() {
        let mut e = env_with_book(vec![leg("a", dec!(0.01))]);
        // The leg's detail, which Discord gets, is only on the live alert.
        let (tx, mut live) = tokio::sync::broadcast::channel(8);
        e.alerter = Arc::new(Alerter::new(&e.dir.join("alerts.json"), tx));
        let api = Fake::new(dec!(0.01), dec!(0.01));
        let hash = format!("0x5c0e{}", "ab".repeat(30));
        let raw = format!(
            r#"Status: error(400 Bad Request) making POST call to /order with {{"error":"order {hash} is invalid. Size (2.5) lower than the minimum: 5"}}"#
        );
        api.script(Err(&raw));
        assert_eq!(attempt(&e, &api, "a", dec!(0.21), Instant::now()).await, Some(Outcome::Failed { failures: 1 }));
        let alert = alerts(&e)
            .lines()
            .map(|l| serde_json::from_str::<crate::types::Alert>(l).unwrap())
            .find(|a| a.kind == AlertKind::Rejected)
            .expect("a rejection alert");
        assert_eq!(alert.message, "Order placement failed: order is invalid. Size (2.5) lower than the minimum: 5");
        let sent = std::iter::from_fn(|| live.try_recv().ok())
            .find(|a| a.kind == AlertKind::Rejected)
            .expect("the live alert");
        assert_eq!(sent.message, alert.message);
        let detail = sent.leg.map(|l| l.detail).unwrap_or_default();
        assert_eq!(detail, "order is invalid. Size (2.5) lower than the minimum: 5", "the Discord text");
    }

    /// An SDK HTTP error reads as what Polymarket said: the JSON's "error"
    /// text without the order hash, a short plain answer as it is, else the
    /// status alone, never an HTML page. Text before it is kept; any other
    /// text is unchanged.
    #[test]
    fn readable_error_keeps_only_what_polymarket_said() {
        let sdk = |status: &str, body: &str| format!("Status: error({status}) making POST call to /order with {body}");
        let hash = format!("0x{}", "5c0e".repeat(16));
        let cases = [
            (
                sdk(
                    "400 Bad Request",
                    &format!(r#"{{"error":"order {hash} is invalid. Size (2.5) lower than the minimum: 5"}}"#),
                ),
                "order is invalid. Size (2.5) lower than the minimum: 5".to_string(),
            ),
            (
                sdk("400 Bad Request", r#"{"error":"not enough balance / allowance"}"#),
                "not enough balance / allowance".into(),
            ),
            (sdk("400 Bad Request", "invalid amount"), "invalid amount".into()),
            (sdk("503 Service Unavailable", ""), "Polymarket returned an error (503 Service Unavailable)".into()),
            (
                sdk(
                    "403 Forbidden",
                    "<html>\n<head><title>403 Forbidden</title></head>\n<body>cloudflare</body></html>",
                ),
                "Polymarket returned an error (403 Forbidden)".into(),
            ),
            (
                sdk("404 Not Found", r#"{"type":"not found error"}"#),
                "Polymarket returned an error (404 Not Found)".into(),
            ),
            (sdk("400 Bad Request", &"x".repeat(400)), format!("{}…", "x".repeat(299))),
            (sdk("400 Bad Request", &format!("bad\n  order {hash}\tagain")), "bad order again".into()),
            (
                sdk("400 Bad Request", r#"{"error":"<b>blocked</b> by <i>policy</i>"}"#),
                "Polymarket returned an error (400 Bad Request)".into(),
            ),
            (
                format!("order rejected: order {hash} is invalid. Duplicated."),
                "order rejected: order is invalid. Duplicated.".into(),
            ),
            ("order rejected: <html><body>oops</body></html>".into(), "Polymarket's answer couldn't be read".into()),
            ("order 0x1 is invalid".into(), "order 0x1 is invalid".into()),
            (sdk("400 Bad Request", r#"{"error":5}"#), "Polymarket returned an error (400 Bad Request)".into()),
            (
                format!("Could not load \"x\" from Polymarket: {}", sdk("500 Internal Server Error", "{}")),
                "Could not load \"x\" from Polymarket: Polymarket returned an error (500 Internal Server Error)".into(),
            ),
            ("invalid order size".into(), "invalid order size".into()),
            (
                "Internal: error sending request for url (https://clob.polymarket.com/order)".into(),
                "Internal: error sending request for url (https://clob.polymarket.com/order)".into(),
            ),
            (String::new(), String::new()),
        ];
        for (raw, said) in cases {
            assert_eq!(readable_error(&raw), said, "{raw}");
        }
    }

    /// The policy covers the whole text shown, the words before an SDK error
    /// as well as Polymarket's answer: no order hash anywhere, at most 300
    /// characters in all. Comparison signs are words, not markup.
    #[test]
    fn readable_error_applies_its_policy_to_the_whole_text() {
        let hash = format!("0x{}", "5c0e".repeat(16));
        let answer = format!(r#"{{"error":"{}"}}"#, "x".repeat(400));
        let raw = format!(
            "could not check order {hash} after an unclear cancel: Status: error(400 Bad Request) making GET call \
             to /data/order/{hash} with {answer}"
        );
        let shown = readable_error(&raw);
        assert!(!shown.contains("0x"), "{shown}");
        assert!(shown.starts_with("could not check order after an unclear cancel: xxx"), "{shown}");
        assert_eq!(shown.chars().count(), 300, "{shown}");
        assert!(shown.ends_with('…'), "{shown}");

        let sdk =
            r#"Status: error(400 Bad Request) making POST call to /order with {"error":"price must be > 0 and < 1"}"#;
        assert_eq!(readable_error(sdk), "price must be > 0 and < 1");
        assert_eq!(readable_error("price must be > 0 and < 1"), "price must be > 0 and < 1");
        assert_eq!(readable_error("refused: <!DOCTYPE html> page"), "Polymarket's answer couldn't be read");
    }

    /// Network errors, timeouts, 5xx and 429 say nothing about the order: they
    /// back off (2 s doubling to a minute) but never count, so an outage can't
    /// pause or delete legs. One alert if it keeps happening.
    #[tokio::test(start_paused = true)]
    async fn an_outage_backs_off_without_counting() {
        let e = env_with_book(vec![leg("a", dec!(0.01))]);
        let api = Fake::new(dec!(0.01), dec!(0.01));
        let errors = [
            "Internal: error sending request for url (https://clob.polymarket.com/order)",
            "Status: error(503 Service Unavailable) making POST call to /order with ",
            "Status: error(429 Too Many Requests) making POST call to /order with ",
            "operation timed out",
            "Status: error(502 Bad Gateway) making POST call to /order with ",
            "connection reset by peer",
        ];
        for (i, err) in errors.iter().enumerate() {
            api.script(Err(err));
            let n = i as u32 + 1;
            assert_eq!(attempt(&e, &api, "a", dec!(0.21), Instant::now()).await, Some(Outcome::Outage { tries: n }));
            // Wait out the backoff; meanwhile the market's order check runs
            // (an unclear placement blocks the leg until it has).
            tokio::time::sleep(retry_delay(n) + Duration::from_millis(10)).await;
        }
        {
            let s = e.state.read().await;
            assert!(s.place_failures.is_empty() && !s.configs[0].paused, "never counted, never paused");
        }
        assert_eq!(alerts(&e).matches("Can't place · leg a").count(), 1, "told once");
        // Back up: placed, and the outage count is cleared.
        assert_eq!(attempt(&e, &api, "a", dec!(0.21), Instant::now()).await, Some(Outcome::Placed));
        assert!(e.state.read().await.place_outage.is_empty());
    }

    /// A placement that failed because the market's kind (token or
    /// position) couldn't be learned sent nothing: an outage, never counted,
    /// and without the open-orders check an unclear placement asks for.
    #[tokio::test]
    async fn a_failed_market_kind_lookup_in_the_placement_backs_off_without_an_order_check() {
        let e = env_with_book(vec![leg("a", dec!(0.01))]);
        let api = Fake::new(dec!(0.01), dec!(0.01));
        api.script(Err(&format!("{}: unknown market version \"v3\"", order_asset::LOOKUP_FAILED)));
        assert_eq!(attempt(&e, &api, "a", dec!(0.21), Instant::now()).await, Some(Outcome::Outage { tries: 1 }));
        let s = e.state.read().await;
        assert!(s.reconcile_tokens.is_empty(), "nothing was sent: no order to look for");
        assert!(s.place_failures.is_empty() && !s.configs[0].paused);
        assert!(s.place_retry_at.contains_key("a"), "backs off");
        assert!(api.placed.lock().unwrap().is_empty());
    }

    /// After outages in a row, the alert for a market whose kind can't be
    /// learned says so, with what came back, instead of blaming the network.
    #[tokio::test]
    async fn the_outage_alert_says_when_the_market_kind_cannot_be_learned() {
        let e = env_with_book(vec![leg("a", dec!(0.01))]);
        let api = Fake::new(dec!(0.01), dec!(0.01));
        let later = Instant::now() + Duration::from_secs(3600);
        for n in 1..=OUTAGE_ALERT_AFTER {
            api.script(Err(&format!("{}: unknown market version \"v3\"", order_asset::LOOKUP_FAILED)));
            // Only the alert's words are tested here, whatever else an
            // outage asks for.
            e.state.write().await.reconcile_tokens.clear();
            assert_eq!(attempt(&e, &api, "a", dec!(0.21), later).await, Some(Outcome::Outage { tries: n }));
        }
        let text = alerts(&e);
        assert_eq!(text.matches("Can't place · leg a").count(), 1, "told once: {text}");
        assert!(text.contains("Couldn't learn whether this market takes token or position orders"), "{text}");
        assert!(!text.contains("unknown market version"), "the raw reason stays in the log: {text}");
        assert!(text.contains("nothing is placed. Still retrying every minute."), "{text}");
        assert!(!text.contains("Polymarket or the network keeps failing"), "{text}");
    }

    /// A placement call is counted until it ends, however it ends: returned,
    /// its task panicking (unwinding) or cancelled.
    #[tokio::test]
    async fn a_placement_call_is_counted_until_it_ends_however_it_ends() {
        let s = AppState::new(std::path::PathBuf::from("unused.json"));
        let count = || s.placements_in_flight.load(Ordering::SeqCst);
        let (first, second) = (InFlight::start(&s), InFlight::start(&s));
        assert_eq!(count(), 2);
        drop(first);
        assert_eq!(count(), 1);
        drop(second);
        assert_eq!(count(), 0);

        let call = InFlight::start(&s);
        let panicked = tokio::spawn(async move {
            let _call = call;
            panic!("the call panicked");
        })
        .await;
        assert!(panicked.is_err_and(|e| e.is_panic()));
        assert_eq!(count(), 0, "released while unwinding");

        let call = InFlight::start(&s);
        let task = tokio::spawn(async move {
            let _call = call;
            std::future::pending::<()>().await;
        });
        tokio::task::yield_now().await;
        assert_eq!(count(), 1);
        task.abort();
        assert!(task.await.is_err_and(|e| e.is_cancelled()));
        assert_eq!(count(), 0, "released when its task is cancelled");
    }

    /// The order check cancels only what no leg tracks, and clears the
    /// market's "check before placing" mark once it's clean.
    #[tokio::test]
    async fn the_order_check_cancels_only_untracked_orders() {
        let e = env(vec![leg("a", dec!(0.01)), leg("b", dec!(0.01))]);
        let api = Fake::new(dec!(0.01), dec!(0.01));
        {
            let mut s = e.state.write().await;
            s.order_status.insert("a".into(), OrderStatus::Live { order_id: "mine-a".into(), price: dec!(0.2) });
            s.order_status.insert(
                "b".into(),
                OrderStatus::Cancelling { order_id: "mine-b".into(), since: std::time::Instant::now() },
            );
            s.reconcile_tokens.insert(TOKEN.into());
        }
        api.open
            .lock()
            .unwrap()
            .insert(TOKEN.into(), ["mine-a", "mine-b", "stray-1", "stray-2"].map(String::from).to_vec());
        assert_eq!(reconcile(&*api, &e.state, &e.alerter, TOKEN).await, 2);
        assert_eq!(*api.bulk_cancelled.lock().unwrap(), vec!["stray-1".to_string(), "stray-2".to_string()]);
        let s = e.state.read().await;
        assert!(s.reconcile_tokens.is_empty() && s.reconciling.is_empty());
        assert_eq!(s.order_status.get("a"), Some(&OrderStatus::Live { order_id: "mine-a".into(), price: dec!(0.2) }));
        drop(s);
        assert!(alerts(&e).contains("Cancelled 2 order(s) on 'leg a' that no leg was tracking"));
        // Clean now: nothing more to do.
        assert_eq!(reconcile(&*api, &e.state, &e.alerter, TOKEN).await, 0);
    }

    /// An order no leg tracks fills between the order check's listing and
    /// its cancel: no leg is paused (none holds it), and it is counted with
    /// the cancelled ones, as before.
    #[tokio::test]
    async fn a_stray_order_that_filled_pauses_no_leg() {
        let e = env(vec![leg("a", dec!(0.01))]);
        let api = Fake::new(dec!(0.01), dec!(0.01));
        api.open.lock().unwrap().insert(TOKEN.into(), vec!["stray".into()]);
        api.filled.lock().unwrap().push("stray".into()); // listed still, filled by the cancel
        assert_eq!(reconcile(&*api, &e.state, &e.alerter, TOKEN).await, 1);
        assert!(!e.state.read().await.configs[0].paused);
        let said = alerts(&e);
        assert!(said.contains("Cancelled 1 order(s) on 'leg a'") && !said.contains("Order filled"), "{said}");
    }

    /// Cancelled strays are a cancel, unless some had filled: then they are a
    /// fill (real money), and the alert says how many.
    #[tokio::test]
    async fn cancelled_strays_are_a_fill_only_when_one_had_filled() {
        for filled in [false, true] {
            let e = env(vec![leg("a", dec!(0.01))]);
            let api = Fake::new(dec!(0.01), dec!(0.01));
            api.open.lock().unwrap().insert(TOKEN.into(), vec!["stray-1".into(), "stray-2".into()]);
            if filled {
                api.filled.lock().unwrap().push("stray-2".into());
            }
            assert_eq!(reconcile(&*api, &e.state, &e.alerter, TOKEN).await, 2);
            let (kind, market) = kind_of(&e, "Cancelled 2 order(s) on 'leg a'");
            let expected = if filled { AlertKind::Fill } else { AlertKind::OrderCancelled };
            assert_eq!((kind, market.as_deref()), (expected, Some("0xabc")), "filled: {filled}");
            assert_eq!(alerts(&e).contains(" 1 of them had already filled."), filled);
        }
    }

    /// A long market question can't push the counts out of the Discord embed:
    /// its title is short, the counts are in the detail, and the leg's side
    /// and link are shown. The Activity text stays as it was.
    #[tokio::test(start_paused = true)]
    async fn a_cancelled_stray_embed_keeps_its_counts_under_a_long_question() {
        let question = format!("Will {}?", "x".repeat(194));
        assert_eq!(question.len(), 200);
        let e = env(vec![MarketConfig { label: question.clone(), token_label: "No".into(), ..leg("a", dec!(0.01)) }]);
        let (alerter, mut posted) = discord_alerter(&e);
        let api = Fake::new(dec!(0.01), dec!(0.01));
        api.open.lock().unwrap().insert(TOKEN.into(), vec!["stray".into()]);
        api.filled.lock().unwrap().push("stray".into());
        assert_eq!(reconcile(&*api, &e.state, &alerter, TOKEN).await, 1);

        let message = format!(
            "Cancelled 1 order(s) on '{question}' that no leg was tracking (from a placement that timed out, a \
             failed cancel, or placed by hand). 1 of them had already filled."
        );
        let said: Vec<crate::types::Alert> =
            alerts(&e).lines().map(|line| serde_json::from_str(line).unwrap()).collect();
        assert_eq!(
            said.iter().map(|a| (a.kind, a.message.as_str())).collect::<Vec<_>>(),
            [(AlertKind::Fill, &*message)]
        );

        let embed = next_embed(&mut posted).await;
        assert_eq!(embed["title"], "Order filled");
        assert_eq!(
            embed["description"],
            format!(
                "[{question}](https://bot.example.com/markets/view?slug=x)\nCancelled 1 order\\(s\\) that no leg was \
                 tracking \\(from a placement that timed out, a failed cancel, or placed by hand\\). 1 of them had \
                 already filled."
            )
        );
        assert_eq!(embed["footer"]["text"], "No · Polyfarmer");
    }

    /// An order the order check finds gone (cancelled, or not found) pauses
    /// its leg: a pause. One it finds filled is a fill.
    #[tokio::test]
    async fn a_gone_order_is_a_pause_and_a_filled_one_a_fill() {
        for (filled, title, kind) in [
            (false, "Order missing: leg paused · leg a", AlertKind::Paused),
            (true, "Order filled · leg a", AlertKind::Fill),
        ] {
            let e = env(vec![leg("a", dec!(0.01))]);
            let api = Fake::new(dec!(0.01), dec!(0.01)); // lists nothing
            let live = OrderStatus::Live { order_id: "o1".into(), price: dec!(0.21) };
            e.state.write().await.order_status.insert("a".into(), live);
            if filled {
                api.fill("o1");
            }
            assert_eq!(reconcile(&*api, &e.state, &e.alerter, TOKEN).await, 0);
            assert_eq!(kind_of(&e, title), (kind, Some("0xabc".to_string())), "{title}");
        }
    }

    /// An order that lands after the feed dropped is pulled: its cancel is
    /// sent, not confirmed, so the alert is an order event, not a cancel.
    #[tokio::test(start_paused = true)]
    async fn an_order_pulled_on_landing_is_not_tagged_as_cancelled() {
        let e = env_with_book(vec![leg("a", dec!(0.01))]);
        let api = Fake::new(dec!(0.01), dec!(0.01));
        let answer = Arc::new(tokio::sync::Notify::new());
        *api.place_gate.lock().unwrap() = Some(Arc::clone(&answer));
        let claimed = begin_place(&mut *e.state.write().await, "a", dec!(0.21), Instant::now()).unwrap();
        let call = tokio::spawn(run_place(
            Arc::clone(&api),
            Arc::clone(&e.state),
            Arc::clone(&e.alerter),
            "a".into(),
            claimed,
            TOKEN.into(),
            dec!(150),
            dec!(0.21),
            dec!(0.01),
        ));
        tokio::time::sleep(Duration::from_millis(10)).await;
        assert!(!call.is_finished(), "the POST is out, its answer held");
        e.state.write().await.feed_down = true;
        answer.notify_one();
        assert_eq!(call.await.unwrap(), Outcome::Superseded);
        assert_eq!(kind_of(&e, "Cancelling order · leg a"), (AlertKind::OrderPlaced, Some("0xabc".to_string())));
    }

    /// The alert for an order that lands while every order is being
    /// cancelled says why it is cancelled, in the words the feed alerts use.
    #[tokio::test(start_paused = true)]
    async fn an_order_cancelled_on_landing_says_why() {
        let e = env_with_book(vec![leg("a", dec!(0.01))]);
        let api = Fake::new(dec!(0.01), dec!(0.01));
        let answer = Arc::new(tokio::sync::Notify::new());
        *api.place_gate.lock().unwrap() = Some(Arc::clone(&answer));
        let claimed = begin_place(&mut *e.state.write().await, "a", dec!(0.21), Instant::now()).unwrap();
        let call = tokio::spawn(run_place(
            Arc::clone(&api),
            Arc::clone(&e.state),
            Arc::clone(&e.alerter),
            "a".into(),
            claimed,
            TOKEN.into(),
            dec!(150),
            dec!(0.21),
            dec!(0.01),
        ));
        tokio::time::sleep(Duration::from_millis(10)).await;
        e.state.write().await.feed_down = true;
        answer.notify_one();
        assert_eq!(call.await.unwrap(), Outcome::Superseded);
        assert_eq!(
            message_of(&e, "Cancelling order"),
            "Cancelling order · leg a\nIt reached Polymarket after the price feed was lost or the heartbeat was lost, \
             while every order is being cancelled. Cancelling it."
        );
    }

    /// The second refusal for want of balance pauses the leg, and the alert
    /// says it was paused automatically and why.
    #[tokio::test]
    async fn a_low_balance_pause_is_told_as_an_auto_pause() {
        let e = env(vec![leg("a", dec!(0.01))]);
        assert_eq!(low_balance(&e.state, &e.alerter, "a", dec!(32)).await, Outcome::Settling);
        assert_eq!(low_balance(&e.state, &e.alerter, "a", dec!(32)).await, Outcome::PausedNoBalance);
        assert_eq!(
            message_of(&e, "Auto-paused: low balance"),
            "Auto-paused: low balance · leg a\nNot enough balance on Polymarket for this order (about $32). Add funds \
             or lower the size, then Resume."
        );
        assert_eq!(kind_of(&e, "Auto-paused: low balance"), (AlertKind::Paused, Some("0xabc".to_string())));
    }

    /// A market with a placement in flight is left alone (its order may be
    /// landing and not tracked yet); a failed listing changes nothing.
    #[tokio::test]
    async fn the_order_check_never_touches_a_landing_order_and_survives_errors() {
        let e = env(vec![leg("a", dec!(0.01))]);
        let api = Fake::new(dec!(0.01), dec!(0.01));
        api.open.lock().unwrap().insert(TOKEN.into(), vec!["landing".into()]);
        {
            let mut s = e.state.write().await;
            s.order_status.insert("a".into(), OrderStatus::Placing { price: dec!(0.2) });
            s.reconcile_tokens.insert(TOKEN.into());
        }
        assert_eq!(reconcile(&*api, &e.state, &e.alerter, TOKEN).await, 0);
        assert!(api.bulk_cancelled.lock().unwrap().is_empty());
        assert!(e.state.read().await.reconcile_tokens.contains(TOKEN), "still to check");

        e.state.write().await.order_status.insert("a".into(), OrderStatus::Idle);
        *api.list_fails.lock().unwrap() = true;
        assert_eq!(reconcile(&*api, &e.state, &e.alerter, TOKEN).await, 0);
        assert!(e.state.read().await.reconcile_tokens.contains(TOKEN), "unknown: still to check");
        assert!(e.state.read().await.reconciling.is_empty(), "the check slot is freed");
    }

    /// A placement that times out (or hits a network error / 5xx) may still
    /// have reached Polymarket. No leg on that market may place again until its
    /// open orders are checked — then the stray order is cancelled and placing
    /// resumes.
    #[tokio::test(start_paused = true)]
    async fn an_unclear_placement_blocks_the_market_until_its_orders_are_checked() {
        let e = env_with_book(vec![leg("a", dec!(0.01))]);
        let api = Fake::new(dec!(0.01), dec!(0.01));
        api.script(Err("placing the order timed out after 15s"));
        assert_eq!(attempt(&e, &api, "a", dec!(0.21), Instant::now()).await, Some(Outcome::Outage { tries: 1 }));
        // It did land, though.
        api.open.lock().unwrap().insert(TOKEN.into(), vec!["landed-anyway".into()]);
        let later = Instant::now() + Duration::from_secs(60);
        assert_eq!(attempt(&e, &api, "a", dec!(0.21), later).await, None, "blocked until checked");
        // The check runs shortly after: the stray order is cancelled, placing resumes.
        tokio::time::sleep(RECONCILE_AFTER_UNCLEAR + Duration::from_millis(50)).await;
        assert_eq!(*api.bulk_cancelled.lock().unwrap(), vec!["landed-anyway".to_string()]);
        assert!(e.state.read().await.reconcile_tokens.is_empty());
        let later = Instant::now() + Duration::from_secs(60);
        assert_eq!(attempt(&e, &api, "a", dec!(0.21), later).await, Some(Outcome::Placed));
    }

    /// Starts an open-orders check on the token whose listing is taken now
    /// and whose reply is held until the returned gate is notified.
    async fn check_with_the_listing_held(
        e: &Env,
        api: &Arc<Fake>,
    ) -> (tokio::task::JoinHandle<usize>, Arc<tokio::sync::Notify>) {
        let list = Arc::new(tokio::sync::Notify::new());
        *api.list_gate.lock().unwrap() = Some(Arc::clone(&list));
        let check = tokio::spawn({
            let (api, state, alerter) = (Arc::clone(api), Arc::clone(&e.state), Arc::clone(&e.alerter));
            async move { reconcile(&*api, &state, &alerter, TOKEN).await }
        });
        tokio::time::sleep(Duration::from_millis(10)).await;
        assert!(!check.is_finished(), "the listing is taken, its reply held");
        *api.list_gate.lock().unwrap() = None;
        (check, list)
    }

    /// A routine check lists the market (nothing open) and its reply is slow.
    /// Meanwhile leg a's placement times out, and its order lands after that
    /// listing. The older listing must not clear the newer mark: leg b stays
    /// blocked until a check that began after the unclear placement settles
    /// it, and that check cancels the order.
    #[tokio::test(start_paused = true)]
    async fn an_older_listing_does_not_clear_a_newer_unclear_placement() {
        let e = env_with_book(vec![leg("a", dec!(0.01)), leg("b", dec!(0.01))]);
        let api = Fake::new(dec!(0.01), dec!(0.01));
        let (check, list) = check_with_the_listing_held(&e, &api).await;
        api.script(Err("placing the order timed out after 15s"));
        assert_eq!(attempt(&e, &api, "a", dec!(0.21), Instant::now()).await, Some(Outcome::Outage { tries: 1 }));
        api.open.lock().unwrap().insert(TOKEN.into(), vec!["landed-anyway".into()]);
        list.notify_one();
        assert_eq!(check.await.unwrap(), 0, "its listing was from before the order");
        assert!(e.state.read().await.reconcile_tokens.contains(TOKEN), "the newer mark is kept");
        assert_eq!(attempt(&e, &api, "b", dec!(0.21), Instant::now()).await, None, "b stays blocked");
        // The check the unclear placement scheduled began after it: it settles it.
        tokio::time::sleep(RECONCILE_AFTER_UNCLEAR + Duration::from_millis(50)).await;
        assert_eq!(*api.bulk_cancelled.lock().unwrap(), vec!["landed-anyway".to_string()]);
        assert!(e.state.read().await.reconcile_tokens.is_empty());
        assert_eq!(attempt(&e, &api, "b", dec!(0.21), Instant::now()).await, Some(Outcome::Placed));
    }

    /// The same with the market already marked when the check began: leg a
    /// was released (a reconnect) while its POST was out, and that POST times
    /// out during the listing. That is a newer unclear placement than the one
    /// the check began after, and the older listing must not clear it either.
    #[tokio::test(start_paused = true)]
    async fn an_older_listing_does_not_clear_a_mark_renewed_during_it() {
        let e = env_with_book(vec![leg("a", dec!(0.01)), leg("b", dec!(0.01))]);
        let api = Fake::new(dec!(0.01), dec!(0.01));
        api.script(Err("placing the order timed out after 15s"));
        let accept = Arc::new(tokio::sync::Notify::new());
        *api.accept_gate.lock().unwrap() = Some(Arc::clone(&accept));
        let a1 = begin_place(&mut *e.state.write().await, "a", dec!(0.21), Instant::now()).unwrap();
        let post = tokio::spawn(run_place(
            Arc::clone(&api),
            Arc::clone(&e.state),
            Arc::clone(&e.alerter),
            "a".into(),
            a1,
            TOKEN.into(),
            dec!(150),
            dec!(0.21),
            dec!(0.01),
        ));
        tokio::time::sleep(Duration::from_millis(10)).await;
        assert!(!post.is_finished(), "a's POST is out");
        *api.accept_gate.lock().unwrap() = None;
        {
            let mut s = e.state.write().await;
            s.order_status.insert("a".into(), OrderStatus::Idle);
            s.reconcile_tokens.insert(TOKEN.into()); // an earlier placement there went unclear
        }
        let (check, list) = check_with_the_listing_held(&e, &api).await;
        accept.notify_one();
        assert_eq!(post.await.unwrap(), Outcome::Superseded);
        api.open.lock().unwrap().insert(TOKEN.into(), vec!["landed-anyway".into()]);
        list.notify_one();
        assert_eq!(check.await.unwrap(), 0, "its listing was from before the order");
        assert!(e.state.read().await.reconcile_tokens.contains(TOKEN), "the renewed mark is kept");
        assert_eq!(attempt(&e, &api, "b", dec!(0.21), Instant::now()).await, None, "b stays blocked");
        tokio::time::sleep(RECONCILE_AFTER_UNCLEAR + Duration::from_millis(50)).await;
        assert_eq!(*api.bulk_cancelled.lock().unwrap(), vec!["landed-anyway".to_string()]);
        assert!(e.state.read().await.reconcile_tokens.is_empty());
        assert_eq!(attempt(&e, &api, "b", dec!(0.21), Instant::now()).await, Some(Outcome::Placed));
    }

    /// Unchanged: a check that a newer unclear placement made out of date still
    /// cancels the strays its listing found. Only the mark is left to a later
    /// check.
    #[tokio::test(start_paused = true)]
    async fn an_outdated_check_still_cancels_the_strays_it_found_but_keeps_the_mark() {
        let e = env_with_book(vec![leg("a", dec!(0.01))]);
        let api = Fake::new(dec!(0.01), dec!(0.01));
        api.open.lock().unwrap().insert(TOKEN.into(), vec!["old-stray".into()]);
        let (check, list) = check_with_the_listing_held(&e, &api).await;
        api.script(Err("placing the order timed out after 15s"));
        assert_eq!(attempt(&e, &api, "a", dec!(0.21), Instant::now()).await, Some(Outcome::Outage { tries: 1 }));
        list.notify_one();
        assert_eq!(check.await.unwrap(), 1);
        assert_eq!(*api.bulk_cancelled.lock().unwrap(), vec!["old-stray".to_string()]);
        let s = e.state.read().await;
        assert!(s.reconcile_tokens.contains(TOKEN), "a's placement is still to be checked");
        assert!(s.reconciling.is_empty(), "the check slot is freed");
    }

    /// A leg's order filled (or was cancelled by hand on Polymarket): it is no
    /// longer listed, and Polymarket confirms it gone by its id. The order
    /// check frees the leg, pauses it (saved) and says so: the owner resumes
    /// it when ready. Before, the check only looked for orders no leg
    /// tracked: the leg stayed Live on an order that no longer existed.
    #[tokio::test(start_paused = true)]
    async fn an_order_that_filled_pauses_its_leg_once_the_check_confirms_it_gone() {
        let e = env_with_book(vec![leg("a", dec!(0.01))]);
        let api = Fake::new(dec!(0.01), dec!(0.01));
        *api.keeps_book.lock().unwrap() = true;
        assert_eq!(attempt(&e, &api, "a", dec!(0.21), Instant::now()).await, Some(Outcome::Placed));
        api.take_off_book("0xorder-1"); // filled
        assert_eq!(reconcile(&*api, &e.state, &e.alerter, TOKEN).await, 0, "nothing to cancel");
        let s = e.state.read().await;
        assert_eq!((s.order_status.get("a"), s.configs[0].paused), (Some(&OrderStatus::Idle), true));
        drop(s);
        let file = std::fs::read_to_string(e.dir.join("markets.json")).unwrap();
        let saved: Vec<MarketConfig> = serde_json::from_str(&file).unwrap();
        assert!(saved[0].paused, "the pause is saved");
        let said = alerts(&e);
        assert!(said.contains("Order missing: leg paused · leg a"), "{said}");
        for words in [
            "0xorder-1",
            "filled, or was cancelled outside Polyfarmer",
            "A fill shows in Positions",
            "The leg is paused: resume it from Farms when ready",
        ] {
            assert!(said.contains(words), "{words:?} in {said}");
        }
    }

    /// A listing can lag an order just placed: one it leaves out that
    /// Polymarket still has by its id is kept, with no alert.
    #[tokio::test(start_paused = true)]
    async fn a_live_order_not_listed_yet_is_kept() {
        let e = env_with_book(vec![leg("a", dec!(0.01))]);
        let api = Fake::new(dec!(0.01), dec!(0.01));
        *api.keeps_book.lock().unwrap() = true;
        let (check, list) = check_with_the_listing_held(&e, &api).await;
        assert_eq!(attempt(&e, &api, "a", dec!(0.21), Instant::now()).await, Some(Outcome::Placed));
        list.notify_one();
        assert_eq!(check.await.unwrap(), 0);
        assert_eq!(*api.looked_up.lock().unwrap(), vec!["0xorder-1".to_string()]);
        let live = OrderStatus::Live { order_id: "0xorder-1".into(), price: dec!(0.21) };
        let s = e.state.read().await;
        assert_eq!((s.order_status.get("a"), s.configs[0].paused), (Some(&live), false));
        assert!(!alerts(&e).contains("Order missing"));
    }

    /// A leg paused because its order is gone places nothing, however long it
    /// waits, until it is resumed; then it quotes as usual.
    #[tokio::test(start_paused = true)]
    async fn a_leg_paused_for_a_gone_order_places_nothing_until_resumed() {
        use crate::engine::quoter::QuoteAction;
        let e = env(vec![leg("a", dec!(0.01))]);
        // Best bid 25¢ with $750 of other bids: the leg quotes 22¢.
        let mut book = crate::engine::orderbook::TokenBook {
            best_bid: Some(dec!(0.25)),
            best_ask: Some(dec!(0.26)),
            ..Default::default()
        };
        book.bids.insert(dec!(0.25), dec!(3000));
        e.state.write().await.books.insert(TOKEN.into(), book);
        let decided =
            |s: &mut AppState, now: Instant| crate::engine::pairing::decide(s, |_| true, now).remove(0).action;
        let api = Fake::new(dec!(0.01), dec!(0.01));
        *api.keeps_book.lock().unwrap() = true;
        assert_eq!(attempt(&e, &api, "a", dec!(0.22), Instant::now()).await, Some(Outcome::Placed));
        api.take_off_book("0xorder-1"); // filled
        assert_eq!(reconcile(&*api, &e.state, &e.alerter, TOKEN).await, 0);
        for later in [0, 60, 600].map(Duration::from_secs) {
            let now = Instant::now() + later;
            assert_eq!(decided(&mut *e.state.write().await, now), QuoteAction::Hold, "{later:?}");
            assert_eq!(attempt(&e, &api, "a", dec!(0.22), now).await, None, "{later:?}");
        }
        assert_eq!(api.placed.lock().unwrap().len(), 1, "nothing placed while paused");

        e.state.write().await.configs[0].paused = false; // Resume, as the dashboard's does
        assert_eq!(decided(&mut *e.state.write().await, Instant::now()), QuoteAction::Place { price: dec!(0.22) });
        assert_eq!(attempt(&e, &api, "a", dec!(0.22), Instant::now()).await, Some(Outcome::Placed));
    }

    /// If saving that pause fails, the leg is still paused now and the user is
    /// told it would resume after a restart.
    #[tokio::test]
    async fn a_pause_for_a_gone_order_that_cannot_be_saved_is_reported() {
        let e = env(vec![leg("a", dec!(0.01))]);
        let api = Fake::new(dec!(0.01), dec!(0.01)); // lists nothing: the order is gone
        let live = OrderStatus::Live { order_id: "gone-a".into(), price: dec!(0.21) };
        e.state.write().await.order_status.insert("a".into(), live);
        // Make the save fail: markets.json becomes a directory.
        let file = e.dir.join("markets.json");
        std::fs::remove_file(&file).unwrap();
        std::fs::create_dir(&file).unwrap();
        assert_eq!(reconcile(&*api, &e.state, &e.alerter, TOKEN).await, 0);
        let s = e.state.read().await;
        assert_eq!((s.order_status.get("a"), s.configs[0].paused), (Some(&OrderStatus::Idle), true));
        drop(s);
        let said = alerts(&e);
        assert!(said.contains("'leg a' is paused but the pause could not be saved"), "{said}");
        assert!(said.contains("Order missing: leg paused · leg a"), "{said}");
    }

    /// Only a live order the listing leaves out is looked up: not a listed
    /// one, not one being cancelled (its cancel's confirmation settles it),
    /// and nothing when the listing fails. A failed lookup frees and pauses
    /// nothing; the next check asks again.
    #[tokio::test]
    async fn the_order_check_looks_up_only_a_live_order_its_listing_left_out() {
        let e = env(vec![leg("a", dec!(0.01)), leg("b", dec!(0.01)), leg("c", dec!(0.01))]);
        let api = Fake::new(dec!(0.01), dec!(0.01));
        let a = OrderStatus::Live { order_id: "listed-a".into(), price: dec!(0.2) };
        let b = OrderStatus::Cancelling { order_id: "gone-b".into(), since: std::time::Instant::now() };
        let c = OrderStatus::Live { order_id: "gone-c".into(), price: dec!(0.2) };
        for (id, st) in [("a", &a), ("b", &b), ("c", &c)] {
            e.state.write().await.order_status.insert(id.into(), st.clone());
        }
        api.open.lock().unwrap().insert(TOKEN.into(), vec!["listed-a".into()]);
        let statuses = |s: &AppState| ["a", "b", "c"].map(|id| s.order_status.get(id).cloned());
        let paused = |s: &AppState| s.configs.iter().map(|c| c.paused).collect::<Vec<_>>();
        *api.list_fails.lock().unwrap() = true;
        assert_eq!(reconcile(&*api, &e.state, &e.alerter, TOKEN).await, 0);
        assert!(api.looked_up.lock().unwrap().is_empty(), "a failed listing checks nothing");

        *api.list_fails.lock().unwrap() = false;
        api.lookups.lock().unwrap().push_back(Err("looking up order gone-c timed out after 10s".into()));
        assert_eq!(reconcile(&*api, &e.state, &e.alerter, TOKEN).await, 0);
        assert_eq!(statuses(&*e.state.read().await), [Some(a.clone()), Some(b.clone()), Some(c)], "nothing confirmed");
        assert_eq!(paused(&*e.state.read().await), [false; 3], "nothing confirmed");
        assert_eq!(reconcile(&*api, &e.state, &e.alerter, TOKEN).await, 0);
        assert_eq!(*api.looked_up.lock().unwrap(), vec!["gone-c".to_string(), "gone-c".to_string()]);
        assert_eq!(statuses(&*e.state.read().await), [Some(a), Some(b), Some(OrderStatus::Idle)]);
        assert_eq!(paused(&*e.state.read().await), [false, false, true]);
        assert!(api.bulk_cancelled.lock().unwrap().is_empty());
    }

    /// The leg moves on while its old order is looked up (a re-peg's cancel of
    /// it is confirmed and a new order lands): the old order's confirmation
    /// frees and pauses nothing, and the newer order stays tracked. A stray order found
    /// by the same check is cancelled meanwhile, not after the slow lookup.
    #[tokio::test(start_paused = true)]
    async fn a_newer_order_survives_the_lookup_of_the_old_one() {
        let e = env_with_book(vec![leg("a", dec!(0.01))]);
        let api = Fake::new(dec!(0.01), dec!(0.01));
        *api.keeps_book.lock().unwrap() = true;
        assert_eq!(attempt(&e, &api, "a", dec!(0.21), Instant::now()).await, Some(Outcome::Placed));
        api.open.lock().unwrap().insert(TOKEN.into(), vec!["stray".into()]); // 0xorder-1 filled
        let reply = Arc::new(tokio::sync::Notify::new());
        *api.lookup_gate.lock().unwrap() = Some(Arc::clone(&reply));
        let check = tokio::spawn({
            let (api, state, alerter) = (Arc::clone(&api), Arc::clone(&e.state), Arc::clone(&e.alerter));
            async move { reconcile(&*api, &state, &alerter, TOKEN).await }
        });
        tokio::time::sleep(Duration::from_millis(10)).await;
        assert_eq!(*api.looked_up.lock().unwrap(), vec!["0xorder-1".to_string()], "its lookup is out");
        assert_eq!(*api.bulk_cancelled.lock().unwrap(), vec!["stray".to_string()], "not held up by the lookup");
        assert!(begin_cancel(&mut *e.state.write().await, "a", "0xorder-1"));
        cancel_deactivated(&*api, &e.state, &e.alerter, "a", "0xorder-1").await;
        assert_eq!(attempt(&e, &api, "a", dec!(0.22), Instant::now()).await, Some(Outcome::Placed));

        reply.notify_one();
        assert_eq!(check.await.unwrap(), 1);
        let newer = OrderStatus::Live { order_id: "0xorder-2".into(), price: dec!(0.22) };
        let s = e.state.read().await;
        assert_eq!((s.order_status.get("a"), s.configs[0].paused), (Some(&newer), false));
        assert!(!alerts(&e).contains("Order missing"));
    }

    /// The bot's own sweeps cancel every order while their legs still show
    /// them live: when the feed drops, when the heartbeat is lost, and at
    /// shutdown. An order check whose lookup comes back meanwhile finds the
    /// order cancelled, by the bot itself: the leg is neither freed nor paused
    /// (the sweep settles it), nothing is saved and nothing is said.
    #[tokio::test(start_paused = true)]
    async fn an_order_the_bots_own_sweep_cancelled_pauses_nothing() {
        /// A sweep's name, and how it starts: the flag it sets.
        type Sweep = (&'static str, fn(&mut AppState));
        let sweeps: [Sweep; 3] = [
            ("the feed dropped", |s| s.feed_down = true),
            ("the heartbeat was lost", |s| s.heartbeat_paused = true),
            ("shutting down", |s| s.stopping = true),
        ];
        for (sweep, starts) in sweeps {
            let e = env(vec![leg("a", dec!(0.01))]);
            let api = Fake::new(dec!(0.01), dec!(0.01)); // lists nothing: the sweep took the order down
            let live = OrderStatus::Live { order_id: "o1".into(), price: dec!(0.2) };
            e.state.write().await.order_status.insert("a".into(), live.clone());
            let reply = Arc::new(tokio::sync::Notify::new());
            *api.lookup_gate.lock().unwrap() = Some(Arc::clone(&reply));
            let check = tokio::spawn({
                let (api, state, alerter) = (Arc::clone(&api), Arc::clone(&e.state), Arc::clone(&e.alerter));
                async move { reconcile(&*api, &state, &alerter, TOKEN).await }
            });
            tokio::time::sleep(Duration::from_millis(10)).await;
            assert_eq!(*api.looked_up.lock().unwrap(), vec!["o1".to_string()], "{sweep}: its lookup is out");
            starts(&mut *e.state.write().await);
            reply.notify_one();
            check.await.unwrap();
            let s = e.state.read().await;
            assert_eq!((s.order_status.get("a"), s.configs[0].paused), (Some(&live), false), "{sweep}");
            drop(s);
            let file = std::fs::read_to_string(e.dir.join("markets.json")).unwrap();
            let saved: Vec<MarketConfig> = serde_json::from_str(&file).unwrap();
            assert!(!saved[0].paused, "{sweep}: nothing saved");
            assert!(!alerts(&e).contains("Order missing"), "{sweep}");
        }
    }

    /// A lookup that finds the order filled (MATCHED) pauses its leg even
    /// while one of the bot's own sweeps runs: a sweep cancels orders, it
    /// never fills one, and at shutdown nothing else would see this fill.
    #[tokio::test(start_paused = true)]
    async fn an_order_found_filled_pauses_its_leg_even_during_the_bots_own_sweep() {
        type Sweep = (&'static str, fn(&mut AppState));
        let sweeps: [Sweep; 3] = [
            ("the feed dropped", |s| s.feed_down = true),
            ("the heartbeat was lost", |s| s.heartbeat_paused = true),
            ("shutting down", |s| s.stopping = true),
        ];
        for (sweep, starts) in sweeps {
            let e = env(vec![leg("a", dec!(0.01))]);
            let api = Fake::new(dec!(0.01), dec!(0.01));
            let live = OrderStatus::Live { order_id: "o1".into(), price: dec!(0.2) };
            e.state.write().await.order_status.insert("a".into(), live);
            api.fill("o1");
            let reply = Arc::new(tokio::sync::Notify::new());
            *api.lookup_gate.lock().unwrap() = Some(Arc::clone(&reply));
            let check = tokio::spawn({
                let (api, state, alerter) = (Arc::clone(&api), Arc::clone(&e.state), Arc::clone(&e.alerter));
                async move { reconcile(&*api, &state, &alerter, TOKEN).await }
            });
            tokio::time::sleep(Duration::from_millis(10)).await;
            assert_eq!(*api.looked_up.lock().unwrap(), vec!["o1".to_string()], "{sweep}: its lookup is out");
            starts(&mut *e.state.write().await);
            reply.notify_one();
            check.await.unwrap();
            assert_paused_for_fill(&e, "a", OrderStatus::Idle, None).await;
        }
    }

    /// A slow lookup doesn't hold the market's check: a placement there that
    /// goes unclear meanwhile still gets its own check two seconds later,
    /// which lists the market and cancels the order that landed.
    #[tokio::test(start_paused = true)]
    async fn a_slow_lookup_does_not_hold_up_the_check_after_an_unclear_placement() {
        let e = env_with_book(vec![leg("a", dec!(0.01)), leg("b", dec!(0.01))]);
        let api = Fake::new(dec!(0.01), dec!(0.01));
        let live = OrderStatus::Live { order_id: "gone-a".into(), price: dec!(0.2) };
        e.state.write().await.order_status.insert("a".into(), live);
        let reply = Arc::new(tokio::sync::Notify::new());
        *api.lookup_gate.lock().unwrap() = Some(Arc::clone(&reply));
        let check = tokio::spawn({
            let (api, state, alerter) = (Arc::clone(&api), Arc::clone(&e.state), Arc::clone(&e.alerter));
            async move { reconcile(&*api, &state, &alerter, TOKEN).await }
        });
        tokio::time::sleep(Duration::from_millis(10)).await;
        assert_eq!(*api.looked_up.lock().unwrap(), vec!["gone-a".to_string()], "a's lookup is out");

        api.script(Err("placing the order timed out after 15s"));
        assert_eq!(attempt(&e, &api, "b", dec!(0.21), Instant::now()).await, Some(Outcome::Outage { tries: 1 }));
        api.open.lock().unwrap().insert(TOKEN.into(), vec!["landed-anyway".into()]);
        tokio::time::sleep(RECONCILE_AFTER_UNCLEAR + Duration::from_millis(50)).await;
        assert_eq!(*api.bulk_cancelled.lock().unwrap(), vec!["landed-anyway".to_string()]);
        assert!(e.state.read().await.reconcile_tokens.is_empty(), "b's market is checked clean");

        *api.lookup_gate.lock().unwrap() = None;
        reply.notify_waiters();
        check.await.unwrap();
        tokio::time::sleep(Duration::from_millis(10)).await;
        assert!(e.state.read().await.configs[0].paused, "a's order is gone all the same");
    }

    #[test]
    fn outages_and_rejections_are_told_apart() {
        for t in [
            "Internal: error sending request",
            "Status: error(500 Internal Server Error) making POST call",
            "Status: error(429 Too Many Requests) making POST call",
            "Synchronization: …",
            "request timed out",
        ] {
            assert!(is_transient(t), "{t}");
        }
        for r in [
            "Status: error(400 Bad Request) making POST call to /order with invalid order",
            "Validation: invalid: price 0.205 has 3 decimal places",
            "order rejected: order size below minimum",
            "Geoblock: trading restricted in your region",
        ] {
            assert!(!is_transient(r), "{r}");
        }
    }

    /// Minimum-size rejections are told apart from the rest, and only they
    /// change the pause alert's reason; every other rejection keeps the generic
    /// "placements in a row were rejected" reason.
    #[test]
    fn only_a_minimum_size_rejection_is_explained_plainly() {
        let polymarket = "order 0x1 is invalid. Size (4.88) lower than the minimum: 5";
        for t in [polymarket, "order rejected: order size below minimum"] {
            assert!(is_too_small(t), "{t}");
        }
        for (t, said) in [
            (
                "order 0.213 is invalid: breaks minimum tick size rule: 0.01",
                "order 0.213 is invalid: breaks minimum tick size rule: 0.01",
            ),
            ("not enough balance / allowance", "not enough balance / allowance"),
            ("Status: error(400 Bad Request) making POST call to /order with invalid amount", "invalid amount"),
        ] {
            assert!(!is_too_small(t), "{t}");
            assert_eq!(
                pause_reason(t, Some(dec!(4.88))),
                format!("3 placements in a row were rejected. Last reason: {said}\nFix the leg (Edit) and Resume.")
            );
        }
        assert_eq!(
            pause_reason(polymarket, Some(dec!(4.88))),
            format!(
                "Order too small: 4.88 shares, below Polymarket's minimum. Raise the size in Edit.\nPolymarket said: \
                 {polymarket}"
            )
        );
        assert!(pause_reason(polymarket, Some(dec!(2.60))).starts_with("Order too small: 2.6 shares, below"));
        // No order was built (the tick couldn't be read): nothing to explain.
        assert_eq!(
            pause_reason(polymarket, None),
            format!("3 placements in a row were rejected. Last reason: {polymarket}\nFix the leg (Edit) and Resume.")
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_success_clears_the_failure_count_and_the_delay() {
        let e = env_with_book(vec![leg("a", dec!(0.01))]);
        let api = Fake::new(dec!(0.01), dec!(0.01));
        api.script(Err("Status: error(400 Bad Request) making POST call to /order with invalid"));
        assert_eq!(attempt(&e, &api, "a", dec!(0.21), Instant::now()).await, Some(Outcome::Failed { failures: 1 }));
        tokio::time::advance(Duration::from_secs(3)).await;
        assert_eq!(attempt(&e, &api, "a", dec!(0.21), Instant::now()).await, Some(Outcome::Placed));
        let s = e.state.read().await;
        assert!(s.place_failures.is_empty() && s.place_retry_at.is_empty());
    }

    /// "Not enough balance": the first time it retries once after a short wait
    /// (collateral can be locked while a fill settles); again within the window
    /// it pauses the leg, saves that, marks it for the dashboard and alerts once.
    /// It is never a placement failure.
    #[tokio::test]
    async fn not_enough_balance_retries_once_then_pauses() {
        let e = env_with_book(vec![leg("a", dec!(0.01))]);
        let api = Fake::new(dec!(0.01), dec!(0.01));
        let now = Instant::now();
        api.script(Err("not enough balance / allowance"));
        assert_eq!(attempt(&e, &api, "a", dec!(0.21), now).await, Some(Outcome::Settling));
        {
            let s = e.state.read().await;
            assert!(s.place_failures.is_empty(), "not a failure");
            assert_eq!(s.order_status.get("a"), Some(&OrderStatus::Idle));
            assert!(s
                .place_retry_at
                .get("a")
                .is_some_and(|t| *t >= now + LOW_BALANCE_RETRY - Duration::from_millis(50)));
            assert!(!s.configs[0].paused && s.low_balance_paused.is_empty());
        }
        // The retry waits.
        assert_eq!(attempt(&e, &api, "a", dec!(0.21), Instant::now()).await, None, "held until the retry time");

        // Second refusal: paused, saved, shown, one alert.
        api.script(Err("not enough balance / allowance"));
        let later = Instant::now() + LOW_BALANCE_RETRY + Duration::from_millis(10);
        assert_eq!(attempt(&e, &api, "a", dec!(0.21), later).await, Some(Outcome::PausedNoBalance));
        {
            let s = e.state.read().await;
            assert!(s.configs[0].paused && s.low_balance_paused.contains("a"));
            assert!(s.place_failures.is_empty() && s.low_balance_since.is_empty());
            assert_eq!(s.order_status.get("a"), Some(&OrderStatus::Idle), "no order left");
        }
        let saved: Vec<MarketConfig> =
            serde_json::from_str(&std::fs::read_to_string(e.dir.join("markets.json")).unwrap()).unwrap();
        assert!(saved[0].paused, "the pause is saved");
        let text = alerts(&e);
        assert_eq!(text.matches("Not enough balance on Polymarket").count(), 1, "{text}");
        assert!(!text.contains("Order placement failed"), "{text}");
    }

    /// A second refusal pauses the leg however late it comes: depth or the
    /// two-sided rule may hold the retry back a long time, and counting it as a
    /// fresh "first" refusal would cycle the leg forever without a "No balance"
    /// status.
    #[tokio::test(start_paused = true)]
    async fn a_late_second_refusal_still_pauses() {
        let e = env_with_book(vec![leg("a", dec!(0.01))]);
        let api = Fake::new(dec!(0.01), dec!(0.01));
        api.script(Err("not enough balance / allowance"));
        assert_eq!(attempt(&e, &api, "a", dec!(0.21), Instant::now()).await, Some(Outcome::Settling));
        tokio::time::advance(Duration::from_secs(600)).await; // held back for 10 minutes
        api.script(Err("not enough balance / allowance"));
        assert_eq!(attempt(&e, &api, "a", dec!(0.21), Instant::now()).await, Some(Outcome::PausedNoBalance));
        assert!(e.state.read().await.low_balance_paused.contains("a"));
    }

    /// Another outcome between two refusals starts over: the next refusal is a
    /// "first" one again (retry, not pause).
    #[tokio::test(start_paused = true)]
    async fn another_outcome_between_refusals_starts_over() {
        let e = env_with_book(vec![leg("a", dec!(0.01))]);
        let api = Fake::new(dec!(0.01), dec!(0.01));
        api.script(Err("not enough balance / allowance"));
        assert_eq!(attempt(&e, &api, "a", dec!(0.21), Instant::now()).await, Some(Outcome::Settling));
        tokio::time::sleep(LOW_BALANCE_RETRY + Duration::from_millis(10)).await;
        api.script(Err("Status: error(400 Bad Request) making POST call to /order with invalid"));
        assert_eq!(attempt(&e, &api, "a", dec!(0.21), Instant::now()).await, Some(Outcome::Failed { failures: 1 }));
        tokio::time::sleep(Duration::from_secs(3)).await;
        api.script(Err("not enough balance / allowance"));
        assert_eq!(attempt(&e, &api, "a", dec!(0.21), Instant::now()).await, Some(Outcome::Settling));
        assert!(!e.state.read().await.configs[0].paused);
    }

    #[tokio::test]
    async fn a_successful_place_forgets_an_earlier_low_balance() {
        let e = env_with_book(vec![leg("a", dec!(0.01))]);
        let api = Fake::new(dec!(0.01), dec!(0.01));
        api.script(Err("not enough balance / allowance"));
        assert_eq!(attempt(&e, &api, "a", dec!(0.21), Instant::now()).await, Some(Outcome::Settling));
        api.script(Ok(()));
        let later = Instant::now() + LOW_BALANCE_RETRY + Duration::from_millis(10);
        assert_eq!(attempt(&e, &api, "a", dec!(0.21), later).await, Some(Outcome::Placed));
        assert!(e.state.read().await.low_balance_since.is_empty());
        // So a later refusal is a fresh first one: retry, not pause.
        {
            let mut s = e.state.write().await;
            s.order_status.insert("a".into(), OrderStatus::Idle);
        }
        api.script(Err("not enough balance / allowance"));
        let much_later = later + Duration::from_secs(1);
        assert_eq!(attempt(&e, &api, "a", dec!(0.21), much_later).await, Some(Outcome::Settling));
        assert!(!e.state.read().await.configs[0].paused);
    }

    fn live(id: &str) -> OrderStatus {
        OrderStatus::Live { order_id: id.into(), price: dec!(0.2) }
    }
    fn cancelling_status(id: &str) -> OrderStatus {
        OrderStatus::Cancelling { order_id: id.into(), since: std::time::Instant::now() }
    }

    /// A cancel only claims the order the leg still holds: never a newer one put
    /// up in between (that one would be overwritten and left resting untracked).
    #[tokio::test]
    async fn a_cancel_only_claims_the_order_the_leg_still_holds() {
        let e = env(vec![leg("a", dec!(0.01))]);
        let mut s = e.state.write().await;
        s.order_status.insert("a".into(), live("old"));
        assert!(begin_cancel(&mut s, "a", "old"));
        assert!(matches!(s.order_status.get("a"), Some(OrderStatus::Cancelling { order_id, .. }) if order_id == "old"));
        // Already being cancelled (the two-sided rule marks it at decision time): fine.
        assert!(begin_cancel(&mut s, "a", "old"));
        // A replace put up "new" meanwhile: the decision about "old" touches nothing.
        s.order_status.insert("a".into(), live("new"));
        assert!(!begin_cancel(&mut s, "a", "old"));
        assert_eq!(s.order_status.get("a"), Some(&live("new")));
        s.order_status.insert("a".into(), cancelling_status("new"));
        assert!(!begin_cancel(&mut s, "a", "old"));
        for st in [OrderStatus::Idle, OrderStatus::Placing { price: dec!(0.2) }] {
            s.order_status.insert("a".into(), st.clone());
            assert!(!begin_cancel(&mut s, "a", "old"));
            assert_eq!(s.order_status.get("a"), Some(&st), "untouched");
        }
        assert!(!begin_cancel(&mut s, "gone", "old"), "a removed leg");
    }

    /// A paused/expired leg with no order at decision time: a placement still in
    /// flight keeps the leg (its BUY may still land), and one that landed
    /// meanwhile is cancelled — never marked Idle while its order rests on the book.
    #[tokio::test]
    async fn settling_a_paused_leg_cancels_an_order_that_landed_meanwhile() {
        let e = env(vec![leg("a", dec!(0.01))]);
        let mut s = e.state.write().await;
        s.order_status.insert("a".into(), OrderStatus::Placing { price: dec!(0.2) });
        assert_eq!(settle_unplaced(&mut s, "a"), None);
        assert_eq!(s.order_status.get("a"), Some(&OrderStatus::Placing { price: dec!(0.2) }));

        s.order_status.insert("a".into(), live("landed"));
        assert_eq!(settle_unplaced(&mut s, "a").as_deref(), Some("landed"));
        assert!(
            matches!(s.order_status.get("a"), Some(OrderStatus::Cancelling { order_id, .. }) if order_id == "landed")
        );

        // Already cancelling, or idle: nothing to do.
        assert_eq!(settle_unplaced(&mut s, "a"), None);
        s.order_status.insert("a".into(), OrderStatus::Idle);
        assert_eq!(settle_unplaced(&mut s, "a"), None);
        assert_eq!(s.order_status.get("a"), Some(&OrderStatus::Idle));
    }

    #[test]
    fn low_balance_is_recognised_whatever_the_case() {
        assert!(is_low_balance("not enough balance / allowance"));
        assert!(is_low_balance("PolyApi: Not Enough Balance"));
        assert!(!is_low_balance("invalid tick size"));
    }

    /// A decision made a moment ago must not place on a leg that has since been
    /// paused, expired or removed (the claim re-checks the leg itself).
    #[tokio::test]
    async fn the_claim_rechecks_a_paused_expired_or_removed_leg() {
        let e = env(vec![leg("a", dec!(0.01))]);
        let mut s = e.state.write().await;
        let claim = |s: &mut AppState, id: &str| begin_place(s, id, dec!(0.2), Instant::now());
        s.configs[0].paused = true;
        assert_eq!(claim(&mut s, "a"), None, "paused since the decision");
        s.configs[0].paused = false;
        s.low_balance_paused.insert("a".into());
        assert_eq!(claim(&mut s, "a"), None, "stopped for lack of funds");
        s.low_balance_paused.clear();
        s.configs[0].expires_at = chrono::Utc::now() - chrono::Duration::seconds(1);
        assert_eq!(claim(&mut s, "a"), None, "expired");
        assert_eq!(s.order_status.get("a"), None, "none of these left a status behind");
        // Removed: no phantom "Placing" entry for a leg that no longer exists.
        assert_eq!(claim(&mut s, "gone"), None);
        assert!(!s.order_status.contains_key("gone"));
        s.configs[0].expires_at = chrono::Utc::now() + chrono::Duration::hours(1);
        assert!(claim(&mut s, "a").is_some(), "a live leg still places");
    }

    /// While the market feed is down (books cleared, bulk cancel in progress),
    /// nothing is placed — not even from a decision made just before the drop.
    #[tokio::test]
    async fn nothing_is_placed_while_the_feed_is_down() {
        let e = env(vec![leg("a", dec!(0.01))]);
        let mut s = e.state.write().await;
        s.feed_down = true;
        assert_eq!(begin_place(&mut s, "a", dec!(0.2), Instant::now()), None);
        assert_eq!(s.order_status.get("a"), None, "untouched");
        s.feed_down = false;
        // Shutting down: refused too, so nothing lands after the final cancel.
        s.stopping = true;
        assert_eq!(begin_place(&mut s, "a", dec!(0.2), Instant::now()), None);
        s.stopping = false;
        assert!(begin_place(&mut s, "a", dec!(0.2), Instant::now()).is_some());
    }

    #[tokio::test]
    async fn begin_place_respects_heartbeat_and_status() {
        let e = env(vec![leg("a", dec!(0.01))]);
        let mut s = e.state.write().await;
        s.heartbeat_paused = true;
        assert!(begin_place(&mut s, "a", dec!(0.21), Instant::now()).is_none());
        s.heartbeat_paused = false;
        assert!(begin_place(&mut s, "a", dec!(0.21), Instant::now()).is_some());
        assert!(begin_place(&mut s, "a", dec!(0.21), Instant::now()).is_none(), "already placing");
    }

    #[tokio::test]
    async fn apply_tick_change_is_a_no_op_for_other_tokens_and_equal_ticks() {
        let e = env(vec![leg("a", dec!(0.01))]);
        assert!(apply_tick_change(&e.state, &e.alerter, "123", dec!(0.001)).await.is_empty());
        assert!(apply_tick_change(&e.state, &e.alerter, TOKEN, dec!(0.01)).await.is_empty());
        let changed = apply_tick_change(&e.state, &e.alerter, TOKEN, dec!(0.001)).await;
        assert_eq!(changed, vec!["leg a (1¢ → 0.1¢)".to_string()]);
    }

    // ── races and failure paths ──────────────────────────────────────────

    #[tokio::test]
    async fn a_late_failure_does_not_touch_a_newer_attempt() {
        let e = env(vec![leg("a", dec!(0.01))]);
        let api = Fake::new(dec!(0.01), dec!(0.01));
        api.script(Err("upstream error 500"));
        let old = begin_place(&mut *e.state.write().await, "a", dec!(0.21), Instant::now()).unwrap();
        // A reconnect resets the leg and a new attempt claims it.
        e.state.write().await.order_status.insert("a".into(), OrderStatus::Idle);
        let new = begin_place(&mut *e.state.write().await, "a", dec!(0.21), Instant::now()).unwrap();
        assert_ne!(old, new);
        assert_eq!(run(&e, &api, "a", old, dec!(0.21), dec!(0.01)).await, Outcome::Superseded);
        let s = e.state.read().await;
        assert_eq!(s.order_status.get("a"), Some(&OrderStatus::Placing { price: dec!(0.21) }), "newer claim kept");
        assert_eq!(s.place_attempt.get("a"), Some(&new));
        assert!(s.place_failures.is_empty() && s.place_retry_at.is_empty(), "no failure charged to it");
    }

    #[tokio::test]
    async fn an_attempt_that_lost_its_slot_before_the_post_sends_nothing() {
        let e = env(vec![leg("a", dec!(0.01))]);
        let api = Fake::new(dec!(0.01), dec!(0.01));
        let old = begin_place(&mut *e.state.write().await, "a", dec!(0.21), Instant::now()).unwrap();
        e.state.write().await.order_status.insert("a".into(), OrderStatus::Idle);
        let _new = begin_place(&mut *e.state.write().await, "a", dec!(0.21), Instant::now()).unwrap();
        assert_eq!(run(&e, &api, "a", old, dec!(0.21), dec!(0.01)).await, Outcome::Superseded);
        assert!(api.placed.lock().unwrap().is_empty(), "no POST for a slot it no longer holds");
        assert!(api.cancelled.lock().unwrap().is_empty(), "so nothing to cancel");
        assert!(matches!(e.state.read().await.order_status.get("a"), Some(OrderStatus::Placing { .. })));
    }

    /// An attempt sends its POST at 21¢; while the answer is held, the leg is
    /// reset and a newer attempt claims it; then the answer comes. Returns the
    /// old attempt's outcome and the newer attempt.
    async fn superseded_with_the_post_out(e: &Env, api: &Arc<Fake>) -> (Outcome, u64) {
        let answer = Arc::new(tokio::sync::Notify::new());
        *api.place_gate.lock().unwrap() = Some(Arc::clone(&answer));
        let old = begin_place(&mut *e.state.write().await, "a", dec!(0.21), Instant::now()).unwrap();
        let (state, alerter) = (Arc::clone(&e.state), Arc::clone(&e.alerter));
        let call = tokio::spawn(run_place(
            Arc::clone(api),
            state,
            alerter,
            "a".into(),
            old,
            TOKEN.into(),
            dec!(150),
            dec!(0.21),
            dec!(0.01),
        ));
        tokio::time::sleep(Duration::from_millis(10)).await;
        assert!(!call.is_finished(), "the POST is out, its answer held");
        e.state.write().await.order_status.insert("a".into(), OrderStatus::Idle);
        let new = begin_place(&mut *e.state.write().await, "a", dec!(0.21), Instant::now()).unwrap();
        answer.notify_one();
        (call.await.unwrap(), new)
    }

    /// Unchanged: the slot is lost while the POST is out. The order it gets
    /// back is cancelled as an orphan, never tracked, and the newer claim kept.
    #[tokio::test(start_paused = true)]
    async fn a_late_success_with_the_post_out_is_cancelled_as_an_orphan() {
        let e = env_with_book(vec![leg("a", dec!(0.01))]);
        let api = Fake::new(dec!(0.01), dec!(0.01));
        let (outcome, new) = superseded_with_the_post_out(&e, &api).await;
        assert_eq!(outcome, Outcome::Superseded);
        assert_eq!(*api.placed.lock().unwrap(), vec![dec!(0.21)]);
        assert_eq!(*api.cancelled.lock().unwrap(), vec!["0xorder".to_string()], "the stray order is cancelled");
        let s = e.state.read().await;
        assert_eq!(s.order_status.get("a"), Some(&OrderStatus::Placing { price: dec!(0.21) }), "newer claim kept");
        assert_eq!(s.place_attempt.get("a"), Some(&new));
        assert!(!s.placed_orders.contains_key("0xorder"));
    }

    /// The leg moves on to a newer order while an old POST is out; the old
    /// order lands, an orphan, and has filled at once: its cancel is answered
    /// "order already matched". The leg is paused (saved) with an "Order
    /// filled" alert; the newer order stays tracked, and the paused leg's
    /// next decision takes it down.
    #[tokio::test(start_paused = true)]
    async fn an_orphan_that_filled_pauses_its_leg_and_its_newer_order_comes_down() {
        use crate::engine::quoter::{DeactivateReason, QuoteAction};
        let e = env_with_book(vec![leg("a", dec!(0.01))]);
        let api = Fake::new(dec!(0.01), dec!(0.01));
        let answer = Arc::new(tokio::sync::Notify::new());
        *api.place_gate.lock().unwrap() = Some(Arc::clone(&answer));
        let old = begin_place(&mut *e.state.write().await, "a", dec!(0.21), Instant::now()).unwrap();
        let call = tokio::spawn(run_place(
            Arc::clone(&api),
            Arc::clone(&e.state),
            Arc::clone(&e.alerter),
            "a".into(),
            old,
            TOKEN.into(),
            dec!(150),
            dec!(0.21),
            dec!(0.01),
        ));
        tokio::time::sleep(Duration::from_millis(10)).await;
        let newer = OrderStatus::Live { order_id: "newer".into(), price: dec!(0.22) };
        e.state.write().await.order_status.insert("a".into(), newer.clone());
        api.fill("0xorder");
        answer.notify_one();
        assert_eq!(call.await.unwrap(), Outcome::Superseded);
        assert_paused_for_fill(&e, "a", newer, None).await;
        let next = crate::engine::pairing::decide(&mut *e.state.write().await, |_| true, Instant::now());
        let down = QuoteAction::Deactivate { order_id: Some("newer".into()), reason: DeactivateReason::Paused };
        assert_eq!(next[0].action, down);
    }

    /// Unchanged: an orphan whose cancel is confirmed plainly ("canceled")
    /// leaves its leg as it is: nothing is paused, saved or said.
    #[tokio::test]
    async fn an_orphan_cancelled_plainly_pauses_nothing() {
        let e = env(vec![leg("a", dec!(0.01))]);
        let api = Fake::new(dec!(0.01), dec!(0.01));
        cancel_orphan(&*api, &e.state, &e.alerter, "a", "orph").await;
        assert!(!e.state.read().await.configs[0].paused);
        assert!(alerts(&e).is_empty(), "{}", alerts(&e));
    }

    /// A fill found for a leg removed meanwhile is still reported, with no
    /// leg to pause: nothing is saved, and the alert doesn't speak of a pause.
    #[tokio::test]
    async fn a_fill_of_a_removed_leg_is_reported_and_saves_nothing() {
        let e = env(vec![leg("a", dec!(0.01))]);
        let api = Fake::new(dec!(0.01), dec!(0.01));
        e.state.write().await.configs.clear(); // removed from the dashboard, not saved yet
        api.fill("orph");
        cancel_orphan(&*api, &e.state, &e.alerter, "a", "orph").await;
        let said = alerts(&e);
        assert!(said.contains("Order filled · a: BUY filled.") && !said.contains("paused"), "{said}");
        assert_eq!(saved_ticks(&e).len(), 1, "markets.json untouched");
    }

    /// Unchanged: the slot is lost while the POST is out, and the POST is then
    /// rejected. No failure is charged and the newer claim is untouched.
    #[tokio::test(start_paused = true)]
    async fn a_late_failure_with_the_post_out_does_not_touch_a_newer_attempt() {
        let e = env_with_book(vec![leg("a", dec!(0.01))]);
        let api = Fake::new(dec!(0.01), dec!(0.01));
        api.script(Err("upstream error 500"));
        let (outcome, new) = superseded_with_the_post_out(&e, &api).await;
        assert_eq!(outcome, Outcome::Superseded);
        assert!(api.scripted.lock().unwrap().is_empty(), "the POST reached Polymarket");
        let s = e.state.read().await;
        assert_eq!(s.order_status.get("a"), Some(&OrderStatus::Placing { price: dec!(0.21) }), "newer claim kept");
        assert_eq!(s.place_attempt.get("a"), Some(&new));
        assert!(s.place_failures.is_empty() && s.place_retry_at.is_empty(), "no failure charged to it");
    }

    /// Unchanged: a placement settled (a pause) while its POST is out, and
    /// then refused, or answered unclearly, frees the leg with nothing
    /// charged to it. An unclear answer still holds its market until its
    /// open orders are checked.
    #[tokio::test(start_paused = true)]
    async fn a_settled_post_that_is_refused_frees_the_leg_with_nothing_charged() {
        for refusal in [
            "Status: error(400 Bad Request) making POST call to /order with invalid",
            "not enough balance",
            "Internal: error sending request",
        ] {
            let e = env_with_book(vec![leg("a", dec!(0.01))]);
            let api = Fake::new(dec!(0.01), dec!(0.01));
            api.script(Err(refusal));
            let answer = Arc::new(tokio::sync::Notify::new());
            *api.place_gate.lock().unwrap() = Some(Arc::clone(&answer));
            let claimed = begin_place(&mut *e.state.write().await, "a", dec!(0.21), Instant::now()).unwrap();
            let call = tokio::spawn(run_place(
                Arc::clone(&api),
                Arc::clone(&e.state),
                Arc::clone(&e.alerter),
                "a".into(),
                claimed,
                TOKEN.into(),
                dec!(150),
                dec!(0.21),
                dec!(0.01),
            ));
            tokio::time::sleep(Duration::from_millis(10)).await;
            assert!(!call.is_finished(), "the POST is out, its answer held");
            {
                let mut s = e.state.write().await;
                s.configs[0].paused = true;
                assert_eq!(settle_unplaced(&mut s, "a"), None);
            }
            answer.notify_one();
            assert_eq!(call.await.unwrap(), Outcome::Superseded, "{refusal}");
            let s = e.state.read().await;
            assert_eq!(s.order_status.get("a"), Some(&OrderStatus::Idle), "{refusal}");
            assert!(s.place_failures.is_empty() && s.place_retry_at.is_empty() && s.place_outage.is_empty());
            assert!(s.low_balance_since.is_empty() && s.low_balance_paused.is_empty(), "{refusal}");
            assert_eq!(s.reconcile_tokens.contains(TOKEN), is_transient(refusal), "{refusal}");
        }
    }

    /// Unchanged: the tick read before the POST finds the market moved to 1¢,
    /// where 21.3¢ doesn't fit. Nothing is sent; the leg re-quotes at once on
    /// the adopted tick, with no failure.
    #[tokio::test]
    async fn a_tick_change_found_before_the_post_requotes_without_sending() {
        let e = env(vec![leg("a", dec!(0.001))]);
        let api = Fake::new(dec!(0.01), dec!(0.01));
        assert_eq!(attempt(&e, &api, "a", dec!(0.213), Instant::now()).await, Some(Outcome::Requote));
        assert!(api.placed.lock().unwrap().is_empty());
        let s = e.state.read().await;
        assert_eq!(s.order_status.get("a"), Some(&OrderStatus::Idle));
        assert!(s.place_attempt.is_empty() && s.place_failures.is_empty() && s.place_retry_at.is_empty());
        assert_eq!(s.configs[0].tick_size, dec!(0.01));
    }

    /// The tick couldn't be read because the network failed: nothing is placed
    /// on an unknown tick, and it's an outage (retried), not a rejection.
    #[tokio::test]
    async fn an_unreadable_tick_is_an_outage_not_a_failure() {
        let e = env(vec![leg("a", dec!(0.001))]);
        let api = Fake::new(dec!(0.01), dec!(0.001));
        *api.refresh_fails.lock().unwrap() = true;
        assert_eq!(attempt(&e, &api, "a", dec!(0.213), Instant::now()).await, Some(Outcome::Outage { tries: 1 }));
        assert!(e.state.read().await.place_failures.is_empty(), "not counted");
        assert!(api.placed.lock().unwrap().is_empty(), "nothing placed on an unknown tick");
        assert_eq!(e.state.read().await.configs[0].tick_size, dec!(0.001), "config untouched");
    }

    #[tokio::test]
    async fn a_tick_error_with_an_unchanged_tick_counts_as_a_failure() {
        // The exchange says "tick size" but the tick really is what we use:
        // treat it as a real failure so a broken leg cannot loop forever.
        let e = env_with_book(vec![leg("a", dec!(0.01))]);
        let api = Fake::new(dec!(0.01), dec!(0.01));
        api.script(Err("invalid tick size for this market"));
        assert_eq!(attempt(&e, &api, "a", dec!(0.21), Instant::now()).await, Some(Outcome::Failed { failures: 1 }));
        assert_eq!(*api.refreshes.lock().unwrap(), 1);
    }

    #[tokio::test]
    async fn the_replace_check_requotes_before_cancelling_when_the_price_no_longer_fits() {
        // Used by the replace path before it cancels the live order.
        let e = env(vec![leg("a", dec!(0.001))]);
        let api = Fake::new(dec!(0.01), dec!(0.01));
        let out = check_tick(&*api, &e.state, &e.alerter, TOKEN, dec!(0.001), dec!(0.213)).await;
        assert_eq!(out, TickCheck::Requote);
        assert_eq!(e.state.read().await.configs[0].tick_size, dec!(0.01), "new tick adopted");
        let ok = check_tick(&*api, &e.state, &e.alerter, TOKEN, dec!(0.01), dec!(0.21)).await;
        assert_eq!(ok, TickCheck::Ok);
        assert_eq!(*api.refreshes.lock().unwrap(), 1, "no request once they agree");
    }

    /// If saving the pause fails, the leg is still paused now and the user is
    /// told it would resume after a restart.
    #[tokio::test(start_paused = true)]
    async fn a_pause_after_rejections_that_cannot_be_saved_is_reported() {
        let e = env_with_book(vec![leg("a", dec!(0.01))]);
        // Make the save fail: markets.json becomes a directory.
        let file = e.dir.join("markets.json");
        std::fs::remove_file(&file).unwrap();
        std::fs::create_dir(&file).unwrap();
        let api = Fake::new(dec!(0.01), dec!(0.01));
        for _ in 0..3 {
            api.script(Err("Status: error(400 Bad Request) making POST call to /order with nope"));
        }
        for n in 1..=2 {
            assert_eq!(attempt(&e, &api, "a", dec!(0.21), Instant::now()).await, Some(Outcome::Failed { failures: n }));
            tokio::time::advance(Duration::from_secs(61)).await;
        }
        assert_eq!(attempt(&e, &api, "a", dec!(0.21), Instant::now()).await, Some(Outcome::PausedAfterRejections));
        let s = e.state.read().await;
        assert!(s.configs.len() == 1 && s.configs[0].paused);
        drop(s);
        assert!(alerts(&e).contains("could not be saved"));
    }

    #[tokio::test]
    async fn saves_never_resurrect_a_removed_leg() {
        // The tick save runs under the state lock, so it always writes the
        // current set of legs.
        let e = env(vec![leg("a", dec!(0.01)), leg("b", dec!(0.01))]);
        e.state.write().await.configs.retain(|c| c.id != "b");
        apply_tick_change(&e.state, &e.alerter, TOKEN, dec!(0.001)).await;
        assert_eq!(saved_ticks(&e), vec![dec!(0.001)], "only the remaining leg is saved");
    }

    // ── cancels are confirmed before a leg is freed ──────────────────────────

    fn cancelling(e_state: &mut AppState, id: &str, order: &str, age_secs: u64) {
        let since = std::time::Instant::now()
            .checked_sub(std::time::Duration::from_secs(age_secs))
            .unwrap_or_else(std::time::Instant::now);
        e_state.order_status.insert(id.into(), OrderStatus::Cancelling { order_id: order.into(), since });
    }

    #[tokio::test]
    async fn a_deactivated_leg_is_freed_only_once_its_cancel_is_confirmed() {
        let e = env(vec![leg("a", dec!(0.01))]);
        let api = Fake::new(dec!(0.01), dec!(0.01));
        // Network failure: the order may still rest, so the leg stays Cancelling.
        cancelling(&mut *e.state.write().await, "a", "ord1", 0);
        api.verify.lock().unwrap().push_back(Err("connection reset".into()));
        cancel_deactivated(&*api, &e.state, &e.alerter, "a", "ord1").await;
        assert!(matches!(e.state.read().await.order_status.get("a"), Some(OrderStatus::Cancelling { .. })));
        // Confirmed: freed.
        cancel_deactivated(&*api, &e.state, &e.alerter, "a", "ord1").await;
        assert_eq!(e.state.read().await.order_status.get("a"), Some(&OrderStatus::Idle));
        // A confirmation for an order the leg no longer tracks changes nothing.
        cancelling(&mut *e.state.write().await, "a", "ord2", 0);
        cancel_deactivated(&*api, &e.state, &e.alerter, "a", "ord1").await;
        assert!(matches!(e.state.read().await.order_status.get("a"),
            Some(OrderStatus::Cancelling { order_id, .. }) if order_id == "ord2"));
    }

    #[tokio::test(start_paused = true)]
    async fn a_hung_cancel_times_out_and_keeps_the_leg_held() {
        let e = env(vec![leg("a", dec!(0.01))]);
        let api = Fake::new(dec!(0.01), dec!(0.01));
        *api.verify_hangs.lock().unwrap() = true;
        cancelling(&mut *e.state.write().await, "a", "ord1", 0);
        cancel_deactivated(&*api, &e.state, &e.alerter, "a", "ord1").await; // returns after the 20 s bound
        assert!(matches!(e.state.read().await.order_status.get("a"), Some(OrderStatus::Cancelling { .. })));
        assert!(!confirm_stuck_cancel(&*api, &e.state, &e.alerter, "a", "ord1").await);
        assert!(matches!(e.state.read().await.order_status.get("a"), Some(OrderStatus::Cancelling { .. })));
    }

    #[tokio::test]
    async fn only_cancels_older_than_the_retry_period_are_claimed_and_only_once() {
        let e = env(vec![leg("a", dec!(0.01)), leg("b", dec!(0.01))]);
        {
            let mut s = e.state.write().await;
            cancelling(&mut s, "a", "old", 31);
            cancelling(&mut s, "b", "fresh", 5);
            s.order_status.insert("c".into(), OrderStatus::Live { order_id: "live".into(), price: dec!(0.2) });
        }
        let first = claim_stuck_cancels(&mut *e.state.write().await);
        assert_eq!(first, vec![("a".to_string(), "old".to_string())]);
        assert!(claim_stuck_cancels(&mut *e.state.write().await).is_empty(), "claiming restarts the clock");
        assert!(matches!(e.state.read().await.order_status.get("a"), Some(OrderStatus::Cancelling { .. })));
    }

    #[tokio::test]
    async fn a_stuck_cancel_is_retried_alerted_once_after_three_tries_and_freed_when_confirmed() {
        let e = env(vec![leg("a", dec!(0.01))]);
        let api = Fake::new(dec!(0.01), dec!(0.01));
        cancelling(&mut *e.state.write().await, "a", "ord1", 31);
        for _ in 0..4 {
            api.verify.lock().unwrap().push_back(Err("timeout".into()));
        }
        for try_no in 1..=4u32 {
            assert!(!confirm_stuck_cancel(&*api, &e.state, &e.alerter, "a", "ord1").await);
            assert!(matches!(e.state.read().await.order_status.get("a"), Some(OrderStatus::Cancelling { .. })));
            assert_eq!(e.state.read().await.cancel_failures.get("a"), Some(&("ord1".to_string(), try_no)));
            let expected = usize::from(try_no >= CANCEL_ALERT_AFTER);
            assert_eq!(alerts(&e).matches("Cancel not confirmed").count(), expected, "after try {try_no}");
            // A different alert in between, so the Alerter's repeat filter (which
            // only drops a message identical to the last one) can't hide a second one.
            e.alerter.info(AlertKind::Other, None, format!("unrelated {try_no}"));
        }
        assert!(alerts(&e).contains("ord1"));
        // Confirmed on the fifth try: freed, count cleared, user told it's resolved.
        assert!(confirm_stuck_cancel(&*api, &e.state, &e.alerter, "a", "ord1").await);
        let s = e.state.read().await;
        assert_eq!(s.order_status.get("a"), Some(&OrderStatus::Idle));
        assert!(s.cancel_failures.is_empty());
        drop(s);
        assert!(alerts(&e).contains("Cancel confirmed · leg a"));
    }

    /// The retry that confirms a cancel the owner was told couldn't be
    /// confirmed says the problem cleared: Resolved, still an order event.
    #[tokio::test]
    async fn a_stuck_cancel_confirmed_on_retry_is_told_as_resolved() {
        let e = env(vec![leg("a", dec!(0.01))]);
        let api = Fake::new(dec!(0.01), dec!(0.01));
        cancelling(&mut *e.state.write().await, "a", "ord1", 31);
        e.state.write().await.cancel_failures.insert("a".into(), ("ord1".into(), CANCEL_ALERT_AFTER));
        assert!(confirm_stuck_cancel(&*api, &e.state, &e.alerter, "a", "ord1").await);
        let text = alerts(&e);
        let told: Vec<crate::types::Alert> = text
            .lines()
            .map(|line| serde_json::from_str::<crate::types::Alert>(line).unwrap())
            .filter(|a| a.message.starts_with("Cancel confirmed"))
            .collect();
        assert_eq!(told.len(), 1, "{text}");
        assert_eq!((told[0].kind, told[0].level), (AlertKind::OrderCancelled, AlertLevel::Info));
        assert!(told[0].resolves, "{text}");
        assert_eq!(told[0].attention(), crate::types::Attention::Resolved);
    }

    /// That resolving alert says what the owner gets back: orders again.
    #[tokio::test]
    async fn a_stuck_cancel_confirmed_on_retry_says_the_leg_can_place_orders_again() {
        let e = env(vec![leg("a", dec!(0.01))]);
        let api = Fake::new(dec!(0.01), dec!(0.01));
        cancelling(&mut *e.state.write().await, "a", "ord1", 31);
        e.state.write().await.cancel_failures.insert("a".into(), ("ord1".into(), CANCEL_ALERT_AFTER));
        assert!(confirm_stuck_cancel(&*api, &e.state, &e.alerter, "a", "ord1").await);
        assert_eq!(message_of(&e, "Cancel confirmed"), "Cancel confirmed · leg a\nThe leg can place orders again.");
    }

    /// A cancel went unconfirmed (the leg stays Cancelling) and the order
    /// filled meanwhile. The timer's retry is answered "order already
    /// matched": the leg must not quote again. It is freed and paused (saved)
    /// with an "Order filled" alert.
    #[tokio::test]
    async fn a_stuck_cancel_that_finds_its_order_filled_pauses_the_leg() {
        let e = env(vec![leg("a", dec!(0.01))]);
        let api = Fake::new(dec!(0.01), dec!(0.01));
        cancelling(&mut *e.state.write().await, "a", "ord1", 31);
        api.fill("ord1");
        let stuck = claim_stuck_cancels(&mut *e.state.write().await);
        assert_eq!(stuck, vec![("a".to_string(), "ord1".to_string())]);
        assert!(confirm_stuck_cancel(&*api, &e.state, &e.alerter, "a", "ord1").await, "gone");
        assert_paused_for_fill(&e, "a", OrderStatus::Idle, None).await;
    }

    /// A stuck cancel's retry is out when the leg moves on to a newer order
    /// (another path confirmed the old one gone), and the retry is answered
    /// "order already matched". The fill still pauses the leg (saved, one
    /// alert); the newer order stays tracked, for the paused leg to take down.
    #[tokio::test(start_paused = true)]
    async fn a_late_stuck_cancel_that_finds_its_order_filled_pauses_the_leg_and_keeps_its_newer_order() {
        let e = env(vec![leg("a", dec!(0.01))]);
        let api = Fake::new(dec!(0.01), dec!(0.01));
        cancelling(&mut *e.state.write().await, "a", "ord1", 31);
        assert_eq!(claim_stuck_cancels(&mut *e.state.write().await).len(), 1);
        let answer = Arc::new(tokio::sync::Notify::new());
        *api.verify_gate.lock().unwrap() = Some(Arc::clone(&answer));
        let retry = tokio::spawn({
            let (api, state, alerter) = (Arc::clone(&api), Arc::clone(&e.state), Arc::clone(&e.alerter));
            async move { confirm_stuck_cancel(&*api, &state, &alerter, "a", "ord1").await }
        });
        tokio::time::sleep(Duration::from_millis(10)).await;
        let newer = OrderStatus::Live { order_id: "ord2".into(), price: dec!(0.22) };
        e.state.write().await.order_status.insert("a".into(), newer.clone());
        api.fill("ord1");
        answer.notify_one();
        assert!(retry.await.unwrap(), "gone");
        assert_paused_for_fill(&e, "a", newer, None).await;
    }

    /// A cancel the owner was told can't be confirmed turns out filled: the
    /// owner hears "Order filled", not "Cancel confirmed ... can quote
    /// again", and the leg's retry count is cleared.
    #[tokio::test]
    async fn a_stuck_cancel_alerted_before_that_finds_its_order_filled_says_filled() {
        let e = env(vec![leg("a", dec!(0.01))]);
        let api = Fake::new(dec!(0.01), dec!(0.01));
        cancelling(&mut *e.state.write().await, "a", "ord1", 31);
        for _ in 0..CANCEL_ALERT_AFTER {
            api.verify.lock().unwrap().push_back(Err("timeout".into()));
            assert!(!confirm_stuck_cancel(&*api, &e.state, &e.alerter, "a", "ord1").await);
        }
        assert!(alerts(&e).contains("Cancel not confirmed · leg a"));
        api.fill("ord1");
        assert!(confirm_stuck_cancel(&*api, &e.state, &e.alerter, "a", "ord1").await, "gone");
        assert_paused_for_fill(&e, "a", OrderStatus::Idle, None).await;
        assert!(!alerts(&e).contains("Cancel confirmed"), "{}", alerts(&e));
        assert!(e.state.read().await.cancel_failures.is_empty());
    }

    /// If saving the pause for a fill fails, the leg is still paused now, and
    /// the owner is told it would resume after a restart.
    #[tokio::test]
    async fn a_pause_for_a_fill_that_cannot_be_saved_is_reported() {
        let e = env(vec![leg("a", dec!(0.01))]);
        let api = Fake::new(dec!(0.01), dec!(0.01));
        cancelling(&mut *e.state.write().await, "a", "ord1", 31);
        api.fill("ord1");
        // Make the save fail: markets.json becomes a directory.
        let file = e.dir.join("markets.json");
        std::fs::remove_file(&file).unwrap();
        std::fs::create_dir(&file).unwrap();
        assert!(confirm_stuck_cancel(&*api, &e.state, &e.alerter, "a", "ord1").await, "gone");
        let s = e.state.read().await;
        assert_eq!((s.order_status.get("a"), s.configs[0].paused), (Some(&OrderStatus::Idle), true));
        drop(s);
        let said = alerts(&e);
        assert!(said.contains("'leg a' is paused but the pause could not be saved"), "{said}");
        assert!(said.contains("Order filled · leg a"), "{said}");
    }

    /// Unchanged: a stuck cancel confirmed plainly ("canceled") frees the leg
    /// and pauses nothing; no fill is reported.
    #[tokio::test]
    async fn a_stuck_cancel_confirmed_plainly_pauses_nothing() {
        let e = env(vec![leg("a", dec!(0.01))]);
        let api = Fake::new(dec!(0.01), dec!(0.01));
        cancelling(&mut *e.state.write().await, "a", "ord1", 31);
        assert!(confirm_stuck_cancel(&*api, &e.state, &e.alerter, "a", "ord1").await);
        let s = e.state.read().await;
        assert_eq!((s.order_status.get("a"), s.configs[0].paused), (Some(&OrderStatus::Idle), false));
        drop(s);
        assert!(!alerts(&e).contains("Order filled"));
    }

    /// A stuck cancel's retry says it freed the leg (the engine is nudged)
    /// only when it did: not when the order filled (the leg is paused), when
    /// it is still open, or when the leg had already moved on to a newer order.
    #[tokio::test]
    async fn a_stuck_cancel_retry_reports_freed_only_when_it_frees_the_leg() {
        let retry = |setup: fn(&mut AppState, &Fake)| async move {
            let e = env(vec![leg("a", dec!(0.01))]);
            let api = Fake::new(dec!(0.01), dec!(0.01));
            cancelling(&mut *e.state.write().await, "a", "ord1", 31);
            setup(&mut *e.state.write().await, &api);
            retry_stuck_cancel(&*api, &e.state, &e.alerter, "a", "ord1").await
        };
        assert_eq!(retry(|_, _| {}).await, StuckCancel::Freed, "gone");
        assert_eq!(retry(|_, api| api.fill("ord1")).await, StuckCancel::Settled, "filled");
        assert_eq!(
            retry(|_, api| api.verify.lock().unwrap().push_back(Ok(false))).await,
            StuckCancel::Unconfirmed,
            "still open"
        );
        let moved_on = |s: &mut AppState, _: &Fake| {
            s.order_status.insert("a".into(), OrderStatus::Live { order_id: "ord2".into(), price: dec!(0.5) });
        };
        assert_eq!(retry(moved_on).await, StuckCancel::Settled, "gone, the leg holds a newer order");
    }

    #[tokio::test]
    async fn a_cancel_resolved_elsewhere_or_for_a_new_order_restarts_the_count() {
        let e = env(vec![leg("a", dec!(0.01))]);
        let api = Fake::new(dec!(0.01), dec!(0.01));
        cancelling(&mut *e.state.write().await, "a", "ord1", 31);
        api.verify.lock().unwrap().push_back(Err("timeout".into()));
        api.verify.lock().unwrap().push_back(Err("timeout".into()));
        confirm_stuck_cancel(&*api, &e.state, &e.alerter, "a", "ord1").await;
        confirm_stuck_cancel(&*api, &e.state, &e.alerter, "a", "ord1").await;
        assert_eq!(e.state.read().await.cancel_failures.get("a").map(|f| f.1), Some(2));
        // Now cancelling a different order: its count starts again at 1.
        cancelling(&mut *e.state.write().await, "a", "ord2", 31);
        api.verify.lock().unwrap().push_back(Err("timeout".into()));
        confirm_stuck_cancel(&*api, &e.state, &e.alerter, "a", "ord2").await;
        assert_eq!(e.state.read().await.cancel_failures.get("a"), Some(&("ord2".to_string(), 1)));
        // Resolved elsewhere (e.g. a reconnect freed it): a late failure changes nothing.
        e.state.write().await.order_status.insert("a".into(), OrderStatus::Idle);
        api.verify.lock().unwrap().push_back(Err("timeout".into()));
        assert!(!confirm_stuck_cancel(&*api, &e.state, &e.alerter, "a", "ord2").await);
        assert_eq!(e.state.read().await.order_status.get("a"), Some(&OrderStatus::Idle));
        assert_eq!(e.state.read().await.cancel_failures.get("a").map(|f| f.1), Some(1), "not counted");
        assert!(!alerts(&e).contains("Cancel not confirmed"));
    }

    #[tokio::test]
    async fn a_confirmed_retry_also_frees_a_leg_put_back_to_live_with_the_same_order() {
        // A leg still Live with ord1 when the retry confirms ord1 gone must not
        // keep showing an order that no longer exists.
        let e = env(vec![leg("a", dec!(0.01))]);
        let api = Fake::new(dec!(0.01), dec!(0.01));
        e.state
            .write()
            .await
            .order_status
            .insert("a".into(), OrderStatus::Live { order_id: "ord1".into(), price: dec!(0.2) });
        assert!(confirm_stuck_cancel(&*api, &e.state, &e.alerter, "a", "ord1").await);
        assert_eq!(e.state.read().await.order_status.get("a"), Some(&OrderStatus::Idle));
        // A Live leg with a different order is left alone.
        e.state
            .write()
            .await
            .order_status
            .insert("a".into(), OrderStatus::Live { order_id: "ord2".into(), price: dec!(0.2) });
        assert!(confirm_stuck_cancel(&*api, &e.state, &e.alerter, "a", "ord1").await);
        assert!(matches!(e.state.read().await.order_status.get("a"),
            Some(OrderStatus::Live { order_id, .. }) if order_id == "ord2"));
    }

    #[tokio::test]
    async fn during_an_outage_retries_go_on_without_counting_or_alerting() {
        let e = env(vec![leg("a", dec!(0.01))]);
        let api = Fake::new(dec!(0.01), dec!(0.01));
        {
            let mut s = e.state.write().await;
            cancelling(&mut s, "a", "ord1", 31);
            s.heartbeat_paused = true;
        }
        for _ in 0..5 {
            api.verify.lock().unwrap().push_back(Err("unreachable".into()));
            assert!(!confirm_stuck_cancel(&*api, &e.state, &e.alerter, "a", "ord1").await);
        }
        assert!(e.state.read().await.cancel_failures.is_empty());
        assert!(!alerts(&e).contains("Cancel not confirmed"));
        assert_eq!(api.cancelled.lock().unwrap().len(), 5, "still retried every time");
        // Back online: the next confirmation frees it.
        e.state.write().await.heartbeat_paused = false;
        assert!(confirm_stuck_cancel(&*api, &e.state, &e.alerter, "a", "ord1").await);
        assert_eq!(e.state.read().await.order_status.get("a"), Some(&OrderStatus::Idle));
    }

    #[tokio::test]
    async fn an_orphan_is_cancelled_and_an_unconfirmed_one_is_reported() {
        let e = env(vec![leg("a", dec!(0.01))]);
        let api = Fake::new(dec!(0.01), dec!(0.01));
        cancel_orphan(&*api, &e.state, &e.alerter, "a", "orph1").await;
        assert_eq!(*api.cancelled.lock().unwrap(), vec!["orph1".to_string()]);
        assert!(!alerts(&e).contains("Cancel not confirmed"));
        api.verify.lock().unwrap().push_back(Ok(false));
        cancel_orphan(&*api, &e.state, &e.alerter, "a", "orph2").await;
        assert_eq!(kind_of(&e, "Cancel not confirmed · leg a"), (AlertKind::Rejected, Some("0xabc".to_string())));
        assert!(alerts(&e).contains("Order orph2 was placed while the market was being changed"));
    }

    #[tokio::test]
    async fn auto_pause_saves_under_the_lock_and_never_brings_back_a_removed_leg() {
        let e = env(vec![leg("a", dec!(0.01)), leg("b", dec!(0.01))]);
        e.state.write().await.configs[0].paused = true; // as the decision step leaves it, in memory only
        let (label, saved) = auto_pause(&e.state, "a").await.unwrap();
        assert_eq!(label, "leg a");
        assert!(saved.is_ok());
        assert!(e.state.read().await.configs.iter().find(|c| c.id == "a").unwrap().paused);
        let on_disk = crate::storage::load_markets(&e.state.read().await.markets_file).unwrap();
        assert!(on_disk.iter().find(|c| c.id == "a").unwrap().paused, "the pause is saved");
        // "b" is removed (and saved) while "a" is being auto-paused: the auto-pause
        // save always writes the current list, so "b" stays gone.
        {
            let mut s = e.state.write().await;
            s.configs.retain(|c| c.id != "b");
            save_markets(&s.markets_file, &s.configs).unwrap();
        }
        auto_pause(&e.state, "a").await.unwrap().1.unwrap();
        let on_disk = crate::storage::load_markets(&e.state.read().await.markets_file).unwrap();
        assert_eq!(on_disk.iter().map(|c| c.id.as_str()).collect::<Vec<_>>(), vec!["a"]);
        assert!(auto_pause(&e.state, "b").await.is_none(), "a removed leg is not recreated");
        let on_disk = crate::storage::load_markets(&e.state.read().await.markets_file).unwrap();
        assert_eq!(on_disk.len(), 1);
    }

    #[test]
    fn alignment() {
        assert!(aligned(dec!(0.210), dec!(0.01)));
        assert!(aligned(dec!(0.213), dec!(0.001)));
        assert!(!aligned(dec!(0.213), dec!(0.01)));
        assert!(!aligned(dec!(0.2), dec!(0)), "zero tick never aligns");
    }

    #[test]
    fn tick_errors_are_recognised() {
        assert!(mentions_tick("order 0.213 is invalid: breaks minimum tick size rule: 0.01"));
        assert!(mentions_tick("Invalid TICK_SIZE"));
        assert!(!mentions_tick("upstream error 500"));
    }
}

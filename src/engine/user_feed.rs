//! Fills of our orders as Polymarket's user channel reports them (the
//! account's trade and order events), and the order lookups that stand in
//! for events missed while that channel was down ([`Feed::resync`]). A trade
//! or order update that shows one of our orders matched, in part or in full,
//! stops the leg that placed it ([`placer::pause_for_match`]): paused and
//! saved, one alert, and what is left of the order taken down. An order no
//! leg placed is only logged. The cancel and order-check paths that learned
//! of fills before are unchanged: whichever path learns of a fill first
//! stops the leg, the others change nothing (`AppState::fills_seen`).

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use eyre::Result;
use futures_util::StreamExt;
use rust_decimal::Decimal;
use serde::Deserialize;
use serde_json::Value;
use tokio::sync::RwLock;
use tokio::time::Instant;
use tracing::{debug, info, warn};

use crate::engine::alerts::Alerter;
use crate::engine::executor::Executor;
use crate::engine::placer::{self, OrderApi};
use crate::engine::ws_manager::AppState;

/// How long an order no leg holds any more stays remembered with its leg
/// (`AppState::order_legs`).
pub const ORDER_MEMORY: Duration = Duration::from_secs(600);
/// Order lookups after a (re)connect run this many at a time.
const LOOKUPS_AT_ONCE: usize = 4;

/// An order lookup for any fill, as [`Feed::resync`] makes it.
pub trait FillLookup: Send + Sync + 'static {
    /// Whether any of the order has matched (`Executor::order_matched`).
    fn matched(&self, order_id: &str) -> impl Future<Output = Result<bool>> + Send;
}

impl FillLookup for Executor {
    fn matched(&self, order_id: &str) -> impl Future<Output = Result<bool>> + Send {
        self.order_matched(order_id)
    }
}

/// The leg one of our orders was placed for (`AppState::order_legs`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrderLeg {
    pub config_id: String,
    /// When a placement first found no leg holding the order; `None` while one does.
    pub released_at: Option<Instant>,
}

/// Leg `config_id` placed order `order_id`: remember it, and forget the
/// orders no leg has held for [`ORDER_MEMORY`]. Placements are the only
/// thing that adds one, so the memory holds the orders held and those let
/// go of within about that time, no more.
pub fn note_order(s: &mut AppState, order_id: &str, config_id: &str, now: Instant) {
    let held = s.order_owners();
    s.order_legs.retain(|id, leg| {
        if held.contains_key(id) {
            leg.released_at = None;
            return true;
        }
        now.saturating_duration_since(*leg.released_at.get_or_insert(now)) < ORDER_MEMORY
    });
    s.order_legs.insert(order_id.to_string(), OrderLeg { config_id: config_id.to_string(), released_at: None });
}

/// What handling the channel's events needs.
pub struct Feed<A> {
    api: Arc<A>,
    state: Arc<RwLock<AppState>>,
    alerter: Arc<Alerter>,
}

impl<A: OrderApi + FillLookup> Feed<A> {
    /// One message from the channel: stop the leg of each order it shows matched.
    pub async fn handle(&self, text: &str) {
        for order_id in matched_orders(text) {
            self.on_match(order_id).await;
        }
    }

    /// Order `order_id` matched: stop the leg that placed it
    /// ([`placer::pause_for_match`]), and take down what is left of an order
    /// it still held live ([`placer::cancel_deactivated`], on its own task).
    /// An order no leg placed (the other side of our trade, one placed by
    /// hand) is only logged.
    async fn on_match(&self, order_id: String) {
        let leg = {
            let s = self.state.read().await;
            s.order_owners().remove(&order_id).or_else(|| s.order_legs.get(&order_id).map(|o| o.config_id.clone()))
        };
        let Some(leg) = leg else {
            debug!("User channel: order {order_id} matched, and no leg placed it");
            return;
        };
        if placer::pause_for_match(&self.state, &self.alerter, &leg, &order_id).await {
            let (api, state, alerter) = (Arc::clone(&self.api), Arc::clone(&self.state), Arc::clone(&self.alerter));
            tokio::spawn(async move { placer::cancel_deactivated(&*api, &state, &alerter, &leg, &order_id).await });
        }
    }

    /// Look up each order placed recently (`AppState::order_legs`) not yet
    /// known filled, a few at a time and off the state lock, and stop the
    /// leg of each found matched: Polymarket doesn't replay a fill that
    /// happened while the channel was down. A failed lookup is logged; the
    /// next (re)connect asks again, and the cancel and order-check paths
    /// still learn of a fill on their own.
    pub async fn resync(&self) {
        let ids: Vec<String> = {
            let s = self.state.read().await;
            s.order_legs.keys().filter(|id| !s.fills_seen.contains(*id)).cloned().collect()
        };
        let mut looked = futures_util::stream::iter(ids)
            .map(|id| async move {
                let matched = self.api.matched(&id).await;
                (id, matched)
            })
            .buffer_unordered(LOOKUPS_AT_ONCE);
        while let Some((id, matched)) = looked.next().await {
            match matched {
                Ok(true) => self.on_match(id).await,
                Ok(false) => {}
                Err(e) => warn!("User channel: couldn't look order {id} up after connecting: {e}"),
            }
        }
    }
}

/// One event from the channel, with only what is read of it.
#[derive(Deserialize)]
#[serde(tag = "event_type", rename_all = "lowercase")]
enum Event {
    Trade {
        id: String,
        status: String,
        #[serde(default)]
        taker_order_id: Option<String>,
        #[serde(default)]
        maker_orders: Vec<MakerOrder>,
    },
    Order {
        id: String,
        /// PLACEMENT, UPDATE or CANCELLATION.
        #[serde(rename = "type", default)]
        kind: String,
        #[serde(default)]
        size_matched: Option<Decimal>,
    },
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
struct MakerOrder {
    order_id: String,
    matched_amount: Decimal,
}

/// The orders one message (an event, or an array of them) shows matched,
/// not all of them ours. In a trade: each maker order with an amount
/// matched, and the taker order, at any status but FAILED. MATCHED comes
/// first, and the match is made then; a trade that fails on chain later
/// leaves its leg paused, which costs farming time, never money. A FAILED
/// trade filled nothing and is only logged. In an order update: the order,
/// once any of it matched. An event that can't be read is logged and skipped.
fn matched_orders(text: &str) -> Vec<String> {
    let events = match serde_json::from_str::<Value>(text) {
        Ok(Value::Array(events)) => events,
        Ok(event) => vec![event],
        Err(_) => {
            warn!("User channel: unreadable message ({} bytes)", text.len());
            return Vec::new();
        }
    };
    let mut ids = Vec::new();
    for event in events {
        match serde_json::from_value::<Event>(event) {
            Ok(Event::Trade { id, status, .. }) if status.eq_ignore_ascii_case("FAILED") => {
                warn!(
                    "Trade {id} failed on Polymarket: nothing filled by it. A leg it paused stays paused until resumed"
                );
            }
            Ok(Event::Trade { id, status, taker_order_id, maker_orders }) => {
                info!("User channel: trade {id} {status}");
                ids.extend(maker_orders.into_iter().filter(|m| m.matched_amount > Decimal::ZERO).map(|m| m.order_id));
                ids.extend(taker_order_id.filter(|t| !t.is_empty()));
            }
            Ok(Event::Order { id, kind, size_matched }) => {
                let matched = size_matched.unwrap_or_default();
                info!("User channel: order {id} {kind}, {matched} matched");
                if matched > Decimal::ZERO {
                    ids.push(id);
                }
            }
            Ok(Event::Other) => {}
            Err(e) => warn!("User channel: unreadable event: {e}"),
        }
    }
    ids
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::test_support::{alerts, assert_paused_for_fill, env, leg, Env, Fake, TOKEN};
    use crate::engine::ws_manager::PlacedOrder;
    use crate::types::OrderStatus;
    use rust_decimal_macros::dec;
    use serde_json::json;

    fn feed(e: &Env, api: &Arc<Fake>) -> Feed<Fake> {
        Feed { api: Arc::clone(api), state: Arc::clone(&e.state), alerter: Arc::clone(&e.alerter) }
    }

    /// Leg `leg` placed `order` at 25¢ and holds it live.
    async fn live(e: &Env, leg: &str, order: &str) {
        let mut s = e.state.write().await;
        let placed = PlacedOrder { token_id: TOKEN.into(), price: dec!(0.25), usd: dec!(150), released_at: None };
        s.placed_orders.insert(order.into(), placed);
        note_order(&mut s, order, leg, Instant::now());
        s.order_status.insert(leg.into(), OrderStatus::Live { order_id: order.into(), price: dec!(0.25) });
    }

    /// A trade at `status` in which our order `maker` matched, as a maker.
    fn trade(status: &str, maker: &str) -> String {
        let maker = json!({ "order_id": maker, "matched_amount": "10", "price": "0.25", "asset_id": TOKEN });
        json!({ "event_type": "trade", "id": "t1", "status": status, "taker_order_id": "0xtheirs", "maker_orders": [maker] })
            .to_string()
    }

    async fn status(e: &Env, id: &str) -> Option<OrderStatus> {
        e.state.read().await.order_status.get(id).cloned()
    }

    async fn is_paused(e: &Env, id: &str) -> bool {
        e.state.read().await.configs.iter().any(|c| c.id == id && c.paused)
    }

    /// Lets the spawned cancel run (time is paused: no real wait).
    async fn settle() {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    /// Leg "a" quoting 2¢ under the best bid with $400 of other bids ahead,
    /// on a fake exchange that keeps its book (orders "0xorder-1", "-2"...).
    fn farming_a() -> (Env, Arc<Fake>) {
        let mut a = leg("a", dec!(0.01));
        (a.distance, a.min_depth_between) = (dec!(0.02), dec!(400));
        let api = Fake::new(dec!(0.01), dec!(0.01));
        *api.keeps_book.lock().unwrap() = true;
        (env(vec![a]), api)
    }

    /// The market's book: $600 of other bids at `best`, asks a cent above.
    async fn book_at(e: &Env, best: Decimal) {
        let mut s = e.state.write().await;
        let book = s.books.entry(TOKEN.into()).or_default();
        (book.bids, book.asks) = ([(best, dec!(2000))].into(), [(best + dec!(0.01), dec!(500))].into());
        (book.best_bid, book.best_ask) = (Some(best), Some(best + dec!(0.01)));
    }

    /// One pass of the engine's decisions over every leg, carried out as the
    /// timer and the market feed do (`pairing::decide`, `runner::execute`).
    async fn quote_pass(e: &Env, api: &Arc<Fake>) {
        let decisions = crate::engine::pairing::decide(&mut *e.state.write().await, |_| true, Instant::now());
        let nudge = Arc::new(tokio::sync::Notify::new());
        crate::engine::runner::execute(decisions, api, &e.state, &e.alerter, &nudge).await;
        settle().await;
    }

    /// The gap on main, through the engine's own paths: part of a live order
    /// fills, then a re-peg cancels the rest and Polymarket answers a plain
    /// "canceled", so the leg is freed and buys again. Told of the fill by
    /// the channel, the leg stops: paused, one alert, nothing bought after.
    #[tokio::test(start_paused = true)]
    async fn a_partial_fill_whose_rest_is_cancelled_never_buys_again() {
        let (e, api) = farming_a();
        book_at(&e, dec!(0.30)).await;
        quote_pass(&e, &api).await;
        assert_eq!(status(&e, "a").await, Some(OrderStatus::Live { order_id: "0xorder-1".into(), price: dec!(0.28) }));

        feed(&e, &api).handle(&trade("MATCHED", "0xorder-1")).await;
        book_at(&e, dec!(0.31)).await; // a re-peg to 29¢
        quote_pass(&e, &api).await;
        quote_pass(&e, &api).await;
        assert_eq!(*api.placed.lock().unwrap(), vec![dec!(0.28)], "the leg bought again after its partial fill");
        assert_paused_for_fill(&e, "a", OrderStatus::Idle, Some("28")).await;
    }

    /// Trade `trade` at `status`, in which our order `order` matched as a maker.
    fn fill(status: &str, order: &str, trade: &str) -> String {
        let maker = json!({ "order_id": order, "matched_amount": "10", "price": "0.28", "asset_id": TOKEN });
        json!({ "event_type": "trade", "id": trade, "status": status, "taker_order_id": "0xtheirs", "maker_orders": [maker] })
            .to_string()
    }

    /// The owner resumes leg `id` from the dashboard: unpaused and saved.
    async fn resume(e: &Env, id: &str) {
        let mut s = e.state.write().await;
        if let Some(c) = s.configs.iter_mut().find(|c| c.id == id) {
            c.paused = false;
        }
        s.fill_pause_unsaved.remove(id);
        crate::storage::save_markets(&s.markets_file, &s.configs).unwrap();
    }

    /// A fill is told once per fill, not once per order: part of the order
    /// fills, the cancel of its rest stays unconfirmed, the owner resumes the
    /// leg, and more of the same order fills. That second fill pauses the
    /// leg again with its own alert, and nothing is bought once the rest is
    /// gone.
    #[tokio::test(start_paused = true)]
    async fn a_second_fill_of_the_same_order_after_a_resume_pauses_again() {
        let (e, api) = farming_a();
        book_at(&e, dec!(0.30)).await;
        quote_pass(&e, &api).await;
        api.verify.lock().unwrap().push_back(Ok(false));
        feed(&e, &api).handle(&fill("MATCHED", "0xorder-1", "t1")).await;
        settle().await;
        resume(&e, "a").await;
        feed(&e, &api).handle(&fill("MATCHED", "0xorder-1", "t2")).await;
        feed(&e, &api).handle(&fill("MINED", "0xorder-1", "t2")).await;
        assert!(placer::confirm_stuck_cancel(&*api, &e.state, &e.alerter, "a", "0xorder-1").await, "the rest is gone");
        quote_pass(&e, &api).await;
        assert_eq!(*api.placed.lock().unwrap(), vec![dec!(0.28)], "the leg bought again after a second fill");
        assert!(is_paused(&e, "a").await);
        assert_eq!(alerts(&e).matches("Order filled").count(), 2, "one alert per fill");
    }

    /// Unchanged: a fill a cancel finds first ("order already matched") is
    /// told once; the channel's later report of the same fill adds nothing.
    #[tokio::test(start_paused = true)]
    async fn a_fill_a_cancel_found_first_is_told_once() {
        let (e, api) = farming_a();
        book_at(&e, dec!(0.30)).await;
        quote_pass(&e, &api).await;
        api.fill("0xorder-1");
        book_at(&e, dec!(0.31)).await; // the re-peg's cancel finds it filled
        quote_pass(&e, &api).await;
        feed(&e, &api).handle(&fill("MATCHED", "0xorder-1", "t1")).await;
        settle().await;
        assert_eq!(*api.placed.lock().unwrap(), vec![dec!(0.28)]);
        assert_paused_for_fill(&e, "a", OrderStatus::Idle, Some("28")).await;
    }

    /// A fill reported before the placement's reply gave us the order's id
    /// is kept, not lost: the leg stops the moment the order is recorded,
    /// and what is left of the order comes down.
    #[tokio::test(start_paused = true)]
    async fn a_fill_told_before_its_placement_answers_stops_the_leg_when_it_lands() {
        let (e, api) = farming_a();
        let reply = Arc::new(tokio::sync::Notify::new());
        *api.place_gate.lock().unwrap() = Some(Arc::clone(&reply));
        book_at(&e, dec!(0.30)).await;
        quote_pass(&e, &api).await;
        assert_eq!(status(&e, "a").await, Some(OrderStatus::Placing { price: dec!(0.28) }), "its reply held");
        feed(&e, &api).handle(&fill("MATCHED", "0xorder-1", "t1")).await;
        reply.notify_one();
        settle().await;
        quote_pass(&e, &api).await;
        assert_eq!(*api.placed.lock().unwrap(), vec![dec!(0.28)]);
        assert_eq!(*api.cancelled.lock().unwrap(), vec!["0xorder-1"], "what is left of it comes down");
        assert_paused_for_fill(&e, "a", OrderStatus::Idle, Some("28")).await;
    }

    /// A trade that fails on Polymarket after its fill was told bought
    /// nothing: the owner is told; the leg stays paused (a fill told is never
    /// taken back).
    #[tokio::test(start_paused = true)]
    async fn a_trade_that_fails_after_its_fill_is_told_and_the_leg_stays_paused() {
        let (e, api) = (env(vec![leg("a", dec!(0.01))]), Fake::new(dec!(0.01), dec!(0.01)));
        live(&e, "a", "0xorder").await;
        feed(&e, &api).handle(&trade("MATCHED", "0xorder")).await;
        feed(&e, &api).handle(&trade("FAILED", "0xorder")).await;
        settle().await;
        assert!(is_paused(&e, "a").await);
        assert_eq!(alerts(&e).matches("Trade failed · leg a").count(), 1, "{}", alerts(&e));
    }

    /// The gap: a fill of a live order of ours changed nothing until a cancel
    /// or the 30 s check ran into it, and a partial fill whose rest was then
    /// cancelled read as a plain cancel. Pushed by the channel, it stops the
    /// leg at once: paused and saved, one alert, and the rest cancelled,
    /// tracked until Polymarket confirms it gone.
    #[tokio::test(start_paused = true)]
    async fn a_pushed_fill_of_a_live_order_pauses_its_leg_and_cancels_the_rest() {
        let (e, api) = (env(vec![leg("a", dec!(0.01))]), Fake::new(dec!(0.01), dec!(0.01)));
        live(&e, "a", "0xorder").await;
        api.verify.lock().unwrap().push_back(Ok(false));
        feed(&e, &api).handle(&trade("MATCHED", "0xorder")).await;
        settle().await;
        assert!(is_paused(&e, "a").await);
        assert!(
            matches!(status(&e, "a").await, Some(OrderStatus::Cancelling { order_id, .. }) if order_id == "0xorder")
        );
        assert_eq!(*api.cancelled.lock().unwrap(), vec!["0xorder"], "unconfirmed: the rest stays tracked");

        assert!(placer::confirm_stuck_cancel(&*api, &e.state, &e.alerter, "a", "0xorder").await, "the timer's retry");
        assert_paused_for_fill(&e, "a", OrderStatus::Idle, Some("25")).await;
    }

    /// The whole order filled: its cancel says so, which frees the leg with
    /// no second alert.
    #[tokio::test(start_paused = true)]
    async fn a_pushed_full_fill_pauses_its_leg_once() {
        let (e, api) = (env(vec![leg("a", dec!(0.01))]), Fake::new(dec!(0.01), dec!(0.01)));
        live(&e, "a", "0xorder").await;
        api.fill("0xorder");
        feed(&e, &api).handle(&trade("MATCHED", "0xorder")).await;
        settle().await;
        assert_paused_for_fill(&e, "a", OrderStatus::Idle, Some("25")).await;
    }

    /// The same fill told again (later statuses, the order's update) alerts
    /// and cancels once.
    #[tokio::test(start_paused = true)]
    async fn a_fill_told_again_is_handled_once() {
        let (e, api) = (env(vec![leg("a", dec!(0.01))]), Fake::new(dec!(0.01), dec!(0.01)));
        live(&e, "a", "0xorder").await;
        let update = json!({ "event_type": "order", "id": "0xorder", "type": "UPDATE", "size_matched": "10" });
        let batch = json!([update, serde_json::from_str::<Value>(&trade("MINED", "0xorder")).unwrap()]).to_string();
        for msg in [trade("MATCHED", "0xorder"), batch, trade("CONFIRMED", "0xorder")] {
            feed(&e, &api).handle(&msg).await;
            settle().await;
        }
        assert_paused_for_fill(&e, "a", OrderStatus::Idle, Some("25")).await;
        assert_eq!(*api.cancelled.lock().unwrap(), vec!["0xorder"]);
    }

    /// Unchanged: an order no leg placed (the other side of our trade, one
    /// placed by hand), a FAILED trade, or an order nothing of which matched,
    /// is no fill of ours: nothing changes.
    #[tokio::test(start_paused = true)]
    async fn what_is_no_fill_of_ours_changes_nothing() {
        let (e, api) = (env(vec![leg("a", dec!(0.01))]), Fake::new(dec!(0.01), dec!(0.01)));
        live(&e, "a", "0xorder").await;
        let placed = json!({ "event_type": "order", "id": "0xorder", "type": "PLACEMENT", "size_matched": "0" });
        for msg in [trade("MATCHED", "0xbyhand"), trade("FAILED", "0xorder"), placed.to_string(), "PONG?".into()] {
            feed(&e, &api).handle(&msg).await;
        }
        settle().await;
        assert!(!is_paused(&e, "a").await);
        assert_eq!(status(&e, "a").await, Some(OrderStatus::Live { order_id: "0xorder".into(), price: dec!(0.25) }));
        assert!(api.cancelled.lock().unwrap().is_empty());
        assert!(!alerts(&e).contains("filled"));
    }

    /// A trade still settling (RETRYING) was matched, and our order as the
    /// taker counts like a maker one.
    #[tokio::test(start_paused = true)]
    async fn a_retrying_trade_and_our_taker_order_are_fills() {
        let (e, api) = (env(vec![leg("a", dec!(0.01)), leg("b", dec!(0.01))]), Fake::new(dec!(0.01), dec!(0.01)));
        live(&e, "a", "0xa").await;
        live(&e, "b", "0xb").await;
        let taker = json!({ "event_type": "trade", "id": "t2", "status": "MATCHED", "taker_order_id": "0xb" });
        feed(&e, &api).handle(&trade("RETRYING", "0xa")).await;
        feed(&e, &api).handle(&taker.to_string()).await;
        settle().await;
        assert_paused_for_fill(&e, "a", OrderStatus::Idle, Some("25")).await;
        assert_paused_for_fill(&e, "b", OrderStatus::Idle, Some("25")).await;
    }

    /// A fill of an order the leg already replaced (a re-peg whose cancel was
    /// confirmed first) still stops the leg; its new order stays tracked, for
    /// the paused leg's next decision to take down.
    #[tokio::test(start_paused = true)]
    async fn a_fill_of_a_replaced_order_pauses_the_leg_and_keeps_its_new_order() {
        let (e, api) = (env(vec![leg("a", dec!(0.01))]), Fake::new(dec!(0.01), dec!(0.01)));
        live(&e, "a", "0xold").await;
        live(&e, "a", "0xnew").await;
        feed(&e, &api).handle(&trade("MATCHED", "0xold")).await;
        settle().await;
        let new = OrderStatus::Live { order_id: "0xnew".into(), price: dec!(0.25) };
        assert_paused_for_fill(&e, "a", new, Some("25")).await;
        assert!(api.cancelled.lock().unwrap().is_empty());
    }

    /// Polymarket replays nothing missed while the channel was down: after a
    /// (re)connect our recent orders are looked up, and a fill found (a
    /// partial one still resting, or one whose rest the leg had cancelled
    /// since) stops its leg. One known filled already isn't looked up.
    #[tokio::test(start_paused = true)]
    async fn the_lookups_after_a_reconnect_catch_a_fill_missed_meanwhile() {
        let legs = vec![leg("a", dec!(0.01)), leg("b", dec!(0.01)), leg("c", dec!(0.01))];
        let (e, api) = (env(legs), Fake::new(dec!(0.01), dec!(0.01)));
        live(&e, "a", "0xa").await;
        live(&e, "c", "0xc").await;
        e.state.write().await.order_status.insert("c".into(), OrderStatus::Idle); // its cancel confirmed
        e.state.write().await.fills_seen.insert("0xseen".into());
        live(&e, "b", "0xseen").await;
        live(&e, "b", "0xb").await;
        api.partly_filled.lock().unwrap().extend(["0xa".to_string(), "0xc".to_string()]);
        feed(&e, &api).resync().await;
        settle().await;
        assert_paused_for_fill(&e, "a", OrderStatus::Idle, Some("25")).await;
        assert_paused_for_fill(&e, "c", OrderStatus::Idle, Some("25")).await;
        assert!(!is_paused(&e, "b").await);
        let mut looked = api.looked_up.lock().unwrap().clone();
        looked.sort();
        assert_eq!(looked, vec!["0xa", "0xb", "0xc"]);
        assert_eq!(*api.cancelled.lock().unwrap(), vec!["0xa"], "only the live one has a rest to cancel");
    }

    /// An order no leg holds is remembered with its leg for ORDER_MEMORY
    /// from the placement that first finds it let go of, then forgotten.
    #[tokio::test(start_paused = true)]
    async fn orders_let_go_of_are_forgotten_after_a_while() {
        let e = env(vec![leg("a", dec!(0.01))]);
        let remembered = || async {
            let mut ids: Vec<String> = e.state.read().await.order_legs.keys().cloned().collect();
            ids.sort();
            ids
        };
        live(&e, "a", "0x1").await;
        live(&e, "a", "0x2").await;
        tokio::time::advance(ORDER_MEMORY).await;
        live(&e, "a", "0x3").await; // finds 0x1 let go of
        tokio::time::advance(ORDER_MEMORY - Duration::from_secs(1)).await;
        live(&e, "a", "0x4").await;
        assert_eq!(remembered().await, vec!["0x1", "0x2", "0x3", "0x4"]);
        tokio::time::advance(Duration::from_secs(1)).await;
        live(&e, "a", "0x5").await;
        assert_eq!(remembered().await, vec!["0x2", "0x3", "0x4", "0x5"]);
    }
}

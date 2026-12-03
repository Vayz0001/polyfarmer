//! The user channel: Polymarket pushes the account's own trades and order
//! updates as they happen, so a fill of one of our orders stops its leg at
//! once, not when a cancel or the 30 s order check next runs into it.
//!
//! One connection for the whole account (no market list, so a market added
//! later needs no new subscription), signed in with the API credentials the
//! executor signed in with. Each fill of one of our orders (a trade not seen
//! yet) stops the leg that placed it ([`placer::pause_for_match`]): paused
//! and saved, one alert per fill, and what is left of the order taken down.
//! A fill reported before the placement's reply gave us the order's id is
//! kept a moment and applied when the placement records it ([`note_order`]).
//! Any other order is only logged. A trade that fails after its fill was
//! told is told too. Polymarket replays nothing missed while disconnected,
//! so after each (re)connect our recent orders are looked up by id
//! ([`Feed::resync`]). The cancel and order-check paths that learned of
//! fills before are unchanged: whichever path learns of a fill first stops
//! the leg, the others change nothing (`AppState::fills_seen`).

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use eyre::Result;
use futures_util::{Sink, SinkExt, StreamExt};
use polymarket_client_sdk_v2::auth::{Credentials, ExposeSecret, SecretString};
use rust_decimal::Decimal;
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::sync::{watch, RwLock};
use tokio::time::Instant;
use tokio_tungstenite::{connect_async, tungstenite::Message};
use tracing::{debug, info, warn};

use crate::engine::alerts::Alerter;
use crate::engine::executor::Executor;
use crate::engine::placer::{self, OrderApi};
use crate::engine::ws_manager::AppState;
use crate::types::AlertKind;

const USER_WS_URL: &str = "wss://ws-subscriptions-clob.polymarket.com/ws/user";
/// Polymarket expects a PING about every 10 s and answers PONG.
const PING_INTERVAL: Duration = Duration::from_secs(10);
/// Longest a connection attempt, or one message out, may take.
const SEND_LIMIT: Duration = Duration::from_secs(10);
/// Nothing heard (not even a PONG) for this long: the connection is dead.
const SILENCE_LIMIT: Duration = Duration::from_secs(30);
const RECONNECT_BASE: Duration = Duration::from_secs(1);
const RECONNECT_MAX: Duration = Duration::from_secs(60);
/// A connection must last this long before the reconnect delay starts over.
const STABLE_AFTER: Duration = Duration::from_secs(60);
/// How long an order no leg holds any more stays remembered with its leg
/// (`AppState::order_legs`).
pub const ORDER_MEMORY: Duration = Duration::from_secs(600);
/// How long a fill reported for an order id no leg has recorded is kept
/// (`AppState::early_fills`): a placement's reply comes well within it.
pub const EARLY_FILL_KEEP: Duration = Duration::from_secs(60);
/// Most such fills kept at once: every trade also names the other side's
/// orders, which are never ours.
pub const EARLY_FILL_LIMIT: usize = 256;
/// Order lookups after a (re)connect run this many at a time.
const LOOKUPS_AT_ONCE: usize = 4;

/// The API credentials the user channel signs in with: the executor's own.
/// Never logged.
pub struct UserAuth {
    key: String,
    secret: SecretString,
    passphrase: SecretString,
}

impl UserAuth {
    pub fn new(credentials: &Credentials) -> Self {
        Self {
            key: credentials.key().to_string(),
            secret: credentials.secret().clone(),
            passphrase: credentials.passphrase().clone(),
        }
    }

    /// The subscription to every market of the account (no `markets`).
    fn subscription(&self) -> Message {
        let auth = json!({
            "apiKey": self.key,
            "secret": self.secret.expose_secret(),
            "passphrase": self.passphrase.expose_secret(),
        });
        Message::Text(json!({ "auth": auth, "markets": [], "type": "user" }).to_string().into())
    }
}

/// An order lookup for its fills, as [`Feed::resync`] makes it.
pub trait FillLookup: Send + Sync + 'static {
    /// The trades that filled the order so far, `None` while nothing of it
    /// matched ([`trade_keys`]).
    fn fills(&self, order_id: &str) -> impl Future<Output = Result<Option<Vec<String>>>> + Send;
}

impl FillLookup for Executor {
    async fn fills(&self, order_id: &str) -> Result<Option<Vec<String>>> {
        Ok(self.order_fills(order_id).await?.map(|(trades, matched)| trade_keys(trades, matched)))
    }
}

/// The trades that filled an order, as a report names them, or, when it
/// names none, one key for the amount matched so far: a larger amount
/// later is a new fill.
fn trade_keys(trades: Vec<String>, matched: Decimal) -> Vec<String> {
    if trades.is_empty() {
        vec![format!("{} matched", matched.normalize())]
    } else {
        trades
    }
}

/// The leg one of our orders was placed for (`AppState::order_legs`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrderLeg {
    pub config_id: String,
    /// When a placement first found no leg holding the order; `None` while one does.
    pub released_at: Option<Instant>,
}

/// A fill reported for an order id no leg has recorded yet (`AppState::early_fills`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EarlyFill {
    trades: Vec<String>,
    at: Instant,
}

/// Leg `config_id` placed order `order_id`: remember it, and forget the
/// orders no leg has held for [`ORDER_MEMORY`]. Placements are the only
/// thing that adds one, so the memory holds the orders held and those let
/// go of within about that time, no more. Returns the trades of a fill
/// reported for this order before now ([`hold_early_fill`]), for the
/// placement to stop the leg for.
pub fn note_order(s: &mut AppState, order_id: &str, config_id: &str, now: Instant) -> Option<Vec<String>> {
    let held = s.order_owners();
    s.order_legs.retain(|id, leg| {
        if held.contains_key(id) {
            leg.released_at = None;
            return true;
        }
        now.saturating_duration_since(*leg.released_at.get_or_insert(now)) < ORDER_MEMORY
    });
    s.order_legs.insert(order_id.to_string(), OrderLeg { config_id: config_id.to_string(), released_at: None });
    let early = s.early_fills.remove(order_id)?;
    (now.saturating_duration_since(early.at) < EARLY_FILL_KEEP).then_some(early.trades)
}

/// A fill of order `order_id`, which no leg has recorded: keep it for
/// [`EARLY_FILL_KEEP`], in case a placement's reply is about to record it.
/// Expired ones go first; past [`EARLY_FILL_LIMIT`] the oldest goes.
fn hold_early_fill(s: &mut AppState, order_id: &str, trades: Vec<String>, now: Instant) {
    s.early_fills.retain(|_, f| now.saturating_duration_since(f.at) < EARLY_FILL_KEEP);
    if let Some(held) = s.early_fills.get_mut(order_id) {
        for t in trades {
            if !held.trades.contains(&t) {
                held.trades.push(t);
            }
        }
        return;
    }
    if s.early_fills.len() >= EARLY_FILL_LIMIT {
        let oldest = s.early_fills.iter().min_by_key(|(_, f)| f.at).map(|(id, _)| id.clone());
        if let Some(oldest) = oldest {
            s.early_fills.remove(&oldest);
        }
    }
    s.early_fills.insert(order_id.to_string(), EarlyFill { trades, at: now });
}

/// The leg that holds order `order_id` now, or placed it.
fn owner(s: &AppState, order_id: &str) -> Option<String> {
    s.order_owners().remove(order_id).or_else(|| s.order_legs.get(order_id).map(|o| o.config_id.clone()))
}

/// Keep the user channel up until `stop` turns true.
pub fn spawn(
    state: Arc<RwLock<AppState>>,
    executor: Arc<Executor>,
    alerter: Arc<Alerter>,
    auth: UserAuth,
    stop: watch::Receiver<bool>,
) {
    tokio::spawn(run(USER_WS_URL.to_string(), Feed { api: executor, state, alerter }, auth, stop));
}

/// What handling the channel's events needs.
struct Feed<A> {
    api: Arc<A>,
    state: Arc<RwLock<AppState>>,
    alerter: Arc<Alerter>,
}

impl<A> Clone for Feed<A> {
    fn clone(&self) -> Self {
        Self { api: Arc::clone(&self.api), state: Arc::clone(&self.state), alerter: Arc::clone(&self.alerter) }
    }
}

/// A task aborted when this is dropped.
struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Connect, and reconnect after each drop with a growing delay, until `stop`.
async fn run<A: OrderApi + FillLookup>(url: String, feed: Feed<A>, auth: UserAuth, mut stop: watch::Receiver<bool>) {
    let mut delay = None;
    loop {
        let began = Instant::now();
        let why = match session(&url, &feed, &auth, &mut stop).await {
            Ok(()) => break,
            Err(why) => why,
        };
        let wait = next_delay(delay, began.elapsed());
        delay = Some(wait);
        warn!("User channel down ({why}); reconnecting in {}s", wait.as_secs());
        tokio::select! {
            () = tokio::time::sleep(wait) => {}
            () = stopped(&mut stop) => break,
        }
    }
    info!("User channel stopped");
}

/// The wait before reconnecting, after `last` (none yet) and a connection
/// that lasted `lasted`: back to the base after a stable one, otherwise
/// doubled up to the max, so a server that keeps dropping us is not hammered.
fn next_delay(last: Option<Duration>, lasted: Duration) -> Duration {
    match last {
        Some(last) if lasted < STABLE_AFTER => last.saturating_mul(2).min(RECONNECT_MAX),
        _ => RECONNECT_BASE,
    }
}

/// Resolves once `stop` turns true, or its sender is gone.
async fn stopped(stop: &mut watch::Receiver<bool>) {
    let _ = stop.wait_for(|stop| *stop).await;
}

/// One connection: subscribe, look our recent orders up while handling
/// events, until it drops (`Err` says why) or `stop` turns true. The
/// lookups run on their own task, ended with the connection: they wait for
/// the state lock, and a waiter this task stopped polling while it handles
/// an event (which waits for that lock too) would hold it for good.
async fn session<A: OrderApi + FillLookup>(
    url: &str,
    feed: &Feed<A>,
    auth: &UserAuth,
    stop: &mut watch::Receiver<bool>,
) -> Result<(), String> {
    let ws = match tokio::time::timeout(SEND_LIMIT, connect_async(url)).await {
        Ok(Ok((ws, _))) => ws,
        Ok(Err(e)) => return Err(format!("connect failed: {e}")),
        Err(_) => return Err(format!("no answer within {}s", SEND_LIMIT.as_secs())),
    };
    let (mut write, mut read) = ws.split();
    send(&mut write, auth.subscription()).await?;
    info!("User channel connected (every market of the account)");
    let _lookups = AbortOnDrop(tokio::spawn({
        let feed = feed.clone();
        async move { feed.resync().await }
    }));
    let mut last_heard = Instant::now();
    let mut ping = tokio::time::interval(PING_INTERVAL);
    loop {
        tokio::select! {
            msg = read.next() => {
                last_heard = Instant::now();
                match msg {
                    Some(Ok(Message::Text(text))) if text.trim() != "PONG" => feed.handle(&text).await,
                    Some(Ok(Message::Ping(data))) => send(&mut write, Message::Pong(data)).await?,
                    Some(Ok(Message::Close(frame))) => return Err(format!("closed by Polymarket: {frame:?}")),
                    Some(Ok(_)) => {}
                    Some(Err(e)) => return Err(format!("read failed: {e}")),
                    None => return Err("connection ended".to_string()),
                }
            }
            _ = ping.tick() => {
                if last_heard.elapsed() > SILENCE_LIMIT {
                    return Err(format!("nothing heard for {}s", SILENCE_LIMIT.as_secs()));
                }
                send(&mut write, Message::Text("PING".into())).await?;
            }
            () = stopped(stop) => return Ok(()),
        }
    }
}

/// Send one message, within [`SEND_LIMIT`].
async fn send<S: Sink<Message> + Unpin>(write: &mut S, msg: Message) -> Result<(), String>
where
    S::Error: std::fmt::Display,
{
    match tokio::time::timeout(SEND_LIMIT, write.send(msg)).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(e)) => Err(format!("send failed: {e}")),
        Err(_) => Err(format!("send took over {}s", SEND_LIMIT.as_secs())),
    }
}

impl<A: OrderApi + FillLookup> Feed<A> {
    /// One message from the channel: stop the leg of each fill it reports,
    /// and tell the owner of each fill told before whose trade failed.
    async fn handle(&self, text: &str) {
        for report in reports(text) {
            match report {
                Report::Matched { order_id, trades } => self.on_match(order_id, trades).await,
                Report::Failed { order_id, trade } => self.on_failed(&order_id, &trade).await,
            }
        }
    }

    /// Order `order_id` matched in `trades`: stop the leg that placed it,
    /// and take down what is left of an order it still held live
    /// ([`placer::pause_for_match`]). An order no leg placed may be one
    /// whose placement hasn't answered yet: its fill is kept a moment
    /// ([`hold_early_fill`]), under the same lock a placement records the
    /// order under.
    async fn on_match(&self, order_id: String, trades: Vec<String>) {
        let leg = {
            let mut s = self.state.write().await;
            let leg = owner(&s, &order_id);
            if leg.is_none() {
                hold_early_fill(&mut s, &order_id, trades.clone(), Instant::now());
            }
            leg
        };
        let Some(leg) = leg else {
            debug!("User channel: order {order_id} matched, and no leg placed it (yet)");
            return;
        };
        placer::pause_for_match(&self.api, &self.state, &self.alerter, &leg, &order_id, trades).await;
    }

    /// Trade `trade` of order `order_id` failed on Polymarket: it bought
    /// nothing. If its fill was told (it stopped a leg), tell the owner too;
    /// the leg stays paused, as a fill told is never taken back.
    async fn on_failed(&self, order_id: &str, trade: &str) {
        let leg = {
            let s = self.state.read().await;
            let told = s.fills_seen.get(order_id).is_some_and(|f| f.has_trade(trade));
            let leg = owner(&s, order_id).filter(|_| told);
            leg.and_then(|leg| {
                s.configs.iter().find(|c| c.id == leg).map(|c| (c.label.clone(), c.condition_id.clone()))
            })
        };
        if let Some((label, market)) = leg {
            self.alerter.info(
                AlertKind::Fill,
                Some(&market),
                format!(
                    "Trade failed · {label}\nA fill told for order {order_id} failed on Polymarket and bought nothing. \
                     The leg stays paused: resume it when ready."
                ),
            );
        }
    }

    /// Look up each order placed recently (`AppState::order_legs`) that may
    /// still fill (not found filled whole), a few at a time and off the
    /// state lock, and stop the leg of each fill found: Polymarket doesn't
    /// replay a fill that happened while the channel was down. A failed
    /// lookup is logged; the next (re)connect asks again, and the cancel and
    /// order-check paths still learn of a fill on their own.
    async fn resync(&self) {
        let ids: Vec<String> = {
            let s = self.state.read().await;
            let whole = |id: &String| s.fills_seen.get(id).is_some_and(placer::OrderFills::whole);
            s.order_legs.keys().filter(|id| !whole(id)).cloned().collect()
        };
        let mut looked = futures_util::stream::iter(ids)
            .map(|id| async move {
                let fills = self.api.fills(&id).await;
                (id, fills)
            })
            .buffer_unordered(LOOKUPS_AT_ONCE);
        while let Some((id, fills)) = looked.next().await {
            match fills {
                Ok(Some(trades)) => self.on_match(id, trades).await,
                Ok(None) => {}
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
        #[serde(default)]
        associate_trades: Option<Vec<String>>,
    },
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
struct MakerOrder {
    order_id: String,
    matched_amount: Decimal,
}

/// What an event says of one of the orders it names (not all of them ours).
#[derive(Debug, PartialEq, Eq)]
enum Report {
    /// It matched in these trades ([`trade_keys`]).
    Matched { order_id: String, trades: Vec<String> },
    /// Its trade `trade` failed on Polymarket: that trade filled nothing.
    Failed { order_id: String, trade: String },
}

/// What one message (an event, or an array of them) reports. In a trade:
/// each maker order with an amount matched, and the taker order, matched in
/// that trade at any status but FAILED. MATCHED comes first, and the match
/// is made then; a trade that fails on chain later leaves its leg paused,
/// which costs farming time, never money. A FAILED trade filled nothing. In
/// an order update: the order, once any of it matched, in the trades it
/// names. An event that can't be read is logged and skipped.
fn reports(text: &str) -> Vec<Report> {
    let events = match serde_json::from_str::<Value>(text) {
        Ok(Value::Array(events)) => events,
        Ok(event) => vec![event],
        Err(_) => {
            warn!("User channel: unreadable message ({} bytes)", text.len());
            return Vec::new();
        }
    };
    let mut out = Vec::new();
    for event in events {
        match serde_json::from_value::<Event>(event) {
            Ok(Event::Trade { id, status, taker_order_id, maker_orders }) => {
                let failed = status.eq_ignore_ascii_case("FAILED");
                if failed {
                    warn!("Trade {id} failed on Polymarket: nothing filled by it");
                } else {
                    info!("User channel: trade {id} {status}");
                }
                let orders = maker_orders.into_iter().filter(|m| m.matched_amount > Decimal::ZERO).map(|m| m.order_id);
                for order_id in orders.chain(taker_order_id.filter(|t| !t.is_empty())) {
                    out.push(if failed {
                        Report::Failed { order_id, trade: id.clone() }
                    } else {
                        Report::Matched { order_id, trades: vec![id.clone()] }
                    });
                }
            }
            Ok(Event::Order { id, kind, size_matched, associate_trades }) => {
                let matched = size_matched.unwrap_or_default();
                info!("User channel: order {id} {kind}, {matched} matched");
                if matched > Decimal::ZERO {
                    out.push(Report::Matched {
                        order_id: id,
                        trades: trade_keys(associate_trades.unwrap_or_default(), matched),
                    });
                }
            }
            Ok(Event::Other) => {}
            Err(e) => warn!("User channel: unreadable event: {e}"),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::test_support::{alerts, assert_paused_for_fill, env, leg, Env, Fake, TOKEN};
    use crate::engine::ws_manager::PlacedOrder;
    use crate::types::OrderStatus;
    use rust_decimal_macros::dec;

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
        e.state.write().await.fills_seen.insert("0xseen".into(), placer::OrderFills::filled_whole());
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

    /// Fills of orders no leg has recorded are kept EARLY_FILL_KEEP, never
    /// more than EARLY_FILL_LIMIT of them (the oldest goes first), and one
    /// is handed to the placement that records its order while still kept.
    #[tokio::test(start_paused = true)]
    async fn early_fills_are_kept_a_minute_and_never_more_than_the_limit() {
        let (e, api) = (env(vec![leg("a", dec!(0.01))]), Fake::new(dec!(0.01), dec!(0.01)));
        for n in 0..=EARLY_FILL_LIMIT {
            let update = json!({ "event_type": "order", "id": format!("0x{n}"), "type": "UPDATE",
                                 "size_matched": "10", "associate_trades": ["t1"] });
            feed(&e, &api).handle(&update.to_string()).await;
            tokio::time::advance(Duration::from_millis(10)).await;
        }
        let now = Instant::now();
        let mut s = e.state.write().await;
        assert_eq!(s.early_fills.len(), EARLY_FILL_LIMIT);
        assert_eq!(note_order(&mut s, "0x0", "a", now), None, "the oldest went first");
        assert_eq!(note_order(&mut s, "0x1", "a", now), Some(vec!["t1".to_string()]));
        drop(s);
        tokio::time::advance(EARLY_FILL_KEEP).await;
        let mut s = e.state.write().await;
        assert_eq!(note_order(&mut s, "0x2", "a", Instant::now()), None, "kept a minute at most");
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

    #[test]
    fn reconnects_back_off_and_start_over_after_a_stable_connection() {
        let short = Duration::from_secs(1);
        assert_eq!(next_delay(None, short), RECONNECT_BASE);
        assert_eq!(next_delay(Some(RECONNECT_BASE), short), RECONNECT_BASE * 2);
        assert_eq!(next_delay(Some(Duration::from_secs(40)), short), RECONNECT_MAX);
        assert_eq!(next_delay(Some(RECONNECT_MAX), STABLE_AFTER), RECONNECT_BASE);
    }

    /// The text of the next message the client sends, past its PINGs.
    async fn next_text<S>(ws: &mut S) -> String
    where
        S: futures_util::Stream<Item = std::result::Result<Message, tokio_tungstenite::tungstenite::Error>> + Unpin,
    {
        loop {
            if let Message::Text(t) = ws.next().await.unwrap().unwrap() {
                if t.as_str() != "PING" {
                    return t.to_string();
                }
            }
        }
    }

    /// The next connection the task makes to the stand-in, within 5 s.
    async fn accept(server: &tokio::net::TcpListener) -> tokio_tungstenite::WebSocketStream<tokio::net::TcpStream> {
        let (tcp, _) = tokio::time::timeout(Duration::from_secs(5), server.accept()).await.unwrap().unwrap();
        tokio_tungstenite::accept_async(tcp).await.unwrap()
    }

    async fn until_paused(e: &Env, id: &str) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while !is_paused(e, id).await {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
    }

    /// The whole task against a local stand-in for Polymarket: it subscribes
    /// to the whole account with the executor's credentials, a pushed fill
    /// stops its leg, a dropped connection is reconnected and the orders
    /// looked up (a fill missed meanwhile stops its leg), and the stop ends it.
    #[tokio::test]
    async fn the_channel_subscribes_reconnects_looks_up_and_stops() {
        let (e, api) = (env(vec![leg("a", dec!(0.01)), leg("b", dec!(0.01))]), Fake::new(dec!(0.01), dec!(0.01)));
        live(&e, "a", "0xa").await;
        live(&e, "b", "0xb").await;
        let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", server.local_addr().unwrap());
        let creds = Credentials::new(polymarket_client_sdk_v2::auth::Uuid::nil(), "x".into(), "y".into());
        let (stop_tx, stop_rx) = watch::channel(false);
        let task = tokio::spawn(run(url, feed(&e, &api), UserAuth::new(&creds), stop_rx));

        let mut ws = accept(&server).await;
        let sub: Value = serde_json::from_str(&next_text(&mut ws).await).unwrap();
        assert_eq!((sub["type"].as_str(), sub["markets"].as_array().map(Vec::len)), (Some("user"), Some(0)));
        assert_eq!(sub["auth"]["apiKey"], creds.key().to_string());
        assert_eq!((sub["auth"]["secret"].as_str(), sub["auth"]["passphrase"].as_str()), (Some("x"), Some("y")));
        ws.send(Message::Text(trade("MATCHED", "0xa").into())).await.unwrap();
        until_paused(&e, "a").await;

        api.partly_filled.lock().unwrap().push("0xb".into());
        drop(ws);
        let mut ws = accept(&server).await;
        assert!(next_text(&mut ws).await.contains("\"user\""), "subscribed again");
        until_paused(&e, "b").await;

        stop_tx.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(5), task).await.unwrap().unwrap();
        assert_eq!(alerts(&e).matches("Order filled").count(), 2);
    }

    /// The lookups after a connect wait for the write lock (a reader holds
    /// it) when a fill is pushed, which queues behind them; then the reader
    /// lets go. Both must get the lock: a waiter left unpolled while the
    /// same task waits behind it would hold the lock forever, and with it
    /// the whole engine.
    #[tokio::test]
    async fn a_fill_pushed_while_the_lookups_wait_for_the_lock_wedges_nothing() {
        let (e, api) = (env(vec![leg("a", dec!(0.01)), leg("b", dec!(0.01))]), Fake::new(dec!(0.01), dec!(0.01)));
        live(&e, "a", "0xa").await;
        live(&e, "b", "0xb").await;
        api.partly_filled.lock().unwrap().push("0xa".into());
        let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", server.local_addr().unwrap());
        let creds = Credentials::new(polymarket_client_sdk_v2::auth::Uuid::nil(), "x".into(), "y".into());
        let (stop_tx, stop_rx) = watch::channel(false);
        let reader = e.state.read().await;
        let task = tokio::spawn(run(url, feed(&e, &api), UserAuth::new(&creds), stop_rx));
        let mut ws = accept(&server).await;
        next_text(&mut ws).await;
        tokio::time::sleep(Duration::from_millis(100)).await; // the lookups queue for the write lock
        ws.send(Message::Text(fill("MATCHED", "0xb", "tb").into())).await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await; // the pushed fill queues behind them
        drop(reader);
        until_paused(&e, "a").await;
        until_paused(&e, "b").await;
        stop_tx.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(5), task).await.unwrap().unwrap();
    }

    /// What is left of a filled order is cancelled before markets.json is
    /// written: a slow disk never holds up pulling a resting order. The
    /// save waits (up to 2 s) to see whether the cancel went out first.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_rest_is_cancelled_before_the_pause_is_saved() {
        let (e, api) = (env(vec![leg("a", dec!(0.01))]), Fake::new(dec!(0.01), dec!(0.01)));
        live(&e, "a", "0xorder").await;
        let cancel_first = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (exchange, seen) = (Arc::clone(&api), Arc::clone(&cancel_first));
        e.state.write().await.markets_writer = Arc::new(move |path, configs| {
            let until = std::time::Instant::now() + Duration::from_secs(2);
            while exchange.cancelled.lock().unwrap().is_empty() && std::time::Instant::now() < until {
                std::thread::sleep(Duration::from_millis(5));
            }
            seen.store(!exchange.cancelled.lock().unwrap().is_empty(), std::sync::atomic::Ordering::SeqCst);
            crate::storage::save_markets(path, configs)
        });
        feed(&e, &api).handle(&trade("MATCHED", "0xorder")).await;
        assert!(
            cancel_first.load(std::sync::atomic::Ordering::SeqCst),
            "the pause was saved before the cancel went out"
        );
        tokio::time::timeout(Duration::from_secs(5), async {
            while status(&e, "a").await != Some(OrderStatus::Idle) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert_paused_for_fill(&e, "a", OrderStatus::Idle, Some("25")).await;
    }
}

use crate::engine::alerts::{count, Alerter, LegAlert};
use crate::engine::executor::Executor;
use crate::engine::orderbook::TokenBook;
use crate::engine::pairing;
use crate::engine::placer::{self, Bulk, OrderApi};
use crate::engine::quoter::QuoteAction;
use crate::engine::runner;
use crate::types::{AlertKind, MarketConfig, OrderStatus, WsCommand, WsPriceChangeEvent};
use futures_util::{Sink, SinkExt, StreamExt};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, watch, RwLock};
use tokio_tungstenite::{connect_async, tungstenite::Message};
use tracing::{debug, error, info, warn};

const WS_URL: &str = "wss://ws-subscriptions-clob.polymarket.com/ws/market";
const PING_INTERVAL: Duration = Duration::from_secs(10);
const RECONNECT_BASE_MS: u64 = 100;
const RECONNECT_MAX_MS: u64 = 5_000;
/// Longest a connection attempt may take.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Nothing heard (no book update, no reply to our PING every 10 s) for this
/// long: the connection is treated as dead — a half-open socket would
/// otherwise leave the bot quoting on a frozen book.
const SILENCE_LIMIT: Duration = Duration::from_secs(30);
/// A connection must last this long before the reconnect delay starts over;
/// a server that accepts and drops at once gets a growing delay, not a loop.
const STABLE_AFTER: Duration = Duration::from_secs(60);
/// While the feed keeps flapping, connect/disconnect alerts at most this often.
const FEED_ALERT_EVERY: Duration = Duration::from_secs(300);

/// The connection has been silent for longer than [`SILENCE_LIMIT`].
fn silent_too_long(last_heard: std::time::Instant, now: std::time::Instant) -> bool {
    now.saturating_duration_since(last_heard) > SILENCE_LIMIT
}

/// The reconnect delay after a connection that lasted `lasted`: back to the
/// base only after a stable one, otherwise doubled (capped).
fn next_backoff_ms(current: u64, lasted: Duration) -> u64 {
    if lasted >= STABLE_AFTER {
        RECONNECT_BASE_MS
    } else {
        (current * 2).min(RECONNECT_MAX_MS)
    }
}

/// The alert for a dropped feed: its title line, then how many open orders
/// are being cancelled and why the feed dropped.
fn feed_lost(reason: &str, cancelling: usize) -> String {
    format!("Price feed lost\nCancelling {}. Reason: {reason}", count(cancelling, "open order", "open orders"))
}

/// Whether a feed alert may go out now (at most one per [`FEED_ALERT_EVERY`]).
fn feed_alert_due(last: Option<std::time::Instant>, now: std::time::Instant) -> bool {
    last.is_none_or(|t| now.saturating_duration_since(t) >= FEED_ALERT_EVERY)
}
pub const MAX_PLACE_FAILURES: u32 = 3;

/// One of our orders as it was placed: its token, price and size in USD.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlacedOrder {
    pub token_id: String,
    pub price: rust_decimal::Decimal,
    /// What it was sent for: the price times the shares sent. The exchange
    /// takes shares to two decimals, so this can differ from the leg's size
    /// by a fraction of a cent.
    pub usd: rust_decimal::Decimal,
    /// When `pairing::decide` first found no leg holding it (its cancel
    /// confirmed, its leg removed); `None` while a leg holds it.
    pub released_at: Option<tokio::time::Instant>,
}

/// Shared application state — all tasks hold an Arc clone of this.
pub struct AppState {
    /// Tokens that have received their initial book snapshot.
    /// price_change events are ignored for tokens not in this set — they'd be
    /// superseded by the snapshot and could leave the book in an inconsistent state.
    pub snapshotted: HashSet<String>,
    /// One book per token_id (shared across configs for same token)
    pub books: HashMap<String, TokenBook>,
    /// Per-config order status
    pub order_status: HashMap<String, OrderStatus>,
    /// Our orders that went live, by order id, each with what it was sent
    /// for: the depth ahead leaves that out (`pairing::own_orders`), not the
    /// leg's size, which an Edit changes before the order is settled. A leg
    /// cancelling one no longer carries its price, yet the order rests in the
    /// book until Polymarket confirms it gone, and the feed's book shows it
    /// until its update arrives: until then it must still be left out of the
    /// depth ahead. Kept while a leg holds it (live or being cancelled), then
    /// until the feed's book shows it gone, for ten seconds at most
    /// (`pairing::RELEASED_ORDER_LIMIT`): `pairing::decide` drops the rest on
    /// every pass.
    pub placed_orders: HashMap<String, PlacedOrder>,
    /// Current market configs (refreshed by the watcher task)
    pub configs: Vec<MarketConfig>,
    /// Consecutive placement failure count per config — reset on success or reconnect
    pub place_failures: HashMap<String, u32>,
    /// Earliest next placement attempt per config after a failure (backoff).
    /// Cleared on success and when the leg is removed.
    pub place_retry_at: HashMap<String, tokio::time::Instant>,
    /// Which placement attempt owns a leg's `Placing` status. A task that
    /// finishes late (after the leg was reset under it and a newer attempt
    /// claimed it) must not touch the newer attempt's state.
    pub place_attempt: HashMap<String, u64>,
    /// Legs whose placement in flight was called off (paused, edited,
    /// removed, expired, auto-paused, or the feed dropped and its bulk cancel
    /// was answered) while its BUY may be on its way to Polymarket. The leg
    /// stays `Placing` until that BUY is answered, so nothing is placed
    /// beside it: `placer::run_place` sends nothing if it hasn't sent yet,
    /// and otherwise tracks the order it gets back and cancels it. Cleared
    /// when the placement ends.
    pub cancel_on_landing: HashSet<String>,
    /// What each leg's placement in flight sends, in USD: its price times the
    /// shares it is sent with, recorded when it claims the leg
    /// (`placer::begin_place`). `pairing::own_orders` counts a `Placing`
    /// leg's order at this, not at the leg's size, which an Edit can change
    /// meanwhile. Only read while the leg is `Placing`: every claim records
    /// its own.
    pub placing_usd: HashMap<String, rust_decimal::Decimal>,
    /// Source of attempt ids.
    pub next_attempt: u64,
    /// Unconfirmed cancel retries per leg: (order id, failed tries). The count
    /// restarts whenever the leg is cancelling a different order.
    pub cancel_failures: HashMap<String, (String, u32)>,
    /// The fills recorded for each of our orders that filled, by order id
    /// (`placer::OrderFills`): each fill pauses its leg and is reported once,
    /// however many paths learn of it, and a later fill of the same order
    /// pauses it again. Kept for the life of the process.
    pub fills_seen: HashMap<String, placer::OrderFills>,
    /// Legs paused for a fill whose pause couldn't be saved: the save is
    /// retried when a fill is learned again (`placer::stop_for_fill`), while
    /// the leg is still paused. Cleared once saved, on Resume and on Remove:
    /// one entry per leg at most.
    pub fill_pause_unsaved: HashSet<String>,
    /// An expiry was marked told (`MarketConfig::expiry_told`) since the
    /// last save: the quote loop's next pass saves it, once for all marked
    /// meanwhile (`runner::tell_waiting_expiries`), so no cancel waits on it.
    pub expiry_marks_unsaved: bool,
    /// The leg each of our recent orders was placed for, by order id: a fill
    /// the user channel reports (`engine::user_feed`) stops that leg even
    /// after it let go of the order (its cancel was confirmed first, or a
    /// re-peg replaced it). Kept while a leg holds the order, then for
    /// `user_feed::ORDER_MEMORY` (`user_feed::note_order`).
    pub order_legs: HashMap<String, crate::engine::user_feed::OrderLeg>,
    /// Fills the user channel reported for order ids no leg had recorded yet
    /// (an order filled before its placement's reply): applied when the
    /// placement records the id (`user_feed::note_order`). Kept for
    /// `user_feed::EARLY_FILL_KEEP`, at most `user_feed::EARLY_FILL_LIMIT`.
    pub early_fills: HashMap<String, crate::engine::user_feed::EarlyFill>,
    /// Path to markets.json — saved by engine-side changes (auto-pause, tick change, pause after rejections)
    pub markets_file: PathBuf,
    /// How the dashboard, and the pause after a fill (`placer::stop_for_fill`),
    /// write markets.json (`storage::save_markets`).
    pub markets_writer: crate::storage::MarketsWriter,
    /// Set by heartbeat after MAX_CONSECUTIVE_FAILURES failures, before it cancels.
    /// Prevents new placements until heartbeat recovers.
    pub heartbeat_paused: bool,
    /// Engine lifecycle phase — driven by the boot task, read by the dashboard
    /// to show first-run auto-start progress without a manual restart.
    pub engine_phase: crate::types::EnginePhase,
    /// Whether the engine's market WebSocket is currently connected. Display
    /// only (dashboard status strip) — no trading decision reads it.
    pub ws_connected: bool,
    /// When the last WS message arrived (display only).
    pub last_ws_msg: Option<std::time::Instant>,
    /// When the last successful heartbeat completed (display only).
    pub last_heartbeat_ok: Option<std::time::Instant>,
    /// The last answered heartbeat's round trip, send to answer; `None` until
    /// one is answered. A failure leaves it as it was (display only: the
    /// status strip hides it once `last_heartbeat_ok` is late).
    pub api_ping: Option<Duration>,
    /// Two-sided rule (`engine::pairing`): since when a live leg has been
    /// without a live order on the other outcome.
    pub pair_alone_since: HashMap<String, crate::engine::pairing::AloneClock>,
    /// Two-sided rule: how many times a leg was pulled for being alone in a
    /// row (sets its back-off; reset once both sides are live together).
    pub pair_pulls: HashMap<String, u32>,
    /// Two-sided rule: a pulled leg's back-off (kept apart from placement
    /// failures' `place_retry_at`, and only applied while the rule is in force).
    pub pair_retry_at: HashMap<String, tokio::time::Instant>,
    /// Two-sided rule: legs held off the book by it, and why (display).
    pub pair_wait: HashMap<String, crate::engine::pairing::PairWait>,
    /// "Not enough balance": when a leg first hit it (one short retry is allowed,
    /// as collateral can be briefly locked while a fill settles).
    pub low_balance_since: HashMap<String, std::time::Instant>,
    /// Legs paused because Polymarket said there wasn't enough balance (display;
    /// cleared on resume or pause).
    pub low_balance_paused: HashSet<String>,
    /// Legs whose order was just taken down for a re-peg: their next placement
    /// is announced as "Order moved" (`engine::runner`).
    pub repegging: HashSet<String>,
    /// The market feed dropped and hasn't reconnected: books are cleared and
    /// nothing is placed (`placer::begin_place`) until it's back.
    pub feed_down: bool,
    /// Placement failures in a row that were outages (network, 5xx, 429), not
    /// rejections: they only back off (`placer::outage`).
    pub place_outage: HashMap<String, u32>,
    /// Shutting down: nothing new is placed (`placer::begin_place`).
    pub stopping: bool,
    /// Placement calls still out (`placer::run_place`), whether or not their
    /// leg still waits for them: one called off meanwhile (paused, edited,
    /// expired, removed) sends nothing if that came before its last check
    /// before sending, and otherwise gets an order back and cancels it. Shutdown waits
    /// for them (`app::settle_placements`). Kept by `placer::InFlight`.
    pub placements_in_flight: Arc<std::sync::atomic::AtomicUsize>,
    /// Tokens whose open orders must be checked before any leg on them places
    /// again: a placement there failed in a way that leaves it unclear whether
    /// the order reached Polymarket (`placer::reconcile`). Shutdown reports any
    /// left (`app::shut_down`).
    pub reconcile_tokens: HashSet<String>,
    /// Tokens being checked right now (one check per token at a time), each
    /// with whether its check still covers every unclear placement there
    /// (`placer::Check`). An entry lives exactly as long as its check.
    pub reconciling: HashMap<String, placer::Check>,
    /// Legs with a re-peg in progress (one at a time per leg, `engine::runner`).
    pub repegging_now: HashSet<String>,
    /// A re-peg's tick read failed: no new re-peg for this leg until then.
    pub repeg_retry_at: HashMap<String, tokio::time::Instant>,
    /// Reward-zone climbs (`quoter::evaluate_climbing`): since when each
    /// leg's live order has had a higher safe price above it (its target or a
    /// fallback), without a break. Kept by `pairing::decide`: an entry goes on
    /// the first pass that finds no such price (or no book), and with its leg.
    pub climb_since: HashMap<String, crate::engine::quoter::ClimbClock>,
    /// Wakes the quote loop (`app::quote_loop`) when a climb clock starts, so
    /// it decides again once the clock is due (`pairing::next_climb_due`)
    /// even when no book update comes. `notify_one`, so a wake while the loop
    /// is busy is kept for its next wait.
    pub climb_wake: Arc<tokio::sync::Notify>,
    /// Markets (lower-cased condition ids) with the reward-zone fallback on:
    /// where the price below the best bid is thin, a leg there quotes at a
    /// protected price in the reward zone instead of waiting
    /// (`pairing::evaluate_leg`). Both outcomes' legs share it. Loaded from
    /// `zone_file` at startup (`zone_data::load_on`: only markets some leg
    /// farms) and changed only by the dashboard's switch, through
    /// `zone_data::set_zone` and `zone_data::prune_zone_if_no_legs`, which
    /// save the file first. Empty, so off everywhere, without a zone file.
    pub zone_fallback: HashSet<String>,
    /// The reward terms of the markets in `zone_fallback`, read every minute
    /// off the quote path (`zone_data::spawn`).
    pub zone_cache: Arc<crate::engine::zone_data::ZoneCache>,
    /// Where `zone_fallback` is saved: zone.json beside `markets_file`
    /// (`storage::zone_file`).
    pub zone_file: PathBuf,
    /// Wakes the reward-terms task (`zone_data::spawn`) to read the terms of
    /// every market on at once instead of at its next round. `notify_one`,
    /// so a wake during a round is kept for the next.
    pub zone_wake: Arc<tokio::sync::Notify>,
}

impl AppState {
    pub fn new(markets_file: PathBuf) -> Self {
        let zone_file = crate::storage::zone_file(&markets_file);
        Self {
            snapshotted: HashSet::new(),
            books: HashMap::new(),
            order_status: HashMap::new(),
            placed_orders: HashMap::new(),
            configs: Vec::new(),
            place_failures: HashMap::new(),
            place_retry_at: HashMap::new(),
            place_attempt: HashMap::new(),
            cancel_on_landing: HashSet::new(),
            placing_usd: HashMap::new(),
            next_attempt: 0,
            cancel_failures: HashMap::new(),
            fills_seen: HashMap::new(),
            fill_pause_unsaved: HashSet::new(),
            expiry_marks_unsaved: false,
            order_legs: HashMap::new(),
            early_fills: HashMap::new(),
            markets_file,
            markets_writer: Arc::new(crate::storage::save_markets),
            heartbeat_paused: false,
            engine_phase: crate::types::EnginePhase::AwaitingWallet,
            ws_connected: false,
            last_ws_msg: None,
            last_heartbeat_ok: None,
            api_ping: None,
            pair_alone_since: HashMap::new(),
            pair_pulls: HashMap::new(),
            pair_retry_at: HashMap::new(),
            pair_wait: HashMap::new(),
            low_balance_since: HashMap::new(),
            low_balance_paused: HashSet::new(),
            repegging: HashSet::new(),
            feed_down: false,
            place_outage: HashMap::new(),
            stopping: false,
            placements_in_flight: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            reconcile_tokens: HashSet::new(),
            reconciling: HashMap::new(),
            repegging_now: HashSet::new(),
            repeg_retry_at: HashMap::new(),
            climb_since: HashMap::new(),
            climb_wake: Arc::new(tokio::sync::Notify::new()),
            zone_fallback: HashSet::new(),
            zone_cache: Arc::new(crate::engine::zone_data::ZoneCache::new()),
            zone_file,
            zone_wake: Arc::new(tokio::sync::Notify::new()),
        }
    }

    /// The tokens the legs farm, each once: what the feed subscribes to and
    /// what the startup, timer and shutdown checks list open orders on. An
    /// empty token id (an invalid leg, loaded paused) is left out: it names no
    /// market, and the order library would read it as token 0.
    pub fn farmed_tokens(&self) -> Vec<String> {
        self.configs
            .iter()
            .filter(|c| !c.token_id.is_empty())
            .map(|c| c.token_id.clone())
            .collect::<HashSet<_>>()
            .into_iter()
            .collect()
    }

    /// The leg holding each order the legs hold (Live or Cancelling), by
    /// order id. A sweep reads it with the orders it cancels, so a fill it
    /// learns of stops the right leg even if that leg moves on meanwhile.
    pub fn order_owners(&self) -> HashMap<String, String> {
        self.order_status
            .iter()
            .filter_map(|(config_id, status)| match status {
                OrderStatus::Live { order_id, .. } | OrderStatus::Cancelling { order_id, .. } => {
                    Some((order_id.clone(), config_id.clone()))
                }
                _ => None,
            })
            .collect()
    }
}

/// Spawn the WS manager.
///
/// Owns the WebSocket connection. Reconnects automatically with backoff.
/// On disconnect: signals cancel_all, then reconnects and resubscribes.
///
/// `cmd_rx`: receives Subscribe/Unsubscribe commands from the markets watcher.
/// `stop_rx`: signals graceful shutdown.
pub fn spawn(
    state: Arc<RwLock<AppState>>,
    executor: Arc<Executor>,
    alerter: Arc<Alerter>,
    nudge: Arc<tokio::sync::Notify>,
    mut cmd_rx: mpsc::Receiver<WsCommand>,
    mut stop_rx: watch::Receiver<bool>,
) {
    tokio::spawn(async move {
        let mut backoff_ms = RECONNECT_BASE_MS;
        // Throttles the connect/disconnect alerts while the feed flaps.
        let mut last_feed_alert: Option<std::time::Instant> = None;
        let mut disconnect_alerted = false;

        loop {
            let Some(token_ids) = wait_for_markets(&state, &mut cmd_rx, &mut stop_rx).await else {
                info!("WS manager stopping");
                break;
            };

            info!("WS connecting ({} tokens)...", token_ids.len());

            let connected = match tokio::time::timeout(CONNECT_TIMEOUT, connect_async(WS_URL)).await {
                Ok(Ok((s, _))) => Ok(s),
                Ok(Err(e)) => Err(e.to_string()),
                Err(_) => Err(format!("no answer within {}s", CONNECT_TIMEOUT.as_secs())),
            };
            let ws_stream = match connected {
                Ok(s) => s,
                Err(e) => {
                    error!("WS connect failed: {}", e);
                    tokio::time::sleep(Duration::from_millis(backoff_ms)).await;
                    backoff_ms = (backoff_ms * 2).min(RECONNECT_MAX_MS);
                    continue;
                }
            };
            let connected_at = std::time::Instant::now();
            let (mut write, mut read) = ws_stream.split();

            // Subscribe all active token_ids immediately. If that fails the
            // connection is useless: wait and reconnect (still marked down).
            let sub = json!({
                "assets_ids": token_ids,
                "type": "market",
                "custom_feature_enabled": true
            });
            info!("WS sending subscribe: {}", sub);
            if let Err(e) = write.send(Message::Text(sub.to_string().into())).await {
                error!("WS initial subscribe failed: {}", e);
                tokio::time::sleep(Duration::from_millis(backoff_ms)).await;
                backoff_ms = (backoff_ms * 2).min(RECONNECT_MAX_MS);
                continue;
            }

            info!("WS connected");
            {
                let mut s = state.write().await;
                s.ws_connected = true;
                s.feed_down = false;
            }
            // Tell the user it's back only if they were told it went down.
            if disconnect_alerted {
                alerter.info(AlertKind::Connection, None, "Price feed back");
                disconnect_alerted = false;
            }
            let mut last_heard = std::time::Instant::now();

            let mut ping_ticker = tokio::time::interval(PING_INTERVAL);

            let mut subscribed: HashSet<String> = token_ids.into_iter().collect();

            let disconnect_reason = loop {
                tokio::select! {
                    msg = read.next() => {
                        const MAX_MESSAGE_BYTES: usize = 64 * 1024 * 1024; // 64 MB
                        if matches!(msg, Some(Ok(_))) {
                            last_heard = std::time::Instant::now();
                        }
                    match msg {
                            Some(Ok(Message::Text(text))) => {
                                if text.len() > MAX_MESSAGE_BYTES {
                                    warn!("WS message too large ({} bytes) — discarding", text.len());
                                    continue;
                                }
                                state.write().await.last_ws_msg = Some(std::time::Instant::now());
                                if text.trim() == "PONG" { continue; }
                                handle_message(&text, &state, &executor, &alerter, &nudge).await;
                            }
                            Some(Ok(Message::Binary(data))) => {
                                if data.len() > MAX_MESSAGE_BYTES {
                                    warn!("WS binary message too large ({} bytes) — discarding", data.len());
                                    continue;
                                }
                                debug!("WS recv binary ({} bytes)", data.len());
                                if let Ok(text) = std::str::from_utf8(&data) {
                                    handle_message(text, &state, &executor, &alerter, &nudge).await;
                                } else {
                                    warn!("WS binary message is not valid UTF-8");
                                }
                            }
                            Some(Ok(Message::Ping(data))) => {
                                debug!("WS recv Ping — sending Pong");
                                let _ = write.send(Message::Pong(data)).await;
                            }
                            Some(Ok(Message::Close(_))) => break "server closed".to_string(),
                            Some(Err(e)) => break format!("recv error: {e}"),
                            None => break "stream ended".to_string(),
                            _ => {}
                        }
                    }

                    _ = ping_ticker.tick() => {
                        if silent_too_long(last_heard, std::time::Instant::now()) {
                            break format!("no messages for {}s", SILENCE_LIMIT.as_secs());
                        }
                        if write.send(Message::Text("PING".into())).await.is_err() {
                            break "ping send failed".to_string();
                        }
                    }

                    Some(cmd) = cmd_rx.recv() => {
                        if let Err(reason) = apply_command(cmd, &mut subscribed, &mut write, &state).await {
                            break reason;
                        }
                    }

                    _ = stop_rx.changed() => {
                        if *stop_rx.borrow() { break "shutdown".to_string(); }
                    }
                }
            };

            state.write().await.ws_connected = false;
            if disconnect_reason == "shutdown" {
                break;
            }

            let (live_order_ids, owners) = {
                let mut s = state.write().await;
                (stop_for_disconnect(&mut s), s.order_owners())
            };

            warn!("WS disconnected: {} — cancelling {} bot orders", disconnect_reason, live_order_ids.len());
            let now = std::time::Instant::now();
            if feed_alert_due(last_feed_alert, now) {
                alerter.warn(AlertKind::Connection, None, feed_lost(&disconnect_reason, live_order_ids.len()));
                last_feed_alert = Some(now);
                disconnect_alerted = true;
            }

            cancel_after_disconnect(&*executor, &state, &alerter, &live_order_ids, &owners).await;

            // Back to a short delay only after a connection that stayed up.
            backoff_ms = next_backoff_ms(backoff_ms, connected_at.elapsed());
            tokio::time::sleep(Duration::from_millis(backoff_ms)).await;
        }
    });
}

/// The tokens the legs farm, once there is at least one; `None` once told to
/// stop. The server drops a connection that subscribes to nothing, so the
/// feed never connects without one.
async fn wait_for_markets(
    state: &RwLock<AppState>,
    cmd_rx: &mut mpsc::Receiver<WsCommand>,
    stop_rx: &mut watch::Receiver<bool>,
) -> Option<Vec<String>> {
    // Once every ~30s, so the operator knows the bot is alive but idle.
    const IDLE_LOG_EVERY: Duration = Duration::from_secs(30);
    let mut last_idle_log: Option<tokio::time::Instant> = None;
    loop {
        if *stop_rx.borrow() {
            return None;
        }
        // The state, not the command, says what to subscribe to: a Start
        // saves its leg there before it sends its Subscribe.
        let token_ids = state.read().await.farmed_tokens();
        if !token_ids.is_empty() {
            return Some(token_ids);
        }
        let now = tokio::time::Instant::now();
        if last_idle_log.is_none_or(|t| now.duration_since(t) >= IDLE_LOG_EVERY) {
            info!("WS manager: no markets configured, waiting... (add one from the dashboard)");
            last_idle_log = Some(now);
        }
        // A command wakes it at once and is dropped: the state is read
        // again, and the first connect subscribes to what it holds. One sent
        // since the read above is still queued, so it can't be lost. The
        // timer is the fallback for a leg that reaches the state without one.
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(3)) => {}
            Some(_) = cmd_rx.recv() => {}
            _ = stop_rx.changed() => { if *stop_rx.borrow() { return None; } }
        }
    }
}

/// Carry out one Subscribe/Unsubscribe from the dashboard on this connection.
/// `subscribed` is what the connection has subscribed to so far. `Err` says why
/// the connection is broken.
pub(crate) async fn apply_command<S: Sink<Message> + Unpin>(
    cmd: WsCommand,
    subscribed: &mut HashSet<String>,
    write: &mut S,
    state: &RwLock<AppState>,
) -> Result<(), String> {
    match cmd {
        WsCommand::Subscribe(tokens) => {
            let new: Vec<String> = tokens.into_iter().filter(|t| !subscribed.contains(t)).collect();
            if !new.is_empty() {
                let msg = json!({
                    "assets_ids": new,
                    "operation": "subscribe",
                    "custom_feature_enabled": true
                });
                if write.send(Message::Text(msg.to_string().into())).await.is_err() {
                    return Err("subscribe send failed".to_string());
                }
                new.iter().for_each(|t| {
                    subscribed.insert(t.clone());
                });
                info!("WS subscribed {} new tokens", new.len());
            }
        }
        WsCommand::Unsubscribe(tokens) => {
            // A Remove works out its tokens before it sends them, so a Start on
            // the same token can reach us first (its Subscribe a no-op). Only a
            // token no leg farms now is dropped. A Start after this read sends
            // its Subscribe after it, which re-subscribes the token.
            let farmed = state.read().await.farmed_tokens();
            let to_remove: Vec<String> =
                tokens.into_iter().filter(|t| subscribed.contains(t) && !farmed.contains(t)).collect();
            if !to_remove.is_empty() {
                let msg = json!({ "assets_ids": to_remove, "operation": "unsubscribe" });
                if write.send(Message::Text(msg.to_string().into())).await.is_err() {
                    return Err("unsubscribe send failed".to_string());
                }
                to_remove.iter().for_each(|t| {
                    subscribed.remove(t);
                });
                // Free book memory and snapshot state for removed tokens
                let mut s = state.write().await;
                for token in &to_remove {
                    s.books.remove(token);
                    s.snapshotted.remove(token);
                }
            }
        }
    }
    Ok(())
}

/// The feed dropped: block placement first, then collect the orders to cancel
/// — in one step, so nothing can be placed between the two. The books are
/// stale from here on and are rebuilt from snapshots on reconnect. Cancelling
/// ones are included: a cancel may not have completed before the disconnect,
/// and re-cancelling is idempotent.
fn stop_for_disconnect(s: &mut AppState) -> Vec<String> {
    s.feed_down = true;
    s.books.clear();
    s.snapshotted.clear();
    s.order_status
        .values()
        .filter_map(|status| match status {
            OrderStatus::Live { order_id, .. } | OrderStatus::Cancelling { order_id, .. } => Some(order_id.clone()),
            _ => None,
        })
        .collect()
}

/// The disconnect's bulk cancel of `requested` (from [`stop_for_disconnect`]),
/// with `owners` read in the same step (`AppState::order_owners`). An order
/// any try finds filled stops its leg (`placer::pause_for_fills`) before the
/// reset, which would free that leg like one whose order was cancelled.
async fn cancel_after_disconnect<A: OrderApi>(
    api: &A,
    state: &RwLock<AppState>,
    alerter: &Alerter,
    requested: &[String],
    owners: &HashMap<String, String>,
) {
    // Retry up to 3 times — only orders confirmed gone are reset. Resetting one
    // that is still open would let the bot place a second order beside it.
    let mut remaining = requested.to_vec();
    let mut filled = Vec::new();
    let mut answered = false;
    for attempt in 1u32..=3 {
        match api.cancel_many(&remaining).await {
            Ok(Bulk { open, filled: found }) => {
                answered = true;
                filled.extend(found);
                remaining = open;
                if remaining.is_empty() {
                    break;
                }
                warn!("cancel_orders attempt {}/3: {} order(s) still open", attempt, remaining.len());
            }
            Err(e) => error!("cancel_orders attempt {}/3 failed: {}", attempt, e),
        }
        if attempt < 3 {
            tokio::time::sleep(Duration::from_secs(attempt as u64)).await;
        }
    }

    placer::pause_for_fills(state, alerter, &filled, owners).await;
    if answered {
        let resolved: Vec<_> = {
            let mut s = state.write().await;
            let resolved = reset_after_bulk_cancel(&mut s, requested, &remaining);
            s.snapshotted.clear();
            s.books.clear();
            resolved.iter().map(|id| LegAlert::find(&s.configs, id, id)).collect()
        };
        // Each resolves the "Cancel not confirmed" told before
        // (`reset_after_bulk_cancel` returns only those).
        for leg in resolved {
            leg.resolved(
                alerter,
                AlertKind::OrderCancelled,
                "Cancel confirmed",
                "Confirmed by the reconnect's cancel.",
            );
        }
        if !remaining.is_empty() {
            alerter.error(
                AlertKind::Connection,
                None,
                format!(
                    "{} order(s) could not be confirmed cancelled after the price feed was lost. They are kept \
                     as cancelling and retried every 30 s; nothing new is placed on those legs until they are gone.",
                    remaining.len()
                ),
            );
        }
    } else {
        // No answer at all: every order in the request may still rest, and with
        // the feed down nothing checks a live one. Each is kept cancelling, so
        // nothing is placed beside it and the 30 s timer retries it until
        // Polymarket confirms it gone (`placer::confirm_stuck_cancel`), with or
        // without the feed. A placement in flight keeps its slot.
        let mut s = state.write().await;
        let now = std::time::Instant::now();
        for status in s.order_status.values_mut() {
            if let OrderStatus::Live { order_id, .. } = status {
                if requested.contains(order_id) {
                    *status = OrderStatus::Cancelling { order_id: order_id.clone(), since: now };
                }
            }
        }
        drop(s);
        alerter.error(
            AlertKind::Connection,
            None,
            "Could not cancel orders after the price feed was lost (3 attempts failed). They are kept as cancelling \
             and retried every 30 s; nothing new is placed on those legs until they are gone. Check your open \
             orders on Polymarket.",
        );
    }
}

/// After a reconnect's bulk cancel of `requested`, given the ones still open.
/// Only legs whose order was **in the request** are touched — an order that
/// appeared meanwhile (a placement that landed during the cancel) is left as it
/// is, tracked; resetting it would forget it and let the leg place a second one.
/// - order confirmed gone → Idle (and, if it was live, its placement-failure
///   count is cleared: the order did get on the book);
/// - order still open → kept `Cancelling` it, so nothing is placed beside it and
///   the 30 s timer keeps cancelling it;
/// - a placement in flight keeps its leg and is called off
///   (`AppState::cancel_on_landing`): its BUY may be on its way, and a freed
///   leg would place a second one. It sends nothing if this comes before its
///   last check before sending, and otherwise its order is cancelled when it lands.
///
/// Returns the legs (config ids) of stuck cancels this confirmed that had
/// already alerted.
pub fn reset_after_bulk_cancel(s: &mut AppState, requested: &[String], still_open: &[String]) -> Vec<String> {
    let mut had_live: HashSet<String> = HashSet::new();
    let mut freed: HashSet<String> = HashSet::new();
    let mut placing: Vec<String> = Vec::new();
    for (id, status) in s.order_status.iter_mut() {
        let order = match status {
            OrderStatus::Live { order_id, .. } | OrderStatus::Cancelling { order_id, .. } => Some(order_id.clone()),
            _ => None,
        };
        if let Some(order_id) = &order {
            if !requested.contains(order_id) {
                continue; // not part of this cancel: leave it alone
            }
            if still_open.contains(order_id) {
                *status = OrderStatus::Cancelling { order_id: order_id.clone(), since: std::time::Instant::now() };
                continue;
            }
        }
        if matches!(status, OrderStatus::Placing { .. }) {
            placing.push(id.clone());
            continue;
        }
        if matches!(status, OrderStatus::Live { .. }) {
            had_live.insert(id.clone());
        }
        *status = OrderStatus::Idle;
        freed.insert(id.clone());
    }
    s.cancel_on_landing.extend(placing);
    for id in &had_live {
        s.place_failures.remove(id);
    }
    // Stuck cancels just confirmed: report the ones that had raised a "can't confirm" alert.
    let confirmed: Vec<(String, (String, u32))> =
        s.cancel_failures.iter().filter(|(id, _)| freed.contains(*id)).map(|(k, v)| (k.clone(), v.clone())).collect();
    for (id, _) in &confirmed {
        s.cancel_failures.remove(id);
    }
    confirmed.into_iter().filter(|(_, (_, tries))| *tries >= placer::CANCEL_ALERT_AFTER).map(|(id, _)| id).collect()
}

/// Handle one incoming WS text message.
async fn handle_message(
    text: &str,
    state: &Arc<RwLock<AppState>>,
    executor: &Arc<Executor>,
    alerter: &Arc<Alerter>,
    nudge: &Arc<tokio::sync::Notify>,
) {
    let value: Value = match serde_json::from_str(text) {
        Ok(v) => v,
        Err(e) => {
            warn!("WS JSON parse error: {}", e);
            return;
        }
    };

    if handle_book_message(text, &value, state, executor, alerter, nudge).await {
        return;
    }

    let event_type = value.get("event_type").and_then(|v| v.as_str()).unwrap_or("");

    match event_type {
        "last_trade_price" => {
            // Trade executed — log only, no action needed for LP bot
            let asset_id = value.get("asset_id").and_then(|v| v.as_str()).unwrap_or("?");
            let price = value.get("price").and_then(|v| v.as_str()).unwrap_or("?");
            let size = value.get("size").and_then(|v| v.as_str()).unwrap_or("?");
            info!("Trade: asset={}... price={} size={}", asset_id.get(..8).unwrap_or(asset_id), price, size);
        }

        "tick_size_change" => {
            // Polymarket changed this market's tick size (e.g. 1¢ → 0.1¢).
            // Update the order library first, then the saved legs, so the next
            // quote uses the new tick and the order library accepts it.
            let Some((asset_id, new_tick)) = parse_tick_size_change(&value) else {
                warn!("tick_size_change with missing or invalid fields ignored");
                return;
            };
            let ours = state.read().await.configs.iter().any(|c| c.token_id == asset_id);
            if !ours {
                return;
            }
            if let Err(e) = executor.set_tick(&asset_id, new_tick) {
                warn!("tick_size_change ignored: {e}");
                return;
            }
            placer::apply_tick_change(state, alerter, &asset_id, new_tick).await;
        }

        "market_resolved" => {
            info!("Market resolved: {}", value.get("market").and_then(|v| v.as_str()).unwrap_or("?"));
        }

        _ => {}
    }
}

/// Book snapshots and price changes: update the books, then decide and act for
/// the legs on the affected tokens. Returns `false` for any other message.
/// Generic over [`OrderApi`] so it runs against the test fake too.
async fn handle_book_message<A: OrderApi>(
    text: &str,
    value: &Value,
    state: &Arc<RwLock<AppState>>,
    api: &Arc<A>,
    alerter: &Arc<Alerter>,
    nudge: &Arc<tokio::sync::Notify>,
) -> bool {
    // Full book snapshots: an array on subscribe, single `book` objects later
    // (after trades). Both replace the token's book, and are acted on like a
    // price change: a trade can sweep the bids ahead of us with no price_change.
    let snapshots = TokenBook::snapshots_in(value);
    if !snapshots.is_empty() {
        let affected_tokens: HashSet<String> = snapshots.iter().map(|snap| snap.asset_id.clone()).collect();
        {
            let mut s = state.write().await;
            for snap in snapshots {
                let asset_id = snap.asset_id.clone();
                let book = s.books.entry(asset_id.clone()).or_default();
                book.apply_snapshot(&snap);
                let (best_bid, best_ask, n_bids, n_asks) =
                    (book.best_bid, book.best_ask, book.bids.len(), book.asks.len());
                s.snapshotted.insert(asset_id.clone());
                info!(
                    "Book snapshot: {}... | best_bid={:?} best_ask={:?} bids={} asks={}",
                    asset_id.get(..8).unwrap_or(&asset_id),
                    best_bid,
                    best_ask,
                    n_bids,
                    n_asks
                );
            }
        }
        decide_and_execute(&affected_tokens, state, api, alerter, nudge).await;
        return true;
    }

    if value.get("event_type").and_then(|v| v.as_str()) != Some("price_change") {
        return false;
    }
    let event: WsPriceChangeEvent = match serde_json::from_str(text) {
        Ok(e) => e,
        Err(e) => {
            warn!("price_change parse error: {}", e);
            return true;
        }
    };

    let affected_tokens: HashSet<String> = event.price_changes.iter().map(|c| c.asset_id.clone()).collect();

    // Apply changes to books — skip tokens that haven't received their snapshot yet.
    // Price changes arriving before the snapshot would be wiped when the snapshot
    // arrives (apply_snapshot calls clear()), leaving the book in an inconsistent state.
    {
        let mut s = state.write().await;
        for change in &event.price_changes {
            if !s.snapshotted.contains(&change.asset_id) {
                continue; // snapshot hasn't arrived yet — will get authoritative state soon
            }
            let book = s.books.entry(change.asset_id.clone()).or_default();
            book.apply_change(change);
        }
    }

    decide_and_execute(&affected_tokens, state, api, alerter, nudge).await;
    true
}

/// Evaluate and act for each config on `affected_tokens` — and for the other
/// outcome of the same market, so a two-sided pair moves together
/// (engine::pairing). Decide under the lock, execute outside it.
async fn decide_and_execute<A: OrderApi>(
    affected_tokens: &HashSet<String>,
    state: &Arc<RwLock<AppState>>,
    api: &Arc<A>,
    alerter: &Arc<Alerter>,
    nudge: &Arc<tokio::sync::Notify>,
) {
    let actions: Vec<pairing::Decision> = {
        let mut s = state.write().await;
        let markets: HashSet<String> = s
            .configs
            .iter()
            .filter(|c| affected_tokens.contains(&c.token_id) && !c.condition_id.is_empty())
            .map(|c| c.condition_id.to_ascii_lowercase())
            .collect();
        let actions = pairing::decide(
            &mut s,
            |c| {
                affected_tokens.contains(&c.token_id)
                    || (!c.condition_id.is_empty() && markets.contains(&c.condition_id.to_ascii_lowercase()))
            },
            tokio::time::Instant::now(),
        );
        for pairing::Decision { config_id: id, action, token_id, .. } in &actions {
            let Some(c) = s.configs.iter().find(|c| &c.id == id) else { continue };
            let book = s.books.get(token_id);
            let status = s.order_status.get(id).cloned().unwrap_or_default();
            // Depth from the live order's price (or the target), as the quoter checks it.
            let best_bid = book.and_then(|b| b.best_bid).unwrap_or_default();
            let lower = if let OrderStatus::Live { price, .. } = &status { *price } else { best_bid - c.distance };
            let own = crate::engine::pairing::own_orders(&s, token_id);
            let depth = book.map(|b| b.others_depth_between(lower, best_bid, &own)).unwrap_or_default();
            if matches!(action, QuoteAction::Hold) {
                debug!("[{}] best_bid={:?} depth={} status={:?} → Hold", &c.label, best_bid, depth, status);
            } else {
                info!("[{}] best_bid={:?} depth={} status={:?} → {:?}", &c.label, best_bid, depth, status, action);
            }
        }
        actions
    };

    runner::execute(actions, api, state, alerter, nudge).await;
}

/// `(asset_id, new_tick_size)` from a `tick_size_change` market event. The
/// tick must be a positive decimal below 1; the order library additionally
/// only accepts Polymarket's known tick sizes.
fn parse_tick_size_change(value: &serde_json::Value) -> Option<(String, rust_decimal::Decimal)> {
    use std::str::FromStr;
    let asset = value.get("asset_id")?.as_str()?;
    if asset.is_empty() || asset.len() > 100 || !asset.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let tick = rust_decimal::Decimal::from_str(value.get("new_tick_size")?.as_str()?).ok()?;
    (tick > rust_decimal::Decimal::ZERO && tick < rust_decimal::Decimal::ONE).then(|| (asset.to_string(), tick))
}

#[cfg(test)]
mod feed_health_tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn a_silent_connection_is_dropped_after_the_limit() {
        let t0 = Instant::now();
        assert!(!silent_too_long(t0, t0 + Duration::from_secs(29)));
        assert!(!silent_too_long(t0, t0 + SILENCE_LIMIT));
        assert!(silent_too_long(t0, t0 + SILENCE_LIMIT + Duration::from_millis(1)));
        // PINGs go out every 10 s, so a live feed always answers well inside it.
        assert!(PING_INTERVAL * 2 < SILENCE_LIMIT);
    }

    #[test]
    fn the_reconnect_delay_only_resets_after_a_stable_connection() {
        // A server that accepts and drops at once: the delay keeps growing.
        let mut b = RECONNECT_BASE_MS;
        for _ in 0..10 {
            b = next_backoff_ms(b, Duration::from_millis(50));
        }
        assert_eq!(b, RECONNECT_MAX_MS);
        // A connection that stayed up a minute: back to the short delay.
        assert_eq!(next_backoff_ms(RECONNECT_MAX_MS, STABLE_AFTER), RECONNECT_BASE_MS);
    }

    #[test]
    fn feed_alerts_are_throttled_while_it_flaps() {
        let t0 = Instant::now();
        assert!(feed_alert_due(None, t0));
        assert!(!feed_alert_due(Some(t0), t0 + Duration::from_secs(60)));
        assert!(feed_alert_due(Some(t0), t0 + FEED_ALERT_EVERY));
    }

    #[test]
    fn a_lost_feed_says_how_many_orders_it_cancels_and_why() {
        assert_eq!(feed_lost("stream ended", 0), "Price feed lost\nCancelling 0 open orders. Reason: stream ended");
        assert_eq!(feed_lost("stream ended", 1), "Price feed lost\nCancelling 1 open order. Reason: stream ended");
        assert_eq!(
            feed_lost("silent for 30s: Ping · timeout", 2),
            "Price feed lost\nCancelling 2 open orders. Reason: silent for 30s: Ping · timeout"
        );
    }
}

#[cfg(test)]
mod bulk_cancel_tests {
    use super::*;
    use rust_decimal_macros::dec;

    /// After a reconnect's bulk cancel, only legs whose order is confirmed gone go
    /// back to Idle; a leg whose order is still open keeps cancelling it, so the
    /// bot never places a second order beside it.
    #[test]
    fn only_confirmed_cancels_free_a_leg() {
        let mut s = AppState::new(PathBuf::from("unused.json"));
        let live = |id: &str| OrderStatus::Live { order_id: id.into(), price: dec!(0.3) };
        s.order_status.insert("gone".into(), live("o1"));
        s.order_status.insert("stuck".into(), live("o2"));
        s.order_status.insert(
            "was_cancelling".into(),
            OrderStatus::Cancelling { order_id: "o3".into(), since: std::time::Instant::now() },
        );
        s.order_status.insert("placing".into(), OrderStatus::Placing { price: dec!(0.3) });
        s.place_failures.insert("gone".into(), 2);
        s.place_failures.insert("stuck".into(), 2);
        s.cancel_failures.insert("was_cancelling".into(), ("o3".into(), placer::CANCEL_ALERT_AFTER));

        let requested: Vec<String> = ["o1", "o2", "o3"].map(String::from).to_vec();
        let resolved = reset_after_bulk_cancel(&mut s, &requested, &["o2".to_string()]);

        assert_eq!(s.order_status.get("gone"), Some(&OrderStatus::Idle));
        assert!(
            matches!(s.order_status.get("stuck"), Some(OrderStatus::Cancelling { order_id, .. }) if order_id == "o2")
        );
        assert_eq!(s.order_status.get("was_cancelling"), Some(&OrderStatus::Idle), "its cancel was confirmed");
        assert_eq!(s.order_status.get("placing"), Some(&OrderStatus::Placing { price: dec!(0.3) }), "its BUY may land");
        assert!(!s.place_failures.contains_key("gone"), "its order did get on the book");
        assert_eq!(s.place_failures.get("stuck"), Some(&2), "unchanged while still open");
        assert_eq!(resolved, vec!["was_cancelling".to_string()], "the alerted stuck cancel is reported once");
        assert!(s.cancel_failures.is_empty());
    }

    /// An order placed while the bulk cancel was running isn't in the request:
    /// its leg is not reset to Idle, so the order stays tracked and the leg
    /// can't place a second one beside it. A cancel started meanwhile is left
    /// to finish.
    #[test]
    fn an_order_placed_during_the_cancel_stays_tracked() {
        let mut s = AppState::new(PathBuf::from("unused.json"));
        let live = |id: &str| OrderStatus::Live { order_id: id.into(), price: dec!(0.3) };
        s.order_status.insert("old".into(), live("o1"));
        s.order_status.insert("landed".into(), live("o-new")); // placed after the request was sent
        s.order_status.insert(
            "cancelling_new".into(),
            OrderStatus::Cancelling { order_id: "o-x".into(), since: std::time::Instant::now() },
        );
        reset_after_bulk_cancel(&mut s, &["o1".to_string()], &[]);
        assert_eq!(s.order_status.get("old"), Some(&OrderStatus::Idle), "its order was cancelled");
        assert_eq!(s.order_status.get("landed"), Some(&live("o-new")), "not in the request: still tracked");
        assert!(
            matches!(s.order_status.get("cancelling_new"), Some(OrderStatus::Cancelling { order_id, .. }) if order_id == "o-x"),
            "a cancel started meanwhile is left to finish"
        );
    }
}

#[cfg(test)]
mod tick_event_tests {
    use super::parse_tick_size_change;
    use rust_decimal_macros::dec;
    use serde_json::json;

    #[test]
    fn parses_the_documented_message() {
        let v = json!({"event_type":"tick_size_change","market":"0x74","asset_id":"10750588","old_tick_size":"0.01","new_tick_size":"0.001","timestamp":"1782753357257"});
        assert_eq!(parse_tick_size_change(&v), Some(("10750588".to_string(), dec!(0.001))));
    }

    #[test]
    fn rejects_bad_fields() {
        for v in [
            json!({"asset_id":"1"}),
            json!({"new_tick_size":"0.01"}),
            json!({"asset_id":"","new_tick_size":"0.01"}),
            json!({"asset_id":"12a","new_tick_size":"0.01"}),
            json!({"asset_id":"1".repeat(101),"new_tick_size":"0.01"}),
            json!({"asset_id":"1","new_tick_size":"0"}),
            json!({"asset_id":"1","new_tick_size":"-0.01"}),
            json!({"asset_id":"1","new_tick_size":"1"}),
            json!({"asset_id":"1","new_tick_size":"abc"}),
            json!({"asset_id":"1","new_tick_size":0.01}),
            json!({"asset_id":1,"new_tick_size":"0.01"}),
        ] {
            assert_eq!(parse_tick_size_change(&v), None, "{v}");
        }
    }
}

#[cfg(test)]
mod farmed_tokens_tests {
    use super::AppState;
    use crate::engine::test_support::{leg, TOKEN};
    use rust_decimal_macros::dec;

    /// A leg loaded paused because its token id is empty must never reach
    /// Polymarket as token "": not in the feed's subscription, nor in the
    /// startup, timer or shutdown order checks (all built from this list).
    #[test]
    fn an_empty_token_id_is_never_farmed() {
        let mut s = AppState::new("unused.json".into());
        let mut no_token = leg("none", dec!(0.01));
        no_token.token_id = String::new();
        no_token.paused = true;
        s.configs = vec![no_token.clone()];
        assert!(s.farmed_tokens().is_empty(), "nothing to subscribe to or cancel on");

        // Other invalid values keep their token: its stray orders are still found and cancelled.
        let mut bad_distance = leg("bad", dec!(0.01));
        bad_distance.token_id = "456".into();
        bad_distance.distance = dec!(0);
        bad_distance.paused = true;
        s.configs = vec![leg("a", dec!(0.01)), no_token, bad_distance, leg("b", dec!(0.01))];
        let mut tokens = s.farmed_tokens();
        tokens.sort();
        let mut want = vec![TOKEN.to_string(), "456".to_string()];
        want.sort();
        assert_eq!(tokens, want, "each token once, the empty one left out");
    }
}

#[cfg(test)]
mod idle_feed_tests {
    use super::*;
    use crate::engine::test_support::{leg, TOKEN};
    use rust_decimal_macros::dec;
    use tokio::time::Instant;

    type Waiting = tokio::task::JoinHandle<Option<Vec<String>>>;

    /// The feed with no market, waiting for one, and what tells it of one.
    fn idle(state: &Arc<RwLock<AppState>>) -> (Waiting, mpsc::Sender<WsCommand>, watch::Sender<bool>) {
        let (cmd_tx, mut cmd_rx) = mpsc::channel(20);
        let (stop_tx, mut stop_rx) = watch::channel(false);
        let state = Arc::clone(state);
        let waiting = tokio::spawn(async move { wait_for_markets(&state, &mut cmd_rx, &mut stop_rx).await });
        (waiting, cmd_tx, stop_tx)
    }

    fn no_markets() -> Arc<RwLock<AppState>> {
        Arc::new(RwLock::new(AppState::new("unused.json".into())))
    }

    /// The first Start sends its Subscribe after it saved the leg: the idle
    /// feed goes to connect at once, with the token read from the state,
    /// not seconds later.
    #[tokio::test(start_paused = true)]
    async fn the_first_subscribe_wakes_the_idle_feed_at_once() {
        let state = no_markets();
        let (waiting, cmd_tx, _stop) = idle(&state);
        tokio::time::sleep(Duration::from_millis(500)).await;

        let started = Instant::now();
        state.write().await.configs.push(leg("a", dec!(0.01)));
        cmd_tx.send(WsCommand::Subscribe(vec![TOKEN.into()])).await.unwrap();
        assert_eq!(waiting.await.unwrap(), Some(vec![TOKEN.to_string()]));
        assert!(started.elapsed() < Duration::from_millis(50), "waited {:?}", started.elapsed());
    }

    /// A Subscribe for a token no leg farms (removed meanwhile) doesn't
    /// connect with nothing to subscribe to; a stop still ends the wait at
    /// once.
    #[tokio::test(start_paused = true)]
    async fn the_idle_feed_never_connects_without_a_market_and_stops_when_told() {
        let state = no_markets();
        let (mut waiting, cmd_tx, stop) = idle(&state);
        cmd_tx.send(WsCommand::Subscribe(vec![TOKEN.into()])).await.unwrap();
        assert!(tokio::time::timeout(Duration::from_secs(60), &mut waiting).await.is_err(), "still waiting");

        let started = Instant::now();
        stop.send(true).unwrap();
        assert_eq!(waiting.await.unwrap(), None);
        assert!(started.elapsed() < Duration::from_millis(50), "waited {:?}", started.elapsed());
    }

    /// A leg that reaches the state without a Subscribe is still picked up
    /// by the fallback timer, within a few seconds.
    #[tokio::test(start_paused = true)]
    async fn a_leg_without_a_subscribe_is_found_by_the_fallback_timer() {
        let state = no_markets();
        let (waiting, _cmd_tx, _stop) = idle(&state);
        tokio::time::sleep(Duration::from_millis(500)).await;

        let started = Instant::now();
        state.write().await.configs.push(leg("a", dec!(0.01)));
        assert_eq!(waiting.await.unwrap(), Some(vec![TOKEN.to_string()]));
        assert!(started.elapsed() <= Duration::from_secs(3), "waited {:?}", started.elapsed());
    }
}

#[cfg(test)]
mod book_message_tests {
    use super::*;
    use crate::engine::placer::Fate;
    use crate::engine::test_support::{alerts, assert_paused_for_fill, env, leg, Env, Fake, TOKEN};
    use rust_decimal::Decimal;
    use rust_decimal_macros::dec;
    use tokio::sync::Notify;

    /// A leg 2¢ under the best bid that needs $400 of other bids ahead of it.
    fn protected_leg() -> MarketConfig {
        let mut a = leg("a", dec!(0.01));
        a.distance = dec!(0.02);
        a.min_depth_between = dec!(400);
        a
    }

    /// A single `book` message (as Polymarket sends after a trade): a level at
    /// 28¢ (where our order rests), the best bid worth `usd_at_best`, and asks
    /// a cent above it.
    fn book_msg(best_bid: Decimal, usd_at_best: Decimal) -> Value {
        json!({
            "event_type": "book",
            "asset_id": TOKEN,
            "market": "0xabc",
            "bids": [
                {"price": "0.28", "size": "1000"},
                {"price": best_bid.to_string(), "size": (usd_at_best / best_bid).round_dp(2).to_string()},
            ],
            "asks": [{"price": (best_bid + dec!(0.01)).to_string(), "size": "500"}],
            "timestamp": "1782753357257",
            "hash": "x"
        })
    }

    /// Feed one message through the book path and let spawned tasks finish.
    async fn send(e: &Env, api: &Arc<Fake>, n: &Arc<Notify>, msg: Value) {
        assert!(handle_book_message(&msg.to_string(), &msg, &e.state, api, &e.alerter, n).await);
        tokio::time::sleep(Duration::from_millis(60)).await;
    }

    /// The leg is live at 28¢ with $600 of other bids ahead at 30¢: protected.
    async fn live_with_depth(legs: Vec<MarketConfig>) -> (Env, Arc<Fake>, Arc<Notify>) {
        let (e, api, n) = (env(legs), Fake::new(dec!(0.01), dec!(0.01)), Arc::new(Notify::new()));
        {
            let mut s = e.state.write().await;
            s.order_status.insert("a".into(), OrderStatus::Live { order_id: "o1".into(), price: dec!(0.28) });
            s.snapshotted.insert(TOKEN.into());
            let book = s.books.entry(TOKEN.into()).or_default();
            book.bids.insert(dec!(0.28), dec!(1000));
            book.bids.insert(dec!(0.30), dec!(2000));
            book.asks.insert(dec!(0.31), dec!(500));
            (book.best_bid, book.best_ask) = (Some(dec!(0.30)), Some(dec!(0.31)));
        }
        (e, api, n)
    }

    /// A trade sweeps the bids ahead of our order and Polymarket sends a fresh
    /// `book`, with no price_change. That snapshot alone must pull the order,
    /// not leave it exposed until the next price_change or the 30 s timer.
    #[tokio::test]
    async fn a_snapshot_that_removes_the_depth_ahead_pulls_the_order() {
        let (e, api, n) = live_with_depth(vec![protected_leg()]).await;
        send(&e, &api, &n, book_msg(dec!(0.30), dec!(30))).await; // only $30 ahead now
        assert_eq!(*api.cancelled.lock().unwrap(), vec!["o1".to_string()], "pulled on the snapshot alone");
        assert_eq!(e.state.read().await.order_status.get("a"), Some(&OrderStatus::Idle));
        assert!(alerts(&e).contains("Order cancelled · leg a"));
    }

    #[tokio::test]
    async fn a_snapshot_past_the_auto_pause_limit_pauses_the_leg() {
        let mut a = protected_leg();
        a.benchmark_bid = Some(dec!(0.30));
        a.max_volatility = Some(dec!(0.05));
        let (e, api, n) = live_with_depth(vec![a]).await;
        send(&e, &api, &n, book_msg(dec!(0.36), dec!(600))).await;
        assert!(e.state.read().await.configs[0].paused, "auto-paused");
        assert_eq!(*api.cancelled.lock().unwrap(), vec!["o1".to_string()]);
        assert!(alerts(&e).contains("Auto-paused: price moved · leg a"));
    }

    #[tokio::test]
    async fn a_snapshot_that_changes_nothing_does_nothing() {
        let (e, api, n) = live_with_depth(vec![protected_leg()]).await;
        send(&e, &api, &n, book_msg(dec!(0.30), dec!(600))).await;
        assert!(api.cancelled.lock().unwrap().is_empty());
        assert!(api.placed.lock().unwrap().is_empty());
        assert_eq!(
            e.state.read().await.order_status.get("a"),
            Some(&OrderStatus::Live { order_id: "o1".into(), price: dec!(0.28) })
        );
        assert!(!alerts(&e).contains("leg a"), "no alert");
    }

    /// On subscribe (and after a reconnect) the books arrive as one array: an
    /// idle leg quotes from it at once, through the normal checks, instead of
    /// waiting for the first price change. A token with no leg is only stored.
    #[tokio::test]
    async fn the_subscribe_snapshots_start_quoting_and_ignore_other_tokens() {
        let (e, api, n) = (env(vec![protected_leg()]), Fake::new(dec!(0.01), dec!(0.01)), Arc::new(Notify::new()));
        let mut other = book_msg(dec!(0.50), dec!(600));
        other["asset_id"] = json!("123");
        send(&e, &api, &n, json!([book_msg(dec!(0.30), dec!(600)), other])).await;
        assert_eq!(*api.placed.lock().unwrap(), vec![dec!(0.28)], "one order, for the leg's token only");
        let s = e.state.read().await;
        assert!(s.snapshotted.contains(TOKEN) && s.snapshotted.contains("123"));
        assert!(matches!(s.order_status.get("a"), Some(OrderStatus::Live { price, .. }) if *price == dec!(0.28)));
    }

    /// The 30 s timer decides a Place at 28¢ ($600 ahead). Before it claims the
    /// leg, a `book` update takes the depth away, and the feed's own decision
    /// for the still-idle leg is to wait. The timer's old decision must send
    /// nothing.
    #[tokio::test]
    async fn a_timer_place_decided_before_a_book_update_took_the_depth_sends_nothing() {
        let (e, api, n) = (env(vec![protected_leg()]), Fake::new(dec!(0.01), dec!(0.01)), Arc::new(Notify::new()));
        {
            let mut s = e.state.write().await;
            s.snapshotted.insert(TOKEN.into());
            let book = s.books.entry(TOKEN.into()).or_default();
            book.bids.insert(dec!(0.30), dec!(2000));
            book.asks.insert(dec!(0.31), dec!(500));
            (book.best_bid, book.best_ask) = (Some(dec!(0.30)), Some(dec!(0.31)));
        }
        let timer = pairing::decide(&mut *e.state.write().await, |_| true, tokio::time::Instant::now());
        assert_eq!(timer[0].action, QuoteAction::Place { price: dec!(0.28) });
        send(&e, &api, &n, book_msg(dec!(0.30), dec!(30))).await; // only $30 ahead now
        assert!(api.placed.lock().unwrap().is_empty(), "the feed waits for depth");
        runner::execute(timer, &api, &e.state, &e.alerter, &n).await;
        tokio::time::sleep(Duration::from_millis(60)).await;
        let placed = api.placed.lock().unwrap().clone();
        assert!(placed.is_empty(), "the timer's old decision sent a BUY at {placed:?}");
        assert_eq!(e.state.read().await.order_status.get("a").cloned().unwrap_or_default(), OrderStatus::Idle);
    }

    /// The 30 s timer decides a Place at 28¢ ($600 ahead). Before it claims
    /// the leg the feed drops (placing blocked, the books cleared) and comes
    /// back (placing allowed) ahead of the token's new snapshot. The old
    /// decision has no book to be checked against and must send nothing. The
    /// snapshot that follows is what the leg quotes from: the best bid fell to
    /// 25¢, where a BUY at 28¢ would take the 26¢ ask.
    #[tokio::test]
    async fn a_place_decided_before_a_feed_reconnect_sends_nothing_before_the_snapshot() {
        let (e, api, n) = (env(vec![protected_leg()]), Fake::new(dec!(0.01), dec!(0.01)), Arc::new(Notify::new()));
        {
            let mut s = e.state.write().await;
            s.snapshotted.insert(TOKEN.into());
            let book = s.books.entry(TOKEN.into()).or_default();
            book.bids.insert(dec!(0.30), dec!(2000));
            book.asks.insert(dec!(0.31), dec!(500));
            (book.best_bid, book.best_ask) = (Some(dec!(0.30)), Some(dec!(0.31)));
        }
        let timer = pairing::decide(&mut *e.state.write().await, |_| true, tokio::time::Instant::now());
        assert_eq!(timer[0].action, QuoteAction::Place { price: dec!(0.28) });
        // The disconnect, as `spawn` handles it, with nothing of ours to cancel.
        {
            let mut s = e.state.write().await;
            s.feed_down = true;
            s.books.clear();
            s.snapshotted.clear();
            assert!(reset_after_bulk_cancel(&mut s, &[], &[]).is_empty());
            s.snapshotted.clear();
            s.books.clear();
        }
        e.state.write().await.feed_down = false; // reconnected and subscribed, no snapshot yet

        let attempts_before = e.state.read().await.next_attempt;
        runner::execute(timer, &api, &e.state, &e.alerter, &n).await;
        tokio::time::sleep(Duration::from_millis(60)).await;
        let placed = api.placed.lock().unwrap().clone();
        assert!(placed.is_empty(), "the decision from before the disconnect sent a BUY at {placed:?} with no book");
        {
            let s = e.state.read().await;
            assert_eq!(s.order_status.get("a").cloned().unwrap_or_default(), OrderStatus::Idle);
            // Refused at the claim, not later by the check before the POST.
            assert_eq!(s.next_attempt, attempts_before, "the leg was claimed");
            assert!(!s.place_attempt.contains_key("a"));
        }

        let snapshot = json!([{
            "event_type": "book",
            "asset_id": TOKEN,
            "market": "0xabc",
            "bids": [{"price": "0.25", "size": "2400"}],
            "asks": [{"price": "0.26", "size": "500"}],
            "timestamp": "1782753357257",
            "hash": "x"
        }]);
        send(&e, &api, &n, snapshot).await; // $600 at 25¢
        assert_eq!(*api.placed.lock().unwrap(), vec![dec!(0.23)], "quoted from the snapshot");
    }

    /// A Place at 28¢ is claimed with the book ($600 ahead) and its tick read
    /// is slow. Meanwhile the feed drops; leg b's live order (another market)
    /// goes into the bulk cancel, and all three cancel attempts fail. With no
    /// answer every status is kept, so the leg is still this placement's. The
    /// feed comes back (placing allowed) ahead of the token's new snapshot, and
    /// then the tick read ends. With no book to check the price against,
    /// nothing may be sent and no failure charged. The snapshot that follows
    /// is what the leg quotes from: the best bid fell to 25¢.
    #[tokio::test]
    async fn a_placement_whose_tick_read_spans_a_reconnect_sends_nothing_before_the_snapshot() {
        let mut b = leg("b", dec!(0.01));
        (b.token_id, b.condition_id) = ("456".into(), "0xdef".into());
        let (e, api, n) = (env(vec![protected_leg(), b]), Fake::new(dec!(0.01), dec!(0.01)), Arc::new(Notify::new()));
        let b_live = OrderStatus::Live { order_id: "ob".into(), price: dec!(0.40) };
        {
            let mut s = e.state.write().await;
            s.order_status.insert("b".into(), b_live.clone());
            s.snapshotted.insert(TOKEN.into());
            let book = s.books.entry(TOKEN.into()).or_default();
            book.bids.insert(dec!(0.30), dec!(2000));
            book.asks.insert(dec!(0.31), dec!(500));
            (book.best_bid, book.best_ask) = (Some(dec!(0.30)), Some(dec!(0.31)));
        }
        let tick = Arc::new(Notify::new());
        *api.tick_gate.lock().unwrap() = Some(Arc::clone(&tick));
        let timer = pairing::decide(&mut *e.state.write().await, |_| true, tokio::time::Instant::now());
        assert_eq!(timer[0].action, QuoteAction::Place { price: dec!(0.28) });
        runner::execute(timer, &api, &e.state, &e.alerter, &n).await;
        let started = tokio::time::timeout(Duration::from_secs(5), api.tick_entered.notified()).await;
        assert!(started.is_ok(), "no tick read reached the gate within 5 s: the placement never started");
        assert_eq!(e.state.read().await.order_status.get("a"), Some(&OrderStatus::Placing { price: dec!(0.28) }));
        // The disconnect, as `spawn` handles it: placing blocked, books and
        // snapshots dropped, and the orders to cancel collected in one step.
        let requested: Vec<String> = {
            let mut s = e.state.write().await;
            s.feed_down = true;
            s.books.clear();
            s.snapshotted.clear();
            s.order_status
                .values()
                .filter_map(|status| match status {
                    OrderStatus::Live { order_id, .. } | OrderStatus::Cancelling { order_id, .. } => {
                        Some(order_id.clone())
                    }
                    _ => None,
                })
                .collect()
        };
        assert_eq!(requested, vec!["ob".to_string()], "a bulk cancel goes out, so it can go unanswered");
        // All three `cancel_orders` attempts fail: no answer, so `spawn` keeps
        // every status (no `reset_after_bulk_cancel`) and a keeps its slot.
        e.state.write().await.feed_down = false; // reconnected and subscribed, no snapshot yet
        assert_eq!(e.state.read().await.order_status.get("a"), Some(&OrderStatus::Placing { price: dec!(0.28) }));

        tick.notify_one();
        tokio::time::sleep(Duration::from_millis(60)).await;
        let placed = api.placed.lock().unwrap().clone();
        assert!(placed.is_empty(), "the POST was sent at {placed:?} with no book");
        {
            let s = e.state.read().await;
            assert_eq!(s.order_status.get("a"), Some(&OrderStatus::Idle));
            assert_eq!(s.order_status.get("b"), Some(&b_live), "kept: its cancel got no answer");
            assert_eq!(s.placements_in_flight.load(std::sync::atomic::Ordering::SeqCst), 0);
            assert!(s.place_failures.is_empty() && s.place_retry_at.is_empty() && s.place_outage.is_empty());
        }

        *api.tick_gate.lock().unwrap() = None;
        let snapshot = json!([{
            "event_type": "book",
            "asset_id": TOKEN,
            "market": "0xabc",
            "bids": [{"price": "0.25", "size": "2400"}],
            "asks": [{"price": "0.26", "size": "500"}],
            "timestamp": "1782753357257",
            "hash": "x"
        }]);
        send(&e, &api, &n, snapshot).await; // $600 at 25¢
        assert_eq!(*api.placed.lock().unwrap(), vec![dec!(0.23)], "quoted from the snapshot");
    }

    /// A BUY at 28¢ reaches Polymarket and its reply is slow. Meanwhile a
    /// `book` takes the depth ahead away; the leg, still placing, can only
    /// hold. When the reply lands, the order rests with $30 ahead: the engine
    /// must be nudged to look at it at once, not leave it there until the
    /// next book message or the 30 s timer. The clock is paused: each sleep
    /// returns only once every spawned task is waiting, so no step races time.
    #[tokio::test(start_paused = true)]
    async fn an_order_that_lands_after_the_depth_went_is_checked_at_once() {
        let (e, api, n) = (env(vec![protected_leg()]), Fake::new(dec!(0.01), dec!(0.01)), Arc::new(Notify::new()));
        let reply = Arc::new(Notify::new());
        *api.place_gate.lock().unwrap() = Some(Arc::clone(&reply));
        send(&e, &api, &n, book_msg(dec!(0.30), dec!(600))).await;
        assert_eq!(*api.placed.lock().unwrap(), vec![dec!(0.28)], "taken by Polymarket, the reply held");
        send(&e, &api, &n, book_msg(dec!(0.30), dec!(30))).await; // only $30 ahead now
        assert!(api.cancelled.lock().unwrap().is_empty(), "the placing leg holds");

        reply.notify_one(); // the reply lands
        tokio::time::sleep(Duration::from_millis(60)).await;
        let live = OrderStatus::Live { order_id: "0xorder".into(), price: dec!(0.28) };
        assert_eq!(e.state.read().await.order_status.get("a"), Some(&live));
        let nudged = tokio::time::timeout(Duration::from_millis(50), n.notified()).await.is_ok();
        assert!(nudged, "the order that landed waits for the next book message or the 30 s timer");
        // The pass a nudge runs (the quote loop's) pulls it.
        let pass = pairing::decide(&mut *e.state.write().await, |_| true, tokio::time::Instant::now());
        runner::execute(pass, &api, &e.state, &e.alerter, &n).await;
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert_eq!(*api.cancelled.lock().unwrap(), vec!["0xorder".to_string()]);
    }

    /// A BUY at 28¢ ($600 ahead) reaches Polymarket and its reply is held.
    /// Returns what lets the reply land.
    async fn placed_with_the_reply_held(e: &Env, api: &Arc<Fake>, n: &Arc<Notify>) -> Arc<Notify> {
        let reply = Arc::new(Notify::new());
        *api.place_gate.lock().unwrap() = Some(Arc::clone(&reply));
        send(e, api, n, book_msg(dec!(0.30), dec!(600))).await;
        assert_eq!(*api.placed.lock().unwrap(), vec![dec!(0.28)], "taken by Polymarket, the reply held");
        reply
    }

    /// A BUY's reply is slow and the feed drops meanwhile: placing stops, the
    /// books go, and the bulk cancel takes what the legs hold (nothing yet, the
    /// leg is still placing). The reply lands during that cancel. With no book
    /// nothing can check the order: it must come down at once (cancelling until
    /// Polymarket confirms it), not rest as live until the feed is back.
    #[tokio::test(start_paused = true)]
    async fn an_order_that_lands_after_the_feed_dropped_is_cancelled_at_once() {
        let (e, api, n) = (env(vec![protected_leg()]), Fake::new(dec!(0.01), dec!(0.01)), Arc::new(Notify::new()));
        let reply = placed_with_the_reply_held(&e, &api, &n).await;
        let requested = stop_for_disconnect(&mut *e.state.write().await);
        assert!(requested.is_empty(), "the leg is still placing");
        reply.notify_one(); // lands during the bulk cancel
        tokio::time::sleep(Duration::from_millis(60)).await;
        cancel_after_disconnect(&*api, &e.state, &e.alerter, &requested, &HashMap::new()).await;
        assert_eq!(*api.cancelled.lock().unwrap(), vec!["0xorder".to_string()], "left resting, unwatched");
        assert_eq!(e.state.read().await.order_status.get("a"), Some(&OrderStatus::Idle), "freed once confirmed");
    }

    /// The same with the heartbeat lost: its sweep found nothing of ours yet,
    /// and placing is paused. The book is still there and the order protected,
    /// but it comes down like every other order. Polymarket being unreachable,
    /// the cancel goes unconfirmed: the leg stays cancelling (nothing is placed
    /// beside it) until a retry confirms it.
    #[tokio::test(start_paused = true)]
    async fn an_order_that_lands_after_the_heartbeat_was_lost_is_cancelled_at_once() {
        let (e, api, n) = (env(vec![protected_leg()]), Fake::new(dec!(0.01), dec!(0.01)), Arc::new(Notify::new()));
        let reply = placed_with_the_reply_held(&e, &api, &n).await;
        e.state.write().await.heartbeat_paused = true;
        api.verify.lock().unwrap().push_back(Err("Internal: error sending request".into()));
        reply.notify_one();
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert_eq!(*api.cancelled.lock().unwrap(), vec!["0xorder".to_string()], "left resting while paused");
        let held = e.state.read().await.order_status.get("a").cloned();
        assert!(matches!(&held, Some(OrderStatus::Cancelling { order_id, .. }) if order_id == "0xorder"), "{held:?}");
        assert!(placer::confirm_stuck_cancel(&*api, &e.state, &e.alerter, "a", "0xorder").await);
        assert_eq!(e.state.read().await.order_status.get("a"), Some(&OrderStatus::Idle));
    }

    /// The fake exchange, with a bulk cancel that never gets an answer.
    struct NoBulkAnswer(Arc<Fake>);

    impl OrderApi for NoBulkAnswer {
        async fn sdk_tick(&self, t: &str) -> eyre::Result<Decimal> {
            self.0.sdk_tick(t).await
        }
        async fn refresh_tick(&self, t: &str) -> eyre::Result<Decimal> {
            self.0.refresh_tick(t).await
        }
        async fn place_buy(&self, t: &str, price: Decimal, shares: Decimal) -> eyre::Result<String> {
            self.0.place_buy(t, price, shares).await
        }
        async fn cancel(&self, o: &str) -> eyre::Result<Fate> {
            self.0.cancel(o).await
        }
        async fn cancel_verified(&self, o: &str) -> eyre::Result<Fate> {
            self.0.cancel_verified(o).await
        }
        async fn order_gone(&self, o: &str) -> eyre::Result<Fate> {
            self.0.order_gone(o).await
        }
        async fn open_orders(&self, t: &str) -> eyre::Result<Vec<String>> {
            self.0.open_orders(t).await
        }
        async fn cancel_many(&self, _: &[String]) -> eyre::Result<Bulk> {
            Err(eyre::eyre!("Internal: error sending request"))
        }
    }

    /// The feed drops with the leg's order live, and the bulk cancel gets no
    /// answer on any of its three tries: the order may still rest. With the
    /// feed down there is no book to check it against, so it must be kept
    /// cancelling, for the 30 s timer to retry it until Polymarket confirms it
    /// gone, with no reconnect and no book.
    #[tokio::test(start_paused = true)]
    async fn an_order_the_disconnect_could_not_cancel_is_retried_until_confirmed() {
        let (e, fake, _) = live_with_depth(vec![protected_leg()]).await;
        let api = NoBulkAnswer(Arc::clone(&fake));
        let requested = stop_for_disconnect(&mut *e.state.write().await);
        assert_eq!(requested, vec!["o1".to_string()]);
        cancel_after_disconnect(&api, &e.state, &e.alerter, &requested, &HashMap::new()).await;
        let held = e.state.read().await.order_status.get("a").cloned();
        assert!(matches!(&held, Some(OrderStatus::Cancelling { order_id, .. }) if order_id == "o1"), "{held:?}");
        // The timer, once the retry period has passed, with the feed still down.
        if let Some(OrderStatus::Cancelling { since, .. }) = e.state.write().await.order_status.get_mut("a") {
            *since -= placer::CANCEL_RETRY_AFTER + Duration::from_secs(1);
        }
        let stuck = placer::claim_stuck_cancels(&mut *e.state.write().await);
        assert_eq!(stuck, vec![("a".to_string(), "o1".to_string())]);
        assert!(placer::confirm_stuck_cancel(&api, &e.state, &e.alerter, "a", "o1").await);
        let s = e.state.read().await;
        assert_eq!(s.order_status.get("a"), Some(&OrderStatus::Idle));
        assert!(s.feed_down && s.books.is_empty());
        assert_eq!(*fake.cancelled.lock().unwrap(), vec!["o1".to_string()]);
    }

    /// That bulk cancel with no answer is told in the words the feed alerts
    /// use: after the price feed was lost.
    #[tokio::test(start_paused = true)]
    async fn an_unanswered_disconnect_cancel_says_after_the_price_feed_was_lost() {
        let (e, fake, _) = live_with_depth(vec![protected_leg()]).await;
        let requested = stop_for_disconnect(&mut *e.state.write().await);
        cancel_after_disconnect(&NoBulkAnswer(fake), &e.state, &e.alerter, &requested, &HashMap::new()).await;
        assert!(
            alerts(&e).contains(
                "Could not cancel orders after the price feed was lost (3 attempts failed). They are kept as \
                 cancelling and retried every 30 s"
            ),
            "{}",
            alerts(&e)
        );
    }

    /// Unchanged: a disconnect whose bulk cancel is answered frees the leg
    /// whose order it confirmed gone, at once, with no retry left behind.
    #[tokio::test(start_paused = true)]
    async fn a_disconnect_cancel_that_is_answered_frees_the_leg() {
        let (e, api, _) = live_with_depth(vec![protected_leg()]).await;
        let requested = stop_for_disconnect(&mut *e.state.write().await);
        cancel_after_disconnect(&*api, &e.state, &e.alerter, &requested, &HashMap::new()).await;
        assert_eq!(*api.bulk_cancelled.lock().unwrap(), vec!["o1".to_string()]);
        let mut s = e.state.write().await;
        assert_eq!(s.order_status.get("a"), Some(&OrderStatus::Idle));
        assert!(placer::claim_stuck_cancels(&mut s).is_empty());
    }

    /// The feed drops: stop placing and run the disconnect's bulk cancel of
    /// every order the legs hold, as the feed task does.
    async fn disconnect(e: &Env, api: &impl OrderApi) {
        let (requested, owners) = {
            let mut s = e.state.write().await;
            (stop_for_disconnect(&mut s), s.order_owners())
        };
        cancel_after_disconnect(api, &e.state, &e.alerter, &requested, &owners).await;
    }

    /// The leg's order filled, and the feed drops before the 30 s order check
    /// sees it: the disconnect's bulk cancel is answered "order already
    /// matched" for it. The leg must not quote again once the feed is back:
    /// it is freed and paused (saved) with an "Order filled" alert.
    #[tokio::test(start_paused = true)]
    async fn a_disconnect_cancel_that_finds_the_order_filled_pauses_the_leg() {
        let (e, api, _) = live_with_depth(vec![protected_leg()]).await;
        api.fill("o1");
        disconnect(&e, &*api).await;
        assert_paused_for_fill(&e, "a", OrderStatus::Idle, None).await;
    }

    /// One answer for three legs: a's order filled, b's is cancelled, c's
    /// stays open (refused, or missing from the answer) on all three tries.
    /// a is paused for its fill; b is freed and c kept cancelling, as before.
    #[tokio::test(start_paused = true)]
    async fn a_mixed_disconnect_answer_pauses_only_the_filled_leg() {
        let e = env(vec![leg("a", dec!(0.01)), leg("b", dec!(0.01)), leg("c", dec!(0.01))]);
        let api = Fake::new(dec!(0.01), dec!(0.01));
        for (id, order) in [("a", "o1"), ("b", "o2"), ("c", "o3")] {
            let live = OrderStatus::Live { order_id: order.into(), price: dec!(0.2) };
            e.state.write().await.order_status.insert(id.into(), live);
        }
        api.fill("o1");
        api.bulk_open.lock().unwrap().push("o3".into());
        disconnect(&e, &*api).await;
        assert_paused_for_fill(&e, "a", OrderStatus::Idle, None).await;
        let s = e.state.read().await;
        assert_eq!((s.order_status.get("b"), s.configs[1].paused), (Some(&OrderStatus::Idle), false));
        let c = s.order_status.get("c").cloned();
        assert!(matches!(&c, Some(OrderStatus::Cancelling { order_id, .. }) if order_id == "o3"), "{c:?}");
        assert!(!s.configs[2].paused);
        drop(s);
        assert!(alerts(&e).contains("1 order(s) could not be confirmed cancelled after the price feed was lost"));
    }

    /// The first try answers that a's order filled and b's is still open;
    /// the two retries for b fail. The fill learned on the first try still
    /// pauses a; b is kept cancelling, as before.
    #[tokio::test(start_paused = true)]
    async fn a_fill_answered_before_the_disconnect_retries_fail_still_pauses_the_leg() {
        let e = env(vec![leg("a", dec!(0.01)), leg("b", dec!(0.01))]);
        let api = Fake::new(dec!(0.01), dec!(0.01));
        for (id, order) in [("a", "o1"), ("b", "o2")] {
            let live = OrderStatus::Live { order_id: order.into(), price: dec!(0.2) };
            e.state.write().await.order_status.insert(id.into(), live);
        }
        api.fill("o1");
        api.bulk_open.lock().unwrap().push("o2".into());
        for answer in [Ok(()), Err("Internal: error sending request"), Err("Internal: error sending request")] {
            api.bulk_script.lock().unwrap().push_back(answer.map_err(str::to_string));
        }
        disconnect(&e, &*api).await;
        assert_paused_for_fill(&e, "a", OrderStatus::Idle, None).await;
        let b = e.state.read().await.order_status.get("b").cloned();
        assert!(matches!(&b, Some(OrderStatus::Cancelling { order_id, .. }) if order_id == "o2"), "{b:?}");
    }

    /// The owner was told a's cancel can't be confirmed; the disconnect's
    /// cancel then finds that order filled. The owner hears "Order filled",
    /// not "Cancel confirmed" (the leg can't quote again until resumed).
    #[tokio::test(start_paused = true)]
    async fn a_stuck_cancel_the_disconnect_finds_filled_says_filled_not_confirmed() {
        let e = env(vec![leg("a", dec!(0.01))]);
        let api = Fake::new(dec!(0.01), dec!(0.01));
        {
            let mut s = e.state.write().await;
            let held = OrderStatus::Cancelling { order_id: "o1".into(), since: std::time::Instant::now() };
            s.order_status.insert("a".into(), held);
            s.cancel_failures.insert("a".into(), ("o1".into(), placer::CANCEL_ALERT_AFTER));
        }
        api.fill("o1");
        disconnect(&e, &*api).await;
        assert_paused_for_fill(&e, "a", OrderStatus::Idle, None).await;
        assert!(!alerts(&e).contains("Cancel confirmed"), "{}", alerts(&e));
    }

    /// The owner was told a's cancel can't be confirmed; the disconnect's
    /// cancel confirms it. "Cancel confirmed" says the problem cleared:
    /// Resolved, still an order event.
    #[tokio::test(start_paused = true)]
    async fn a_stuck_cancel_the_disconnect_confirms_is_told_as_resolved() {
        let e = env(vec![leg("a", dec!(0.01))]);
        let api = Fake::new(dec!(0.01), dec!(0.01));
        {
            let mut s = e.state.write().await;
            let held = OrderStatus::Cancelling { order_id: "o1".into(), since: std::time::Instant::now() };
            s.order_status.insert("a".into(), held);
            s.cancel_failures.insert("a".into(), ("o1".into(), placer::CANCEL_ALERT_AFTER));
        }
        disconnect(&e, &*api).await;
        let text = alerts(&e);
        let told: Vec<crate::types::Alert> = text
            .lines()
            .map(|line| serde_json::from_str::<crate::types::Alert>(line).unwrap())
            .filter(|a| a.message.starts_with("Cancel confirmed"))
            .collect();
        assert_eq!(told.len(), 1, "{text}");
        assert_eq!((told[0].kind, told[0].level), (AlertKind::OrderCancelled, crate::types::AlertLevel::Info));
        assert!(told[0].resolves, "{text}");
        assert_eq!(told[0].attention(), crate::types::Attention::Resolved);
    }

    /// A `book` with no bids at all: nothing is ahead of the live order at 28¢,
    /// which needs $400 ahead, so it is pulled, not held for want of a best
    /// bid. Unchanged next to it: a `book` with the bids ahead ($600) and no
    /// asks keeps it.
    #[tokio::test]
    async fn a_book_with_no_bids_pulls_an_order_that_needs_depth_ahead() {
        let (e, api, n) = live_with_depth(vec![protected_leg()]).await;
        let mut no_asks = book_msg(dec!(0.30), dec!(600));
        no_asks["asks"] = json!([]);
        send(&e, &api, &n, no_asks).await;
        assert!(api.cancelled.lock().unwrap().is_empty(), "protected, with no ask: kept");
        let mut no_bids = book_msg(dec!(0.30), dec!(600));
        no_bids["bids"] = json!([]);
        send(&e, &api, &n, no_bids).await;
        assert_eq!(*api.cancelled.lock().unwrap(), vec!["o1".to_string()], "held with nothing ahead");
        assert_eq!(e.state.read().await.order_status.get("a"), Some(&OrderStatus::Idle));
    }

    /// The fake exchange giving each order its own id, and a's BUY at 28¢
    /// out with its reply held (later orders are answered at once). Returns
    /// what lets the first reply land.
    async fn first_buy_out(legs: Vec<MarketConfig>) -> (Env, Arc<Fake>, Arc<Notify>, Arc<Notify>) {
        let (e, api, n) = (env(legs), Fake::new(dec!(0.01), dec!(0.01)), Arc::new(Notify::new()));
        *api.keeps_book.lock().unwrap() = true;
        let reply = placed_with_the_reply_held(&e, &api, &n).await;
        *api.place_gate.lock().unwrap() = None;
        (e, api, n, reply)
    }

    /// The first BUY lands after all: it is cancelled and the leg freed.
    async fn the_first_lands_and_is_cancelled(e: &Env, api: &Fake, reply: &Notify) {
        reply.notify_one();
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert_eq!(*api.cancelled.lock().unwrap(), vec!["0xorder-1".to_string()], "cancelled once it landed");
        assert_eq!(e.state.read().await.order_status.get("a"), Some(&OrderStatus::Idle));
    }

    /// a's BUY is out, its reply slow, when the feed drops. Nothing of ours
    /// is live, and the bulk cancel is answered. Once the feed is back, its
    /// snapshot must not send a second BUY before the first is answered.
    #[tokio::test(start_paused = true)]
    async fn a_reconnect_while_a_post_is_out_sends_no_second_buy() {
        let (e, api, n, reply) = first_buy_out(vec![protected_leg()]).await;
        let requested = stop_for_disconnect(&mut *e.state.write().await);
        cancel_after_disconnect(&*api, &e.state, &e.alerter, &requested, &HashMap::new()).await;
        e.state.write().await.feed_down = false; // reconnected
        send(&e, &api, &n, json!([book_msg(dec!(0.30), dec!(600))])).await;
        assert_eq!(*api.placed.lock().unwrap(), vec![dec!(0.28)], "a second BUY went out beside the first");
        the_first_lands_and_is_cancelled(&e, &api, &reply).await;
    }

    /// a's BUY is out, its reply slow, when a book update trips its
    /// auto-pause; the owner resumes it from the new price. The next book
    /// update must not send a second BUY before the first is answered.
    #[tokio::test(start_paused = true)]
    async fn an_auto_pause_and_resume_while_a_post_is_out_send_no_second_buy() {
        let mut a = protected_leg();
        (a.benchmark_bid, a.max_volatility) = (Some(dec!(0.30)), Some(dec!(0.05)));
        let (e, api, n, reply) = first_buy_out(vec![a]).await;
        send(&e, &api, &n, book_msg(dec!(0.36), dec!(600))).await;
        assert!(e.state.read().await.configs[0].paused, "auto-paused");
        send(&e, &api, &n, book_msg(dec!(0.36), dec!(600))).await; // a paused leg holds
        {
            let mut s = e.state.write().await; // Resume, from today's best bid
            (s.configs[0].paused, s.configs[0].benchmark_bid) = (false, Some(dec!(0.36)));
        }
        send(&e, &api, &n, book_msg(dec!(0.36), dec!(600))).await;
        assert_eq!(*api.placed.lock().unwrap(), vec![dec!(0.28)], "a second BUY went out beside the first");
        assert_eq!(alerts(&e).matches("leg a").count(), 1, "one alert, the auto-pause's");
        the_first_lands_and_is_cancelled(&e, &api, &reply).await;
    }
}

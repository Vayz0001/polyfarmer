//! Test-only helpers shared by the engine's tests: a fake exchange
//! ([`Fake`], an [`OrderApi`]), a leg builder, a temporary environment
//! (state, alerter and a data folder that is removed afterwards), reward
//! terms read into the zone cache ([`read_terms`]) and a log capture.

use std::collections::VecDeque;
use std::future::Future;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, Once};

use chrono::Utc;
use eyre::Result;
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use tokio::sync::RwLock;
use tracing::level_filters::LevelFilter;
use tracing::subscriber::Interest;
use tracing::Metadata;
use tracing_subscriber::layer::{Context, SubscriberExt as _};
use tracing_subscriber::{Layer, Registry};

use crate::engine::alerts::Alerter;
use crate::engine::orderbook::TokenBook;
use crate::engine::placer::{aligned, Bulk, Fate, OrderApi};
use crate::engine::user_feed::FillLookup;
use crate::engine::ws_manager::AppState;
use crate::engine::zone_data::{RewardTerms, ZoneCache, ZoneSource};
use crate::storage::save_markets;
use crate::types::{Alert, AlertKind, MarketConfig, OrderStatus};

pub(crate) const TOKEN: &str = "20006732765674855733524007935991362439352594042415161039767275461950712817548";

/// A fake exchange. `sdk` is the order library's cached tick, `real` the
/// tick Polymarket uses now. Like the real SDK it rejects a price with more
/// decimal places than its cached tick; like the exchange it rejects a
/// price that is not a whole number of real ticks.
///
/// Each `*_gate`, when set, holds one step of a call until the test notifies
/// it: `notify_one` lets one held call go on (or, if none is held yet, the
/// next one straight through), `notify_waiters` every call held right now.
pub(crate) struct Fake {
    pub(crate) sdk: Mutex<Decimal>,
    pub(crate) real: Mutex<Decimal>,
    pub(crate) refreshes: Mutex<u32>,
    pub(crate) placed: Mutex<Vec<Decimal>>,
    /// Shares of each placed order, in order.
    pub(crate) placed_shares: Mutex<Vec<Decimal>>,
    pub(crate) scripted: Mutex<VecDeque<std::result::Result<(), String>>>,
    pub(crate) refresh_fails: Mutex<bool>,
    pub(crate) cancelled: Mutex<Vec<String>>,
    /// Scripted `cancel_verified` replies: `Ok(true)` confirmed cancelled
    /// (`Fate::Gone`), `Ok(false)` still open. Without one: `Fate::Filled`
    /// for a filled order, else confirmed cancelled.
    pub(crate) verify: Mutex<VecDeque<std::result::Result<bool, String>>>,
    /// Makes `cancel_verified` hang (to exercise the timeout).
    pub(crate) verify_hangs: Mutex<bool>,
    /// When set, `cancel_verified` waits for this to be notified before it
    /// replies: a slow Polymarket, held for as long as a test needs. With
    /// `keeps_book` the order stays listed until the confirmation goes out.
    pub(crate) verify_gate: Mutex<Option<Arc<tokio::sync::Notify>>>,
    /// Off by default: every accepted order is "0xorder" and `open` changes
    /// only when a test edits it or `cancel_many` runs. When on, the fake keeps
    /// its book like the exchange: the n-th accepted order (the n-th entry of
    /// `placed`) is "0xorder-n" and is listed in `open` under its token from
    /// the moment it is accepted until a cancel of it is confirmed.
    pub(crate) keeps_book: Mutex<bool>,
    /// When set, `place_buy` waits for this before the exchange takes the
    /// order: while held, the order is neither in `placed` nor listed.
    pub(crate) accept_gate: Mutex<Option<Arc<tokio::sync::Notify>>>,
    /// When set, `place_buy` waits for this to be notified before it replies
    /// (the order has reached Polymarket; the answer is slow). An accepted
    /// order is already in `placed` and, with `keeps_book`, listed.
    pub(crate) place_gate: Mutex<Option<Arc<tokio::sync::Notify>>>,
    /// Open orders per token, as `open_orders` reports them.
    pub(crate) open: Mutex<std::collections::HashMap<String, Vec<String>>>,
    /// Makes `open_orders` fail (network).
    pub(crate) list_fails: Mutex<bool>,
    /// When set, `open_orders` reads the book when it is called and waits for
    /// this before it replies: the reply is the book as it was at the call,
    /// whatever changed while it was held.
    pub(crate) list_gate: Mutex<Option<Arc<tokio::sync::Notify>>>,
    /// Orders cancelled through `cancel_many`.
    pub(crate) bulk_cancelled: Mutex<Vec<String>>,
    /// Orders `cancel_many` leaves open (refused, or missing from
    /// Polymarket's answer): answered still open, and still listed.
    pub(crate) bulk_open: Mutex<Vec<String>>,
    /// Scripted `cancel_many` calls, one per call while any are left:
    /// `Err` fails the call (nothing cancelled), `Ok` answers as usual.
    pub(crate) bulk_script: Mutex<VecDeque<std::result::Result<(), String>>>,
    /// When set, `sdk_tick` waits for this before it replies: a slow tick read.
    pub(crate) tick_gate: Mutex<Option<Arc<tokio::sync::Notify>>>,
    /// Notified each time a tick read reaches a set `tick_gate`: it has started.
    pub(crate) tick_entered: Arc<tokio::sync::Notify>,
    /// When set, `learn_asset` waits for this before it replies: a slow read
    /// of whether the market takes token or position orders.
    pub(crate) asset_gate: Mutex<Option<Arc<tokio::sync::Notify>>>,
    /// Notified each time an asset read reaches a set `asset_gate`: it has started.
    pub(crate) asset_entered: Arc<tokio::sync::Notify>,
    /// Orders looked up through `order_gone`, in order.
    pub(crate) looked_up: Mutex<Vec<String>>,
    /// Scripted `order_gone` replies: `Ok(true)` gone (`Fate::Gone`),
    /// `Ok(false)` resting. Without one the book answers: an order is gone
    /// once no market lists it in `open`, `Fate::Filled` if it filled.
    pub(crate) lookups: Mutex<VecDeque<std::result::Result<bool, String>>>,
    /// When set, `order_gone` takes its answer when it is called and waits
    /// for this before it replies.
    pub(crate) lookup_gate: Mutex<Option<Arc<tokio::sync::Notify>>>,
    /// Orders that filled ([`Fake::fill`]). Polymarket answers a cancel of
    /// one with `not_canceled: {id: "order already matched"}`, and GET
    /// /order with status MATCHED.
    pub(crate) filled: Mutex<Vec<String>>,
    /// Orders part of which filled, the rest still resting: a lookup of its
    /// fills (`FillLookup::fills`) finds one trade, `trade of <id>`, like
    /// for a filled one.
    pub(crate) partly_filled: Mutex<Vec<String>>,
}

impl Fake {
    pub(crate) fn new(sdk: Decimal, real: Decimal) -> Arc<Self> {
        Arc::new(Self {
            sdk: Mutex::new(sdk),
            real: Mutex::new(real),
            refreshes: Mutex::new(0),
            placed: Mutex::new(Vec::new()),
            placed_shares: Mutex::new(Vec::new()),
            scripted: Mutex::new(VecDeque::new()),
            refresh_fails: Mutex::new(false),
            cancelled: Mutex::new(Vec::new()),
            verify: Mutex::new(VecDeque::new()),
            verify_hangs: Mutex::new(false),
            verify_gate: Mutex::new(None),
            keeps_book: Mutex::new(false),
            accept_gate: Mutex::new(None),
            place_gate: Mutex::new(None),
            open: Mutex::new(std::collections::HashMap::new()),
            list_fails: Mutex::new(false),
            list_gate: Mutex::new(None),
            bulk_cancelled: Mutex::new(Vec::new()),
            bulk_open: Mutex::new(Vec::new()),
            bulk_script: Mutex::new(VecDeque::new()),
            tick_gate: Mutex::new(None),
            tick_entered: Arc::new(tokio::sync::Notify::new()),
            asset_gate: Mutex::new(None),
            asset_entered: Arc::new(tokio::sync::Notify::new()),
            looked_up: Mutex::new(Vec::new()),
            lookups: Mutex::new(VecDeque::new()),
            lookup_gate: Mutex::new(None),
            filled: Mutex::new(Vec::new()),
            partly_filled: Mutex::new(Vec::new()),
        })
    }
    pub(crate) fn script(&self, r: std::result::Result<(), &str>) {
        self.scripted.lock().unwrap().push_back(r.map_err(str::to_string));
    }
    /// The exchange takes or refuses a placement. An accepted order is
    /// recorded in `placed` and, with `keeps_book`, numbered and listed.
    fn take_order(&self, token: &str, price: Decimal, shares: Decimal) -> Result<String> {
        let sdk = *self.sdk.lock().unwrap();
        let real = *self.real.lock().unwrap();
        let scripted = self.scripted.lock().unwrap().pop_front();
        if price.normalize().scale() > sdk.scale() {
            Err(eyre::eyre!(
                "Validation: invalid: Unable to build Order: Price {price} has {} decimal places. Minimum tick size {sdk} has {} decimal places.",
                price.scale(),
                sdk.scale()
            ))
        } else if !aligned(price, real) {
            Err(eyre::eyre!("order {price} is invalid: breaks minimum tick size rule: {real}"))
        } else if let Some(Err(e)) = scripted {
            Err(eyre::eyre!(e))
        } else {
            let keeps_book = *self.keeps_book.lock().unwrap();
            // One step, the locks always taken in this order: nobody sees the
            // order in `placed` before it is listed.
            let mut placed = self.placed.lock().unwrap();
            let mut placed_shares = self.placed_shares.lock().unwrap();
            let mut open = self.open.lock().unwrap();
            placed.push(price);
            placed_shares.push(shares);
            if keeps_book {
                let id = format!("0xorder-{}", placed.len());
                open.entry(token.to_string()).or_default().push(id.clone());
                Ok(id)
            } else {
                Ok("0xorder".to_string())
            }
        }
    }
    /// Takes the order off the book: no longer listed under any market. A
    /// test calls it for an order that filled or was cancelled by hand on
    /// Polymarket, with no cancel from the bot.
    pub(crate) fn take_off_book(&self, order_id: &str) {
        for ids in self.open.lock().unwrap().values_mut() {
            ids.retain(|id| id != order_id);
        }
    }
    /// The order fills on Polymarket, with no cancel from the bot: it leaves
    /// the book, and a cancel of it from then on is answered as for a
    /// matched order.
    pub(crate) fn fill(&self, order_id: &str) {
        self.take_off_book(order_id);
        self.filled.lock().unwrap().push(order_id.to_string());
    }
    /// With `keeps_book`, a cancelled order leaves the book.
    fn unlist(&self, order_id: &str) {
        if *self.keeps_book.lock().unwrap() {
            self.take_off_book(order_id);
        }
    }
    fn has_filled(&self, order_id: &str) -> bool {
        self.filled.lock().unwrap().iter().any(|id| id == order_id)
    }
    /// A scripted answer as a `Fate`: `true` gone, `false` still open.
    fn scripted(answer: std::result::Result<bool, String>) -> Result<Fate> {
        match answer {
            Ok(true) => Ok(Fate::Gone),
            Ok(false) => Ok(Fate::Open),
            Err(e) => Err(eyre::eyre!(e)),
        }
    }
}

impl OrderApi for Fake {
    fn sdk_tick(&self, _t: &str) -> impl Future<Output = Result<Decimal>> + Send {
        let v = *self.sdk.lock().unwrap();
        let gate = self.tick_gate.lock().unwrap().clone();
        let entered = Arc::clone(&self.tick_entered);
        async move {
            if let Some(gate) = gate {
                entered.notify_one();
                gate.notified().await;
            }
            Ok(v)
        }
    }
    /// Takes every order alike, as the trait's default: nothing to learn,
    /// only the gate.
    fn learn_asset(&self, _t: &str) -> impl Future<Output = Result<()>> + Send {
        let gate = self.asset_gate.lock().unwrap().clone();
        let entered = Arc::clone(&self.asset_entered);
        async move {
            if let Some(gate) = gate {
                entered.notify_one();
                gate.notified().await;
            }
            Ok(())
        }
    }
    fn refresh_tick(&self, _t: &str) -> impl Future<Output = Result<Decimal>> + Send {
        let fails = *self.refresh_fails.lock().unwrap();
        let real = *self.real.lock().unwrap();
        if fails {
            return futures_util::future::Either::Left(async { Err(eyre::eyre!("connection reset")) });
        }
        *self.sdk.lock().unwrap() = real;
        *self.refreshes.lock().unwrap() += 1;
        futures_util::future::Either::Right(async move { Ok(real) })
    }
    async fn place_buy(&self, t: &str, price: Decimal, shares: Decimal) -> Result<String> {
        let accept = self.accept_gate.lock().unwrap().clone();
        if let Some(gate) = accept {
            gate.notified().await;
        }
        let out = self.take_order(t, price, shares);
        let gate = self.place_gate.lock().unwrap().clone();
        if let Some(gate) = gate {
            gate.notified().await;
        }
        out
    }
    async fn cancel(&self, o: &str) -> Result<Fate> {
        self.cancelled.lock().unwrap().push(o.to_string());
        if self.has_filled(o) {
            return Ok(Fate::Filled);
        }
        self.unlist(o);
        Ok(Fate::Gone)
    }
    async fn cancel_verified(&self, o: &str) -> Result<Fate> {
        self.cancelled.lock().unwrap().push(o.to_string());
        if *self.verify_hangs.lock().unwrap() {
            std::future::pending::<()>().await;
        }
        let gate = self.verify_gate.lock().unwrap().clone();
        if let Some(gate) = gate {
            gate.notified().await;
        }
        let reply = self.verify.lock().unwrap().pop_front();
        match reply {
            Some(answer) => {
                let fate = Self::scripted(answer)?;
                if fate == Fate::Gone {
                    self.unlist(o);
                }
                Ok(fate)
            }
            None if self.has_filled(o) => Ok(Fate::Filled), // "order already matched"
            None => {
                self.unlist(o);
                Ok(Fate::Gone)
            }
        }
    }
    fn order_gone(&self, o: &str) -> impl Future<Output = Result<Fate>> + Send {
        self.looked_up.lock().unwrap().push(o.to_string());
        let scripted = self.lookups.lock().unwrap().pop_front();
        let listed = self.open.lock().unwrap().values().any(|ids| ids.iter().any(|id| id == o));
        let answer = match scripted {
            Some(scripted) => Self::scripted(scripted),
            None if listed => Ok(Fate::Open),
            None if self.has_filled(o) => Ok(Fate::Filled), // MATCHED
            None => Ok(Fate::Gone),
        };
        let gate = self.lookup_gate.lock().unwrap().clone();
        async move {
            if let Some(gate) = gate {
                gate.notified().await;
            }
            answer
        }
    }
    fn open_orders(&self, token_id: &str) -> impl Future<Output = Result<Vec<String>>> + Send {
        // Read when called, not when first polled: a held reply is the book
        // as it was at the call.
        let listing = if *self.list_fails.lock().unwrap() {
            Err(eyre::eyre!("Internal: error sending request"))
        } else {
            Ok(self.open.lock().unwrap().get(token_id).cloned().unwrap_or_default())
        };
        let gate = self.list_gate.lock().unwrap().clone();
        async move {
            if let Some(gate) = gate {
                gate.notified().await;
            }
            listing
        }
    }
    async fn cancel_many(&self, order_ids: &[String]) -> Result<Bulk> {
        if let Some(Err(e)) = self.bulk_script.lock().unwrap().pop_front() {
            return Err(eyre::eyre!(e));
        }
        let refused = self.bulk_open.lock().unwrap().clone();
        let still: Vec<String> = order_ids.iter().filter(|id| refused.contains(id)).cloned().collect();
        // "order already matched"
        let filled = order_ids.iter().filter(|id| !still.contains(id) && self.has_filled(id)).cloned().collect();
        let mut open = self.open.lock().unwrap();
        for ids in open.values_mut() {
            ids.retain(|id| !order_ids.contains(id) || still.contains(id));
        }
        self.bulk_cancelled.lock().unwrap().extend(order_ids.iter().cloned());
        Ok(Bulk { open: still, filled })
    }
}

/// Records the lookup in `looked_up`.
impl FillLookup for Fake {
    async fn fills(&self, o: &str) -> Result<Option<Vec<String>>> {
        self.looked_up.lock().unwrap().push(o.to_string());
        let matched = self.has_filled(o) || self.partly_filled.lock().unwrap().iter().any(|id| id == o);
        Ok(matched.then(|| vec![format!("trade of {o}")]))
    }
}

pub(crate) fn leg(id: &str, tick: Decimal) -> MarketConfig {
    MarketConfig {
        id: id.to_string(),
        url: "https://polymarket.com/event/x".to_string(),
        label: format!("leg {id}"),
        condition_id: "0xabc".to_string(),
        token_id: TOKEN.to_string(),
        token_label: "Yes".to_string(),
        tick_size: tick,
        distance: dec!(0.023),
        min_depth_between: dec!(500),
        order_size: dec!(150),
        expires_at: Utc::now() + chrono::Duration::days(1),
        paused: false,
        benchmark_bid: None,
        max_volatility: None,
        expiry_told: None,
    }
}

/// A book with $1,000 of other people's bids at its 50¢ best bid, and no
/// asks: enough depth ahead of any price below 50¢ for a [`leg`] ($500
/// needed), so a placement's last check before sending lets it go.
pub(crate) fn protected_book() -> TokenBook {
    let mut book = TokenBook { best_bid: Some(dec!(0.50)), ..TokenBook::default() };
    book.bids.insert(dec!(0.50), dec!(2000));
    book
}

pub(crate) struct Env {
    pub(crate) state: Arc<RwLock<AppState>>,
    pub(crate) alerter: Arc<Alerter>,
    pub(crate) dir: PathBuf,
}
impl Drop for Env {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

pub(crate) fn env(legs: Vec<MarketConfig>) -> Env {
    let dir = std::env::temp_dir().join(format!("pf-placer-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let markets = dir.join("markets.json");
    save_markets(&markets, &legs).unwrap();
    let mut s = AppState::new(markets);
    s.configs = legs;
    let (tx, _rx) = tokio::sync::broadcast::channel(64);
    Env { state: Arc::new(RwLock::new(s)), alerter: Arc::new(Alerter::new(&dir.join("alerts.json"), tx)), dir }
}
pub(crate) fn alerts(e: &Env) -> String {
    std::fs::read_to_string(e.dir.join("alerts.json")).unwrap_or_default()
}

/// The kind and market of the one alert written whose message starts with
/// `title`. Fails the test unless exactly one does.
pub(crate) fn kind_of(e: &Env, title: &str) -> (AlertKind, Option<String>) {
    let text = alerts(e);
    let found: Vec<Alert> = text
        .lines()
        .map(|line| serde_json::from_str::<Alert>(line).unwrap())
        .filter(|a| a.message.starts_with(title))
        .collect();
    assert_eq!(found.len(), 1, "one alert titled {title:?} in {text}");
    (found[0].kind, found[0].market.clone())
}

/// The whole message of the one alert written whose message starts with
/// `title`. Fails the test unless exactly one does.
pub(crate) fn message_of(e: &Env, title: &str) -> String {
    let text = alerts(e);
    let found: Vec<Alert> = text
        .lines()
        .map(|line| serde_json::from_str::<Alert>(line).unwrap())
        .filter(|a| a.message.starts_with(title))
        .collect();
    assert_eq!(found.len(), 1, "one alert titled {title:?} in {text}");
    found[0].message.clone()
}

/// An alerter that writes `e`'s alerts.json and also sends market 0xabc's
/// fills to Discord, with links to https://bot.example.com. Nothing leaves
/// the test: each request body it would post comes out of the receiver.
pub(crate) fn discord_alerter(e: &Env) -> (Alerter, tokio::sync::mpsc::UnboundedReceiver<String>) {
    use crate::notify::{fake_transport, DashboardUrl, MarketToggles, Notifications, NotifySettings};
    let mut settings = NotifySettings {
        webhook: Some("https://discord.com/api/webhooks/1/fake".parse().unwrap()),
        dashboard_url: Some(DashboardUrl::parse("https://bot.example.com").unwrap()),
        ..NotifySettings::default()
    };
    settings.set_market("0xabc", MarketToggles { fills: true, ..MarketToggles::default() });
    settings.save(&e.dir).unwrap();
    let (transport, posted) = fake_transport();
    let (tx, _rx) = tokio::sync::broadcast::channel(64);
    let alerter = Alerter::new(&e.dir.join("alerts.json"), tx)
        .with_notifications(Notifications::load(e.dir.clone(), Some(transport)));
    (alerter, posted)
}

/// The first embed of the next request body [`discord_alerter`] posts.
pub(crate) async fn next_embed(posted: &mut tokio::sync::mpsc::UnboundedReceiver<String>) -> serde_json::Value {
    let body = tokio::time::timeout(std::time::Duration::from_secs(60), posted.recv()).await.unwrap().unwrap();
    serde_json::from_str::<serde_json::Value>(&body).unwrap()["embeds"][0].clone()
}

/// Polymarket answering every market's reward terms with the same ones.
struct Program(RewardTerms);

impl ZoneSource for Program {
    async fn reward_terms(&self, _condition_id: &str) -> Result<RewardTerms> {
        Ok(self.0)
    }
}

/// The cache has just read market `cid`'s reward terms: `terms`. Whether the
/// market's reward-zone fallback is on is up to `AppState::zone_fallback`.
pub(crate) async fn read_terms(s: &AppState, cid: &str, terms: RewardTerms) {
    read_terms_of(&s.zone_cache, &[cid], terms).await;
}

/// [`read_terms`] for several markets at once (a refresh forgets every
/// market it leaves out), straight into the cache: no state lock needs to
/// be held while it runs.
pub(crate) async fn read_terms_of(cache: &ZoneCache, cids: &[&str], terms: RewardTerms) {
    cache.refresh(&Program(terms), cids).await;
}

struct SilentFallback;

impl Layer<Registry> for SilentFallback {
    fn register_callsite(&self, _: &'static Metadata<'static>) -> Interest {
        // An unscoped thread must not cache `never` for a scoped subscriber.
        Interest::sometimes()
    }

    fn enabled(&self, _: &Metadata<'_>, _: Context<'_, Registry>) -> bool {
        false
    }

    fn max_level_hint(&self) -> Option<LevelFilter> {
        Some(LevelFilter::OFF)
    }
}

/// Collects what a logger writes.
#[derive(Clone, Default)]
pub(crate) struct Captured(pub(crate) Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Captured {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Captured {
    /// A logger writing here, until the guard is dropped (this thread only).
    pub(crate) fn install(&self) -> tracing::subscriber::DefaultGuard {
        static FALLBACK: Once = Once::new();
        FALLBACK.call_once(|| {
            // An existing global logger is registered for good too, which is all the fallback is for.
            let _ = tracing::subscriber::set_global_default(tracing_subscriber::registry().with(SilentFallback));
        });

        let writer = self.clone();
        tracing::subscriber::set_default(
            tracing_subscriber::fmt().with_ansi(false).with_writer(move || writer.clone()).finish(),
        )
    }
    pub(crate) fn text(&self) -> String {
        String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
    }
}

/// Leg `id` was stopped for a fill of its order: it holds `status` (Idle once
/// freed, or a newer order it still tracks), is paused in memory and in the
/// saved markets.json, and one "Order filled" alert went out, with the
/// order's price in cents (`price`) when it is known.
pub(crate) async fn assert_paused_for_fill(e: &Env, id: &str, status: OrderStatus, price: Option<&str>) {
    let s = e.state.read().await;
    let leg = s.configs.iter().find(|c| c.id == id).map(|c| (c.label.clone(), c.paused));
    let (label, paused) = leg.unwrap();
    assert_eq!((s.order_status.get(id), paused), (Some(&status), true), "status, and paused");
    drop(s);
    let saved: Vec<MarketConfig> =
        serde_json::from_str(&std::fs::read_to_string(e.dir.join("markets.json")).unwrap()).unwrap();
    assert!(saved.iter().any(|c| c.id == id && c.paused), "the pause is saved");
    let at = price.map(|p| format!(" @ {p}¢")).unwrap_or_default();
    let said = format!("Order filled · {label}: BUY{at} filled. The leg is paused: resume it when ready.");
    assert_eq!(alerts(e).matches(&said).count(), 1, "{said:?} once in {}", alerts(e));
}

mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use rust_decimal_macros::dec;
    use tokio::sync::Notify;

    use super::{Captured, Fake, TOKEN};
    use crate::engine::placer::{Fate, OrderApi};

    #[test]
    fn captures_a_callsite_first_used_on_another_thread() {
        fn say(message: &str) {
            tracing::info!("{message}");
            tracing::debug!("debug should be filtered");
        }

        let log = Captured::default();
        {
            let _logger = log.install();
            std::thread::spawn(|| say("outside capture")).join().unwrap();
            say("inside capture");
        }
        say("after capture");

        let logged = log.text();
        assert_eq!(logged.lines().count(), 1, "{logged}");
        assert!(logged.contains("inside capture"), "{logged}");
    }

    fn ids(v: &[&str]) -> Vec<String> {
        v.iter().map(|&s| s.to_string()).collect()
    }

    /// A fake that keeps its book like the exchange.
    fn book() -> Arc<Fake> {
        let api = Fake::new(dec!(0.01), dec!(0.01));
        *api.keeps_book.lock().unwrap() = true;
        api
    }

    /// Lets spawned calls run up to their gate (time is paused: no real wait).
    async fn settle() {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    #[tokio::test]
    async fn by_default_every_order_is_0xorder_and_cancels_leave_the_listing_alone() {
        let api = Fake::new(dec!(0.01), dec!(0.01));
        assert_eq!(api.place_buy(TOKEN, dec!(0.2), dec!(750)).await.unwrap(), "0xorder");
        assert_eq!(api.place_buy(TOKEN, dec!(0.21), dec!(750)).await.unwrap(), "0xorder");
        assert!(api.open_orders(TOKEN).await.unwrap().is_empty(), "nothing listed by itself");
        api.open.lock().unwrap().insert(TOKEN.into(), ids(&["0xorder"]));
        assert_eq!(api.cancel_verified("0xorder").await.unwrap(), Fate::Gone);
        assert_eq!(api.cancel("0xorder").await.unwrap(), Fate::Gone);
        assert_eq!(api.open_orders(TOKEN).await.unwrap(), ids(&["0xorder"]), "only a test edits the listing");
    }

    #[tokio::test]
    async fn keeping_the_book_numbers_each_accepted_order_and_lists_it_until_a_confirmed_cancel() {
        let api = book();
        api.script(Ok(()));
        api.script(Err("invalid order size"));
        assert_eq!(api.place_buy(TOKEN, dec!(0.2), dec!(750)).await.unwrap(), "0xorder-1");
        assert!(api.place_buy(TOKEN, dec!(0.2), dec!(750)).await.is_err(), "a rejection gets no id");
        assert_eq!(api.place_buy("other", dec!(0.3), dec!(500)).await.unwrap(), "0xorder-2");
        assert_eq!(api.place_buy(TOKEN, dec!(0.21), dec!(750)).await.unwrap(), "0xorder-3");
        assert_eq!(api.open_orders(TOKEN).await.unwrap(), ids(&["0xorder-1", "0xorder-3"]));
        assert_eq!(api.open_orders("other").await.unwrap(), ids(&["0xorder-2"]));

        api.verify.lock().unwrap().push_back(Ok(false));
        api.verify.lock().unwrap().push_back(Err("timeout".into()));
        assert_eq!(api.cancel_verified("0xorder-1").await.unwrap(), Fate::Open);
        assert!(api.cancel_verified("0xorder-1").await.is_err());
        assert_eq!(api.open_orders(TOKEN).await.unwrap(), ids(&["0xorder-1", "0xorder-3"]), "unconfirmed: listed");
        assert_eq!(api.cancel_verified("0xorder-1").await.unwrap(), Fate::Gone);
        assert_eq!(api.cancel("0xorder-3").await.unwrap(), Fate::Gone);
        assert!(api.open_orders(TOKEN).await.unwrap().is_empty());
        assert_eq!(api.open_orders("other").await.unwrap(), ids(&["0xorder-2"]));
    }

    /// `accept_gate` holds a placement before the exchange takes it,
    /// `place_gate` holds the reply after: two separate steps.
    #[tokio::test(start_paused = true)]
    async fn a_placement_can_be_held_before_and_after_the_exchange_takes_it() {
        let api = book();
        let (accept, reply) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
        *api.accept_gate.lock().unwrap() = Some(Arc::clone(&accept));
        *api.place_gate.lock().unwrap() = Some(Arc::clone(&reply));
        let call = tokio::spawn({
            let api = Arc::clone(&api);
            async move { api.place_buy(TOKEN, dec!(0.2), dec!(750)).await }
        });
        settle().await;
        assert!(!call.is_finished());
        assert!(api.placed.lock().unwrap().is_empty());
        assert!(api.open_orders(TOKEN).await.unwrap().is_empty(), "not on the book yet");

        accept.notify_one();
        settle().await;
        assert!(!call.is_finished(), "taken, the reply still held");
        assert_eq!(*api.placed.lock().unwrap(), vec![dec!(0.2)]);
        assert_eq!(api.open_orders(TOKEN).await.unwrap(), ids(&["0xorder-1"]), "on the book already");

        reply.notify_one();
        assert_eq!(call.await.unwrap().unwrap(), "0xorder-1");
    }

    #[tokio::test(start_paused = true)]
    async fn a_held_listing_replies_with_the_book_as_it_was_when_asked() {
        let api = book();
        let list = Arc::new(Notify::new());
        assert_eq!(api.place_buy(TOKEN, dec!(0.2), dec!(750)).await.unwrap(), "0xorder-1");
        *api.list_gate.lock().unwrap() = Some(Arc::clone(&list));
        let listing = tokio::spawn({
            let api = Arc::clone(&api);
            async move { api.open_orders(TOKEN).await }
        });
        settle().await;
        assert!(!listing.is_finished());
        assert_eq!(api.place_buy(TOKEN, dec!(0.21), dec!(750)).await.unwrap(), "0xorder-2", "lands meanwhile");

        list.notify_one();
        assert_eq!(listing.await.unwrap().unwrap(), ids(&["0xorder-1"]), "the book at the call");
        *api.list_gate.lock().unwrap() = None;
        assert_eq!(api.open_orders(TOKEN).await.unwrap(), ids(&["0xorder-1", "0xorder-2"]));
    }

    /// The listing (or its failure) is taken when `open_orders` is called,
    /// even if its future is first polled later.
    #[tokio::test]
    async fn a_held_listing_is_taken_at_the_call_not_at_the_first_poll() {
        let api = book();
        let list = Arc::new(Notify::new());
        *api.list_gate.lock().unwrap() = Some(Arc::clone(&list));
        assert_eq!(api.place_buy(TOKEN, dec!(0.2), dec!(750)).await.unwrap(), "0xorder-1");
        let listing = api.open_orders(TOKEN);
        assert_eq!(api.place_buy(TOKEN, dec!(0.21), dec!(750)).await.unwrap(), "0xorder-2");
        list.notify_one();
        assert_eq!(listing.await.unwrap(), ids(&["0xorder-1"]), "the book at the call");

        *api.list_fails.lock().unwrap() = true;
        let failing = api.open_orders(TOKEN);
        *api.list_fails.lock().unwrap() = false;
        list.notify_one();
        assert!(failing.await.is_err(), "failed when asked");
    }

    #[tokio::test(start_paused = true)]
    async fn a_held_cancel_confirmation_keeps_the_order_listed_until_it_goes_out() {
        let api = book();
        let confirm = Arc::new(Notify::new());
        *api.verify_gate.lock().unwrap() = Some(Arc::clone(&confirm));
        assert_eq!(api.place_buy(TOKEN, dec!(0.2), dec!(750)).await.unwrap(), "0xorder-1");
        let cancel = tokio::spawn({
            let api = Arc::clone(&api);
            async move { api.cancel_verified("0xorder-1").await }
        });
        settle().await;
        assert!(!cancel.is_finished());
        assert_eq!(*api.cancelled.lock().unwrap(), ids(&["0xorder-1"]), "sent");
        assert_eq!(api.open_orders(TOKEN).await.unwrap(), ids(&["0xorder-1"]));

        confirm.notify_one();
        assert_eq!(cancel.await.unwrap().unwrap(), Fate::Gone);
        assert!(api.open_orders(TOKEN).await.unwrap().is_empty());
    }
}

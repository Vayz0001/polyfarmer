//! Shared web state: credential store, live engine state, caches for slow
//! upstream reads, the live order-book hub, a tiny login rate-limiter and the
//! bell's shared seen marker.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Weak};
use std::time::Duration;

use alloy::primitives::B256;
use chrono::{DateTime, NaiveDate, Utc};
use polymarket_client_sdk_v2::clob::types::response::UserRewardsEarningResponse;
use rust_decimal::Decimal;
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::{broadcast, mpsc, watch, Notify, RwLock};

use crate::cache::{Capped, TtlCache};
use crate::creds::CredentialStore;
use crate::engine::alerts::Alerter;
use crate::engine::executor::Executor;
use crate::engine::ws_manager::AppState;
use crate::notify::Notifications;
use crate::rewards::lp_rank::{self, LpRank};
use crate::rewards::portfolio::{Activity, Position};
use crate::storage::{load_bell_seen, read_recent_alerts_with_rotated, save_bell_seen};
use crate::sync_ext::{LockExt, RwLockExt};
use crate::types::{Alert, WsCommand};

use super::activity::{needs_owner, WINDOW_LIMIT};
use super::book_hub::BookHub;
use super::limiter::AttemptLimiter;
use super::session_store::BoundedSessionStore;
use super::watchlist::Watchlist;

/// Freshness budgets for dashboard-only reads. None of these drive trading.
const SCORING_TTL: Duration = Duration::from_secs(15);
const BALANCE_TTL: Duration = Duration::from_secs(15);
const PORTFOLIO_TTL: Duration = Duration::from_secs(15);
/// The today sampler's period (`today_sampler::SAMPLE_EVERY`): a page that
/// fetches for itself (no sampler value yet) asks no more often than it.
const REWARDS_TTL: Duration = Duration::from_secs(60);
const PAYOUTS_TTL: Duration = Duration::from_secs(300);
/// A market's minimum order size is set when it is listed and rarely changes;
/// ten minutes keeps repeat edits off the network while a change still shows
/// up soon. A stale minimum can let through an order that Polymarket then
/// rejects, or refuse a valid edit until it expires.
const MIN_ORDER_TTL: Duration = Duration::from_secs(600);

#[derive(Clone)]
pub struct WebState {
    pub store: Arc<CredentialStore>,
    /// Live engine state — shared with the trading engine. Populated by the
    /// engine when running; readable by the dashboard at all times.
    pub engine: Arc<RwLock<AppState>>,
    /// Read and bumped under the engine lock with the switch state.
    pub(super) zone_revision: Arc<AtomicU64>,
    /// Throttles failed logins / setup-code guesses per source (see `limiter`).
    pub limiter: Arc<AttemptLimiter>,
    /// Bounded, self-cleaning session store (see `session_store`).
    pub sessions: BoundedSessionStore,
    /// Optional custom Polygon RPC for on-chain wallet detection (see
    /// `wallet_detect`). `None` means use the public fallback list.
    pub polygon_rpc_url: Option<String>,
    /// Pinged by `set_wallet` so the boot task can start the engine the moment
    /// a wallet is first configured — no restart. Carries no data (the boot
    /// task re-reads the encrypted file itself), so no secret crosses it.
    pub wallet_ready: Arc<Notify>,
    /// Reaches the running engine's authenticated SDK client + WS command
    /// channel from request handlers (market add/remove/pause, reward reads).
    /// `None` until `EnginePhase::Running`.
    pub engine_handle: EngineHandle,
    /// Live alert fan-out: the engine's `Alerter` publishes every alert here;
    /// the `/events` SSE endpoint subscribes to push them to the UI.
    pub alert_tx: broadcast::Sender<Alert>,
    /// Pinged (by `events::spawn_state_watcher`) whenever engine state the UI
    /// shows changes — markets, order statuses, phase, connection health.
    pub state_tx: broadcast::Sender<()>,
    /// Path to `alerts.json` — read for the Activity feed's history on load.
    pub alerts_file: PathBuf,
    /// Poke the engine's quote loop to re-evaluate immediately instead of
    /// waiting for the next price event / 30s timer (e.g. right after a resume).
    pub quote_nudge: Arc<Notify>,
    /// The Polymarket wallet (proxy / deposit wallet) address — public, used
    /// for read-only Data API lookups (positions, value, fills). Set by the
    /// boot task once a wallet is configured.
    pub proxy_wallet: Arc<std::sync::RwLock<Option<String>>>,
    /// Caches for slow reads, so pages and the status strip never block on them.
    pub caches: Arc<Caches>,
    /// Live order books for the market view (its own WS connection — never the
    /// engine's, whose disconnect handling cancels live orders).
    pub book_hub: BookHub,
    /// Mark the session cookie `Secure` (see `Config::secure_cookies`).
    pub secure_cookies: bool,
    /// Discord notification settings (`notify.json` in the data directory),
    /// shared with the engine's alerter. Without [`Self::with_notifications`]
    /// nothing can be sent: the settings still load and save.
    pub notify: Notifications,
    /// The bell's shared seen marker (`bell.json` in the data directory).
    pub bell: Arc<Bell>,
    /// The markets starred on Find Markets (`watchlist.json`). Without
    /// [`Self::with_watchlist`] it is the one in the data directory, where
    /// markets.json is unless MARKETS_FILE moves it.
    pub watchlist: Arc<Watchlist>,
}

pub struct Caches {
    /// `are_orders_scoring` verdicts of the live orders by order id, each
    /// with when it was last answered, under one key; plus the markers that
    /// schedule their lookups (`dashboard::scoring_verdicts`).
    pub scoring: Arc<TtlCache<super::dashboard::Verdicts>>,
    /// pUSD collateral balance, keyed by wallet address (`shell::balance_read_for`).
    pub balance: Arc<TtlCache<Decimal>>,
    pub positions: Arc<TtlCache<Vec<Position>>>,
    pub value: Arc<TtlCache<Decimal>>,
    pub activity: Arc<TtlCache<Vec<Activity>>>,
    /// Today's per-market reward entries (earning % and $ so far), keyed by
    /// UTC date. One heavy call shared by Overview, Rewards and the market
    /// view, made once a minute by the today sampler (see [`RewardFeed`]).
    pub reward_markets: Arc<TtlCache<Arc<Vec<UserRewardsEarningResponse>>>>,
    /// Whether the today sampler runs: while it does, pages only read
    /// today's `reward_markets`, never fetch it.
    pub reward_feed: RewardFeed,
    /// The markets in the sampler's latest `reward_markets` value that
    /// Polymarket no longer lists (see `today_rows`).
    pub reward_unlisted: UnlistedMarkets,
    /// Full reward payout history (one payout a day — slow-moving).
    pub reward_payouts: Arc<TtlCache<Vec<Activity>>>,
    /// Your PolyRewards leaderboard rank, keyed by wallet address.
    pub lp_rank: Arc<TtlCache<LpRank>>,
    /// Polymarket's minimum order size in shares, keyed by token id. Filled
    /// by Start's REST book read and by Edit on a miss.
    pub min_order_size: Arc<TtlCache<Decimal>>,
    /// The biggest holders of every farm's outcomes, under one key, asked for
    /// only while the Farms table is drawn (`whales::known_holders`).
    pub holders: Arc<TtlCache<super::whales::Known>>,
}

impl Default for Caches {
    fn default() -> Self {
        Self {
            scoring: Arc::new(TtlCache::new(SCORING_TTL)),
            balance: Arc::new(TtlCache::new(BALANCE_TTL)),
            positions: Arc::new(TtlCache::new(PORTFOLIO_TTL)),
            value: Arc::new(TtlCache::new(PORTFOLIO_TTL)),
            activity: Arc::new(TtlCache::new(PORTFOLIO_TTL)),
            reward_markets: Arc::new(TtlCache::new(REWARDS_TTL)),
            reward_feed: RewardFeed::default(),
            reward_unlisted: UnlistedMarkets::default(),
            reward_payouts: Arc::new(TtlCache::new(PAYOUTS_TTL)),
            // An hour after a success, five minutes after a failure (see `LpRank::ttl`).
            lp_rank: Arc::new(TtlCache::new(lp_rank::REFRESH_EVERY).with_ttl_for(LpRank::ttl)),
            min_order_size: Arc::new(TtlCache::new(MIN_ORDER_TTL)),
            // Each farm carries the time of its own answer: the entry's age is never read.
            holders: Arc::new(TtlCache::new(super::whales::FRESH_FOR)),
        }
    }
}

/// Whether the today sampler (`today_sampler`) runs, for which UTC day, and
/// whether its reads are failing. While it runs and the engine does, the key
/// of its day (and of any later one, as midnight passes before its midnight
/// read) in `Caches::reward_markets` is fetched by the sampler alone, once a
/// minute, and pages only read it ([`Caches::fed_entries`]), however many
/// are open.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum FeedState {
    /// No sampler: pages fetch today's entries for themselves.
    #[default]
    Off,
    Running {
        /// The UTC day it samples, by its clock.
        day: NaiveDate,
        /// Its last read failed.
        failing: bool,
    },
}

#[derive(Debug, Default)]
pub struct RewardFeed(std::sync::Mutex<FeedState>);

impl RewardFeed {
    pub fn state(&self) -> FeedState {
        *self.0.lock_or_recover()
    }

    pub(super) fn set(&self, state: FeedState) {
        *self.0.lock_or_recover() = state;
    }
}

/// The markets the today sampler added back to the entries it last cached:
/// they paid today but Polymarket no longer lists them (see `today_rows`).
/// Set with each value it caches, and emptied when it stops, as pages then
/// fetch the list as Polymarket gives it.
#[derive(Debug, Default)]
pub struct UnlistedMarkets(std::sync::Mutex<Arc<BTreeSet<B256>>>);

impl UnlistedMarkets {
    pub(super) fn get(&self) -> Arc<BTreeSet<B256>> {
        Arc::clone(&self.0.lock_or_recover())
    }

    pub(super) fn set(&self, markets: Arc<BTreeSet<B256>>) {
        *self.0.lock_or_recover() = markets;
    }
}

impl Caches {
    /// What a page may show of the reward entries under `key` (a UTC date)
    /// when the engine runs: `None` unless the sampler runs and `key` is its
    /// day or later, and then the page fetches for itself. Otherwise, from
    /// one look at the cache: the value, if young enough to show; else
    /// "unavailable" when it is too old or the sampler's reads are failing,
    /// and "pending" before its first value of the day.
    pub(super) fn fed_entries(&self, key: &str) -> Option<Capped<Arc<Vec<UserRewardsEarningResponse>>>> {
        let FeedState::Running { day, failing } = self.reward_feed.state() else { return None };
        if !key.parse::<NaiveDate>().is_ok_and(|key_day| key_day >= day) {
            return None;
        }
        Some(match self.reward_markets.peek_showable(key) {
            Some((entries, true)) => Capped::Value(entries),
            Some((_, false)) => Capped::Unavailable,
            None if failing => Capped::Unavailable,
            None => Capped::Pending,
        })
    }
}

/// The bell's marker file, in the data directory beside alerts.json.
const BELL_FILE: &str = "bell.json";
/// With no marker yet (a fresh install, or bell.json unreadable), the bell
/// counts only this far back, so it doesn't open on hundreds of old alerts.
const NEVER_SEEN_WINDOW: chrono::TimeDelta = chrono::TimeDelta::hours(24);

/// What the bell shows, as one absolute value: every device displays the
/// latest one it was sent (`/events` → `bell`) and adds nothing up itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BellView {
    /// Up to when the owner has seen the alerts; `None` if never.
    pub seen: Option<DateTime<Utc>>,
    /// Kept alerts that need the owner newer than `seen` (or, never seen,
    /// newer than [`NEVER_SEEN_WINDOW`] ago).
    pub count: usize,
}

struct BellState {
    seen: Option<DateTime<Utc>>,
    /// The newest [`WINDOW_LIMIT`] alerts that need the owner, newest first,
    /// however many routine ones came after them.
    needs: Vec<Alert>,
}

impl BellState {
    fn view(&self, now: DateTime<Utc>) -> BellView {
        // Whole milliseconds, as the browser reads times: two alerts in one
        // millisecond are seen together everywhere.
        let cutoff = self.seen.unwrap_or(now - NEVER_SEEN_WINDOW).timestamp_millis();
        let count = self.needs.iter().filter(|a| a.ts.timestamp_millis() > cutoff).count();
        BellView { seen: self.seen, count }
    }

    /// Add `alerts` (any order) to the kept ones: one copy of each, the
    /// newest [`WINDOW_LIMIT`].
    fn merge(&mut self, alerts: impl IntoIterator<Item = Alert>) {
        for alert in alerts {
            if !self.needs.iter().any(|a| a.ts == alert.ts && a.message == alert.message) {
                self.needs.push(alert);
            }
        }
        self.needs.sort_by_key(|a| std::cmp::Reverse(a.ts));
        self.needs.truncate(WINDOW_LIMIT);
    }
}

/// The bell, owned by the server: the "seen" marker shared by every device
/// (bell.json) and the alerts that need the owner (action and heads_up),
/// seeded from the alert log and kept current by a task that follows the
/// live alerts. Opening the bell on the Mac clears it on the phone too.
pub struct Bell {
    path: PathBuf,
    alerts_file: PathBuf,
    /// Never held across an await.
    state: std::sync::Mutex<BellState>,
    /// Marks from two devices at once save one after the other, so the newer
    /// always wins and disk and memory agree.
    saving: tokio::sync::Mutex<()>,
    published: watch::Sender<BellView>,
}

impl Bell {
    /// Read the marker at `path` and the alerts that need the owner from
    /// `alerts_file`, then follow `alerts` (on the current Tokio runtime; a
    /// bell made outside one only shows what it read). A missing marker
    /// means never seen; so does one that can't be read (logged), and the
    /// next mark replaces it. One in the future (a clock correction, a
    /// restored backup) is read as now and saved so, else the next restart
    /// would read it as a later now and skip the alerts in between.
    pub fn load(path: PathBuf, alerts_file: PathBuf, alerts: &broadcast::Sender<Alert>) -> Arc<Self> {
        let now = Utc::now();
        let mut seen = load_bell_seen(&path).unwrap_or_else(|e| {
            tracing::warn!("{} can't be read ({e:#}): the bell counts the last day's alerts", path.display());
            None
        });
        if seen.is_some_and(|s| s > now) {
            seen = Some(now);
            if let Err(e) = save_bell_seen(&path, now) {
                tracing::warn!("{}: couldn't save the marker clamped to now: {e:#}", path.display());
            }
        }
        // Subscribed before the log is read, so no alert falls between the two.
        let live = alerts.subscribe();
        let mut state = BellState { seen, needs: Vec::new() };
        state.merge(read_needs(&alerts_file));
        let (published, _) = watch::channel(state.view(now));
        let bell = Arc::new(Self {
            path,
            alerts_file,
            state: std::sync::Mutex::new(state),
            saving: tokio::sync::Mutex::new(()),
            published,
        });
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(follow(Arc::downgrade(&bell), live));
        }
        bell
    }

    /// What the bell shows as of `now`.
    pub fn view(&self, now: DateTime<Utc>) -> BellView {
        self.state.lock_or_recover().view(now)
    }

    /// The kept alerts that need the owner, newest first: the Needs you list.
    pub fn needs(&self) -> Vec<Alert> {
        self.state.lock_or_recover().needs.clone()
    }

    /// Changes of [`Self::view`].
    pub fn subscribe(&self) -> watch::Receiver<BellView> {
        self.published.subscribe()
    }

    /// Change the state and publish the result under one lock, so two
    /// changes at once can't publish their views in the wrong order.
    fn update(&self, change: impl FnOnce(&mut BellState)) {
        let mut state = self.state.lock_or_recover();
        change(&mut state);
        self.published.send_replace(state.view(Utc::now()));
    }

    fn take(&self, alerts: Vec<Alert>) {
        self.update(|state| state.merge(alerts));
    }

    /// Move the marker forward to `to` (a time in the future counts as `now`)
    /// and publish it. A mark at or before the marker changes nothing:
    /// `Ok(false)`. A failed save leaves the marker where it was. It runs to
    /// the end even if the caller is dropped (a browser leaving mid-save), so
    /// disk, memory and what streams were told always agree.
    pub async fn mark_seen(self: &Arc<Self>, to: DateTime<Utc>, now: DateTime<Utc>) -> eyre::Result<bool> {
        let bell = Arc::clone(self);
        tokio::spawn(async move { bell.save_seen(to.min(now)).await }).await?
    }

    async fn save_seen(&self, to: DateTime<Utc>) -> eyre::Result<bool> {
        let _saving = self.saving.lock().await;
        if self.state.lock_or_recover().seen.is_some_and(|s| s >= to) {
            return Ok(false);
        }
        let path = self.path.clone();
        tokio::task::spawn_blocking(move || save_bell_seen(&path, to)).await??;
        self.update(|state| state.seen = Some(to));
        Ok(true)
    }
}

/// The newest [`WINDOW_LIMIT`] alerts that need the owner in the log, and in
/// the rotated log when the current one holds fewer (a restart just after a
/// rotation keeps them).
fn read_needs(alerts_file: &Path) -> Vec<Alert> {
    read_recent_alerts_with_rotated(alerts_file, WINDOW_LIMIT, needs_owner)
}

/// Keep `bell` current with every live alert that needs the owner. Ends when
/// the bell or the alert channel is gone.
async fn follow(bell: Weak<Bell>, mut live: broadcast::Receiver<Alert>) {
    loop {
        let received = live.recv().await;
        let Some(bell) = bell.upgrade() else { return };
        match received {
            Ok(alert) if needs_owner(&alert) => bell.take(vec![alert]),
            Ok(_) => {}
            // Fell behind: the alerts dropped are the oldest in the channel,
            // and the alerter writes each one to the log right after sending
            // it, so they are in the log by now, while the newest are still
            // queued here. Reading the log again and merging finds them all.
            Err(RecvError::Lagged(_)) => {
                let file = bell.alerts_file.clone();
                match tokio::task::spawn_blocking(move || read_needs(&file)).await {
                    Ok(needs) => bell.take(needs),
                    Err(e) => tracing::warn!("bell: couldn't read the alert log again: {e}"),
                }
            }
            Err(RecvError::Closed) => return,
        }
    }
}

/// Bundles the authenticated [`Executor`] and the WS command sender as one
/// unit — handlers always need both together (e.g. add-market both writes
/// `AppState` and may need to send `WsCommand::Subscribe`), and they only
/// exist from the same moment (set once, right after the engine boots).
#[derive(Clone, Default)]
pub struct EngineHandle {
    inner: Arc<RwLock<Option<EngineHandleInner>>>,
}

struct EngineHandleInner {
    executor: Arc<Executor>,
    ws_cmd_tx: mpsc::Sender<WsCommand>,
    /// The engine's own alerter, for what a dashboard action learns about an
    /// order (a fill its cancel finds), so the Activity feed has one writer.
    alerter: Arc<Alerter>,
}

impl EngineHandle {
    pub fn new() -> Self {
        Self::default()
    }

    /// Called once by the boot task, right after the executor and WS channel
    /// exist (see `app.rs`).
    pub async fn set(&self, executor: Arc<Executor>, ws_cmd_tx: mpsc::Sender<WsCommand>, alerter: Arc<Alerter>) {
        *self.inner.write().await = Some(EngineHandleInner { executor, ws_cmd_tx, alerter });
    }

    /// The engine's alerter, set with the executor: `None` until `Running`.
    pub async fn alerter(&self) -> Option<Arc<Alerter>> {
        self.inner.read().await.as_ref().map(|h| Arc::clone(&h.alerter))
    }

    /// Clones both handles out in one lock acquisition; the guard is dropped
    /// before returning, so callers never hold it across an `.await`.
    /// Returns `None` if the engine hasn't reached `Running` yet.
    pub async fn get(&self) -> Option<(Arc<Executor>, mpsc::Sender<WsCommand>)> {
        self.inner.read().await.as_ref().map(|h| (Arc::clone(&h.executor), h.ws_cmd_tx.clone()))
    }
}

impl WebState {
    pub fn new(store: Arc<CredentialStore>, engine: Arc<RwLock<AppState>>) -> Self {
        Self::with_rpc(store, engine, None)
    }

    pub fn with_rpc(
        store: Arc<CredentialStore>,
        engine: Arc<RwLock<AppState>>,
        polygon_rpc_url: Option<String>,
    ) -> Self {
        let (alert_tx, _) = broadcast::channel(16);
        Self::with_config(store, engine, polygon_rpc_url, alert_tx, "data/alerts.json".into(), Arc::new(Notify::new()))
    }

    pub fn with_config(
        store: Arc<CredentialStore>,
        engine: Arc<RwLock<AppState>>,
        polygon_rpc_url: Option<String>,
        alert_tx: broadcast::Sender<Alert>,
        alerts_file: PathBuf,
        quote_nudge: Arc<Notify>,
    ) -> Self {
        let (state_tx, _) = broadcast::channel(16);
        let notify = Notifications::load(store.dir().to_path_buf(), None);
        let bell = Bell::load(store.dir().join(BELL_FILE), alerts_file.clone(), &alert_tx);
        let watchlist = Watchlist::load(crate::storage::watchlist_file(&store.dir().join("markets.json")));
        Self {
            store,
            engine,
            zone_revision: Arc::new(AtomicU64::new(rand::random())),
            limiter: Arc::new(AttemptLimiter::default()),
            sessions: BoundedSessionStore::default(),
            polygon_rpc_url,
            wallet_ready: Arc::new(Notify::new()),
            engine_handle: EngineHandle::new(),
            alert_tx,
            state_tx,
            alerts_file,
            quote_nudge,
            proxy_wallet: Arc::new(std::sync::RwLock::new(None)),
            caches: Arc::new(Caches::default()),
            book_hub: BookHub::new(),
            secure_cookies: false,
            notify,
            bell,
            watchlist,
        }
    }

    /// Set the `Secure` attribute on the session cookie (HTTPS-only deployments).
    pub fn with_secure_cookies(mut self, secure: bool) -> Self {
        self.secure_cookies = secure;
        self
    }

    /// Use the bot's notifications (the ones its alerter feeds) instead of
    /// the send-nothing default.
    pub fn with_notifications(mut self, notify: Notifications) -> Self {
        self.notify = notify;
        self
    }

    /// Use the watchlist the bot loaded beside its markets file, instead of
    /// the data directory's.
    pub fn with_watchlist(mut self, watchlist: Arc<Watchlist>) -> Self {
        self.watchlist = watchlist;
        self
    }

    /// The configured Polymarket wallet address, if known.
    pub fn wallet_address(&self) -> Option<String> {
        self.proxy_wallet.read_or_recover().clone()
    }

    pub fn set_wallet_address(&self, addr: Option<String>) {
        *self.proxy_wallet.write_or_recover() = addr;
    }
}

#[cfg(test)]
mod bell_tests {
    use super::*;
    use crate::types::{AlertKind, AlertLevel};

    fn tmp_dir() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("pf-bell-state-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn bell_in(dir: &Path, marker: &Path) -> (Arc<Bell>, broadcast::Sender<Alert>) {
        let (alerts, _) = broadcast::channel(16);
        (Bell::load(marker.to_path_buf(), dir.join("alerts.json"), &alerts), alerts)
    }

    /// A marker in the future on disk loads as now and is saved as now, so a
    /// second restart doesn't move it later.
    #[tokio::test]
    async fn a_future_marker_is_saved_as_now_at_load() {
        let dir = tmp_dir();
        let marker = dir.join("bell.json");
        save_bell_seen(&marker, Utc::now() + chrono::TimeDelta::days(1)).unwrap();
        let before = Utc::now();
        let (bell, _alerts) = bell_in(&dir, &marker);
        let seen = bell.view(Utc::now()).seen.unwrap();
        assert!(seen >= before && seen <= Utc::now(), "{seen}");
        assert_eq!(load_bell_seen(&marker).unwrap(), Some(seen), "the file holds the clamped time");
    }

    /// A save that fails leaves the marker where it was and publishes nothing.
    #[tokio::test]
    async fn a_failed_save_moves_nothing() {
        let dir = tmp_dir();
        let (bell, _alerts) = bell_in(&dir, &dir.join("missing-dir").join("bell.json"));
        let published = bell.subscribe();
        let now = Utc::now();
        assert!(bell.mark_seen(now, now).await.is_err());
        assert_eq!(bell.view(now).seen, None);
        assert!(!published.has_changed().unwrap(), "nothing was published");
    }

    /// A mark whose caller is dropped mid-save (the browser left) still
    /// completes: memory, disk and what is published agree.
    #[tokio::test]
    async fn a_mark_dropped_mid_save_still_completes() {
        use futures_util::FutureExt;
        let dir = tmp_dir();
        let (bell, _alerts) = bell_in(&dir, &dir.join("bell.json"));
        let mut published = bell.subscribe();
        let now = Utc::now();
        let to = now - chrono::TimeDelta::minutes(1);
        assert!(bell.mark_seen(to, now).now_or_never().is_none(), "dropped before the save ends");
        tokio::time::timeout(std::time::Duration::from_secs(5), published.changed()).await.unwrap().unwrap();
        assert_eq!(published.borrow().seen, Some(to));
        assert_eq!(bell.view(now).seen, Some(to));
        assert_eq!(load_bell_seen(&dir.join("bell.json")).unwrap(), Some(to));
    }

    /// A live alert that needs the owner is kept and counted; routine ones
    /// are not; the kept list holds the newest, each once.
    #[tokio::test]
    async fn the_follower_keeps_the_newest_alerts_that_need_the_owner() {
        let dir = tmp_dir();
        let (bell, alerts) = bell_in(&dir, &dir.join("bell.json"));
        let mut published = bell.subscribe();
        let fill = Alert::new(AlertLevel::Warn, AlertKind::Fill, None, "Order filled");
        alerts.send(Alert::new(AlertLevel::Info, AlertKind::OrderPlaced, None, "Order placed")).unwrap();
        alerts.send(fill.clone()).unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), published.changed()).await.unwrap().unwrap();
        assert_eq!(published.borrow_and_update().count, 1);
        let mut state = BellState { seen: None, needs: vec![fill.clone()] };
        let older: Vec<Alert> = (0..WINDOW_LIMIT + 5)
            .map(|i| Alert {
                ts: fill.ts - chrono::TimeDelta::seconds(i as i64 + 1),
                ..Alert::new(AlertLevel::Error, AlertKind::Rejected, None, format!("Rejected {i}"))
            })
            .collect();
        state.merge(older.into_iter().chain([fill.clone()]));
        assert_eq!(state.needs.len(), WINDOW_LIMIT);
        assert_eq!((state.needs[0].ts, &state.needs[0].message), (fill.ts, &fill.message), "newest first");
        assert_eq!(state.needs.iter().filter(|a| a.message == fill.message).count(), 1, "once");
        assert!(state.needs.windows(2).all(|w| w[0].ts >= w[1].ts));
    }
}

#[cfg(test)]
mod watchlist_tests {
    use super::*;
    use crate::web::watchlist::{AddOutcome, ConditionId, WatchedMarket};

    /// A dashboard made without `with_watchlist` (tests, the demo) has a
    /// working watchlist of its own, in its data directory.
    #[tokio::test]
    async fn a_dashboard_keeps_its_watchlist_in_its_data_directory_unless_given_another() {
        let dir = std::env::temp_dir().join(format!("pf-watchlist-state-{}", uuid::Uuid::new_v4()));
        let store = CredentialStore::open(dir.join("data")).unwrap();
        let engine = Arc::new(RwLock::new(AppState::new(dir.join("data").join("markets.json"))));
        let state = WebState::new(Arc::new(store), engine);
        assert_eq!((state.watchlist.problem(), state.watchlist.count()), (None, Ok(0)));
        let id = ConditionId::parse(&format!("0x{}", "ab".repeat(32))).unwrap();
        let market = WatchedMarket::new(id.clone(), "fixture-market", "Will it?", None, &[], Utc::now()).unwrap();
        assert_eq!(state.watchlist.add(market).await.unwrap(), AddOutcome::Added);
        assert!(dir.join("data").join("watchlist.json").is_file());
        assert_eq!(state.clone().watchlist.contains(&id), Ok(true), "every clone of the state shares it");

        let other = Watchlist::unavailable("not this one".to_string());
        let state = state.with_watchlist(Arc::clone(&other));
        assert!(Arc::ptr_eq(&state.watchlist, &other));
        let _ = std::fs::remove_dir_all(&dir);
    }
}

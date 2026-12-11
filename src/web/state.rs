//! Shared web state: credential store, live engine state, caches for slow
//! upstream reads, the live order-book hub, and a tiny login rate-limiter.

use std::path::PathBuf;
use std::sync::atomic::AtomicU64;
use std::sync::Arc;
use std::time::Duration;

use polymarket_client_sdk_v2::clob::types::response::UserRewardsEarningResponse;
use rust_decimal::Decimal;
use tokio::sync::{broadcast, mpsc, Notify, RwLock};

use crate::cache::TtlCache;
use crate::creds::CredentialStore;
use crate::engine::alerts::Alerter;
use crate::engine::executor::Executor;
use crate::engine::ws_manager::AppState;
use crate::notify::Notifications;
use crate::rewards::lp_rank::{self, LpRank};
use crate::rewards::portfolio::{Activity, Position};
use crate::sync_ext::RwLockExt;
use crate::types::{Alert, WsCommand};

use super::book_hub::BookHub;
use super::limiter::AttemptLimiter;
use super::session_store::BoundedSessionStore;

/// Freshness budgets for dashboard-only reads. None of these drive trading.
const SCORING_TTL: Duration = Duration::from_secs(15);
const BALANCE_TTL: Duration = Duration::from_secs(15);
const PORTFOLIO_TTL: Duration = Duration::from_secs(15);
const REWARDS_TTL: Duration = Duration::from_secs(30);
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
    /// UTC date. One heavy call shared by Overview, Rewards and the market view.
    pub reward_markets: Arc<TtlCache<Arc<Vec<UserRewardsEarningResponse>>>>,
    /// Full reward payout history (one payout a day — slow-moving).
    pub reward_payouts: Arc<TtlCache<Vec<Activity>>>,
    /// Your PolyRewards leaderboard rank, keyed by wallet address.
    pub lp_rank: Arc<TtlCache<LpRank>>,
    /// Polymarket's minimum order size in shares, keyed by token id. Filled
    /// by Start's REST book read and by Edit on a miss.
    pub min_order_size: Arc<TtlCache<Decimal>>,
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
            reward_payouts: Arc::new(TtlCache::new(PAYOUTS_TTL)),
            // An hour after a success, five minutes after a failure (see `LpRank::ttl`).
            lp_rank: Arc::new(TtlCache::new(lp_rank::REFRESH_EVERY).with_ttl_for(LpRank::ttl)),
            min_order_size: Arc::new(TtlCache::new(MIN_ORDER_TTL)),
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

    /// The configured Polymarket wallet address, if known.
    pub fn wallet_address(&self) -> Option<String> {
        self.proxy_wallet.read_or_recover().clone()
    }

    pub fn set_wallet_address(&self, addr: Option<String>) {
        *self.proxy_wallet.write_or_recover() = addr;
    }
}

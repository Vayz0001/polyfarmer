//! The app shell every page shares (`base.html`): nav state, CSRF token for
//! shell-level actions, and the live status strip (engine phase, market WS,
//! heartbeat, live orders, pUSD balance).

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use alloy::primitives::Address;
use askama::Template;
use axum::extract::{Query, State};
use axum::response::Html;
use rust_decimal::Decimal;
use tower_sessions::Session;

use crate::cache::{Capped, TtlCache};
use crate::types::{EnginePhase, OrderStatus};

use super::auth::csrf_token;
use super::dashboard::{money, positions_value_read, resting_bids, rewards_today_read, usd, usd_exact};
use super::rewards::{fetch_today_entries, yesterday_payout_swr};
use super::state::WebState;

/// Data `base.html` reads from every page template (`shell.*`).
pub struct Shell {
    /// Which nav item is highlighted: "overview" | "markets" (Farms) | "find" |
    /// "positions" | "rewards" | "activity" | "settings".
    pub active: &'static str,
    /// Per-session CSRF token, for the shell-level forms (logout).
    pub csrf: String,
}

/// Every full page builds its shell here (this also mints the session's CSRF
/// token, so htmx actions on the page always have one to send).
pub async fn shell(session: &Session, active: &'static str) -> Shell {
    Shell { active, csrf: csrf_token(session).await }
}

/// What a client sees if a template fails to render: no internals. (Templates are
/// compile-checked, so this only fires on a runtime formatting error.) The cause
/// goes to the log.
pub(super) fn render_failed(e: &dyn std::fmt::Display) -> String {
    tracing::error!("template render failed: {e}");
    "<p>Something went wrong rendering this page. Check Polyfarmer's log.</p>".to_string()
}

/// Render any Askama template.
pub fn render<T: Template>(tpl: &T) -> Html<String> {
    Html(tpl.render().unwrap_or_else(|e| render_failed(&e)))
}

/// The engine's real health, derived from `AppState` — never from "is a
/// wallet file present".
pub struct EngineStatus {
    pub running: bool,
    pub phase_label: &'static str,
    /// "ok" | "warn" | "err" | "idle" — drives the dot colour.
    pub phase_tone: &'static str,
    pub ws_label: String,
    pub ws_tone: &'static str,
    pub hb_label: String,
    pub hb_tone: &'static str,
    /// The last heartbeat's round trip ("48 ms"), or "—".
    pub ping_label: String,
    pub ping_tone: &'static str,
    pub live_orders: usize,
    pub markets: usize,
    pub paused_legs: usize,
    /// Legs whose expiry has passed.
    pub expired_legs: usize,
}

/// A WS message within this long counts as "live" (the engine PINGs every 10s).
const WS_QUIET_AFTER: Duration = Duration::from_secs(30);
/// Heartbeats run every 5s; flag one that's overdue.
const HEARTBEAT_LATE_AFTER: Duration = Duration::from_secs(15);
/// The API ping is hidden once the last answered heartbeat is two beats
/// (5s each) old: a failed heartbeat doesn't touch it.
const PING_STALE_AFTER: Duration = Duration::from_secs(10);
/// API ping: good below the first, bad above the second.
const PING_LIMITS: (Duration, Duration) = (Duration::from_millis(100), Duration::from_millis(300));

/// A measured latency as the strip shows it, with its dot tone: "—" when
/// unknown; whole milliseconds below ten seconds, whole seconds from there.
/// The tone is decided on the exact value.
fn latency_display(latency: Option<Duration>, (warn_from, bad_above): (Duration, Duration)) -> (String, &'static str) {
    let Some(latency) = latency else { return ("—".to_string(), "idle") };
    let ms = latency.as_millis();
    let label = if ms < 10_000 { format!("{ms} ms") } else { format!("{} s", ms / 1000) };
    let tone = if latency < warn_from {
        "ok"
    } else if latency <= bad_above {
        "warn"
    } else {
        "err"
    };
    (label, tone)
}

pub async fn engine_status(state: &WebState) -> EngineStatus {
    let s = state.engine.read().await;
    let running = s.engine_phase == EnginePhase::Running;
    let (phase_label, phase_tone) = match s.engine_phase {
        EnginePhase::AwaitingWallet => ("No wallet", "idle"),
        EnginePhase::Starting => ("Starting", "warn"),
        EnginePhase::Running if s.heartbeat_paused => ("Paused · heartbeat", "err"),
        EnginePhase::Running => ("Running", "ok"),
        EnginePhase::Error => ("Start failed", "err"),
    };
    let (ws_label, ws_tone) = if !running {
        ("—".to_string(), "idle")
    } else if s.configs.is_empty() {
        ("Idle · no markets".to_string(), "idle")
    } else if s.ws_connected {
        match s.last_ws_msg.map(|t| t.elapsed()) {
            Some(age) if age < WS_QUIET_AFTER => ("Live".to_string(), "ok"),
            Some(age) => (format!("Quiet {}s", age.as_secs()), "warn"),
            None => ("Connected".to_string(), "ok"),
        }
    } else {
        ("Reconnecting".to_string(), "err")
    };
    let (hb_label, hb_tone) = if !running {
        ("—".to_string(), "idle")
    } else if s.heartbeat_paused {
        ("Failing".to_string(), "err")
    } else {
        match s.last_heartbeat_ok.map(|t| t.elapsed()) {
            Some(age) if age < HEARTBEAT_LATE_AFTER => ("OK".to_string(), "ok"),
            Some(age) => (format!("Late {}s", age.as_secs()), "warn"),
            None => ("Waiting".to_string(), "warn"),
        }
    };
    let ping_current =
        running && !s.heartbeat_paused && s.last_heartbeat_ok.is_some_and(|t| t.elapsed() < PING_STALE_AFTER);
    let (ping_label, ping_tone) = latency_display(s.api_ping.filter(|_| ping_current), PING_LIMITS);
    let live_orders = s.order_status.values().filter(|st| matches!(st, OrderStatus::Live { .. })).count();
    let markets = {
        let mut cids: Vec<&str> = s.configs.iter().map(|c| c.condition_id.as_str()).collect();
        cids.sort_unstable();
        cids.dedup();
        cids.len()
    };
    let paused_legs = s.configs.iter().filter(|c| c.paused).count();
    let now = chrono::Utc::now();
    let expired_legs = s.configs.iter().filter(|c| c.expires_at <= now).count();
    EngineStatus {
        running,
        phase_label,
        phase_tone,
        ws_label,
        ws_tone,
        hb_label,
        hb_tone,
        ping_label,
        ping_tone,
        live_orders,
        markets,
        paused_legs,
        expired_legs,
    }
}

/// pUSD balance of the **Polymarket wallet** (the funder address you trade
/// from — not the signer/EOA key's own address), stale-while-revalidate so it
/// never blocks a render. Read on-chain (`balanceOf`); the CLOB's cached view is
/// only a fallback if every RPC fails. No value until a read lands, nor while
/// the last one is too old to show (after hours with nothing reading it):
/// then the read says whether one is on its way (see [`Capped`]).
pub(super) async fn balance_read(state: &WebState) -> Capped<Decimal> {
    match state.wallet_address() {
        Some(wallet) => balance_read_for(state, &wallet).await,
        None => Capped::Unavailable,
    }
}

/// [`balance_read`] for `wallet`. A caller that also shows or records the
/// wallet reads it once and passes it here, so the balance always goes with
/// the wallet it was read for.
pub(super) async fn balance_read_for(state: &WebState, wallet: &str) -> Capped<Decimal> {
    let Ok(address) = wallet.parse::<Address>() else {
        return Capped::Unavailable;
    };
    let rpc = state.polygon_rpc_url.clone();
    let clob = state.engine_handle.get().await.map(|(ex, _)| {
        let engine_wallet = ex.wallet();
        let read = async move {
            tokio::time::timeout(Duration::from_secs(8), ex.collateral_balance())
                .await
                .map_err(|_| eyre::eyre!("timeout"))
                .and_then(|r| r)
        };
        (engine_wallet, read)
    });
    balance_from(&state.caches.balance, wallet, move || async move {
        let onchain = crate::wallet_detect::pusd_balance(address, rpc.as_deref());
        read_balance(address, onchain, clob).await
    })
}

/// `wallet`'s balance: read on-chain, or, if that fails, the CLOB's view
/// from the engine (`clob`: the wallet the engine trades from, and the read).
async fn read_balance<OnChain, Clob>(
    wallet: Address,
    onchain: OnChain,
    clob: Option<(Address, Clob)>,
) -> eyre::Result<Decimal>
where
    OnChain: Future<Output = eyre::Result<Decimal>>,
    Clob: Future<Output = eyre::Result<Decimal>>,
{
    match onchain.await {
        Ok(v) => Ok(v),
        // After a wallet switch the engine can still be on the old wallet
        // (until a restart): its balance is not this wallet's.
        Err(e) => match clob {
            Some((engine_wallet, read)) if engine_wallet == wallet => read.await,
            _ => Err(e),
        },
    }
}

/// The balance cache's key for `wallet`: each wallet's balance has its own
/// entry, so one wallet's is never shown or sampled as another's, and a
/// read still out when the wallet changes lands under the wallet it was for.
fn balance_key(wallet: &str) -> String {
    super::capital::wallet_key(wallet)
}

/// [`balance_read_for`] from `cache`, reading `wallet`'s balance with `fetch`.
fn balance_from<F, Fut>(cache: &Arc<TtlCache<Decimal>>, wallet: &str, fetch: F) -> Capped<Decimal>
where
    F: FnOnce() -> Fut + Send + 'static,
    Fut: Future<Output = eyre::Result<Decimal>> + Send + 'static,
{
    cache.get_swr_capped(&balance_key(wallet), fetch)
}

/// Puts `amount` in the cache as `wallet`'s balance, just read.
#[cfg(test)]
pub(super) fn seed_balance(state: &WebState, wallet: &str, amount: Decimal) {
    state.caches.balance.put(&balance_key(wallet), amount);
}

/// Starts a read of `wallet`'s balance that answers `amount` after `delay`.
#[cfg(test)]
pub(super) fn seed_slow_balance(state: &WebState, wallet: &str, amount: Decimal, delay: Duration) {
    let _ = balance_from(&state.caches.balance, wallet, move || async move {
        tokio::time::sleep(delay).await;
        Ok(amount)
    });
}

/// One thing the status strip can show. Each browser picks its own set
/// (Settings → Top bar); the strip always shows them in [`StripItem::ALL`]
/// order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StripItem {
    Engine,
    Feed,
    Heartbeat,
    Ping,
    Live,
    Markets,
    Paused,
    Expired,
    Balance,
    Resting,
    Today,
    Yesterday,
    Positions,
}

impl StripItem {
    /// Every item, in the strip's order.
    pub const ALL: [Self; 13] = [
        Self::Engine,
        Self::Feed,
        Self::Heartbeat,
        Self::Ping,
        Self::Live,
        Self::Markets,
        Self::Paused,
        Self::Expired,
        Self::Balance,
        Self::Resting,
        Self::Today,
        Self::Yesterday,
        Self::Positions,
    ];

    /// The item's name in the `items` query parameter and in the browser's
    /// saved choice (`pf-strip`): never change one, or saved choices lose it.
    pub fn key(self) -> &'static str {
        match self {
            Self::Engine => "engine",
            Self::Feed => "feed",
            Self::Heartbeat => "heartbeat",
            Self::Ping => "ping",
            Self::Live => "live",
            Self::Markets => "markets",
            Self::Paused => "paused",
            Self::Expired => "expired",
            Self::Balance => "balance",
            Self::Resting => "resting",
            Self::Today => "today",
            Self::Yesterday => "yesterday",
            Self::Positions => "positions",
        }
    }

    fn from_key(key: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|item| item.key() == key)
    }

    /// Shown until the browser says otherwise: the strip as it was before it
    /// could be customised.
    pub fn on_by_default(self) -> bool {
        matches!(
            self,
            Self::Engine | Self::Feed | Self::Heartbeat | Self::Ping | Self::Live | Self::Markets | Self::Balance
        )
    }

    /// Its name in Settings → Top bar.
    pub fn label(self) -> &'static str {
        match self {
            Self::Engine => "Engine",
            Self::Feed => "Feed",
            Self::Heartbeat => "Heartbeat",
            Self::Ping => "Ping",
            Self::Live => "Live orders",
            Self::Markets => "Markets",
            Self::Paused => "Paused legs",
            Self::Expired => "Expired legs",
            Self::Balance => "Balance",
            Self::Resting => "In orders",
            Self::Today => "Rewards today",
            Self::Yesterday => "Yesterday",
            Self::Positions => "Positions",
        }
    }

    /// What it shows, in a few words, for Settings → Top bar.
    pub fn hint(self) -> &'static str {
        match self {
            Self::Engine => "Running, Starting, Paused · heartbeat",
            Self::Feed => "market data connection",
            Self::Heartbeat => "auth heartbeat to Polymarket",
            Self::Ping => "how fast Polymarket answers",
            Self::Live => "orders resting on the book",
            Self::Markets => "markets you farm",
            Self::Paused => "own item instead of \"· 3 legs paused\"",
            Self::Expired => "legs past their expiry",
            Self::Balance => "spendable pUSD",
            Self::Resting => "capital resting in your bids",
            Self::Today => "accruing, paid after midnight UTC",
            Self::Yesterday => "yesterday's payout",
            Self::Positions => "value of inventory from fills",
        }
    }

    fn bit(self) -> u16 {
        1 << self as u16
    }
}

/// The strip's groups, with a separator between each two that show anything.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StripGroup {
    Health,
    Orders,
    Money,
}

impl StripGroup {
    pub const ALL: [Self; 3] = [Self::Health, Self::Orders, Self::Money];

    pub fn title(self) -> &'static str {
        match self {
            Self::Health => "Health",
            Self::Orders => "Orders & markets",
            Self::Money => "Money",
        }
    }

    /// Its items, in the strip's order.
    pub fn items(self) -> &'static [StripItem] {
        match self {
            Self::Health => &StripItem::ALL[..4],
            Self::Orders => &StripItem::ALL[4..8],
            Self::Money => &StripItem::ALL[8..],
        }
    }
}

/// The items one strip shows. Order isn't kept: the strip has one fixed order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StripItems(u16);

impl StripItems {
    pub fn defaults() -> Self {
        Self::from_iter(StripItem::ALL.into_iter().filter(|item| item.on_by_default()))
    }

    /// The `items` query parameter, comma-separated keys: unknown keys are
    /// ignored and repeats count once. No parameter means the defaults; an
    /// empty one means no items at all.
    pub fn from_param(param: Option<&str>) -> Self {
        match param {
            None => Self::defaults(),
            Some(keys) => Self::from_iter(keys.split(',').filter_map(|key| StripItem::from_key(key.trim()))),
        }
    }

    pub fn shows(self, item: StripItem) -> bool {
        self.0 & item.bit() != 0
    }

    /// The groups with an item to show, each with its shown items.
    fn groups(self) -> Vec<Vec<StripItem>> {
        StripGroup::ALL
            .into_iter()
            .map(|group| group.items().iter().copied().filter(|item| self.shows(*item)).collect::<Vec<_>>())
            .filter(|items| !items.is_empty())
            .collect()
    }
}

impl FromIterator<StripItem> for StripItems {
    fn from_iter<I: IntoIterator<Item = StripItem>>(items: I) -> Self {
        Self(items.into_iter().fold(0, |bits, item| bits | item.bit()))
    }
}

/// The keys of the items shown by default, space-separated: what a browser
/// with no saved choice shows (`data-strip-defaults` in `base.html`).
pub fn strip_default_keys() -> String {
    StripItem::ALL.into_iter().filter(|item| item.on_by_default()).map(StripItem::key).collect::<Vec<_>>().join(" ")
}

/// Every item's key, space-separated, in the strip's order: the only keys
/// app.js ever sends (`data-strip-keys` in `base.html`).
pub fn strip_keys() -> String {
    StripItem::ALL.map(StripItem::key).join(" ")
}

/// The strip's money reads that go to the chain or to Polymarket (through
/// their caches). Each is asked only for a shown item, so a hidden one costs
/// no request.
trait StripReads {
    async fn balance(&self) -> Capped<Decimal>;
    async fn rewards_today(&self) -> Capped<Decimal>;
    async fn yesterday(&self) -> Capped<Decimal>;
    async fn positions(&self) -> Capped<Decimal>;
}

/// The reads the Overview's KPI tiles make, from the same caches.
struct CachedReads<'a>(&'a WebState);

impl StripReads for CachedReads<'_> {
    async fn balance(&self) -> Capped<Decimal> {
        balance_read(self.0).await
    }

    async fn rewards_today(&self) -> Capped<Decimal> {
        let executor = self.0.engine_handle.get().await.map(|(e, _)| e);
        rewards_today_read(self.0, executor.map(|e| move || fetch_today_entries(e)))
    }

    async fn yesterday(&self) -> Capped<Decimal> {
        yesterday_payout_swr(self.0)
    }

    async fn positions(&self) -> Capped<Decimal> {
        positions_value_read(self.0)
    }
}

#[derive(Template)]
#[template(path = "_status_strip.html")]
struct StatusStripTemplate {
    st: EngineStatus,
    /// The shown items, by group; groups with nothing to show left out.
    groups: Vec<Vec<StripItem>>,
    /// Paused legs have their own item: Markets doesn't repeat them.
    paused_shown: bool,
    balance: Option<String>,
    resting: Option<String>,
    rewards_today: Option<String>,
    yesterday: Option<String>,
    positions: Option<String>,
    /// A shown money item is "—" while its new value is on its way: look
    /// again soon rather than at the next 10 s poll.
    repoll: bool,
}

/// GET /status/strip with no `items` parameter: the default items.
#[cfg(test)]
pub async fn status_strip(state: State<WebState>) -> Html<String> {
    status_strip_chosen(state, Query(Vec::new())).await
}

/// GET /status/strip?items=engine,feed,… — the shell's live status bar
/// (refreshed on state events), with the items this browser chose. Read as
/// pairs so no query (a repeated or unknown parameter) is refused: the strip
/// is on every page.
pub async fn status_strip_chosen(
    State(state): State<WebState>,
    Query(query): Query<Vec<(String, String)>>,
) -> Html<String> {
    let param = query.iter().find(|(name, _)| name == "items").map(|(_, keys)| keys.as_str());
    render(&strip(&state, StripItems::from_param(param), &CachedReads(&state)).await)
}

/// The strip showing `items`, with money values from `reads`.
async fn strip(state: &WebState, items: StripItems, reads: &impl StripReads) -> StatusStripTemplate {
    let st = engine_status(state).await;
    let shows = |item| items.shows(item);
    let balance = if shows(StripItem::Balance) { Some(reads.balance().await) } else { None };
    let rewards_today = if shows(StripItem::Today) { Some(reads.rewards_today().await) } else { None };
    let yesterday = if shows(StripItem::Yesterday) { Some(reads.yesterday().await) } else { None };
    let positions = if shows(StripItem::Positions) { Some(reads.positions().await) } else { None };
    let resting =
        if shows(StripItem::Resting) { Some(usd(resting_bids(&*state.engine.read().await).usd)) } else { None };
    let repoll = [&balance, &rewards_today, &yesterday, &positions]
        .into_iter()
        .any(|read| read.as_ref().is_some_and(Capped::is_pending));
    let shown = |read: Option<Capped<Decimal>>, format: fn(Decimal) -> String| read.and_then(Capped::value).map(format);
    StatusStripTemplate {
        st,
        groups: items.groups(),
        paused_shown: shows(StripItem::Paused),
        balance: shown(balance, usd_exact),
        resting,
        rewards_today: shown(rewards_today, money),
        yesterday: shown(yesterday, money),
        positions: shown(positions, usd),
        repoll,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The tone is decided on the exact latency, not the whole milliseconds
    /// the label shows: 300.9 ms is past the 300 ms limit.
    #[test]
    fn the_tone_compares_the_exact_latency() {
        let shown = |us: u64, limits| latency_display(Some(Duration::from_micros(us)), limits);
        assert_eq!(shown(99_900, PING_LIMITS), ("99 ms".to_string(), "ok"));
        assert_eq!(shown(100_000, PING_LIMITS), ("100 ms".to_string(), "warn"));
        assert_eq!(shown(300_000, PING_LIMITS), ("300 ms".to_string(), "warn"));
        assert_eq!(shown(300_900, PING_LIMITS), ("300 ms".to_string(), "err"));
        assert_eq!(latency_display(None, PING_LIMITS), ("—".to_string(), "idle"));
    }

    #[tokio::test]
    async fn status_strip_balance_matches_the_overview() {
        use std::sync::Arc;

        use rust_decimal_macros::dec;

        let env = crate::engine::test_support::env(vec![]);
        let store = crate::creds::CredentialStore::open(env.dir.join("data")).unwrap();
        let state = WebState::new(Arc::new(store), Arc::clone(&env.state));
        let wallet = "0x0000000000000000000000000000000000000000";
        state.set_wallet_address(Some(wallet.into()));
        state.caches.value.put(wallet, dec!(0));
        state.caches.reward_payouts.put(wallet, vec![]);
        for (amount, expected) in [
            (dec!(9.996), "$10"),
            (dec!(9.995), "$10"),
            (dec!(0), "$0"),
            (dec!(999.995), "$1,000"),
            (dec!(1500), "$1,500"),
        ] {
            seed_balance(&state, wallet, amount);
            let Html(strip) = status_strip(State(state.clone())).await;
            let Html(overview) = super::super::dashboard::overview_kpis(State(state.clone())).await;
            // Line endings differ by checkout (CRLF on Windows): compare with whitespace collapsed.
            let overview = overview.split_whitespace().collect::<Vec<_>>().join(" ");
            let tile = format!("Available balance</div> <div class=\"v\">{expected}</div>");
            assert!(overview.contains(&tile), "{amount}: expected {expected} in the Overview: {overview}");
            let balance = format!("Balance <b class=\"num\">{expected}</b>");
            assert!(strip.contains(&balance), "{amount}: expected {expected} in the status strip: {strip}");
        }
    }

    /// The wallet balance is shown exactly with thousands separators, never
    /// compacted ("$4.5k" hides $12.37); cents only when there are some.
    #[tokio::test]
    async fn balance_is_exact_to_the_cent() {
        use std::sync::Arc;

        use rust_decimal_macros::dec;

        let env = crate::engine::test_support::env(vec![]);
        let store = crate::creds::CredentialStore::open(env.dir.join("data")).unwrap();
        let state = WebState::new(Arc::new(store), Arc::clone(&env.state));
        let wallet = "0x0000000000000000000000000000000000000000";
        state.set_wallet_address(Some(wallet.into()));
        state.caches.value.put(wallet, dec!(0));
        state.caches.reward_payouts.put(wallet, vec![]);
        for (amount, expected) in [
            (dec!(4512.37), "$4,512.37"),
            (dec!(4512.365), "$4,512.37"),
            (dec!(4512.364), "$4,512.36"),
            (dec!(12345.67), "$12,345.67"),
            (dec!(1234567.891), "$1,234,567.89"),
            (dec!(999.995), "$1,000"),
            (dec!(999.99), "$999.99"),
            (dec!(1000), "$1,000"),
            (dec!(1230), "$1,230"),
            (dec!(1325.348), "$1,325.35"),
            (dec!(1000.5), "$1,000.50"),
            (dec!(0.004), "$0"),
        ] {
            seed_balance(&state, wallet, amount);
            let Html(strip) = status_strip(State(state.clone())).await;
            let Html(overview) = super::super::dashboard::overview_kpis(State(state.clone())).await;
            let overview = overview.split_whitespace().collect::<Vec<_>>().join(" ");
            let tile = format!("Available balance</div> <div class=\"v\">{expected}</div>");
            assert!(overview.contains(&tile), "{amount}: expected {expected} in the Overview: {overview}");
            let balance = format!("Balance <b class=\"num\">{expected}</b>");
            assert!(strip.contains(&balance), "{amount}: expected {expected} in the status strip: {strip}");
        }
    }

    use super::super::dashboard::MarketRow;
    use crate::types::MarketConfig;

    fn state_with(legs: Vec<MarketConfig>) -> (crate::engine::test_support::Env, WebState) {
        use std::sync::Arc;

        let env = crate::engine::test_support::env(legs);
        let store = crate::creds::CredentialStore::open(env.dir.join("data")).unwrap();
        let state = WebState::new(Arc::new(store), Arc::clone(&env.state));
        (env, state)
    }

    /// `n` legs of the market `cid`, all `paused` or none.
    fn legs(cid: &str, n: usize, paused: bool) -> Vec<MarketConfig> {
        (0..n)
            .map(|i| MarketConfig {
                condition_id: cid.to_string(),
                paused,
                ..crate::engine::test_support::leg(&format!("{cid}-{i}"), rust_decimal_macros::dec!(0.01))
            })
            .collect()
    }

    /// Whitespace collapsed: line endings differ by checkout (CRLF on Windows).
    fn squash(html: &str) -> String {
        html.split_whitespace().collect::<Vec<_>>().join(" ")
    }

    /// The strip's two counts are markets and paused legs: it names both,
    /// in the Overview's words.
    #[tokio::test]
    async fn status_strip_says_the_paused_count_is_legs() {
        for (paused, expected) in [(3, "3 legs paused"), (1, "1 leg paused")] {
            let mut configs = legs("0xabc", 2, false);
            configs.extend(legs("0xdef", 2, false));
            for c in configs.iter_mut().take(paused) {
                c.paused = true;
            }
            let (_env, state) = state_with(configs);
            let Html(strip) = status_strip(State(state.clone())).await;
            let markets = format!("Markets <b class=\"num\">2</b> <span class=\"faint\">· {expected}</span>");
            assert!(squash(&strip).contains(&markets), "{strip}");
            let Html(kpis) = super::super::dashboard::overview_kpis(State(state.clone())).await;
            assert!(squash(&kpis).contains(&format!("<div class=\"s\">{expected}</div>")), "{kpis}");
        }
    }

    #[derive(Template)]
    #[template(path = "_markets_table.html")]
    struct FarmsTable {
        csrf_token: String,
        rows: Vec<MarketRow>,
        flash: Option<String>,
    }

    #[derive(Template)]
    #[template(path = "_overview_book.html")]
    struct OverviewBook {
        rows: Vec<MarketRow>,
    }

    #[derive(Template)]
    #[template(path = "_your_position.html")]
    struct PositionCard {
        vals: String,
        discord: Option<String>,
        row: Option<MarketRow>,
        farmed_tokens: String,
        scoring: Option<bool>,
        reward_pct: Option<String>,
        earnings_today: Option<String>,
    }

    impl PositionCard {
        fn of(row: Option<MarketRow>) -> Self {
            Self {
                vals: "{}".into(),
                discord: None,
                row,
                farmed_tokens: String::new(),
                scoring: None,
                reward_pct: None,
                earnings_today: None,
            }
        }
    }

    async fn rows_of(state: &WebState) -> Vec<MarketRow> {
        // Keep the current-thread test from yielding to the Gamma cache refresh.
        tokio::task::unconstrained(super::super::dashboard::build_rows(state)).await
    }

    /// The group action acts on every leg of the market: "both" only when
    /// there are two.
    #[tokio::test]
    async fn group_pause_and_resume_name_how_many_legs_they_act_on() {
        for (n, paused, label) in [
            (2, false, "Pause both"),
            (2, true, "Resume both"),
            (3, false, "Pause all 3"),
            (3, true, "Resume all 3"),
            (4, true, "Resume all 4"),
        ] {
            let (_env, state) = state_with(legs("0xabc", n, paused));
            let farms =
                FarmsTable { csrf_token: "t".into(), rows: rows_of(&state).await, flash: None }.render().unwrap();
            let card = PositionCard::of(rows_of(&state).await.pop()).render().unwrap();
            for (html, panel) in [(&farms, "#markets-panel"), (&card, "#your-position")] {
                assert!(html.contains(&format!("hx-target=\"{panel}\">{label}</a>")), "{n} legs: {html}");
                assert_eq!(html.contains("both</a>"), n == 2, "{n} legs: {html}");
            }
        }
    }

    /// A live order outside the reward zone earns nothing: its pill warns,
    /// and says why, instead of a green "Live".
    #[tokio::test]
    async fn a_live_order_outside_the_zone_is_not_shown_as_plain_live() {
        use rust_decimal_macros::dec;

        let (_env, state) = state_with(legs("0xabc", 2, false));
        {
            let mut s = state.engine.write().await;
            for (i, id) in ["0xabc-0", "0xabc-1"].into_iter().enumerate() {
                let live = OrderStatus::Live { order_id: format!("o{i}"), price: dec!(0.4) };
                s.order_status.insert(id.to_string(), live);
            }
        }
        let rows = || async {
            let mut rows = rows_of(&state).await;
            for (leg, (in_zone, weight)) in rows[0].legs.iter_mut().zip([(false, "0%"), (true, "19%")]) {
                leg.quote_detail = None;
                leg.in_zone = Some(in_zone);
                leg.weight = Some(weight.to_string());
            }
            rows
        };
        let farms = FarmsTable { csrf_token: "t".into(), rows: rows().await, flash: None }.render().unwrap();
        let book = OverviewBook { rows: rows().await }.render().unwrap();
        let card = PositionCard::of(rows().await.pop()).render().unwrap();
        let out = "<span class=\"pill warn\" title=\"Your order is resting on the book.&#10;Outside the reward zone, \
                   so it earns nothing right now.\">Live · not earning</span>";
        let live = "<span class=\"pill live\" title=\"Your order is resting on the book.\">Live</span>";
        for html in [&farms, &book, &card] {
            assert_eq!((html.matches(out).count(), html.matches(live).count()), (1, 1), "{html}");
        }
    }

    /// No legs at all is not "all legs active".
    #[tokio::test]
    async fn overview_kpis_with_no_legs_do_not_say_all_legs_are_active() {
        for (configs, expected) in [(Vec::new(), "no legs"), (legs("0xabc", 2, false), "all legs active")] {
            let (_env, state) = state_with(configs);
            let Html(kpis) = super::super::dashboard::overview_kpis(State(state.clone())).await;
            assert!(squash(&kpis).contains(&format!("<div class=\"s\">{expected}</div>")), "{kpis}");
        }
    }

    /// The Farms column shows the leg's minimum depth setting, not the depth
    /// on the book now: its header says so on hover.
    #[tokio::test]
    async fn farms_depth_column_says_it_is_the_minimum_setting() {
        let (_env, state) = state_with(legs("0xabc", 1, false));
        let farms = FarmsTable { csrf_token: "t".into(), rows: rows_of(&state).await, flash: None }.render().unwrap();
        assert!(
            farms.contains(
                "<th class=\"num two-line\" title=\"Your minimum depth ahead setting, in USD\">Min depth</th>"
            ),
            "{farms}"
        );
    }

    /// A balance read long ago (past 4 TTLs, as after hours away) is not shown
    /// as the balance now, in the KPI tile or the status strip: none until a
    /// new read lands, and none (not the old one, not $0) when that read fails.
    #[tokio::test]
    async fn a_balance_too_old_to_show_is_not_shown() {
        use rust_decimal_macros::dec;

        let ttl = Duration::from_secs(10);
        let cache = Arc::new(TtlCache::new(ttl));
        let long_ago = || std::time::Instant::now().checked_sub(ttl * 5).unwrap();
        let settle = || async {
            for _ in 0..20 {
                tokio::task::yield_now().await;
            }
        };
        let not_asked = || async { Err(eyre::eyre!("not asked: fresh")) };
        cache.put_at(&balance_key(WALLET_ZERO), dec!(1.25), long_ago());
        assert_eq!(balance_from(&cache, WALLET_ZERO, || async { Ok(dec!(3.5)) }), Capped::Pending);
        settle().await;
        assert_eq!(balance_from(&cache, WALLET_ZERO, not_asked), Capped::Value(dec!(3.5)));
        cache.put_at(&balance_key(WALLET_ZERO), dec!(1.25), long_ago());
        let failing = || async { Err(eyre::eyre!("every RPC is down")) };
        assert_eq!(balance_from(&cache, WALLET_ZERO, failing), Capped::Pending);
        settle().await;
        let failing = || async { Err(eyre::eyre!("every RPC is down")) };
        assert_eq!(balance_from(&cache, WALLET_ZERO, failing), Capped::Unavailable);
    }

    /// The strip's engine status never waits for the balance: with a balance
    /// too old to show and its read still out, the strip answers at once with
    /// "—" for the balance and looks again soon.
    #[tokio::test]
    async fn the_strip_does_not_wait_for_a_balance_read() {
        use futures_util::FutureExt;
        use rust_decimal_macros::dec;

        let ttl = Duration::from_secs(10);
        let (_env, mut state) = state_with(legs("0xabc", 2, false));
        state.caches =
            Arc::new(super::super::state::Caches { balance: Arc::new(TtlCache::new(ttl)), ..Default::default() });
        state.set_wallet_address(Some("0x0000000000000000000000000000000000000000".into()));
        state.caches.balance.put_at(
            &balance_key(WALLET_ZERO),
            dec!(1.25),
            std::time::Instant::now().checked_sub(ttl * 5).unwrap(),
        );
        // A read that never answers holds the balance's one refresh slot, so
        // the strip starts no real (network) read of its own.
        let never = std::future::pending::<eyre::Result<Decimal>>;
        assert_eq!(balance_from(&state.caches.balance, WALLET_ZERO, never), Capped::Pending);
        let Some(Html(strip)) = status_strip(State(state.clone())).now_or_never() else {
            panic!("the strip waited for the balance read");
        };
        let strip = squash(&strip);
        assert!(strip.contains("Markets <b class=\"num\">1</b>"), "{strip}");
        assert!(strip.contains("Balance <b class=\"num\">—</b>"), "{strip}");
        assert!(strip.contains("hx-get=\"/status/strip\" hx-trigger=\"load delay:2s\""), "{strip}");
    }

    const WALLET_ZERO: &str = "0x0000000000000000000000000000000000000000";
    const WALLET_A: &str = "0x00000000000000000000000000000000000000aa";
    const WALLET_B: &str = "0x00000000000000000000000000000000000000bb";

    /// Lets background balance reads run to their end.
    async fn settle() {
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
    }

    async fn not_asked() -> eyre::Result<Decimal> {
        Err(eyre::eyre!("not asked: fresh"))
    }

    /// After a switch from wallet A to wallet B (Setup), A's balance is never
    /// shown as B's: B has none until a read for B lands. A's is still A's,
    /// however its address is written.
    #[tokio::test]
    async fn a_wallets_balance_is_not_shown_for_another_wallet() {
        use rust_decimal_macros::dec;

        let cache = Arc::new(TtlCache::new(Duration::from_secs(10)));
        assert_eq!(balance_from(&cache, WALLET_A, || async { Ok(dec!(7)) }), Capped::Pending);
        settle().await;
        assert_eq!(balance_from(&cache, WALLET_A, not_asked), Capped::Value(dec!(7)));
        let never = std::future::pending::<eyre::Result<Decimal>>;
        assert_eq!(balance_from(&cache, WALLET_B, never), Capped::Pending);
        let a_upper = " 0x00000000000000000000000000000000000000AA";
        assert_eq!(balance_from(&cache, a_upper, not_asked), Capped::Value(dec!(7)));
    }

    /// A read for wallet A still out when the wallet switches to B lands as
    /// A's balance only: B still has none, and B's own read is not held up.
    #[tokio::test]
    async fn a_read_for_the_old_wallet_landing_after_a_switch_stays_its_own() {
        use rust_decimal_macros::dec;

        let cache = Arc::new(TtlCache::new(Duration::from_secs(10)));
        let (answer_a, a_read) = tokio::sync::oneshot::channel::<Decimal>();
        let read_a = move || async move { a_read.await.map_err(|e| eyre::eyre!("{e}")) };
        assert_eq!(balance_from(&cache, WALLET_A, read_a), Capped::Pending);
        let (answer_b, b_read) = tokio::sync::oneshot::channel::<Decimal>();
        let read_b = move || async move { b_read.await.map_err(|e| eyre::eyre!("{e}")) };
        assert_eq!(balance_from(&cache, WALLET_B, read_b), Capped::Pending);
        answer_a.send(dec!(7)).unwrap();
        settle().await;
        let never = std::future::pending::<eyre::Result<Decimal>>;
        assert_eq!(balance_from(&cache, WALLET_B, never), Capped::Pending);
        assert_eq!(balance_from(&cache, WALLET_A, not_asked), Capped::Value(dec!(7)));
        answer_b.send(dec!(3)).unwrap();
        settle().await;
        assert_eq!(balance_from(&cache, WALLET_B, not_asked), Capped::Value(dec!(3)));
        assert_eq!(balance_from(&cache, WALLET_A, not_asked), Capped::Value(dec!(7)));
    }

    /// The status strip after Setup switches from wallet A to wallet B: "—"
    /// for B's balance (and a look again soon), never A's.
    #[tokio::test]
    async fn after_a_wallet_switch_the_strip_never_shows_the_old_wallets_balance() {
        use rust_decimal_macros::dec;

        let (_env, state) = state_with(vec![]);
        let balance_only = || Query(vec![("items".to_string(), "balance".to_string())]);
        state.set_wallet_address(Some(WALLET_A.into()));
        seed_balance(&state, WALLET_A, dec!(4589.09));
        let Html(strip) = status_strip_chosen(State(state.clone()), balance_only()).await;
        assert!(squash(&strip).contains("Balance <b class=\"num\">$4,589.09</b>"), "{strip}");
        state.set_wallet_address(Some(WALLET_B.into()));
        // A read for B that never answers holds B's refresh slot, so the
        // strip starts no real (network) read of its own.
        let never = std::future::pending::<eyre::Result<Decimal>>;
        assert_eq!(balance_from(&state.caches.balance, WALLET_B, never), Capped::Pending);
        let Html(strip) = status_strip_chosen(State(state.clone()), balance_only()).await;
        let strip = squash(&strip);
        assert!(strip.contains("Balance <b class=\"num\">—</b>"), "{strip}");
        assert!(strip.contains("hx-get=\"/status/strip\" hx-trigger=\"load delay:2s\""), "{strip}");
    }

    /// With one wallet nothing changes: the first read is on its way, then
    /// the balance is shown, and a fresh one is not read again.
    #[tokio::test]
    async fn one_wallets_balance_reads_as_before() {
        use rust_decimal_macros::dec;

        let cache = Arc::new(TtlCache::new(Duration::from_secs(10)));
        assert_eq!(balance_from(&cache, WALLET_A, || async { Ok(dec!(12.5)) }), Capped::Pending);
        settle().await;
        assert_eq!(balance_from(&cache, WALLET_A, not_asked), Capped::Value(dec!(12.5)));
        assert_eq!(balance_from(&cache, WALLET_A, not_asked), Capped::Value(dec!(12.5)));
    }

    /// When every RPC fails, the CLOB's balance (the engine's wallet's) stands
    /// in only for the wallet the engine trades from: after a switch the
    /// engine can still be on the old wallet, and its balance is not the new
    /// wallet's. An on-chain read always wins.
    #[tokio::test]
    async fn the_clob_balance_stands_in_only_for_the_engines_wallet() {
        use rust_decimal_macros::dec;

        let a: Address = WALLET_A.parse().unwrap();
        let b: Address = WALLET_B.parse().unwrap();
        let read = move |engine: Address, onchain: eyre::Result<Decimal>| {
            move || read_balance(b, async move { onchain }, Some((engine, async { Ok(dec!(7)) })))
        };
        let rpc_down = || Err(eyre::eyre!("every RPC is down"));
        for (engine, onchain, shown) in [
            (a, rpc_down(), Capped::Unavailable),
            (b, rpc_down(), Capped::Value(dec!(7))),
            (a, Ok(dec!(2)), Capped::Value(dec!(2))),
            (b, Ok(dec!(2)), Capped::Value(dec!(2))),
        ] {
            let cache = Arc::new(TtlCache::new(Duration::from_secs(10)));
            assert_eq!(balance_from(&cache, WALLET_B, read(engine, onchain)), Capped::Pending);
            settle().await;
            assert_eq!(balance_from(&cache, WALLET_B, not_asked), shown, "engine on {engine}");
        }
        let no_engine = read_balance(b, async { rpc_down() }, None::<(Address, std::future::Ready<_>)>).await;
        assert!(no_engine.is_err());
    }

    // ── Customisable strip (Settings → Top bar) ─────────────────────────────

    /// Money reads that record what they were asked for and answer at once:
    /// `pending` says "on its way", everything else is $12.50.
    #[derive(Default)]
    struct Recorded {
        asked: std::sync::Mutex<Vec<StripItem>>,
        pending: Option<StripItem>,
    }

    impl Recorded {
        fn answer(&self, item: StripItem) -> Capped<Decimal> {
            self.asked.lock().unwrap().push(item);
            if self.pending == Some(item) {
                Capped::Pending
            } else {
                Capped::Value(rust_decimal_macros::dec!(12.5))
            }
        }

        fn asked(&self) -> Vec<StripItem> {
            self.asked.lock().unwrap().clone()
        }
    }

    impl StripReads for Recorded {
        async fn balance(&self) -> Capped<Decimal> {
            self.answer(StripItem::Balance)
        }
        async fn rewards_today(&self) -> Capped<Decimal> {
            self.answer(StripItem::Today)
        }
        async fn yesterday(&self) -> Capped<Decimal> {
            self.answer(StripItem::Yesterday)
        }
        async fn positions(&self) -> Capped<Decimal> {
            self.answer(StripItem::Positions)
        }
    }

    /// The strip for the `items` query parameter, squashed, money from `reads`.
    async fn strip_of(state: &WebState, param: Option<&str>, reads: &Recorded) -> String {
        squash(&strip(state, StripItems::from_param(param), reads).await.render().unwrap())
    }

    const ITEM: &str = "class=\"strip-item\"";
    const SEP: &str = "<span class=\"strip-sep\"></span>";
    const GEAR: &str = "<a class=\"strip-gear\" href=\"/setup#top-bar\" aria-label=\"Customise the top bar\" \
                        title=\"Customise the top bar\"><svg class=\"i sm\"><use href=\"#i-settings\"/></svg></a>";

    /// With no choice saved the strip shows what it always showed, a
    /// separator between each group, and the gear to customise it.
    #[tokio::test]
    async fn the_default_strip_shows_the_items_it_always_showed() {
        let (_env, state) = state_with(legs("0xabc", 2, false));
        let defaults = "engine,feed,heartbeat,ping,live,markets,balance";
        assert_eq!(StripItems::from_param(None), StripItems::from_param(Some(defaults)));
        assert_eq!(strip_default_keys(), defaults.replace(',', " "));
        let Html(strip) = status_strip(State(state.clone())).await;
        let expected = [
            "<div class=\"strip-items\" data-overview-summary=\"Engine no wallet\">",
            "<span class=\"strip-item\" title=\"Trading engine\"><span class=\"dot idle\"></span>Engine <b>No wallet</b></span>",
            "<span class=\"strip-item\" title=\"Engine's market data WebSocket\"><span class=\"dot idle\"></span>Feed <b>—</b></span>",
            "<span class=\"strip-item\" title=\"Auth heartbeat to Polymarket (every 5s)\"><span class=\"dot idle\"></span>Heartbeat <b>—</b></span>",
            "<span class=\"strip-item\" data-label=\"Ping\" title=\"Time for Polymarket to answer the engine's heartbeat (how fast orders and cancels reach it)\"><span class=\"dot idle\"></span><b class=\"num\">—</b></span>",
            SEP,
            "<span class=\"strip-item\">Live orders <b class=\"num\">0</b></span>",
            "<span class=\"strip-item\">Markets <b class=\"num\">1</b></span>",
            SEP,
            "<span class=\"strip-item\" title=\"Spendable pUSD in your Polymarket wallet\">Balance <b class=\"num\">—</b></span>",
            GEAR,
            "</div>",
        ]
        .join(" ");
        assert_eq!(squash(&strip), expected);
    }

    /// Each item can be the only one: no separator, just it and the gear.
    #[tokio::test]
    async fn each_item_shows_on_its_own() {
        let (_env, state) = state_with(legs("0xabc", 2, false));
        for (item, text) in [
            (StripItem::Engine, "Engine <b>No wallet</b>"),
            (StripItem::Feed, "Feed <b>—</b>"),
            (StripItem::Heartbeat, "Heartbeat <b>—</b>"),
            (StripItem::Ping, "data-label=\"Ping\""),
            (StripItem::Live, "Live orders <b class=\"num\">0</b>"),
            (StripItem::Markets, "Markets <b class=\"num\">1</b>"),
            (StripItem::Paused, "Paused <b class=\"num\">0</b>"),
            (StripItem::Expired, "Expired <b class=\"num\">0</b>"),
            (StripItem::Balance, "Balance <b class=\"num\">$12.50</b>"),
            (StripItem::Resting, "In orders <b class=\"num\">$0.00</b>"),
            (StripItem::Today, "Rewards today <b class=\"num\">$12.50</b>"),
            (StripItem::Yesterday, "Yesterday <b class=\"num\">$12.50</b>"),
            (StripItem::Positions, "Positions <b class=\"num\">$12.50</b>"),
        ] {
            let strip = strip_of(&state, Some(item.key()), &Recorded::default()).await;
            assert_eq!(strip.matches(ITEM).count(), 1, "{item:?}: {strip}");
            assert!(strip.contains(text), "{item:?}: {strip}");
            assert!(!strip.contains(SEP), "{item:?}: {strip}");
            assert!(strip.contains(GEAR), "{item:?}: {strip}");
        }
    }

    /// The parameter is read leniently and the order is always the strip's:
    /// empty shows nothing but the gear, unknown keys are skipped, repeats
    /// count once, and the groups keep their separators.
    #[tokio::test]
    async fn the_items_parameter_is_parsed_into_the_strips_order() {
        let (_env, state) = state_with(legs("0xabc", 2, false));
        let strip = strip_of(&state, Some(""), &Recorded::default()).await;
        assert_eq!(strip.matches(ITEM).count(), 0, "{strip}");
        assert!(strip.contains(GEAR) && !strip.contains(SEP), "{strip}");
        assert_eq!(StripItems::from_param(Some("nope,ENGINE,,")), StripItems::from_param(Some("")));
        assert_eq!(StripItems::from_param(Some("feed,feed, feed ")), StripItems::from_param(Some("feed")));

        let strip = strip_of(&state, Some("balance,bogus,engine,live,balance"), &Recorded::default()).await;
        assert_eq!(strip.matches(ITEM).count(), 3, "{strip}");
        let engine = strip.find("Engine <b>").unwrap();
        let live = strip.find("Live orders").unwrap();
        let balance = strip.find("Balance <b").unwrap();
        assert!(engine < live && live < balance, "{strip}");
        assert_eq!(strip.matches(SEP).count(), 2, "{strip}");

        let strip = strip_of(&state, Some("today,engine"), &Recorded::default()).await;
        assert_eq!(strip.matches(SEP).count(), 1, "an empty group in between adds no separator: {strip}");
    }

    /// A hidden money item is never read, so it costs no request to the
    /// chain or Polymarket.
    #[tokio::test]
    async fn hidden_money_items_are_not_read() {
        use StripItem::{Balance, Positions, Today, Yesterday};
        let (_env, state) = state_with(legs("0xabc", 2, false));
        for (param, asked) in [
            (None, vec![Balance]),
            (Some(""), vec![]),
            (Some("engine,feed,resting,live"), vec![]),
            (Some("today"), vec![Today]),
            (Some("positions,yesterday"), vec![Yesterday, Positions]),
            (Some("positions,today,yesterday,balance"), vec![Balance, Today, Yesterday, Positions]),
        ] {
            let reads = Recorded::default();
            strip_of(&state, param, &reads).await;
            assert_eq!(reads.asked(), asked, "{param:?}");
        }
    }

    /// Paused legs show in Markets' "· N legs paused" until they have their
    /// own item.
    #[tokio::test]
    async fn paused_legs_move_from_markets_to_their_own_item() {
        let mut configs = legs("0xabc", 2, false);
        configs[0].paused = true;
        let (_env, state) = state_with(configs);
        let strip = strip_of(&state, Some("markets"), &Recorded::default()).await;
        assert!(
            strip.contains("Markets <b class=\"num\">1</b> <span class=\"faint\">· 1 leg paused</span>"),
            "{strip}"
        );
        let strip = strip_of(&state, Some("markets,paused"), &Recorded::default()).await;
        assert!(strip.contains("Markets <b class=\"num\">1</b></span>"), "{strip}");
        assert!(strip.contains("Paused <b class=\"num\">1</b>") && !strip.contains("leg paused"), "{strip}");
    }

    /// Expired counts legs whose expiry has passed, not markets.
    #[tokio::test]
    async fn expired_counts_the_legs_past_their_expiry() {
        let mut configs = legs("0xabc", 3, false);
        configs.extend(legs("0xdef", 1, false));
        let past = chrono::Utc::now() - chrono::Duration::minutes(1);
        for c in configs.iter_mut().take(3) {
            c.expires_at = past;
        }
        configs[1].condition_id = "0xdef".into();
        let (_env, state) = state_with(configs);
        let strip = strip_of(&state, Some("expired"), &Recorded::default()).await;
        assert!(strip.contains("Expired <b class=\"num\">3</b>"), "{strip}");
    }

    /// The strip looks again soon only for a shown item still on its way.
    #[tokio::test]
    async fn the_strip_looks_again_soon_only_for_a_shown_item_on_its_way() {
        const REPOLL: &str = "hx-get=\"/status/strip\" hx-trigger=\"load delay:2s\"";
        let (_env, state) = state_with(legs("0xabc", 2, false));
        for item in [StripItem::Balance, StripItem::Today, StripItem::Yesterday, StripItem::Positions] {
            let reads = Recorded { pending: Some(item), ..Recorded::default() };
            let strip = strip_of(&state, Some(item.key()), &reads).await;
            assert!(strip.contains(REPOLL), "{item:?} shown and waiting: {strip}");
            let others = StripItem::ALL.into_iter().filter(|i| *i != item).map(StripItem::key).collect::<Vec<_>>();
            let reads = Recorded { pending: Some(item), ..Recorded::default() };
            let strip = strip_of(&state, Some(&others.join(",")), &reads).await;
            assert!(!strip.contains(REPOLL), "{item:?} hidden: {strip}");
        }
    }

    /// The strip's money items read the Overview tiles' caches and show what
    /// the tiles show.
    #[tokio::test]
    async fn money_items_show_what_the_overview_tiles_show() {
        use rust_decimal_macros::dec;

        let (_env, state) = state_with(legs("0xabc", 2, false));
        let wallet = "0x0000000000000000000000000000000000000000";
        state.set_wallet_address(Some(wallet.into()));
        seed_balance(&state, wallet, dec!(4589.09));
        state.caches.value.put(wallet, dec!(310.456));
        state.caches.reward_payouts.put(wallet, vec![]);
        let zero = format!("0x{}", "0".repeat(40));
        let earning = serde_json::from_value(serde_json::json!({
            "condition_id": format!("0x{}", "1".repeat(64)),
            "question": "Q", "market_slug": "m", "event_slug": "e", "image": "",
            "rewards_max_spread": "3", "rewards_min_size": "50", "market_competitiveness": "1",
            "maker_address": zero, "earning_percentage": "1.5",
            "earnings": [{ "asset_address": zero, "earnings": dec!(12.475), "asset_rate": "1" }],
        }))
        .unwrap();
        state.caches.reward_markets.put(&super::super::rewards::today_key(), Arc::new(vec![earning]));
        let Html(strip) = status_strip_chosen(
            State(state.clone()),
            Query(vec![("items".into(), "balance,resting,today,yesterday,positions".into())]),
        )
        .await;
        let strip = squash(&strip);
        let Html(kpis) = super::super::dashboard::overview_kpis(State(state.clone())).await;
        let kpis = squash(&kpis);
        for (label, tile, value) in [
            ("Balance", "Available balance</div> <div class=\"v\">", "$4,589.09"),
            ("In orders", "Resting in orders</div> <div class=\"v\">", "$0.00"),
            ("Rewards today", "Rewards today</div> <div class=\"v pos\">", "$12.48"),
            ("Positions", "Positions value</div> <div class=\"v\">", "$310.46"),
        ] {
            assert!(kpis.contains(&format!("{tile}{value}</div>")), "{label}: {kpis}");
            assert!(strip.contains(&format!("{label} <b class=\"num\">{value}</b>")), "{label}: {strip}");
        }
        assert!(strip.contains("Yesterday <b class=\"num\">$0.00</b>"), "{strip}");
        assert!(!strip.contains("data-pf-repoll"), "every value is cached: {strip}");
    }
}

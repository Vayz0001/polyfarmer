//! The app shell every page shares (`base.html`): nav state, CSRF token for
//! shell-level actions, and the live status strip (engine phase, market WS,
//! heartbeat, live orders, pUSD balance).

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use askama::Template;
use axum::extract::State;
use axum::response::Html;
use rust_decimal::Decimal;
use tower_sessions::Session;

use crate::cache::{Capped, TtlCache};
use crate::types::{EnginePhase, OrderStatus};

use super::auth::csrf_token;
use super::dashboard::usd_exact;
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
    "<p>Something went wrong rendering this page. Check the bot's log.</p>".to_string()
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
    }
}

/// pUSD balance of the **Polymarket wallet** (the funder address you trade
/// from — not the signer/EOA key's own address), stale-while-revalidate so it
/// never blocks a render. Read on-chain (`balanceOf`); the CLOB's cached view is
/// only a fallback if every RPC fails. `None` until a read lands, and while the
/// last one is too old to show (after hours with nothing reading it).
pub async fn balance_swr(state: &WebState) -> Option<Decimal> {
    balance_read(state).await.value()
}

/// [`balance_swr`], saying whether a balance is on its way when there is none
/// to show (see [`Capped`]).
pub(super) async fn balance_read(state: &WebState) -> Capped<Decimal> {
    let Some(wallet) = state.wallet_address().and_then(|w| w.parse::<alloy::primitives::Address>().ok()) else {
        return Capped::Unavailable;
    };
    let rpc = state.polygon_rpc_url.clone();
    let executor = state.engine_handle.get().await.map(|(e, _)| e);
    balance_from(&state.caches.balance, move || async move {
        match crate::wallet_detect::pusd_balance(wallet, rpc.as_deref()).await {
            Ok(v) => Ok(v),
            Err(e) => match executor {
                Some(ex) => tokio::time::timeout(Duration::from_secs(8), ex.collateral_balance())
                    .await
                    .map_err(|_| eyre::eyre!("timeout"))
                    .and_then(|r| r),
                None => Err(e),
            },
        }
    })
}

/// [`balance_read`] from `cache`, reading the balance with `fetch`.
fn balance_from<F, Fut>(cache: &Arc<TtlCache<Decimal>>, fetch: F) -> Capped<Decimal>
where
    F: FnOnce() -> Fut + Send + 'static,
    Fut: Future<Output = eyre::Result<Decimal>> + Send + 'static,
{
    cache.get_swr_capped("balance", fetch)
}

#[derive(Template)]
#[template(path = "_status_strip.html")]
struct StatusStripTemplate {
    st: EngineStatus,
    balance: Option<String>,
    /// The balance shows "—" while a new one is on its way: look again soon
    /// rather than at the next 10 s poll.
    repoll: bool,
}

/// GET /status/strip — the shell's live status bar (refreshed on state events).
pub async fn status_strip(State(state): State<WebState>) -> Html<String> {
    let st = engine_status(&state).await;
    let balance = balance_read(&state).await;
    render(&StatusStripTemplate { st, repoll: balance.is_pending(), balance: balance.value().map(usd_exact) })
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
            state.caches.balance.put("balance", amount);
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
            state.caches.balance.put("balance", amount);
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
        cache.put_at("balance", dec!(1.25), long_ago());
        assert_eq!(balance_from(&cache, || async { Ok(dec!(3.5)) }), Capped::Pending);
        settle().await;
        assert_eq!(balance_from(&cache, not_asked), Capped::Value(dec!(3.5)));
        cache.put_at("balance", dec!(1.25), long_ago());
        let failing = || async { Err(eyre::eyre!("every RPC is down")) };
        assert_eq!(balance_from(&cache, failing), Capped::Pending);
        settle().await;
        let failing = || async { Err(eyre::eyre!("every RPC is down")) };
        assert_eq!(balance_from(&cache, failing), Capped::Unavailable);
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
        state.caches.balance.put_at("balance", dec!(1.25), std::time::Instant::now().checked_sub(ttl * 5).unwrap());
        // A read that never answers holds the balance's one refresh slot, so
        // the strip starts no real (network) read of its own.
        let never = std::future::pending::<eyre::Result<Decimal>>;
        assert_eq!(balance_from(&state.caches.balance, never), Capped::Pending);
        let Some(Html(strip)) = status_strip(State(state.clone())).now_or_never() else {
            panic!("the strip waited for the balance read");
        };
        let strip = squash(&strip);
        assert!(strip.contains("Markets <b class=\"num\">1</b>"), "{strip}");
        assert!(strip.contains("Balance <b class=\"num\">—</b>"), "{strip}");
        assert!(strip.contains("hx-get=\"/status/strip\" hx-trigger=\"load delay:2s\""), "{strip}");
    }
}

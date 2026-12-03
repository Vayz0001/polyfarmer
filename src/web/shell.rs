//! The app shell every page shares (`base.html`): nav state, CSRF token for
//! shell-level actions, and the live status strip (engine phase, market WS,
//! heartbeat, live orders, pUSD balance).

use std::time::Duration;

use askama::Template;
use axum::extract::State;
use axum::response::Html;
use tower_sessions::Session;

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
/// only a fallback if every RPC fails. `None` until the first read lands.
pub async fn balance_swr(state: &WebState) -> Option<rust_decimal::Decimal> {
    let wallet: alloy::primitives::Address = state.wallet_address()?.parse().ok()?;
    let rpc = state.polygon_rpc_url.clone();
    let executor = state.engine_handle.get().await.map(|(e, _)| e);
    state.caches.balance.get_swr("balance", move || async move {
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

#[derive(Template)]
#[template(path = "_status_strip.html")]
struct StatusStripTemplate {
    st: EngineStatus,
    balance: Option<String>,
}

/// GET /status/strip — the shell's live status bar (refreshed on state events).
pub async fn status_strip(State(state): State<WebState>) -> Html<String> {
    let st = engine_status(&state).await;
    let balance = balance_swr(&state).await.map(usd_exact);
    render(&StatusStripTemplate { st, balance })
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
}

//! Application orchestration: boots the engine tasks + the web dashboard,
//! then waits for shutdown and cancels open orders.

use crate::config::Config;
use crate::engine::alerts::{count, Alerter, LegAlert};
use crate::engine::executor::{cancel_orders_for_tokens, shutdown_sweep, Executor, PLACE_LIMIT};
use crate::engine::placer::{Bulk, OrderApi};
use crate::engine::ws_manager::AppState;
use crate::engine::{heartbeat, pairing, placer, rewards_left, runner, user_feed, ws_manager, zone_data};
use crate::notify::{DashboardUrl, HttpTransport, Notifications, Transport};
use crate::storage::load_markets;
use crate::types::{AlertKind, EnginePhase, MarketConfig, OrderStatus, WsCommand};
use crate::web::watchlist::Watchlist;

use eyre::Result;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, watch, Notify, RwLock};
use tracing::{error, info, warn};
use tracing_subscriber::filter::{filter_fn, FilterExt as _};
use tracing_subscriber::layer::{Filter, SubscriberExt as _};
use tracing_subscriber::registry::LookupSpan;
use tracing_subscriber::util::SubscriberInitExt as _;
use tracing_subscriber::{EnvFilter, Layer as _};

/// Shutdown: how long placements already in flight may take to land. It covers
/// the executor's `PLACE_LIMIT` for a POST, plus a second to handle the reply:
/// an order Polymarket takes after the final sweep stays on the book.
const SHUTDOWN_SETTLE: Duration = PLACE_LIMIT.saturating_add(Duration::from_secs(1));
/// Shutdown: the limit for cancelling the orders tracked at the stop (while
/// placements land) and for the final sweep.
const SHUTDOWN_CANCEL_LIMIT: Duration = Duration::from_secs(20);
/// Shutdown: the limit for cancelling the orders that landed during the wait,
/// before the sweep lists anything. More than one cancel attempt (the executor
/// gives each 10 s).
const SHUTDOWN_LANDED_LIMIT: Duration = Duration::from_secs(15);
/// Shutdown, last: the limit for sending the alerts still queued for Discord
/// (the shutdown's own among them). The batch window would otherwise outlast
/// the process.
const SHUTDOWN_NOTIFY_LIMIT: Duration = Duration::from_secs(4);
// 20 + 15 + 20 + 4 stays inside the service's 60 s stop timeout
// (deploy/polyfarmer.service): past it the process is killed before it has swept.
const _: () = {
    let (settle, cancel) = (SHUTDOWN_SETTLE.as_secs(), SHUTDOWN_CANCEL_LIMIT.as_secs());
    let sweep = (if settle > cancel { settle } else { cancel }) + SHUTDOWN_LANDED_LIMIT.as_secs() + cancel;
    assert!(sweep + SHUTDOWN_NOTIFY_LIMIT.as_secs() < 60);
};
/// Shutdown: how long the today rewards sampler may take to end. It follows
/// the same latch, so it has ended long before; waited for alongside the
/// cancels, so it adds nothing to the budget above.
const TODAY_SAMPLER_STOP_LIMIT: Duration = Duration::from_secs(5);
const QUOTE_TIMER_INTERVAL: Duration = Duration::from_secs(30);
const HOURLY_SUMMARY_INTERVAL: Duration = Duration::from_secs(3600);
/// How often the boot task re-checks for a newly-configured wallet (cheap,
/// local file read — fine to be snappy).
const WALLET_POLL: Duration = Duration::from_secs(3);
/// Backoff between auto-retries after a failed engine start (auth/network).
/// Longer than WALLET_POLL so a sustained outage doesn't hammer Polymarket.
const START_RETRY: Duration = Duration::from_secs(10);

/// Keep secrets out of crash dumps: the process holds the decrypted wallet key.
/// No core files, and (on Linux) not dumpable, which also stops other processes
/// of the same user from attaching with ptrace or reading `/proc/<pid>/mem`.
#[cfg(unix)]
// The one place product code needs `unsafe`: these settings exist only as raw libc calls.
#[allow(unsafe_code)]
fn harden_process() {
    let no_core = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
    // SAFETY: plain syscalls with valid arguments; no memory is shared or retained.
    unsafe {
        libc::setrlimit(libc::RLIMIT_CORE, &no_core);
        #[cfg(target_os = "linux")]
        libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0);
    }
}

#[cfg(not(unix))]
fn harden_process() {}

pub async fn run() -> Result<()> {
    harden_process();
    // Listen for SIGTERM / Ctrl+C from the very start, once, for the whole run:
    // a signal that arrives while the bot is busy (signing in, the startup
    // check, spawning tasks) is latched instead of lost.
    let mut shutdown = Shutdown::listen();
    let env = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("polyfarmer=info"));
    tracing_subscriber::registry().with(tracing_subscriber::fmt::layer().with_filter(log_filter(env))).init();

    info!("================================");
    info!("   Polyfarmer starting");
    info!("================================");

    let config = Arc::new(Config::from_env()?);

    let store = Arc::new(crate::creds::CredentialStore::open(config.data_dir.clone())?);
    if let Some(code) = store.setup_code() {
        // Shown here (and saved as <data>/setup.code) because the first-run
        // page requires it: whoever can read this log owns the install.
        info!("┌──────────────────────────────────────────────────────────────");
        info!("│ First run — create your admin password:");
        info!("│   setup code:  {code}");
        info!("│   open:        {}", setup_link(&config.dashboard_bind, &code));
        info!("└──────────────────────────────────────────────────────────────");
    }

    // ── Shared engine state ────────────────────────────────────────────────────
    // Created up-front and shared with the dashboard, so the UI can read live
    // markets/orders even before the wallet is configured (engine idle until then).
    let mut initial_configs = load_markets(&config.markets_file)?;
    info!("Loaded {} market configs", initial_configs.len());
    match crate::storage::adopt_legacy_expiries(&config.markets_file, &mut initial_configs, chrono::Utc::now()) {
        Ok(0) => {}
        Ok(n) => info!("First start with told-once expiries: {n} leg(s) already expired marked told, no alert"),
        Err(e) => error!("One-time marking of expired legs failed (retried next start): {e:#}"),
    }
    // Before the dashboard or any task starts: the bot never runs with other
    // reward-zone switches than the owner's, nor saves over a file it can't read.
    let zone_on = load_zone_switches(&config.markets_file, &config.alerts_file, &initial_configs)?;
    // One leg at a time, to pair each alert with its leg's market.
    let load_alerts: Vec<_> = initial_configs
        .iter()
        .flat_map(|c| paused_on_load(std::slice::from_ref(c)).into_iter().map(move |msg| (LegAlert::from(c), msg)))
        .collect();
    let farmed_markets: HashSet<String> = initial_configs.iter().map(|c| c.condition_id.to_lowercase()).collect();
    let state = Arc::new(RwLock::new({
        let mut s = AppState::new(config.markets_file.clone());
        s.zone_fallback = zone_on;
        for cfg in &initial_configs {
            s.order_status.insert(cfg.id.clone(), OrderStatus::Idle);
        }
        s.configs = initial_configs;
        s
    }));

    // Live alert fan-out: engine publishes here, the Activity feed's SSE
    // endpoint subscribes. Buffered so a briefly-slow client doesn't block.
    let (alert_tx, _) = tokio::sync::broadcast::channel::<crate::types::Alert>(256);
    let notifications = start_notifications(config.data_dir.clone(), &config.dashboard_bind);
    let alerter =
        Arc::new(Alerter::new(&config.alerts_file, alert_tx.clone()).with_notifications(notifications.clone()));
    if let Some(problem) = notifications.unreadable() {
        // Not fatal: the bot trades as before, with notifications off.
        error!("{problem}");
        alerter.error(AlertKind::Engine, None, problem);
    }
    for (leg, message) in load_alerts {
        let prefix = format!("Paused on load: {} ({}): ", leg.label, leg.side());
        let detail = message.strip_prefix(&prefix).unwrap_or(&message).to_owned();
        leg.emit(&alerter, crate::types::AlertLevel::Warn, AlertKind::Paused, "Paused on load", detail, message);
    }
    match forget_unfarmed_alerts(&notifications, farmed_markets).await {
        Ok(0) => {}
        Ok(n) => info!("Discord alerts forgotten for {n} markets no leg farms"),
        Err(e) => {
            error!("{e}");
            alerter.warn(AlertKind::Engine, None, e);
        }
    }

    // Lets the dashboard poke the quote loop to re-evaluate immediately (e.g.
    // right after a resume) instead of waiting for the next tick.
    let quote_nudge = Arc::new(tokio::sync::Notify::new());

    // ── Spawn: web dashboard (reachable even before the wallet is configured) ──
    // Returns a handle the boot task awaits, so configuring a wallet in the
    // dashboard starts the engine immediately — no restart on first run.
    let (wallet_ready, engine_handle, today_sampler) = {
        let web_state = crate::web::WebState::with_config(
            Arc::clone(&store),
            Arc::clone(&state),
            config.polygon_rpc_url.clone(),
            alert_tx.clone(),
            config.alerts_file.clone(),
            Arc::clone(&quote_nudge),
        )
        .with_secure_cookies(config.secure_cookies)
        .with_notifications(notifications.clone())
        .with_watchlist(load_watchlist(&config.markets_file, &config.alerts_file));
        // Show the configured wallet's public address to read-only
        // dashboard lookups (positions / fills) from the start.
        if let Ok(Some(w)) = store.load_wallet() {
            web_state.set_wallet_address(Some(w.proxy_wallet));
        }
        // After the wallet address, as it reads its payouts; and with or
        // without a dashboard, whose caches it shares.
        crate::web::spawn_daily_summary(web_state.clone());
        // The capital held, for the share card's APR: from the same balance
        // read, so after the wallet address too.
        crate::web::capital::spawn_sampler(web_state.clone());
        // Samples nothing until the engine runs; stops with the shutdown latch.
        let today_sampler = crate::web::today_sampler::spawn(&web_state, {
            let mut shutdown = shutdown.clone();
            async move { shutdown.wait().await }
        });
        let bind = config.dashboard_bind.clone();
        match tokio::net::TcpListener::bind(&bind).await {
            Ok(listener) => {
                info!("Dashboard on http://{}", bind);
                for w in crate::config::exposure_warnings(&bind, config.secure_cookies) {
                    warn!("{w}");
                }
                let ready = Arc::clone(&web_state.wallet_ready);
                let handle = web_state.engine_handle.clone();
                crate::web::events::spawn_state_watcher(web_state.clone());
                crate::web::prewarm_browse();
                let svc = crate::web::router(web_state).into_make_service_with_connect_info::<std::net::SocketAddr>();
                tokio::spawn(async move {
                    if let Err(e) = axum::serve(listener, svc).await {
                        error!("Web server error: {}", e);
                    }
                });
                (ready, handle, today_sampler)
            }
            // No dashboard means no way to configure a wallet at runtime; the
            // wait-loop below falls back to its periodic re-check of the file.
            // The engine handle is still shared with the daily summary.
            Err(e) => {
                error!("Failed to bind dashboard on {}: {}", bind, e);
                (Arc::new(tokio::sync::Notify::new()), web_state.engine_handle.clone(), today_sampler)
            }
        }
    };

    // ── Wallet credentials: wait for a wallet, then build the executor. A
    //    failure sets EnginePhase::Error and waits again (re-saving the wallet
    //    retries). The flags keep the log and notifier quiet while waiting.
    let mut waiting_logged = false;
    let mut failure_alerted = false;

    let executor = loop {
        let creds = match store.load_wallet() {
            Ok(Some(c)) => c,
            Ok(None) => {
                set_phase(&state, EnginePhase::AwaitingWallet).await;
                if !waiting_logged {
                    info!("No wallet configured — waiting (configure at http://{})", config.dashboard_bind);
                    waiting_logged = true;
                }
                if wait_or_exit(&wallet_ready, WALLET_POLL, &mut shutdown).await {
                    flush_notifications(&notifications).await;
                    return Ok(());
                }
                continue;
            }
            Err(e) => {
                // A store read error (e.g. corrupt master.key) is not something
                // the user can fix from the dashboard — fail loudly.
                return Err(e.wrap_err("Failed to read wallet store"));
            }
        };

        let proxy_wallet: alloy::primitives::Address = match creds.proxy_wallet.parse() {
            Ok(a) => a,
            Err(_) => {
                error!("Stored proxy wallet is not a valid address — re-enter it in the dashboard");
                if !failure_alerted {
                    alerter.error(
                        AlertKind::Engine,
                        None,
                        "Stored wallet address is invalid — re-enter it in the dashboard.",
                    );
                    failure_alerted = true;
                }
                set_phase(&state, EnginePhase::Error).await;
                if wait_or_exit(&wallet_ready, START_RETRY, &mut shutdown).await {
                    flush_notifications(&notifications).await;
                    return Ok(());
                }
                continue;
            }
        };

        set_phase(&state, EnginePhase::Starting).await;

        let executor = match Executor::new(creds.expose_key(), proxy_wallet, config.polygon_rpc_url.as_deref()).await {
            Ok(e) => Arc::new(e),
            Err(e) => {
                // `{:#}` prints the whole cause chain (DNS, connection, TLS...); the SDK's top-level text
                // alone is just "error sending request".
                let chain = format!("{e:#}");
                error!("Could not authenticate with Polymarket: {chain}");
                if !failure_alerted {
                    let hint = start_failure_hint(&chain);
                    // The terminal is where a newcomer is looking; the dashboard's Activity feed gets it too.
                    warn!("The engine couldn't start. {hint} It keeps retrying.");
                    alerter.error(
                        AlertKind::Engine,
                        None,
                        format!("Wallet saved, but the engine couldn't start. {hint} It keeps retrying."),
                    );
                    failure_alerted = true;
                }
                set_phase(&state, EnginePhase::Error).await;
                if wait_or_exit(&wallet_ready, START_RETRY, &mut shutdown).await {
                    flush_notifications(&notifications).await;
                    return Ok(());
                }
                continue;
            }
        };

        // ── Startup safety: cancel any open orders on tracked markets ─────────
        let startup_tokens: Vec<String> = state.read().await.farmed_tokens();
        if let Err(e) = cancel_orders_for_tokens(&*executor, &startup_tokens).await {
            error!("Startup cancel failed — refusing to trade with potentially open orders: {}", e);
            if !failure_alerted {
                alerter.error(
                    AlertKind::Engine,
                    None,
                    "Engine start aborted: could not clear existing orders. It will keep retrying — check logs.",
                );
                failure_alerted = true;
            }
            set_phase(&state, EnginePhase::Error).await;
            if wait_or_exit(&wallet_ready, START_RETRY, &mut shutdown).await {
                flush_notifications(&notifications).await;
                return Ok(());
            }
            continue;
        }

        break executor;
    };

    set_phase(&state, EnginePhase::Running).await;

    let (ws_cmd_tx, ws_cmd_rx) = mpsc::channel::<WsCommand>(20);
    let (stop_tx, stop_rx) = watch::channel(false);

    // Make the authenticated executor + WS command sender reachable from web
    // handlers (market add/remove/pause, reward reads) — see web/state.rs.
    engine_handle.set(Arc::clone(&executor), ws_cmd_tx.clone(), Arc::clone(&alerter)).await;

    ws_manager::spawn(
        Arc::clone(&state),
        Arc::clone(&executor),
        Arc::clone(&alerter),
        Arc::clone(&quote_nudge),
        ws_cmd_rx,
        stop_rx.clone(),
    );

    // Our own fills, pushed by Polymarket the moment they happen.
    let auth = user_feed::UserAuth::new(executor.client.credentials());
    user_feed::spawn(Arc::clone(&state), Arc::clone(&executor), Arc::clone(&alerter), auth, stop_rx.clone());

    // Reward terms of the markets with the reward-zone fallback on, off the
    // quote path. With the switch off everywhere it reads nothing.
    zone_data::spawn(Arc::clone(&state), Arc::clone(&executor), Arc::clone(&quote_nudge), stop_rx.clone());

    heartbeat::spawn(Arc::clone(&executor), Arc::clone(&alerter), Arc::clone(&state), stop_rx.clone());

    // Tells the owner when a farmed market leaves Polymarket's rewards
    // program (public reads, alert only: nothing is paused or changed).
    match rewards_ended_file(&config.markets_file, &config.alerts_file) {
        Ok(file) => rewards_left::spawn(Arc::clone(&state), Arc::clone(&alerter), file, stop_rx.clone()),
        Err(e) => {
            error!("{e:#}");
            alerter.error(AlertKind::Engine, None, format!("{e:#}"));
        }
    }

    // markets.json needs no poll loop: everything that writes it (web handlers,
    // the engine) updates `AppState` first, and ws_manager re-derives its
    // subscriptions from `AppState.configs` on every (re)connect.

    // ── Spawn: 30s quote timer (fallback re-evaluation) ───────────────────────
    tokio::spawn(quote_loop(
        Arc::clone(&state),
        Arc::clone(&executor),
        Arc::clone(&alerter),
        Arc::clone(&quote_nudge),
        stop_rx.clone(),
    ));

    // ── Spawn: hourly summary ─────────────────────────────────────────────────
    {
        let state2 = Arc::clone(&state);
        let alerter2 = Arc::clone(&alerter);
        let mut stop = stop_rx.clone();

        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(HOURLY_SUMMARY_INTERVAL);
            ticker.tick().await; // skip first immediate tick
            loop {
                tokio::select! {
                    _ = ticker.tick() => {
                        let s = state2.read().await;
                        let active  = s.configs.iter().filter(|c| !c.paused).count();
                        let live    = s.order_status.values()
                            .filter(|s| matches!(s, OrderStatus::Live { .. }))
                            .count();
                        alerter2.info(AlertKind::Summary, None, hourly_summary(active, live));
                    }
                    _ = stop.changed() => {
                        if *stop.borrow() { break; }
                    }
                }
            }
        });
    }

    alerter.info(AlertKind::Engine, None, "Engine started");
    info!("All tasks spawned, bot is running");

    // ── Graceful shutdown: Ctrl+C, SIGTERM, or closing the window on Windows ──
    shutdown.wait().await;
    info!("Shutdown signal received — cancelling bot orders...");
    // Alongside the cancels, so the sampler's wait adds nothing to the stop budget.
    tokio::join!(shut_down(&state, &*executor, &alerter, &stop_tx), stop_today_sampler(today_sampler));
    flush_notifications(&notifications).await;
    info!("Shutdown complete");
    Ok(())
}

/// Discord notifications from `<data_dir>/notify.json`, sending over HTTPS.
/// Without an HTTP client nothing is sent, and the bot runs on.
fn start_notifications(data_dir: PathBuf, dashboard_bind: &str) -> Notifications {
    let transport: Option<Arc<dyn Transport>> = match HttpTransport::new() {
        Ok(http) => Some(Arc::new(http)),
        Err(e) => {
            error!("Discord notifications are off: could not build the HTTP client: {e}");
            None
        }
    };
    let notifications = Notifications::load(data_dir, transport);
    match DashboardUrl::from_bind(dashboard_bind) {
        Some(local) => notifications.with_local_link(local),
        None => notifications,
    }
}

/// Forget the Discord alerts of markets no leg farms, left from before a
/// remove forgot them. Runs before the dashboard starts, so no save races it.
/// Returns how many went; an unreadable file is left alone (already reported).
async fn forget_unfarmed_alerts(notifications: &Notifications, farmed: HashSet<String>) -> Result<usize, String> {
    if notifications.unreadable().is_some() {
        return Ok(0);
    }
    let gone = notifications.settings().markets.keys().filter(|id| !farmed.contains(*id)).count();
    if gone == 0 {
        return Ok(0);
    }
    notifications.update(move |n| n.keep_markets(&farmed)).await?;
    Ok(gone)
}

/// What gets logged: `env` (`RUST_LOG`, or `polyfarmer=info` without it),
/// except the WebSocket library below INFO, whatever `env` says: there it
/// logs each frame it sends, payload included, and the user channel's
/// subscription carries the API secret and passphrase.
fn log_filter<S: tracing::Subscriber + for<'a> LookupSpan<'a>>(env: EnvFilter) -> impl Filter<S> {
    env.and(filter_fn(|meta| {
        let socket = meta.target().starts_with("tungstenite") || meta.target().starts_with("tokio_tungstenite");
        !socket || *meta.level() <= tracing::Level::INFO
    }))
}

/// The shutdown sequence once the signal is in: refuse new placements, stop
/// the engine's tasks, cancel every order tracked while placements in flight
/// land, cancel the ones that landed, sweep every market farmed at the stop or
/// since for any order left, save expiry marks not saved yet, then report.
/// Alerts are written to a file, synchronously, so they come last: a stalled
/// write can hold up the report, never a cancel.
async fn shut_down<A: OrderApi>(state: &RwLock<AppState>, api: &A, alerter: &Alerter, stop_tx: &watch::Sender<bool>) {
    // 1. Refuse new placements, then stop the engine's tasks. The markets
    //    farmed are read in the same step: a leg removed from the dashboard
    //    from here on can't take its market out of the sweep.
    let stop_tokens = {
        let mut s = state.write().await;
        s.stopping = true;
        s.farmed_tokens()
    };
    let _ = stop_tx.send(true);

    // 2. Cancel everything tracked at once: the feed and the quote loop have
    //    stopped, so nothing checks these orders' depth any more. Meanwhile,
    //    let placements already in flight land, so they're cancelled below.
    //    Read after the stop, not with it: a reply's Live write queued behind
    //    the stop is then seen here. Each order's leg is read with it, for a
    //    fill a cancel below may find (`fills`, paused at 5).
    let (tracked, mut owners) = {
        let s = state.read().await;
        (tracked_orders(&s), s.order_owners())
    };
    let (mut problems, mut fills) = (Vec::new(), Vec::new());
    let (mut gone, still_placing) = tokio::join!(
        cancel_tracked(api, &tracked, SHUTDOWN_CANCEL_LIMIT, &mut problems, &mut fills),
        settle_placements(state, SHUTDOWN_SETTLE),
    );
    if still_placing > 0 {
        // The sweep below lists each market once: an order taken after that is left on the book.
        error!(
            "Shutdown: {still_placing} placement(s) still in flight after {}s — an order may land after the final sweep",
            SHUTDOWN_SETTLE.as_secs()
        );
        problems.push(format!(
            "Shutting down with {still_placing} order placement(s) still in progress — an order may land on \
             Polymarket after the engine stops. Check your open orders on Polymarket."
        ));
    }
    // A placement that came back unclear (a timeout, a network error) and wasn't
    // checked clean before the stop: Polymarket may still take its order after
    // the sweep. Once stopping, `placer::reconcile` keeps that mark.
    let unclear = state.read().await.reconcile_tokens.len();
    if unclear > 0 {
        error!("Shutdown: {unclear} market(s) with an unclear placement — its order may land after the final sweep");
        problems.push(format!(
            "Shutting down with {unclear} market(s) where an order placement went unclear — an order may land on \
             Polymarket after the engine stops. Check your open orders on Polymarket."
        ));
    }

    // 3. Cancel the orders that landed during the wait, by id, before the sweep
    //    lists anything: a listing that stalls would use up the sweep's time.
    let landed: Vec<String> = {
        let s = state.read().await;
        for (order_id, config_id) in s.order_owners() {
            owners.entry(order_id).or_insert(config_id);
        }
        tracked_orders(&s).into_iter().filter(|id| !tracked.contains(id)).collect()
    };
    if !landed.is_empty() {
        gone.extend(cancel_tracked(api, &landed, SHUTDOWN_LANDED_LIMIT, &mut problems, &mut fills).await);
    }
    let maybe_open: Vec<String> = tracked.into_iter().chain(landed).filter(|id| !gone.contains(id)).collect();

    // 4. Sweep every market farmed at the stop or now (one added again since
    //    can hold an old order) for any open order missed so far: an orphan,
    //    or one a cancel above didn't confirm. Like the check at startup, except
    //    that an order confirmed gone above isn't cancelled again should a
    //    listing that lags still show it (the answer to that second cancel can
    //    be unclear, and read as an order not cancelled), that an order held at
    //    the stop or landed since and not confirmed gone is cancelled at once,
    //    by id, even if the listing doesn't show it yet, and that the markets
    //    farmed now are listed and cancelled first: a stalled listing of one
    //    removed since can't hold that back.
    let current = state.read().await.farmed_tokens();
    let stop_only: Vec<String> = stop_tokens.into_iter().filter(|token| !current.contains(token)).collect();
    let sweep = shutdown_sweep(api, &current, &stop_only, &maybe_open, &gone, &mut fills);
    match tokio::time::timeout(SHUTDOWN_CANCEL_LIMIT, sweep).await {
        Ok(Ok(())) if still_placing == 0 && unclear == 0 => {
            info!("Shutdown sweep: no open orders left on farmed markets")
        }
        Ok(Ok(())) => warn!(
            "Shutdown sweep: no open orders found, but an order may land after it ({still_placing} placement(s) in \
             flight, {unclear} market(s) unclear)"
        ),
        Ok(Err(e)) => {
            error!("Shutdown sweep failed: {e}");
            problems.push(format!("Shutdown couldn't confirm all orders are gone ({e}) — check Polymarket."));
        }
        Err(_) => {
            error!("Shutdown sweep got no answer within {}s", SHUTDOWN_CANCEL_LIMIT.as_secs());
            problems.push("Shutdown couldn't confirm all orders are gone (no answer) — check Polymarket.".to_string());
        }
    }

    // 5. Expiries told since the quote loop's last save (on the feed): saved
    //    now, after every cancel, as its next pass won't come.
    runner::save_expiry_marks(&mut *state.write().await);

    // 6. Report, once every cancel is out. A leg whose order a cancel above
    //    found filled is paused and saved, even if the sweep ran out of
    //    time: the next start must not quote it.
    alerter.info(AlertKind::Engine, None, "Engine stopping\nCancelling open orders.");
    for problem in problems {
        alerter.error(AlertKind::Engine, None, problem);
    }
    placer::pause_for_fills(state, alerter, &fills, &owners).await;
}

/// A shutdown cancel of the orders `ids`, given up after `limit`. Returns the
/// ones confirmed gone. Orders left unconfirmed are logged and go in `problems`
/// (the report written at the end); a failed or unanswered cancel is logged.
/// Orders found filled go in `fills`.
async fn cancel_tracked<A: OrderApi>(
    api: &A,
    ids: &[String],
    limit: Duration,
    problems: &mut Vec<String>,
    fills: &mut Vec<String>,
) -> Vec<String> {
    match tokio::time::timeout(limit, api.cancel_many(ids)).await {
        Ok(Ok(Bulk { open, filled })) => {
            fills.extend(filled);
            if !open.is_empty() {
                error!("Shutdown: {} order(s) could not be cancelled: {:?}", open.len(), open);
                problems.push(format!(
                    "Shutting down with {} order(s) not confirmed cancelled — check your open orders on Polymarket.",
                    open.len()
                ));
            }
            ids.iter().filter(|id| !open.contains(id)).cloned().collect()
        }
        Ok(Err(e)) => {
            error!("Shutdown cancel failed: {}", e);
            Vec::new()
        }
        Err(_) => {
            error!("Shutdown cancel got no answer within {}s", limit.as_secs());
            Vec::new()
        }
    }
}

/// The orders the legs hold: Live, or Cancelling (that cancel may not have
/// completed).
fn tracked_orders(s: &AppState) -> Vec<String> {
    s.order_status
        .values()
        .filter_map(|status| match status {
            OrderStatus::Live { order_id, .. } | OrderStatus::Cancelling { order_id, .. } => Some(order_id.clone()),
            _ => None,
        })
        .collect()
}

// ── Boot helpers ────────────────────────────────────────────────────────────

/// `path` with its links and `..` resolved as far as it exists (the file,
/// else its folder), so two names for one file compare equal; as given if
/// neither exists.
fn resolved(path: &Path) -> PathBuf {
    if let Ok(p) = std::fs::canonicalize(path) {
        return p;
    }
    let (Some(dir), Some(name)) = (path.parent(), path.file_name()) else { return path.to_path_buf() };
    let dir = if dir.as_os_str().is_empty() { Path::new(".") } else { dir };
    std::fs::canonicalize(dir).map_or_else(|_| path.to_path_buf(), |d| d.join(name))
}

/// The reward-zone switches at startup: zone.json beside the markets file
/// (`zone_data::load_on`). MARKETS_FILE and ALERTS_FILE can name that very
/// file, under that name or another: it is then neither read nor ever
/// written, and startup stops with which setting to change. Logs how many
/// markets have the zone on, only when some do.
fn load_zone_switches(markets_file: &Path, alerts_file: &Path, configs: &[MarketConfig]) -> Result<HashSet<String>> {
    let zone_file = crate::storage::zone_file(markets_file);
    let zone_resolved = resolved(&zone_file);
    for (which, setting, file) in [("markets", "MARKETS_FILE", markets_file), ("alerts", "ALERTS_FILE", alerts_file)] {
        if file == zone_file || resolved(file) == zone_resolved {
            eyre::bail!(
                "The reward-zone switch file {} is the {which} file ({setting}). Move or rename the {which} file and \
                 point {setting} at its new path: the switches are kept in zone.json beside the markets file.",
                zone_file.display()
            );
        }
    }
    let on = zone_data::load_on(&zone_file, configs)?;
    if !on.is_empty() {
        info!("Reward zone on for {} markets", on.len());
    }
    Ok(on)
}

/// Where the reward-program watch keeps the markets it told out of the
/// program (`storage::rewards_ended_file`). MARKETS_FILE and ALERTS_FILE can
/// name that very file, under that name or another: then the error, and the
/// watch doesn't run, as it would write over the legs or the alerts.
fn rewards_ended_file(markets_file: &Path, alerts_file: &Path) -> Result<PathBuf> {
    let file = crate::storage::rewards_ended_file(markets_file);
    let file_resolved = resolved(&file);
    for (which, setting, other) in [("markets", "MARKETS_FILE", markets_file), ("alerts", "ALERTS_FILE", alerts_file)] {
        if other == file || resolved(other) == file_resolved {
            eyre::bail!(
                "The rewards-ended file {} is the {which} file ({setting}), so a market leaving Polymarket's \
                 rewards program won't be told. Move or rename the {which} file and point {setting} at its new path.",
                file.display()
            );
        }
    }
    Ok(file)
}

/// Where the dashboard's watchlist is kept (`storage::watchlist_file`).
/// MARKETS_FILE and ALERTS_FILE can name that very file, under that name or
/// another: then the error, and the watchlist is neither read nor ever
/// written, as a star would write over the legs or the alerts.
fn watchlist_file(markets_file: &Path, alerts_file: &Path) -> Result<PathBuf> {
    let file = crate::storage::watchlist_file(markets_file);
    let file_resolved = resolved(&file);
    for (which, setting, other) in [("markets", "MARKETS_FILE", markets_file), ("alerts", "ALERTS_FILE", alerts_file)] {
        if other == file || resolved(other) == file_resolved {
            eyre::bail!(
                "The watchlist file {} is the {which} file ({setting}), so the watchlist can't be used. Move or \
                 rename the {which} file and point {setting} at its new path.",
                file.display()
            );
        }
    }
    Ok(file)
}

/// The dashboard's watchlist at startup, read once. A file that clashes
/// with the markets or alerts file, or that can't be used, is logged and
/// leaves the watchlist unavailable until the next start (the dashboard
/// says so where it shows it); the bot runs on, as the engine never reads it.
fn load_watchlist(markets_file: &Path, alerts_file: &Path) -> Arc<Watchlist> {
    let watchlist = match watchlist_file(markets_file, alerts_file) {
        Ok(file) => Watchlist::load(file),
        Err(e) => Watchlist::unavailable(format!("{e:#}")),
    };
    if let Some(problem) = watchlist.problem() {
        error!("Watchlist unavailable: {problem}");
    }
    watchlist
}

/// The hourly summary: how many legs are unpaused and how many orders are live.
fn hourly_summary(active: usize, live: usize) -> String {
    format!(
        "Hourly summary: {}, {}",
        count(active, "active leg", "active legs"),
        count(live, "live order", "live orders")
    )
}

/// One Activity alert per leg that `load_markets` paused for an invalid value.
fn paused_on_load(configs: &[crate::types::MarketConfig]) -> Vec<String> {
    configs.iter().filter_map(|c| c.describe_problem()).map(|d| format!("Paused on load: {d}")).collect()
}

/// What to tell the user when signing in to Polymarket fails. `chain` is the full error text.
fn start_failure_hint(chain: &str) -> &'static str {
    if chain.to_ascii_lowercase().contains("certificate") {
        "This is what it usually looks like when your country or ISP blocks Polymarket: the block answers with a \
         certificate that isn't Polymarket's. A VPN or proxy, a company firewall or antivirus software that scans \
         HTTPS can cause the same error. Polyfarmer can't work around a block."
    } else {
        "Usually this is a network problem: check your internet connection and any VPN, proxy or firewall. \
         Polymarket also restricts some regions and may block VPNs."
    }
}

/// Set the engine phase on shared state (brief write lock, released at once).
async fn set_phase(state: &Arc<RwLock<AppState>>, phase: EnginePhase) {
    state.write().await.engine_phase = phase;
}

/// `http://host:port/welcome?code=…` for the startup log. A wildcard bind
/// (`0.0.0.0`) has no usable host, so show `localhost`; on a remote server the
/// owner substitutes the address they reach it by.
pub fn setup_link(bind: &str, code: &str) -> String {
    let host = bind
        .strip_prefix("0.0.0.0")
        .or_else(|| bind.strip_prefix("[::]"))
        .map(|rest| format!("localhost{rest}"))
        .unwrap_or_else(|| bind.to_string());
    format!("http://{host}/welcome?code={code}")
}

/// Resolves on Ctrl+C or whatever else asks the process to stop, so the
/// shutdown path can cancel resting orders first:
/// - Unix: SIGTERM, which `systemctl stop`, `kill` and `docker stop` send.
/// - Windows: Ctrl+Break, closing the console window, logging off and shutting
///   down. tokio holds those events open while we clean up; Windows allows a
///   closing console about 5 seconds, enough to cancel.
///
/// Handling only Ctrl+C meant a service stop, or closing the window on
/// Windows, killed the process with its orders still on Polymarket.
pub async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        match signal(SignalKind::terminate()) {
            Ok(mut term) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = term.recv() => {}
                }
            }
            // Couldn't register SIGTERM — still honour Ctrl+C rather than never exiting.
            Err(_) => {
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    }
    #[cfg(windows)]
    {
        use std::future::pending;
        use tokio::signal::windows;
        // An event that can't be registered just never fires; Ctrl+C still works.
        let ctrl_break = async {
            match windows::ctrl_break() {
                Ok(mut s) => {
                    s.recv().await;
                }
                Err(_) => pending::<()>().await,
            }
        };
        let close = async {
            match windows::ctrl_close() {
                Ok(mut s) => {
                    s.recv().await;
                }
                Err(_) => pending::<()>().await,
            }
        };
        let logoff = async {
            match windows::ctrl_logoff() {
                Ok(mut s) => {
                    s.recv().await;
                }
                Err(_) => pending::<()>().await,
            }
        };
        let os_shutdown = async {
            match windows::ctrl_shutdown() {
                Ok(mut s) => {
                    s.recv().await;
                }
                Err(_) => pending::<()>().await,
            }
        };
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = ctrl_break => {}
            _ = close => {}
            _ = logoff => {}
            _ = os_shutdown => {}
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

/// On every graceful exit, after any exchange cleanup: send what is still
/// queued for Discord (a startup failure's alert, the shutdown's own) instead
/// of losing it with the batch window. Bounded by [`SHUTDOWN_NOTIFY_LIMIT`].
async fn flush_notifications(notifications: &Notifications) {
    if !notifications.flush(SHUTDOWN_NOTIFY_LIMIT).await {
        warn!("Some Discord notifications may not have been sent before shutdown");
    }
}

/// Park until the wallet is (re)configured, a periodic re-check fires, or the
/// process is asked to shut down. Returns `true` when we should exit now.
///
/// The `notified()` arm is the fast path (fires the instant `set_wallet` pings
/// it); the `retry_after` sleep is belt-and-suspenders so a missed notify
/// still self-heals — the caller re-reads the file each loop, so the bot can't
/// silently hang.
async fn wait_or_exit(wallet_ready: &Notify, retry_after: Duration, shutdown: &mut Shutdown) -> bool {
    if shutdown.requested() {
        return true;
    }
    tokio::select! {
        _ = wallet_ready.notified() => false,
        _ = tokio::time::sleep(retry_after) => false,
        _ = shutdown.wait() => {
            info!("Shutdown requested before the engine started");
            true
        }
    }
}

/// Wait for the today sampler, which follows the shutdown latch, to end, so
/// no sample is cut off mid-write; bounded, as shutdown must finish.
async fn stop_today_sampler(sampler: tokio::task::JoinHandle<()>) {
    match tokio::time::timeout(TODAY_SAMPLER_STOP_LIMIT, sampler).await {
        Ok(Ok(())) => {}
        Ok(Err(e)) => warn!("Shutdown: the today rewards sampler ended badly: {e}"),
        Err(_) => {
            warn!("Shutdown: the today rewards sampler didn't stop within {}s", TODAY_SAMPLER_STOP_LIMIT.as_secs())
        }
    }
}

/// A shutdown latch. [`Shutdown::listen`] installs the SIGTERM handler right
/// away and keeps one task waiting for SIGTERM or Ctrl+C for the whole run, so
/// a signal is remembered even when nothing is awaiting it at that moment.
/// (Creating a new handler at each wait could miss one that arrived between
/// waits, and the process would keep trading until it was killed.)
#[derive(Clone)]
pub struct Shutdown(watch::Receiver<bool>);

impl Shutdown {
    pub fn listen() -> Self {
        let (tx, rx) = watch::channel(false);
        #[cfg(unix)]
        let term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();
        tokio::spawn(async move {
            #[cfg(unix)]
            {
                match term {
                    Some(mut term) => {
                        tokio::select! {
                            _ = tokio::signal::ctrl_c() => {}
                            _ = term.recv() => {}
                        }
                    }
                    None => {
                        let _ = tokio::signal::ctrl_c().await;
                    }
                }
            }
            #[cfg(not(unix))]
            shutdown_signal().await;
            let _ = tx.send(true);
        });
        Shutdown(rx)
    }

    /// A shutdown was requested (it stays requested).
    pub fn requested(&self) -> bool {
        *self.0.borrow()
    }

    /// Resolve once a shutdown has been requested (at once if it already was).
    pub async fn wait(&mut self) {
        while !*self.0.borrow_and_update() {
            if self.0.changed().await.is_err() {
                // The listener ended without a signal: nothing more will come.
                std::future::pending::<()>().await;
            }
        }
    }
}

/// Give placements already in flight up to `limit` to land, so their orders
/// are cancelled with the rest instead of left resting after exit. That is
/// every placement call still out, including one whose leg was released
/// meanwhile (paused, expired, removed): it sends nothing if that came before
/// its last check before sending, and otherwise cancels the order it gets back.
/// New ones are refused once `AppState.stopping` is set.
async fn settle_placements(state: &RwLock<AppState>, limit: Duration) -> usize {
    let deadline = tokio::time::Instant::now() + limit;
    loop {
        let in_flight = {
            let s = state.read().await;
            // The runner counts every call it starts; a leg marked Placing still
            // counts too, should one have been claimed without the runner.
            let placing = s.order_status.values().filter(|st| matches!(st, OrderStatus::Placing { .. })).count();
            placing.max(s.placements_in_flight.load(std::sync::atomic::Ordering::SeqCst))
        };
        if in_flight == 0 || tokio::time::Instant::now() >= deadline {
            return in_flight;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

// ── 30s fallback re-evaluation ────────────────────────────────────────────────

/// The quote task: re-evaluates every market on the 30 s timer, whenever
/// something nudges it, when a reward-zone climb is due
/// (`pairing::next_climb_due`) and when a leg expires ([`next_expiry_due`]),
/// until `stop` turns true. The stray-order check of every farmed market
/// runs on the timer only.
async fn quote_loop<A: OrderApi>(
    state: Arc<RwLock<AppState>>,
    api: Arc<A>,
    alerter: Arc<Alerter>,
    nudge: Arc<Notify>,
    mut stop: watch::Receiver<bool>,
) {
    let mut ticker = tokio::time::interval(QUOTE_TIMER_INTERVAL);
    let climb_wake = Arc::clone(&state.read().await.climb_wake);
    // When this loop last decided, on its clock and on the wall clock (for
    // expiries): set before it decides, so every climb due and every expiry
    // passed by then was decided on.
    let mut decided_at = tokio::time::Instant::now();
    let mut decided_wall = chrono::Utc::now();
    loop {
        let due = {
            let s = state.read().await;
            let expiry_due = next_expiry_due(&s, decided_wall, chrono::Utc::now(), tokio::time::Instant::now());
            pairing::next_climb_due(&s, decided_at).into_iter().chain(expiry_due).min()
        };
        tokio::select! {
            _ = ticker.tick() => {
                (decided_at, decided_wall) = (tokio::time::Instant::now(), chrono::Utc::now());
                check_open_orders(&state, &api, &alerter).await;
                evaluate_all_markets(&state, &api, &alerter, &nudge).await;
            }
            // Re-peg confirmed, dashboard resume or edit...: re-evaluate now,
            // don't wait. No open-orders check here: nudges can come in bursts
            // (many legs re-pegging at once) and each check lists every farmed
            // market. The timer's check catches stray orders.
            _ = nudge.notified() => {
                (decided_at, decided_wall) = (tokio::time::Instant::now(), chrono::Utc::now());
                evaluate_all_markets(&state, &api, &alerter, &nudge).await;
            }
            // A climb clock started (on a book update or in a pass here): the
            // next turn waits for it too.
            _ = climb_wake.notified() => {}
            // A climb is due, or a leg expires: decide now, even if the book
            // has gone quiet.
            _ = sleep_until_due(due) => {
                (decided_at, decided_wall) = (tokio::time::Instant::now(), chrono::Utc::now());
                evaluate_all_markets(&state, &api, &alerter, &nudge).await;
            }
            _ = stop.changed() => {
                if *stop.borrow() { break; }
            }
        }
    }
}

/// When the quote loop must next decide for an expiry, on its clock (`at`
/// is `now` there): the earliest expiry after `since`, when it last
/// decided. One that passed since (during that pass, or while the loop
/// woke for something else) is due at once; one by `since` was decided on.
/// An edit nudges the loop, so a changed expiry is waited for from then on.
fn next_expiry_due(
    s: &AppState,
    since: chrono::DateTime<chrono::Utc>,
    now: chrono::DateTime<chrono::Utc>,
    at: tokio::time::Instant,
) -> Option<tokio::time::Instant> {
    let next = s.configs.iter().map(|c| c.expires_at).filter(|t| *t > since).min()?;
    match (next - now).to_std() {
        Ok(ahead) => at.checked_add(ahead),
        Err(_) => Some(at), // passed already
    }
}

/// Sleep until `due`; with none, forever.
async fn sleep_until_due(due: Option<tokio::time::Instant>) {
    match due {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

/// Check every farmed market's open orders against what the legs track, and
/// cancel any stray ones (placer::reconcile; one check per market at a time).
/// One open-orders listing per market.
async fn check_open_orders<A: OrderApi>(state: &Arc<RwLock<AppState>>, api: &Arc<A>, alerter: &Arc<Alerter>) {
    let tokens = state.read().await.farmed_tokens();
    for token in tokens {
        let (api, st, al) = (Arc::clone(api), Arc::clone(state), Arc::clone(alerter));
        tokio::spawn(async move {
            placer::reconcile(&*api, &st, &al, &token).await;
        });
    }
}

async fn evaluate_all_markets<A: OrderApi>(
    state: &Arc<RwLock<AppState>>,
    executor: &Arc<A>,
    alerter: &Arc<Alerter>,
    nudge: &Arc<tokio::sync::Notify>,
) {
    // Retry cancels that have stayed unconfirmed past placer::CANCEL_RETRY_AFTER
    // (a hung or failed HTTP call). The leg is freed only once Polymarket confirms
    // the old order is gone, never on a timer alone.
    let stuck = placer::claim_stuck_cancels(&mut *state.write().await);
    for (config_id, order_id) in stuck {
        warn!("Cancel of order {} unconfirmed for over 30s — retrying", order_id);
        let (exec, st, al, nudge) = (Arc::clone(executor), Arc::clone(state), Arc::clone(alerter), Arc::clone(nudge));
        tokio::spawn(async move {
            // A freed leg quotes again at once, as after a first cancel that
            // confirms (runner::cancel). Why it was cancelled isn't kept, so
            // every freed leg nudges: the nudge only runs this decision pass
            // early, and it holds a paused, expired or one-sided leg.
            if placer::retry_stuck_cancel(&*exec, &st, &al, &config_id, &order_id).await == placer::StuckCancel::Freed {
                nudge.notify_one();
            }
        });
    }

    // Every leg, with Polymarket's two-sided rule applied across each market's
    // legs, carried out by the same runner the book-update path uses.
    let actions = pairing::decide(&mut *state.write().await, |_| true, tokio::time::Instant::now());
    runner::execute(actions, executor, state, alerter, nudge).await;
    runner::tell_waiting_expiries(state, alerter).await;
}

#[cfg(test)]
mod forget_unfarmed_alerts_tests {
    use super::forget_unfarmed_alerts;
    use crate::notify::{MarketToggles, Notifications, NotifySettings};
    use std::collections::HashSet;
    use std::path::PathBuf;

    fn folder() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("pf-forget-unfarmed-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn saved(entries: &[&str]) -> NotifySettings {
        let mut settings = NotifySettings::default();
        for id in entries {
            settings.set_market(id, MarketToggles { pauses: true, ..MarketToggles::default() });
        }
        settings
    }

    #[tokio::test]
    async fn startup_forgets_alerts_of_markets_no_leg_farms() {
        let dir = folder();
        saved(&["0xfarmed", "0xgone1", "0xgone2"]).save(&dir).unwrap();
        let notifications = Notifications::load(dir.clone(), None);
        let farmed: HashSet<String> = ["0xfarmed".to_string()].into();
        assert_eq!(forget_unfarmed_alerts(&notifications, farmed).await, Ok(2));
        let kept = vec!["0xfarmed".to_string()];
        assert_eq!(notifications.settings().markets.into_keys().collect::<Vec<_>>(), kept, "in memory");
        assert_eq!(NotifySettings::load(&dir).unwrap().markets.into_keys().collect::<Vec<_>>(), kept, "on disk");
    }

    #[tokio::test]
    async fn startup_with_only_farmed_alerts_writes_nothing() {
        let dir = folder();
        let notifications = Notifications::load(dir.clone(), None);
        assert_eq!(forget_unfarmed_alerts(&notifications, HashSet::new()).await, Ok(0));
        assert!(!dir.join("notify.json").exists(), "no file is created");
    }

    #[tokio::test]
    async fn startup_leaves_an_unreadable_file_alone() {
        let dir = folder();
        std::fs::write(dir.join("notify.json"), "not json").unwrap();
        let notifications = Notifications::load(dir.clone(), None);
        assert_eq!(forget_unfarmed_alerts(&notifications, HashSet::new()).await, Ok(0));
        assert_eq!(std::fs::read_to_string(dir.join("notify.json")).unwrap(), "not json");
    }
}

#[cfg(test)]
mod rewards_ended_startup_tests {
    use super::rewards_ended_file;
    use std::fs;
    use std::path::PathBuf;

    fn folder() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("pf-ended-start-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn the_usual_layout_keeps_it_beside_markets_json() {
        let dir = folder();
        let file = rewards_ended_file(&dir.join("markets.json"), &dir.join("alerts.json")).unwrap();
        assert_eq!(file, dir.join("rewards_ended.json"));
        let _ = fs::remove_dir_all(&dir);
    }

    /// MARKETS_FILE or ALERTS_FILE naming the file, under its name or
    /// another, is refused (the watch then doesn't run), and nothing is written.
    #[test]
    fn a_markets_or_alerts_file_that_is_the_rewards_ended_file_is_refused() {
        let dir = folder();
        fs::create_dir(dir.join("sub")).unwrap();
        let ended = dir.join("rewards_ended.json");
        let err = format!("{:#}", rewards_ended_file(&ended, &dir.join("alerts.json")).unwrap_err());
        assert!(err.contains(&format!("{} is the markets file (MARKETS_FILE)", ended.display())), "{err}");
        let other_name = dir.join("sub").join("..").join("rewards_ended.json");
        let err = format!("{:#}", rewards_ended_file(&dir.join("markets.json"), &other_name).unwrap_err());
        assert!(err.contains("is the alerts file (ALERTS_FILE)"), "{err}");
        fs::write(&ended, b"alerts\n").unwrap();
        assert!(rewards_ended_file(&dir.join("markets.json"), &other_name).is_err(), "an existing file too");
        assert_eq!(fs::read(&ended).unwrap(), b"alerts\n");
        let _ = fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod watchlist_startup_tests {
    use super::{load_watchlist, watchlist_file};
    use std::fs;
    use std::path::PathBuf;

    fn folder() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("pf-watchlist-start-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn the_usual_layout_keeps_it_beside_markets_json() {
        let dir = folder();
        let (markets, alerts) = (dir.join("markets.json"), dir.join("alerts.json"));
        assert_eq!(watchlist_file(&markets, &alerts).unwrap(), dir.join("watchlist.json"));
        let watchlist = load_watchlist(&markets, &alerts);
        assert_eq!((watchlist.problem(), watchlist.count()), (None, Ok(0)), "no file yet: an empty list");
        assert!(fs::read_dir(&dir).unwrap().next().is_none(), "nothing written");
        let _ = fs::remove_dir_all(&dir);
    }

    /// MARKETS_FILE or ALERTS_FILE naming the file, under its name or
    /// another, is refused: the watchlist is unavailable, says which setting
    /// to change, and the legs or alerts in that file are left as they were.
    #[test]
    fn a_markets_or_alerts_file_that_is_the_watchlist_file_is_refused_and_left_alone() {
        let dir = folder();
        fs::create_dir(dir.join("sub")).unwrap();
        let file = dir.join("watchlist.json");
        let err = format!("{:#}", watchlist_file(&file, &dir.join("alerts.json")).unwrap_err());
        assert!(err.contains(&format!("{} is the markets file (MARKETS_FILE)", file.display())), "{err}");
        assert!(!err.to_ascii_lowercase().contains("delete"), "{err}");
        let other_name = dir.join("sub").join("..").join("watchlist.json");
        let err = format!("{:#}", watchlist_file(&dir.join("markets.json"), &other_name).unwrap_err());
        assert!(err.contains("is the alerts file (ALERTS_FILE)"), "{err}");

        // An existing file too, and one that would read as a watchlist.
        let saved = br#"{"version": 1, "markets": []}"#;
        fs::write(&file, saved).unwrap();
        for (markets, alerts) in [(file.clone(), dir.join("alerts.json")), (dir.join("markets.json"), other_name)] {
            let watchlist = load_watchlist(&markets, &alerts);
            let problem = watchlist.problem().expect("unavailable").to_string();
            assert!(problem.contains("The watchlist file") && problem.contains("_FILE)"), "{problem}");
            assert!(watchlist.list().is_err() && watchlist.count().is_err());
        }
        assert_eq!(fs::read(&file).unwrap(), saved);
        let _ = fs::remove_dir_all(&dir);
    }

    /// A watchlist file that can't be used doesn't stop the bot: the
    /// watchlist is unavailable and the file is left as it was.
    #[test]
    fn a_file_that_cannot_be_used_leaves_the_watchlist_unavailable() {
        let dir = folder();
        fs::write(dir.join("watchlist.json"), b"not json").unwrap();
        let watchlist = load_watchlist(&dir.join("markets.json"), &dir.join("alerts.json"));
        assert!(watchlist.problem().expect("unavailable").to_string().contains("is not a watchlist"));
        assert_eq!(fs::read(dir.join("watchlist.json")).unwrap(), b"not json");
        let _ = fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod zone_startup_tests {
    use super::load_zone_switches;
    use crate::engine::test_support::{leg, Captured};
    use crate::types::MarketConfig;
    use rust_decimal_macros::dec;
    use std::collections::HashSet;
    use std::fs;
    use std::path::{Path, PathBuf};

    const CID: &str = "0x4c325469d9b516ef4e6b8f73a81a12607dec075e3c2fd454f91765aaeafc4760";

    /// A fresh folder of its own.
    fn folder() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("pf-zone-start-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// One leg, on market `CID`.
    fn farmed() -> Vec<MarketConfig> {
        let mut c = leg("a", dec!(0.01));
        c.condition_id = CID.to_string();
        vec![c]
    }

    /// What startup makes of these files: the markets with the zone on, or its error.
    fn start(markets: &Path, alerts: &Path) -> Result<HashSet<String>, String> {
        load_zone_switches(markets, alerts, &farmed()).map_err(|e| format!("{e:#}"))
    }

    /// The error names the clash and never suggests deleting the file: it holds the legs or the alerts.
    fn assert_clash(err: &str, zone: &Path, which: &str) {
        let said = format!("The reward-zone switch file {} is the {which} file", zone.display());
        assert!(err.contains(&said), "{err}");
        assert!(!err.to_ascii_lowercase().contains("delete"), "{err}");
    }

    /// MARKETS_FILE or ALERTS_FILE can name the switches' own file, zone.json
    /// beside the markets file: startup stops before reading it, says which
    /// setting clashes, and leaves the file exactly as it was.
    #[test]
    fn a_zone_file_that_is_the_markets_or_alerts_file_stops_startup_and_is_left_alone() {
        let dir = folder();
        let legs = br#"[{"id": "a", "condition_id": "0xabc"}]"#;
        let markets = dir.join("zone.json");
        fs::write(&markets, legs).unwrap();
        let err = start(&markets, &dir.join("alerts.json")).unwrap_err();
        assert_clash(&err, &markets, "markets");
        assert_eq!(fs::read(&markets).unwrap(), legs);
        let _ = fs::remove_dir_all(&dir);

        let dir = folder();
        let alert = b"{\"level\": \"info\", \"message\": \"hello\"}\n";
        let (markets, alerts) = (dir.join("markets.json"), dir.join("zone.json"));
        fs::write(&markets, legs).unwrap();
        fs::write(&alerts, alert).unwrap();
        let err = start(&markets, &alerts).unwrap_err();
        assert_clash(&err, &alerts, "alerts");
        assert_eq!((fs::read(&markets).unwrap(), fs::read(&alerts).unwrap()), (legs.to_vec(), alert.to_vec()));
        let _ = fs::remove_dir_all(&dir);
    }

    /// Another name for the same file clashes too, whether the alerts file
    /// exists yet or not (the alerter creates it at its first alert).
    #[test]
    fn another_name_for_the_zone_file_clashes_too() {
        let dir = folder();
        fs::create_dir(dir.join("sub")).unwrap();
        let (markets, alerts) = (dir.join("markets.json"), dir.join("sub").join("..").join("zone.json"));
        let err = start(&markets, &alerts).unwrap_err();
        assert_clash(&err, &dir.join("zone.json"), "alerts");
        assert!(!alerts.exists(), "nothing written");
        fs::write(&alerts, b"alerts\n").unwrap();
        let err = start(&markets, &alerts).unwrap_err();
        assert_clash(&err, &dir.join("zone.json"), "alerts");
        assert_eq!(fs::read(&alerts).unwrap(), b"alerts\n");
        let _ = fs::remove_dir_all(&dir);
    }

    /// The usual layout loads, and says how many markets have the zone on
    /// only when some do: without zone.json, startup logs nothing new.
    #[test]
    fn the_usual_layout_loads_and_logs_the_markets_on_only_when_there_are_some() {
        let dir = folder();
        let (markets, alerts) = (dir.join("markets.json"), dir.join("alerts.json"));
        fs::write(&markets, b"[]").unwrap();
        fs::write(&alerts, b"").unwrap();
        let log = Captured::default();
        {
            let _logger = log.install();
            assert_eq!(start(&markets, &alerts), Ok(HashSet::new()));
        }
        assert!(!log.text().contains("Reward zone"), "{}", log.text());
        fs::write(dir.join("zone.json"), format!("[\"{CID}\"]\n")).unwrap();
        {
            let _logger = log.install();
            assert_eq!(start(&markets, &alerts), Ok(HashSet::from([CID.to_string()])));
        }
        assert!(log.text().contains("Reward zone on for 1 markets"), "{}", log.text());
        let _ = fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod link_tests {
    use super::setup_link;

    #[test]
    fn setup_link_uses_a_reachable_host() {
        assert_eq!(setup_link("127.0.0.1:8080", "abcd-efgh"), "http://127.0.0.1:8080/welcome?code=abcd-efgh");
        assert_eq!(setup_link("0.0.0.0:8080", "abcd-efgh"), "http://localhost:8080/welcome?code=abcd-efgh");
    }
}

#[cfg(test)]
mod hourly_summary_tests {
    /// Legs and orders are counted in the right number: none, one, several.
    #[test]
    fn the_hourly_summary_counts_legs_and_orders() {
        let cases = [
            (0, 0, "Hourly summary: 0 active legs, 0 live orders"),
            (1, 1, "Hourly summary: 1 active leg, 1 live order"),
            (2, 2, "Hourly summary: 2 active legs, 2 live orders"),
            (1, 0, "Hourly summary: 1 active leg, 0 live orders"),
            (2, 1, "Hourly summary: 2 active legs, 1 live order"),
        ];
        for (active, live, expected) in cases {
            assert_eq!(super::hourly_summary(active, live), expected);
        }
    }
}

#[cfg(test)]
mod load_alert_tests {
    use crate::engine::test_support::leg;
    use rust_decimal_macros::dec;

    /// Each leg loaded paused for an invalid value gets an Activity alert that
    /// names it and says how to fix it; valid legs get none.
    #[test]
    fn each_leg_paused_on_load_gets_an_alert() {
        let mut bad_distance = leg("a", dec!(0.01));
        bad_distance.label = "Le Pen".into();
        bad_distance.token_label = "YES".into();
        bad_distance.distance = dec!(0);
        let mut no_token = bad_distance.clone();
        no_token.token_id = String::new();
        no_token.token_label = "NO".into();
        let mut bad_size = leg("s", dec!(0.01));
        bad_size.order_size = dec!(0);
        let mut bad_depth = leg("d", dec!(0.01));
        bad_depth.min_depth_between = dec!(-1);
        // Edit has no tick size field: remove, not edit.
        let bad_tick = leg("t", dec!(0));
        // The first problem shown is one Edit fixes, but the tick still needs a remove.
        let mut bad_distance_and_tick = leg("dt", dec!(0));
        bad_distance_and_tick.distance = dec!(0);
        let configs =
            [leg("ok", dec!(0.01)), bad_distance, no_token, bad_size, bad_depth, bad_tick, bad_distance_and_tick];
        assert_eq!(
            super::paused_on_load(&configs),
            [
                "Paused on load: Le Pen (YES): distance must be > 0, got 0. Fix it in Edit, or remove it.",
                "Paused on load: Le Pen (NO): token_id is empty. Remove it and add the market again.",
                "Paused on load: leg s (Yes): order_size must be > 0, got 0. Fix it in Edit, or remove it.",
                "Paused on load: leg d (Yes): min_depth_between must be >= 0, got -1. Fix it in Edit, or remove it.",
                "Paused on load: leg t (Yes): tick_size must be > 0, got 0. Remove it and add the market again.",
                "Paused on load: leg dt (Yes): distance must be > 0, got 0. Remove it and add the market again.",
            ]
        );
        assert!(super::paused_on_load(&[leg("ok", dec!(0.01))]).is_empty());
    }
}

#[cfg(test)]
mod log_tests {
    use std::sync::{Arc, Mutex};

    use tracing_subscriber::layer::SubscriberExt as _;
    use tracing_subscriber::{EnvFilter, Layer as _};

    /// Collects what the logger writes.
    #[derive(Clone, Default)]
    struct Captured(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for Captured {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// The WebSocket library logs each frame it sends, payload included,
    /// below INFO; the user channel's subscription carries the API secret.
    /// Even with RUST_LOG=trace none of that is logged; the rest follows
    /// RUST_LOG.
    #[test]
    fn websocket_frames_are_never_logged_whatever_rust_log_says() {
        let out = Captured::default();
        let writer = out.clone();
        let layer = tracing_subscriber::fmt::layer().with_ansi(false).with_writer(move || writer.clone());
        let logger = tracing_subscriber::registry().with(layer.with_filter(super::log_filter(EnvFilter::new("trace"))));
        tracing::subscriber::with_default(logger, || {
            tracing::trace!(target: "tungstenite::protocol", "Sending frame: secret-in-a-frame");
            tracing::debug!(target: "tokio_tungstenite::compat", "debug-of-the-socket");
            tracing::info!(target: "tungstenite::protocol", "info-of-the-socket");
            tracing::trace!(target: "polyfarmer::engine::user_feed", "our-own-trace");
        });
        let logged = String::from_utf8(out.0.lock().unwrap().clone()).unwrap();
        assert!(!logged.contains("secret-in-a-frame") && !logged.contains("debug-of-the-socket"), "{logged}");
        assert!(logged.contains("info-of-the-socket") && logged.contains("our-own-trace"), "{logged}");
    }
}

#[cfg(all(test, unix))]
// Tests raise SIGTERM and read process limits through libc.
#[allow(unsafe_code)]
mod tests {
    use super::{AppState, OrderStatus, RwLock};
    use std::time::Duration;

    #[test]
    fn start_failure_hints_distinguish_certificate_errors_from_other_network_problems() {
        let cert = "Internal: error sending request: client error (Connect): invalid peer certificate: NotValidForName";
        let hint = super::start_failure_hint(cert);
        assert!(
            hint.contains("country or ISP blocks Polymarket") && hint.contains("certificate that isn't Polymarket's")
        );
        let other = "Internal: error sending request for url (https://clob.polymarket.com/auth/api-key)";
        let hint = super::start_failure_hint(other);
        assert!(hint.contains("network problem") && hint.contains("VPN") && hint.contains("restricts some regions"));
    }

    /// A SIGTERM (what a service stop sends) must wake `shutdown_signal`, so the
    /// existing cancel-open-orders shutdown path runs instead of the process
    /// dying with orders still resting.
    #[tokio::test]
    async fn sigterm_triggers_graceful_shutdown() {
        // `listen` installs the SIGTERM handler before returning, so raising it
        // now can't hit the default action (which would kill the test binary).
        let mut shutdown = super::Shutdown::listen();
        assert!(!shutdown.requested());
        // SAFETY: raising a signal in our own process; tokio's handler consumes it.
        assert_eq!(unsafe { libc::raise(libc::SIGTERM) }, 0);
        tokio::time::timeout(Duration::from_secs(3), shutdown.wait()).await.expect("SIGTERM latches the shutdown");
        // Latched: later waits (the next startup retry, the main wait) see it at once.
        assert!(shutdown.requested());
        tokio::time::timeout(Duration::from_millis(100), shutdown.wait()).await.expect("already requested");
    }

    /// Shutdown waits a bounded time for placements in flight, so their orders
    /// are cancelled with the rest — and never waits longer than the limit.
    #[tokio::test(start_paused = true)]
    async fn shutdown_lets_placements_in_flight_land_but_never_waits_forever() {
        let state = RwLock::new(AppState::new(std::path::PathBuf::from("unused.json")));
        assert_eq!(super::settle_placements(&state, Duration::from_secs(5)).await, 0, "nothing to wait for");
        state
            .write()
            .await
            .order_status
            .insert("a".into(), OrderStatus::Placing { price: rust_decimal_macros::dec!(0.3) });
        // Stuck: gives up at the limit and reports it.
        assert_eq!(super::settle_placements(&state, Duration::from_secs(5)).await, 1);
    }

    /// A leg paused (or expired, removed, auto-paused) while its placement is
    /// out has that placement called off, but the call still gets an order
    /// back and cancels it. Before, shutdown only waited for legs marked Placing: it
    /// moved on at once, and the order could land after the final sweep and be
    /// left resting. It waits for the call itself.
    #[tokio::test(start_paused = true)]
    async fn shutdown_waits_for_a_placement_whose_leg_was_released_meanwhile() {
        use crate::engine::test_support::{env, leg, Fake, TOKEN};
        use crate::engine::{pairing::Decision, placer, quoter::QuoteAction, runner};
        use rust_decimal_macros::dec;
        use std::sync::Arc;
        let e = env(vec![leg("a", dec!(0.01))]);
        {
            // Best bid 23¢ with $690 of other bids: the leg quotes 20¢.
            let mut book = crate::engine::orderbook::TokenBook {
                best_bid: Some(dec!(0.23)),
                best_ask: Some(dec!(0.24)),
                ..Default::default()
            };
            book.bids.insert(dec!(0.23), dec!(3000));
            e.state.write().await.books.insert(TOKEN.into(), book);
        }
        let api = Fake::new(dec!(0.01), dec!(0.01));
        let answer = Arc::new(tokio::sync::Notify::new());
        *api.place_gate.lock().unwrap() = Some(Arc::clone(&answer)); // Polymarket is slow to answer
        let place = Decision {
            config_id: "a".into(),
            action: QuoteAction::Place { price: dec!(0.2) },
            token_id: TOKEN.into(),
            tick_size: dec!(0.01),
        };
        runner::execute(vec![place], &api, &e.state, &e.alerter, &Arc::new(tokio::sync::Notify::new())).await;
        tokio::time::sleep(Duration::from_millis(10)).await; // the call reaches Polymarket; its answer is held
        assert_eq!(*api.placed.lock().unwrap(), vec![dec!(0.2)], "the order is out");
        // Paused from the dashboard while the call is out: the placement is called off.
        {
            let mut s = e.state.write().await;
            s.configs[0].paused = true;
            assert_eq!(placer::settle_unplaced(&mut s, "a"), None);
            assert_eq!(s.order_status.get("a"), Some(&OrderStatus::Placing { price: dec!(0.2) }));
            s.stopping = true;
        }

        let state = Arc::clone(&e.state);
        let settle = tokio::spawn(async move { super::settle_placements(&state, Duration::from_secs(5)).await });
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(!settle.is_finished(), "waits for the placement call still out");
        answer.notify_one(); // the order lands
        assert_eq!(settle.await.unwrap(), 0, "done within the limit");
        assert_eq!(*api.placed.lock().unwrap(), vec![dec!(0.2)]);
        assert_eq!(*api.cancelled.lock().unwrap(), vec!["0xorder".to_string()], "the order it got back is cancelled");
    }

    /// Core dumps (which would contain the decrypted wallet key) are disabled and,
    /// on Linux, the process is marked non-dumpable.
    #[cfg(target_os = "linux")]
    #[test]
    fn harden_process_disables_core_dumps_and_ptrace() {
        super::harden_process();
        // SAFETY: read-only queries about our own process.
        unsafe {
            assert_eq!(libc::prctl(libc::PR_GET_DUMPABLE, 0, 0, 0, 0), 0);
            let mut lim = libc::rlimit { rlim_cur: 1, rlim_max: 1 };
            assert_eq!(libc::getrlimit(libc::RLIMIT_CORE, &mut lim), 0);
            assert_eq!((lim.rlim_cur, lim.rlim_max), (0, 0));
        }
    }
}

#[cfg(test)]
mod quote_loop_tests {
    use crate::engine::orderbook::TokenBook;
    use crate::engine::pairing::{self, Decision};
    use crate::engine::placer::{Bulk, Fate, OrderApi};
    use crate::engine::quoter::{CancelReason, QuoteAction};
    use crate::engine::runner;
    use crate::engine::test_support::{env, leg, Env, Fake, TOKEN};
    use crate::types::OrderStatus;
    use eyre::Result;
    use rust_decimal::Decimal;
    use rust_decimal_macros::dec;
    use std::collections::HashMap;
    use std::future::Future;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;
    use tokio::sync::{watch, Notify};
    use tokio::task::JoinHandle;

    const OTHER_TOKEN: &str = "other-token";

    /// The fake exchange, counting how often each market's open orders are listed.
    struct Counting {
        fake: Arc<Fake>,
        listings: Mutex<HashMap<String, u32>>,
    }

    impl Counting {
        fn listings(&self, token: &str) -> u32 {
            self.listings.lock().unwrap().get(token).copied().unwrap_or(0)
        }
    }

    impl OrderApi for Counting {
        fn sdk_tick(&self, t: &str) -> impl Future<Output = Result<Decimal>> + Send {
            self.fake.sdk_tick(t)
        }
        fn refresh_tick(&self, t: &str) -> impl Future<Output = Result<Decimal>> + Send {
            self.fake.refresh_tick(t)
        }
        fn place_buy(&self, t: &str, price: Decimal, shares: Decimal) -> impl Future<Output = Result<String>> + Send {
            self.fake.place_buy(t, price, shares)
        }
        fn cancel(&self, o: &str) -> impl Future<Output = Result<Fate>> + Send {
            self.fake.cancel(o)
        }
        fn cancel_verified(&self, o: &str) -> impl Future<Output = Result<Fate>> + Send {
            self.fake.cancel_verified(o)
        }
        fn order_gone(&self, o: &str) -> impl Future<Output = Result<Fate>> + Send {
            self.fake.order_gone(o)
        }
        fn open_orders(&self, t: &str) -> impl Future<Output = Result<Vec<String>>> + Send {
            *self.listings.lock().unwrap().entry(t.to_string()).or_default() += 1;
            self.fake.open_orders(t)
        }
        fn cancel_many(&self, ids: &[String]) -> impl Future<Output = Result<Bulk>> + Send {
            self.fake.cancel_many(ids)
        }
    }

    /// A nudge (re-peg confirmed, dashboard resume or edit...) re-evaluates at
    /// once but lists no open orders: the stray-order check of every farmed
    /// market runs on the 30 s timer only, once per market per tick. Before,
    /// each nudge listed every market again, a burst of requests when many
    /// legs re-pegged at once.
    #[tokio::test(start_paused = true)]
    async fn nudges_do_not_relist_open_orders_only_the_timer_does() {
        let mut other = leg("b", dec!(0.01));
        other.token_id = OTHER_TOKEN.into();
        let e = env(vec![leg("a", dec!(0.01)), other]);
        let api = Arc::new(Counting { fake: Fake::new(dec!(0.01), dec!(0.01)), listings: Mutex::new(HashMap::new()) });
        let nudge = Arc::new(Notify::new());
        let (stop_tx, stop_rx) = watch::channel(false);
        let task = tokio::spawn(super::quote_loop(
            Arc::clone(&e.state),
            Arc::clone(&api),
            Arc::clone(&e.alerter),
            Arc::clone(&nudge),
            stop_rx,
        ));
        let counts = || [api.listings(TOKEN), api.listings(OTHER_TOKEN)];

        // The timer's first tick is at once: one listing per market.
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(counts(), [1, 1], "startup tick checks every market once");

        for _ in 0..5 {
            nudge.notify_one();
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        assert_eq!(counts(), [1, 1], "nudges list no open orders");

        // The next tick checks every market again, once.
        tokio::time::sleep(super::QUOTE_TIMER_INTERVAL).await;
        assert_eq!(counts(), [2, 2], "each timer tick checks every market once");

        stop_tx.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(1), task).await.unwrap().unwrap();
    }

    /// The quote loop places at 28¢ ($600 ahead, $400 needed) and the reply is
    /// slow. Meanwhile the depth ahead drops to $30 (the leg, still placing,
    /// can only hold). When the reply lands the loop pulls the order at once:
    /// before, it rested unprotected until the next 30 s tick.
    #[tokio::test(start_paused = true)]
    async fn an_order_that_lands_unprotected_is_pulled_at_once_not_on_the_next_tick() {
        use crate::engine::orderbook::TokenBook;
        let mut a = leg("a", dec!(0.01));
        (a.distance, a.min_depth_between) = (dec!(0.02), dec!(400));
        let e = env(vec![a]);
        let book = |others_usd: Decimal| {
            let mut b = TokenBook { best_bid: Some(dec!(0.30)), best_ask: Some(dec!(0.31)), ..Default::default() };
            b.bids.insert(dec!(0.30), others_usd / dec!(0.30));
            b
        };
        e.state.write().await.books.insert(TOKEN.into(), book(dec!(600)));
        let api = Fake::new(dec!(0.01), dec!(0.01));
        let reply = Arc::new(Notify::new());
        *api.place_gate.lock().unwrap() = Some(Arc::clone(&reply));
        let (stop_tx, stop_rx) = watch::channel(false);
        let task = tokio::spawn(super::quote_loop(
            Arc::clone(&e.state),
            Arc::clone(&api),
            Arc::clone(&e.alerter),
            Arc::new(Notify::new()),
            stop_rx,
        ));
        tokio::time::sleep(Duration::from_secs(1)).await; // the first tick places
        assert_eq!(*api.placed.lock().unwrap(), vec![dec!(0.28)], "taken by Polymarket, the reply held");
        e.state.write().await.books.insert(TOKEN.into(), book(dec!(30)));

        reply.notify_one(); // the reply lands
        tokio::time::sleep(Duration::from_secs(1)).await;
        let cancelled = api.cancelled.lock().unwrap().clone();
        assert_eq!(cancelled, vec!["0xorder".to_string()], "not pulled within a second of landing");

        stop_tx.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(1), task).await.unwrap().unwrap();
    }

    /// Whether `nudge` was notified (a stored permit) within 50 ms.
    async fn nudged(nudge: &Notify) -> bool {
        tokio::time::timeout(Duration::from_millis(50), nudge.notified()).await.is_ok()
    }

    /// Restart leg "a"'s cancel clock a minute back, so the next timer pass
    /// retries it (placer::CANCEL_RETRY_AFTER).
    async fn stuck_a_minute(e: &Env) {
        let mut s = e.state.write().await;
        let Some(OrderStatus::Cancelling { since, .. }) = s.order_status.get_mut("a") else {
            panic!("a is not cancelling: {:?}", s.order_status.get("a"));
        };
        *since = std::time::Instant::now().checked_sub(Duration::from_secs(60)).unwrap();
    }

    /// Leg "a" (2¢ under a 30¢ best bid with $600 ahead, $400 needed: it
    /// quotes 28¢) has its order 0xold pulled for lost depth, and that first
    /// cancel errors: no nudge, the leg is held Cancelling, stuck for a minute.
    /// `retry` is Polymarket's answer to the timer's retry (`None`: gone).
    async fn a_cancel_left_unconfirmed(retry: Option<std::result::Result<bool, String>>) -> (Env, Arc<Fake>) {
        let mut a = leg("a", dec!(0.01));
        (a.distance, a.min_depth_between) = (dec!(0.02), dec!(400));
        let e = env(vec![a]);
        let mut book = TokenBook { best_bid: Some(dec!(0.30)), best_ask: Some(dec!(0.31)), ..Default::default() };
        book.bids.insert(dec!(0.30), dec!(2000));
        let mut s = e.state.write().await;
        s.books.insert(TOKEN.into(), book);
        s.order_status.insert("a".into(), OrderStatus::Live { order_id: "0xold".into(), price: dec!(0.28) });
        drop(s);
        let api = Fake::new(dec!(0.01), dec!(0.01));
        api.verify.lock().unwrap().push_back(Err("Internal: error sending request".into()));
        api.verify.lock().unwrap().extend(retry);
        let pull = Decision {
            config_id: "a".into(),
            action: QuoteAction::Cancel { order_id: "0xold".into(), reason: CancelReason::DepthDropped },
            token_id: TOKEN.into(),
            tick_size: dec!(0.01),
        };
        let nudge = Arc::new(Notify::new());
        runner::execute(vec![pull], &api, &e.state, &e.alerter, &nudge).await;
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(!nudged(&nudge).await, "an unconfirmed cancel frees nothing, so nudges nothing");
        stuck_a_minute(&e).await;
        (e, api)
    }

    /// The timer's retry confirms the order gone and frees the leg: the engine
    /// is nudged, as after a first cancel that confirms, so the leg quotes
    /// again at once. Before, it sat with no order until the next book update
    /// or the next 30 s tick.
    #[tokio::test(start_paused = true)]
    async fn a_cancel_confirmed_on_its_retry_quotes_again_at_once() {
        let (e, api) = a_cancel_left_unconfirmed(None).await;
        let (stop_tx, stop_rx) = watch::channel(false);
        let task = tokio::spawn(super::quote_loop(
            Arc::clone(&e.state),
            Arc::clone(&api),
            Arc::clone(&e.alerter),
            Arc::new(Notify::new()),
            stop_rx,
        ));
        tokio::time::sleep(Duration::from_secs(1)).await; // the first tick retries the cancel
        assert_eq!(*api.cancelled.lock().unwrap(), vec!["0xold".to_string(); 2], "pulled, then retried");
        assert_eq!(*api.placed.lock().unwrap(), vec![dec!(0.28)], "quoted again within a second");

        stop_tx.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(1), task).await.unwrap().unwrap();
    }

    /// Unchanged: a retry that finds the order filled pauses the leg; no
    /// nudge and nothing placed.
    #[tokio::test(start_paused = true)]
    async fn a_retry_that_finds_the_order_filled_pauses_the_leg_without_a_nudge() {
        let (e, api) = a_cancel_left_unconfirmed(None).await;
        api.fill("0xold");
        let nudge = Arc::new(Notify::new());
        super::evaluate_all_markets(&e.state, &api, &e.alerter, &nudge).await;
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(!nudged(&nudge).await, "no nudge");
        assert!(e.state.read().await.configs[0].paused, "paused for the fill");
        assert!(api.placed.lock().unwrap().is_empty(), "nothing placed");
    }

    /// Unchanged: a retry that finds the order still open keeps the leg
    /// Cancelling, with no nudge and nothing placed; the next retry that
    /// confirms it gone frees the leg and nudges.
    #[tokio::test(start_paused = true)]
    async fn a_retry_that_finds_the_order_open_holds_the_leg_without_a_nudge() {
        let (e, api) = a_cancel_left_unconfirmed(Some(Ok(false))).await;
        let nudge = Arc::new(Notify::new());
        super::evaluate_all_markets(&e.state, &api, &e.alerter, &nudge).await;
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(!nudged(&nudge).await, "no nudge");
        let held = matches!(e.state.read().await.order_status.get("a"),
            Some(OrderStatus::Cancelling { order_id, .. }) if order_id == "0xold");
        assert!(held, "still cancelling 0xold");
        assert!(api.placed.lock().unwrap().is_empty(), "nothing placed");

        stuck_a_minute(&e).await;
        super::evaluate_all_markets(&e.state, &api, &e.alerter, &nudge).await;
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(api.cancelled.lock().unwrap().len(), 3, "retried again");
        assert!(nudged(&nudge).await, "freed on the later retry, and nudged");
        assert_eq!(e.state.read().await.order_status.get("a"), Some(&OrderStatus::Idle));
    }

    /// A condition id as Polymarket gives it (0x and 64 hex): the reward
    /// terms of no other shape are ever read.
    const ZONE_CID: &str = "0x4c325469d9b516ef4e6b8f73a81a12607dec075e3c2fd454f91765aaeafc4760";

    /// $60 at the best bid 50¢, `at_49` at 49¢, $480 at 48¢, our $50 order at
    /// 47¢, ask 52¢. The target 49¢ is thin; 48¢ has $60 + `at_49` ahead.
    fn climb_book(at_49: Decimal) -> TokenBook {
        let mut b = TokenBook { best_bid: Some(dec!(0.50)), best_ask: Some(dec!(0.52)), ..Default::default() };
        for (price, usd) in
            [(dec!(0.50), dec!(60)), (dec!(0.49), at_49), (dec!(0.48), dec!(480)), (dec!(0.47), dec!(50))]
        {
            b.bids.insert(price, usd / price);
        }
        b.asks.insert(dec!(0.52), dec!(1000));
        b
    }

    /// Leg "a" (1¢ below the best bid, $100 ahead, $50 orders, a 5¢ program
    /// known) resting at 47¢ as 0xold, listed on the fake exchange, in
    /// [`climb_book`].
    async fn resting_below_48(at_49: Decimal) -> (Env, Arc<Fake>) {
        use crate::engine::test_support::read_terms;
        use crate::engine::ws_manager::PlacedOrder;
        use crate::engine::zone::ZoneTerms;
        use crate::engine::zone_data::RewardTerms;
        let mut a = leg("a", dec!(0.01));
        (a.condition_id, a.distance, a.min_depth_between, a.order_size) =
            (ZONE_CID.into(), dec!(0.01), dec!(100), dec!(50));
        let e = env(vec![a]);
        {
            let mut s = e.state.write().await;
            s.books.insert(TOKEN.into(), climb_book(at_49));
            s.order_status.insert("a".into(), OrderStatus::Live { order_id: "0xold".into(), price: dec!(0.47) });
            let old = PlacedOrder { token_id: TOKEN.into(), price: dec!(0.47), usd: dec!(50), released_at: None };
            s.placed_orders.insert("0xold".into(), old);
            s.zone_fallback.insert(ZONE_CID.to_ascii_lowercase());
            read_terms(&s, ZONE_CID, RewardTerms::Active(ZoneTerms::new(dec!(5), dec!(0)).unwrap())).await;
        }
        let api = Fake::new(dec!(0.01), dec!(0.01));
        *api.keeps_book.lock().unwrap() = true;
        api.open.lock().unwrap().insert(TOKEN.into(), vec!["0xold".into()]);
        (e, api)
    }

    /// Run the quote loop on `e`; stop it with the sender.
    fn run_quote_loop(e: &Env, api: &Arc<Fake>, nudge: &Arc<Notify>) -> (watch::Sender<bool>, JoinHandle<()>) {
        let (stop_tx, stop_rx) = watch::channel(false);
        let task = tokio::spawn(super::quote_loop(
            Arc::clone(&e.state),
            Arc::clone(api),
            Arc::clone(&e.alerter),
            Arc::clone(nudge),
            stop_rx,
        ));
        (stop_tx, task)
    }

    /// 0xold was taken down and the leg placed again at 48¢.
    async fn moved_up_to_48(e: &Env, api: &Fake) {
        assert_eq!(*api.cancelled.lock().unwrap(), ["0xold"], "moved up 5 s on, not on the 30 s tick");
        assert_eq!(*api.placed.lock().unwrap(), [dec!(0.48)]);
        let live = OrderStatus::Live { order_id: "0xorder-1".into(), price: dec!(0.48) };
        assert_eq!(e.state.read().await.order_status.get("a"), Some(&live));
    }

    /// Leg "a" rests at 47¢ while 48¢ has $109 ahead, so it is the best
    /// fallback. The book then stays quiet: no book message and no nudge.
    /// Five seconds after the quote loop first saw 48¢ protected the order
    /// still moves up to it, not on the next 30 s tick.
    #[tokio::test(start_paused = true)]
    async fn a_climb_is_carried_out_on_time_while_the_book_is_quiet() {
        let (e, api) = resting_below_48(dec!(49)).await;
        let (stop_tx, task) = run_quote_loop(&e, &api, &Arc::new(Notify::new()));

        // The timer's first tick, at once, finds 48¢ protected.
        tokio::time::sleep(Duration::from_millis(4900)).await;
        assert!(api.cancelled.lock().unwrap().is_empty(), "48¢ protected for under 5 s: the order stays");
        tokio::time::sleep(Duration::from_millis(200)).await;
        moved_up_to_48(&e, &api).await;

        stop_tx.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(1), task).await.unwrap().unwrap();
    }

    /// The clock can start on a book update instead, while the quote loop
    /// waits for its next 30 s tick with no climb due. 48¢ ($90 ahead, thin)
    /// turns protected a second in; the feed's pass starts the clock and the
    /// book then stays quiet. Woken by that start (`AppState::climb_wake`),
    /// the loop still moves the order up 5 s after the feed's pass.
    #[tokio::test(start_paused = true)]
    async fn a_climb_started_by_a_book_update_is_carried_out_on_time() {
        let (e, api) = resting_below_48(dec!(30)).await;
        let nudge = Arc::new(Notify::new());
        let (stop_tx, task) = run_quote_loop(&e, &api, &nudge);
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(e.state.read().await.climb_since.is_empty(), "the first tick finds nothing higher");

        // A book message: decided and carried out as the market feed does.
        e.state.write().await.books.insert(TOKEN.into(), climb_book(dec!(49)));
        let decided = pairing::decide(&mut *e.state.write().await, |_| true, tokio::time::Instant::now());
        runner::execute(decided, &api, &e.state, &e.alerter, &nudge).await;
        assert!(e.state.read().await.climb_since.contains_key("a"), "the feed's pass started the clock");

        tokio::time::sleep(Duration::from_millis(4900)).await;
        assert!(api.cancelled.lock().unwrap().is_empty(), "48¢ protected for under 5 s: the order stays");
        tokio::time::sleep(Duration::from_millis(200)).await;
        moved_up_to_48(&e, &api).await;

        stop_tx.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(1), task).await.unwrap().unwrap();
    }
}

#[cfg(test)]
mod expiry_tests {
    use crate::engine::orderbook::TokenBook;
    use crate::engine::quoter::{DeactivateReason, QuoteAction};
    use crate::engine::test_support::{alerts, env, kind_of, leg, message_of, Env, Fake, TOKEN};
    use crate::engine::ws_manager::PlacedOrder;
    use crate::engine::{pairing, runner};
    use crate::types::{AlertKind, MarketConfig, OrderStatus};
    use chrono::{DateTime, Utc};
    use rust_decimal_macros::dec;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::sync::{watch, Notify};

    /// A token no book has arrived for.
    const BOOKLESS: &str = "no-book-token";

    fn ago(secs: i64) -> DateTime<Utc> {
        Utc::now() - chrono::Duration::seconds(secs)
    }
    fn told(e: &Env, id: &str) -> usize {
        alerts(e).matches(&format!("Expired · leg {id}")).count()
    }
    /// Leg `id` as markets.json holds it now.
    fn saved(e: &Env, id: &str) -> MarketConfig {
        let legs = crate::storage::load_markets(&e.dir.join("markets.json")).unwrap();
        legs.into_iter().find(|c| c.id == id).unwrap()
    }
    /// Leg `id`, 2¢ under a 30¢ best bid with $500 ahead ($400 needed): it
    /// quotes 28¢, and holds an order there.
    fn quoting(id: &str) -> MarketConfig {
        let mut c = leg(id, dec!(0.01));
        (c.distance, c.min_depth_between) = (dec!(0.02), dec!(400));
        c
    }
    fn book() -> TokenBook {
        let mut b = TokenBook { best_bid: Some(dec!(0.30)), best_ask: Some(dec!(0.31)), ..Default::default() };
        b.bids.insert(dec!(0.30), dec!(500) / dec!(0.30));
        b
    }
    /// Leg a waiting (Idle, no order) on a book, and leg b waiting with no
    /// book at all, both expiring at `expires_at`.
    async fn waiting(expires_at: DateTime<Utc>) -> Env {
        let mut a = quoting("a");
        a.expires_at = expires_at;
        let mut b = leg("b", dec!(0.01));
        (b.token_id, b.expires_at) = (BOOKLESS.into(), expires_at);
        let e = env(vec![a, b]);
        let mut book = book();
        book.bids.insert(dec!(0.30), dec!(100)); // $30 ahead: a waits for depth
        e.state.write().await.books.insert(TOKEN.into(), book);
        e
    }
    /// Leg a resting at 28¢ as o1 (listed on the fake exchange), expiring at `expires_at`.
    async fn farming(expires_at: DateTime<Utc>) -> (Env, Arc<Fake>) {
        let mut a = quoting("a");
        a.expires_at = expires_at;
        let e = env(vec![a]);
        {
            let mut s = e.state.write().await;
            s.books.insert(TOKEN.into(), book());
            s.order_status.insert("a".into(), OrderStatus::Live { order_id: "o1".into(), price: dec!(0.28) });
            let o1 = PlacedOrder { token_id: TOKEN.into(), price: dec!(0.28), usd: dec!(150), released_at: None };
            s.placed_orders.insert("o1".into(), o1);
        }
        let api = Fake::new(dec!(0.01), dec!(0.01));
        *api.keeps_book.lock().unwrap() = true;
        api.open.lock().unwrap().insert(TOKEN.into(), vec!["o1".into()]);
        (e, api)
    }
    /// One pass of the quote loop (timer or nudge), then let its tasks finish.
    async fn pass(e: &Env, api: &Arc<Fake>) {
        super::evaluate_all_markets(&e.state, api, &e.alerter, &Arc::new(Notify::new())).await;
        tokio::time::sleep(Duration::from_millis(60)).await;
    }
    /// A book message for leg a's token, decided and carried out as the market feed does.
    async fn book_message(e: &Env, api: &Arc<Fake>) {
        let decided = pairing::decide(&mut *e.state.write().await, |_| true, tokio::time::Instant::now());
        runner::execute(decided, api, &e.state, &e.alerter, &Arc::new(Notify::new())).await;
        tokio::time::sleep(Duration::from_millis(60)).await;
    }

    /// A leg waiting with no order when its expiry passes is told once, with
    /// or without a book: further passes and book messages tell nothing more.
    /// Before, only the cancel of an order told an expiry, so it never was.
    #[tokio::test]
    async fn a_waiting_leg_past_its_expiry_is_told_once() {
        let e = waiting(ago(1)).await;
        let api = Fake::new(dec!(0.01), dec!(0.01));
        for _ in 0..3 {
            pass(&e, &api).await;
            book_message(&e, &api).await;
        }
        assert_eq!((told(&e, "a"), told(&e, "b")), (1, 1), "{}", alerts(&e));
        assert_eq!(kind_of(&e, "Expired · leg a").0, AlertKind::Expired);
        for id in ["a", "b"] {
            let message = message_of(&e, &format!("Expired · leg {id}"));
            assert!(message.ends_with("No order was resting — edit the leg to extend it"), "{message}");
        }
        assert!(api.placed.lock().unwrap().is_empty() && api.cancelled.lock().unwrap().is_empty());
    }

    /// Unchanged: a farming leg past its expiry is cancelled and told once.
    /// A waiting leg b expires beside it, so a second telling of a would
    /// not be a repeat of the last alert, which the alerter drops.
    #[tokio::test]
    async fn a_farming_leg_past_its_expiry_is_cancelled_and_told_once() {
        let (e, api) = farming(ago(1)).await;
        let mut b = leg("b", dec!(0.01));
        (b.token_id, b.expires_at) = (BOOKLESS.into(), ago(1));
        e.state.write().await.configs.push(b);
        for _ in 0..3 {
            pass(&e, &api).await;
            book_message(&e, &api).await;
        }
        assert_eq!(*api.cancelled.lock().unwrap(), ["o1"]);
        assert_eq!(e.state.read().await.order_status.get("a"), Some(&OrderStatus::Idle));
        assert_eq!((told(&e, "a"), told(&e, "b")), (1, 1), "{}", alerts(&e));
        let had_order = message_of(&e, "Expired · leg a");
        assert!(had_order.ends_with("Order cancelled — edit the leg to extend it"), "{had_order}");
        let waited = message_of(&e, "Expired · leg b");
        assert!(waited.ends_with("No order was resting — edit the leg to extend it"), "{waited}");
    }

    /// The quote loop wakes at the expiry itself: with no book message and
    /// the next 30 s tick far off, the farming leg's order is cancelled and
    /// both legs are told within moments of it. Real time: the expiry is a
    /// wall-clock time. Before, it waited for the next tick.
    #[tokio::test]
    async fn the_quote_loop_acts_at_the_expiry_not_on_the_next_tick() {
        let expires_at = Utc::now() + chrono::Duration::seconds(1);
        let (e, api) = farming(expires_at).await;
        let mut b = leg("b", dec!(0.01));
        (b.token_id, b.expires_at) = (BOOKLESS.into(), expires_at);
        e.state.write().await.configs.push(b);
        let (stop_tx, stop_rx) = watch::channel(false);
        let task = tokio::spawn(super::quote_loop(
            Arc::clone(&e.state),
            Arc::clone(&api),
            Arc::clone(&e.alerter),
            Arc::new(Notify::new()),
            stop_rx,
        ));
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(api.cancelled.lock().unwrap().is_empty(), "cancelled before its expiry");
        assert_eq!(told(&e, "a") + told(&e, "b"), 0, "told before the expiry");

        tokio::time::sleep(Duration::from_millis(2500)).await; // 2 s past it, 27 s before the next tick
        assert_eq!(*api.cancelled.lock().unwrap(), ["o1"], "not cancelled at its expiry");
        assert_eq!((told(&e, "a"), told(&e, "b")), (1, 1), "{}", alerts(&e));

        stop_tx.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(1), task).await.unwrap().unwrap();
    }

    /// The expiry told is saved with the leg. A restart then loads it told and
    /// tells nothing; a leg that expired while the bot was off, never told,
    /// is told once.
    #[tokio::test]
    async fn a_told_expiry_is_saved_and_a_restart_tells_only_the_untold() {
        let api = Fake::new(dec!(0.01), dec!(0.01));
        let (e, farmed) = farming(ago(1)).await;
        pass(&e, &farmed).await;
        let a = saved(&e, "a");
        assert_eq!(a.expiry_told, Some(a.expires_at), "the farming leg's expiry is saved told");
        let w = waiting(ago(1)).await;
        pass(&w, &api).await;
        let b = saved(&w, "b");
        assert_eq!(b.expiry_told, Some(b.expires_at), "the waiting leg's expiry is saved told");

        // Restart: the told legs, and one that expired while the bot was off.
        let mut off = leg("c", dec!(0.01));
        (off.token_id, off.expires_at) = (BOOKLESS.into(), ago(60));
        let restarted = env(vec![saved(&e, "a"), saved(&w, "a"), saved(&w, "b"), off]);
        for _ in 0..2 {
            pass(&restarted, &api).await;
        }
        assert_eq!((told(&restarted, "a"), told(&restarted, "b")), (0, 0), "{}", alerts(&restarted));
        assert_eq!(told(&restarted, "c"), 1, "{}", alerts(&restarted));
    }

    /// Extended after their expiry was told, both legs' next expiry is
    /// told again, once each. (Two legs: the alerter drops a repeat of the
    /// last alert within 3 s, which alternating legs never are.)
    #[tokio::test]
    async fn an_extended_leg_is_told_its_next_expiry_once() {
        let e = waiting(ago(5)).await;
        let api = Fake::new(dec!(0.01), dec!(0.01));
        pass(&e, &api).await;
        assert_eq!((told(&e, "a"), told(&e, "b")), (1, 1));
        for c in &mut e.state.write().await.configs {
            c.expires_at = Utc::now() + chrono::Duration::days(1);
        }
        pass(&e, &api).await;
        assert_eq!((told(&e, "a"), told(&e, "b")), (1, 1), "told while extended");
        for c in &mut e.state.write().await.configs {
            c.expires_at = ago(1); // the extension ran out
        }
        for _ in 0..3 {
            pass(&e, &api).await;
        }
        assert_eq!((told(&e, "a"), told(&e, "b")), (2, 2), "{}", alerts(&e));
    }

    /// Unchanged: a leg paused by hand is not told its expiry while paused.
    /// Resumed still expired, it is told then, once.
    #[tokio::test]
    async fn a_paused_leg_is_told_its_expiry_only_once_resumed() {
        let e = waiting(ago(1)).await;
        e.state.write().await.configs[1].paused = true;
        let api = Fake::new(dec!(0.01), dec!(0.01));
        pass(&e, &api).await;
        assert_eq!(told(&e, "b"), 0, "told while paused");
        e.state.write().await.configs[1].paused = false;
        for _ in 0..2 {
            pass(&e, &api).await;
        }
        assert_eq!(told(&e, "b"), 1, "{}", alerts(&e));
    }

    /// The loop's wake: the earliest expiry after its last decision
    /// (`since`), on its own clock. One passed since is due at once; one by
    /// then was decided on; the latest time a leg can hold doesn't overflow.
    #[test]
    fn the_wake_is_the_earliest_expiry_since_the_last_decision() {
        let mut s = crate::engine::ws_manager::AppState::new("unused.json".into());
        let (now, at) = (Utc::now(), tokio::time::Instant::now());
        let due = |s: &crate::engine::ws_manager::AppState, since| super::next_expiry_due(s, since, now, at);
        assert_eq!(due(&s, now), None, "no legs");
        let leg_at = |id: &str, t: DateTime<Utc>| MarketConfig { expires_at: t, ..leg(id, dec!(0.01)) };
        s.configs = vec![leg_at("a", now - chrono::Duration::seconds(1)), leg_at("b", now)];
        assert_eq!(due(&s, now), None, "all decided on");
        assert_eq!(due(&s, now - chrono::Duration::seconds(2)), Some(at), "passed since: at once");
        s.configs.push(leg_at("c", now + chrono::Duration::seconds(9)));
        s.configs.push(leg_at("d", now + chrono::Duration::seconds(3)));
        assert_eq!(due(&s, now), Some(at + Duration::from_secs(3)));
        s.configs = vec![leg_at("e", DateTime::<Utc>::MAX_UTC)];
        assert!(due(&s, now).is_some_and(|due| due > at), "the latest time");
    }

    /// A failed save still tells the expiry (once).
    #[tokio::test]
    async fn an_expiry_is_told_even_when_the_save_fails() {
        let e = waiting(ago(1)).await;
        e.state.write().await.markets_writer = Arc::new(|_, _| Err(eyre::eyre!("disk full")));
        let api = Fake::new(dec!(0.01), dec!(0.01));
        for _ in 0..2 {
            pass(&e, &api).await;
        }
        assert_eq!((told(&e, "a"), told(&e, "b")), (1, 1), "{}", alerts(&e));
    }

    /// Lets held saves go when dropped too, so a failed assertion can't
    /// leave a save thread waiting (the runtime would wait for it).
    struct Release(Arc<AtomicBool>);
    impl Drop for Release {
        fn drop(&mut self) {
            self.0.store(true, SeqCst);
        }
    }

    /// Saves of markets.json wait until `release` lets them go; `saves` counts them.
    async fn held_saves(e: &Env) -> (Arc<AtomicUsize>, Release) {
        let (saves, release) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicBool::new(false)));
        let (count, gate) = (Arc::clone(&saves), Arc::clone(&release));
        e.state.write().await.markets_writer = Arc::new(move |path, configs| {
            while !gate.load(SeqCst) {
                std::thread::sleep(Duration::from_millis(5));
            }
            count.fetch_add(1, SeqCst);
            crate::storage::save_markets(path, configs)
        });
        (saves, Release(release))
    }

    /// Two farming legs expire together, and markets.json is slow to write:
    /// both cancels go out while the one save of their marks is still being
    /// written. Before, each expiry saved before the next leg was claimed.
    #[tokio::test]
    async fn legs_expiring_together_cancel_without_waiting_on_a_save() {
        let (e, api) = farming(ago(1)).await;
        let mut b = quoting("b");
        (b.condition_id, b.token_id, b.expires_at) = ("0xdef".into(), "token-b".into(), ago(1));
        {
            let mut s = e.state.write().await;
            s.configs.push(b);
            s.books.insert("token-b".into(), book());
            s.order_status.insert("b".into(), OrderStatus::Live { order_id: "o2".into(), price: dec!(0.28) });
            let o2 = PlacedOrder { token_id: "token-b".into(), price: dec!(0.28), usd: dec!(150), released_at: None };
            s.placed_orders.insert("o2".into(), o2);
        }
        api.open.lock().unwrap().insert("token-b".into(), vec!["o2".into()]);
        let (saves, release) = held_saves(&e).await;
        let (state, fake, alerter) = (Arc::clone(&e.state), Arc::clone(&api), Arc::clone(&e.alerter));
        let pass = tokio::spawn(async move {
            super::evaluate_all_markets(&state, &fake, &alerter, &Arc::new(Notify::new())).await;
        });
        tokio::time::sleep(Duration::from_millis(200)).await;
        let mut cancelled = api.cancelled.lock().unwrap().clone();
        cancelled.sort();
        assert_eq!(cancelled, ["o1", "o2"], "a cancel waited on a save");
        drop(release);
        tokio::time::timeout(Duration::from_secs(5), pass).await.unwrap().unwrap();
        assert_eq!(saves.load(SeqCst), 1, "one save for the pass");
        assert_eq!((told(&e, "a"), told(&e, "b")), (1, 1), "{}", alerts(&e));
        let b = saved(&e, "b");
        assert_eq!(b.expiry_told, Some(b.expires_at), "the marks are saved");
    }

    /// Two legs expire 50 ms apart, and the pass for the first is slow (a
    /// 300 ms save): the second, passed while it ran, is acted on at once
    /// after it. Before, the wake only looked at expiries still ahead, so the
    /// second waited for the next 30 s tick.
    #[tokio::test]
    async fn an_expiry_passing_during_a_slow_pass_is_acted_on_at_once() {
        let first = Utc::now() + chrono::Duration::milliseconds(800);
        let e = waiting(first).await;
        {
            let mut s = e.state.write().await;
            s.configs[1].expires_at = first + chrono::Duration::milliseconds(50);
            s.markets_writer = Arc::new(|path, configs| {
                std::thread::sleep(Duration::from_millis(300));
                crate::storage::save_markets(path, configs)
            });
        }
        let api = Fake::new(dec!(0.01), dec!(0.01));
        let (stop_tx, stop_rx) = watch::channel(false);
        let task = tokio::spawn(super::quote_loop(
            Arc::clone(&e.state),
            Arc::clone(&api),
            Arc::clone(&e.alerter),
            Arc::new(Notify::new()),
            stop_rx,
        ));
        tokio::time::sleep(Duration::from_millis(1800)).await; // 1 s past the first, 28 s before the next tick
        assert_eq!((told(&e, "a"), told(&e, "b")), (1, 1), "{}", alerts(&e));
        stop_tx.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(2), task).await.unwrap().unwrap();
    }

    /// The sweep tells leg a's expiry, the owner removes a, then a stale
    /// Expired decision for it is carried out: nothing more is told.
    #[tokio::test]
    async fn a_stale_expiry_of_a_removed_leg_is_not_told() {
        let e = waiting(ago(1)).await;
        let api = Fake::new(dec!(0.01), dec!(0.01));
        pass(&e, &api).await;
        assert_eq!((told(&e, "a"), told(&e, "b")), (1, 1));
        e.state.write().await.configs.retain(|c| c.id != "a");
        let stale = pairing::Decision {
            config_id: "a".into(),
            action: QuoteAction::Deactivate { order_id: None, reason: DeactivateReason::Expired },
            token_id: TOKEN.into(),
            tick_size: dec!(0.01),
        };
        runner::execute(vec![stale], &api, &e.state, &e.alerter, &Arc::new(Notify::new())).await;
        assert_eq!(alerts(&e).matches(r#""kind":"expired""#).count(), 2, "{}", alerts(&e));
    }

    /// First start of this version (no marker): legs already expired and
    /// untold are marked told, saved, with no alert, and the marker written.
    #[tokio::test]
    async fn the_first_start_marks_old_expiries_told_silently() {
        let mut old = leg("a", dec!(0.01));
        (old.token_id, old.expires_at) = (BOOKLESS.into(), ago(60));
        let mut running = leg("c", dec!(0.01));
        running.token_id = BOOKLESS.into();
        let e = env(vec![old, running]);
        let path = e.dir.join("markets.json");
        let marker = crate::storage::expiry_marker(&path);
        assert!(!marker.exists());
        let mut configs = crate::storage::load_markets(&path).unwrap();
        assert_eq!(crate::storage::adopt_legacy_expiries(&path, &mut configs, Utc::now()).unwrap(), 1);
        assert!(marker.exists(), "marker written");
        let a = saved(&e, "a");
        assert_eq!(a.expiry_told, Some(a.expires_at), "saved told");
        assert_eq!(saved(&e, "c").expiry_told, None, "a leg still running is left alone");
        let started = env(configs);
        let api = Fake::new(dec!(0.01), dec!(0.01));
        for _ in 0..2 {
            pass(&started, &api).await;
        }
        assert_eq!(told(&started, "a"), 0, "{}", alerts(&started));
    }

    /// A later start (the marker there): a leg that expired while the bot
    /// was off, never told, is told once.
    #[tokio::test]
    async fn a_later_start_tells_a_leg_that_expired_while_off() {
        let mut a = leg("a", dec!(0.01));
        a.token_id = BOOKLESS.into();
        let e = env(vec![a]);
        let path = e.dir.join("markets.json");
        let mut configs = crate::storage::load_markets(&path).unwrap();
        assert_eq!(crate::storage::adopt_legacy_expiries(&path, &mut configs, Utc::now()).unwrap(), 0);
        // The bot is stopped; the leg expires meanwhile.
        configs[0].expires_at = ago(60);
        crate::storage::save_markets(&path, &configs).unwrap();
        let mut configs = crate::storage::load_markets(&path).unwrap();
        assert_eq!(crate::storage::adopt_legacy_expiries(&path, &mut configs, Utc::now()).unwrap(), 0);
        let started = env(configs);
        let api = Fake::new(dec!(0.01), dec!(0.01));
        for _ in 0..2 {
            pass(&started, &api).await;
        }
        assert_eq!(told(&started, "a"), 1, "{}", alerts(&started));
    }

    /// The market feed takes leg a's expiry in (its order cancelled, the
    /// expiry told and marked) and the bot is stopped before the quote
    /// loop's next pass would save the mark: shutdown saves it, so the next
    /// start (the one-time upgrade long done) tells nothing again.
    #[tokio::test]
    async fn shutdown_saves_an_expiry_told_on_the_feed() {
        let (e, api) = farming(ago(1)).await;
        let path = e.dir.join("markets.json");
        std::fs::write(crate::storage::expiry_marker(&path), "").unwrap(); // upgraded on an earlier start
        book_message(&e, &api).await;
        assert_eq!(told(&e, "a"), 1, "{}", alerts(&e));
        let (stop_tx, _stop_rx) = watch::channel(false);
        tokio::time::timeout(Duration::from_secs(30), super::shut_down(&e.state, &*api, &e.alerter, &stop_tx))
            .await
            .unwrap();
        let a = saved(&e, "a");
        assert_eq!(a.expiry_told, Some(a.expires_at), "the mark is on disk");

        let mut configs = crate::storage::load_markets(&path).unwrap();
        assert_eq!(crate::storage::adopt_legacy_expiries(&path, &mut configs, Utc::now()).unwrap(), 0);
        let restarted = env(configs);
        for _ in 0..2 {
            pass(&restarted, &api).await;
        }
        assert_eq!(told(&restarted, "a"), 0, "{}", alerts(&restarted));
    }

    /// An expiry with no order taken down says so: a placement called off
    /// before its BUY was answered (a), or an order already gone by the time
    /// the expiry is carried out (b).
    #[tokio::test]
    async fn an_expiry_with_no_order_claimed_says_no_order_was_resting() {
        let (mut a, mut b) = (quoting("a"), quoting("b"));
        (a.expires_at, b.expires_at, b.token_id) = (ago(1), ago(1), BOOKLESS.into());
        let e = env(vec![a, b]);
        e.state.write().await.order_status.insert("a".into(), OrderStatus::Placing { price: dec!(0.28) });
        let expiry = |id: &str, order_id: Option<&str>| pairing::Decision {
            config_id: id.into(),
            action: QuoteAction::Deactivate { order_id: order_id.map(Into::into), reason: DeactivateReason::Expired },
            token_id: TOKEN.into(),
            tick_size: dec!(0.01),
        };
        let api = Fake::new(dec!(0.01), dec!(0.01));
        let decisions = vec![expiry("a", None), expiry("b", Some("o2"))];
        runner::execute(decisions, &api, &e.state, &e.alerter, &Arc::new(Notify::new())).await;
        assert!(api.cancelled.lock().unwrap().is_empty());
        for id in ["a", "b"] {
            let message = message_of(&e, &format!("Expired · leg {id}"));
            assert!(message.ends_with("No order was resting — edit the leg to extend it"), "{message}");
        }
    }
}

#[cfg(test)]
mod shutdown_tests {
    use crate::engine::orderbook::TokenBook;
    use crate::engine::pairing::Decision;
    use crate::engine::placer::{Bulk, Fate, OrderApi};
    use crate::engine::quoter::QuoteAction;
    use crate::engine::runner;
    use crate::engine::test_support::{alerts, assert_paused_for_fill, env, leg, Env, Fake, TOKEN};
    use crate::types::OrderStatus;
    use eyre::Result;
    use rust_decimal::Decimal;
    use rust_decimal_macros::dec;
    use std::collections::VecDeque;
    use std::future::Future;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;
    use tokio::sync::{watch, Notify};
    use tokio::task::JoinHandle;
    use tokio::time::Instant;

    /// What shutdown says when a placement may still land after it.
    const STILL_OUT: &str = "order placement(s) still in progress";
    /// What it says when a placement came back unclear and its order may still land.
    const UNCLEAR: &str = "market(s) where an order placement went unclear";
    const OTHER_TOKEN: &str = "other-token";

    /// A fake exchange that keeps its book: an order is listed from the moment
    /// it is taken until a cancel of it is confirmed.
    fn exchange() -> Arc<Fake> {
        let api = Fake::new(dec!(0.01), dec!(0.01));
        *api.keeps_book.lock().unwrap() = true;
        api
    }

    /// Leg "a" sends a BUY at 20¢ that Polymarket is slow to take: the order
    /// is not on the book until the returned gate is notified.
    async fn a_post_out(e: &Env) -> (Arc<Fake>, Arc<Notify>) {
        // Best bid 23¢ with $690 of other bids: the leg quotes 20¢.
        let mut book = TokenBook { best_bid: Some(dec!(0.23)), best_ask: Some(dec!(0.24)), ..Default::default() };
        book.bids.insert(dec!(0.23), dec!(3000));
        e.state.write().await.books.insert(TOKEN.into(), book);
        let api = exchange();
        let take = Arc::new(Notify::new());
        *api.accept_gate.lock().unwrap() = Some(Arc::clone(&take));
        let place = Decision {
            config_id: "a".into(),
            action: QuoteAction::Place { price: dec!(0.2) },
            token_id: TOKEN.into(),
            tick_size: dec!(0.01),
        };
        runner::execute(vec![place], &api, &e.state, &e.alerter, &Arc::new(Notify::new())).await;
        tokio::time::sleep(Duration::from_millis(10)).await; // the POST is out
        assert!(api.placed.lock().unwrap().is_empty(), "not taken yet");
        (api, take)
    }

    /// The shutdown sequence, on its own task.
    fn shut_down<A: OrderApi>(e: &Env, api: &Arc<A>) -> JoinHandle<()> {
        let (state, api, alerter) = (Arc::clone(&e.state), Arc::clone(api), Arc::clone(&e.alerter));
        tokio::spawn(async move {
            let (stop_tx, _stop_rx) = watch::channel(false);
            super::shut_down(&state, &*api, &alerter, &stop_tx).await;
        })
    }

    /// The executor gives a POST 15 s. Shutdown waited 5 s for one still out,
    /// swept the market (nothing on it yet) and reported it clean; Polymarket
    /// took the order at 10 s and it stayed on the book after the bot exited.
    /// Shutdown now waits for the call, and the order it gets is cancelled.
    #[tokio::test(start_paused = true)]
    async fn shutdown_waits_for_a_post_out_past_5s_and_cancels_the_order_it_gets() {
        let e = env(vec![leg("a", dec!(0.01))]);
        let (api, take) = a_post_out(&e).await;
        let shutdown = shut_down(&e, &api);
        tokio::time::sleep(Duration::from_secs(10)).await;
        take.notify_one(); // Polymarket takes the order, inside the 15 s limit
        tokio::time::timeout(Duration::from_secs(60), shutdown).await.unwrap().unwrap();
        tokio::time::sleep(Duration::from_secs(1)).await; // anything the call still does
        assert_eq!(api.open_orders(TOKEN).await.unwrap(), Vec::<String>::new(), "left on the book after shutdown");
        assert_eq!(*api.bulk_cancelled.lock().unwrap(), vec!["0xorder-1".to_string()]);
        assert!(!alerts(&e).contains(STILL_OUT));
    }

    /// Stopping the bot is routine, like starting it: it neither toasts nor
    /// counts on the bell.
    #[tokio::test(start_paused = true)]
    async fn the_shutdown_notice_is_routine() {
        let e = env(vec![leg("a", dec!(0.01))]);
        tokio::time::timeout(Duration::from_secs(60), shut_down(&e, &exchange())).await.unwrap().unwrap();
        let text = alerts(&e);
        let notice: Vec<crate::types::Alert> = text
            .lines()
            .map(|line| serde_json::from_str::<crate::types::Alert>(line).unwrap())
            .filter(|a| a.message.starts_with("Engine stopping"))
            .collect();
        assert_eq!(notice.len(), 1, "{text}");
        assert_eq!(notice[0].attention(), crate::types::Attention::Routine);
    }

    /// The notice is a title line ("Engine stopping") over what it does.
    #[tokio::test(start_paused = true)]
    async fn the_shutdown_notice_is_a_title_over_what_it_does() {
        let e = env(vec![leg("a", dec!(0.01))]);
        tokio::time::timeout(Duration::from_secs(60), shut_down(&e, &exchange())).await.unwrap().unwrap();
        let text = alerts(&e);
        let notices: Vec<String> = text
            .lines()
            .map(|line| serde_json::from_str::<crate::types::Alert>(line).unwrap())
            .filter(|a| a.kind == crate::types::AlertKind::Engine)
            .map(|a| a.message)
            .collect();
        assert_eq!(notices, ["Engine stopping\nCancelling open orders."], "{text}");
    }

    /// Each problem left at the stop says the order may land after the
    /// engine stops: a placement still out, and one that came back unclear.
    #[tokio::test(start_paused = true)]
    async fn the_shutdown_problems_say_after_the_engine_stops() {
        let e = env(vec![leg("a", dec!(0.01))]);
        let (api, _take) = a_post_out(&e).await;
        tokio::time::timeout(Duration::from_secs(60), shut_down(&e, &api)).await.unwrap().unwrap();
        assert!(
            alerts(&e).contains(
                "Shutting down with 1 order placement(s) still in progress — an order may land on Polymarket \
                 after the engine stops. Check your open orders on Polymarket."
            ),
            "{}",
            alerts(&e)
        );

        let e = env(vec![leg("a", dec!(0.01))]);
        let (api, take) = a_post_out(&e).await;
        api.script(Err("placing the order timed out after 15s"));
        let shutdown = shut_down(&e, &api);
        tokio::time::sleep(Duration::from_secs(3)).await;
        take.notify_one();
        tokio::time::timeout(Duration::from_secs(60), shutdown).await.unwrap().unwrap();
        assert!(
            alerts(&e).contains(
                "Shutting down with 1 market(s) where an order placement went unclear — an order may land on \
                 Polymarket after the engine stops. Check your open orders on Polymarket."
            ),
            "{}",
            alerts(&e)
        );
    }

    /// A call still out when the wait ends (the fake's POST has no time limit
    /// of its own) can put an order on the book after the final sweep.
    /// Shutdown says so, after waiting at least the executor's 15 s limit,
    /// instead of reporting a clean sweep.
    #[tokio::test(start_paused = true)]
    async fn a_placement_still_out_when_the_wait_ends_is_reported_not_swept_clean() {
        let e = env(vec![leg("a", dec!(0.01))]);
        let (api, _take) = a_post_out(&e).await;
        let started = Instant::now();
        tokio::time::timeout(Duration::from_secs(60), shut_down(&e, &api)).await.expect("never waits forever").unwrap();
        let (waited, alerts) = (started.elapsed(), alerts(&e));
        assert!(alerts.contains(&format!("1 {STILL_OUT}")), "reported clean after {waited:?}, alerts: {alerts:?}");
        assert!(waited >= Duration::from_secs(15), "gave up after {waited:?}");
    }

    /// Our side gives up on a POST during the wait (the executor's 15 s
    /// limit): the call ends and the sweep finds nothing, but Polymarket may
    /// still take the order after that listing. Shutdown says so instead of
    /// reporting a clean sweep.
    #[tokio::test(start_paused = true)]
    async fn a_post_that_timed_out_during_the_wait_is_reported_not_swept_clean() {
        let e = env(vec![leg("a", dec!(0.01))]);
        let (api, take) = a_post_out(&e).await;
        api.script(Err("placing the order timed out after 15s"));
        let shutdown = shut_down(&e, &api);
        tokio::time::sleep(Duration::from_secs(3)).await;
        take.notify_one(); // the call ends with the timeout, nothing on the book yet
        tokio::time::timeout(Duration::from_secs(60), shutdown).await.unwrap().unwrap();
        assert!(api.placed.lock().unwrap().is_empty());
        let alerts = alerts(&e);
        assert!(alerts.contains(&format!("1 {UNCLEAR}")), "reported clean, alerts: {alerts:?}");
    }

    /// A POST on one market comes back unclear (a network error) while a call
    /// on another market keeps the wait going. The check of the first market's
    /// open orders, 2 s later, lists nothing; that listing can't cover the
    /// order landing after it, so shutdown still says it may land.
    #[tokio::test(start_paused = true)]
    async fn an_unclear_post_is_still_reported_after_its_market_was_checked_during_the_wait() {
        let mut b = leg("b", dec!(0.01));
        b.token_id = OTHER_TOKEN.into();
        let e = env(vec![leg("a", dec!(0.01)), b]);
        let (api, take) = a_post_out(&e).await;
        // b quotes 20¢ on its own market, and Polymarket is as slow to take it.
        let mut book = TokenBook { best_bid: Some(dec!(0.23)), best_ask: Some(dec!(0.24)), ..Default::default() };
        book.bids.insert(dec!(0.23), dec!(3000));
        e.state.write().await.books.insert(OTHER_TOKEN.into(), book);
        let place_b = Decision {
            config_id: "b".into(),
            action: QuoteAction::Place { price: dec!(0.2) },
            token_id: OTHER_TOKEN.into(),
            tick_size: dec!(0.01),
        };
        runner::execute(vec![place_b], &api, &e.state, &e.alerter, &Arc::new(Notify::new())).await;
        tokio::time::sleep(Duration::from_millis(10)).await;
        api.script(Err("Internal: error sending request"));
        let shutdown = shut_down(&e, &api);
        tokio::time::sleep(Duration::from_secs(1)).await;
        take.notify_one(); // the first call held ends unclear; its market is checked 2 s later
        tokio::time::sleep(Duration::from_secs(9)).await;
        take.notify_one(); // the other lands at 10 s
        tokio::time::timeout(Duration::from_secs(60), shutdown).await.unwrap().unwrap();
        assert_eq!(*api.bulk_cancelled.lock().unwrap(), vec!["0xorder-1".to_string()], "the order that landed");
        let alerts = alerts(&e);
        assert!(alerts.contains(&format!("1 {UNCLEAR}")), "reported clean, alerts: {alerts:?}");
    }

    /// Leg b's order rests on its market when the stop comes. The feed and
    /// the quote loop stop with the engine, so nothing checks its depth any
    /// more: its cancel goes out at once, not after leg a's slow placement.
    #[tokio::test(start_paused = true)]
    async fn a_resting_order_is_cancelled_at_once_not_after_a_slow_placement() {
        let mut b = leg("b", dec!(0.01));
        b.token_id = OTHER_TOKEN.into();
        let e = env(vec![leg("a", dec!(0.01)), b]);
        let (api, take) = a_post_out(&e).await;
        api.open.lock().unwrap().insert(OTHER_TOKEN.into(), vec!["0xresting".into()]);
        let resting = OrderStatus::Live { order_id: "0xresting".into(), price: dec!(0.2) };
        e.state.write().await.order_status.insert("b".into(), resting);
        let shutdown = shut_down(&e, &api);
        tokio::time::sleep(Duration::from_millis(100)).await;
        let sent = api.bulk_cancelled.lock().unwrap().clone();
        assert_eq!(sent, vec!["0xresting".to_string()], "while a's POST is out");
        take.notify_one(); // a's order lands during the wait
        shutdown.await.unwrap();
        assert_eq!(*api.bulk_cancelled.lock().unwrap(), vec!["0xresting".to_string(), "0xorder-1".to_string()]);
        assert!(
            api.open_orders(TOKEN).await.unwrap().is_empty() && api.open_orders(OTHER_TOKEN).await.unwrap().is_empty()
        );
    }

    /// Leg a's resting order, which filled just before the stop.
    async fn a_filled_order_rests(e: &Env, api: &Fake) -> String {
        let order = api.place_buy(TOKEN, dec!(0.2), dec!(750)).await.unwrap();
        let live = OrderStatus::Live { order_id: order.clone(), price: dec!(0.2) };
        e.state.write().await.order_status.insert("a".into(), live);
        api.fill(&order);
        order
    }

    /// Whether leg `id` is paused in markets.json, as the next start reads it.
    fn paused_on_disk(e: &Env, id: &str) -> bool {
        let file = std::fs::read_to_string(e.dir.join("markets.json")).unwrap();
        let saved: Vec<crate::types::MarketConfig> = serde_json::from_str(&file).unwrap();
        saved.iter().any(|c| c.id == id && c.paused)
    }

    /// Unchanged: an order shutdown cancels plainly leaves its leg as it was,
    /// unpaused in markets.json, with no fill reported.
    #[tokio::test(start_paused = true)]
    async fn an_order_shutdown_cancels_plainly_pauses_nothing() {
        let e = env(vec![leg("a", dec!(0.01))]);
        let api = exchange();
        let order = api.place_buy(TOKEN, dec!(0.2), dec!(750)).await.unwrap();
        let live = OrderStatus::Live { order_id: order.clone(), price: dec!(0.2) };
        e.state.write().await.order_status.insert("a".into(), live.clone());
        shut_down(&e, &api).await.unwrap();
        assert_eq!(*api.bulk_cancelled.lock().unwrap(), vec![order]);
        assert_eq!(e.state.read().await.order_status.get("a"), Some(&live));
        assert!(!paused_on_disk(&e, "a") && !alerts(&e).contains("Order filled"));
    }

    /// Leg a's order filled just before the stop, unseen by the order check:
    /// shutdown's cancel is answered "order already matched". The leg is
    /// paused in markets.json, with an "Order filled" alert, so the next start
    /// doesn't quote it.
    #[tokio::test(start_paused = true)]
    async fn a_fill_shutdown_finds_pauses_the_leg_in_the_saved_file() {
        let e = env(vec![leg("a", dec!(0.01))]);
        let api = exchange();
        a_filled_order_rests(&e, &api).await;
        shut_down(&e, &api).await.unwrap();
        assert_paused_for_fill(&e, "a", OrderStatus::Idle, None).await;
    }

    /// The stop's cancel of a's order fails, so the sweep sends it again by
    /// id and is answered that it filled; then the sweep's listing never
    /// answers and the sweep runs out of time. The fill it learned still
    /// pauses the leg in markets.json.
    #[tokio::test(start_paused = true)]
    async fn a_fill_the_sweep_learns_before_it_runs_out_of_time_still_pauses_the_leg() {
        let e = env(vec![leg("a", dec!(0.01))]);
        let api = exchange();
        let order = a_filled_order_rests(&e, &api).await;
        api.bulk_script.lock().unwrap().push_back(Err("Internal: error sending request".into()));
        *api.list_gate.lock().unwrap() = Some(Arc::new(Notify::new())); // never answers
        shut_down(&e, &api).await.unwrap();
        assert_eq!(*api.bulk_cancelled.lock().unwrap(), vec![order], "the sweep's cancel by id");
        assert!(alerts(&e).contains("Shutdown couldn't confirm all orders are gone (no answer)"));
        assert_paused_for_fill(&e, "a", OrderStatus::Idle, None).await;
    }

    /// The same fill learned twice: shutdown's cancel is answered while the
    /// timer's retry of that order's cancel is still out, and the retry is
    /// answered after. Shutdown saves the pause, and the owner gets one
    /// "Order filled" alert.
    #[tokio::test(start_paused = true)]
    async fn a_fill_shutdown_and_a_cancel_retry_both_learn_is_reported_once() {
        let e = env(vec![leg("a", dec!(0.01))]);
        let api = exchange();
        let held = OrderStatus::Cancelling { order_id: "0xheld".into(), since: std::time::Instant::now() };
        e.state.write().await.order_status.insert("a".into(), held);
        api.fill("0xheld");
        let answer = Arc::new(Notify::new());
        *api.verify_gate.lock().unwrap() = Some(Arc::clone(&answer));
        let retry = tokio::spawn({
            let (api, state, alerter) = (Arc::clone(&api), Arc::clone(&e.state), Arc::clone(&e.alerter));
            async move { crate::engine::placer::confirm_stuck_cancel(&*api, &state, &alerter, "a", "0xheld").await }
        });
        tokio::time::sleep(Duration::from_millis(10)).await;
        shut_down(&e, &api).await.unwrap();
        assert!(paused_on_disk(&e, "a"), "saved by shutdown");
        answer.notify_one();
        assert!(retry.await.unwrap());
        assert_paused_for_fill(&e, "a", OrderStatus::Idle, None).await;
    }

    /// The fake exchange, noting what the Activity feed held when each cancel
    /// and each listing was sent.
    struct Recording {
        fake: Arc<Fake>,
        alerts_file: std::path::PathBuf,
        calls: Mutex<Vec<(String, String)>>,
    }

    impl Recording {
        fn note(&self, call: String) {
            let alerts = std::fs::read_to_string(&self.alerts_file).unwrap_or_default();
            self.calls.lock().unwrap().push((call, alerts));
        }
    }

    impl OrderApi for Recording {
        fn sdk_tick(&self, t: &str) -> impl Future<Output = Result<Decimal>> + Send {
            self.fake.sdk_tick(t)
        }
        fn refresh_tick(&self, t: &str) -> impl Future<Output = Result<Decimal>> + Send {
            self.fake.refresh_tick(t)
        }
        fn place_buy(&self, t: &str, price: Decimal, shares: Decimal) -> impl Future<Output = Result<String>> + Send {
            self.fake.place_buy(t, price, shares)
        }
        fn cancel(&self, o: &str) -> impl Future<Output = Result<Fate>> + Send {
            self.fake.cancel(o)
        }
        fn cancel_verified(&self, o: &str) -> impl Future<Output = Result<Fate>> + Send {
            self.fake.cancel_verified(o)
        }
        fn order_gone(&self, o: &str) -> impl Future<Output = Result<Fate>> + Send {
            self.fake.order_gone(o)
        }
        fn open_orders(&self, t: &str) -> impl Future<Output = Result<Vec<String>>> + Send {
            self.note(format!("list {t}"));
            self.fake.open_orders(t)
        }
        fn cancel_many(&self, ids: &[String]) -> impl Future<Output = Result<Bulk>> + Send {
            self.note(format!("cancel {ids:?}"));
            self.fake.cancel_many(ids)
        }
    }

    /// Alerts are written to a file, synchronously: a stalled write blocks
    /// whatever comes after it. Every cancel and listing of the shutdown goes
    /// out before any of its alerts is written (a placement still out, a
    /// market left unclear, "Engine stopping"), so a stalled alerts file
    /// can hold up the report, never a cancel.
    #[tokio::test(start_paused = true)]
    async fn every_cancel_goes_out_before_any_shutdown_alert_is_written() {
        let mut b = leg("b", dec!(0.01));
        b.token_id = OTHER_TOKEN.into();
        let e = env(vec![leg("a", dec!(0.01)), b]);
        let (fake, _take) = a_post_out(&e).await; // never answered: still out when the wait ends
        fake.open.lock().unwrap().insert(OTHER_TOKEN.into(), vec!["0xresting".into(), "0xstray".into()]);
        {
            let mut s = e.state.write().await;
            let resting = OrderStatus::Live { order_id: "0xresting".into(), price: dec!(0.2) };
            s.order_status.insert("b".into(), resting);
            s.reconcile_tokens.insert(OTHER_TOKEN.into()); // a placement there came back unclear
        }
        let api = Recording { fake, alerts_file: e.dir.join("alerts.json"), calls: Mutex::new(Vec::new()) };
        let (stop_tx, _stop_rx) = watch::channel(false);
        super::shut_down(&e.state, &api, &e.alerter, &stop_tx).await;

        let calls = api.calls.lock().unwrap().clone();
        assert!(calls.iter().any(|(call, _)| call.contains("0xstray")), "swept: {calls:?}");
        for (call, written) in &calls {
            assert!(written.is_empty(), "`{call}` sent after alerts were written: {written:?}");
        }
        let alerts = alerts(&e);
        for report in [STILL_OUT, UNCLEAR, "Engine stopping"] {
            assert!(alerts.contains(report), "{report} not reported: {alerts:?}");
        }
    }

    /// An order that lands during the wait is cancelled by id before the sweep
    /// lists anything. A listing that never answers uses up the sweep's time:
    /// cancelled only after the listings, the order would rest after exit.
    #[tokio::test(start_paused = true)]
    async fn an_order_that_lands_during_the_wait_is_cancelled_before_a_stalled_listing() {
        let e = env(vec![leg("a", dec!(0.01))]);
        let (api, take) = a_post_out(&e).await;
        *api.list_gate.lock().unwrap() = Some(Arc::new(Notify::new())); // listings never answer
        let started = Instant::now();
        let shutdown = shut_down(&e, &api);
        tokio::time::sleep(Duration::from_secs(1)).await;
        take.notify_one(); // a's order lands during the wait
        tokio::time::timeout(Duration::from_secs(60), shutdown).await.expect("inside the stop timeout").unwrap();
        assert!(started.elapsed() < Duration::from_secs(60), "took {:?}", started.elapsed());
        assert_eq!(*api.bulk_cancelled.lock().unwrap(), vec!["0xorder-1".to_string()], "the order that landed rests");
        assert!(api.open.lock().unwrap().get(TOKEN).is_none_or(|ids| ids.is_empty()));
        assert!(alerts(&e).contains("Shutdown couldn't confirm all orders are gone (no answer)"));
    }

    /// The fake exchange with a listing that lags: an order cancelled through
    /// `cancel_many` is still listed under its market, and a second cancel of
    /// it gets an unclear answer (reported still open).
    struct LaggingListing {
        fake: Arc<Fake>,
        /// (token, order) cancelled so far.
        cancelled: Mutex<Vec<(String, String)>>,
    }

    impl OrderApi for LaggingListing {
        fn sdk_tick(&self, t: &str) -> impl Future<Output = Result<Decimal>> + Send {
            self.fake.sdk_tick(t)
        }
        fn refresh_tick(&self, t: &str) -> impl Future<Output = Result<Decimal>> + Send {
            self.fake.refresh_tick(t)
        }
        fn place_buy(&self, t: &str, price: Decimal, shares: Decimal) -> impl Future<Output = Result<String>> + Send {
            self.fake.place_buy(t, price, shares)
        }
        fn cancel(&self, o: &str) -> impl Future<Output = Result<Fate>> + Send {
            self.fake.cancel(o)
        }
        fn cancel_verified(&self, o: &str) -> impl Future<Output = Result<Fate>> + Send {
            self.fake.cancel_verified(o)
        }
        fn order_gone(&self, o: &str) -> impl Future<Output = Result<Fate>> + Send {
            self.fake.order_gone(o)
        }
        fn open_orders(&self, t: &str) -> impl Future<Output = Result<Vec<String>>> + Send {
            let cancelled = self.cancelled.lock().unwrap();
            let lagging: Vec<String> =
                cancelled.iter().filter(|(token, _)| token == t).map(|(_, id)| id.clone()).collect();
            let listing = self.fake.open_orders(t);
            async move { Ok(listing.await?.into_iter().chain(lagging).collect()) }
        }
        fn cancel_many(&self, ids: &[String]) -> impl Future<Output = Result<Bulk>> + Send {
            let again: Vec<String> = {
                let open = self.fake.open.lock().unwrap();
                let mut cancelled = self.cancelled.lock().unwrap();
                let again = ids.iter().filter(|id| cancelled.iter().any(|(_, c)| c == *id)).cloned().collect();
                for (token, listed) in open.iter() {
                    cancelled.extend(listed.iter().filter(|id| ids.contains(id)).map(|id| (token.clone(), id.clone())));
                }
                again
            };
            let call = self.fake.cancel_many(ids);
            async move {
                call.await?;
                Ok(again.into())
            }
        }
    }

    /// Polymarket's listing can lag a cancel: shutdown cancels an order, it is
    /// confirmed gone, and the sweep's listing still shows it. Cancelled again,
    /// the unclear answer made shutdown report it not confirmed gone. An order
    /// confirmed cancelled is not cancelled again.
    #[tokio::test(start_paused = true)]
    async fn an_order_cancelled_once_is_not_cancelled_again_by_the_sweep() {
        let mut b = leg("b", dec!(0.01));
        b.token_id = OTHER_TOKEN.into();
        let e = env(vec![leg("a", dec!(0.01)), b]);
        let (fake, take) = a_post_out(&e).await;
        fake.open.lock().unwrap().insert(OTHER_TOKEN.into(), vec!["0xresting".into()]);
        let resting = OrderStatus::Live { order_id: "0xresting".into(), price: dec!(0.2) };
        e.state.write().await.order_status.insert("b".into(), resting);
        let api = Arc::new(LaggingListing { fake: Arc::clone(&fake), cancelled: Mutex::new(Vec::new()) });
        let shutdown = tokio::spawn({
            let (state, api, alerter) = (Arc::clone(&e.state), Arc::clone(&api), Arc::clone(&e.alerter));
            async move {
                let (stop_tx, _stop_rx) = watch::channel(false);
                super::shut_down(&state, &*api, &alerter, &stop_tx).await;
            }
        });
        tokio::time::sleep(Duration::from_secs(1)).await;
        take.notify_one(); // a's order lands during the wait
        shutdown.await.unwrap();
        let sent = fake.bulk_cancelled.lock().unwrap().clone();
        assert_eq!(sent, vec!["0xresting".to_string(), "0xorder-1".to_string()], "a confirmed cancel sent again");
        let alerts = alerts(&e);
        assert!(!alerts.contains("couldn't confirm") && !alerts.contains("not confirmed"), "{alerts:?}");
    }

    /// The first order the fake exchange takes: the one `a_post_out` lands,
    /// or one placed before the stop.
    const FIRST_ORDER: &str = "0xorder-1";

    /// How the first bulk cancel of [`FIRST_ORDER`] is answered.
    #[derive(Debug)]
    enum FirstCancel {
        /// Held until notified, then sent on.
        Held(Arc<Notify>),
        /// Never reaches Polymarket: the call fails.
        Fails,
        /// Never answered.
        Unanswered,
        /// Polymarket doesn't confirm it: reported still open.
        NotConfirmed,
    }

    /// The fake exchange, where the first bulk cancel of [`FIRST_ORDER`] is
    /// answered as `first` says, and the listing doesn't show that order (a
    /// listing can lag a new order).
    struct SlowToList {
        fake: Arc<Fake>,
        first: Mutex<Option<FirstCancel>>,
    }

    impl OrderApi for SlowToList {
        fn sdk_tick(&self, t: &str) -> impl Future<Output = Result<Decimal>> + Send {
            self.fake.sdk_tick(t)
        }
        fn refresh_tick(&self, t: &str) -> impl Future<Output = Result<Decimal>> + Send {
            self.fake.refresh_tick(t)
        }
        fn place_buy(&self, t: &str, price: Decimal, shares: Decimal) -> impl Future<Output = Result<String>> + Send {
            self.fake.place_buy(t, price, shares)
        }
        fn cancel(&self, o: &str) -> impl Future<Output = Result<Fate>> + Send {
            self.fake.cancel(o)
        }
        fn cancel_verified(&self, o: &str) -> impl Future<Output = Result<Fate>> + Send {
            self.fake.cancel_verified(o)
        }
        fn order_gone(&self, o: &str) -> impl Future<Output = Result<Fate>> + Send {
            self.fake.order_gone(o)
        }
        fn open_orders(&self, t: &str) -> impl Future<Output = Result<Vec<String>>> + Send {
            let listing = self.fake.open_orders(t);
            async move { Ok(listing.await?.into_iter().filter(|id| id != FIRST_ORDER).collect()) }
        }
        fn cancel_many(&self, ids: &[String]) -> impl Future<Output = Result<Bulk>> + Send {
            let first = if ids.iter().any(|id| id == FIRST_ORDER) { self.first.lock().unwrap().take() } else { None };
            let call = self.fake.cancel_many(ids);
            async move {
                match first {
                    None => call.await,
                    Some(FirstCancel::Held(gate)) => {
                        gate.notified().await;
                        call.await
                    }
                    Some(FirstCancel::Fails) => Err(eyre::eyre!("Internal: error sending request")),
                    Some(FirstCancel::Unanswered) => std::future::pending().await,
                    Some(FirstCancel::NotConfirmed) => Ok(ids.to_vec().into()),
                }
            }
        }
    }

    /// The order that lands during the wait is cancelled by id and that cancel
    /// gets no clear answer, and the sweep's listing doesn't show the order
    /// yet. The sweep cancelled only what it listed, so the order rested after
    /// exit, with the sweep reported clean when the cancel failed or went
    /// unanswered. The sweep now cancels it too.
    #[tokio::test(start_paused = true)]
    async fn a_landed_order_whose_cancel_is_unclear_is_cancelled_by_the_sweep_though_not_listed() {
        for first in [FirstCancel::Fails, FirstCancel::Unanswered, FirstCancel::NotConfirmed] {
            let label = format!("{first:?}");
            let e = env(vec![leg("a", dec!(0.01))]);
            let (fake, take) = a_post_out(&e).await;
            let api = Arc::new(SlowToList { fake: Arc::clone(&fake), first: Mutex::new(Some(first)) });
            let shutdown = shut_down(&e, &api);
            tokio::time::sleep(Duration::from_secs(1)).await;
            take.notify_one(); // a's order lands during the wait
            tokio::time::timeout(Duration::from_secs(60), shutdown).await.unwrap().unwrap();
            assert!(api.first.lock().unwrap().is_none(), "{label}: the landed order was never cancelled by id");
            assert_eq!(
                *fake.bulk_cancelled.lock().unwrap(),
                vec![FIRST_ORDER.to_string()],
                "{label}: not cancelled again"
            );
            assert!(fake.open.lock().unwrap().get(TOKEN).is_none_or(|ids| ids.is_empty()), "{label}: left on the book");
        }
    }

    /// Leg b's market holds an order no leg tracks (b's placement there came
    /// back unclear). While the order that landed during the wait is being
    /// cancelled, b is removed from the dashboard (Idle: nothing to cancel).
    /// The sweep read its markets after that cancel and left b's out, so the
    /// order rested after exit, on a market the next start doesn't check.
    #[tokio::test(start_paused = true)]
    async fn a_market_whose_leg_is_removed_during_the_landed_cancel_is_still_swept() {
        let mut b = leg("b", dec!(0.01));
        b.token_id = OTHER_TOKEN.into();
        let e = env(vec![leg("a", dec!(0.01)), b]);
        let (fake, take) = a_post_out(&e).await;
        fake.open.lock().unwrap().insert(OTHER_TOKEN.into(), vec!["0xstray".into()]);
        e.state.write().await.reconcile_tokens.insert(OTHER_TOKEN.into());
        let release = Arc::new(Notify::new());
        let first = Mutex::new(Some(FirstCancel::Held(Arc::clone(&release))));
        let api = Arc::new(SlowToList { fake: Arc::clone(&fake), first });
        let shutdown = shut_down(&e, &api);
        tokio::time::sleep(Duration::from_secs(1)).await;
        take.notify_one(); // a's order lands during the wait
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(api.first.lock().unwrap().is_none() && !shutdown.is_finished(), "the landed cancel is held");
        remove_idle_leg(&e, "b").await;
        release.notify_one();
        tokio::time::timeout(Duration::from_secs(60), shutdown).await.unwrap().unwrap();
        assert!(fake.open.lock().unwrap().get(OTHER_TOKEN).is_none_or(|ids| ids.is_empty()), "left on the book");
        assert_eq!(*fake.bulk_cancelled.lock().unwrap(), vec![FIRST_ORDER.to_string(), "0xstray".to_string()]);
    }

    /// What the dashboard's Remove does to a leg with no order: it is gone
    /// from the legs at once.
    async fn remove_idle_leg(e: &Env, id: &str) {
        let mut s = e.state.write().await;
        s.configs.retain(|c| c.id != id);
        s.order_status.remove(id);
    }

    /// As above, but b is removed during the settle wait, while a's POST is
    /// still out. The sweep read its markets after that wait and left b's out;
    /// it now reads them at the stop.
    #[tokio::test(start_paused = true)]
    async fn a_market_whose_leg_is_removed_during_the_settle_wait_is_still_swept() {
        let mut b = leg("b", dec!(0.01));
        b.token_id = OTHER_TOKEN.into();
        let e = env(vec![leg("a", dec!(0.01)), b]);
        let (api, take) = a_post_out(&e).await;
        api.open.lock().unwrap().insert(OTHER_TOKEN.into(), vec!["0xstray".into()]);
        e.state.write().await.reconcile_tokens.insert(OTHER_TOKEN.into());
        let shutdown = shut_down(&e, &api);
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(!shutdown.is_finished(), "waits for a's POST");
        remove_idle_leg(&e, "b").await;
        take.notify_one(); // a's order lands during the wait
        tokio::time::timeout(Duration::from_secs(60), shutdown).await.unwrap().unwrap();
        assert!(api.open.lock().unwrap().get(OTHER_TOKEN).is_none_or(|ids| ids.is_empty()), "left on the book");
        assert_eq!(*api.bulk_cancelled.lock().unwrap(), vec![FIRST_ORDER.to_string(), "0xstray".to_string()]);
    }

    /// Leg a's order rests when the stop comes and is cancelled at once, that
    /// cancel gets no clear answer, and the sweep's listing doesn't show the
    /// order. The sweep cancelled only what it listed, so the order rested
    /// after exit. The sweep now cancels it too.
    #[tokio::test(start_paused = true)]
    async fn an_order_tracked_at_the_stop_whose_cancel_is_unclear_is_cancelled_by_the_sweep_though_not_listed() {
        for first in [FirstCancel::Fails, FirstCancel::Unanswered, FirstCancel::NotConfirmed] {
            let label = format!("{first:?}");
            let e = env(vec![leg("a", dec!(0.01))]);
            let fake = exchange();
            let order_id = fake.place_buy(TOKEN, dec!(0.2), dec!(750)).await.unwrap();
            e.state.write().await.order_status.insert("a".into(), OrderStatus::Live { order_id, price: dec!(0.2) });
            let api = Arc::new(SlowToList { fake: Arc::clone(&fake), first: Mutex::new(Some(first)) });
            tokio::time::timeout(Duration::from_secs(60), shut_down(&e, &api)).await.unwrap().unwrap();
            assert!(api.first.lock().unwrap().is_none(), "{label}: never cancelled at the stop");
            let sent = fake.bulk_cancelled.lock().unwrap().clone();
            assert_eq!(sent, vec![FIRST_ORDER.to_string()], "{label}: not cancelled again");
            assert!(fake.open.lock().unwrap().get(TOKEN).is_none_or(|ids| ids.is_empty()), "{label}: left on the book");
        }
    }

    /// The sweep's cancel by id of an order that may still be open isn't
    /// confirmed either: the order is sent once more, after the listings.
    #[tokio::test]
    async fn an_order_the_sweeps_cancel_by_id_does_not_confirm_is_sent_again() {
        let fake = exchange();
        fake.place_buy(TOKEN, dec!(0.2), dec!(750)).await.unwrap();
        let api = SlowToList { fake: Arc::clone(&fake), first: Mutex::new(Some(FirstCancel::NotConfirmed)) };
        let (tokens, maybe_open) = (vec![TOKEN.to_string()], vec![FIRST_ORDER.to_string()]);
        super::shutdown_sweep(&api, &tokens, &[], &maybe_open, &[], &mut Vec::new()).await.unwrap();
        assert!(api.first.lock().unwrap().is_none(), "cancelled by id first");
        assert_eq!(*fake.bulk_cancelled.lock().unwrap(), vec![FIRST_ORDER.to_string()], "not sent again");
        assert!(fake.open.lock().unwrap().get(TOKEN).is_none_or(|ids| ids.is_empty()), "left on the book");
    }

    /// As above, on three markets whose listings each take 7 s (inside the
    /// executor's 10 s limit). The sweep listed them all before its one
    /// cancel and its 20 s ran out first, so the order was never cancelled
    /// again. It is now cancelled by id before the sweep lists anything.
    #[tokio::test(start_paused = true)]
    async fn an_unconfirmed_order_is_cancelled_again_before_slow_listings_use_up_the_sweep() {
        let (mut b, mut c) = (leg("b", dec!(0.01)), leg("c", dec!(0.01)));
        (b.token_id, c.token_id) = (OTHER_TOKEN.into(), "third-token".into());
        let e = env(vec![leg("a", dec!(0.01)), b, c]);
        let fake = exchange();
        let order_id = fake.place_buy(TOKEN, dec!(0.2), dec!(750)).await.unwrap();
        e.state.write().await.order_status.insert("a".into(), OrderStatus::Live { order_id, price: dec!(0.2) });
        let listing = Arc::new(Notify::new());
        *fake.list_gate.lock().unwrap() = Some(Arc::clone(&listing));
        let slow_listings = tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(7)).await;
                listing.notify_one(); // one listing answers every 7 s
            }
        });
        let api = Arc::new(SlowToList { fake: Arc::clone(&fake), first: Mutex::new(Some(FirstCancel::Fails)) });
        tokio::time::timeout(Duration::from_secs(60), shut_down(&e, &api)).await.unwrap().unwrap();
        slow_listings.abort();
        assert_eq!(*fake.bulk_cancelled.lock().unwrap(), vec![FIRST_ORDER.to_string()], "not cancelled again");
        assert!(fake.open.lock().unwrap().get(TOKEN).is_none_or(|ids| ids.is_empty()), "left on the book");
    }

    /// Polymarket takes leg a's order and the reply comes in just as the stop
    /// does: the write that records it Live queues right behind shutdown's.
    /// Leg b's POST is still out. Shutdown read the orders held in that same
    /// write, saw a still placing, and cancelled its order only after b's
    /// placement. It reads them after the stop again, and cancels it at once.
    #[tokio::test(start_paused = true)]
    async fn an_order_recorded_live_just_behind_the_stop_is_cancelled_at_once() {
        let mut b = leg("b", dec!(0.01));
        b.token_id = OTHER_TOKEN.into();
        let e = env(vec![leg("a", dec!(0.01)), b]);
        let (api, take) = a_post_out(&e).await;
        let reply = Arc::new(Notify::new());
        *api.place_gate.lock().unwrap() = Some(Arc::clone(&reply));
        take.notify_one(); // Polymarket takes a's order; the reply is held
        tokio::time::sleep(Duration::from_millis(10)).await;
        // b quotes 20¢ on its own market; its POST waits before Polymarket takes it.
        let mut book = TokenBook { best_bid: Some(dec!(0.23)), best_ask: Some(dec!(0.24)), ..Default::default() };
        book.bids.insert(dec!(0.23), dec!(3000));
        e.state.write().await.books.insert(OTHER_TOKEN.into(), book);
        let place_b = Decision {
            config_id: "b".into(),
            action: QuoteAction::Place { price: dec!(0.2) },
            token_id: OTHER_TOKEN.into(),
            tick_size: dec!(0.01),
        };
        runner::execute(vec![place_b], &api, &e.state, &e.alerter, &Arc::new(Notify::new())).await;
        tokio::time::sleep(Duration::from_millis(10)).await;
        let held = e.state.read().await; // shutdown's write, then a's, queue behind this
        let shutdown = shut_down(&e, &api);
        tokio::time::sleep(Duration::from_millis(10)).await;
        reply.notify_one(); // a's reply comes in
        tokio::time::sleep(Duration::from_millis(10)).await;
        drop(held);
        tokio::time::sleep(Duration::from_secs(1)).await;
        let sent = api.bulk_cancelled.lock().unwrap().clone();
        assert_eq!(sent, vec![FIRST_ORDER.to_string()], "not cancelled while b's POST is out");
        tokio::time::timeout(Duration::from_secs(60), shutdown).await.unwrap().unwrap();
    }

    /// An order of ours rests on a market no leg farms at the stop (its leg
    /// was removed while its POST went unclear). During the settle wait a leg
    /// on that market is added again. The sweep listed only the markets
    /// farmed at the stop and left the order; it lists those added since too.
    #[tokio::test(start_paused = true)]
    async fn a_market_added_during_shutdown_is_still_swept() {
        let e = env(vec![leg("a", dec!(0.01))]);
        let (api, take) = a_post_out(&e).await;
        api.open.lock().unwrap().insert(OTHER_TOKEN.into(), vec!["0xold".into()]);
        let shutdown = shut_down(&e, &api);
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(!shutdown.is_finished(), "waits for a's POST");
        {
            // What Add does: the leg is farmed at once.
            let mut b = leg("b", dec!(0.01));
            b.token_id = OTHER_TOKEN.into();
            let mut s = e.state.write().await;
            s.order_status.insert("b".into(), OrderStatus::Idle);
            s.configs.push(b);
        }
        take.notify_one(); // a's order lands during the wait
        tokio::time::timeout(Duration::from_secs(60), shutdown).await.unwrap().unwrap();
        assert!(api.open.lock().unwrap().get(OTHER_TOKEN).is_none_or(|ids| ids.is_empty()), "left on the book");
        assert_eq!(*api.bulk_cancelled.lock().unwrap(), vec![FIRST_ORDER.to_string(), "0xold".to_string()]);
    }

    /// `api`, where every listing takes `list` and every bulk cancel's answer
    /// takes `cancel` (the cancel itself is done at once).
    struct Slow<A> {
        api: A,
        list: Duration,
        cancel: Duration,
    }

    impl<A: OrderApi> OrderApi for Slow<A> {
        fn sdk_tick(&self, t: &str) -> impl Future<Output = Result<Decimal>> + Send {
            self.api.sdk_tick(t)
        }
        fn refresh_tick(&self, t: &str) -> impl Future<Output = Result<Decimal>> + Send {
            self.api.refresh_tick(t)
        }
        fn place_buy(&self, t: &str, price: Decimal, shares: Decimal) -> impl Future<Output = Result<String>> + Send {
            self.api.place_buy(t, price, shares)
        }
        fn cancel(&self, o: &str) -> impl Future<Output = Result<Fate>> + Send {
            self.api.cancel(o)
        }
        fn cancel_verified(&self, o: &str) -> impl Future<Output = Result<Fate>> + Send {
            self.api.cancel_verified(o)
        }
        fn order_gone(&self, o: &str) -> impl Future<Output = Result<Fate>> + Send {
            self.api.order_gone(o)
        }
        fn open_orders(&self, t: &str) -> impl Future<Output = Result<Vec<String>>> + Send {
            let (listing, wait) = (self.api.open_orders(t), self.list);
            async move {
                tokio::time::sleep(wait).await;
                listing.await
            }
        }
        fn cancel_many(&self, ids: &[String]) -> impl Future<Output = Result<Bulk>> + Send {
            let (call, wait) = (self.api.cancel_many(ids), self.cancel);
            async move {
                let answer = call.await;
                tokio::time::sleep(wait).await;
                answer
            }
        }
    }

    /// Leg a's order is held at the stop and its cancel fails. An order no
    /// leg tracks (a placement whose reply was lost) rests on b's market. Each
    /// listing takes 7 s and each cancel's answer 8 s. The sweep waited for
    /// its cancel by id before listing, so its 20 s ran out before the cancel
    /// of what it listed and the untracked order rested after exit.
    #[tokio::test(start_paused = true)]
    async fn a_slow_cancel_by_id_does_not_hold_up_the_sweeps_listings() {
        let mut b = leg("b", dec!(0.01));
        b.token_id = OTHER_TOKEN.into();
        let e = env(vec![leg("a", dec!(0.01)), b]);
        let fake = exchange();
        let order_id = fake.place_buy(TOKEN, dec!(0.2), dec!(750)).await.unwrap();
        e.state.write().await.order_status.insert("a".into(), OrderStatus::Live { order_id, price: dec!(0.2) });
        fake.open.lock().unwrap().insert(OTHER_TOKEN.into(), vec!["0xlost".into()]);
        let api = Arc::new(Slow {
            api: SlowToList { fake: Arc::clone(&fake), first: Mutex::new(Some(FirstCancel::Fails)) },
            list: Duration::from_secs(7),
            cancel: Duration::from_secs(8),
        });
        tokio::time::timeout(Duration::from_secs(60), shut_down(&e, &api)).await.unwrap().unwrap();
        assert!(fake.open.lock().unwrap().get(OTHER_TOKEN).is_none_or(|ids| ids.is_empty()), "left on the book");
        assert_eq!(*fake.bulk_cancelled.lock().unwrap(), vec![FIRST_ORDER.to_string(), "0xlost".to_string()]);
    }

    /// Polymarket cancels at once but answers each cancel only after 25 s,
    /// past every limit (the executor's retries of one call take as long).
    /// Leg a's order, cancelled at the stop, is so never confirmed, and an
    /// order no leg tracks rests on b's market. The sweep sent the cancel of
    /// what it listed only once its cancel by id had answered, and its 20 s
    /// ran out first: the untracked order rested after exit.
    #[tokio::test(start_paused = true)]
    async fn a_cancel_by_id_with_no_answer_does_not_hold_up_the_cancel_of_a_listed_stray() {
        let mut b = leg("b", dec!(0.01));
        b.token_id = OTHER_TOKEN.into();
        let e = env(vec![leg("a", dec!(0.01)), b]);
        let fake = exchange();
        let order_id = fake.place_buy(TOKEN, dec!(0.2), dec!(750)).await.unwrap();
        e.state.write().await.order_status.insert("a".into(), OrderStatus::Live { order_id, price: dec!(0.2) });
        fake.open.lock().unwrap().insert(OTHER_TOKEN.into(), vec!["0xlost".into()]);
        let api = Arc::new(Slow {
            api: SlowToList { fake: Arc::clone(&fake), first: Mutex::new(None) },
            list: Duration::ZERO,
            cancel: Duration::from_secs(25),
        });
        tokio::time::timeout(Duration::from_secs(60), shut_down(&e, &api)).await.unwrap().unwrap();
        assert!(fake.open.lock().unwrap().get(OTHER_TOKEN).is_none_or(|ids| ids.is_empty()), "left on the book");
        let sent = fake.bulk_cancelled.lock().unwrap().clone();
        // a's order is still unconfirmed when b's market is listed: it goes in that cancel too.
        let a = FIRST_ORDER.to_string();
        assert_eq!(sent, vec![a.clone(), a.clone(), "0xlost".to_string(), a]);
    }

    /// The fake exchange, where every bulk cancel fails at once, without
    /// reaching Polymarket, until `until` (an outage answered with 5xx).
    struct Outage {
        fake: Arc<Fake>,
        until: Instant,
    }

    impl OrderApi for Outage {
        fn sdk_tick(&self, t: &str) -> impl Future<Output = Result<Decimal>> + Send {
            self.fake.sdk_tick(t)
        }
        fn refresh_tick(&self, t: &str) -> impl Future<Output = Result<Decimal>> + Send {
            self.fake.refresh_tick(t)
        }
        fn place_buy(&self, t: &str, price: Decimal, shares: Decimal) -> impl Future<Output = Result<String>> + Send {
            self.fake.place_buy(t, price, shares)
        }
        fn cancel(&self, o: &str) -> impl Future<Output = Result<Fate>> + Send {
            self.fake.cancel(o)
        }
        fn cancel_verified(&self, o: &str) -> impl Future<Output = Result<Fate>> + Send {
            self.fake.cancel_verified(o)
        }
        fn order_gone(&self, o: &str) -> impl Future<Output = Result<Fate>> + Send {
            self.fake.order_gone(o)
        }
        fn open_orders(&self, t: &str) -> impl Future<Output = Result<Vec<String>>> + Send {
            self.fake.open_orders(t)
        }
        fn cancel_many(&self, ids: &[String]) -> impl Future<Output = Result<Bulk>> + Send {
            let (down, call) = (Instant::now() < self.until, self.fake.cancel_many(ids));
            async move {
                if down {
                    return Err(eyre::eyre!("Status: error(502) making DELETE call to /orders"));
                }
                call.await
            }
        }
    }

    /// Leg a's order rests when the stop comes, and is listed. Polymarket's
    /// cancels fail at once for the first 3 s (an outage), and the listing
    /// takes 7 s. The cancel at the stop, the sweep's cancel by id and its
    /// retry all failed inside those 3 s, and the cancel of what was listed
    /// left the order out (it was the cancel by id's): it rested after exit.
    #[tokio::test(start_paused = true)]
    async fn a_listed_order_whose_cancels_fail_in_a_short_outage_is_cancelled_after_the_listings() {
        let e = env(vec![leg("a", dec!(0.01))]);
        let fake = exchange();
        let order_id = fake.place_buy(TOKEN, dec!(0.2), dec!(750)).await.unwrap();
        e.state.write().await.order_status.insert("a".into(), OrderStatus::Live { order_id, price: dec!(0.2) });
        let outage = Outage { fake: Arc::clone(&fake), until: Instant::now() + Duration::from_secs(3) };
        let api = Arc::new(Slow { api: outage, list: Duration::from_secs(7), cancel: Duration::ZERO });
        tokio::time::timeout(Duration::from_secs(60), shut_down(&e, &api)).await.unwrap().unwrap();
        assert!(fake.open.lock().unwrap().get(TOKEN).is_none_or(|ids| ids.is_empty()), "left on the book");
        assert_eq!(*fake.bulk_cancelled.lock().unwrap(), vec![FIRST_ORDER.to_string()]);
    }

    /// The fake exchange for the sweep's timing cases. Each bulk cancel that
    /// holds `watched` is answered by the next of `answers`, as
    /// [`FirstCancel`] says, and like any other once they are used up. A
    /// cancel that reaches Polymarket is done at once and answered after
    /// `reply`; until `outage_ends` every cancel fails at once, without
    /// reaching it (a 5xx outage). A listing takes `list`, never answers for
    /// `stalled`, fails for `unlistable`, and doesn't show `watched` if
    /// `hidden`. With `lagging`, a listing still shows the orders cancelled,
    /// and a cancel of one already cancelled gets an unclear answer.
    struct Scripted {
        fake: Arc<Fake>,
        watched: String,
        answers: Mutex<VecDeque<FirstCancel>>,
        reply: Duration,
        outage_ends: Instant,
        list: Duration,
        stalled: Option<String>,
        unlistable: Option<String>,
        hidden: bool,
        lagging: bool,
        /// (market, order) cancelled so far, for `lagging`.
        cancelled: Mutex<Vec<(String, String)>>,
        /// Every listing and bulk cancel, as called.
        calls: Mutex<Vec<String>>,
    }

    /// [`Scripted`] with [`FIRST_ORDER`] watched and nothing slow or failing.
    fn scripted(fake: &Arc<Fake>, answers: impl IntoIterator<Item = FirstCancel>) -> Scripted {
        Scripted {
            fake: Arc::clone(fake),
            watched: FIRST_ORDER.into(),
            answers: Mutex::new(answers.into_iter().collect()),
            reply: Duration::ZERO,
            outage_ends: Instant::now(),
            list: Duration::ZERO,
            stalled: None,
            unlistable: None,
            hidden: false,
            lagging: false,
            cancelled: Mutex::new(Vec::new()),
            calls: Mutex::new(Vec::new()),
        }
    }

    impl Scripted {
        /// Notes the orders a cancel that reaches Polymarket takes off the
        /// book. Returns those it had cancelled already, for `lagging`.
        fn cancelled_again(&self, ids: &[String]) -> Vec<String> {
            if !self.lagging {
                return Vec::new();
            }
            let open = self.fake.open.lock().unwrap();
            let mut cancelled = self.cancelled.lock().unwrap();
            let again = ids.iter().filter(|id| cancelled.iter().any(|(_, c)| c == *id)).cloned().collect();
            for (market, listed) in open.iter() {
                cancelled.extend(listed.iter().filter(|id| ids.contains(id)).map(|id| (market.clone(), id.clone())));
            }
            again
        }
    }

    impl OrderApi for Scripted {
        fn sdk_tick(&self, t: &str) -> impl Future<Output = Result<Decimal>> + Send {
            self.fake.sdk_tick(t)
        }
        fn refresh_tick(&self, t: &str) -> impl Future<Output = Result<Decimal>> + Send {
            self.fake.refresh_tick(t)
        }
        fn place_buy(&self, t: &str, price: Decimal, shares: Decimal) -> impl Future<Output = Result<String>> + Send {
            self.fake.place_buy(t, price, shares)
        }
        fn cancel(&self, o: &str) -> impl Future<Output = Result<Fate>> + Send {
            self.fake.cancel(o)
        }
        fn cancel_verified(&self, o: &str) -> impl Future<Output = Result<Fate>> + Send {
            self.fake.cancel_verified(o)
        }
        fn order_gone(&self, o: &str) -> impl Future<Output = Result<Fate>> + Send {
            self.fake.order_gone(o)
        }
        fn open_orders(&self, t: &str) -> impl Future<Output = Result<Vec<String>>> + Send {
            self.calls.lock().unwrap().push(format!("list {t}"));
            let (stalled, fails) = (self.stalled.as_deref() == Some(t), self.unlistable.as_deref() == Some(t));
            let lagging: Vec<String> =
                self.cancelled.lock().unwrap().iter().filter(|(m, _)| m == t).map(|(_, id)| id.clone()).collect();
            let listing = self.fake.open_orders(t);
            async move {
                if stalled {
                    return std::future::pending().await;
                }
                tokio::time::sleep(self.list).await;
                if fails {
                    return Err(eyre::eyre!("Internal: error sending request"));
                }
                let shown = listing.await?.into_iter().chain(lagging);
                Ok(shown.filter(|id| !self.hidden || *id != self.watched).collect())
            }
        }
        fn cancel_many(&self, ids: &[String]) -> impl Future<Output = Result<Bulk>> + Send {
            self.calls.lock().unwrap().push(format!("cancel {ids:?}"));
            let down = Instant::now() < self.outage_ends;
            let answer =
                if !down && ids.contains(&self.watched) { self.answers.lock().unwrap().pop_front() } else { None };
            let ids = ids.to_vec();
            async move {
                if ids.is_empty() {
                    return Ok(Vec::new().into()); // the executor sends nothing
                }
                if down {
                    return Err(eyre::eyre!("Status: error(502) making DELETE call to /orders"));
                }
                match answer {
                    Some(FirstCancel::Fails) => return Err(eyre::eyre!("Internal: error sending request")),
                    Some(FirstCancel::Unanswered) => return std::future::pending().await,
                    Some(FirstCancel::NotConfirmed) => return Ok(ids.into()),
                    Some(FirstCancel::Held(gate)) => gate.notified().await,
                    None => {}
                }
                let again = self.cancelled_again(&ids);
                self.fake.cancel_many(&ids).await?;
                tokio::time::sleep(self.reply).await;
                Ok(again.into())
            }
        }
    }

    /// Every order left on the fake exchange's book.
    fn left_on_book(fake: &Fake) -> Vec<String> {
        fake.open.lock().unwrap().values().flatten().cloned().collect()
    }

    /// Legs a and b, on two markets.
    fn two_legs() -> Env {
        let mut b = leg("b", dec!(0.01));
        b.token_id = OTHER_TOKEN.into();
        env(vec![leg("a", dec!(0.01)), b])
    }

    /// The fake exchange, where leg a's order ([`FIRST_ORDER`]) rests.
    async fn a_resting(e: &Env) -> Arc<Fake> {
        let fake = exchange();
        let order_id = fake.place_buy(TOKEN, dec!(0.2), dec!(750)).await.unwrap();
        e.state.write().await.order_status.insert("a".into(), OrderStatus::Live { order_id, price: dec!(0.2) });
        fake
    }

    /// Case 8: leg a's order rests, and its cancels at the stop and by id
    /// fail. An order no leg tracks rests on b's market. Each listing takes
    /// 6.5 s and each cancel's answer 8 s (the cancel is done at once).
    async fn a_slow_answer_to_the_cancel_of_a_listed_stray(hidden: bool) {
        let e = two_legs();
        let fake = a_resting(&e).await;
        fake.open.lock().unwrap().insert(OTHER_TOKEN.into(), vec!["0xlost".into()]);
        let api = Arc::new(Scripted {
            list: Duration::from_millis(6500),
            reply: Duration::from_secs(8),
            hidden,
            ..scripted(&fake, [FirstCancel::Fails, FirstCancel::Fails])
        });
        tokio::time::timeout(Duration::from_secs(60), shut_down(&e, &api)).await.unwrap().unwrap();
        assert_eq!(left_on_book(&fake), Vec::<String>::new(), "hidden: {hidden}");
        let alerts = alerts(&e);
        assert!(alerts.contains("Shutdown couldn't confirm all orders are gone (no answer)"), "{alerts:?}");
    }

    /// Case 8, a's order listed. The sweep left it out of the cancel of what
    /// it listed (13 s) and sent it again only after that cancel's answer
    /// (21 s), past its 20 s: the order rested after exit. It now goes in
    /// that cancel.
    #[tokio::test(start_paused = true)]
    async fn an_unconfirmed_listed_order_goes_in_the_cancel_of_a_listed_stray_not_after_its_answer() {
        a_slow_answer_to_the_cancel_of_a_listed_stray(false).await;
    }

    /// Case 8, a's order not listed (a listing can lag a new order): as above.
    #[tokio::test(start_paused = true)]
    async fn an_unconfirmed_unlisted_order_goes_in_the_cancel_of_a_listed_stray_not_after_its_answer() {
        a_slow_answer_to_the_cancel_of_a_listed_stray(true).await;
    }

    /// Case 7, a's order not listed. Polymarket's cancels fail at once for
    /// the first 3 s (an outage) and the listing takes 7 s: the cancels at
    /// the stop and by id fail. Cancelling only what was listed left the
    /// order resting after exit; it now goes in the cancel sent once the
    /// listing is done.
    #[tokio::test(start_paused = true)]
    async fn an_unlisted_order_whose_cancels_fail_in_a_short_outage_is_cancelled_after_the_listings() {
        let e = env(vec![leg("a", dec!(0.01))]);
        let fake = a_resting(&e).await;
        let api = Arc::new(Scripted {
            outage_ends: Instant::now() + Duration::from_secs(3),
            list: Duration::from_secs(7),
            hidden: true,
            ..scripted(&fake, [])
        });
        tokio::time::timeout(Duration::from_secs(60), shut_down(&e, &api)).await.unwrap().unwrap();
        assert_eq!(left_on_book(&fake), Vec::<String>::new());
        assert!(!alerts(&e).contains("couldn't confirm"), "{}", alerts(&e));
    }

    /// An order can be in two cancels at once. The landed order's cancel
    /// fails; the sweep's cancel of it by id is held on its way, and the
    /// cancel sent once a's market is listed (5 s) gets there first and is
    /// confirmed. The held one then gets a second cancel's unclear answer
    /// while b's market (its leg removed during the wait) is still listed.
    /// One answer doesn't undo another: the sweep is clean.
    #[tokio::test(start_paused = true)]
    async fn a_late_unclear_answer_to_a_second_cancel_does_not_undo_a_confirmed_one() {
        let e = two_legs();
        let (fake, take) = a_post_out(&e).await;
        let held = Arc::new(Notify::new());
        let api = Arc::new(Scripted {
            list: Duration::from_secs(5),
            lagging: true,
            ..scripted(&fake, [FirstCancel::Fails, FirstCancel::Held(Arc::clone(&held))])
        });
        let shutdown = shut_down(&e, &api);
        tokio::time::sleep(Duration::from_secs(1)).await;
        remove_idle_leg(&e, "b").await;
        take.notify_one(); // a's order lands during the wait
        tokio::time::sleep(Duration::from_secs(8)).await;
        held.notify_one();
        tokio::time::sleep(Duration::from_millis(10)).await;
        assert!(!shutdown.is_finished(), "b's market is still listed");
        tokio::time::timeout(Duration::from_secs(60), shutdown).await.unwrap().unwrap();
        assert_eq!(left_on_book(&fake), Vec::<String>::new());
        let alerts = alerts(&e);
        assert!(!alerts.contains("couldn't confirm") && !alerts.contains("not confirmed"), "{alerts:?}");
    }

    /// A listing can lag a cancel. a's cancel at the stop fails, the sweep's
    /// cancel by id confirms it, and the listing after that still shows it.
    /// It isn't sent again (the unclear answer would read as not cancelled).
    #[tokio::test(start_paused = true)]
    async fn an_order_the_sweep_confirmed_gone_is_not_sent_again_when_a_lagging_listing_shows_it() {
        let e = env(vec![leg("a", dec!(0.01))]);
        let fake = a_resting(&e).await;
        let api =
            Arc::new(Scripted { list: Duration::from_secs(1), lagging: true, ..scripted(&fake, [FirstCancel::Fails]) });
        tokio::time::timeout(Duration::from_secs(60), shut_down(&e, &api)).await.unwrap().unwrap();
        assert_eq!(*fake.bulk_cancelled.lock().unwrap(), vec![FIRST_ORDER.to_string()], "sent again");
        let alerts = alerts(&e);
        assert!(!alerts.contains("couldn't confirm") && !alerts.contains("not confirmed"), "{alerts:?}");
    }

    /// a's order rests and is listed; its cancel at the stop fails, and the
    /// sweep's cancel by id is never answered. The sweep left the order out
    /// of the cancel of what was listed and waited for that answer until its
    /// 20 s ran out: the order rested after exit. It now goes in that
    /// cancel, and once all is confirmed the sweep is done, clean.
    #[tokio::test(start_paused = true)]
    async fn a_cancel_by_id_with_no_answer_does_not_hold_up_a_sweep_that_confirmed_everything() {
        let e = env(vec![leg("a", dec!(0.01))]);
        let fake = a_resting(&e).await;
        let api = Arc::new(scripted(&fake, [FirstCancel::Fails, FirstCancel::Unanswered]));
        let started = Instant::now();
        tokio::time::timeout(Duration::from_secs(60), shut_down(&e, &api)).await.unwrap().unwrap();
        assert_eq!(left_on_book(&fake), Vec::<String>::new());
        assert!(started.elapsed() < Duration::from_secs(1), "took {:?}", started.elapsed());
        let alerts = alerts(&e);
        assert!(!alerts.contains("couldn't confirm") && !alerts.contains("not confirmed"), "{alerts:?}");
    }

    /// b's market can't be listed, a's order isn't listed, and its cancels at
    /// the stop and by id fail. It still goes in the cancel sent once the
    /// listings are done, and the market not listed is reported.
    #[tokio::test(start_paused = true)]
    async fn a_market_that_cannot_be_listed_does_not_hold_back_an_unconfirmed_order() {
        let e = two_legs();
        let fake = a_resting(&e).await;
        let api = Arc::new(Scripted {
            hidden: true,
            unlistable: Some(OTHER_TOKEN.into()),
            ..scripted(&fake, [FirstCancel::Fails, FirstCancel::Fails])
        });
        tokio::time::timeout(Duration::from_secs(60), shut_down(&e, &api)).await.unwrap().unwrap();
        assert_eq!(left_on_book(&fake), Vec::<String>::new());
        let alerts = alerts(&e);
        assert!(alerts.contains("couldn't confirm all orders are gone (could not list the open orders of 1 market(s))"));
    }

    /// An outage over every cancel: Polymarket's cancels fail at once for
    /// 10 s, and the listing takes 7 s. a's order rests (as before) and
    /// shutdown says so; the sweep is never reported clean.
    #[tokio::test(start_paused = true)]
    async fn an_outage_over_every_cancel_of_the_sweep_is_reported_not_swept_clean() {
        let e = env(vec![leg("a", dec!(0.01))]);
        let fake = a_resting(&e).await;
        let api = Arc::new(Scripted {
            outage_ends: Instant::now() + Duration::from_secs(10),
            list: Duration::from_secs(7),
            ..scripted(&fake, [])
        });
        tokio::time::timeout(Duration::from_secs(60), shut_down(&e, &api)).await.unwrap().unwrap();
        assert_eq!(left_on_book(&fake), vec![FIRST_ORDER.to_string()]);
        let alerts = alerts(&e);
        assert!(alerts.contains("Shutdown couldn't confirm all orders are gone (Status: error(502)"), "{alerts:?}");
    }

    /// Leg b is removed during the wait and its market's listing then never
    /// answers. An order no leg tracks rests on a's market. The sweep listed
    /// every market before its one cancel of what it found, so that stalled
    /// listing held the cancel back and the order rested after exit. The
    /// markets farmed now are listed, and what they show cancelled, first.
    #[tokio::test(start_paused = true)]
    async fn a_stalled_listing_of_a_market_removed_during_shutdown_does_not_hold_up_a_listed_stray() {
        let e = two_legs();
        let (fake, take) = a_post_out(&e).await;
        fake.open.lock().unwrap().entry(TOKEN.into()).or_default().push("0xstray".into());
        let api = Arc::new(Scripted { stalled: Some(OTHER_TOKEN.into()), ..scripted(&fake, []) });
        let shutdown = shut_down(&e, &api);
        tokio::time::sleep(Duration::from_secs(1)).await;
        remove_idle_leg(&e, "b").await;
        take.notify_one(); // a's order lands during the wait
        tokio::time::timeout(Duration::from_secs(60), shutdown).await.unwrap().unwrap();
        assert_eq!(left_on_book(&fake), Vec::<String>::new());
        assert!(alerts(&e).contains("(no answer)"), "b's market never listed");
    }

    /// Unchanged: startup lists each market in turn, then sends one cancel
    /// of all it found (even of nothing). The cancel's error, then a market
    /// not listed, then an order not cancelled is what fails it.
    #[tokio::test]
    async fn startup_lists_each_market_then_cancels_what_it_found_and_fails_as_before() {
        let tokens = [TOKEN.to_string(), OTHER_TOKEN.to_string()];
        let book = |orders: bool| {
            let fake = Fake::new(dec!(0.01), dec!(0.01));
            if orders {
                let mut open = fake.open.lock().unwrap();
                open.insert(TOKEN.into(), vec!["x".into()]);
                open.insert(OTHER_TOKEN.into(), vec!["y".into()]);
            }
            fake
        };
        let calls =
            |cancel: &str| vec![format!("list {TOKEN}"), format!("list {OTHER_TOKEN}"), format!("cancel {cancel}")];
        let unlistable = Some(OTHER_TOKEN.to_string());
        let not_confirmed = || Scripted { watched: "x".into(), ..scripted(&book(true), [FirstCancel::NotConfirmed]) };

        assert_eq!(startup(scripted(&book(true), []), &tokens).await, (Ok(()), calls(r#"["x", "y"]"#)));
        assert_eq!(startup(scripted(&book(false), []), &tokens).await, (Ok(()), calls("[]")));
        let outage = Instant::now() + Duration::from_secs(1);
        let down = Scripted { unlistable: unlistable.clone(), outage_ends: outage, ..scripted(&book(true), []) };
        let failed = Err("Status: error(502) making DELETE call to /orders".to_string());
        assert_eq!(startup(down, &tokens).await, (failed, calls(r#"["x"]"#)));
        let unlisted = Scripted { unlistable, ..not_confirmed() };
        let failed = Err("could not list the open orders of 1 market(s)".to_string());
        assert_eq!(startup(unlisted, &tokens).await, (failed, calls(r#"["x"]"#)));
        let failed = Err("2 open order(s) could not be cancelled".to_string());
        assert_eq!(startup(not_confirmed(), &tokens).await, (failed, calls(r#"["x", "y"]"#)));
        assert_eq!(startup(scripted(&book(true), []), &[]).await, (Ok(()), vec![]), "no market farmed");
    }

    /// Startup's check on `tokens` through `api`: its result, and every call it made.
    async fn startup(api: Scripted, tokens: &[String]) -> (std::result::Result<(), String>, Vec<String>) {
        let result = super::cancel_orders_for_tokens(&api, tokens).await.map_err(|e| e.to_string());
        let calls = api.calls.lock().unwrap().clone();
        (result, calls)
    }

    /// Unchanged: with no placement call out shutdown doesn't wait, and one
    /// that ends within 5 s is waited for as before. The orders tracked are
    /// cancelled, then the sweep cancels any other order on the market, and
    /// nothing more is reported.
    #[tokio::test(start_paused = true)]
    async fn shutdown_with_no_call_out_or_one_that_ends_within_5s_is_unchanged() {
        let e = env(vec![leg("a", dec!(0.01))]);
        let api = exchange();
        let id = api.place_buy(TOKEN, dec!(0.2), dec!(750)).await.unwrap();
        e.state.write().await.order_status.insert("a".into(), OrderStatus::Live { order_id: id, price: dec!(0.2) });
        api.open.lock().unwrap().entry(TOKEN.into()).or_default().push("0xstray".into()); // no leg tracks it
        let started = Instant::now();
        shut_down(&e, &api).await.unwrap();
        assert!(started.elapsed() < Duration::from_millis(100), "waited {:?}", started.elapsed());
        assert_eq!(*api.bulk_cancelled.lock().unwrap(), vec!["0xorder-1".to_string(), "0xstray".to_string()]);
        assert!(api.open_orders(TOKEN).await.unwrap().is_empty());
        assert!(!alerts(&e).contains(STILL_OUT));

        let e = env(vec![leg("a", dec!(0.01))]);
        let (api, take) = a_post_out(&e).await;
        let started = Instant::now();
        let shutdown = shut_down(&e, &api);
        tokio::time::sleep(Duration::from_secs(1)).await;
        take.notify_one();
        shutdown.await.unwrap();
        assert!(started.elapsed() < Duration::from_secs(2), "waited {:?}", started.elapsed());
        assert_eq!(*api.bulk_cancelled.lock().unwrap(), vec!["0xorder-1".to_string()]);
        assert!(api.open_orders(TOKEN).await.unwrap().is_empty());
        assert!(!alerts(&e).contains(STILL_OUT));
    }

    /// Unchanged: a POST Polymarket rejects during the wait is a clear answer
    /// (no order), and a market whose unclear placement was checked clean
    /// before the stop is clear too. Neither makes shutdown report one.
    #[tokio::test(start_paused = true)]
    async fn a_rejected_post_or_a_market_checked_before_the_stop_keeps_shutdown_clean() {
        let e = env(vec![leg("a", dec!(0.01))]);
        let (api, take) = a_post_out(&e).await;
        api.script(Err("invalid order size"));
        let shutdown = shut_down(&e, &api);
        tokio::time::sleep(Duration::from_secs(1)).await;
        take.notify_one(); // rejected
        shutdown.await.unwrap();
        let alerts_rejected = alerts(&e);
        assert!(alerts_rejected.contains("Order placement failed: invalid order size"), "{alerts_rejected:?}");
        assert!(!alerts_rejected.contains(UNCLEAR) && !alerts_rejected.contains(STILL_OUT), "{alerts_rejected:?}");

        let e = env(vec![leg("a", dec!(0.01))]);
        let (api, take) = a_post_out(&e).await;
        api.script(Err("Internal: error sending request"));
        take.notify_one(); // unclear, before the stop
        tokio::time::sleep(Duration::from_secs(3)).await; // its market is checked 2 s later: nothing there
        shut_down(&e, &api).await.unwrap();
        assert!(!alerts(&e).contains(UNCLEAR));
    }
}

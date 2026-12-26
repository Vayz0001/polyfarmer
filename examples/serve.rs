//! Preview the dashboard without booting the trading engine (no wallet needed).
//!
//!   cargo run --example serve
//!   → open http://127.0.0.1:8081, or the printed link on first run (it asks you
//!     to create a password). DASHBOARD_BIND=host:port binds elsewhere.
//!     Uses `data-preview/`, never the bot's own `data/`: with no engine running,
//!     market changes made here would rewrite the bot's markets.json behind its back.
//!
//!   DEMO=1 cargo run --example serve
//!   → a populated dashboard for UI work: real reward-eligible markets with
//!     their live books, fake "live" orders, sample alerts and 30 days of
//!     reward history. Nothing is traded. Uses `data-demo/` (password: demo-password).
//!     Optional: DEMO_WALLET=0x… to show that wallet's public positions/fills.
//!     Optional: DEMO_MARKETS=N to add N synthetic one-leg farms.
//!     Optional: DEMO_ALERTS_EVERY=N sends a live sample alert every N seconds:
//!     four routine order moves on one leg, a fill, a heads-up, in turn (for
//!     the bell, toasts and folded rows).
//!     Optional: DEMO_ALERTS_HISTORY=N writes N older sample alerts on first
//!     run, half of them in the rotated log (for Activity's Load older).
//!     Optional: DEMO_REWARDS=<shape> swaps the sample reward history (and
//!     today's figure) for one of the shapes in `reward_shape`, to check the
//!     rewards charts on awkward data (e.g. DEMO_REWARDS=steady-max-last).
//!     Optional: DEMO_TODAY=<shape> writes today's readings so far (a minute
//!     apart, as the today sampler does) and four days back for the Today
//!     range, from one of the shapes in `today_shape`. Today's figure is then
//!     the latest reading. Unset, no readings are written (an earlier run's
//!     are cleared), so DEMO_REWARDS's figure for today stays as it is.

#![expect(
    clippy::print_stdout,
    clippy::print_stderr,
    reason = "the demo prints its URL, password and setup code for the user"
)]

use std::sync::Arc;
use std::time::Instant;

use chrono::{DateTime, Datelike, Duration, NaiveDate, Utc};
use eyre::{OptionExt, WrapErr};
use polyfarmer::cache::TtlCache;
use polyfarmer::creds::CredentialStore;
use polyfarmer::engine::orderbook::TokenBook;
use polyfarmer::engine::ws_manager::AppState;
use polyfarmer::rewards::lp_rank::LpRank;
use polyfarmer::rewards::{gamma_resolve, market_data, markets_browse};
use polyfarmer::storage::append_alert;
use polyfarmer::types::{Alert, AlertKind, AlertLevel, EnginePhase, MarketConfig, OrderStatus};
use polyfarmer::web::today_samples::{self, Sample};
use polyfarmer::web::{events, router, Caches, WebState};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use tokio::sync::RwLock;

#[tokio::main]
async fn main() -> eyre::Result<()> {
    let demo = std::env::var("DEMO").is_ok_and(|v| v == "1");
    let dir = data_dir(demo);
    let store = CredentialStore::open(dir).wrap_err("open credential store")?;

    let engine = Arc::new(RwLock::new(AppState::new(format!("{dir}/markets.json").into())));
    let (alert_tx, _) = tokio::sync::broadcast::channel(64);
    let mut state = WebState::with_config(
        Arc::new(store),
        Arc::clone(&engine),
        None,
        alert_tx,
        format!("{dir}/alerts.json").into(),
        Arc::new(tokio::sync::Notify::new()),
    );
    // The watchlist is the data dir's own (`{dir}/watchlist.json`, empty until a market is starred).
    if let Some(problem) = state.watchlist.problem() {
        eprintln!("watchlist unavailable: {problem}");
    }
    if demo && std::env::var("DEMO_WALLET").is_err() {
        // Sample reward data never expires, so it isn't replaced by real (empty) reads.
        let forever = std::time::Duration::from_secs(10 * 365 * 86_400);
        state.caches = Arc::new(Caches {
            reward_payouts: Arc::new(TtlCache::new(forever)),
            reward_markets: Arc::new(TtlCache::new(forever)),
            lp_rank: Arc::new(TtlCache::new(forever)),
            ..Caches::default()
        });
    }

    let bind = std::env::var("DASHBOARD_BIND").unwrap_or_else(|_| default_bind().into());
    // As the bot does: alert links default to this dashboard.
    if let Some(local) = polyfarmer::notify::DashboardUrl::from_bind(&bind) {
        let notify = state.notify.clone().with_local_link(local);
        state = state.with_notifications(notify);
    }
    if demo {
        seed_demo(&state, dir).await?;
    } else if !state.store.is_initialized() {
        if let Some(code) = state.store.setup_code() {
            println!("\n  first run — setup code: {code}");
            println!("  open {}\n", first_run_link(&bind, &code));
        }
    }
    events::spawn_state_watcher(state.clone());
    polyfarmer::web::prewarm_browse();

    let listener = tokio::net::TcpListener::bind(&bind).await.wrap_err("bind")?;
    println!("dashboard preview → http://{bind}");
    let svc = router(state).into_make_service_with_connect_info::<std::net::SocketAddr>();
    axum::serve(listener, svc).await.wrap_err("serve")
}

/// One above the bot's default (`127.0.0.1:8080`), so the preview can run next
/// to a bot on the same machine. `DASHBOARD_BIND` overrides it.
fn default_bind() -> &'static str {
    "127.0.0.1:8081"
}

fn first_run_link(bind: &str, code: &str) -> String {
    polyfarmer::app::setup_link(bind, code)
}

fn data_dir(demo: bool) -> &'static str {
    if demo {
        "data-demo"
    } else {
        "data-preview"
    }
}

async fn seed_demo(state: &WebState, dir: &str) -> eyre::Result<()> {
    if !state.store.is_initialized() {
        state.store.set_password("demo-password").wrap_err("set password")?;
    }
    if !state.store.has_wallet() {
        // A throwaway key, never used to trade — only so pages render as configured.
        let key = format!("0x{}", hex::encode(rand::random::<[u8; 32]>()));
        state.store.set_wallet(&key, "0x0000000000000000000000000000000000000001").wrap_err("set wallet")?;
    }
    // DEMO_WALLET=<address> shows that wallet's real public payouts and rank;
    // without it the Rewards page gets sample data.
    let wallet = std::env::var("DEMO_WALLET").ok();
    let sample_rewards = wallet.is_none();
    state.set_wallet_address(Some(wallet.unwrap_or_else(|| DEMO_ADDRESS.into())));
    println!("\n  DEMO mode — password: demo-password\n");

    let extra_markets = match std::env::var("DEMO_MARKETS") {
        Ok(value) => value.parse::<usize>().wrap_err("DEMO_MARKETS must be a non-negative integer")?,
        Err(std::env::VarError::NotPresent) => 0,
        Err(err) => return Err(err).wrap_err("read DEMO_MARKETS"),
    };

    // Top reward markets by daily pool → one both-sides and up to four one-side farms.
    let query = markets_browse::BrowseQuery {
        order_by: Some("rate_per_day".into()),
        position: Some("DESC".into()),
        page_size: Some(12),
        ..Default::default()
    };
    let picks = match markets_browse::browse(&query).await {
        Ok(r) => r.data,
        Err(e) => {
            eprintln!("demo: could not reach Polymarket ({e}) — starting with no markets");
            Vec::new()
        }
    };

    let mut configs: Vec<MarketConfig> = Vec::new();
    let mut statuses = Vec::new();
    let mut books = Vec::new();
    for (n, m) in picks.iter().filter(|m| m.spread < dec!(0.05)).take(5).enumerate() {
        let Ok(mr) = gamma_resolve::market_by_slug(&m.market_slug).await else { continue };
        let legs: Vec<usize> = if n == 0 { vec![0, 1] } else { vec![0] };
        for side in legs {
            let token = mr.token_ids[side].clone();
            let Ok(book) = market_data::fetch_book(&token).await else { continue };
            let Some(bb) = book.best_bid else { continue };
            let distance = (mr.tick_size * dec!(2)).max(dec!(0.01));
            let id = format!("mar_demo_{n}{side}");
            configs.push(MarketConfig {
                id: id.clone(),
                url: format!("https://polymarket.com/event/{}/{}", m.event_slug, m.market_slug),
                label: mr.question.clone(),
                condition_id: mr.condition_id.clone(),
                token_id: token.clone(),
                token_label: mr.outcomes[side].clone(),
                tick_size: mr.tick_size,
                distance,
                min_depth_between: dec!(250),
                order_size: if n == 0 { dec!(150) } else { dec!(100) },
                // The fifth market's leg expired two hours ago (shows Expired / Extend).
                expires_at: match n {
                    2 => Utc::now() + Duration::days(36500),
                    4 => Utc::now() - Duration::hours(2),
                    _ => Utc::now() + Duration::days(6),
                },
                paused: n == 3,
                benchmark_bid: Some(bb),
                max_volatility: if n == 1 { Some(dec!(0.05)) } else { None },
                expiry_told: None,
            });
            let status = match n {
                3 | 4 => OrderStatus::Idle,
                2 => OrderStatus::Placing { price: bb - distance },
                _ => OrderStatus::Live { order_id: format!("0xdemo{n}{side}"), price: bb - distance },
            };
            statuses.push((id, status));
            books.push((token, to_token_book(&book)));
        }
    }

    let expires_at = Utc::now() + Duration::days(6);
    configs.extend((1..=extra_markets).map(|n| MarketConfig {
        id: format!("mar_demo_extra_{n}"),
        url: format!("https://polymarket.com/event/demo-market-{n}"),
        label: format!("Demo market {n:03}"),
        condition_id: format!("0x{n:064x}"),
        token_id: n.to_string(),
        token_label: "Yes".into(),
        tick_size: dec!(0.01),
        distance: dec!(0.02),
        min_depth_between: dec!(250),
        order_size: dec!(100),
        expires_at,
        paused: false,
        benchmark_bid: None,
        max_volatility: None,
        expiry_told: None,
    }));

    {
        let mut s = state.engine.write().await;
        s.configs = configs;
        for (id, st) in statuses {
            s.order_status.insert(id, st);
        }
        for (t, b) in books {
            s.books.insert(t, b);
        }
        s.engine_phase = EnginePhase::Running;
        s.ws_connected = true;
        s.last_ws_msg = Some(Instant::now());
        s.last_heartbeat_ok = Some(Instant::now());
    }

    if sample_rewards {
        let latest = seed_today_samples(dir).await?;
        seed_sample_rewards(state, latest).await?;
    }

    // Sample alerts (only once per demo dir).
    let alerts_path = std::path::PathBuf::from(format!("{dir}/alerts.json"));
    let legs = SampleLegs::of(&state.engine.read().await.configs);
    if !alerts_path.exists() {
        let history_len = match std::env::var("DEMO_ALERTS_HISTORY") {
            Ok(value) => value.parse::<usize>().wrap_err("DEMO_ALERTS_HISTORY must be a non-negative integer")?,
            Err(std::env::VarError::NotPresent) => 0,
            Err(err) => return Err(err).wrap_err("read DEMO_ALERTS_HISTORY"),
        };
        let (label, market) = (legs.a.label.as_str(), Some(legs.a.market.as_str()));
        let mk = |mins: i64, level: AlertLevel, kind: AlertKind, market: Option<&str>, msg: String| Alert {
            ts: Utc::now() - Duration::minutes(mins),
            ..Alert::new(level, kind, market, msg)
        };
        let mut samples = vec![
            mk(400, AlertLevel::Info, AlertKind::Engine, None, "Engine started".into()),
            mk(398, AlertLevel::Info, AlertKind::OrderPlaced, market, format!("Order placed · {label}\nBuy 166.67 Yes @ 45¢ · $75")),
            mk(220, AlertLevel::Info, AlertKind::OrderPlaced, market, format!("Order moved · {label}\nBuy 163.04 Yes @ 46¢ · $75")),
            mk(130, AlertLevel::Warn, AlertKind::Connection, None, "Price feed lost\nCancelling 3 open orders. Reason: stream ended".into()),
            mk(129, AlertLevel::Info, AlertKind::Connection, None, "Price feed back".into()),
            mk(64, AlertLevel::Info, AlertKind::OrderCancelled, market, format!("Order cancelled · {label}\n$75 of Yes — depth ahead fell below your minimum")),
            mk(30, AlertLevel::Warn, AlertKind::Paused, market, format!("Auto-paused: price moved · {label}\nBest bid moved past your auto-pause limit. Resume it from Farms to restart from the current price.")),
            mk(12, AlertLevel::Error, AlertKind::Rejected, market, "Order placement failed: not enough balance / allowance".into()),
            mk(3, AlertLevel::Info, AlertKind::Summary, None, "Hourly summary: 3 active legs, 3 live orders".into()),
        ];
        samples.extend(legs.fold_samples());
        let history = legs.history(history_len);
        // The older half of the history is in the rotated log, as after a rotation.
        let rotated = polyfarmer::storage::rotated_alerts(&alerts_path);
        for (i, a) in history.iter().enumerate() {
            let path = if i < history.len() / 2 { &rotated } else { &alerts_path };
            let _ = append_alert(path, a);
        }
        samples.sort_by_key(|a| a.ts);
        for a in samples {
            let _ = append_alert(&alerts_path, &a);
            // The bell read the log before they were written: it takes them
            // from the alert channel, as it would from the engine.
            let _ = state.alert_tx.send(a);
        }
    }

    let alerts_every = match std::env::var("DEMO_ALERTS_EVERY") {
        Ok(value) => Some(value.parse::<u64>().wrap_err("DEMO_ALERTS_EVERY must be a number of seconds")?),
        Err(std::env::VarError::NotPresent) => None,
        Err(err) => return Err(err).wrap_err("read DEMO_ALERTS_EVERY"),
    };
    if let Some(secs) = alerts_every.filter(|s| *s > 0) {
        let (alert_tx, path) = (state.alert_tx.clone(), alerts_path.clone());
        tokio::spawn(async move {
            let mut n: u64 = 0;
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(secs)).await;
                n = n.wrapping_add(1);
                let alert = legs.live(n);
                // As the engine's alerter: sent live, then written to the log.
                let _ = alert_tx.send(alert.clone());
                let _ = append_alert(&path, &alert);
            }
        });
    }

    // Keep the demo "alive": fresh heartbeats + real books every few seconds.
    let engine = Arc::clone(&state.engine);
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(4)).await;
            let tokens: Vec<String> = engine.read().await.books.keys().cloned().collect();
            let mut fresh = Vec::new();
            for t in tokens {
                if let Ok(b) = market_data::fetch_book(&t).await {
                    fresh.push((t, to_token_book(&b)));
                }
            }
            let mut s = engine.write().await;
            for (t, b) in fresh {
                s.books.insert(t, b);
            }
            s.last_ws_msg = Some(Instant::now());
            s.last_heartbeat_ok = Some(Instant::now());
        }
    });
    Ok(())
}

/// A leg the demo's sample alerts are about.
#[derive(Clone)]
struct SampleLeg {
    label: String,
    market: String,
    outcome: String,
}

/// The demo's legs for sample alerts: the first farm (its Yes leg, and its
/// No leg when it farms both) and a second market. Without farms (Polymarket
/// unreachable), made-up ones: rows fold the same, with no market link.
#[derive(Clone)]
struct SampleLegs {
    a: SampleLeg,
    a_no: SampleLeg,
    b: SampleLeg,
}

impl SampleLegs {
    fn of(configs: &[MarketConfig]) -> Self {
        let leg = |c: &MarketConfig| SampleLeg {
            label: c.label.clone(),
            market: c.condition_id.to_lowercase(),
            outcome: c.token_label.clone(),
        };
        let made_up = |n: u64, label: &str, outcome: &str| SampleLeg {
            label: label.into(),
            market: format!("0x{n:064x}"),
            outcome: outcome.into(),
        };
        let a = configs.first().map_or_else(|| made_up(0xa, "Demo market A", "Yes"), leg);
        let a_no = configs
            .iter()
            .find(|c| c.condition_id.eq_ignore_ascii_case(&a.market) && c.token_label != a.outcome)
            .map_or_else(|| SampleLeg { outcome: "No".into(), ..a.clone() }, leg);
        let b = configs
            .iter()
            .find(|c| !c.condition_id.eq_ignore_ascii_case(&a.market))
            .map_or_else(|| made_up(0xb, "Demo market B", "Yes"), leg);
        Self { a, a_no, b }
    }

    /// A routine order alert on `leg`, `ago` before now, at `cents`.
    fn order(ago: Duration, leg: &SampleLeg, title: &str, cents: i64) -> Alert {
        let (kind, detail) = if title == "Order cancelled" {
            (AlertKind::OrderCancelled, format!("$75 of {} — depth ahead fell below your minimum", leg.outcome))
        } else {
            (AlertKind::OrderPlaced, format!("Buy 100 {} @ {cents}¢ · $75", leg.outcome))
        };
        Alert {
            ts: Utc::now() - ago,
            outcome: Some(leg.outcome.clone()),
            price: Some(Decimal::new(cents, 2)),
            ..Alert::new(AlertLevel::Info, kind, Some(&leg.market), format!("{title} · {}\n{detail}", leg.label))
        }
    }

    fn fill(ago: Duration, leg: &SampleLeg, cents: i64) -> Alert {
        let msg = format!(
            "Order filled · {}\nBUY 100 {} @ {cents}¢ filled. The leg is paused: resume it when ready.",
            leg.label, leg.outcome
        );
        Alert { ts: Utc::now() - ago, ..Alert::new(AlertLevel::Warn, AlertKind::Fill, Some(&leg.market), msg) }
    }

    /// Runs that fold on the Activity page: the Yes leg moving 39→41¢, split
    /// by a fill; its No leg, folded apart; a second market; two lines from
    /// before alerts had an outcome or price (they fold by count); and two
    /// placements six minutes apart (too far to fold).
    fn fold_samples(&self) -> Vec<Alert> {
        let (a, no, b) = (&self.a, &self.a_no, &self.b);
        let m = |mins: i64, secs: i64| Duration::minutes(mins) + Duration::seconds(secs);
        let old = |ago: Duration, title: &str| Alert {
            ts: Utc::now() - ago,
            ..Alert::new(
                AlertLevel::Info,
                AlertKind::OrderPlaced,
                Some(&a.market),
                format!("{title} · {}\nBUY 100 Yes shares @ 44¢ ($75)", a.label),
            )
        };
        vec![
            Self::order(m(50, 0), a, "Order placed", 39),
            Self::order(m(49, 0), a, "Order cancelled", 39),
            Self::order(m(48, 0), a, "Order placed", 40),
            Self::order(m(47, 30), a, "Order cancelled", 40),
            Self::order(m(47, 0), a, "Order moved", 41),
            Self::fill(m(46, 0), a, 41),
            Self::order(m(45, 0), a, "Order placed", 41),
            Self::order(m(44, 0), a, "Order moved", 41),
            Self::order(m(43, 30), no, "Order placed", 59),
            Self::order(m(43, 0), no, "Order moved", 60),
            Self::order(m(42, 0), b, "Order placed", 22),
            Self::order(m(41, 30), b, "Order cancelled", 22),
            Self::order(m(41, 0), b, "Order placed", 23),
            old(m(40, 0), "Order placed"),
            old(m(39, 30), "Order replaced"),
            Self::order(m(38, 0), a, "Order placed", 42),
            Self::order(m(32, 0), a, "Order moved", 43),
        ]
    }

    /// `n` older alerts (DEMO_ALERTS_HISTORY), oldest first, one every three
    /// minutes up to seven hours ago: runs of six order moves on one leg, a
    /// fill now and then, and an auto-pause.
    fn history(&self, n: usize) -> Vec<Alert> {
        (0..n)
            .map(|i| {
                let ago = Duration::hours(7) + Duration::minutes(3 * i64::try_from(n - i).unwrap_or(i64::MAX / 600));
                let leg = [&self.a, &self.b, &self.a_no][(i / 6) % 3];
                let cents = 30 + i64::try_from(i % 6).unwrap_or(0);
                match i % 13 {
                    12 => Self::fill(ago, leg, cents),
                    5 if i % 39 == 5 => Alert {
                        ts: Utc::now() - ago,
                        ..Alert::new(
                            AlertLevel::Warn,
                            AlertKind::Paused,
                            Some(&leg.market),
                            format!("Auto-paused: price moved · {}\nBest bid moved past your auto-pause limit. Resume it from Farms to restart from the current price.", leg.label),
                        )
                    },
                    _ if i % 2 == 0 => Self::order(ago, leg, "Order placed", cents),
                    _ => Self::order(ago, leg, "Order cancelled", cents),
                }
            })
            .collect()
    }

    /// The `n`th live sample (DEMO_ALERTS_EVERY): four order moves on the
    /// first farm's Yes leg (they fold into the top row), a fill, then a
    /// heads-up about no market.
    fn live(&self, n: u64) -> Alert {
        let cents = 40 + i64::try_from(n % 3).unwrap_or(0);
        match n % 6 {
            1 | 3 => Self::order(Duration::zero(), &self.a, "Order moved", cents),
            2 | 4 => Self::order(Duration::zero(), &self.a, "Order cancelled", cents),
            5 => Self::fill(Duration::zero(), &self.a, cents),
            _ => {
                Alert::new(AlertLevel::Warn, AlertKind::Paused, None, format!("Auto-paused: price moved · Demo {n}\nBest bid moved past your auto-pause limit. Resume it from Farms to restart from the current price."))
            }
        }
    }
}

const DEMO_ADDRESS: &str = "0x00000000000000000000000000000000000000de";

/// A reward history for `DEMO_REWARDS`: `(days before today it was earned,
/// amount)` pairs, and today's figure so far (`None`: Polymarket gave none).
type RewardShape = (Vec<(i64, Decimal)>, Option<Decimal>);

/// The named demo reward shape on the UTC day `today`, or `None` for an unknown name.
fn reward_shape(name: &str, today: NaiveDate) -> Option<RewardShape> {
    let days = |n: i64, f: &dyn Fn(i64) -> Decimal| (1..=n).map(|ago| (ago, f(ago))).collect::<Vec<_>>();
    let usual = Some(dec!(2.25));
    Some(match name {
        "empty" => (Vec::new(), usual),
        "one-day" => (vec![(1, dec!(3.25))], usual),
        "all-zero" => (days(60, &|_| dec!(0)), Some(dec!(0))),
        "flat" => (days(120, &|_| dec!(10)), usual),
        // About +800% on the 30 days before.
        "steep" => (days(60, &|ago| if ago <= 30 { Decimal::from(62 - 2 * ago) } else { dec!(3.4) }), usual),
        // The owner's card: steady growth, the last day the highest, Now just above.
        "steady-max-last" => (
            days(60, &|ago| if ago <= 30 { Decimal::from(42 - ago) * dec!(0.9557) } else { dec!(2.7) }),
            Some(dec!(3.42)),
        ),
        "now-far-above" => (days(40, &|_| dec!(1)), Some(dec!(500))),
        "now-zero" => (days(60, &|_| dec!(5)), Some(dec!(0))),
        "no-now" => (days(60, &|_| dec!(5)), None),
        "spike-first" => (days(60, &|ago| if ago == 60 { dec!(300) } else { dec!(2) }), usual),
        "spike-last" => (days(60, &|ago| if ago == 1 { dec!(300) } else { dec!(2) }), usual),
        "one-huge" => (days(90, &|ago| if ago == 40 { dec!(950) } else { dec!(1.5) }), usual),
        "huge" => (days(60, &|_| dec!(1234567.89)), Some(dec!(345678.12))),
        "tiny" => (days(60, &|_| dec!(0.01)), Some(dec!(0.004))),
        "negative" => (days(40, &|ago| if ago == 3 { dec!(-12.5) } else { dec!(5) }), usual),
        "sparse" => (
            days(200, &|ago| if ago % 9 == 0 { Decimal::from(ago % 13 + 2) } else { dec!(0) })
                .into_iter()
                .filter(|(_, v)| !v.is_zero())
                .collect(),
            usual,
        ),
        "short" => (days(5, &|ago| Decimal::from(ago + 2)), usual),
        // Short histories, where All draws every day.
        "d10" => (days(10, &|ago| Decimal::from(ago % 5 + 3)), usual),
        "d14" => (days(14, &|ago| Decimal::from(ago % 6 + 2)), usual),
        "d45" => (days(45, &|ago| Decimal::from(ago % 9 + 2)), usual),
        "d90" => (days(90, &|ago| Decimal::from(ago % 11 + 4)), usual),
        "d91" => (days(91, &|ago| Decimal::from(ago % 11 + 4)), usual),
        // The payout calendar: amounts as wide as a tile shows in full ($9,xxx.xx).
        "wide" => (days(60, &|ago| Decimal::from(1000 + (ago * 1373) % 8999) + dec!(0.54)), usual),
        // The payout calendar: days without a payout inside the page, a $0 one and a negative one.
        "gaps" => (
            days(60, &|ago| match ago {
                4 => dec!(0),
                9 => dec!(-1.25),
                _ => Decimal::from(ago % 7 + 1) * dec!(3.17),
            })
            .into_iter()
            .filter(|(ago, _)| ago % 6 != 2)
            .collect(),
            usual,
        ),
        // The payout calendar early in a month, on any day: the latest payout is the 1st's. On the 1st
        // itself, which isn't paid yet, it is yesterday's: last month, whole.
        "month-start" => {
            let latest = i64::from(today.day0()).max(1);
            let paid = days(latest + 75, &|ago| Decimal::from(ago % 11 + 3) * dec!(2.41));
            (paid.into_iter().filter(|(ago, _)| *ago >= latest).collect(), usual)
        }
        "two-years" => (
            days(730, &|ago| Decimal::from((ago * 37) % 23 + 4) / dec!(3) + Decimal::from(730 - ago) / dec!(40)),
            usual,
        ),
        _ => return None,
    })
}

/// Today's readings for `DEMO_TODAY`: the total at each minute of the day
/// (`None`: no reading that minute), up to the minute `now`, on the day
/// `back` days ago (0: today, up to `now`; earlier days are whole).
fn today_shape(name: &str, back: i64, minute: i64, now: i64) -> Option<Option<Decimal>> {
    let rate = Decimal::new(3 + back, 2);
    let steady = Decimal::from(minute) * rate;
    Some(match name {
        "steady" => Some(steady),
        // Accrues in bursts of 20 minutes every two hours.
        "bursty" => {
            let bursts = minute / 120;
            let into = (minute % 120).min(20);
            Some(Decimal::from(bursts * 20 + into) * dec!(0.18))
        }
        // An hour of accrual, then nothing.
        "flat" => Some(Decimal::from(minute.min(60)) * rate),
        // Two days back the bot didn't run at all: no file, so no line.
        "gap" if back == 2 => None,
        // The bot was off for two hours, ending two hours ago (or early in the day).
        "gap" => {
            let end = (now - 120).max(150);
            (!(end - 120..end).contains(&minute)).then_some(steady)
        }
        // Polymarket revised the total down by a third at 60% of the way.
        "revised-down" if back == 0 && minute >= now * 3 / 5 => Some(steady * dec!(0.66)),
        "revised-down" => Some(steady),
        // Three readings today, far apart.
        "few" if back == 0 => [now / 5, now / 2, now].contains(&minute).then_some(steady),
        "few" => Some(steady),
        // The bot stopped two hours ago: no reading since.
        "stopped" if back == 0 => (minute <= now - 120).then_some(steady),
        "stopped" => Some(steady),
        // One reading today, at 00:00.
        "one" if back == 0 => (minute == 0).then_some(steady),
        "one" => Some(steady),
        // Yesterday's file holds only a torn line ([`TORN_YESTERDAY`]); the
        // other days back are whole, or (only-…) have no file.
        "yesterday-unreadable" | "only-yesterday-unreadable" if back == 1 => None,
        "only-yesterday-unreadable" if back > 1 => None,
        "yesterday-unreadable" | "only-yesterday-unreadable" => Some(steady),
        "none" if back == 0 => None,
        "none" => Some(steady),
        _ => return None,
    })
}

/// The `DEMO_TODAY` shapes whose file for yesterday holds a torn line alone.
const TORN_YESTERDAY: [&str; 2] = ["yesterday-unreadable", "only-yesterday-unreadable"];

/// `DEMO_TODAY`'s readings in the demo data dir, for the demo wallet: today
/// up to now and four days back, replacing what an earlier run wrote (unset:
/// none). The latest reading, which is today's figure.
async fn seed_today_samples(dir: &str) -> eyre::Result<Option<Decimal>> {
    let name = match std::env::var("DEMO_TODAY") {
        Ok(name) => {
            today_shape(&name, 0, 0, 0).ok_or_else(|| eyre::eyre!("DEMO_TODAY: no shape {name:?}"))?;
            Some(name)
        }
        Err(_) => None,
    };
    let root = today_samples::dir_in(std::path::Path::new(dir));
    let wallet = DEMO_ADDRESS.parse().wrap_err("demo wallet")?;
    let now = Utc::now();
    let today = now.date_naive();
    let now_minute = (now - start_of(today)).num_minutes();
    let mut latest = None;
    for back in 0..=4_i64 {
        let day = today - Duration::days(back);
        let file = root.join(DEMO_ADDRESS).join(format!("{day}.jsonl"));
        match tokio::fs::remove_file(&file).await {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).wrap_err("clear the demo's earlier readings"),
        }
        let Some(name) = &name else { continue };
        if back == 1 && TORN_YESTERDAY.contains(&name.as_str()) {
            tokio::fs::create_dir_all(root.join(DEMO_ADDRESS)).await.wrap_err("the demo's readings folder")?;
            tokio::fs::write(&file, "{\"at\":\n").await.wrap_err("write a torn demo reading")?;
            continue;
        }
        let last = if back == 0 { now_minute } else { 1439 };
        for minute in 0..=last {
            let Some(Some(total)) = today_shape(name, back, minute, now_minute) else { continue };
            let at = start_of(day) + Duration::minutes(minute) + Duration::seconds(20);
            if at > now {
                break;
            }
            today_samples::append(&root, wallet, &Sample { at, total }).await.wrap_err("write a demo reading")?;
            if back == 0 {
                latest = Some(total);
            }
        }
    }
    Ok(latest)
}

fn start_of(day: NaiveDate) -> DateTime<Utc> {
    day.and_time(chrono::NaiveTime::MIN).and_utc()
}

/// About 41 weeks of payouts (growing, with a day that paid nothing), so the
/// All chart draws weekly totals; today's per-market earnings for the demo
/// farms (plus one removed market that paid), and a leaderboard rank.
/// `DEMO_REWARDS` swaps the history and today's figure for a named shape;
/// `latest`, today's latest demo reading, is today's figure when there is one.
async fn seed_sample_rewards(state: &WebState, latest: Option<Decimal>) -> eyre::Result<()> {
    let today = Utc::now().date_naive();
    let shape = match std::env::var("DEMO_REWARDS") {
        Ok(name) => Some(reward_shape(&name, today).ok_or_else(|| eyre::eyre!("DEMO_REWARDS: no shape {name:?}"))?),
        Err(_) => None,
    };
    let sample = || {
        (1..=287_i64).filter(|d| d % 61 != 0).map(|d| {
            let usd = Decimal::from((d * 37) % 23 + 4) / dec!(3) + Decimal::from(287 - d) / dec!(12) + dec!(1.25);
            (d, usd)
        })
    };
    let earned: Vec<(i64, Decimal)> = match &shape {
        Some((days, _)) => days.clone(),
        None => sample().collect(),
    };
    let payouts = earned
        .into_iter()
        .map(|(d, usd)| {
            // Paid just after the midnight that ends the day it was earned.
            let paid =
                (today - Duration::days(d - 1)).and_hms_opt(0, 0, 10).ok_or_eyre("sample payout time")?.and_utc();
            serde_json::from_value(serde_json::json!({
                "timestamp": paid.timestamp(), "type": "REWARD", "usdc_size": usd.round_dp(4).to_string(),
            }))
            .wrap_err("sample payout")
        })
        .collect::<eyre::Result<Vec<_>>>()?;
    state.caches.reward_payouts.put(DEMO_ADDRESS, payouts);

    let zero = format!("0x{}", "0".repeat(40));
    let entry = |cid: &str, question: &str, slug: &str, pct: &str, earned: &str, pool: &str| {
        serde_json::from_value(serde_json::json!({
            "condition_id": cid, "question": question, "market_slug": slug, "event_slug": slug, "image": "",
            "rewards_max_spread": "3", "rewards_min_size": "100", "market_competitiveness": "1",
            "maker_address": zero, "earning_percentage": pct,
            "earnings": [{ "asset_address": zero, "earnings": earned, "asset_rate": "1" }],
            "rewards_config": [{ "asset_address": zero, "start_date": "2026-01-01", "end_date": "2099-01-01",
                                 "rate_per_day": pool, "total_rewards": "0" }],
        }))
        .wrap_err("sample reward market")
    };
    // A shape's figure for today is all on the removed market; with no figure
    // nothing is cached for today.
    let today_figure = match (&shape, latest) {
        (_, Some(v)) => Some(Some(v.to_string())),
        (Some((_, None)), None) => None,
        (Some((_, Some(v))), None) => Some(Some(v.to_string())),
        (None, None) => Some(None),
    };
    let mut seen = Vec::new();
    let mut entries = Vec::new();
    for c in state.engine.read().await.configs.iter() {
        if seen.contains(&c.condition_id) {
            continue;
        }
        // Per demo market: farming, farming, waiting, paused and expired (both
        // after earning earlier in the day).
        let (pct, earned) =
            [("4.12", "1.8312"), ("2.50", "0.9120"), ("0", "0"), ("0", "0.4400"), ("0", "0.1200")][seen.len() % 5];
        let earned = if matches!(today_figure, Some(Some(_))) { "0" } else { earned };
        seen.push(c.condition_id.clone());
        let slug = c.url.rsplit('/').next().unwrap_or_default();
        entries.push(entry(&c.condition_id, &c.label, slug, pct, earned, "250")?);
    }
    if let Some(figure) = today_figure {
        let removed = figure.unwrap_or_else(|| "0.2150".into());
        entries.push(entry(&format!("0x{}", "ab".repeat(32)), "A market you removed today", "", "0", &removed, "100")?);
        state.caches.reward_markets.put(&today.to_string(), Arc::new(entries));
    }
    state.caches.lp_rank.put(DEMO_ADDRESS, LpRank::Ranked { rank: 1_482, total: 171_709 });
    Ok(())
}

fn to_token_book(b: &market_data::BookSnapshot) -> TokenBook {
    let mut tb = TokenBook::default();
    for (p, s) in &b.bids {
        tb.bids.insert(*p, *s);
    }
    for (p, s) in &b.asks {
        tb.asks.insert(*p, *s);
    }
    tb.best_bid = b.best_bid;
    tb.best_ask = b.best_ask;
    tb
}

#[cfg(test)]
mod tests {
    use super::{data_dir, default_bind, first_run_link};

    #[test]
    fn preview_does_not_default_to_the_bots_port() {
        // 127.0.0.1:8080 is the real bot's default DASHBOARD_BIND.
        assert_ne!(default_bind(), "127.0.0.1:8080");
        assert_eq!(default_bind(), "127.0.0.1:8081");
    }

    #[test]
    fn first_run_link_uses_the_bound_address() {
        assert_eq!(first_run_link("127.0.0.1:18150", "abcd-efgh"), "http://127.0.0.1:18150/welcome?code=abcd-efgh");
    }

    #[test]
    fn plain_preview_does_not_open_the_bots_data_folder() {
        // `data` is the real bot's default DATA_DIR (wallet, password, markets.json).
        assert_ne!(data_dir(false), "data");
        assert_eq!(data_dir(false), "data-preview");
    }

    #[test]
    fn demo_preview_uses_the_demo_folder() {
        assert_eq!(data_dir(true), "data-demo");
    }
}

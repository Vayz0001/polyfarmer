use crate::engine::alerts::Alerter;
use crate::engine::executor::Executor;
use crate::engine::placer::{self, Bulk, OrderApi};
use crate::engine::ws_manager::AppState;
use crate::types::{AlertKind, OrderStatus};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{watch, RwLock};
use tracing::{error, info, warn};

const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(5);
const MAX_CONSECUTIVE_FAILURES: u32 = 3;

pub fn spawn(
    executor: Arc<Executor>,
    alerter: Arc<Alerter>,
    state: Arc<RwLock<AppState>>,
    mut stop_rx: watch::Receiver<bool>,
) {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(HEARTBEAT_INTERVAL);
        let mut failures: u32 = 0;

        loop {
            tokio::select! {
                _ = interval.tick() => {
                    beat(executor.send_heartbeat(), &*executor, &state, &alerter, &mut failures).await;
                }
                _ = stop_rx.changed() => {
                    if *stop_rx.borrow() {
                        info!("Heartbeat task stopping");
                        break;
                    }
                }
            }
        }
    });
}

/// One heartbeat: send it, timing it for the status strip's API ping, and,
/// on the MAX_CONSECUTIVE_FAILURES-th failure in a row, cancel the bot's
/// orders and pause placement. Generic over the send and [`OrderApi`] so it
/// runs against the test fake too.
async fn beat<A: OrderApi>(
    send: impl std::future::Future<Output = eyre::Result<()>>,
    api: &A,
    state: &RwLock<AppState>,
    alerter: &Alerter,
    failures: &mut u32,
) {
    // tokio's clock, so a paused-time test measures exactly.
    let sent = tokio::time::Instant::now();
    let answer = send.await;
    let ping = sent.elapsed();
    match answer {
        Ok(_) => {
            if *failures > 0 {
                info!("Heartbeat recovered after {} failures", failures);
            }
            *failures = 0;
            // Stamped on the answer, before waiting for the lock.
            let answered = std::time::Instant::now();
            {
                let mut s = state.write().await;
                s.last_heartbeat_ok = Some(answered);
                s.api_ping = Some(ping);
            }

            let was_paused = {
                let s = state.read().await;
                s.heartbeat_paused
            };
            if was_paused {
                let mut s = state.write().await;
                s.heartbeat_paused = false;
                drop(s);
                alerter.info(AlertKind::Connection, None, "Heartbeat recovered — resuming order placement");
            }
        }
        Err(e) => {
            // The ping is left as it was: no lock here, where one would let a
            // placement queued for it in before the sweep pauses placing. The
            // strip hides a ping whose heartbeat is late or paused.
            *failures += 1;
            warn!("Heartbeat failed ({}/{}): {}", failures, MAX_CONSECUTIVE_FAILURES, e);

            if *failures >= MAX_CONSECUTIVE_FAILURES {
                error!("Heartbeat failed {} times — cancelling bot orders and pausing placement", failures);
                alerter.error(
                    AlertKind::Connection,
                    None,
                    format!("Heartbeat failed {} consecutive times — cancelling orders and pausing", failures),
                );

                sweep_after_heartbeat_loss(api, state, alerter).await;
                *failures = 0;
            }
        }
    }
}

/// The heartbeat was lost: stop placing and take down every order the legs
/// hold, through the bulk cancel. An order it finds filled stops its leg
/// (`placer::pause_for_fills`), whether Live or already Cancelling.
async fn sweep_after_heartbeat_loss<A: OrderApi>(api: &A, state: &RwLock<AppState>, alerter: &Alerter) {
    // Include Cancelling — the in-flight cancel may not have
    // completed before the CLOB became unreachable; re-cancel is idempotent.
    // Pause placement first, in the same step as collecting the
    // orders, so nothing is placed while they're being cancelled.
    let (live_order_ids, owners): (Vec<String>, _) = {
        let mut s = state.write().await;
        s.heartbeat_paused = true;
        let ids = s
            .order_status
            .values()
            .filter_map(|status| match status {
                OrderStatus::Live { order_id, .. } | OrderStatus::Cancelling { order_id, .. } => Some(order_id.clone()),
                _ => None,
            })
            .collect();
        (ids, s.order_owners())
    };

    match api.cancel_many(&live_order_ids).await {
        Ok(Bulk { open: still_open, filled }) => {
            // Before the reset below, which would free a filled leg like one
            // whose order was cancelled.
            placer::pause_for_fills(state, alerter, &filled, &owners).await;
            // Live and confirmed gone → Idle. Live and still open →
            // Cancelling, so the bot never places over it and the 30s
            // timer keeps cancelling it (placer::confirm_stuck_cancel).
            // Legs already Cancelling stay so: the timer confirms them.
            let mut s = state.write().await;
            for status in s.order_status.values_mut() {
                // Only orders in this cancel request: one placed
                // meanwhile stays tracked.
                if let OrderStatus::Live { order_id, .. } = status {
                    if !live_order_ids.contains(order_id) {
                        continue;
                    }
                    *status = if still_open.contains(order_id) {
                        OrderStatus::Cancelling { order_id: order_id.clone(), since: std::time::Instant::now() }
                    } else {
                        OrderStatus::Idle
                    };
                }
            }
            s.heartbeat_paused = true;
            drop(s);
            if still_open.is_empty() {
                alerter.warn(
                    AlertKind::Connection,
                    None,
                    "Orders cancelled — placement paused until heartbeat recovers",
                );
            } else {
                alerter.error(
                    AlertKind::Connection,
                    None,
                    format!(
                        "Heartbeat lost: {} order(s) could not be confirmed cancelled and are \
                         being retried. Placement paused until the heartbeat recovers.",
                        still_open.len()
                    ),
                );
            }
        }
        Err(e) => {
            error!("Heartbeat cancel_orders failed: {}", e);
            alerter.error(
                AlertKind::Connection,
                None,
                format!("Heartbeat cancel failed — manual check required: {}", placer::readable_error(&e.to_string())),
            );
            let mut s = state.write().await;
            s.heartbeat_paused = true;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::test_support::{alerts, assert_paused_for_fill, env, kind_of, leg, Fake};
    use rust_decimal_macros::dec;

    fn live(order_id: &str) -> OrderStatus {
        OrderStatus::Live { order_id: order_id.into(), price: dec!(0.2) }
    }

    /// Unchanged: the sweep stops placing and cancels every order the legs
    /// hold, Live or Cancelling. A Live order confirmed gone frees its leg; one
    /// still open is kept cancelling; a leg already cancelling stays so (the
    /// timer confirms it). One alert says how it went.
    #[tokio::test]
    async fn the_sweep_frees_what_is_confirmed_gone_and_keeps_the_rest_cancelling() {
        let e = env(["a", "b", "c", "d"].map(|id| leg(id, dec!(0.01))).to_vec());
        let api = Fake::new(dec!(0.01), dec!(0.01));
        let held = OrderStatus::Cancelling { order_id: "o3".into(), since: std::time::Instant::now() };
        for (id, status) in [("a", live("o1")), ("b", live("o2")), ("c", held.clone()), ("d", OrderStatus::Idle)] {
            e.state.write().await.order_status.insert(id.into(), status);
        }
        api.bulk_open.lock().unwrap().push("o2".into());
        sweep_after_heartbeat_loss(&*api, &e.state, &e.alerter).await;
        let mut sent = api.bulk_cancelled.lock().unwrap().clone();
        sent.sort();
        assert_eq!(sent, ["o1", "o2", "o3"].map(String::from));
        let s = e.state.read().await;
        assert!(s.heartbeat_paused);
        assert_eq!(s.order_status.get("a"), Some(&OrderStatus::Idle));
        let b = s.order_status.get("b").cloned();
        assert!(matches!(&b, Some(OrderStatus::Cancelling { order_id, .. }) if order_id == "o2"), "{b:?}");
        assert_eq!((s.order_status.get("c"), s.order_status.get("d")), (Some(&held), Some(&OrderStatus::Idle)));
        assert!(s.configs.iter().all(|c| !c.paused));
        drop(s);
        assert!(alerts(&e).contains("Heartbeat lost: 1 order(s) could not be confirmed cancelled"));
    }

    /// Unchanged: every order confirmed gone, or the cancel failing, each
    /// gives its own alert; a failed cancel leaves the legs as they were.
    #[tokio::test]
    async fn the_sweep_says_when_all_are_gone_and_when_the_cancel_failed() {
        let e = env(vec![leg("a", dec!(0.01))]);
        e.state.write().await.order_status.insert("a".into(), live("o1"));
        sweep_after_heartbeat_loss(&*Fake::new(dec!(0.01), dec!(0.01)), &e.state, &e.alerter).await;
        assert_eq!(e.state.read().await.order_status.get("a"), Some(&OrderStatus::Idle));
        assert!(alerts(&e).contains("Orders cancelled — placement paused until heartbeat recovers"));

        let e = env(vec![leg("a", dec!(0.01))]);
        e.state.write().await.order_status.insert("a".into(), live("o1"));
        let api = Fake::new(dec!(0.01), dec!(0.01));
        api.bulk_script.lock().unwrap().push_back(Err("Internal: error sending request".into()));
        sweep_after_heartbeat_loss(&*api, &e.state, &e.alerter).await;
        let s = e.state.read().await;
        assert_eq!((s.order_status.get("a"), s.heartbeat_paused), (Some(&live("o1")), true));
        drop(s);
        assert!(alerts(&e).contains("Heartbeat cancel failed — manual check required"));
    }

    /// A failed sweep cancel is told in Polymarket's words, not the SDK's
    /// raw text with its endpoint, JSON and order hash.
    #[tokio::test]
    async fn a_failed_sweep_cancel_is_told_plainly() {
        let e = env(vec![leg("a", dec!(0.01))]);
        e.state.write().await.order_status.insert("a".into(), live("o1"));
        let api = Fake::new(dec!(0.01), dec!(0.01));
        let hash = format!("0x{}", "ab".repeat(32));
        let raw = format!(
            r#"Status: error(400 Bad Request) making DELETE call to /orders with {{"error":"order {hash} not found"}}"#
        );
        api.bulk_script.lock().unwrap().push_back(Err(raw));
        sweep_after_heartbeat_loss(&*api, &e.state, &e.alerter).await;
        let told = alerts(&e);
        assert!(told.contains("Heartbeat cancel failed — manual check required: order not found"), "{told}");
        assert!(!told.contains(&hash) && !told.contains("DELETE"), "{told}");
    }

    /// The leg's live order filled before the heartbeat was lost: the sweep's
    /// cancel is answered "order already matched". The leg is freed and
    /// paused (saved) with an "Order filled" alert, so it doesn't quote again
    /// once the heartbeat recovers.
    #[tokio::test]
    async fn a_live_order_the_sweep_finds_filled_pauses_its_leg() {
        let e = env(vec![leg("a", dec!(0.01))]);
        let api = Fake::new(dec!(0.01), dec!(0.01));
        e.state.write().await.order_status.insert("a".into(), live("o1"));
        api.fill("o1");
        sweep_after_heartbeat_loss(&*api, &e.state, &e.alerter).await;
        assert_paused_for_fill(&e, "a", OrderStatus::Idle, None).await;
    }

    /// The same for an order already being cancelled (its cancel unconfirmed)
    /// that filled: the sweep's answer settles it now, paused, rather than
    /// leaving it to the timer's retry.
    #[tokio::test]
    async fn a_cancelling_order_the_sweep_finds_filled_pauses_its_leg() {
        let e = env(vec![leg("a", dec!(0.01))]);
        let api = Fake::new(dec!(0.01), dec!(0.01));
        let held = OrderStatus::Cancelling { order_id: "o1".into(), since: std::time::Instant::now() };
        e.state.write().await.order_status.insert("a".into(), held);
        api.fill("o1");
        sweep_after_heartbeat_loss(&*api, &e.state, &e.alerter).await;
        assert_paused_for_fill(&e, "a", OrderStatus::Idle, None).await;
    }

    async fn answered_after(ms: u64) -> eyre::Result<()> {
        tokio::time::sleep(Duration::from_millis(ms)).await;
        Ok(())
    }

    async fn failed() -> eyre::Result<()> {
        Err(eyre::eyre!("the heartbeat timed out"))
    }

    /// The strip's API ping is the heartbeat's own round trip, from send to
    /// answer: one answered after 48 ms shows 48 ms, the next one replaces it.
    #[tokio::test(start_paused = true)]
    async fn a_heartbeat_answered_after_n_ms_stores_an_n_ms_ping() {
        let e = env(vec![leg("a", dec!(0.01))]);
        let api = Fake::new(dec!(0.01), dec!(0.01));
        let mut failures = 0;
        beat(answered_after(48), &*api, &e.state, &e.alerter, &mut failures).await;
        let s = e.state.read().await;
        assert_eq!(s.api_ping, Some(Duration::from_millis(48)));
        assert!(s.last_heartbeat_ok.is_some());
        drop(s);
        beat(answered_after(310), &*api, &e.state, &e.alerter, &mut failures).await;
        assert_eq!(e.state.read().await.api_ping, Some(Duration::from_millis(310)));
        assert_eq!(failures, 0);
    }

    /// Unchanged: a failed heartbeat only counts; the third in a row cancels
    /// and pauses; the next answer resumes. A failure takes no lock of its
    /// own (one would let a placement queued for the lock in before the
    /// sweep's pause): it leaves the ping as it was, and the strip hides a
    /// ping whose heartbeat is late or paused.
    #[tokio::test(start_paused = true)]
    async fn a_failed_heartbeat_takes_no_lock_and_the_loss_handling_is_unchanged() {
        let e = env(vec![leg("a", dec!(0.01))]);
        let api = Fake::new(dec!(0.01), dec!(0.01));
        let ok_at = std::time::Instant::now();
        {
            let mut s = e.state.write().await;
            s.order_status.insert("a".into(), live("o1"));
            s.last_heartbeat_ok = Some(ok_at);
            s.api_ping = Some(Duration::from_millis(48));
        }
        let mut failures = 0;
        for n in 1..=2 {
            let held = e.state.read().await;
            let strike = beat(failed(), &*api, &e.state, &e.alerter, &mut failures);
            assert!(
                tokio::time::timeout(Duration::from_secs(1), strike).await.is_ok(),
                "strike {n} waited for the lock"
            );
            drop(held);
            assert_eq!(failures, n);
            let s = e.state.read().await;
            assert_eq!(s.api_ping, Some(Duration::from_millis(48)));
            assert_eq!(s.last_heartbeat_ok, Some(ok_at));
            assert!(!s.heartbeat_paused);
            assert_eq!(s.order_status.get("a"), Some(&live("o1")));
            drop(s);
            assert!(api.bulk_cancelled.lock().unwrap().is_empty());
        }
        beat(failed(), &*api, &e.state, &e.alerter, &mut failures).await;
        assert_eq!(failures, 0);
        let s = e.state.read().await;
        assert!(s.heartbeat_paused);
        assert_eq!(s.order_status.get("a"), Some(&OrderStatus::Idle));
        drop(s);
        assert_eq!(*api.bulk_cancelled.lock().unwrap(), ["o1".to_string()]);
        assert!(alerts(&e).contains("Heartbeat failed 3 consecutive times"));

        beat(answered_after(60), &*api, &e.state, &e.alerter, &mut failures).await;
        let s = e.state.read().await;
        assert!(!s.heartbeat_paused);
        assert_eq!(s.api_ping, Some(Duration::from_millis(60)));
        drop(s);
        assert!(alerts(&e).contains("Heartbeat recovered"));
    }

    /// As before the ping: an answered heartbeat is stamped when it is
    /// answered, not when the state lock comes free after it.
    #[tokio::test]
    async fn an_answered_heartbeat_is_stamped_before_waiting_for_the_lock() {
        let e = env(vec![leg("a", dec!(0.01))]);
        let api = Fake::new(dec!(0.01), dec!(0.01));
        let mut failures = 0;
        let held = e.state.read().await;
        let release = async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            let at = std::time::Instant::now();
            drop(held);
            at
        };
        let ((), released_at) =
            tokio::join!(beat(answered_after(0), &*api, &e.state, &e.alerter, &mut failures), release);
        let stamped = e.state.read().await.last_heartbeat_ok.unwrap();
        assert!(stamped < released_at, "stamped after the lock came free");
    }

    /// A lost heartbeat, its sweep and the recovery are `Connection`
    /// alerts about no single market.
    #[tokio::test]
    async fn heartbeat_alerts_are_connection_alerts_about_no_market() {
        let e = env(vec![leg("a", dec!(0.01))]);
        let api = Fake::new(dec!(0.01), dec!(0.01));
        e.state.write().await.order_status.insert("a".into(), live("o1"));
        let mut failures = 0;
        for _ in 0..MAX_CONSECUTIVE_FAILURES {
            beat(failed(), &*api, &e.state, &e.alerter, &mut failures).await;
        }
        beat(answered_after(0), &*api, &e.state, &e.alerter, &mut failures).await;
        for title in ["Heartbeat failed", "Orders cancelled — placement paused", "Heartbeat recovered"] {
            assert_eq!(kind_of(&e, title), (AlertKind::Connection, None), "{title}");
        }
    }
}

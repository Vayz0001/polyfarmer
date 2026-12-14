use crate::notify::Notifications;
use crate::storage::append_alert;
use crate::sync_ext::LockExt;
use crate::types::{Alert, AlertKind, AlertLevel, LegInfo, MarketConfig};
use rust_decimal::Decimal;
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tokio::sync::broadcast;
use tracing::error;

/// Max number of alerts buffered in memory when disk writes fail.
const BUFFER_CAP: usize = 256;

/// Drop an identical alert (same kind, market, leg and message) repeated within
/// this window. The engine has two execution paths (the 30s fallback timer and
/// the WS-event handler) that can both emit the same alert for one logical
/// action; this collapses those (and any other short-window duplicates) into a
/// single event. The same text about two markets is two alerts.
const DEDUP_WINDOW: Duration = Duration::from_secs(3);

/// Thin wrapper so callers don't need to handle the Result.
/// On disk write failure, alerts are buffered in memory (up to BUFFER_CAP)
/// and retried on the next send. Oldest alerts are dropped if the buffer is full.
pub struct Alerter {
    path: PathBuf,
    buffer: Mutex<VecDeque<Alert>>,
    /// Live fan-out to the dashboard (SSE). Best-effort: if there are no
    /// subscribers the send is simply dropped.
    tx: broadcast::Sender<Alert>,
    /// Last (kind, market, message), its leg, and when — used to suppress
    /// duplicate emissions. One slot: only a repeat of the last alert is dropped.
    last: Mutex<Option<(DedupKey, LegKey, Instant)>>,
    /// Discord notifications: offered every alert that isn't a duplicate.
    notify: Option<Notifications>,
}

type DedupKey = (AlertKind, Option<String>, String);
/// The leg an alert is about, when it is about one: its config id (`None`
/// once the config is gone), label and outcome. Two legs of one market, even
/// on one outcome, can be told the same words at once, and both are news.
type LegKey = Option<(Option<String>, String, String)>;

/// A leg's alert context, captured before releasing the engine state lock.
#[derive(Clone)]
pub(crate) struct LegAlert {
    /// The leg's [`MarketConfig::id`]; `None` once its config is gone.
    id: Option<String>,
    pub label: String,
    pub market: Option<String>,
    outcome: Option<(String, String)>,
    /// The order's price, for an alert about one order ([`Alert::price`]).
    price: Option<Decimal>,
}

impl From<&MarketConfig> for LegAlert {
    fn from(cfg: &MarketConfig) -> Self {
        Self {
            id: Some(cfg.id.clone()),
            label: cfg.label.clone(),
            market: Some(cfg.condition_id.clone()),
            outcome: Some((cfg.token_label.clone(), cfg.slug())),
            price: None,
        }
    }
}

impl LegAlert {
    /// Keep the legacy label and market for alerts with no remaining config.
    pub fn unavailable(label: impl Into<String>, market: Option<String>) -> Self {
        Self { id: None, label: label.into(), market, outcome: None, price: None }
    }

    /// The alert is about the order at `price` (if known): it carries it.
    pub fn priced(self, price: Option<Decimal>) -> Self {
        Self { price, ..self }
    }

    pub fn find(configs: &[MarketConfig], id: &str, fallback_label: &str) -> Self {
        configs.iter().find(|cfg| cfg.id == id).map_or_else(|| Self::unavailable(fallback_label, None), Self::from)
    }

    pub fn side(&self) -> &str {
        self.outcome.as_ref().map_or("?", |(side, _)| side)
    }

    /// Emit the usual Activity shape while supplying separate embed parts.
    pub fn headed(self, alerter: &Alerter, level: AlertLevel, kind: AlertKind, title: &str, detail: impl Into<String>) {
        let detail = detail.into();
        let message = self.message(title, &detail);
        self.emit(alerter, level, kind, title, detail, message);
    }

    /// Emit an alert with an Activity message that uses a different shape.
    pub fn emit(
        self,
        alerter: &Alerter,
        level: AlertLevel,
        kind: AlertKind,
        title: &str,
        detail: impl Into<String>,
        message: impl Into<String>,
    ) {
        let alert = Alert::new(level, kind, self.market.as_deref(), message);
        self.send(alerter, alert, title, detail);
    }

    /// [`Self::headed`] at `Info`, for an alert saying a problem told before
    /// has cleared ([`Alert::resolves`]).
    pub fn resolved(self, alerter: &Alerter, kind: AlertKind, title: &str, detail: impl Into<String>) {
        let detail = detail.into();
        let message = self.message(title, &detail);
        let alert = Alert { resolves: true, ..Alert::new(AlertLevel::Info, kind, self.market.as_deref(), message) };
        self.send(alerter, alert, title, detail);
    }

    /// The usual Activity shape: "{title} · {label}" over the detail, or the
    /// title alone when the label is empty (a leg already gone), so the first
    /// line never ends in a dangling separator.
    fn message(&self, title: &str, detail: &str) -> String {
        if self.label.is_empty() {
            format!("{title}\n{detail}")
        } else {
            format!("{title} · {}\n{detail}", self.label)
        }
    }

    /// Send `alert` with this leg's embed parts.
    fn send(self, alerter: &Alerter, mut alert: Alert, title: &str, detail: impl Into<String>) {
        alert.outcome = self.outcome.as_ref().map(|(side, _)| side.clone());
        alert.price = self.price;
        alert.leg = self.outcome.map(|(side, slug)| LegInfo {
            label: self.label,
            side,
            slug,
            title: title.into(),
            detail: detail.into(),
        });
        alerter.send_about(alert, self.id);
    }

    /// Report the common persistence failure without changing the Activity wording.
    pub fn unsaved_pause(self, alerter: &Alerter, error: &eyre::Report) {
        let detail = format!("{error}\nIt would resume after a restart.");
        let message = format!("'{}' is paused but the pause could not be saved: {detail}", self.label);
        self.emit(alerter, AlertLevel::Error, AlertKind::Paused, "Pause could not be saved", detail, message);
    }
}

/// `n` and its noun: "1 leg", "2 legs".
pub(crate) fn count(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

impl Alerter {
    pub fn new(path: &Path, tx: broadcast::Sender<Alert>) -> Self {
        Self { path: path.to_path_buf(), buffer: Mutex::new(VecDeque::new()), tx, last: Mutex::new(None), notify: None }
    }

    /// Also offer each alert to Discord notifications.
    pub fn with_notifications(mut self, notify: Notifications) -> Self {
        self.notify = Some(notify);
        self
    }

    /// Each alert states its kind, and the condition id of the one market it
    /// concerns (`None` for none): see [`Alert::new`].
    pub fn info(&self, kind: AlertKind, market: Option<&str>, msg: impl Into<String>) {
        self.send(Alert::new(AlertLevel::Info, kind, market, msg));
    }

    pub fn warn(&self, kind: AlertKind, market: Option<&str>, msg: impl Into<String>) {
        self.send(Alert::new(AlertLevel::Warn, kind, market, msg));
    }

    pub fn error(&self, kind: AlertKind, market: Option<&str>, msg: impl Into<String>) {
        self.send(Alert::new(AlertLevel::Error, kind, market, msg));
    }

    fn send(&self, alert: Alert) {
        self.send_about(alert, None);
    }

    /// [`Self::send`] for an alert about the leg whose config id is `leg_id`.
    fn send_about(&self, alert: Alert, leg_id: Option<String>) {
        // Suppress an identical message repeated within DEDUP_WINDOW (the
        // dual-path engine can emit the same alert twice for one action).
        {
            let mut last = self.last.lock_or_recover();
            let now = Instant::now();
            let key = (alert.kind, alert.market.clone(), alert.message.clone());
            let leg = alert.leg.as_ref().map(|l| (leg_id, l.label.clone(), l.side.clone()));
            if let Some((previous, previous_leg, t)) = last.as_ref() {
                // Fills are told once each already (`placer::record_fill`):
                // two partial fills can read alike and both are real.
                let repeat = *previous == key && *previous_leg == leg && now.duration_since(*t) < DEDUP_WINDOW;
                if repeat && alert.kind != AlertKind::Fill {
                    return;
                }
            }
            *last = Some((key, leg, now));
        }

        // Never blocks and takes no engine lock (see `Notifications::offer`).
        if let Some(notify) = &self.notify {
            notify.offer(&alert);
        }

        // Fan out to live dashboard subscribers first (best-effort).
        let _ = self.tx.send(alert.clone());

        // Drain buffered alerts first so ordering is preserved
        let mut buf = self.buffer.lock_or_recover();
        while let Some(buffered) = buf.front() {
            match append_alert(&self.path, buffered) {
                Ok(_) => {
                    buf.pop_front();
                }
                Err(_) => break, // disk still failing — keep the rest for the next drain
            }
        }

        if let Err(e) = append_alert(&self.path, &alert) {
            error!("Failed to write alert (buffering): {}", e);
            if buf.len() >= BUFFER_CAP {
                buf.pop_front();
            }
            buf.push_back(alert);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Temp(PathBuf);

    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn alerter() -> (Alerter, broadcast::Receiver<Alert>, Temp) {
        let dir = std::env::temp_dir().join(format!("polyfarmer-alerts-{}", uuid::Uuid::new_v4()));
        crate::fsutil::create_private_dir(&dir).unwrap();
        let (tx, rx) = broadcast::channel(16);
        (Alerter::new(&dir.join("alerts.json"), tx), rx, Temp(dir))
    }

    fn sent(rx: &mut broadcast::Receiver<Alert>) -> Vec<DedupKey> {
        std::iter::from_fn(|| rx.try_recv().ok()).map(|a| (a.kind, a.market, a.message)).collect()
    }

    #[test]
    fn the_same_text_about_two_markets_within_the_window_is_two_alerts() {
        let (alerter, mut rx, _dir) = alerter();
        alerter.error(AlertKind::Rejected, Some("0xaaa"), "Order placement failed: no balance");
        alerter.error(AlertKind::Rejected, Some("0xbbb"), "Order placement failed: no balance");
        let markets: Vec<_> = sent(&mut rx).into_iter().map(|(_, market, _)| market).collect();
        assert_eq!(markets, vec![Some("0xaaa".to_string()), Some("0xbbb".to_string())]);
    }

    /// Two legs of one market (Yes and No) can be refused in the same words
    /// at once: each is its own alert. One leg's repeat is still dropped.
    #[test]
    fn the_same_text_about_two_legs_of_one_market_is_two_alerts() {
        use crate::engine::test_support::leg;
        let (alerter, mut rx, _dir) = alerter();
        let yes = leg("y", rust_decimal_macros::dec!(0.01));
        let no = MarketConfig { id: "n".into(), token_id: "2".into(), token_label: "No".into(), ..yes.clone() };
        let reject = |cfg: &MarketConfig| {
            LegAlert::from(cfg).emit(
                &alerter,
                AlertLevel::Error,
                AlertKind::Rejected,
                "Order placement failed",
                "Size (2.5) lower than the minimum: 5",
                "Order placement failed: Size (2.5) lower than the minimum: 5",
            )
        };
        reject(&yes);
        reject(&no);
        reject(&no);
        let sides: Vec<String> =
            std::iter::from_fn(|| rx.try_recv().ok()).filter_map(|a| a.leg.map(|l| l.side)).collect();
        assert_eq!(sides, ["Yes", "No"]);
    }

    /// Two legs on the same outcome of one market differ only by their id:
    /// both are refused in the same words, both are news. One leg's repeat
    /// is still dropped.
    #[test]
    fn the_same_text_about_two_legs_on_one_outcome_is_two_alerts() {
        use crate::engine::test_support::leg;
        let (alerter, mut rx, _dir) = alerter();
        let a = leg("a", rust_decimal_macros::dec!(0.01));
        let b = MarketConfig { id: "b".into(), ..a.clone() };
        let reject = |cfg: &MarketConfig| {
            LegAlert::from(cfg).emit(
                &alerter,
                AlertLevel::Error,
                AlertKind::Rejected,
                "Order placement failed",
                "Size (2.5) lower than the minimum: 5",
                "Order placement failed: Size (2.5) lower than the minimum: 5",
            )
        };
        reject(&a);
        reject(&b);
        reject(&b);
        assert_eq!(std::iter::from_fn(|| rx.try_recv().ok()).count(), 2);
    }

    /// A leg with no label (one already gone) writes its title line alone,
    /// never "Title · " with nothing after the dot; a labelled one keeps it.
    #[test]
    fn an_empty_label_writes_the_title_line_alone() {
        let (alerter, mut rx, _dir) = alerter();
        let (title, detail) = ("Cancel not confirmed", "Order 1 is still live. Retrying every 30 s.");
        LegAlert::unavailable("", None).headed(&alerter, AlertLevel::Warn, AlertKind::Rejected, title, detail);
        LegAlert::unavailable("", None).resolved(&alerter, AlertKind::OrderCancelled, "Cancel confirmed", "Gone.");
        LegAlert::unavailable("A", None).headed(&alerter, AlertLevel::Warn, AlertKind::Rejected, title, detail);
        let messages: Vec<String> = sent(&mut rx).into_iter().map(|(_, _, message)| message).collect();
        assert_eq!(
            messages,
            [
                "Cancel not confirmed\nOrder 1 is still live. Retrying every 30 s.",
                "Cancel confirmed\nGone.",
                "Cancel not confirmed · A\nOrder 1 is still live. Retrying every 30 s.",
            ]
        );
    }

    #[test]
    fn the_same_text_kind_and_market_twice_within_the_window_is_one_alert() {
        let (alerter, mut rx, _dir) = alerter();
        alerter.error(AlertKind::Rejected, Some("0xaaa"), "Order placement failed: no balance");
        alerter.error(AlertKind::Rejected, Some("0xAAA"), "Order placement failed: no balance");
        let one = (AlertKind::Rejected, Some("0xaaa".to_string()), "Order placement failed: no balance".to_string());
        assert_eq!(sent(&mut rx), vec![one]);
        // The same text and market with another kind is its own alert.
        alerter.warn(AlertKind::Paused, Some("0xaaa"), "Order placement failed: no balance");
        assert_eq!(sent(&mut rx).len(), 1);
    }

    /// Partial fills of one order can read the same ("filled again", same
    /// leg and price). Fills are already told once each (`record_fill`), so
    /// none is dropped as a duplicate: each reaches the feed and Discord.
    #[tokio::test(start_paused = true)]
    async fn identical_fill_texts_are_never_deduplicated() {
        use crate::notify::{fake_transport, MarketToggles, NotifySettings};
        let (alerter, mut rx, dir) = alerter();
        let mut settings = NotifySettings {
            webhook: Some("https://discord.com/api/webhooks/1/fake".parse().unwrap()),
            ..NotifySettings::default()
        };
        settings.set_market("0xaaa", MarketToggles { fills: true, ..MarketToggles::default() });
        settings.save(&dir.0).unwrap();
        let (transport, mut posted) = fake_transport();
        let alerter = alerter.with_notifications(Notifications::load(dir.0.clone(), Some(transport)));
        let text = "Order filled · A: BUY @ 21¢ filled again. The leg is paused: resume it when ready.";
        for _ in 0..3 {
            alerter.warn(AlertKind::Fill, Some("0xaaa"), text);
        }
        assert_eq!(sent(&mut rx).len(), 3, "the live feed");
        let body = tokio::time::timeout(Duration::from_secs(60), posted.recv()).await.unwrap().unwrap();
        assert_eq!(body.matches("filled again").count(), 3, "{body}");
    }

    /// An alert the owner asked for reaches Discord, once; one not asked
    /// for, or a duplicate, doesn't.
    #[tokio::test(start_paused = true)]
    async fn wanted_alerts_go_to_discord_once() {
        use crate::notify::{fake_transport, MarketToggles, NotifySettings};
        let (alerter, _rx, dir) = alerter();
        let mut settings = NotifySettings {
            webhook: Some("https://discord.com/api/webhooks/1/fake".parse().unwrap()),
            ..NotifySettings::default()
        };
        settings.set_market("0xaaa", MarketToggles { fills: true, pauses: true, ..MarketToggles::default() });
        settings.save(&dir.0).unwrap();
        let (transport, mut posted) = fake_transport();
        let alerter = alerter.with_notifications(Notifications::load(dir.0.clone(), Some(transport)));

        alerter.warn(AlertKind::Paused, Some("0xaaa"), "Paused · A");
        alerter.warn(AlertKind::Paused, Some("0xaaa"), "Paused · A");
        alerter.warn(AlertKind::Fill, Some("0xaaa"), "Order filled · A");
        alerter.warn(AlertKind::Fill, Some("0xbbb"), "Order filled · B");
        alerter.info(AlertKind::OrderPlaced, Some("0xaaa"), "Order placed · A");
        alerter.info(AlertKind::Summary, None, "Hourly summary");

        let body = tokio::time::timeout(Duration::from_secs(60), posted.recv()).await.unwrap().unwrap();
        // Each embed as "title · market", one per line.
        let embeds = serde_json::from_str::<serde_json::Value>(&body).unwrap()["embeds"].clone();
        let lines: Vec<String> = embeds
            .as_array()
            .unwrap()
            .iter()
            .map(|e| format!("{} · {}", e["title"].as_str().unwrap(), e["description"].as_str().unwrap_or_default()))
            .collect();
        let content = lines.join("\n");
        assert_eq!(content.matches("Paused · A").count(), 1, "{content}");
        assert_eq!(content.matches("Order filled · A").count(), 1, "{content}");
        assert!(!content.contains("· B") && !content.contains("placed") && !content.contains("Hourly"), "{content}");
    }

    #[tokio::test]
    async fn engine_fill_auto_pause_pause_and_cancel_carry_leg_info() {
        use crate::engine::{
            pairing::Decision,
            placer,
            quoter::{CancelReason, DeactivateReason, QuoteAction},
            runner,
            test_support::{env, leg, Fake, TOKEN},
        };
        use crate::types::OrderStatus;
        use rust_decimal_macros::dec;
        use std::sync::Arc;

        let (alerter, mut rx, _dir) = alerter();
        let alerter = Arc::new(alerter);
        let mut configs = ["fill", "auto", "manual", "cancel"].map(|id| leg(id, dec!(0.01)));
        configs[1].paused = true; // The volatility decision has already paused this leg.
        configs[2].paused = true;
        configs[3].token_label = "No".into();
        let e = env(configs.into());
        e.state
            .write()
            .await
            .order_status
            .insert("cancel".into(), OrderStatus::Live { order_id: "o2".into(), price: dec!(0.20) });
        placer::pause_for_fill(&e.state, &alerter, "fill", "o1").await;
        let decisions = [
            ("auto", QuoteAction::Deactivate { order_id: None, reason: DeactivateReason::Volatility }),
            ("manual", QuoteAction::Deactivate { order_id: None, reason: DeactivateReason::Paused }),
            ("cancel", QuoteAction::Cancel { order_id: "o2".into(), reason: CancelReason::DepthDropped }),
        ]
        .into_iter()
        .map(|(id, action)| Decision { config_id: id.into(), action, token_id: TOKEN.into(), tick_size: dec!(0.01) })
        .collect();
        let api = Fake::new(dec!(0.01), dec!(0.01));
        runner::execute(decisions, &api, &e.state, &alerter, &Arc::new(tokio::sync::Notify::new())).await;

        for (kind, label, side, title, detail) in [
            (
                AlertKind::Fill,
                "leg fill",
                "Yes",
                "Order filled",
                "BUY filled. The leg is paused: resume it when ready.",
            ),
            (
                AlertKind::Paused,
                "leg auto",
                "Yes",
                "Auto-paused: price moved",
                "Best bid moved past your auto-pause limit. Resume it from Farms to restart from the current price.",
            ),
            (AlertKind::Paused, "leg manual", "Yes", "Paused", "Order cancelled. Resume it from Farms."),
            (
                AlertKind::OrderCancelled,
                "leg cancel",
                "No",
                "Order cancelled",
                "$150 of No — depth ahead fell below your minimum",
            ),
        ] {
            let alert = tokio::time::timeout(Duration::from_secs(2), rx.recv()).await.unwrap().unwrap();
            assert_eq!((alert.kind, alert.market.as_deref()), (kind, Some("0xabc")));
            let message = if kind == AlertKind::Fill {
                format!("{title} · {label}: {detail}")
            } else {
                format!("{title} · {label}\n{detail}")
            };
            assert_eq!(alert.message, message);
            assert_eq!(
                alert.leg,
                Some(LegInfo {
                    label: label.into(),
                    side: side.into(),
                    slug: "x".into(),
                    title: title.into(),
                    detail: detail.into(),
                })
            );
        }
    }
}

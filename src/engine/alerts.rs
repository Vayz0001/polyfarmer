use crate::notify::Notifications;
use crate::storage::append_alert;
use crate::sync_ext::LockExt;
use crate::types::{Alert, AlertKind, AlertLevel};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tokio::sync::broadcast;
use tracing::error;

/// Max number of alerts buffered in memory when disk writes fail.
const BUFFER_CAP: usize = 256;

/// Drop an identical alert (same kind, market and message) repeated within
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
    /// Last (kind, market, message) and when — used to suppress duplicate emissions.
    last: Mutex<Option<(DedupKey, Instant)>>,
    /// Discord notifications: offered every alert that isn't a duplicate.
    notify: Option<Notifications>,
}

type DedupKey = (AlertKind, Option<String>, String);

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
        // Suppress an identical message repeated within DEDUP_WINDOW (the
        // dual-path engine can emit the same alert twice for one action).
        {
            let mut last = self.last.lock_or_recover();
            let now = Instant::now();
            let key = (alert.kind, alert.market.clone(), alert.message.clone());
            if let Some((previous, t)) = last.as_ref() {
                // Fills are told once each already (`placer::record_fill`):
                // two partial fills can read alike and both are real.
                let repeat = *previous == key && now.duration_since(*t) < DEDUP_WINDOW;
                if repeat && alert.kind != AlertKind::Fill {
                    return;
                }
            }
            *last = Some((key, now));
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
}

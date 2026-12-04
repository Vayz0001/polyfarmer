use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use chrono::NaiveDate;

use crate::sync_ext::{LockExt, RwLockExt};
use crate::types::Alert;

use super::{
    route, send_test, DashboardUrl, MarketRef, Notifier, NotifierHandle, NotifierStatus, NotifySettings, Outgoing,
    PostResult, Transport, WebhookUrl,
};

/// A test message waits at least this long after the last one.
const TEST_EVERY: Duration = Duration::from_secs(5);
/// Longer than the HTTP client's own limit, so its own error normally wins.
const TEST_TIMEOUT: Duration = Duration::from_secs(15);

/// The live notification settings, shared by the engine's alerter and the
/// Settings page, and the sender both feed. Cloning shares them.
#[derive(Clone)]
pub struct Notifications {
    inner: Arc<Inner>,
}

struct Inner {
    dir: PathBuf,
    /// A std lock: the alerter reads it from sync code, and nobody holds it
    /// across an await or a file write.
    state: RwLock<State>,
    /// One save at a time, so two saves can't each drop the other's change.
    saving: tokio::sync::Mutex<()>,
    /// `None` where nothing may be sent (previews, tests).
    sender: Option<Sender>,
    last_test: Mutex<Option<Instant>>,
    /// This computer's dashboard, for alert links when none is saved.
    local_link: RwLock<Option<DashboardUrl>>,
}

struct Sender {
    handle: NotifierHandle,
    transport: Arc<dyn Transport>,
}

struct State {
    settings: NotifySettings,
    /// Why notify.json couldn't be read; notifications stay off until it can.
    unreadable: Option<String>,
}

/// Why a test message wasn't sent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TestRefused {
    NoSender,
    NoWebhook,
    TooSoon,
}

impl Transport for Arc<dyn Transport> {
    fn post<'a>(&'a self, url: &'a WebhookUrl, body: String) -> Pin<Box<dyn Future<Output = PostResult> + Send + 'a>> {
        (**self).post(url, body)
    }
}

impl Notifications {
    /// Read `<dir>/notify.json` and, given a transport, start the sender on
    /// the current Tokio runtime. A file that can't be read leaves
    /// notifications off (see [`Self::unreadable`]) and is never overwritten
    /// until it reads again.
    pub fn load(dir: PathBuf, transport: Option<Arc<dyn Transport>>) -> Self {
        let (settings, unreadable) = match NotifySettings::load(&dir) {
            Ok(settings) => (settings, None),
            Err(e) => (NotifySettings::default(), Some(unreadable_message(&dir, &e))),
        };
        let sender = transport.map(|transport| {
            let handle = Notifier::spawn(Arc::clone(&transport));
            handle.set_webhook(settings.webhook.clone());
            Sender { handle, transport }
        });
        Self {
            inner: Arc::new(Inner {
                dir,
                state: RwLock::new(State { settings, unreadable }),
                saving: tokio::sync::Mutex::new(()),
                sender,
                last_test: Mutex::new(None),
                local_link: RwLock::new(None),
            }),
        }
    }

    /// Use `url`, this computer's dashboard, for alert links while the owner
    /// has saved no address of his own.
    pub fn with_local_link(self, url: DashboardUrl) -> Self {
        *self.inner.local_link.write_or_recover() = Some(url);
        self
    }

    /// This computer's dashboard address, used when none is saved.
    pub fn local_link(&self) -> Option<DashboardUrl> {
        self.inner.local_link.read_or_recover().clone()
    }

    /// Where alert links open: the saved dashboard address, else the local one.
    pub fn link_base(&self) -> Option<DashboardUrl> {
        let saved = self.inner.state.read_or_recover().settings.dashboard_url.clone();
        saved.or_else(|| self.local_link())
    }

    /// The owner-facing reason notifications are off, if notify.json couldn't be read.
    pub fn unreadable(&self) -> Option<String> {
        self.inner.state.read_or_recover().unreadable.clone()
    }

    /// A copy of the current settings.
    pub fn settings(&self) -> NotifySettings {
        self.inner.state.read_or_recover().settings.clone()
    }

    /// Whether this instance can send at all (it has a transport).
    pub fn can_send(&self) -> bool {
        self.inner.sender.is_some()
    }

    /// The sender's latest delivery result; `None` without a sender.
    pub fn status(&self) -> Option<NotifierStatus> {
        self.inner.sender.as_ref().map(|s| s.handle.status())
    }

    /// Queue `alert` if the owner asked for it. Never blocks: the lock is a
    /// short read and the queue drops what it can't hold.
    pub fn offer(&self, alert: &Alert) {
        let Some(sender) = &self.inner.sender else { return };
        let routing = {
            let state = self.inner.state.read_or_recover();
            if state.unreadable.is_some() {
                return;
            }
            // Routing only uses the global toggles and the alert's own market.
            let markets = alert.market.as_ref().and_then(|id| state.settings.markets.get(id).map(|t| (id.clone(), *t)));
            NotifySettings {
                global: state.settings.global,
                markets: markets.into_iter().collect(),
                ..Default::default()
            }
        };
        if !route::wants(&routing, alert) {
            return;
        }
        let outgoing = match &alert.leg {
            Some(leg) => Outgoing {
                ts: alert.ts,
                level: alert.level,
                kind: alert.kind,
                title: leg.title.clone(),
                detail: leg.detail.clone(),
                market: Some(MarketRef {
                    label: leg.label.clone(),
                    side: Some(leg.side.clone()),
                    url: self.link_base().map(|base| base.market_link(&leg.slug)),
                }),
                fields: Vec::new(),
            },
            None => Outgoing::from_text(alert.ts, alert.level, alert.kind, &alert.message),
        };
        sender.handle.push(outgoing);
    }

    /// Send what is queued now and wait for it, for at most `limit`: see
    /// [`NotifierHandle::flush`]. `true` without a sender (nothing to send).
    pub async fn flush(&self, limit: Duration) -> bool {
        match &self.inner.sender {
            Some(sender) => sender.handle.flush(limit).await,
            None => true,
        }
    }

    /// Queue a message the caller has already decided to send.
    pub fn push(&self, item: Outgoing) {
        if let Some(sender) = &self.inner.sender {
            sender.handle.push(item);
        }
    }

    /// Change the settings with `change`, which says whether it changed
    /// anything. A change is written to notify.json first, then takes effect
    /// (the webhook included) with no restart. While the file is unreadable
    /// it is read again first, and nothing is written until it reads.
    pub async fn update(
        &self,
        change: impl FnOnce(&mut NotifySettings) -> bool + Send + 'static,
    ) -> Result<bool, String> {
        self.save(change, false).await
    }

    /// [`Self::update`]; `restart` also starts the sender over on the same
    /// webhook, clearing a rejection.
    async fn save(
        &self,
        change: impl FnOnce(&mut NotifySettings) -> bool + Send + 'static,
        restart: bool,
    ) -> Result<bool, String> {
        // Its own task, so a caller that goes away (a closed tab) can't stop
        // it between writing the file and applying what it wrote.
        let this = self.clone();
        tokio::spawn(async move { this.save_now(change, restart).await })
            .await
            .map_err(|e| format!("Couldn't save the notification settings: {e}"))?
    }

    async fn save_now(&self, change: impl FnOnce(&mut NotifySettings) -> bool, restart: bool) -> Result<bool, String> {
        let _saving = self.inner.saving.lock().await;
        if self.unreadable().is_some() {
            let dir = self.inner.dir.clone();
            let loaded = tokio::task::spawn_blocking(move || {
                NotifySettings::load(&dir).map_err(|e| unreadable_message(&dir, &e))
            })
            .await
            .map_err(|e| format!("Couldn't read the notification settings: {e}"))?;
            match loaded {
                Ok(settings) => self.apply(settings, false),
                Err(message) => {
                    self.inner.state.write_or_recover().unreadable = Some(message.clone());
                    return Err(message);
                }
            }
        }
        let mut next = self.settings();
        if !change(&mut next) {
            return Ok(false);
        }
        let dir = self.inner.dir.clone();
        let saved = next.clone();
        tokio::task::spawn_blocking(move || saved.save(&dir))
            .await
            .map_err(|e| format!("Couldn't save the notification settings: {e}"))?
            .map_err(|e| format!("Couldn't save the notification settings: {e:#}"))?;
        self.apply(next, restart);
        Ok(true)
    }

    /// Save `url` as the webhook. After Discord rejected the webhook, saving
    /// starts delivery over, even with the same URL: the owner may have fixed
    /// it there. Otherwise an unchanged URL keeps the alerts already queued.
    pub async fn save_webhook(&self, url: WebhookUrl) -> Result<(), String> {
        let restart = matches!(self.status(), Some(NotifierStatus::WebhookRejected(_)));
        let change = |s: &mut NotifySettings| {
            s.webhook = Some(url);
            true
        };
        self.save(change, restart).await.map(|_| ())
    }

    fn apply(&self, settings: NotifySettings, restart: bool) {
        let webhook = settings.webhook.clone();
        *self.inner.state.write_or_recover() = State { settings, unreadable: None };
        if let Some(sender) = &self.inner.sender {
            // The notifier ignores an unchanged URL, so clear it first.
            if restart {
                sender.handle.set_webhook(None);
            }
            sender.handle.set_webhook(webhook);
        }
    }

    /// Mark `day`'s rewards summary as sent, if it is on, a webhook is set
    /// and it wasn't sent yet: `Ok(true)` when the caller may send it now.
    /// Saved before anything is sent, so a restart can't send it twice.
    pub async fn claim_daily_summary(&self, day: NaiveDate) -> Result<bool, String> {
        self.update(move |s| {
            let due = s.global.daily_summary && s.webhook.is_some() && s.daily_summary_sent != Some(day);
            if due {
                s.daily_summary_sent = Some(day);
            }
            due
        })
        .await
    }

    /// Send one test message to the saved webhook now, at most once per
    /// [`TEST_EVERY`]. A timeout reads as `PostResult::Failed("timed out")`.
    pub async fn send_test(&self) -> Result<PostResult, TestRefused> {
        let sender = self.inner.sender.as_ref().ok_or(TestRefused::NoSender)?;
        let url = self.settings().webhook.ok_or(TestRefused::NoWebhook)?;
        {
            let mut last = self.inner.last_test.lock_or_recover();
            let now = Instant::now();
            if last.is_some_and(|at| now.duration_since(at) < TEST_EVERY) {
                return Err(TestRefused::TooSoon);
            }
            *last = Some(now);
        }
        Ok(tokio::time::timeout(TEST_TIMEOUT, send_test(&sender.transport, &url))
            .await
            .unwrap_or_else(|_| PostResult::Failed("timed out".into())))
    }
}

fn unreadable_message(dir: &Path, error: &eyre::Report) -> String {
    format!(
        "Notifications are off: {} could not be read ({error:#}). Fix or delete it, then save Settings again.",
        dir.join("notify.json").display()
    )
}

/// A transport for tests: every body it is given goes to the receiver, and
/// every post succeeds. Nothing reaches the network.
#[cfg(test)]
pub(crate) fn fake_transport() -> (Arc<dyn Transport>, tokio::sync::mpsc::UnboundedReceiver<String>) {
    scripted_transport([])
}

/// [`fake_transport`] that answers its first posts with `replies`, in order.
#[cfg(test)]
pub(crate) fn scripted_transport(
    replies: impl IntoIterator<Item = PostResult>,
) -> (Arc<dyn Transport>, tokio::sync::mpsc::UnboundedReceiver<String>) {
    struct Fake(tokio::sync::mpsc::UnboundedSender<String>, Mutex<std::collections::VecDeque<PostResult>>);

    impl Transport for Fake {
        fn post<'a>(
            &'a self,
            _url: &'a WebhookUrl,
            body: String,
        ) -> Pin<Box<dyn Future<Output = PostResult> + Send + 'a>> {
            Box::pin(async move {
                let _ = self.0.send(body);
                self.1.lock_or_recover().pop_front().unwrap_or(PostResult::Ok)
            })
        }
    }

    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    (Arc::new(Fake(tx, Mutex::new(replies.into_iter().collect()))), rx)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::notify::MarketToggles;
    use crate::types::{AlertKind, AlertLevel};
    use tokio::sync::mpsc;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!("polyfarmer-notify-shared-{}", uuid::Uuid::new_v4()));
            crate::fsutil::create_private_dir(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    const URL: &str = "https://discord.com/api/webhooks/123/fake-token";

    fn with_fake(dir: &Path) -> (Notifications, mpsc::UnboundedReceiver<String>) {
        let (transport, rx) = fake_transport();
        (Notifications::load(dir.to_path_buf(), Some(transport)), rx)
    }

    #[tokio::test]
    async fn an_update_is_saved_and_takes_effect_at_once() {
        let dir = TempDir::new();
        let (n, _rx) = with_fake(&dir.0);
        assert_eq!(n.status(), Some(NotifierStatus::Ok));
        let changed = n
            .update(|s| {
                s.webhook = Some(URL.parse().unwrap());
                s.set_market("0xABC", MarketToggles { fills: true, ..MarketToggles::default() });
                true
            })
            .await
            .unwrap();
        assert!(changed);
        assert_eq!(NotifySettings::load(&dir.0).unwrap(), n.settings());
        assert!(n.settings().markets["0xabc"].fills);
        assert!(!n.update(|_| false).await.unwrap(), "no change, nothing written");
    }

    #[tokio::test]
    async fn a_save_its_caller_drops_still_takes_effect() {
        let dir = TempDir::new();
        let (n, _rx) = with_fake(&dir.0);
        let save = n.update(|s| {
            s.global.engine = true;
            true
        });
        // Poll the save exactly once, then drop it, like a closed tab. Not a
        // zero timeout: tokio rounds that up to the next 1 ms tick, and a fast
        // disk can finish the save inside it.
        let mut save = Box::pin(save);
        let first = std::future::poll_fn(|cx| std::task::Poll::Ready(save.as_mut().poll(cx))).await;
        assert!(first.is_pending(), "the save runs in its own task, so one poll can't finish it");
        drop(save);
        let deadline = Instant::now() + Duration::from_secs(5);
        while !NotifySettings::load(&dir.0).is_ok_and(|s| s.global.engine) {
            assert!(Instant::now() < deadline, "the file was never written");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        // Waits for any save still running.
        assert!(!n.update(|_| false).await.unwrap());
        assert!(n.settings().global.engine, "the file and the live settings agree");
    }

    #[tokio::test]
    async fn an_unreadable_file_keeps_notifications_off_and_is_never_overwritten() {
        let dir = TempDir::new();
        let path = dir.0.join("notify.json");
        std::fs::write(&path, "{ not json").unwrap();
        let (n, _rx) = with_fake(&dir.0);
        let message = n.unreadable().unwrap();
        assert!(message.starts_with("Notifications are off: "), "{message}");
        assert!(message.contains(&path.display().to_string()));
        assert!(message.ends_with("Fix or delete it, then save Settings again."));

        let error = n.update(|s| {
            s.global.engine = true;
            true
        });
        assert_eq!(error.await.unwrap_err(), message);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{ not json", "the bad file is left as it was");

        // Fixed (here: deleted), the next save works and notifications are back.
        std::fs::remove_file(&path).unwrap();
        n.update(|s| {
            s.global.engine = true;
            true
        })
        .await
        .unwrap();
        assert!(n.unreadable().is_none());
        assert!(NotifySettings::load(&dir.0).unwrap().global.engine);
    }

    #[tokio::test(start_paused = true)]
    async fn an_alert_goes_out_only_when_wanted_and_while_the_file_reads() {
        let dir = TempDir::new();
        let on = NotifySettings {
            webhook: Some(URL.parse().unwrap()),
            global: crate::notify::GlobalToggles { engine: true, ..Default::default() },
            ..NotifySettings::default()
        };
        on.save(&dir.0).unwrap();
        let (n, mut rx) = with_fake(&dir.0);
        n.offer(&Alert::new(AlertLevel::Warn, AlertKind::Fill, Some("0xabc"), "skipped-kind"));
        n.inner.state.write_or_recover().unreadable = Some("bad".into());
        n.offer(&Alert::new(AlertLevel::Error, AlertKind::Engine, None, "skipped-unreadable"));
        n.inner.state.write_or_recover().unreadable = None;
        n.offer(&Alert::new(AlertLevel::Error, AlertKind::Engine, None, "delivered"));
        let body = tokio::time::timeout(Duration::from_secs(60), rx.recv()).await.unwrap().unwrap();
        let embeds = serde_json::from_str::<serde_json::Value>(&body).unwrap()["embeds"].clone();
        assert_eq!(embeds.as_array().map(Vec::len), Some(1), "{body}");
        assert_eq!(embeds[0]["title"], "delivered", "{body}");
        assert_eq!(embeds[0]["color"], 0xF23F43, "red, for an error: {body}");
        assert!(!body.contains("skipped"), "{body}");
    }

    /// An alert's text becomes its embed: "Head · Label" gives the title and the market.
    #[tokio::test(start_paused = true)]
    async fn an_offered_alert_is_split_into_title_market_and_detail() {
        let dir = TempDir::new();
        let mut settings = NotifySettings { webhook: Some(URL.parse().unwrap()), ..NotifySettings::default() };
        settings.set_market("0xabc", MarketToggles { fills: true, ..MarketToggles::default() });
        settings.save(&dir.0).unwrap();
        let (n, mut rx) = with_fake(&dir.0);
        let text = "Order filled · Will it rain: today?: BUY @ 21¢ filled. The leg is paused: resume it when ready.";
        n.offer(&Alert::new(AlertLevel::Warn, AlertKind::Fill, Some("0xabc"), text));
        let body = tokio::time::timeout(Duration::from_secs(60), rx.recv()).await.unwrap().unwrap();
        let embed = serde_json::from_str::<serde_json::Value>(&body).unwrap()["embeds"][0].clone();
        assert_eq!(embed["title"], "Order filled");
        assert_eq!(
            embed["description"],
            "Will it rain: today?\nBUY @ 21¢ filled. The leg is paused: resume it when ready."
        );
        assert_eq!(embed["color"], 0x23A55A, "green, for a fill");
    }

    #[tokio::test(start_paused = true)]
    async fn an_offered_leg_uses_saved_local_or_no_dashboard_link() {
        for (saved, local, description) in [
            (
                Some("https://bot.example.com"),
                true,
                "[Rain](https://bot.example.com/markets/view?slug=will-it+rain)\nTrade confirmed",
            ),
            (None, true, "[Rain](http://localhost:18080/markets/view?slug=will-it+rain)\nTrade confirmed"),
            (None, false, "Rain\nTrade confirmed"),
        ] {
            let dir = TempDir::new();
            let mut settings = NotifySettings {
                webhook: Some(URL.parse().unwrap()),
                dashboard_url: saved.map(|url| DashboardUrl::parse(url).unwrap()),
                ..Default::default()
            };
            settings.set_market("0xabc", MarketToggles { fills: true, ..Default::default() });
            settings.save(&dir.0).unwrap();
            let (n, mut rx) = with_fake(&dir.0);
            let n = if local { n.with_local_link(DashboardUrl::from_bind("0.0.0.0:18080").unwrap()) } else { n };
            let mut alert = Alert::new(AlertLevel::Warn, AlertKind::Fill, Some("0xabc"), "Legacy Activity text");
            alert.leg = Some(crate::types::LegInfo {
                label: "Rain".into(),
                side: "No".into(),
                slug: "will-it rain".into(),
                title: "Order filled".into(),
                detail: "Trade confirmed".into(),
            });
            n.offer(&alert);
            let body = tokio::time::timeout(Duration::from_secs(60), rx.recv()).await.unwrap().unwrap();
            let json: serde_json::Value = serde_json::from_str(&body).unwrap();
            let embed = &json["embeds"][0];
            assert_eq!(embed["title"], "Order filled");
            assert_eq!(embed["description"], description);
            assert_eq!(embed["footer"]["text"], "No · Polyfarmer");
        }
    }

    #[tokio::test]
    async fn links_use_the_saved_dashboard_address_else_the_local_one() {
        let dir = TempDir::new();
        let n = Notifications::load(dir.0.clone(), None);
        assert_eq!(n.link_base(), None, "neither is known");
        let local = DashboardUrl::from_bind("0.0.0.0:8080").unwrap();
        let n = n.with_local_link(local.clone());
        assert_eq!(n.link_base(), Some(local.clone()));
        let saved = DashboardUrl::parse("https://bot.example.com").unwrap();
        let chosen = saved.clone();
        n.update(move |s| {
            s.dashboard_url = Some(chosen);
            true
        })
        .await
        .unwrap();
        assert_eq!(n.link_base(), Some(saved));
        n.update(|s| {
            s.dashboard_url = None;
            true
        })
        .await
        .unwrap();
        assert_eq!(n.link_base(), Some(local), "cleared: back to the local dashboard");
    }

    fn engine_on(dir: &Path) {
        let settings = NotifySettings {
            webhook: Some(URL.parse().unwrap()),
            global: crate::notify::GlobalToggles { engine: true, ..Default::default() },
            ..NotifySettings::default()
        };
        settings.save(dir).unwrap();
    }

    /// The titles of the next body's embeds, one per line.
    async fn content(rx: &mut mpsc::UnboundedReceiver<String>) -> String {
        let body = tokio::time::timeout(Duration::from_secs(60), rx.recv()).await.unwrap().unwrap();
        let embeds = serde_json::from_str::<serde_json::Value>(&body).unwrap()["embeds"].clone();
        let titles: Vec<_> =
            embeds.as_array().unwrap().iter().map(|e| e["title"].as_str().unwrap().to_owned()).collect();
        titles.join("\n")
    }

    /// Discord said 404; the owner saves the same URL again (recreated in
    /// Discord, or just retrying): delivery starts over with a clean status.
    #[tokio::test(start_paused = true)]
    async fn saving_the_same_webhook_again_clears_a_rejection() {
        let dir = TempDir::new();
        engine_on(&dir.0);
        let (transport, mut rx) = scripted_transport([PostResult::Rejected(404)]);
        let n = Notifications::load(dir.0.clone(), Some(transport));
        n.offer(&Alert::new(AlertLevel::Error, AlertKind::Engine, None, "refused"));
        assert!(content(&mut rx).await.ends_with("refused"));
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        assert_eq!(n.status(), Some(NotifierStatus::WebhookRejected(404)));

        n.save_webhook(URL.parse().unwrap()).await.unwrap();
        assert_eq!(n.status(), Some(NotifierStatus::Ok));
        n.offer(&Alert::new(AlertLevel::Error, AlertKind::Engine, None, "after saving again"));
        assert!(content(&mut rx).await.ends_with("after saving again"));
    }

    /// Saving the working webhook again (an extra click on Save) keeps the
    /// alerts already waiting for the batch window: same channel, same toggles.
    #[tokio::test(start_paused = true)]
    async fn saving_a_working_webhook_again_keeps_queued_alerts() {
        let dir = TempDir::new();
        engine_on(&dir.0);
        let (n, mut rx) = with_fake(&dir.0);
        n.offer(&Alert::new(AlertLevel::Error, AlertKind::Engine, None, "queued before saving"));
        n.save_webhook(URL.parse().unwrap()).await.unwrap();
        assert!(n.flush(Duration::from_secs(4)).await);
        let body = rx.try_recv().expect("the queued alert is sent");
        assert_eq!(body.matches("queued before saving").count(), 1, "{body}");
    }

    /// The shutdown's own alerts go out at once when flushed, not after the window.
    #[tokio::test(start_paused = true)]
    async fn a_flush_sends_offered_alerts_at_once() {
        let dir = TempDir::new();
        engine_on(&dir.0);
        let (n, mut rx) = with_fake(&dir.0);
        let start = tokio::time::Instant::now();
        n.offer(&Alert::new(AlertLevel::Warn, AlertKind::Engine, None, "Bot shutting down"));
        assert!(n.flush(Duration::from_secs(4)).await);
        assert_eq!(tokio::time::Instant::now(), start);
        assert!(rx.try_recv().unwrap().contains("Bot shutting down"));
        assert!(Notifications::load(dir.0.clone(), None).flush(Duration::from_secs(4)).await, "no sender");
    }

    #[tokio::test]
    async fn the_daily_summary_is_claimed_once_a_day_and_only_with_a_webhook() {
        let dir = TempDir::new();
        let (n, _rx) = with_fake(&dir.0);
        let day = NaiveDate::from_ymd_opt(2026, 12, 2).unwrap();
        assert!(!n.claim_daily_summary(day).await.unwrap(), "no webhook");
        n.update(|s| {
            s.webhook = Some(URL.parse().unwrap());
            true
        })
        .await
        .unwrap();
        assert!(n.claim_daily_summary(day).await.unwrap());
        assert_eq!(NotifySettings::load(&dir.0).unwrap().daily_summary_sent, Some(day), "saved");
        assert!(!n.claim_daily_summary(day).await.unwrap(), "once a day");
        n.update(|s| {
            s.global.daily_summary = false;
            true
        })
        .await
        .unwrap();
        assert!(!n.claim_daily_summary(day.succ_opt().unwrap()).await.unwrap(), "off");
    }

    #[tokio::test]
    async fn a_test_message_needs_a_sender_and_a_webhook_and_waits_between_sends() {
        let dir = TempDir::new();
        let preview = Notifications::load(dir.0.clone(), None);
        assert_eq!(preview.send_test().await, Err(TestRefused::NoSender));
        assert_eq!(preview.status(), None);

        let (n, mut rx) = with_fake(&dir.0);
        assert_eq!(n.send_test().await, Err(TestRefused::NoWebhook));
        n.update(|s| {
            s.webhook = Some(URL.parse().unwrap());
            true
        })
        .await
        .unwrap();
        assert_eq!(n.send_test().await, Ok(PostResult::Ok));
        assert!(rx.recv().await.unwrap().contains("Polyfarmer test message"));
        assert_eq!(n.send_test().await, Err(TestRefused::TooSoon));
        assert!(rx.try_recv().is_err());
    }
}

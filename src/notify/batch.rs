use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use tokio::sync::{mpsc, watch};
use tokio::time::{self, Instant};

use super::{message, Outgoing, PostResult, Transport, WebhookUrl};

const CAPACITY: usize = 512;
const WINDOW: Duration = Duration::from_secs(10);
const ATTEMPTS: u32 = 5;
const MAX_DELAY: Duration = Duration::from_secs(60);
// Keep the overflow count and the webhook generation in one atomic so a push
// racing a settings change can't charge its drop to the new webhook.
const ENABLED: u64 = 1 << 32;
const DROP_MASK: u64 = ENABLED - 1;
const GENERATION_MASK: u64 = !DROP_MASK;

/// The latest delivery result for the currently configured webhook.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum NotifierStatus {
    #[default]
    Ok,
    LastError(String, DateTime<Utc>),
    WebhookRejected(u16),
}

/// Entrypoint for the background batching worker.
pub struct Notifier;

/// Clonable producer and control handle. Dropping every handle stops the worker.
#[derive(Clone)]
pub struct NotifierHandle {
    tx: mpsc::Sender<Queued>,
    config: watch::Sender<Config>,
    status: watch::Receiver<(u64, NotifierStatus)>,
    state: Arc<AtomicU64>,
}

#[derive(Clone, Default)]
struct Config {
    generation: u64,
    url: Option<WebhookUrl>,
}

struct Queued {
    generation: u64,
    item: Outgoing,
}

impl Notifier {
    /// Start a worker on the current Tokio runtime, with sending disabled until configured.
    pub fn spawn(transport: impl Transport) -> NotifierHandle {
        let (tx, rx) = mpsc::channel(CAPACITY);
        let (config, changes) = watch::channel(Config::default());
        let (report, status) = watch::channel((0, NotifierStatus::Ok));
        let state = Arc::new(AtomicU64::new(0));
        let queue = Queue { rx, state: Arc::clone(&state), pending: None };
        tokio::spawn(worker(transport, queue, changes, report));
        NotifierHandle { tx, config, status, state }
    }
}

impl NotifierHandle {
    /// Submit an alert without blocking. Disabled webhooks and full queues discard it.
    pub fn push(&self, item: Outgoing) {
        let generation = self.state.load(Relaxed) & GENERATION_MASK;
        if generation & ENABLED == 0 {
            return;
        }
        if let Err(mpsc::error::TrySendError::Full(_)) = self.tx.try_send(Queued { generation, item }) {
            let _ = self.state.try_update(Relaxed, Relaxed, |state| {
                (state & GENERATION_MASK == generation && state & DROP_MASK < DROP_MASK)
                    .then_some(state.wrapping_add(1))
            });
        }
    }

    /// Change the destination and invalidate queued and in-flight work for the old one.
    pub fn set_webhook(&self, url: Option<WebhookUrl>) {
        self.config.send_if_modified(|config| {
            if config.url == url {
                return false;
            }
            let enabled = if url.is_some() { ENABLED } else { 0 };
            config.generation = (config.generation & !ENABLED).wrapping_add(2 * ENABLED) | enabled;
            config.url = url;
            self.state.store(config.generation, Relaxed);
            true
        });
    }

    /// Read delivery status; a changed webhook starts with a clean status.
    pub fn status(&self) -> NotifierStatus {
        let config = self.config.borrow();
        let (generation, status) = &*self.status.borrow();
        if *generation == config.generation {
            status.clone()
        } else {
            NotifierStatus::Ok
        }
    }
}

struct Queue {
    rx: mpsc::Receiver<Queued>,
    state: Arc<AtomicU64>,
    pending: Option<Queued>,
}

impl Queue {
    async fn next(&mut self, generation: u64) -> Option<Outgoing> {
        loop {
            let queued = match self.pending.take() {
                Some(queued) => queued,
                None => self.rx.recv().await?,
            };
            if queued.generation == generation {
                return Some(queued.item);
            }
            if queued.generation == self.state.load(Relaxed) & GENERATION_MASK {
                // A producer can see the new generation before the worker sees the watch change.
                self.pending = Some(queued);
                return None;
            }
        }
    }

    fn take_drops(&self, generation: u64) -> u32 {
        self.state
            .try_update(Relaxed, Relaxed, |state| (state & GENERATION_MASK == generation).then_some(generation))
            .map_or(0, |state| (state & DROP_MASK) as u32)
    }

    fn reject(&self, generation: u64) {
        let _ = self.state.try_update(Relaxed, Relaxed, |state| {
            (state & GENERATION_MASK == generation).then_some(generation & !ENABLED)
        });
    }
}

async fn worker(
    transport: impl Transport,
    mut queue: Queue,
    mut changes: watch::Receiver<Config>,
    report: watch::Sender<(u64, NotifierStatus)>,
) {
    loop {
        let config = changes.borrow_and_update().clone();
        let work = async {
            if let Some(url) = &config.url {
                let Some(code) = deliver(&transport, url, &mut queue, config.generation, &report).await else {
                    return;
                };
                queue.reject(config.generation);
                report.send_replace((config.generation, NotifierStatus::WebhookRejected(code)));
            }
            // No producer stamps alerts with a disabled generation. Discard old ones.
            queue.next(config.generation & !ENABLED).await;
        };
        let changed = tokio::select! {
            biased;
            changed = changes.changed() => changed,
            () = work => changes.changed().await,
        };
        if changed.is_err() {
            return;
        }
    }
}

async fn deliver(
    transport: &impl Transport,
    url: &WebhookUrl,
    queue: &mut Queue,
    generation: u64,
    report: &watch::Sender<(u64, NotifierStatus)>,
) -> Option<u16> {
    let mut items = Vec::new();
    while let Some(first) = queue.next(generation).await {
        items.push(first);
        let deadline = time::sleep_until(Instant::now() + WINDOW);
        tokio::pin!(deadline);
        // Bound both the pending batch and the channel during bursts.
        while items.len() < CAPACITY {
            tokio::select! {
                biased;
                () = &mut deadline => break,
                item = queue.next(generation) => items.push(item?),
            }
        }
        if items.len() == CAPACITY {
            deadline.await;
        }
        let mut batch_ok = true;
        let bodies = message::batch(&items, queue.take_drops(generation));
        items.clear();
        for body in bodies {
            match send(transport, url, body).await {
                NotifierStatus::Ok => {}
                NotifierStatus::WebhookRejected(code) => return Some(code),
                status @ NotifierStatus::LastError(..) => {
                    batch_ok = false;
                    report.send_replace((generation, status));
                }
            }
        }
        if batch_ok {
            report.send_replace((generation, NotifierStatus::Ok));
        }
    }
    None
}

async fn send(transport: &impl Transport, url: &WebhookUrl, mut body: String) -> NotifierStatus {
    let mut attempt = 1;
    loop {
        let last = attempt == ATTEMPTS;
        let request = if last { std::mem::take(&mut body) } else { body.clone() };
        let (error, delay) = match transport.post(url, request).await {
            PostResult::Ok => return NotifierStatus::Ok,
            PostResult::Rejected(code @ (401 | 403 | 404)) => {
                return NotifierStatus::WebhookRejected(code);
            }
            PostResult::Rejected(code) => {
                return NotifierStatus::LastError(format!("Discord HTTP {code}"), Utc::now());
            }
            PostResult::RateLimited { retry_after } => ("Discord rate limit (HTTP 429)".into(), retry_after),
            PostResult::Failed(error) => (error, Duration::from_secs(1 << attempt)),
        };
        if last {
            return NotifierStatus::LastError(error, Utc::now());
        }
        time::sleep(delay.min(MAX_DELAY)).await;
        attempt += 1;
    }
}

#[cfg(test)]
#[path = "batch_tests.rs"]
mod tests;

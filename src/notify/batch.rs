use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::{self, Instant};

use super::{message, Outgoing, PostResult, Transport, WebhookUrl};

const CAPACITY: usize = 512;
const WINDOW: Duration = Duration::from_secs(10);
const ATTEMPTS: u32 = 5;
const MAX_DELAY: Duration = Duration::from_secs(60);
const FLUSH_REQUESTS: usize = 8;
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
    flushes: mpsc::Sender<Flush>,
}

/// Answered once everything queued before the request was sent.
type Flush = oneshot::Sender<()>;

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
        let (flushes, flush_requests) = mpsc::channel(FLUSH_REQUESTS);
        let state = Arc::new(AtomicU64::new(0));
        let queue = Queue { rx, state: Arc::clone(&state), pending: None };
        tokio::spawn(worker(transport, queue, flush_requests, changes, report));
        NotifierHandle { tx, config, status, state, flushes }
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

    /// Send everything queued now, without waiting for the batch window, and
    /// wait for it for at most `limit` (retries and rate limits included).
    /// `true` once all of it was sent, or failed for good, or there was
    /// nothing to send; `false` at the limit, or if the webhook changed or
    /// was rejected meanwhile. For shutdown, before the runtime stops the worker.
    pub async fn flush(&self, limit: Duration) -> bool {
        if self.state.load(Relaxed) & ENABLED == 0 {
            return true;
        }
        let (ack, done) = oneshot::channel();
        let flushed = async {
            self.flushes.send(ack).await.ok()?;
            done.await.ok()
        };
        matches!(time::timeout(limit, flushed).await, Ok(Some(())))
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

/// What a dequeued alert means for the generation being delivered.
enum Sorted {
    Deliver(Outgoing),
    /// For a newer generation: kept for it, and this one is done.
    Newer,
    /// For an old generation: dropped.
    Stale,
}

impl Queue {
    async fn next(&mut self, generation: u64) -> Option<Outgoing> {
        loop {
            let queued = match self.pending.take() {
                Some(queued) => queued,
                None => self.rx.recv().await?,
            };
            match self.sort(queued, generation) {
                Sorted::Deliver(item) => return Some(item),
                Sorted::Newer => return None,
                Sorted::Stale => {}
            }
        }
    }

    /// [`Self::next`] without waiting: `None` when nothing for `generation` is queued now.
    fn next_now(&mut self, generation: u64) -> Option<Outgoing> {
        loop {
            let queued = match self.pending.take() {
                Some(queued) => queued,
                None => self.rx.try_recv().ok()?,
            };
            match self.sort(queued, generation) {
                Sorted::Deliver(item) => return Some(item),
                Sorted::Newer => return None,
                Sorted::Stale => {}
            }
        }
    }

    fn sort(&mut self, queued: Queued, generation: u64) -> Sorted {
        if queued.generation == generation {
            return Sorted::Deliver(queued.item);
        }
        if queued.generation == self.state.load(Relaxed) & GENERATION_MASK {
            // A producer can see the new generation before the worker sees the watch change.
            self.pending = Some(queued);
            return Sorted::Newer;
        }
        Sorted::Stale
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
    mut flushes: mpsc::Receiver<Flush>,
    mut changes: watch::Receiver<Config>,
    report: watch::Sender<(u64, NotifierStatus)>,
) {
    loop {
        let config = changes.borrow_and_update().clone();
        let work = async {
            if let Some(url) = &config.url {
                let Some(code) = deliver(&transport, url, &mut queue, &mut flushes, config.generation, &report).await
                else {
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
    flushes: &mut mpsc::Receiver<Flush>,
    generation: u64,
    report: &watch::Sender<(u64, NotifierStatus)>,
) -> Option<u16> {
    let mut items = Vec::new();
    let mut not_before = Instant::now();
    // Flush requests waiting for everything queued before them to be sent.
    let mut flushing: Vec<Flush> = Vec::new();
    loop {
        if flushing.is_empty() {
            tokio::select! {
                biased;
                flush = flushes.recv() => flushing.push(flush?),
                item = queue.next(generation) => items.push(item?),
            }
        }
        if flushing.is_empty() {
            let deadline = time::sleep_until(Instant::now() + WINDOW);
            tokio::pin!(deadline);
            // Bound both the pending batch and the channel during bursts.
            loop {
                tokio::select! {
                    biased;
                    flush = flushes.recv() => {
                        flushing.push(flush?);
                        break;
                    }
                    () = &mut deadline => break,
                    item = queue.next(generation), if items.len() < CAPACITY => items.push(item?),
                }
            }
        }
        // A flush takes what is queued now, without waiting for more.
        let mut drained = true;
        if !flushing.is_empty() {
            while items.len() < CAPACITY {
                let Some(item) = queue.next_now(generation) else { break };
                items.push(item);
            }
            drained = items.len() < CAPACITY;
        }
        if items.is_empty() {
            for flush in flushing.drain(..) {
                let _ = flush.send(());
            }
            continue;
        }
        let mut batch_ok = true;
        let bodies = message::batch(&items, queue.take_drops(generation));
        items.clear();
        for body in bodies {
            match send(transport, url, body, &mut not_before).await {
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
        if drained {
            for flush in flushing.drain(..) {
                let _ = flush.send(());
            }
        }
    }
}

/// Post `body`, with retries. `not_before` is when Discord allows the next
/// post (after a 429), for this body and the ones after it.
async fn send(
    transport: &impl Transport,
    url: &WebhookUrl,
    mut body: String,
    not_before: &mut Instant,
) -> NotifierStatus {
    let mut attempt = 1;
    loop {
        time::sleep_until(*not_before).await;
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
            PostResult::RateLimited { retry_after } => {
                *not_before = Instant::now() + retry_after.min(MAX_DELAY);
                ("Discord rate limit (HTTP 429)".into(), Duration::ZERO)
            }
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

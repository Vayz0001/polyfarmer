use std::collections::VecDeque;
use std::future::{self, Future};
use std::pin::Pin;
use std::sync::Mutex;

use super::*;
use crate::types::{AlertKind, AlertLevel};

const PRIMARY: &str = "https://discord.com/api/webhooks/123456789/stub";
const REPLACEMENT: &str = "https://canary.discord.com/api/webhooks/987654321/stub";

struct Posted {
    url: WebhookUrl,
    body: String,
    at: Instant,
}

impl Posted {
    /// The drop note, if any, then each embed's title, one per line.
    fn content(&self) -> String {
        let body = serde_json::from_str::<serde_json::Value>(&self.body).unwrap();
        let note = body["content"].as_str().map(str::to_owned);
        let titles = body["embeds"].as_array().unwrap().iter().map(|e| e["title"].as_str().unwrap().to_owned());
        note.into_iter().chain(titles).collect::<Vec<_>>().join("\n")
    }
}

struct Fake {
    responses: Mutex<VecDeque<PostResult>>,
    posted: mpsc::UnboundedSender<Posted>,
    hangs: bool,
}

impl Transport for Fake {
    fn post<'a>(&'a self, url: &'a WebhookUrl, body: String) -> Pin<Box<dyn Future<Output = PostResult> + Send + 'a>> {
        Box::pin(async move {
            self.posted.send(Posted { url: url.clone(), body, at: Instant::now() }).unwrap();
            if self.hangs {
                future::pending().await
            } else {
                self.responses.lock().unwrap().pop_front().unwrap_or(PostResult::Ok)
            }
        })
    }
}

fn start(
    responses: impl IntoIterator<Item = PostResult>,
    hangs: bool,
) -> (NotifierHandle, mpsc::UnboundedReceiver<Posted>) {
    let (posted, receiver) = mpsc::unbounded_channel();
    let handle = Notifier::spawn(Fake { responses: Mutex::new(responses.into_iter().collect()), posted, hangs });
    handle.set_webhook(Some(PRIMARY.parse().unwrap()));
    (handle, receiver)
}

fn alert(text: impl Into<String>) -> Outgoing {
    Outgoing::from_text(DateTime::from_timestamp(0, 0).unwrap(), AlertLevel::Info, AlertKind::Engine, &text.into())
}

/// Enough alerts to fill one message, so the next one goes in a second body.
fn fill_one_body(handle: &NotifierHandle) {
    for _ in 0..10 {
        handle.push(alert("first body"));
    }
}

async fn next_post(posted: &mut mpsc::UnboundedReceiver<Posted>) -> Posted {
    time::timeout(Duration::from_secs(90), posted.recv()).await.unwrap().unwrap()
}

#[tokio::test(start_paused = true)]
async fn alerts_share_the_first_items_ten_second_window() {
    let (handle, mut posted) = start([], false);
    let start = Instant::now();
    handle.push(alert("first"));
    tokio::task::yield_now().await;
    time::advance(Duration::from_secs(9)).await;
    handle.push(alert("second"));
    assert!(posted.try_recv().is_err());

    let first = next_post(&mut posted).await;
    assert_eq!(first.at - start, WINDOW);
    assert_eq!(first.content(), "first\nsecond");
    handle.push(alert("next batch"));
    let next = next_post(&mut posted).await;
    assert_eq!(next.at - first.at, WINDOW);
    assert!(next.content().ends_with("next batch"));
}

#[tokio::test(start_paused = true)]
async fn full_queue_reports_drops_at_the_start_of_the_next_batch() {
    let (handle, mut posted) = start([], false);
    for _ in 0..CAPACITY {
        handle.push(alert("retained"));
    }
    for _ in 0..3 {
        handle.push(alert("overflow"));
    }

    let mut retained = 0;
    while retained < CAPACITY {
        let content = next_post(&mut posted).await.content();
        if retained == 0 {
            assert!(content.starts_with("3 alerts were dropped (too many at once).\n"));
        } else {
            assert!(!content.contains("alerts were dropped"));
        }
        assert!(!content.contains("overflow"));
        retained += content.matches("retained").count();
    }
    assert_eq!(retained, CAPACITY);

    handle.push(alert("after overflow"));
    assert_eq!(next_post(&mut posted).await.content(), "after overflow");
}

#[tokio::test(start_paused = true)]
async fn rate_limit_retries_the_same_body_after_the_capped_delay() {
    let (handle, mut posted) =
        start([PostResult::RateLimited { retry_after: Duration::from_secs(120) }, PostResult::Ok], false);
    handle.push(alert("rate limited"));
    let first = next_post(&mut posted).await;
    let retry = next_post(&mut posted).await;
    assert_eq!(retry.at - first.at, Duration::from_secs(60));
    assert_eq!(retry.body, first.body);
    assert_eq!(handle.status(), NotifierStatus::Ok);
}

#[tokio::test(start_paused = true)]
async fn server_failure_backs_off_and_gives_up_on_the_fifth_attempt() {
    let (handle, mut posted) = start((0..5).map(|_| PostResult::Failed("HTTP 503".into())), false);
    handle.push(alert("failing batch"));
    let first = next_post(&mut posted).await;
    for offset in [2, 6, 14, 30] {
        let retry = next_post(&mut posted).await;
        assert_eq!(retry.at - first.at, Duration::from_secs(offset));
        assert_eq!(retry.body, first.body);
    }
    assert!(matches!(&handle.status(), NotifierStatus::LastError(error, _) if error == "HTTP 503"));
    handle.push(alert("next batch"));
    let next = next_post(&mut posted).await;
    assert_eq!(next.at - first.at, Duration::from_secs(40));
    assert!(next.content().ends_with("next batch"));
    assert_eq!(handle.status(), NotifierStatus::Ok);
}

#[tokio::test(start_paused = true)]
async fn http_401_403_and_404_stop_delivery_until_the_webhook_changes() {
    for code in [401, 403, 404] {
        let (handle, mut posted) = start([PostResult::Rejected(code)], false);
        fill_one_body(&handle);
        handle.push(alert("unsent second part"));
        next_post(&mut posted).await;
        assert_eq!(handle.status(), NotifierStatus::WebhookRejected(code));

        handle.set_webhook(Some(PRIMARY.parse().unwrap()));
        handle.push(alert("unsent while rejected"));
        time::advance(WINDOW).await;
        assert!(posted.try_recv().is_err());
        assert_eq!(handle.status(), NotifierStatus::WebhookRejected(code));

        handle.set_webhook(Some(REPLACEMENT.parse().unwrap()));
        assert_eq!(handle.status(), NotifierStatus::Ok);
        handle.push(alert("new webhook"));
        let sent = next_post(&mut posted).await;
        assert_eq!(sent.url, REPLACEMENT.parse().unwrap());
        assert_eq!(sent.content(), "new webhook");
    }
}

#[tokio::test(start_paused = true)]
async fn clearing_discards_the_in_progress_batch_and_queue_even_if_immediately_replaced() {
    let (handle, mut posted) = start([], false);
    handle.push(alert("old batch"));
    tokio::task::yield_now().await;
    handle.push(alert("old queue"));
    handle.set_webhook(None);
    handle.push(alert("disabled"));
    handle.set_webhook(Some(REPLACEMENT.parse().unwrap()));
    handle.push(alert("new alert"));

    let sent = next_post(&mut posted).await;
    assert_eq!(sent.url, REPLACEMENT.parse().unwrap());
    assert_eq!(sent.content(), "new alert");
}

#[tokio::test(start_paused = true)]
async fn push_does_not_block_when_post_hangs() {
    let (handle, mut posted) = start([], true);
    handle.push(alert("hanging post"));
    next_post(&mut posted).await;

    let producer = handle.clone();
    let (finished, receipt) = std::sync::mpsc::channel();
    let thread = std::thread::spawn(move || {
        for _ in 0..=CAPACITY {
            producer.push(alert("while hung"));
        }
        finished.send(()).unwrap();
    });
    receipt.recv_timeout(Duration::from_secs(2)).unwrap();
    thread.join().unwrap();

    handle.set_webhook(None);
    tokio::task::yield_now().await;
    handle.set_webhook(Some(REPLACEMENT.parse().unwrap()));
    handle.push(alert("after cancelling hung post"));
    let sent = next_post(&mut posted).await;
    assert_eq!(sent.content(), "after cancelling hung post");
}

/// The first body of a batch runs out of retries on 429s: the second isn't
/// posted into the same rate limit, but after its last retry_after.
#[tokio::test(start_paused = true)]
async fn the_next_body_waits_out_the_last_rate_limit() {
    let retry_after = Duration::from_secs(10);
    let (handle, mut posted) = start((0..ATTEMPTS).map(|_| PostResult::RateLimited { retry_after }), false);
    fill_one_body(&handle);
    handle.push(alert("second body"));
    let mut last_try = None;
    for _ in 0..ATTEMPTS {
        last_try = Some(next_post(&mut posted).await.at);
    }
    let second = next_post(&mut posted).await;
    assert!(second.content().ends_with("second body"));
    let last_try = last_try.unwrap();
    assert!(second.at - last_try >= retry_after, "posted {:?} after the last 429", second.at - last_try);
}

const FLUSH_LIMIT: Duration = Duration::from_secs(8);

#[tokio::test(start_paused = true)]
async fn flush_sends_what_is_queued_now_without_waiting_for_the_window() {
    let (handle, mut posted) = start([], false);
    let start = Instant::now();
    handle.push(alert("first"));
    tokio::task::yield_now().await;
    handle.push(alert("second"));
    assert!(handle.flush(FLUSH_LIMIT).await, "everything handed over");
    let sent = posted.try_recv().expect("posted before flush returned");
    assert_eq!(sent.at, start, "no batch window");
    assert_eq!(sent.content(), "first\nsecond");
    assert!(posted.try_recv().is_err());

    // Batching goes on as before afterwards.
    handle.push(alert("later"));
    let later = next_post(&mut posted).await;
    assert_eq!(later.at - start, WINDOW);
}

#[tokio::test(start_paused = true)]
async fn flush_sends_a_queue_longer_than_one_batch() {
    let (handle, mut posted) = start([], false);
    for _ in 0..CAPACITY {
        handle.push(alert("queued"));
    }
    // The worker takes a full batch; three more wait in the channel.
    tokio::task::yield_now().await;
    for _ in 0..3 {
        handle.push(alert("queued"));
    }
    let start = Instant::now();
    assert!(handle.flush(FLUSH_LIMIT).await);
    let mut count = 0;
    while let Ok(sent) = posted.try_recv() {
        assert_eq!(sent.at, start);
        count += sent.content().matches("queued").count();
    }
    assert_eq!(count, CAPACITY + 3);
}

#[tokio::test(start_paused = true)]
async fn flush_stops_at_its_limit_when_discord_hangs_or_rate_limits() {
    let cases = [(vec![], true), (vec![PostResult::RateLimited { retry_after: Duration::from_secs(60) }], false)];
    for (responses, hangs) in cases {
        let (handle, mut posted) = start(responses, hangs);
        handle.push(alert("stuck"));
        let start = Instant::now();
        assert!(!handle.flush(FLUSH_LIMIT).await, "not everything was sent");
        assert_eq!(Instant::now() - start, FLUSH_LIMIT);
        assert!(posted.try_recv().is_ok(), "it was tried at once");
    }
}

#[tokio::test(start_paused = true)]
async fn flush_returns_at_once_with_nothing_to_send_or_no_webhook() {
    let (handle, _posted) = start([], false);
    let start = Instant::now();
    assert!(handle.flush(FLUSH_LIMIT).await);
    handle.set_webhook(None);
    handle.push(alert("never sent"));
    assert!(handle.flush(FLUSH_LIMIT).await);
    assert_eq!(Instant::now(), start);
}

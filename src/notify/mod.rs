//! Discord webhook settings, message rendering, and background delivery.

mod batch;
mod message;
mod settings;
mod webhook;

pub use batch::{Notifier, NotifierHandle, NotifierStatus};
pub use message::{build_messages, Level, Outgoing};
pub use settings::{GlobalToggles, MarketToggles, NotifySettings};
pub use webhook::{send_test, HttpTransport, PostResult, Transport, WebhookUrl};

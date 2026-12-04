//! Discord webhook settings, message rendering, and background delivery.

mod batch;
mod message;
mod route;
mod settings;
mod shared;
mod webhook;

pub use batch::{Notifier, NotifierHandle, NotifierStatus};
pub use message::{MarketRef, Outgoing};
pub use route::wants;
pub use settings::{DashboardUrl, GlobalToggles, MarketToggles, NotifySettings};
#[cfg(test)]
pub(crate) use shared::fake_transport;
pub use shared::{Notifications, TestRefused};
pub use webhook::{send_test, HttpTransport, PostResult, Transport, WebhookUrl};

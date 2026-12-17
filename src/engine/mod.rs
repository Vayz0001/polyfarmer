//! Trading engine: WebSocket order-book tracking, quote logic, order
//! placement/cancellation via the Polymarket V2 CLOB, and the heartbeat watchdog.
//!
//! `config`, `storage`, and `types` live at the crate root since they are shared
//! with the web layer.

pub mod alerts;
pub mod executor;
pub mod heartbeat;
pub(crate) mod order_asset;
pub mod orderbook;
pub mod pairing;
pub mod placer;
pub mod quoter;
pub mod rewards_left;
pub mod runner;
#[cfg(test)]
pub(crate) mod test_support;
pub mod user_feed;
pub mod ws_manager;
pub mod zone;
pub mod zone_data;

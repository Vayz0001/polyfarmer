//! Polyfarmer — self-hosted Polymarket LP-rewards bot.
//!
//! Single binary: the trading [`engine`] and the [`web`] dashboard run together
//! in one process. Exposed as a library so the router and engine are testable.

pub mod app;
pub mod cache;
pub mod config;
pub mod creds;
pub mod engine;
pub mod fsutil;
pub mod notify;
pub mod redeem;
pub mod rewards;
pub mod storage;
mod sync_ext;
pub mod types;
pub mod wallet_detect;
pub mod web;

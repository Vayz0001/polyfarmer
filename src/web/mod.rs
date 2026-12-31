//! Web dashboard: axum server serving an embedded HTML UI on localhost.
//!
//! Single-binary: templates (Askama, compiled in) + static assets (rust-embed)
//! are baked into the executable. Auth is session-based (tower-sessions) with
//! argon2 passwords; secrets live encrypted in [`crate::creds`].

mod activity;
mod assets;
mod auth;
pub mod book_hub;
pub mod capital;
mod closeout;
mod dashboard;
mod defaults;
pub mod events;
mod input;
pub mod limiter;
mod markets;
mod notify;
mod positions;
mod rewards;
mod rewards_calendar;
mod rewards_chart;
mod router;
pub mod security;
pub mod session_store;
mod setup;
mod setup_paste;
mod share_card;
mod shell;
mod state;
mod today_rows;
pub mod today_sampler;
pub mod today_samples;
pub mod watchlist;
mod watchlist_star;
mod watchlist_view;
mod whales;

pub use markets::prewarm_browse;
pub use notify::spawn_daily_summary;
pub use router::router;
pub use state::{Caches, EngineHandle, WebState};

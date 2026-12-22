//! The Watchlist tab of Find Markets: `GET /markets/browse/watchlist`, the
//! rows of the starred markets (`WebState::watchlist`).

use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};

/// GET /markets/browse/watchlist. Stub: unit U-TAB fills it in.
pub async fn results() -> Response {
    (StatusCode::NOT_IMPLEMENTED, "The Watchlist tab is not built yet.").into_response()
}

//! Starring a market on Find Markets: `POST /markets/watch` puts it on the
//! watchlist (`WebState::watchlist`) and `POST /markets/unwatch` takes it off.

use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Form;
use serde::Deserialize;
use tower_sessions::Session;

use super::auth::verify_csrf;

/// The star's form.
#[derive(Deserialize)]
pub struct WatchForm {
    /// Missing reads as empty, so it is refused like a wrong one.
    #[serde(default)]
    csrf: String,
}

/// POST /markets/watch. Stub: unit U-STAR fills it in.
pub async fn watch(session: Session, Form(form): Form<WatchForm>) -> Response {
    not_built(&session, &form).await
}

/// POST /markets/unwatch. Stub: unit U-STAR fills it in.
pub async fn unwatch(session: Session, Form(form): Form<WatchForm>) -> Response {
    not_built(&session, &form).await
}

/// Stub answer, replaced by unit U-STAR: 501 once the session's token checks out.
async fn not_built(session: &Session, form: &WatchForm) -> Response {
    if !verify_csrf(session, &form.csrf).await {
        return (StatusCode::FORBIDDEN, "Invalid session. Reload the page.").into_response();
    }
    (StatusCode::NOT_IMPLEMENTED, "The watchlist star is not built yet.").into_response()
}

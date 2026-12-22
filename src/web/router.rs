//! axum router: public routes (login, assets), protected routes (dashboard,
//! setup) behind the auth guard, with a session layer over everything.

use axum::{
    response::Redirect,
    routing::{get, post},
    Router,
};
use tower_sessions::cookie::SameSite;
use tower_sessions::{Expiry, SessionManagerLayer};

use super::auth::ANONYMOUS_TIMEOUT;
use super::security::harden;
use super::session_store::SWEEP_INTERVAL;
use super::state::WebState;
use super::{
    activity, assets, auth, closeout, dashboard, defaults, events, markets, notify, positions, rewards, setup,
    share_card, shell, watchlist_star, watchlist_view,
};

/// A GET of an address whose page is a form's POST result (a reload, Back or
/// a bookmark) goes back to the page with that form, not to a bare 405.
fn back_to(page: &'static str) -> impl Fn() -> std::future::Ready<Redirect> + Clone {
    move || std::future::ready(Redirect::to(page))
}

/// Build the dashboard router with shared [`WebState`].
pub fn router(state: WebState) -> Router {
    // Sessions live in a bounded, self-cleaning in-memory store (re-login on
    // restart is fine for a single-user app). `Secure` is opt-in
    // (DASHBOARD_SECURE_COOKIES): off for plain http://localhost, on over HTTPS
    // (Tailscale Serve, a proxy) — where the cookie also gets the `__Host-`
    // prefix, which browsers only accept if it is Secure, Path=/ and Domain-less.
    state.sessions.spawn_sweeper(SWEEP_INTERVAL);
    let cookie_name = if state.secure_cookies { "__Host-polyfarmer" } else { "polyfarmer_session" };
    let session_layer = SessionManagerLayer::new(state.sessions.clone())
        .with_name(cookie_name)
        .with_path("/")
        .with_http_only(true)
        .with_same_site(SameSite::Lax)
        .with_secure(state.secure_cookies)
        // Visitors who haven't logged in only hold a CSRF token: short-lived.
        // Logging in switches the session to the longer idle timeout (see auth).
        .with_expiry(Expiry::OnInactivity(time::Duration::seconds(ANONYMOUS_TIMEOUT.as_secs() as i64)))
        // Re-save on every request so the idle timeout is *sliding* (measured
        // from the last request, not from the last change to the session).
        .with_always_save(true);

    let protected: Router<WebState> = Router::new()
        .route("/", get(dashboard::overview))
        .route("/overview/kpis", get(dashboard::overview_kpis))
        .route("/overview/rewards", get(dashboard::overview_rewards))
        .route("/overview/book", get(dashboard::overview_book))
        .route("/overview/fills", get(dashboard::overview_fills))
        .route("/status/strip", get(shell::status_strip_chosen))
        .route("/events", get(events::stream))
        .route("/markets", get(dashboard::markets))
        .route("/markets/table", get(dashboard::markets_table))
        .route("/markets/browse", get(markets::browse_page))
        .route("/markets/browse/results", get(markets::browse_results))
        .route("/markets/browse/watchlist", get(watchlist_view::results))
        .route("/markets/view", get(markets::market_view))
        .route("/markets/view/book", get(markets::view_book))
        .route("/markets/view/book/stream", get(markets::view_book_stream))
        .route("/markets/view/chart", get(markets::view_chart))
        .route("/markets/view/holders", get(markets::view_holders))
        .route("/markets/view/trades", get(markets::view_trades))
        .route("/markets/view/position", get(markets::view_position))
        .route("/markets/view/preview", post(markets::view_preview))
        .route("/markets/start", post(markets::start_farming))
        .route("/markets/resolve", get(markets::resolve_url).post(markets::resolve_post))
        .route("/markets/paste", get(back_to("/markets/browse")).post(markets::paste_setup))
        .route("/markets/bulk", post(markets::bulk_markets))
        .route("/markets/watch", post(watchlist_star::watch))
        .route("/markets/unwatch", post(watchlist_star::unwatch))
        .route("/markets/{id}/edit", get(markets::edit_form).post(markets::edit_submit))
        .route("/markets/{id}/remove", post(markets::remove_market))
        .route("/markets/{id}/pause", post(markets::pause_market))
        .route("/markets/{id}/resume", post(markets::resume_market))
        .route("/markets/{id}/renew", post(markets::renew_market))
        .route("/markets/group/{cid}/pause", post(markets::pause_group))
        .route("/markets/group/{cid}/resume", post(markets::resume_group))
        .route("/markets/group/{cid}/alerts", get(notify::market_alerts).post(notify::save_market_alerts))
        .route("/positions", get(positions::page))
        .route("/positions/table", get(positions::table))
        .route("/positions/closeout/preview", post(closeout::preview))
        .route("/positions/closeout/run", post(closeout::run))
        .route("/positions/closeout/status", get(closeout::status))
        .route("/activity", get(activity::page))
        .route("/activity/recent", get(activity::recent))
        .route("/activity/older", get(activity::older))
        .route("/alerts/seen", post(activity::mark_seen))
        .route("/rewards", get(rewards::page))
        .route("/rewards/kpis", get(rewards::kpis))
        .route("/rewards/table", get(rewards::table))
        .route("/rewards/history", get(rewards::history))
        .route("/rewards/calendar", get(rewards::calendar))
        .route("/rewards/share/{file}", get(share_card::card))
        .route("/setup", get(setup::page))
        .route("/setup/password", get(back_to("/setup")).post(setup::set_password))
        .route("/setup/wallet", post(setup::set_wallet))
        .route("/setup/wallet/detect", post(setup::detect_wallet))
        .route("/setup/engine-status", get(setup::engine_status))
        .route("/setup/defaults", post(defaults::save_settings))
        .route("/setup/defaults/reset", post(defaults::reset_settings))
        .route("/setup/defaults/from-order", post(defaults::save_from_order))
        .route("/setup/notify", post(notify::save_toggles))
        .route("/setup/notify/webhook", post(notify::save_webhook))
        .route("/setup/notify/webhook/remove", post(notify::remove_webhook))
        .route("/setup/notify/test", post(notify::send_test))
        .route("/launching", get(setup::launching))
        .route("/logout", post(auth::logout))
        .route_layer(axum::middleware::from_fn_with_state(state.clone(), auth::require_auth));

    let public: Router<WebState> = Router::new()
        .route("/welcome", get(auth::welcome_form).post(auth::welcome_submit))
        .route("/login", get(auth::login_form).post(auth::login_submit))
        .route("/assets/{*path}", get(assets::serve));

    let https = state.secure_cookies;
    let slide = axum::middleware::from_fn_with_state(state.clone(), auth::slide_signed_in_session);
    // `slide` is added first, so it runs inside the session layer: after the session is loaded, before it is saved.
    let app = Router::new().merge(protected).merge(public).layer(slide).layer(session_layer).with_state(state);
    // Security headers + CSP, cross-site write filter, body cap, panic containment.
    harden(app, https)
}

#[cfg(test)]
mod watchlist_route_tests {
    use std::sync::Arc;

    use axum::body::Body;
    use axum::http::{header, Method, Request, StatusCode};
    use tower::ServiceExt;
    use tower_sessions::Session;

    use super::router;
    use crate::creds::CredentialStore;
    use crate::engine::ws_manager::AppState;
    use crate::web::auth::{begin_session, csrf_token};
    use crate::web::state::WebState;

    /// A data directory removed when the test ends.
    struct TempDir(std::path::PathBuf);
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// A dashboard over a fresh data directory, the engine not running,
    /// before its first-run password is set.
    fn dashboard() -> (WebState, TempDir) {
        let dir = TempDir(std::env::temp_dir().join(format!("pf-watchlist-routes-{}", uuid::Uuid::new_v4())));
        let store = CredentialStore::open(dir.0.join("data")).unwrap();
        let engine = Arc::new(tokio::sync::RwLock::new(AppState::new(dir.0.join("data").join("markets.json"))));
        (WebState::new(Arc::new(store), engine), dir)
    }

    /// Each watchlist route beside a neighbouring route of the same method.
    fn routes() -> [(Method, &'static str, &'static str); 3] {
        [
            (Method::GET, "/markets/browse/watchlist", "/markets/browse/results"),
            (Method::POST, "/markets/watch", "/markets/bulk"),
            (Method::POST, "/markets/unwatch", "/markets/bulk"),
        ]
    }

    fn request(method: &Method, path: &str, htmx: bool, cookie: Option<&str>, body: &str) -> Request<Body> {
        let mut request = Request::builder()
            .method(method)
            .uri(path)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
        if htmx {
            request = request.header("HX-Request", "true");
        }
        if let Some(cookie) = cookie {
            request = request.header(header::COOKIE, cookie);
        }
        request.body(Body::from(body.to_string())).unwrap()
    }

    /// What a refusal by the login guard looks like: the status and where
    /// the browser is sent.
    async fn answer(state: &WebState, request: Request<Body>) -> (StatusCode, Option<String>, Option<String>) {
        let response = router(state.clone()).oneshot(request).await.unwrap();
        let header = |name: &str| response.headers().get(name).map(|v| v.to_str().unwrap().to_string());
        (response.status(), header("location"), header("hx-redirect"))
    }

    /// Without a login the three routes answer as their neighbours do: sent
    /// to the first-run page before a password exists and to the login page
    /// after, by a redirect or, for htmx, by `HX-Redirect`.
    #[tokio::test]
    async fn the_watchlist_routes_are_behind_the_login_guard() {
        let (state, _dir) = dashboard();
        for page in ["/welcome", "/login"] {
            if page == "/login" {
                state.store.set_password("test-password-123").unwrap();
            }
            for (method, path, neighbour) in routes() {
                let plain = answer(&state, request(&method, path, false, None, "")).await;
                assert_eq!(plain, (StatusCode::SEE_OTHER, Some(page.to_string()), None), "{method} {path}");
                assert_eq!(plain, answer(&state, request(&method, neighbour, false, None, "")).await, "{path}");
                let htmx = answer(&state, request(&method, path, true, None, "")).await;
                assert_eq!(htmx, (StatusCode::NO_CONTENT, None, Some(page.to_string())), "{method} {path}");
                assert_eq!(htmx, answer(&state, request(&method, neighbour, true, None, "")).await, "{path}");
            }
        }
    }

    /// Signed in, each route is there for its method and answers for
    /// itself: not a missing page, and no trip to the login page.
    #[tokio::test]
    async fn the_watchlist_routes_answer_a_signed_in_owner() {
        let (state, _dir) = dashboard();
        state.store.set_password("test-password-123").unwrap();
        let session = Session::new(None, Arc::new(state.sessions.clone()), None);
        begin_session(&session, &state).await;
        let csrf = csrf_token(&session).await;
        session.save().await.unwrap();
        let cookie = format!("polyfarmer_session={}", session.id().unwrap());
        for (method, path, _) in routes() {
            let body = format!("csrf={csrf}&condition_id=0x{}", "ab".repeat(32));
            let (status, location, hx_redirect) =
                answer(&state, request(&method, path, true, Some(&cookie), &body)).await;
            assert!(status != StatusCode::NOT_FOUND && status != StatusCode::METHOD_NOT_ALLOWED, "{path}: {status}");
            assert_eq!((location, hx_redirect), (None, None), "{method} {path}: {status}");
        }
    }
}

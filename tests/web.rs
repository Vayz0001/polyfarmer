//! Integration tests for the dashboard router — exercised via `oneshot`
//! (auth flow, Askama rendering, rust-embed assets) with no network bind.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use axum::Router;
use polyfarmer::creds::CredentialStore;
use polyfarmer::web::{router, WebState};
use tower::ServiceExt; // for `oneshot`

fn unique_dir() -> std::path::PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    // Atomic counter guarantees uniqueness even across parallel tests.
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    std::env::temp_dir().join(format!("pf-web-test-{pid}-{n}"))
}

fn empty_engine() -> Arc<tokio::sync::RwLock<polyfarmer::engine::ws_manager::AppState>> {
    Arc::new(tokio::sync::RwLock::new(polyfarmer::engine::ws_manager::AppState::new("markets.json".into())))
}

/// Router backed by an *initialized* store (password set); returns it + password.
fn test_app() -> (Router, String) {
    let store = CredentialStore::open(unique_dir()).unwrap();
    let pw = "test-password-123".to_string();
    store.set_password(&pw).unwrap();
    (router(WebState::new(Arc::new(store), empty_engine())), pw)
}

async fn body_string(res: axum::response::Response) -> String {
    let bytes = axum::body::to_bytes(res.into_body(), 1 << 20).await.unwrap();
    String::from_utf8(bytes.to_vec()).unwrap()
}

fn session_cookie(res: &axum::response::Response) -> Option<String> {
    res.headers().get(header::SET_COOKIE)?.to_str().ok()?.split(';').next().map(|s| s.to_string())
}

fn extract_csrf(html: &str) -> String {
    let marker = "name=\"csrf\" value=\"";
    let start = html.find(marker).expect("csrf field") + marker.len();
    let end = html[start..].find('"').unwrap() + start;
    html[start..end].to_string()
}

#[tokio::test]
async fn unauthenticated_dashboard_redirects_to_login() {
    let (app, _) = test_app();
    let res = app.oneshot(Request::builder().uri("/").body(Body::empty()).unwrap()).await.unwrap();
    assert!(res.status().is_redirection(), "got {}", res.status());
    assert_eq!(res.headers().get(header::LOCATION).unwrap(), "/login");
}

#[tokio::test]
async fn reward_fragments_need_a_login() {
    let (app, _) = test_app();
    for path in ["/rewards", "/rewards/kpis", "/rewards/table", "/rewards/history", "/overview/rewards"] {
        let res = app.clone().oneshot(Request::builder().uri(path).body(Body::empty()).unwrap()).await.unwrap();
        assert!(res.status().is_redirection(), "{path}: got {}", res.status());
        assert_eq!(res.headers().get(header::LOCATION).unwrap(), "/login", "{path}");
    }
}

#[tokio::test]
async fn reward_fragments_without_a_wallet_say_so_and_skip_the_network() {
    let (app, pw) = test_app_with_market();
    let cookie = login(&app, &pw).await;
    let (status, kpis, _) = get_authed(&app, &cookie, "/rewards/kpis").await;
    assert_eq!(status, StatusCode::OK);
    for card in ["Today so far", "Yesterday", "Last 7 days", "All time", "Rewards rank"] {
        assert!(kpis.contains(card), "missing {card}");
    }
    assert!(kpis.contains("engine not running") && kpis.contains("configure your wallet"));
    assert!(kpis.contains("rel=\"noopener noreferrer\""), "external link must not leak the opener");
    let (_, history, _) = get_authed(&app, &cookie, "/rewards/history").await;
    assert!(history.contains("Configure your wallet"));
    let (_, table, _) = get_authed(&app, &cookie, "/rewards/table").await;
    assert!(table.contains("Engine not running"));
}

#[tokio::test]
async fn rewards_skeleton_counts_distinct_markets_with_a_floor_and_cap() {
    let (app, pw, engine, _) = app_with_leg(polyfarmer::types::OrderStatus::Idle);
    let cookie = login(&app, &pw).await;
    let leg = engine.read().await.configs[0].clone();
    for (markets, expected) in [(0, 1), (1, 1), (5, 5), (15, 12)] {
        let mut state = engine.write().await;
        state.configs.clear();
        for market in 0..markets {
            for side in 0..2 {
                let mut config = leg.clone();
                config.id = format!("leg-{market}-{side}");
                let prefix = if side == 0 { "0x" } else { "0X" };
                config.condition_id = format!("{prefix}{market:064x}");
                state.configs.push(config);
            }
        }
        drop(state);

        let (status, page, _) = get_authed(&app, &cookie, "/rewards").await;
        assert_eq!(status, StatusCode::OK);
        let (_, panel) = page.split_once("id=\"rewards-today\"").expect("today's rewards panel");
        let (today, _) = panel.split_once("</section>").expect("end of today's rewards panel");
        let rows = today.split_once("<tbody>").and_then(|(_, rest)| rest.split_once("</tbody>"));
        let actual = rows.map_or(0, |(body, _)| body.matches("<tr>").count());
        assert_eq!(actual, expected, "{markets} farmed markets");
    }
}

#[tokio::test]
async fn positions_reload_defaults_to_open_without_restoring_a_tab() {
    let (app, pw, _, _, state) = app_state_with_leg(polyfarmer::types::OrderStatus::Idle);
    state.set_wallet_address(Some("0x00000000000000000000000000000000000000de".into()));
    let cookie = login(&app, &pw).await;
    let (status, page, _) = get_authed(&app, &cookie, "/positions").await;
    assert_eq!(status, StatusCode::OK);
    let input = page.split('<').find(|tag| tag.starts_with("input ") && tag.contains("id=\"pos-tab\"")).unwrap();
    assert!(input.contains("value=\"open\"") && input.contains("autocomplete=\"off\""), "{input}");
}

/// The opening tag of the element with `id` in `page`.
fn tag_with_id<'a>(page: &'a str, id: &str) -> &'a str {
    let marker = format!("id=\"{id}\"");
    page.split('<')
        .find(|tag| tag.split('>').next().is_some_and(|t| t.contains(&marker)))
        .unwrap_or_else(|| panic!("{id}"))
}

/// The Positions page carries the close-out bar (hidden until a row is picked, posting only the CSRF token and the
/// picked ids), the status poller, a panel that can take focus, and the close-out dialog shell.
#[tokio::test]
async fn positions_page_has_the_close_out_bar_poller_and_dialog() {
    let (app, pw, _, _, state) = app_state_with_leg(polyfarmer::types::OrderStatus::Idle);
    state.set_wallet_address(Some("0x00000000000000000000000000000000000000de".into()));
    let cookie = login(&app, &pw).await;
    let (status, page, _) = get_authed(&app, &cookie, "/positions").await;
    assert_eq!(status, StatusCode::OK);

    let form = tag_with_id(&page, "positions-bulk");
    assert!(
        form.starts_with("form ") && form.contains(r#"class="panel bulk-bar""#) && form.contains(" hidden"),
        "{form}"
    );
    let bar = page.split(r#"id="positions-bulk""#).nth(1).and_then(|b| b.split("</form>").next()).unwrap();
    let csrf = extract_csrf(&page);
    assert!(bar.contains(&format!(r#"<input type="hidden" name="csrf" value="{csrf}">"#)), "{bar}");
    assert_eq!(bar.matches("<input").count(), 1, "the bar's only field is the CSRF token: {bar}");
    let fieldset = tag_with_id(bar, "positions-bulk-controls");
    assert!(fieldset.starts_with("fieldset ") && fieldset.contains(r#"class="bulk-controls""#), "{fieldset}");
    assert!(bar.contains(r#"<span class="bulk-count" role="status"></span>"#), "{bar}");
    let go = tag_with_id(bar, "positions-closeout");
    assert!(go.contains(r#"class="btn primary""#) && go.contains(r#"type="button""#), "{go}");
    assert!(go.contains(r#"hx-post="/positions/closeout/preview""#), "{go}");
    assert!(go.contains(r##"hx-target="#pf-closeout-body""##), "{go}");
    assert!(bar.contains(r#"id="positions-closeout""#) && bar.contains(">Close out</button>"), "{bar}");
    let clear = tag_with_id(bar, "positions-bulk-clear");
    assert!(clear.contains(r#"class="btn ghost""#) && bar.contains(">Clear</button>"), "{clear}");
    assert!(bar.contains(r#"<span class="bulk-note">Gasless · Polymarket pays the fee</span>"#), "{bar}");

    let poller = tag_with_id(&page, "closeout-status");
    assert!(
        poller.contains(r#"hx-get="/positions/closeout/status""#) && poller.contains(r#"hx-trigger="load, every 15s""#)
    );
    let panel = tag_with_id(&page, "positions-panel");
    assert!(panel.starts_with("section ") && panel.contains(r#"tabindex="-1""#), "{panel}");
    let at = |id: &str| page.find(&format!("id=\"{id}\"")).unwrap();
    assert!(at("positions-bulk") < at("closeout-status") && at("closeout-status") < at("positions-panel"));
    let body = tag_with_id(&page, "pos-body");
    assert!(body.contains("pf:positions-refresh from:body"), "a run and its result refresh the table: {body}");

    let dialog = tag_with_id(&page, "pf-closeout");
    assert!(dialog.starts_with("div ") && dialog.contains(r#"class="modal""#) && dialog.contains(" hidden"));
    let card = page.split(r#"id="pf-closeout""#).nth(1).and_then(|d| d.split('<').nth(1)).unwrap();
    assert!(card.starts_with(r#"div class="modal-card wide" role="alertdialog" aria-modal="true""#), "{card}");
    assert!(card.contains(r#"aria-labelledby="pf-closeout-title" aria-describedby="pf-closeout-note""#), "{card}");
    assert!(tag_with_id(&page, "pf-closeout-body").starts_with("div "));
    let loading = tag_with_id(&page, "pf-closeout-loading");
    assert!(loading.starts_with("template"), "{loading}");

    // No wallet: no rows to pick, so neither the bar nor the dialog.
    state.set_wallet_address(None);
    let (_, page, _) = get_authed(&app, &cookie, "/positions").await;
    assert!(!page.contains("positions-bulk") && !page.contains("pf-closeout"), "{page}");
}

#[tokio::test]
async fn login_page_renders_with_csrf() {
    let (app, _) = test_app();
    let res = app.oneshot(Request::builder().uri("/login").body(Body::empty()).unwrap()).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let body = body_string(res).await;
    assert!(body.contains("Polyfarmer"));
    assert!(body.contains("name=\"csrf\""));
    assert!(body.contains("rel=\"icon\" href=\"/assets/favicon.svg\""), "the page links its favicon");
}

#[tokio::test]
async fn embedded_assets_are_served() {
    let (app, _) = test_app();
    for path in ["/assets/app.css", "/assets/htmx.min.js", "/assets/favicon.svg", "/assets/apple-touch-icon.png"] {
        let res = app.clone().oneshot(Request::builder().uri(path).body(Body::empty()).unwrap()).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK, "{path}");
    }
    let res = app.oneshot(Request::builder().uri("/assets/nope.txt").body(Body::empty()).unwrap()).await.unwrap();
    assert_eq!(res.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn full_login_grants_access() {
    let (app, pw) = test_app();

    // 1) GET /login → cookie + csrf
    let res = app.clone().oneshot(Request::builder().uri("/login").body(Body::empty()).unwrap()).await.unwrap();
    let cookie = session_cookie(&res).expect("session cookie");
    let csrf = extract_csrf(&body_string(res).await);

    // 2) POST /login with correct password → redirect (to /setup: no wallet yet)
    let form = format!("csrf={csrf}&password={pw}");
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/login")
                .header(header::COOKIE, &cookie)
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(form))
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(res.status().is_redirection(), "login should redirect, got {}", res.status());
    // Login rotates the session id (fixation prevention) — follow the new cookie.
    let cookie = session_cookie(&res).unwrap_or(cookie);

    // 3) GET /setup with the authed cookie → 200
    let res = app
        .oneshot(Request::builder().uri("/setup").header(header::COOKIE, &cookie).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert!(body_string(res).await.contains("Private key"));
}

/// Uninitialised install; returns the router and the pending setup code.
fn test_app_uninit_with_code() -> (Router, String) {
    let store = CredentialStore::open(unique_dir()).unwrap();
    let code = store.setup_code().expect("a fresh install has a setup code");
    (router(WebState::new(Arc::new(store), empty_engine())), code)
}

/// GET /welcome → (session cookie, csrf token, body).
async fn welcome_page(app: &Router, uri: &str) -> (String, String, String) {
    let res = app.clone().oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap()).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let cookie = session_cookie(&res).expect("cookie");
    let body = body_string(res).await;
    let csrf = extract_csrf(&body);
    (cookie, csrf, body)
}

/// POST /welcome with the given code + password.
async fn post_welcome(app: &Router, cookie: &str, csrf: &str, code: &str, pw: &str) -> axum::response::Response {
    let form = format!("csrf={csrf}&code={code}&password={pw}&confirm={pw}");
    app.clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/welcome")
                .header(header::COOKIE, cookie)
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(form))
                .unwrap(),
        )
        .await
        .unwrap()
}

#[tokio::test]
async fn first_run_welcome_creates_account_with_setup_code() {
    let (app, code) = test_app_uninit_with_code();

    // First run: any protected route → /welcome
    let res = app.clone().oneshot(Request::builder().uri("/").body(Body::empty()).unwrap()).await.unwrap();
    assert!(res.status().is_redirection());
    assert_eq!(res.headers().get(header::LOCATION).unwrap(), "/welcome");

    // The page asks for the code…
    let (cookie, csrf, body) = welcome_page(&app, "/welcome").await;
    assert!(body.contains("Setup code") && body.contains("name=\"code\""));

    // …and the correct code creates the account → redirect to /setup.
    let res = post_welcome(&app, &cookie, &csrf, &code, "supersecret-pass-1").await;
    assert!(res.status().is_redirection(), "got {}", res.status());
    assert_eq!(res.headers().get(header::LOCATION).unwrap(), "/setup");
}

#[tokio::test]
async fn setup_is_refused_without_the_right_code_even_from_loopback() {
    use axum::extract::ConnectInfo;
    use std::net::SocketAddr;
    let (app, code) = test_app_uninit_with_code();

    // A reverse proxy / Tailscale Serve makes every visitor look like 127.0.0.1
    // — so the address proves nothing; only the code does.
    for peer in ["127.0.0.1:5555", "203.0.113.5:5555"] {
        let mut req = Request::builder().uri("/welcome").body(Body::empty()).unwrap();
        req.extensions_mut().insert(ConnectInfo(peer.parse::<SocketAddr>().unwrap()));
        let res = app.clone().oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK, "{peer} can see the form");
    }

    let (cookie, csrf, _) = welcome_page(&app, "/welcome").await;
    for bad in ["", "aaaa-aaaa", "not-the-code"] {
        let res = post_welcome(&app, &cookie, &csrf, bad, "supersecret-pass-1").await;
        assert_eq!(res.status(), StatusCode::OK, "code {bad:?} must not redirect");
        assert!(body_string(res).await.contains("Setup code is incorrect"), "code {bad:?}");
    }
    // …and no account was created: the right code still works afterwards.
    let res = post_welcome(&app, &cookie, &csrf, &code, "supersecret-pass-1").await;
    assert!(res.status().is_redirection());
}

#[tokio::test]
async fn setup_code_link_prefills_and_is_single_use() {
    let (app, code) = test_app_uninit_with_code();
    let (cookie, csrf, body) = welcome_page(&app, &format!("/welcome?code={code}")).await;
    assert!(body.contains(&format!("value=\"{code}\"")), "code from the link is prefilled");

    let res = post_welcome(&app, &cookie, &csrf, &code, "supersecret-pass-1").await;
    assert!(res.status().is_redirection());

    // Setup is over: /welcome bounces to /login and the code can't be reused.
    let res = app.clone().oneshot(Request::builder().uri("/welcome").body(Body::empty()).unwrap()).await.unwrap();
    assert!(res.status().is_redirection());
    assert_eq!(res.headers().get(header::LOCATION).unwrap(), "/login");
    let res = post_welcome(&app, &cookie, &csrf, &code, "another-long-pass").await;
    assert!(res.status().is_redirection());
    assert_eq!(res.headers().get(header::LOCATION).unwrap(), "/login");
}

#[tokio::test]
async fn wrong_setup_codes_lock_out_guessing() {
    let (app, code) = test_app_uninit_with_code();
    let (cookie, csrf, _) = welcome_page(&app, "/welcome").await;
    // Test requests carry no peer address, which counts as "proxied" (loopback / a
    // reverse proxy): 15 wrong guesses → locked; even the right code is then refused.
    for _ in 0..15 {
        let res = post_welcome(&app, &cookie, &csrf, "zzzz-zzzz", "supersecret-pass-1").await;
        assert!(body_string(res).await.contains("Setup code is incorrect"));
    }
    let res = post_welcome(&app, &cookie, &csrf, &code, "supersecret-pass-1").await;
    assert_eq!(res.status(), StatusCode::OK);
    assert!(body_string(res).await.contains("Too many attempts"));
}

#[tokio::test]
async fn wrong_password_is_rejected() {
    let (app, _) = test_app();
    let res = app.clone().oneshot(Request::builder().uri("/login").body(Body::empty()).unwrap()).await.unwrap();
    let cookie = session_cookie(&res).expect("cookie");
    let csrf = extract_csrf(&body_string(res).await);

    let form = format!("csrf={csrf}&password=definitely-wrong");
    let res = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/login")
                .header(header::COOKIE, &cookie)
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(form))
                .unwrap(),
        )
        .await
        .unwrap();
    // Re-renders the login page (200) with an error rather than redirecting.
    assert_eq!(res.status(), StatusCode::OK);
    assert!(body_string(res).await.contains("Incorrect password"));
}

/// Log in against `app` and return the authenticated session cookie.
async fn login(app: &Router, pw: &str) -> String {
    let res = app.clone().oneshot(Request::builder().uri("/login").body(Body::empty()).unwrap()).await.unwrap();
    let cookie = session_cookie(&res).expect("session cookie");
    let csrf = extract_csrf(&body_string(res).await);
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/login")
                .header(header::COOKIE, &cookie)
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(format!("csrf={csrf}&password={pw}")))
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(res.status().is_redirection());
    session_cookie(&res).unwrap_or(cookie)
}

/// An initialized app whose engine state holds one (paused) market leg.
fn test_app_with_market() -> (Router, String) {
    use polyfarmer::types::{MarketConfig, OrderStatus};
    use rust_decimal_macros::dec;
    let store = CredentialStore::open(unique_dir()).unwrap();
    let pw = "test-password-123".to_string();
    store.set_password(&pw).unwrap();
    let engine = empty_engine();
    {
        let mut s = engine.try_write().unwrap();
        s.configs.push(MarketConfig {
            id: "mar_test_leg".into(),
            url: "https://polymarket.com/event/test-event/test-market".into(),
            label: "Will the test pass?".into(),
            condition_id: "0xabc".into(),
            token_id: "123".into(),
            token_label: "Yes".into(),
            tick_size: dec!(0.01),
            distance: dec!(0.02),
            min_depth_between: dec!(500),
            order_size: dec!(100),
            expires_at: chrono::Utc::now() + chrono::Duration::days(7),
            paused: true,
            benchmark_bid: None,
            max_volatility: None,
            expiry_told: None,
        });
        s.order_status.insert("mar_test_leg".into(), OrderStatus::Idle);
    }
    (router(WebState::new(Arc::new(store), engine)), pw)
}

#[tokio::test]
async fn every_page_and_fragment_renders() {
    let (app, pw) = test_app_with_market();
    let cookie = login(&app, &pw).await;
    // None of these need the network: no engine/wallet → account panels
    // render their "not running / no wallet" states.
    for path in [
        "/",
        "/overview/kpis",
        "/overview/book",
        "/overview/fills",
        "/status/strip",
        "/markets",
        "/markets/table",
        "/markets/browse",
        "/markets/mar_test_leg/edit",
        "/positions",
        "/positions/table?tab=open",
        "/positions/table?tab=trades",
        "/overview/rewards",
        "/rewards",
        "/rewards/kpis",
        "/rewards/table",
        "/rewards/history",
        "/activity",
        "/activity/recent",
        "/setup",
    ] {
        let res = app
            .clone()
            .oneshot(Request::builder().uri(path).header(header::COOKIE, &cookie).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK, "{path}");
        let body = body_string(res).await;
        assert!(!body.contains("template error"), "{path}: {body}");
    }
}

#[tokio::test]
async fn markets_table_shows_min_depth_in_usd_and_real_status() {
    let (app, pw) = test_app_with_market();
    let cookie = login(&app, &pw).await;
    let res = app
        .clone()
        .oneshot(Request::builder().uri("/markets/table").header(header::COOKIE, &cookie).body(Body::empty()).unwrap())
        .await
        .unwrap();
    let body = body_string(res).await;
    assert!(body.contains("Will the test pass?"));
    assert!(body.contains("$500.00"), "min depth shown in USD");
    assert!(body.contains("2¢ below\u{a0}bid"), "peg shown");
    assert!(body.contains(">Paused<"), "paused leg");

    // Engine never started → the status strip must not claim it's running.
    let res = app
        .oneshot(Request::builder().uri("/status/strip").header(header::COOKIE, &cookie).body(Body::empty()).unwrap())
        .await
        .unwrap();
    let body = body_string(res).await;
    assert!(body.contains("No wallet"), "{body}");
    assert!(!body.contains(">Running<"));
}

#[tokio::test]
async fn repeated_wrong_passwords_lock_out_login() {
    let (app, pw) = test_app();
    let res = app.clone().oneshot(Request::builder().uri("/login").body(Body::empty()).unwrap()).await.unwrap();
    let cookie = session_cookie(&res).expect("cookie");
    let csrf = extract_csrf(&body_string(res).await);
    let attempt = |password: String| {
        let app = app.clone();
        let (cookie, csrf) = (cookie.clone(), csrf.clone());
        async move {
            app.oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/login")
                    .header(header::COOKIE, cookie)
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(Body::from(format!("csrf={csrf}&password={password}")))
                    .unwrap(),
            )
            .await
            .unwrap()
        }
    };
    // 15 wrong guesses in a row from a proxied/unknown peer → locked.
    for _ in 0..15 {
        let res = attempt("definitely-wrong".into()).await;
        assert!(body_string(res).await.contains("Incorrect password"));
    }
    // Now even the CORRECT password is refused until the lockout expires.
    let res = attempt(pw).await;
    assert_eq!(res.status(), StatusCode::OK, "no redirect while locked");
    assert!(body_string(res).await.contains("Too many attempts"));
}

/// The `Set-Cookie` header of GET /login on a router built with `secure`.
async fn login_cookie_header(secure: bool) -> String {
    let store = CredentialStore::open(unique_dir()).unwrap();
    store.set_password("test-password-123").unwrap();
    let app = router(WebState::new(Arc::new(store), empty_engine()).with_secure_cookies(secure));
    let res = app.oneshot(Request::builder().uri("/login").body(Body::empty()).unwrap()).await.unwrap();
    res.headers().get(header::SET_COOKIE).expect("session cookie").to_str().unwrap().to_string()
}

#[tokio::test]
async fn session_cookie_is_secure_only_when_enabled() {
    let plain = login_cookie_header(false).await;
    assert!(!plain.contains("Secure"), "plain http must keep working: {plain}");
    assert!(plain.contains("HttpOnly") && plain.contains("SameSite=Lax"));

    let secure = login_cookie_header(true).await;
    assert!(secure.contains("Secure"), "{secure}");
    assert!(secure.contains("HttpOnly") && secure.contains("SameSite=Lax"));
}

// ── Sessions, throttling and password policy ───────────────────────────────────

use polyfarmer::web::session_store::BoundedSessionStore;

fn peer(ip: &str) -> axum::extract::ConnectInfo<std::net::SocketAddr> {
    axum::extract::ConnectInfo(format!("{ip}:5555").parse().unwrap())
}

/// POST /login as `ip` (a direct peer) with `password`, using an already-minted session.
async fn post_login_from(app: &Router, ip: &str, cookie: &str, csrf: &str, password: &str) -> axum::response::Response {
    let mut req = Request::builder()
        .method("POST")
        .uri("/login")
        .header(header::COOKIE, cookie)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(format!("csrf={csrf}&password={password}")))
        .unwrap();
    req.extensions_mut().insert(peer(ip));
    app.clone().oneshot(req).await.unwrap()
}

#[tokio::test]
async fn direct_peers_are_throttled_individually_after_five_failures() {
    let (app, pw) = test_app();
    let (cookie, csrf) = {
        let res = app.clone().oneshot(Request::builder().uri("/login").body(Body::empty()).unwrap()).await.unwrap();
        (session_cookie(&res).unwrap(), extract_csrf(&body_string(res).await))
    };
    // 5 wrong guesses from 203.0.113.7 → that IP is locked…
    for _ in 0..5 {
        let res = post_login_from(&app, "203.0.113.7", &cookie, &csrf, "definitely-wrong").await;
        assert!(body_string(res).await.contains("Incorrect password"));
    }
    let res = post_login_from(&app, "203.0.113.7", &cookie, &csrf, &pw).await;
    assert_eq!(res.status(), StatusCode::OK, "still locked even with the right password");
    assert!(body_string(res).await.contains("Too many attempts"));

    // …but a different visitor is not affected: the owner can still sign in.
    let res = post_login_from(&app, "203.0.113.99", &cookie, &csrf, &pw).await;
    assert!(res.status().is_redirection(), "other IP logs in fine, got {}", res.status());
}

#[tokio::test]
async fn password_change_signs_out_every_other_session_but_not_this_one() {
    let (app, pw) = test_app();
    let a = login(&app, &pw).await; // the owner's laptop
    let b = login(&app, &pw).await; // a second (possibly stolen) session

    let get = |cookie: String, uri: &'static str| {
        let app = app.clone();
        async move {
            app.oneshot(Request::builder().uri(uri).header(header::COOKIE, cookie).body(Body::empty()).unwrap())
                .await
                .unwrap()
        }
    };
    assert_eq!(get(a.clone(), "/markets").await.status(), StatusCode::OK);
    assert_eq!(get(b.clone(), "/markets").await.status(), StatusCode::OK);

    // Session A changes the password.
    let page = get(a.clone(), "/setup").await;
    let a_cookie = session_cookie(&page).unwrap_or(a.clone());
    let csrf = extract_csrf(&body_string(page).await);
    let form = format!("csrf={csrf}&current={pw}&password=a-brand-new-password&confirm=a-brand-new-password");
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/setup/password")
                .header(header::COOKIE, &a_cookie)
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(form))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let a_new = session_cookie(&res).unwrap_or(a_cookie);
    assert!(body_string(res).await.contains("Password changed"));

    // The other session is dead (redirected to login); this one keeps working.
    let res = get(b, "/markets").await;
    assert!(res.status().is_redirection(), "stolen/other session must be signed out, got {}", res.status());
    assert_eq!(res.headers().get(header::LOCATION).unwrap(), "/login");
    assert_eq!(
        get(a_new, "/markets").await.status(),
        StatusCode::OK,
        "the session that changed the password stays signed in"
    );
}

#[tokio::test]
async fn new_passwords_must_meet_the_length_policy() {
    let (app, pw) = test_app();
    let cookie = login(&app, &pw).await;
    let page = app
        .clone()
        .oneshot(Request::builder().uri("/setup").header(header::COOKIE, &cookie).body(Body::empty()).unwrap())
        .await
        .unwrap();
    let cookie = session_cookie(&page).unwrap_or(cookie);
    let csrf = extract_csrf(&body_string(page).await);
    for (new, expect) in
        [("short", "at least 12"), ("elevenchars", "at least 12"), (&"x".repeat(129)[..], "at most 128")]
    {
        let form = format!("csrf={csrf}&current={pw}&password={new}&confirm={new}");
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/setup/password")
                    .header(header::COOKIE, &cookie)
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(Body::from(form))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert!(body_string(res).await.contains(expect), "{new:?}");
    }
}

#[tokio::test]
async fn anonymous_visitors_cannot_grow_the_session_store_without_bound() {
    let store = CredentialStore::open(unique_dir()).unwrap();
    store.set_password("test-password-123").unwrap();
    let mut state = WebState::new(Arc::new(store), empty_engine());
    state.sessions = BoundedSessionStore::new(40);
    let sessions = state.sessions.clone();
    let app = router(state);
    // 300 cookie-less hits on /login — each mints a CSRF token, i.e. a session record.
    for _ in 0..300 {
        let res = app.clone().oneshot(Request::builder().uri("/login").body(Body::empty()).unwrap()).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
    }
    assert!(sessions.len() <= 40, "store grew to {}", sessions.len());
    assert!(!sessions.is_empty());
}

#[tokio::test]
async fn cookie_lifetimes_anonymous_short_logged_in_long() {
    let (app, pw) = test_app();
    let res = app.clone().oneshot(Request::builder().uri("/login").body(Body::empty()).unwrap()).await.unwrap();
    let anon = res.headers().get(header::SET_COOKIE).unwrap().to_str().unwrap().to_string();
    assert!(anon.contains("Max-Age=1800"), "anonymous = 30 min: {anon}");

    let cookie = session_cookie(&res).unwrap();
    let csrf = extract_csrf(&body_string(res).await);
    let res = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/login")
                .header(header::COOKIE, &cookie)
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(format!("csrf={csrf}&password={pw}")))
                .unwrap(),
        )
        .await
        .unwrap();
    let authed = res.headers().get(header::SET_COOKIE).unwrap().to_str().unwrap().to_string();
    assert!(authed.contains("Max-Age=86400"), "logged-in idle timeout = 24 h: {authed}");
    assert!(authed.contains("HttpOnly") && authed.contains("SameSite=Lax"));
}

/// Seconds until the stored record behind a `name=id` cookie expires.
async fn stored_expiry_secs(sessions: &BoundedSessionStore, cookie: &str) -> i64 {
    use tower_sessions::session::Id;
    use tower_sessions::SessionStore;
    let id: Id = cookie.split_once('=').expect("name=value").1.parse().expect("session id");
    let record = sessions.load(&id).await.unwrap().expect("stored session");
    (record.expiry_date - time::OffsetDateTime::now_utc()).whole_seconds()
}

#[tokio::test]
async fn server_side_expiry_anonymous_30_min_logged_in_24_h() {
    let store = CredentialStore::open(unique_dir()).unwrap();
    let pw = "test-password-123";
    store.set_password(pw).unwrap();
    let state = WebState::new(Arc::new(store), empty_engine());
    let sessions = state.sessions.clone();
    let app = router(state);

    let res = app.clone().oneshot(Request::builder().uri("/login").body(Body::empty()).unwrap()).await.unwrap();
    let cookie = session_cookie(&res).unwrap();
    let left = stored_expiry_secs(&sessions, &cookie).await;
    assert!((left - 30 * 60).abs() < 30, "anonymous record expires in ~30 min, got {left}s");

    let csrf = extract_csrf(&body_string(res).await);
    let res = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/login")
                .header(header::COOKIE, &cookie)
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(format!("csrf={csrf}&password={pw}")))
                .unwrap(),
        )
        .await
        .unwrap();
    let authed = session_cookie(&res).unwrap();
    assert_ne!(authed, cookie, "sign-in rotates the session id");
    let left = stored_expiry_secs(&sessions, &authed).await;
    assert!((left - 24 * 3600).abs() < 30, "signed-in record expires in ~24 h, got {left}s");
}

/// App plus a handle on its session store, so tests can read stored expiries.
fn test_app_with_sessions() -> (Router, String, BoundedSessionStore) {
    let store = CredentialStore::open(unique_dir()).unwrap();
    let pw = "test-password-123".to_string();
    store.set_password(&pw).unwrap();
    let state = WebState::new(Arc::new(store), empty_engine());
    let sessions = state.sessions.clone();
    (router(state), pw, sessions)
}

/// Send `req`; return (status, Set-Cookie header if any).
async fn send(app: &Router, req: Request<Body>) -> (StatusCode, Option<String>) {
    let res = app.clone().oneshot(req).await.unwrap();
    let set_cookie = res.headers().get(header::SET_COOKIE).map(|v| v.to_str().unwrap().to_string());
    (res.status(), set_cookie)
}

#[tokio::test]
async fn signed_in_requests_keep_the_24_h_idle_limit() {
    let (app, pw, sessions) = test_app_with_sessions();
    let (cookie, csrf) = authed_with_csrf(&app, &pw).await;
    let page = Request::builder().uri("/").header(header::COOKIE, &cookie).body(Body::empty()).unwrap();
    let fragment = Request::builder()
        .uri("/markets/table")
        .header("HX-Request", "true")
        .header(header::COOKIE, &cookie)
        .body(Body::empty())
        .unwrap();
    let post = Request::builder()
        .method("POST")
        .uri("/alerts/seen")
        .header(header::COOKIE, &cookie)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(format!("csrf={csrf}&ts=2026-01-01T00%3A00%3A00Z")))
        .unwrap();
    for (what, req) in [("GET /", page), ("htmx fragment", fragment), ("POST", post)] {
        let (status, set_cookie) = send(&app, req).await;
        assert!(status.is_success() || status.is_redirection(), "{what}: {status}");
        let set_cookie = set_cookie.unwrap_or_default();
        assert!(set_cookie.contains("Max-Age=86400"), "{what}: cookie keeps 24 h: {set_cookie}");
        let left = stored_expiry_secs(&sessions, &cookie).await;
        assert!((left - 24 * 3600).abs() < 30, "{what}: record expires in ~24 h, got {left}s");
    }
}

#[tokio::test]
async fn public_routes_keep_the_24_h_idle_limit_of_a_signed_in_session() {
    let (app, pw, sessions) = test_app_with_sessions();
    let cookie = login(&app, &pw).await;
    for uri in ["/assets/favicon.svg", "/assets/app.css", "/login", "/welcome"] {
        let req = Request::builder().uri(uri).header(header::COOKIE, &cookie).body(Body::empty()).unwrap();
        let (status, set_cookie) = send(&app, req).await;
        assert!(status.is_success() || status.is_redirection(), "{uri}: {status}");
        let set_cookie = set_cookie.unwrap_or_default();
        assert!(set_cookie.contains("Max-Age=86400"), "{uri}: cookie keeps 24 h: {set_cookie}");
        let left = stored_expiry_secs(&sessions, &cookie).await;
        assert!((left - 24 * 3600).abs() < 30, "{uri}: record expires in ~24 h, got {left}s");
    }
}

#[tokio::test]
async fn requests_without_a_cookie_create_no_session() {
    let (app, _, sessions) = test_app_with_sessions();
    for uri in ["/assets/favicon.svg", "/assets/app.css", "/", "/welcome"] {
        let (status, set_cookie) = send(&app, Request::builder().uri(uri).body(Body::empty()).unwrap()).await;
        assert!(status.is_success() || status.is_redirection(), "{uri}: {status}");
        assert_eq!(set_cookie, None, "{uri} sets no session cookie");
    }
    assert!(sessions.is_empty(), "no session stored, got {}", sessions.len());
}

#[tokio::test]
async fn anonymous_sessions_keep_the_30_min_limit() {
    let (app, pw, sessions) = test_app_with_sessions();

    // A visitor who never signed in, on a protected page: refused, still 30 min.
    let res = app.clone().oneshot(Request::builder().uri("/login").body(Body::empty()).unwrap()).await.unwrap();
    let visitor = session_cookie(&res).unwrap();
    let req = Request::builder().uri("/").header(header::COOKIE, &visitor).body(Body::empty()).unwrap();
    let (status, set_cookie) = send(&app, req).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let set_cookie = set_cookie.unwrap_or_default();
    assert!(set_cookie.contains("Max-Age=1800"), "visitor: {set_cookie}");
    let left = stored_expiry_secs(&sessions, &visitor).await;
    assert!((left - 30 * 60).abs() < 30, "visitor record expires in ~30 min, got {left}s");

    // After signing out, the old cookie only gets a fresh 30-minute visitor session.
    let (cookie, csrf) = authed_with_csrf(&app, &pw).await;
    let (status, _) = post_form(&app, &cookie, "/logout", format!("csrf={csrf}")).await;
    assert!(status.is_redirection());
    let req = Request::builder().uri("/login").header(header::COOKIE, &cookie).body(Body::empty()).unwrap();
    let (status, set_cookie) = send(&app, req).await;
    assert_eq!(status, StatusCode::OK);
    let set_cookie = set_cookie.expect("a new visitor session");
    assert!(set_cookie.contains("Max-Age=1800"), "after sign-out: {set_cookie}");
    let new_id = set_cookie.split(';').next().unwrap();
    assert_ne!(new_id, cookie, "the signed-out session is not revived");
    let left = stored_expiry_secs(&sessions, new_id).await;
    assert!((left - 30 * 60).abs() < 30, "after sign-out record expires in ~30 min, got {left}s");
}

#[tokio::test]
async fn secure_deployments_use_the_host_cookie_prefix() {
    let plain = login_cookie_header(false).await;
    assert!(plain.starts_with("polyfarmer_session="), "{plain}");
    let secure = login_cookie_header(true).await;
    assert!(secure.starts_with("__Host-polyfarmer="), "{secure}");
    assert!(secure.contains("Secure") && secure.contains("Path=/") && !secure.contains("Domain="), "{secure}");
}

// ── CSRF hardening and request limits ──────────────────────────────────────────

/// GET `uri` with `cookie`; returns (status, body, new cookie if the session id rotated).
async fn get_authed(app: &Router, cookie: &str, uri: &str) -> (StatusCode, String, Option<String>) {
    let res = app
        .clone()
        .oneshot(Request::builder().uri(uri).header(header::COOKIE, cookie).body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = res.status();
    let new_cookie = session_cookie(&res);
    (status, body_string(res).await, new_cookie)
}

#[tokio::test]
async fn cross_site_writes_are_refused_before_any_handler_runs() {
    let (app, pw) = test_app();
    // A fresh anonymous session (cookie + CSRF token) per attempt — a successful
    // login rotates the session id, so one session can't be reused after it.
    let fresh = || {
        let app = app.clone();
        async move {
            let res = app.oneshot(Request::builder().uri("/login").body(Body::empty()).unwrap()).await.unwrap();
            (session_cookie(&res).unwrap(), extract_csrf(&body_string(res).await))
        }
    };
    let post = |site: Option<&'static str>| {
        let (app, pw, fresh) = (app.clone(), pw.clone(), fresh);
        async move {
            let (cookie, csrf) = fresh().await;
            let mut b = Request::builder()
                .method("POST")
                .uri("/login")
                .header(header::COOKIE, cookie)
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
            if let Some(s) = site {
                b = b.header("sec-fetch-site", s);
            }
            app.oneshot(b.body(Body::from(format!("csrf={csrf}&password={pw}"))).unwrap()).await.unwrap()
        }
    };
    // The browser says another site — or another origin on the same site (e.g. a
    // different local app on another port) — sent this: blocked even with a valid token.
    for site in ["cross-site", "same-site"] {
        let res = post(Some(site)).await;
        assert_eq!(res.status(), StatusCode::FORBIDDEN, "Sec-Fetch-Site: {site}");
    }
    // Our own pages (same-origin), typed/bookmarked requests ("none") and
    // header-less clients (curl, tests) are fine.
    for site in [Some("same-origin"), Some("none"), None] {
        assert!(post(site).await.status().is_redirection(), "Sec-Fetch-Site: {site:?} must be allowed");
    }
}

#[tokio::test]
async fn cross_site_get_requests_are_not_blocked() {
    // Only state-changing methods are filtered; following a link into the app works.
    let (app, _) = test_app();
    let res = app
        .oneshot(Request::builder().uri("/login").header("sec-fetch-site", "cross-site").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
}

#[tokio::test]
async fn logout_requires_the_csrf_token() {
    let (app, pw) = test_app();
    let cookie = login(&app, &pw).await;
    let (status, page, rotated) = get_authed(&app, &cookie, "/markets").await;
    assert_eq!(status, StatusCode::OK);
    let cookie = rotated.unwrap_or(cookie);
    let csrf = extract_csrf(&page);
    assert!(page.contains("action=\"/logout\""), "the sidebar has a logout form with a token");

    let logout = |body: String| {
        let app = app.clone();
        let cookie = cookie.clone();
        async move {
            app.oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/logout")
                    .header(header::COOKIE, cookie)
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap()
        }
    };
    // Without a (valid) token a hostile page can't sign the owner out.
    for body in ["", "csrf=", "csrf=wrong-token"] {
        let res = logout(body.to_string()).await;
        assert!(res.status().is_redirection());
        assert_ne!(res.headers().get(header::LOCATION).unwrap(), "/login", "body {body:?} must not log out");
        assert_eq!(get_authed(&app, &cookie, "/markets").await.0, StatusCode::OK, "still signed in after {body:?}");
    }
    // With the token it signs out.
    let res = logout(format!("csrf={csrf}")).await;
    assert_eq!(res.headers().get(header::LOCATION).unwrap(), "/login");
    assert!(get_authed(&app, &cookie, "/markets").await.0.is_redirection(), "session destroyed");
}

#[tokio::test]
async fn preview_endpoint_checks_the_csrf_token() {
    let (app, pw) = test_app();
    let cookie = login(&app, &pw).await;
    let (_, page, rotated) = get_authed(&app, &cookie, "/markets").await;
    let cookie = rotated.unwrap_or(cookie);
    let csrf = extract_csrf(&page);
    let post = |body: String| {
        let app = app.clone();
        let cookie = cookie.clone();
        async move {
            let res = app
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/markets/view/preview")
                        .header(header::COOKIE, cookie)
                        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                        .body(Body::from(body))
                        .unwrap(),
                )
                .await
                .unwrap();
            body_string(res).await
        }
    };
    // No / wrong token → refused before any network work.
    assert!(post("slug=x&price_cents=18&order_size=100".into()).await.contains("Session expired"));
    assert!(post("csrf=nope&slug=x&price_cents=18&order_size=100".into()).await.contains("Session expired"));
    // A valid token passes the gate (and then fails on the bad price, without network).
    let out = post(format!("csrf={csrf}&slug=x&price_cents=abc&order_size=100")).await;
    assert!(out.contains("Enter a price"), "{out}");
}

/// The market view opens with an empty "Your bid", so the preview's first
/// request has no price: it asks for one instead of showing an error.
#[tokio::test]
async fn preview_with_no_bid_picked_asks_for_one_instead_of_an_error() {
    let (app, pw) = test_app();
    let (cookie, csrf) = authed_with_csrf(&app, &pw).await;
    for price in ["", "%20%20"] {
        let (status, out) = post_form(
            &app,
            &cookie,
            "/markets/view/preview",
            format!("csrf={csrf}&slug=x&side=0&sides=one&price_cents={price}&order_size=100"),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(out.contains("Pick a bid"), "price {price:?}: {out}");
        assert!(!out.contains("alert err") && !out.contains("Enter a price"), "price {price:?}: {out}");
    }
    // A price that is typed but wrong is still an error.
    let (_, out) = post_form(
        &app,
        &cookie,
        "/markets/view/preview",
        format!("csrf={csrf}&slug=x&side=0&sides=one&price_cents=abc&order_size=100"),
    )
    .await;
    assert!(out.contains("alert err") && out.contains("Enter a price"), "{out}");
}

#[tokio::test]
async fn start_with_no_bid_picked_is_refused() {
    let (app, pw) = test_app();
    let (cookie, csrf) = authed_with_csrf(&app, &pw).await;
    let body = format!(
        "csrf={csrf}&slug=whatever&side=0&sides=one&price_cents=&order_size=100&min_depth_usd=0&max_volatility_cents=&expires_in=7d"
    );
    let (status, out) = post_form(&app, &cookie, "/markets/start", body).await;
    assert_eq!(status, StatusCode::OK);
    assert!(out.contains("price between"), "{out}");
}

#[tokio::test]
async fn oversized_request_bodies_are_rejected() {
    let (app, _) = test_app();
    let res = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/login")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(format!("csrf=x&password={}", "A".repeat(200 * 1024))))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::PAYLOAD_TOO_LARGE);
}

// ── Security headers, CSP, panic containment, assets ───────────────────────────

use polyfarmer::web::security::{harden, CSP};

fn header_str(res: &axum::response::Response, name: &str) -> Option<String> {
    res.headers().get(name).map(|v| v.to_str().unwrap().to_string())
}

/// Headers every response must carry, whatever produced it.
fn assert_hardened(res: &axum::response::Response, what: &str) {
    assert_eq!(header_str(res, "content-security-policy").as_deref(), Some(CSP), "{what}: CSP");
    assert_eq!(header_str(res, "x-content-type-options").as_deref(), Some("nosniff"), "{what}");
    assert_eq!(header_str(res, "x-frame-options").as_deref(), Some("DENY"), "{what}");
    assert_eq!(header_str(res, "referrer-policy").as_deref(), Some("no-referrer"), "{what}");
    assert_eq!(header_str(res, "cross-origin-opener-policy").as_deref(), Some("same-origin"), "{what}");
    assert_eq!(header_str(res, "cross-origin-resource-policy").as_deref(), Some("same-origin"), "{what}");
    let pp = header_str(res, "permissions-policy").unwrap();
    assert!(pp.contains("camera=()"), "{what}");
    // Chrome logs a console error for every feature name it doesn't know.
    assert!(!pp.contains("bluetooth"), "{what}: unrecognised Permissions-Policy feature");
}

#[test]
fn csp_forbids_inline_script_eval_and_framing() {
    let directive = |name: &str| {
        CSP.split(';')
            .map(str::trim)
            .find(|d| d.starts_with(name))
            .unwrap_or_else(|| panic!("no {name} in CSP"))
            .to_string()
    };
    let script = directive("script-src");
    assert_eq!(script, "script-src 'self'", "scripts only from our own origin: {script}");
    for bad in ["unsafe-eval", "unsafe-inline", "http:", "*"] {
        assert!(!script.contains(bad), "script-src must not allow {bad}");
    }
    assert_eq!(directive("default-src"), "default-src 'self'");
    assert_eq!(directive("frame-ancestors"), "frame-ancestors 'none'");
    assert_eq!(directive("object-src"), "object-src 'none'");
    assert_eq!(directive("base-uri"), "base-uri 'none'");
    assert_eq!(directive("form-action"), "form-action 'self'");
    assert_eq!(directive("connect-src"), "connect-src 'self'");
}

#[tokio::test]
async fn every_kind_of_response_carries_the_security_headers() {
    let (app, pw) = test_app();
    let cookie = login(&app, &pw).await;
    let req = |uri: &str, cookie: Option<&str>| {
        let mut b = Request::builder().uri(uri);
        if let Some(c) = cookie {
            b = b.header(header::COOKIE, c);
        }
        b.body(Body::empty()).unwrap()
    };
    let res = app.clone().oneshot(req("/login", None)).await.unwrap();
    assert_hardened(&res, "200 page");
    let res = app.clone().oneshot(req("/", None)).await.unwrap();
    assert!(res.status().is_redirection());
    assert_hardened(&res, "303 redirect");
    let res = app.clone().oneshot(req("/assets/nope.txt", None)).await.unwrap();
    assert_eq!(res.status(), StatusCode::NOT_FOUND);
    assert_hardened(&res, "404");
    let res = app.clone().oneshot(req("/markets", Some(&cookie))).await.unwrap();
    assert_hardened(&res, "authenticated page");
    let res = app.clone().oneshot(req("/markets/table", Some(&cookie))).await.unwrap();
    assert_hardened(&res, "htmx fragment");

    // …including errors produced by the layers themselves (403 cross-site, 413 body cap).
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/login")
                .header("sec-fetch-site", "cross-site")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::FORBIDDEN);
    assert_hardened(&res, "403");
    let res = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/login")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from("x".repeat(200 * 1024)))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::PAYLOAD_TOO_LARGE);
    assert_hardened(&res, "413");
}

#[tokio::test]
async fn pages_are_never_cached_but_assets_revalidate_with_an_etag() {
    let (app, pw) = test_app();
    let cookie = login(&app, &pw).await;
    let res = app
        .clone()
        .oneshot(Request::builder().uri("/markets").header(header::COOKIE, &cookie).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(header_str(&res, "cache-control").as_deref(), Some("no-store"), "account pages must not be cached");

    let res = app.clone().oneshot(Request::builder().uri("/assets/app.js").body(Body::empty()).unwrap()).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(header_str(&res, "cache-control").as_deref(), Some("no-cache"));
    assert!(header_str(&res, "content-type").unwrap().contains("javascript"));
    let etag = header_str(&res, "etag").expect("assets carry an ETag");
    assert!(etag.starts_with('"') && etag.len() > 10);

    // A matching validator gets a body-less 304; a stale one gets the file.
    let res = app
        .clone()
        .oneshot(
            Request::builder().uri("/assets/app.js").header(header::IF_NONE_MATCH, &etag).body(Body::empty()).unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::NOT_MODIFIED);
    assert!(body_string(res).await.is_empty());
    let res = app
        .oneshot(
            Request::builder()
                .uri("/assets/app.js")
                .header(header::IF_NONE_MATCH, "\"stale\"")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
}

#[tokio::test]
async fn hsts_is_sent_only_when_served_over_https() {
    for (secure, expect) in [(false, false), (true, true)] {
        let store = CredentialStore::open(unique_dir()).unwrap();
        store.set_password("test-password-123").unwrap();
        let app = router(WebState::new(Arc::new(store), empty_engine()).with_secure_cookies(secure));
        let res = app.oneshot(Request::builder().uri("/login").body(Body::empty()).unwrap()).await.unwrap();
        let hsts = header_str(&res, "strict-transport-security");
        assert_eq!(hsts.is_some(), expect, "secure={secure}: {hsts:?}");
        if expect {
            assert!(hsts.unwrap().contains("max-age=31536000"));
        }
    }
}

#[tokio::test]
async fn a_handler_panic_becomes_a_generic_500_with_the_headers_and_no_detail() {
    use axum::routing::get;
    async fn boom() -> &'static str {
        panic!("secret internal detail: /home/user/.keys")
    }
    let app = harden(Router::new().route("/ok", get(|| async { "fine" })).route("/boom", get(boom)), false);
    let res = app.clone().oneshot(Request::builder().uri("/boom").body(Body::empty()).unwrap()).await.unwrap();
    assert_eq!(res.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_hardened(&res, "panic 500");
    let body = body_string(res).await;
    assert!(!body.contains("secret") && !body.contains("/home/user"), "panic detail leaked: {body}");
    // The server keeps serving after a panic.
    let res = app.oneshot(Request::builder().uri("/ok").body(Body::empty()).unwrap()).await.unwrap();
    assert_eq!(body_string(res).await, "fine");
}

#[tokio::test]
async fn new_scripts_are_served_as_javascript() {
    let (app, _) = test_app();
    for path in ["/assets/theme.js", "/assets/launch.js", "/assets/htmx.min.js"] {
        let res = app.clone().oneshot(Request::builder().uri(path).body(Body::empty()).unwrap()).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK, "{path}");
        assert!(header_str(&res, "content-type").unwrap().contains("javascript"), "{path}");
    }
}

/// The strict CSP only works while templates stay free of inline script and
/// handlers. Fail loudly if one is reintroduced — for ALL templates, including
/// pages no other test renders.
#[test]
fn templates_are_csp_clean() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("templates");
    let inline_script = regex_lite_find;
    let mut checked = 0;
    for entry in std::fs::read_dir(&dir).unwrap().flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("html") {
            continue;
        }
        let name = path.file_name().unwrap().to_string_lossy().to_string();
        let html = std::fs::read_to_string(&path).unwrap();
        checked += 1;

        // <script> must always have src= (no inline code).
        for tag in html
            .match_indices("<script")
            .map(|(i, _)| &html[i..html[i..].find('>').map(|j| i + j).unwrap_or(html.len())])
        {
            assert!(tag.contains("src="), "{name}: inline <script> would be blocked by the CSP: {tag}");
        }
        // No inline event handlers (onclick=, onload=, …) and no javascript: URLs.
        assert!(!inline_script(&html, " on"), "{name}: inline event-handler attribute");
        assert!(!html.contains("javascript:"), "{name}: javascript: URL");
        // htmx features that need eval: trigger filters `[expr]`, hx-on, js: values.
        assert!(!html.contains("hx-on"), "{name}: hx-on needs eval");
        for tr in
            html.match_indices("hx-trigger=\"").map(|(i, _)| &html[i + 12..i + 12 + html[i + 12..].find('"').unwrap()])
        {
            assert!(!tr.contains('['), "{name}: htmx trigger filter needs eval: {tr}");
        }
        assert!(!html.contains("\"js:") && !html.contains("'js:"), "{name}: htmx js: value needs eval");
    }
    assert!(checked >= 25, "expected to scan the real templates, found {checked}");

    // Base layouts must also switch htmx's own eval / script-tag features off.
    for base in ["base.html", "base_card.html"] {
        let html = std::fs::read_to_string(dir.join(base)).unwrap();
        assert!(
            html.contains("\"allowEval\":false") && html.contains("\"allowScriptTags\":false"),
            "{base}: htmx-config"
        );
        assert!(html.contains("/assets/theme.js"), "{base}: theme loaded from an external file");
    }
}

/// True if `html` contains ` on<letters>=` (an inline handler attribute) — a tiny
/// scan so the test needs no regex dependency.
fn regex_lite_find(html: &str, prefix: &str) -> bool {
    let b = html.as_bytes();
    html.match_indices(prefix).any(|(i, _)| {
        let rest = &b[i + prefix.len()..];
        let n = rest.iter().take_while(|c| c.is_ascii_lowercase()).count();
        n >= 3 && rest.get(n) == Some(&b'=')
    })
}

// ── Hostile input never panics a handler ───────────────────────────────────────

/// Logged-in session cookie + a CSRF token valid for it (taken from a rendered page).
async fn authed_with_csrf(app: &Router, pw: &str) -> (String, String) {
    let cookie = login(app, pw).await;
    let (_, page, rotated) = get_authed(app, &cookie, "/markets").await;
    (rotated.unwrap_or(cookie), extract_csrf(&page))
}

async fn post_form(app: &Router, cookie: &str, uri: &str, body: String) -> (StatusCode, String) {
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(uri)
                .header(header::COOKIE, cookie)
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap();
    (res.status(), body_string(res).await)
}

fn enc(s: &str) -> String {
    s.bytes().map(|b| if b.is_ascii_alphanumeric() { (b as char).to_string() } else { format!("%{b:02X}") }).collect()
}

#[tokio::test]
async fn start_farming_rejects_hostile_values_with_a_message_not_a_panic() {
    let (app, pw) = test_app();
    let (cookie, csrf) = authed_with_csrf(&app, &pw).await;
    let start = |price: &str, size: &str, depth: &str, vol: &str, exp: &str| {
        format!(
            "csrf={csrf}&slug=whatever&side=0&sides=one&price_cents={}&order_size={}&min_depth_usd={}&max_volatility_cents={}&expires_in={}",
            enc(price), enc(size), enc(depth), enc(vol), enc(exp)
        )
    };
    let cases = [
        // (price, size, depth, volatility, expiry) -> text the error must contain
        (start("18", "100", "0", "", "7日"), "Invalid expiry"), // multibyte
        (start("18", "100", "0", "", "99999999999999d"), "Invalid expiry"), // duration overflow
        (start("18", "100", "0", "", "99999999999999999999d"), "Invalid expiry"),
        (start("18", "100", "0", "", "💥"), "Invalid expiry"),
        (start("18", "79228162514264337593543950335", "0", "", "7d"), "Order size"), // Decimal-max size
        (start("0.0000000000000000000000000001", "100", "0", "", "7d"), "price between"), // size/price overflow
        (start("-5", "100", "0", "", "7d"), "price between"),
        (start("18", "100", "99999999999999999999", "", "7d"), "Depth ahead"),
        (start("18", "100", "0", "1e999", "7d"), "Auto-pause"),
        (start("18", "100", "0", "101", "7d"), "Auto-pause"),
        (start("abc", "100", "0", "", "7d"), "price between"),
    ];
    for (body, expect) in cases {
        let (status, out) = post_form(&app, &cookie, "/markets/start", body.clone()).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(out.contains(expect), "expected {expect:?} in response for {body}\n got: {out}");
        assert!(!out.contains("Internal error"), "handler panicked for {body}");
    }
}

/// Both sides splits the total in half, and Edit takes a leg from $0.01: a
/// Both sides total under $0.02 is refused, before any lookup, saying so.
#[tokio::test]
async fn a_both_sides_start_under_two_cents_is_refused() {
    let (app, pw) = test_app();
    let (cookie, csrf) = authed_with_csrf(&app, &pw).await;
    for size in ["0.01", "0.015", "0.0199"] {
        let body = format!(
            "csrf={csrf}&slug=whatever&side=0&sides=both&price_cents=18&order_size={size}&min_depth_usd=0&max_volatility_cents=&expires_in=7d"
        );
        let (status, out) = post_form(&app, &cookie, "/markets/start", body).await;
        assert_eq!(status, StatusCode::OK, "{size}");
        assert!(out.contains("Both sides needs at least $0.02 in all: $0.01 for each side."), "{size}: {out}");
    }
}

#[tokio::test]
async fn edit_rejects_hostile_values_and_leaves_the_config_untouched() {
    let (app, pw) = test_app_with_market();
    let (cookie, csrf) = authed_with_csrf(&app, &pw).await;
    let edit = |size: &str, dist: &str, depth: &str, vol: &str, exp: &str| {
        format!(
            "csrf={csrf}&order_size={}&distance_cents={}&min_depth_usd={}&max_volatility_cents={}&expires_in={}",
            enc(size),
            enc(dist),
            enc(depth),
            enc(vol),
            enc(exp)
        )
    };
    for (body, expect) in [
        (edit("100", "2", "500", "", "7日"), "Invalid expiry"),
        (edit("100", "2", "500", "", "99999999999999d"), "Invalid expiry"),
        (edit("79228162514264337593543950335", "2", "500", "", "keep"), "Order size"),
        (edit("100", "9999", "500", "", "keep"), "Distance"),
        (edit("100", "2", "-1", "", "keep"), "Depth ahead"),
        (edit("100", "2", "500", "5000", "keep"), "Auto-pause"),
    ] {
        let (status, out) = post_form(&app, &cookie, "/markets/mar_test_leg/edit", body.clone()).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(out.contains(expect), "expected {expect:?} for {body}\n got: {out}");
        assert!(!out.contains("Internal error"), "panicked for {body}");
    }
    // None of the rejected edits changed the saved leg (still $100, 2¢, $500 depth).
    let (_, table, _) = get_authed(&app, &cookie, "/markets/table").await;
    assert!(table.contains("$100") && table.contains("$500.00") && table.contains("2¢ below\u{a0}bid"), "{table}");
}

#[tokio::test]
async fn oversized_free_text_and_odd_parameters_are_bounded() {
    let (app, pw) = test_app();
    let cookie = login(&app, &pw).await;
    // A 5,000-character search is cut to 200 characters before it reaches the page.
    let (status, page, _) = get_authed(&app, &cookie, &format!("/markets/browse?q={}", "a".repeat(5000))).await;
    assert_eq!(status, StatusCode::OK);
    assert!(page.contains(&"a".repeat(200)) && !page.contains(&"a".repeat(201)), "search text must be truncated");
    // An absurd slug is refused without being sent upstream.
    let (status, page, _) = get_authed(&app, &cookie, &format!("/markets/view?slug={}", "x".repeat(300))).await;
    assert_eq!(status, StatusCode::OK);
    assert!(page.contains("look like a Polymarket market link"), "{page}");
    // An unknown sort column falls back to the default rather than going upstream.
    let (status, page, _) = get_authed(&app, &cookie, "/markets/browse?sort=%27%3B%20DROP%20TABLE&dir=sideways").await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        page.contains("value=\"rate_per_day\" selected") && page.contains("value=\"DESC\" selected"),
        "defaults applied"
    );
}

#[tokio::test]
async fn a_failed_engine_start_hints_at_network_vpn_and_region_causes() {
    use polyfarmer::types::EnginePhase;
    let store = CredentialStore::open(unique_dir()).unwrap();
    store.set_password("test-password-123").unwrap();
    store.set_wallet(&format!("0x{}", "11".repeat(32)), "0x0000000000000000000000000000000000000001").unwrap();
    let engine = empty_engine();
    engine.try_write().unwrap().engine_phase = EnginePhase::Error;
    let app = router(WebState::new(Arc::new(store), engine));
    let cookie = login(&app, "test-password-123").await;

    let (_, overview, _) = get_authed(&app, &cookie, "/").await;
    assert!(
        overview.contains("Start failed") && overview.contains("VPN") && overview.contains("restricts some regions")
    );
    let (_, launch, _) = get_authed(&app, &cookie, "/setup/engine-status").await;
    assert!(launch.contains("VPN") && launch.contains("restricts some regions"), "launch screen hint");
}

/// One leg in `status` with its markets.json in a temp dir; returns the
/// router, password, engine state and that file.
fn app_with_leg(
    status: polyfarmer::types::OrderStatus,
) -> (Router, String, Arc<tokio::sync::RwLock<polyfarmer::engine::ws_manager::AppState>>, std::path::PathBuf) {
    let (app, pw, engine, markets_file, _) = app_state_with_leg(status);
    (app, pw, engine, markets_file)
}

/// [`app_with_leg`] plus its web state, to seed its caches.
fn app_state_with_leg(
    status: polyfarmer::types::OrderStatus,
) -> (Router, String, Engine, std::path::PathBuf, WebState) {
    use polyfarmer::types::MarketConfig;
    use rust_decimal_macros::dec;
    let dir = unique_dir();
    let store = CredentialStore::open(&dir).unwrap();
    let pw = "test-password-123".to_string();
    store.set_password(&pw).unwrap();
    let markets_file = dir.join("markets.json");
    let engine =
        Arc::new(tokio::sync::RwLock::new(polyfarmer::engine::ws_manager::AppState::new(markets_file.clone())));
    {
        let mut s = engine.try_write().unwrap();
        s.configs.push(MarketConfig {
            id: "mar_leg".into(),
            url: "https://polymarket.com/event/test-event/test-market".into(),
            label: "Will the test pass?".into(),
            condition_id: "0xabc".into(),
            token_id: "123".into(),
            token_label: "Yes".into(),
            tick_size: dec!(0.01),
            distance: dec!(0.02),
            min_depth_between: dec!(500),
            order_size: dec!(100),
            expires_at: chrono::Utc::now() + chrono::Duration::days(7),
            paused: false,
            benchmark_bid: None,
            max_volatility: None,
            expiry_told: None,
        });
        s.order_status.insert("mar_leg".into(), status);
    }
    let state = WebState::new(Arc::new(store), Arc::clone(&engine));
    (router(state.clone()), pw, engine, markets_file, state)
}

/// What an edit of size or distance checks, offline: the engine's live book
/// for `token` (best bid `best_bid`) and Polymarket's minimum order (shares)
/// in the cache, so the edit never reads it from Polymarket.
async fn seed_book_and_min(
    state: &WebState,
    token: &str,
    best_bid: rust_decimal::Decimal,
    min_shares: rust_decimal::Decimal,
) {
    let book = polyfarmer::engine::orderbook::TokenBook { best_bid: Some(best_bid), ..Default::default() };
    state.engine.write().await.books.insert(token.into(), book);
    state.caches.min_order_size.put(token, min_shares);
}

/// Body and the `HX-Trigger` header of a remove.
async fn post_remove(app: &Router, pw: &str) -> (String, Option<String>) {
    let cookie = login(app, pw).await;
    let (_, page, rotated) = get_authed(app, &cookie, "/markets").await;
    let cookie = rotated.unwrap_or(cookie);
    let csrf = extract_csrf(&page);
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/markets/mar_leg/remove")
                .header(header::COOKIE, cookie)
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(format!("csrf={csrf}")))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let trigger = res.headers().get("HX-Trigger").map(|v| v.to_str().unwrap().to_string());
    (body_string(res).await, trigger)
}

#[tokio::test]
async fn removing_a_leg_without_an_order_removes_it_in_one_go() {
    let (app, pw, engine, markets_file) = app_with_leg(polyfarmer::types::OrderStatus::Idle);
    let (body, trigger) = post_remove(&app, &pw).await;
    assert!(!body.contains("Will the test pass?"), "{body}");
    assert_eq!(trigger, None, "no error toast on success");
    let s = engine.read().await;
    assert!(s.configs.is_empty() && !s.order_status.contains_key("mar_leg"));
    let saved = std::fs::read_to_string(markets_file).unwrap();
    assert!(!saved.contains("mar_leg"), "{saved}");
}

#[tokio::test]
async fn a_leg_whose_order_cannot_be_cancelled_is_kept_paused_not_removed() {
    // A live order and no engine to cancel it with: removing must not drop the
    // leg, or the order would sit on Polymarket with nothing tracking it.
    let status =
        polyfarmer::types::OrderStatus::Live { order_id: "0xorder".into(), price: rust_decimal_macros::dec!(0.4) };
    let (app, pw, engine, markets_file) = app_with_leg(status);
    let (body, trigger) = post_remove(&app, &pw).await;
    assert!(body.contains("cancel its order on Polymarket") && body.contains("try removing it again"), "{body}");
    // Also sent as a toast, which the panel's next refresh can't wipe.
    let trigger = trigger.expect("HX-Trigger header");
    let event: serde_json::Value = serde_json::from_str(&trigger).unwrap();
    assert!(event["pf-error"].as_str().unwrap().contains("try removing it again"), "{trigger}");
    assert!(body.contains("Will the test pass?"), "leg still listed");
    let s = engine.read().await;
    assert_eq!(s.configs.len(), 1);
    assert!(s.configs[0].paused, "kept, and paused");
    assert!(
        matches!(s.order_status.get("mar_leg"), Some(polyfarmer::types::OrderStatus::Live { .. })),
        "still tracked"
    );
    let saved = std::fs::read_to_string(markets_file).unwrap();
    assert!(saved.contains("\"paused\": true"), "{saved}");
}

/// A wallet is configured but this run's startup check for orders left by the
/// last run hasn't finished: every saved leg reads Idle only because nothing
/// has been checked yet. Removing the leg would drop its token from that
/// check, so an order left resting there would never be found. Refused, and
/// nothing changes.
#[tokio::test]
async fn remove_before_the_startup_check_is_refused_and_keeps_the_token_checked() {
    use polyfarmer::types::{EnginePhase, OrderStatus};
    // AwaitingWallet with a wallet saved: the moment before the boot task reads it.
    for phase in [EnginePhase::AwaitingWallet, EnginePhase::Starting, EnginePhase::Error] {
        let (app, pw, engine, markets_file, state) = app_state_with_leg(OrderStatus::Idle);
        state
            .store
            .set_wallet(&format!("0x{}", "11".repeat(32)), "0x0000000000000000000000000000000000000001")
            .unwrap();
        engine.write().await.engine_phase = phase.clone();
        let (body, trigger) = post_remove(&app, &pw).await;
        let s = engine.read().await;
        assert_eq!(s.farmed_tokens(), vec!["123".to_string()], "{phase:?}: token still swept at startup");
        assert!(!leg_of(&s, "mar_leg").paused, "{phase:?}: not paused either");
        assert!(matches!(s.order_status.get("mar_leg"), Some(OrderStatus::Idle)), "{phase:?}");
        assert!(!markets_file.exists(), "{phase:?}: markets.json not written");
        assert!(
            body.contains("The engine is still checking for orders left from its last run — try again in a moment."),
            "{phase:?}: {body}"
        );
        assert!(trigger.is_some_and(|t| t.contains("still checking")), "{phase:?}: error toast");
    }
}

/// A hand-edited leg whose token id isn't one Polymarket could have (the
/// startup check can't list it, so every start fails on it) can still be
/// removed before the check: it can't hold an order, and removing it is the
/// way out. A token the check can list, in any form it accepts, is refused.
#[tokio::test]
async fn a_leg_whose_token_the_startup_check_cannot_list_can_be_removed_before_it() {
    use polyfarmer::types::{EnginePhase, OrderStatus};
    for phase in [EnginePhase::AwaitingWallet, EnginePhase::Error] {
        for (token, removable) in [("not-a-token", true), ("", true), ("0x7b", false)] {
            let (app, pw, engine, markets_file, state) = app_state_with_leg(OrderStatus::Idle);
            state
                .store
                .set_wallet(&format!("0x{}", "11".repeat(32)), "0x0000000000000000000000000000000000000001")
                .unwrap();
            {
                let mut s = engine.write().await;
                s.engine_phase = phase.clone();
                s.configs[0].token_id = token.into();
            }
            let (body, trigger) = post_remove(&app, &pw).await;
            let s = engine.read().await;
            if removable {
                assert!(s.configs.is_empty() && !s.order_status.contains_key("mar_leg"), "{phase:?} {token:?}");
                let saved = std::fs::read_to_string(&markets_file).unwrap();
                assert!(!saved.contains("mar_leg"), "{phase:?} {token:?}: {saved}");
                assert!(!body.contains("still checking"), "{phase:?} {token:?}: {body}");
                assert_eq!(trigger, None, "{phase:?} {token:?}: no error toast");
            } else {
                assert_eq!(s.farmed_tokens(), vec![token.to_string()], "{phase:?} {token:?}: still swept");
                assert!(body.contains("still checking"), "{phase:?} {token:?}: {body}");
            }
        }
    }
}

/// Once the startup check has run, Remove of a leg with no order removes it
/// in one go, as it always has.
#[tokio::test]
async fn remove_after_the_startup_check_removes_the_leg_as_before() {
    use polyfarmer::types::{EnginePhase, OrderStatus};
    let (app, pw, engine, markets_file, state) = app_state_with_leg(OrderStatus::Idle);
    state.store.set_wallet(&format!("0x{}", "11".repeat(32)), "0x0000000000000000000000000000000000000001").unwrap();
    engine.write().await.engine_phase = EnginePhase::Running;
    let (body, trigger) = post_remove(&app, &pw).await;
    assert!(!body.contains("Will the test pass?") && !body.contains("still checking"), "{body}");
    assert_eq!(trigger, None, "no error toast on success");
    let s = engine.read().await;
    assert!(s.configs.is_empty() && !s.order_status.contains_key("mar_leg"));
    let saved = std::fs::read_to_string(markets_file).unwrap();
    assert!(!saved.contains("mar_leg"), "{saved}");
}

/// A placement on the leg's market came back unclear: an order nobody tracks
/// may rest there until the order check finds and cancels it. Removing the
/// market's last leg would drop the market from that check (and shutdown's,
/// and the next start's), so the leg is kept, paused and saved, with a note.
#[tokio::test]
async fn remove_of_the_last_leg_of_a_market_waiting_on_an_order_check_keeps_it_paused() {
    use polyfarmer::types::{EnginePhase, OrderStatus};
    let (app, pw, engine, markets_file) = app_with_leg(OrderStatus::Idle);
    {
        let mut s = engine.write().await;
        s.engine_phase = EnginePhase::Running;
        s.configs[0].paused = true;
        s.reconcile_tokens.insert("123".into());
    }
    let (body, trigger) = post_remove(&app, &pw).await;
    let flash = "Will the test pass?'s market is waiting on an order check (a placement's answer was unclear), so \
                 it was kept, paused, until the check is done. Remove it again in a moment.";
    let event: serde_json::Value = serde_json::from_str(&trigger.expect("HX-Trigger header")).unwrap();
    assert_eq!(event["pf-error"].as_str(), Some(flash));
    assert!(body.contains("waiting on an order check"), "{body}");
    let s = engine.read().await;
    assert_eq!(s.farmed_tokens(), vec!["123".to_string()], "its market is still checked");
    assert!(leg_of(&s, "mar_leg").paused, "kept, paused");
    assert!(matches!(s.order_status.get("mar_leg"), Some(OrderStatus::Idle)));
    let saved = std::fs::read_to_string(markets_file).unwrap();
    assert!(saved.contains("mar_leg") && saved.contains("\"paused\": true"), "{saved}");
}

/// Resume after an auto-pause restarts the limit from today's best bid, so
/// the leg quotes again instead of sitting over its old limit. A leg that
/// wasn't paused, or has no limit, keeps its reference.
#[tokio::test]
async fn resume_restarts_auto_pause_from_the_current_best_bid() {
    use polyfarmer::engine::orderbook::TokenBook;
    use polyfarmer::types::OrderStatus;
    use rust_decimal_macros::dec;
    let (app, pw, engine, markets_file) = app_with_leg(OrderStatus::Idle);
    {
        let mut s = engine.write().await;
        let leg = &mut s.configs[0];
        leg.paused = true; // auto-paused at a 5¢ limit from 20¢
        leg.max_volatility = Some(dec!(0.05));
        leg.benchmark_bid = Some(dec!(0.20));
        let mut other = leg.clone(); // the other outcome, running, same limit
        other.id = "mar_other".into();
        other.token_id = "456".into();
        other.paused = false;
        s.configs.push(other);
        s.books.insert(
            "123".into(),
            TokenBook { best_bid: Some(dec!(0.40)), best_ask: Some(dec!(0.41)), ..Default::default() },
        );
        s.books.insert(
            "456".into(),
            TokenBook { best_bid: Some(dec!(0.59)), best_ask: Some(dec!(0.60)), ..Default::default() },
        );
    }
    let (cookie, csrf) = authed_with_csrf(&app, &pw).await;
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/markets/group/0xabc/resume")
                .header(header::COOKIE, cookie)
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(format!("csrf={csrf}")))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let s = engine.read().await;
    let leg = s.configs.iter().find(|c| c.id == "mar_leg").unwrap();
    assert!(!leg.paused);
    assert_eq!(leg.benchmark_bid, Some(dec!(0.40)), "restarted from the current best bid");
    let other = s.configs.iter().find(|c| c.id == "mar_other").unwrap();
    assert_eq!(other.benchmark_bid, Some(dec!(0.20)), "a running leg keeps its reference");
    let saved = std::fs::read_to_string(&markets_file).unwrap();
    let saved: Vec<polyfarmer::types::MarketConfig> = serde_json::from_str(&saved).unwrap();
    let saved_leg = saved.iter().find(|c| c.id == "mar_leg").unwrap();
    assert_eq!((saved_leg.paused, saved_leg.benchmark_bid), (false, Some(dec!(0.40))), "saved");
    drop(s);

    // The quoter no longer sees the old move: the resumed leg is free to quote.
    let s = engine.read().await;
    let book = s.books.get("123").unwrap();
    let action = polyfarmer::engine::quoter::evaluate(leg_of(&s, "mar_leg"), book, &OrderStatus::Idle, &[]);
    assert!(!matches!(action, polyfarmer::engine::quoter::QuoteAction::Deactivate { .. }), "not re-paused: {action:?}");
}

fn leg_of<'a>(s: &'a polyfarmer::engine::ws_manager::AppState, id: &str) -> &'a polyfarmer::types::MarketConfig {
    s.configs.iter().find(|c| c.id == id).unwrap()
}

/// If saving fails, a resume is undone exactly: the paused leg stays paused
/// with its old reference, and a leg that was already running stays running.
#[tokio::test]
async fn a_failed_save_undoes_a_resume_exactly() {
    use polyfarmer::engine::orderbook::TokenBook;
    use polyfarmer::types::OrderStatus;
    use rust_decimal_macros::dec;
    let (app, pw, engine, markets_file) = app_with_leg(OrderStatus::Idle);
    {
        let mut s = engine.write().await;
        let leg = &mut s.configs[0];
        leg.paused = true;
        leg.max_volatility = Some(dec!(0.05));
        leg.benchmark_bid = Some(dec!(0.20));
        let mut other = leg.clone();
        other.id = "mar_other".into();
        other.token_id = "456".into();
        other.paused = false;
        s.configs.push(other);
        s.books.insert(
            "123".into(),
            TokenBook { best_bid: Some(dec!(0.40)), best_ask: Some(dec!(0.41)), ..Default::default() },
        );
        // A directory where the file should be: every save fails.
        std::fs::create_dir_all(markets_file.with_extension("dir")).unwrap();
        s.markets_file = markets_file.with_extension("dir");
    }
    let (cookie, csrf) = authed_with_csrf(&app, &pw).await;
    for uri in ["/markets/mar_leg/resume", "/markets/mar_other/resume"] {
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(uri)
                    .header(header::COOKIE, cookie.clone())
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(Body::from(format!("csrf={csrf}")))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let body = body_string(res).await;
        assert!(body.contains("Failed to save"), "{uri}: {body}");
    }
    let s = engine.read().await;
    let leg = leg_of(&s, "mar_leg");
    assert_eq!((leg.paused, leg.benchmark_bid), (true, Some(dec!(0.20))), "resume undone");
    let other = leg_of(&s, "mar_other");
    assert_eq!((other.paused, other.benchmark_bid), (false, Some(dec!(0.20))), "running leg left running");
}

/// If saving fails, a pause or resume leaves the engine's guards as they were:
/// a running leg keeps its "No balance" hold and its retry back-off, and a
/// paused leg keeps its retry back-off, failure count and pair back-off.
#[tokio::test]
async fn a_failed_save_keeps_the_legs_retry_and_balance_guards() {
    use polyfarmer::types::OrderStatus;
    let (app, pw, engine, markets_file) = app_with_leg(OrderStatus::Idle);
    let later = tokio::time::Instant::now() + std::time::Duration::from_secs(600);
    {
        let mut s = engine.write().await;
        let mut paused = s.configs[0].clone();
        paused.id = "mar_paused".into();
        paused.token_id = "456".into();
        paused.paused = true;
        s.configs.push(paused);
        s.low_balance_paused.insert("mar_leg".into());
        s.low_balance_since.insert("mar_leg".into(), std::time::Instant::now());
        for id in ["mar_leg", "mar_paused"] {
            s.place_retry_at.insert(id.into(), later);
            s.place_failures.insert(id.into(), 3);
            s.pair_retry_at.insert(id.into(), later);
            s.place_outage.insert(id.into(), 2);
            s.pair_pulls.insert(id.into(), 4);
            s.pair_alone_since.insert(id.into(), alone_clock());
        }
        // A directory where the file should be: every save fails.
        std::fs::create_dir_all(markets_file.with_extension("dir")).unwrap();
        s.markets_file = markets_file.with_extension("dir");
    }
    let (cookie, csrf) = authed_with_csrf(&app, &pw).await;
    for uri in ["/markets/mar_leg/pause", "/markets/mar_leg/resume", "/markets/mar_paused/resume"] {
        let (status, body) = post_form(&app, &cookie, uri, format!("csrf={csrf}")).await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("Failed to save"), "{uri}: {body}");
    }
    let s = engine.read().await;
    assert!(leg_of(&s, "mar_leg").paused && leg_of(&s, "mar_paused").paused, "the pause stands, the resumes undone");
    assert!(
        s.low_balance_paused.contains("mar_leg") && s.low_balance_since.contains_key("mar_leg"),
        "balance hold kept"
    );
    for id in ["mar_leg", "mar_paused"] {
        assert_eq!(s.place_retry_at.get(id), Some(&later), "{id}: retry back-off kept");
        assert_eq!(s.place_failures.get(id), Some(&3), "{id}: failure count kept");
        assert_eq!(s.pair_retry_at.get(id), Some(&later), "{id}: pair back-off kept");
        assert_eq!(s.place_outage.get(id), Some(&2), "{id}: outage count kept");
        assert_eq!(s.pair_pulls.get(id), Some(&4), "{id}: pull count kept");
        assert!(s.pair_alone_since.contains_key(id), "{id}: alone clock kept");
    }
}

/// A running pair-grace clock, to seed a leg's guards.
fn alone_clock() -> polyfarmer::engine::pairing::AloneClock {
    let now = tokio::time::Instant::now();
    polyfarmer::engine::pairing::AloneClock { since: now, last: now, pending: false }
}

/// A saved pause replaces the "No balance" hold; a saved resume starts afresh,
/// with no retry back-off, failure count or pair back-off.
#[tokio::test]
async fn a_saved_pause_or_resume_clears_the_guards_it_replaces() {
    use polyfarmer::types::OrderStatus;
    let (app, pw, engine, _) = app_with_leg(OrderStatus::Idle);
    let later = tokio::time::Instant::now() + std::time::Duration::from_secs(600);
    {
        let mut s = engine.write().await;
        s.low_balance_paused.insert("mar_leg".into());
        s.low_balance_since.insert("mar_leg".into(), std::time::Instant::now());
        s.place_retry_at.insert("mar_leg".into(), later);
        s.place_failures.insert("mar_leg".into(), 3);
        s.pair_retry_at.insert("mar_leg".into(), later);
        s.place_outage.insert("mar_leg".into(), 2);
        s.pair_pulls.insert("mar_leg".into(), 4);
        s.pair_alone_since.insert("mar_leg".into(), alone_clock());
    }
    let (cookie, csrf) = authed_with_csrf(&app, &pw).await;
    post_form(&app, &cookie, "/markets/mar_leg/pause", format!("csrf={csrf}")).await;
    {
        let s = engine.read().await;
        assert!(s.configs[0].paused && s.low_balance_paused.is_empty() && s.low_balance_since.is_empty());
        assert!(s.place_retry_at.contains_key("mar_leg"), "a pause keeps the retry back-off");
    }
    post_form(&app, &cookie, "/markets/mar_leg/resume", format!("csrf={csrf}")).await;
    let s = engine.read().await;
    assert!(!s.configs[0].paused);
    assert!(s.place_retry_at.is_empty() && s.place_failures.is_empty() && s.pair_retry_at.is_empty());
    assert!(s.place_outage.is_empty() && s.pair_pulls.is_empty() && s.pair_alone_since.is_empty());
}

/// The safeguards use one set of names: Depth ahead, Auto-pause, Expires.
#[tokio::test]
async fn safeguards_use_the_same_names_everywhere() {
    use polyfarmer::types::OrderStatus;
    use rust_decimal_macros::dec;
    let (app, pw, engine, _) = app_with_leg(OrderStatus::Idle);
    {
        let mut s = engine.write().await;
        s.configs[0].max_volatility = Some(dec!(0.05));
        s.configs[0].benchmark_bid = Some(dec!(0.31));
    }
    let cookie = login(&app, &pw).await;
    let (_, table, _) = get_authed(&app, &cookie, "/markets/table").await;
    assert!(table.contains(">Min depth</th>") && table.contains(">Distance</th>"), "{table}");
    assert!(table.contains(r#"title="Auto-pauses if the best bid reaches 26¢ or 36¢">±5¢"#), "{table}");
    let (_, drawer, _) = get_authed(&app, &cookie, "/markets/mar_leg/edit").await;
    for name in ["Depth ahead", "Auto-pause", "Expires", ">Size<", "Distance"] {
        assert!(drawer.contains(name), "drawer lacks {name}");
    }
    for old in ["Min depth", "Stop quoting", "if best bid moves", "Order size", "Custom… from now"] {
        assert!(!drawer.contains(old), "drawer still says {old}");
    }
    assert!(drawer.contains("left</span>"), "time left shown");
}

/// The edit drawer for a leg that is gone says so as an alert and can be
/// closed from inside it, so focus has somewhere to go.
#[tokio::test]
async fn edit_drawer_for_a_missing_leg_has_an_alert_and_a_close_button() {
    let (app, pw, _, _) = app_with_leg(polyfarmer::types::OrderStatus::Idle);
    let cookie = login(&app, &pw).await;
    let (status, drawer, _) = get_authed(&app, &cookie, "/markets/nope/edit").await;
    assert_eq!(status, StatusCode::OK);
    assert!(drawer.contains(r#"role="alert""#) && drawer.contains("This market leg no longer exists."), "{drawer}");
    assert!(drawer.contains(r#"data-action="drawer-close""#), "{drawer}");
}

/// Saving a leg that was deleted meanwhile answers with the same closable
/// drawer, not bare text.
#[tokio::test]
async fn saving_a_missing_leg_answers_with_an_alert_and_a_close_button() {
    let (app, pw, _, _) = app_with_leg(polyfarmer::types::OrderStatus::Idle);
    let (cookie, csrf) = authed_with_csrf(&app, &pw).await;
    let body = format!("csrf={csrf}&order_size=100&distance_cents=2");
    let (status, drawer) = post_form(&app, &cookie, "/markets/nope/edit", body).await;
    assert_eq!(status, StatusCode::OK);
    assert!(drawer.contains(r#"role="alert""#) && drawer.contains("This market leg no longer exists."), "{drawer}");
    assert!(drawer.contains(r#"data-action="drawer-close""#), "{drawer}");
}

/// Settings → Defaults for new markets: shows the built-in values, saves
/// valid ones (and refuses others, keeping what was typed), resets; the
/// new-order form's "Save as my defaults" saves its size and safeguards.
#[tokio::test]
async fn defaults_for_new_markets_save_and_reset() {
    let dir = unique_dir();
    let store = CredentialStore::open(&dir).unwrap();
    let pw = "test-password-123".to_string();
    store.set_password(&pw).unwrap();
    let app = router(WebState::new(Arc::new(store), empty_engine()));
    let (cookie, csrf) = authed_with_csrf(&app, &pw).await;
    let post = |uri: &'static str, body: String, htmx: bool| {
        let app = app.clone();
        let cookie = cookie.clone();
        async move {
            let mut req = Request::builder()
                .method("POST")
                .uri(uri)
                .header(header::COOKIE, cookie)
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
            if htmx {
                req = req.header("HX-Request", "true");
            }
            let res = app.oneshot(req.body(Body::from(body)).unwrap()).await.unwrap();
            (res.status(), body_string(res).await)
        }
    };

    let (_, page, _) = get_authed(&app, &cookie, "/setup").await;
    assert!(page.contains("Defaults for new markets") && page.contains("built-in values"), "{page}");
    assert!(page.contains(r#"id="d-size" value="100""#) && page.contains(r#"id="d-depth" value="500""#));
    assert!(page.contains(r#"id="d-vol" value="5""#) && page.contains(r#"<option value="7d" selected>"#));
    assert!(!page.contains("Reset to built-in"), "nothing to reset yet");

    // Save from Settings.
    let form = |size: &str, vol: &str| {
        format!(
            "csrf={csrf}&order_size={size}&min_depth_usd=250&max_volatility_cents={vol}&expires_in=custom&expires_custom=12&expires_custom_unit=h"
        )
    };
    let (status, panel) = post("/setup/defaults", form("40", ""), true).await;
    assert_eq!(status, StatusCode::OK);
    assert!(panel.contains("Saved.") && panel.contains("your values"), "{panel}");
    assert!(panel.contains(r#"id="d-size" value="40""#) && panel.contains(r#"id="d-vol" value="""#), "{panel}");
    assert!(panel.contains(r#"<option value="custom" selected>"#) && panel.contains(r#"value="12""#));
    assert!(panel.contains("Reset to built-in"));
    let saved = std::fs::read_to_string(dir.join("defaults.json")).unwrap();
    assert!(saved.contains("\"order_size\": \"40\"") && saved.contains("\"auto_pause_cents\": null"), "{saved}");

    // Refused: an error, what was typed kept, the file untouched.
    let (_, panel) = post("/setup/defaults", form("0", "3"), true).await;
    assert!(panel.contains("alert err") && panel.contains("Order size"), "{panel}");
    assert!(panel.contains(r#"id="d-vol" value="3""#), "typed value kept");
    assert_eq!(std::fs::read_to_string(dir.join("defaults.json")).unwrap(), saved);

    // A bad CSRF token changes nothing; a non-htmx post just goes back to Settings.
    let (_, panel) = post("/setup/defaults", form("77", "").replace(&csrf, "wrong"), true).await;
    assert!(panel.contains("Invalid session"));
    let (status, _) = post("/setup/defaults", form("77", ""), false).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(std::fs::read_to_string(dir.join("defaults.json")).unwrap(), saved);

    // From the new-order form (its other fields are ignored).
    let order = format!(
        "csrf={csrf}&slug=x&side=0&sides=both&price_cents=12&order_size=150&min_depth_usd=1000&max_volatility_cents=2.5&expires_in=3d"
    );
    let (_, note) = post("/setup/defaults/from-order", order, true).await;
    assert!(note.contains("Saved as your defaults"), "{note}");
    let (_, page, _) = get_authed(&app, &cookie, "/setup").await;
    assert!(page.contains(r#"id="d-size" value="150""#) && page.contains(r#"id="d-depth" value="1000""#));
    assert!(page.contains(r#"id="d-vol" value="2.5""#) && page.contains(r#"<option value="3d" selected>"#));
    let (_, note) = post("/setup/defaults/from-order", format!("csrf={csrf}&order_size=abc&expires_in=7d"), true).await;
    assert!(note.contains(r#"class="err""#), "{note}");

    // Bad CSRF on the other two routes changes nothing either.
    let before = std::fs::read_to_string(dir.join("defaults.json")).unwrap();
    let (_, note) = post("/setup/defaults/from-order", "csrf=wrong&order_size=9&expires_in=7d".into(), true).await;
    assert!(note.contains("Invalid session"), "{note}");
    let (_, panel) = post("/setup/defaults/reset", "csrf=wrong".into(), true).await;
    assert!(panel.contains("Invalid session"), "{panel}");
    assert_eq!(std::fs::read_to_string(dir.join("defaults.json")).unwrap(), before);
    // A size the form's input would refuse (step 0.01) isn't saved.
    let (_, note) =
        post("/setup/defaults/from-order", format!("csrf={csrf}&order_size=37.555&expires_in=7d"), true).await;
    assert!(note.contains("whole cents"), "{note}");
    // A size worked out from shares (108 × 37¢) keeps its cents.
    let (_, note) =
        post("/setup/defaults/from-order", format!("csrf={csrf}&order_size=39.96&expires_in=7d"), true).await;
    assert!(note.contains("Saved as your defaults"), "{note}");
    assert!(std::fs::read_to_string(dir.join("defaults.json")).unwrap().contains("39.96"));

    // Reset.
    let (_, panel) = post("/setup/defaults/reset", format!("csrf={csrf}"), true).await;
    assert!(panel.contains("Back to the built-in values") && panel.contains(r#"id="d-size" value="100""#));
    assert!(!dir.join("defaults.json").exists());
}

/// Resuming a leg with no auto-pause limit needs no price and changes nothing else.
#[tokio::test]
async fn resume_without_a_limit_leaves_the_reference_alone() {
    use polyfarmer::types::OrderStatus;
    let (app, pw, engine, _) = app_with_leg(OrderStatus::Idle);
    engine.write().await.configs[0].paused = true;
    let (cookie, csrf) = authed_with_csrf(&app, &pw).await;
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/markets/mar_leg/resume")
                .header(header::COOKIE, cookie)
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(format!("csrf={csrf}")))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let s = engine.read().await;
    assert!(!s.configs[0].paused);
    assert_eq!(s.configs[0].benchmark_bid, None);
}

/// "Expires → Custom…": whole hours or days, 1 hour to 1 year, on
/// both the start form and the edit drawer; a valid custom edit is saved.
#[tokio::test]
async fn custom_expiry_is_validated_and_saved() {
    use polyfarmer::types::{MarketConfig, OrderStatus};
    use rust_decimal_macros::dec;
    let dir = unique_dir();
    std::fs::create_dir_all(&dir).unwrap();
    let markets_file = dir.join("markets.json");
    let store = CredentialStore::open(dir.join("data")).unwrap();
    let pw = "test-password-123".to_string();
    store.set_password(&pw).unwrap();
    let engine =
        Arc::new(tokio::sync::RwLock::new(polyfarmer::engine::ws_manager::AppState::new(markets_file.clone())));
    {
        let mut s = engine.try_write().unwrap();
        s.configs.push(MarketConfig {
            id: "mar_test_leg".into(),
            url: "https://polymarket.com/event/test-event/test-market".into(),
            label: "Will the test pass?".into(),
            condition_id: "0xabc".into(),
            token_id: "123".into(),
            token_label: "Yes".into(),
            tick_size: dec!(0.01),
            distance: dec!(0.02),
            min_depth_between: dec!(500),
            order_size: dec!(100),
            expires_at: chrono::Utc::now() + chrono::Duration::days(7),
            paused: true,
            benchmark_bid: None,
            max_volatility: None,
            expiry_told: None,
        });
        s.order_status.insert("mar_test_leg".into(), OrderStatus::Idle);
    }
    let app = router(WebState::new(Arc::new(store), engine.clone()));
    let (cookie, csrf) = authed_with_csrf(&app, &pw).await;

    // Both forms offer the Custom option and the hours/days inputs.
    let (_, drawer, _) = get_authed(&app, &cookie, "/markets/mar_test_leg/edit").await;
    assert!(drawer.contains(r#"value="custom""#) && drawer.contains(r#"name="expires_custom""#), "{drawer}");
    assert!(drawer.contains(r#"<option value="h" selected>hours</option>"#));

    let edit = |exp: &str, n: &str, unit: &str| {
        format!(
            "csrf={csrf}&order_size=100&distance_cents=2&min_depth_usd=500&max_volatility_cents=&expires_in={}&expires_custom={}&expires_custom_unit={}",
            enc(exp),
            enc(n),
            enc(unit)
        )
    };
    let start = |n: &str, unit: &str| {
        format!(
            "csrf={csrf}&slug=whatever&side=0&sides=one&price_cents=18&order_size=100&min_depth_usd=0&max_volatility_cents=&expires_in=custom&expires_custom={}&expires_custom_unit={}",
            enc(n),
            enc(unit)
        )
    };
    for (uri, body, expect) in [
        ("/markets/mar_test_leg/edit", edit("custom", "", "h"), "at least 1 hour"),
        ("/markets/mar_test_leg/edit", edit("custom", "0", "h"), "between 1 hour and 1 year"),
        ("/markets/mar_test_leg/edit", edit("custom", "367", "d"), "between 1 hour and 1 year"),
        ("/markets/mar_test_leg/edit", edit("custom", "8785", "h"), "between 1 hour and 1 year"),
        ("/markets/mar_test_leg/edit", edit("custom", "1.5", "h"), "Invalid expiry"),
        ("/markets/mar_test_leg/edit", edit("custom", "12", "m"), "Invalid expiry unit"),
        ("/markets/mar_test_leg/edit", edit("30m", "", ""), "between 1 hour and 1 year"),
        ("/markets/start", start("", "h"), "at least 1 hour"),
        ("/markets/start", start("0", "d"), "between 1 hour and 1 year"),
        ("/markets/start", start("12", "weeks"), "Invalid expiry unit"),
        ("/markets/start", start("💥", "h"), "Invalid expiry"),
    ] {
        let (status, out) = post_form(&app, &cookie, uri, body.clone()).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(out.contains(expect), "expected {expect:?} for {body}\n got: {out}");
        assert!(!out.contains("Internal error"), "panicked for {body}");
    }
    let before = engine.read().await.configs[0].expires_at;
    assert!(before > chrono::Utc::now() + chrono::Duration::days(6), "rejected edits left the expiry alone");
    assert!(!markets_file.exists(), "rejected edits saved nothing");

    // A valid custom edit (12 hours from now) lands in memory and on disk.
    let (status, out) = post_form(&app, &cookie, "/markets/mar_test_leg/edit", edit("custom", "12", "h")).await;
    assert_eq!(status, StatusCode::OK, "{out}");
    let left = engine.read().await.configs[0].expires_at - chrono::Utc::now();
    assert!((left.num_seconds() - 12 * 3600).abs() < 30, "expires in ~12h, got {left:?}");
    let saved = std::fs::read_to_string(&markets_file).unwrap();
    let saved_at = engine.read().await.configs[0].expires_at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    assert!(saved.contains(&saved_at[..16]), "saved file has the new expiry: {saved}");
    // The 1-hour minimum is accepted too.
    let (_, out) = post_form(&app, &cookie, "/markets/mar_test_leg/edit", edit("custom", "1", "h")).await;
    let left = engine.read().await.configs[0].expires_at - chrono::Utc::now();
    assert!((left.num_seconds() - 3600).abs() < 30, "{out}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// A rejected edit re-opens the drawer with what the user typed (escaped and
/// length-capped), not the saved values, so nothing has to be re-entered.
#[tokio::test]
async fn a_rejected_edit_keeps_what_was_typed() {
    let (app, pw) = test_app_with_market();
    let (cookie, csrf) = authed_with_csrf(&app, &pw).await;
    // Valid size/distance/depth typed, but a custom expiry of 400 days (over a year).
    let body = format!(
        "csrf={csrf}&order_size=250&distance_cents=3.5&min_depth_usd=900&max_volatility_cents=4&expires_in=custom&expires_custom=400&expires_custom_unit=d"
    );
    let (status, out) = post_form(&app, &cookie, "/markets/mar_test_leg/edit", body).await;
    assert_eq!(status, StatusCode::OK);
    assert!(out.contains("between 1 hour and 1 year"), "{out}");
    for typed in [r#"value="250""#, r#"value="3.5""#, r#"value="900""#, r#"value="4""#, r#"value="400""#] {
        assert!(out.contains(typed), "missing {typed}");
    }
    assert!(out.contains(r#"<option value="custom" selected>"#) && out.contains(r#"<option value="d" selected>days"#));
    assert!(!out.contains(r#"<option value="keep" selected>"#));

    // Hostile or oversized input is escaped and cut, and an unknown choice falls back to "keep".
    let evil = enc(r#""><script>alert(1)</script>"#);
    let long = "9".repeat(5000);
    let body = format!(
        "csrf={csrf}&order_size={evil}&distance_cents={long}&min_depth_usd=500&max_volatility_cents=&expires_in=%22%3E%3Cb%3E&expires_custom=&expires_custom_unit=x"
    );
    let (_, out) = post_form(&app, &cookie, "/markets/mar_test_leg/edit", body).await;
    assert!(out.contains("alert err"), "rejected: {out}");
    assert!(!out.contains("<script>alert(1)</script>") && !out.contains("<b>"), "echo is escaped");
    assert!(
        out.contains(&format!(r#"value="{}""#, "9".repeat(64))) && !out.contains(&"9".repeat(65)),
        "echo is capped"
    );
    assert!(out.contains(r#"<option value="keep" selected>"#) && out.contains(r#"<option value="h" selected>hours"#));

    // Nothing was saved by either rejected edit.
    let (_, table, _) = get_authed(&app, &cookie, "/markets/table").await;
    assert!(table.contains("$100") && table.contains("$500.00") && table.contains("2¢ below\u{a0}bid"), "{table}");
}

/// Markup the dashboard's keyboard and refresh behaviour relies on: stable
/// ids on every row control (htmx restores focus by id after the 5s
/// refresh), the dialog's action label, the pinned actions column, one name
/// for the market finder, and a paste box on the link-error page.
#[tokio::test]
async fn markets_markup_supports_focus_restore_and_clear_names() {
    let (app, pw) = test_app_with_market();
    let cookie = login(&app, &pw).await;

    let (status, table, _) = get_authed(&app, &cookie, "/markets/table").await;
    assert_eq!(status, StatusCode::OK);
    for id in ["leg-mar_test_leg-toggle", "leg-mar_test_leg-edit", "leg-mar_test_leg-remove", "markets-score-tip"] {
        assert_eq!(table.matches(&format!("id=\"{id}\"")).count(), 1, "exactly one #{id}");
    }
    assert!(table.contains("id=\"mkt-0xabc-name\"") && table.contains("id=\"mkt-0xabc-ext\""));
    assert!(table.contains("data-confirm-label=\"Remove\""), "the dialog names the action");
    assert_eq!(table.matches("class=\"actions-col\"").count(), 2, "header + one row");
    assert!(
        table.contains(
            "title=\"Paused: no order. Resume to place orders again. If the engine paused it, Activity says why.\""
        ),
        "status explained on hover"
    );

    let (_, page, _) = get_authed(&app, &cookie, "/markets").await;
    assert!(page.contains("Find markets") && page.contains(">Open link</button>"));
    assert!(!page.contains("Add market"));
    assert!(page.contains("id=\"markets-panel\" tabindex=\"-1\""), "focus can wait on the panel after a Remove");

    let (_, browse, _) = get_authed(&app, &cookie, "/markets/browse").await;
    assert!(browse.contains("<h1>Find markets</h1>"));

    // A link that can't be opened leads back to a paste box, not a dead end.
    let (status, err, _) = get_authed(&app, &cookie, &format!("/markets/view?slug={}", "x".repeat(300))).await;
    assert_eq!(status, StatusCode::OK);
    assert!(err.contains("action=\"/markets/resolve\"") && err.contains("name=\"url\""), "{err}");

    // The drawer starts inert (no Tab stops or Enter-submit while closed).
    assert!(page.contains("<aside id=\"pf-drawer\" class=\"drawer\" aria-hidden=\"true\" inert></aside>"));
}

/// POST a form as a logged-in user: body and `HX-Trigger`.
async fn post_as(app: &Router, cookie: &str, uri: &str, body: String) -> (String, Option<String>) {
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(uri)
                .header(header::COOKIE, cookie)
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let trigger = res.headers().get("HX-Trigger").map(|v| v.to_str().unwrap().to_string());
    (body_string(res).await, trigger)
}

async fn zone_market(engine: &Engine) -> String {
    let cid = format!("0x{}", "ab".repeat(32));
    engine.write().await.configs[0].condition_id.clone_from(&cid);
    cid
}

fn zone_revision(html: &str) -> &str {
    html.split_once(r#"name="zone_revision" value=""#).and_then(|(_, tail)| tail.split('"').next()).unwrap_or("0")
}

#[tokio::test]
async fn r2_zone_edit_after_lost_response_does_not_replay_the_flip() {
    let (app, pw, engine, file) = app_with_leg(polyfarmer::types::OrderStatus::Idle);
    let cid = zone_market(&engine).await;
    let (cookie, csrf) = authed_with_csrf(&app, &pw).await;
    let edit = "/markets/mar_leg/edit";
    let (_, a, _) = get_authed(&app, &cookie, edit).await;
    let flip = format!("zone_shown=false&zone_on=true&zone_revision={}", zone_revision(&a));
    post_as(&app, &cookie, edit, format!("{}&{flip}", edit_leg(&csrf, "100", "2", "500"))).await;
    assert!(engine.read().await.zone_fallback.contains(&cid));
    let (_, b, _) = get_authed(&app, &cookie, edit).await;
    let off = format!("zone_shown=true&zone_revision={}", zone_revision(&b));
    post_as(&app, &cookie, edit, format!("{}&{off}", edit_leg(&csrf, "100", "2", "500"))).await;
    assert!(!engine.read().await.zone_fallback.contains(&cid));
    let (body, _) = post_as(&app, &cookie, edit, format!("{}&{flip}", edit_leg(&csrf, "100", "2", "501"))).await;
    assert!(!engine.read().await.zone_fallback.contains(&cid), "A's old flip was replayed");
    let legs = polyfarmer::storage::load_markets(&file).unwrap();
    assert_eq!(legs[0].min_depth_between, rust_decimal_macros::dec!(501));
    assert!(polyfarmer::storage::load_zone_markets(&file.with_file_name("zone.json")).unwrap().is_empty());
    assert!(body.contains("The reward-zone switch changed in another tab. Reload to change it."));
}

#[tokio::test]
async fn r2_zone_edit_validation_keeps_the_pending_choice_and_original_revision() {
    let (app, pw, engine, _) = app_with_leg(polyfarmer::types::OrderStatus::Idle);
    let cid = zone_market(&engine).await;
    let (cookie, csrf) = authed_with_csrf(&app, &pw).await;
    let edit = "/markets/mar_leg/edit";
    let (_, drawer, _) = get_authed(&app, &cookie, edit).await;
    let rev = zone_revision(&drawer);
    let form = format!("zone_shown=false&zone_on=true&zone_revision={rev}");
    let (body, _) = post_as(&app, &cookie, edit, format!("{}&{form}", edit_leg(&csrf, "bad", "2", "500"))).await;
    assert!(body.contains(r#"name="zone_on" value="true" checked"#), "validation lost the checked box");
    assert!(body.contains(r#"name="zone_shown" value="false""#));
    assert_eq!(zone_revision(&body), rev);
    assert!(!engine.read().await.zone_fallback.contains(&cid));
}

#[tokio::test]
async fn r2_zone_position_updates_the_warning_when_both_sides_are_selected() {
    let (app, pw) = test_app();
    let cookie = login(&app, &pw).await;
    for (query, warning) in [("side=0", false), ("side=0&sides=both", true)] {
        let (_, html, _) = get_authed(&app, &cookie, &format!("/markets/view/position?cid=0xabc&{query}")).await;
        assert_eq!(html.contains("This switch applies to both sides."), warning);
    }
}

#[tokio::test]
async fn zone_edit_toggles_the_market_but_an_unchanged_stale_form_does_not() {
    let (app, pw, engine, file) = app_with_leg(polyfarmer::types::OrderStatus::Idle);
    let cid = zone_market(&engine).await;
    let (cookie, csrf) = authed_with_csrf(&app, &pw).await;
    let edit = "/markets/mar_leg/edit";
    let zone_file = file.with_file_name("zone.json");
    for (fields, on, depth) in [
        ("zone_shown=false&zone_on=true", true, "500"),
        ("zone_shown=false", true, "501"),
        ("zone_shown=true", false, "500"),
    ] {
        let (_, before, _) = get_authed(&app, &cookie, edit).await;
        let revision = zone_revision(&before);
        let (_, trigger) = post_as(
            &app,
            &cookie,
            edit,
            format!("{}&{fields}&zone_revision={revision}", edit_leg(&csrf, "100", "2", depth)),
        )
        .await;
        assert!(trigger.unwrap_or_default().contains("pf-saved"));
        assert_eq!(engine.read().await.zone_fallback.contains(&cid), on);
        assert_eq!(polyfarmer::storage::load_zone_markets(&zone_file).unwrap().contains(&cid), on);
        let (_, drawer, _) = get_authed(&app, &cookie, edit).await;
        assert!(drawer.contains("Reward-zone fallback") && !drawer.contains("This switch applies to both sides."));
        assert_eq!(drawer.contains(r#"name="zone_on" value="true" checked"#), on);
        let (_, panel, _) = get_authed(&app, &cookie, &format!("/markets/view/position?cid={cid}")).await;
        assert_eq!(panel.contains(">zone</span>"), on);
    }
}

#[tokio::test]
async fn zone_remove_keeps_the_switch_until_the_last_side_leaves() {
    use polyfarmer::engine::zone_data::set_zone;
    let (app, pw, engine, file) = app_with_leg(polyfarmer::types::OrderStatus::Idle);
    let cid = zone_market(&engine).await;
    let zone_file = file.with_file_name("zone.json");
    {
        let mut s = engine.write().await;
        let mut other = s.configs[0].clone();
        (other.id, other.token_id, other.token_label) = ("other".into(), "321".into(), "No".into());
        s.configs.push(other);
        set_zone(&mut s, &cid, true).unwrap();
    }
    let (cookie, csrf) = authed_with_csrf(&app, &pw).await;
    for (id, on) in [("mar_leg", true), ("other", false)] {
        let (_, drawer, _) = get_authed(&app, &cookie, &format!("/markets/{id}/edit")).await;
        assert_eq!(drawer.contains("This switch applies to both sides."), on);
        let (_, trigger) = post_as(&app, &cookie, &format!("/markets/{id}/remove"), format!("csrf={csrf}")).await;
        assert!(trigger.is_none(), "{trigger:?}");
        assert_eq!(engine.read().await.zone_fallback.contains(&cid), on);
        assert_eq!(polyfarmer::storage::load_zone_markets(&zone_file).unwrap().contains(&cid), on);
    }
}

#[tokio::test]
async fn zone_remove_reports_a_failed_zone_write_even_though_the_leg_is_gone() {
    let (app, pw, engine, file) = app_with_leg(polyfarmer::types::OrderStatus::Idle);
    let cid = zone_market(&engine).await;
    engine.write().await.zone_fallback.insert(cid);
    std::fs::create_dir(file.with_file_name("zone.json")).unwrap();
    let (_, trigger) = post_remove(&app, &pw).await;
    assert!(trigger.unwrap_or_default().contains("zone.json"));
    assert!(engine.read().await.configs.is_empty());
}

/// The market page's "You're farming this" panel has the Markets table's
/// statuses and actions, shows without a running engine, and each action
/// answers with the panel when sent from it (and the table otherwise).
#[tokio::test]
async fn the_market_page_panel_pauses_resumes_and_removes_legs() {
    use polyfarmer::types::OrderStatus;
    let (app, pw, engine, markets_file) = app_with_leg(OrderStatus::Idle);
    let cookie = login(&app, &pw).await;
    let (_, page, rotated) = get_authed(&app, &cookie, "/markets").await;
    let cookie = rotated.unwrap_or(cookie);
    let csrf = extract_csrf(&page);

    let (status, panel, _) = get_authed(&app, &cookie, "/markets/view/position?cid=0xabc").await;
    assert_eq!(status, StatusCode::OK);
    assert!(panel.contains("You're farming this") && panel.contains(r#"data-farmed="123""#), "{panel}");
    assert!(panel.contains(">Waiting<") && panel.contains("$100.00"), "same status and size as Markets: {panel}");
    for id in ["pos-mar_leg-toggle", "pos-mar_leg-edit", "pos-mar_leg-remove"] {
        assert!(panel.contains(&format!(r#"id="{id}""#)), "{id}: {panel}");
    }
    assert!(panel.contains(r#"&#34;view&#34;:&#34;0xabc&#34;"#) && panel.contains(r##"hx-target="#your-position""##));
    assert!(panel.contains(r#"data-confirm-label="Remove""#) && !panel.contains("pos-mar_leg-extend"));
    let (_, other, _) = get_authed(&app, &cookie, "/markets/view/position?cid=0xother").await;
    assert!(!other.contains("You're farming this"), "not farmed here: nothing shown");

    // Pause from the panel: the panel comes back, now offering Resume.
    let (body, _) = post_as(&app, &cookie, "/markets/mar_leg/pause", format!("csrf={csrf}&view=0xabc")).await;
    assert!(body.contains("You're farming this") && body.contains(r#"title="Resume""#) && !body.contains("<table"));
    assert!(engine.read().await.configs[0].paused);
    assert!(std::fs::read_to_string(&markets_file).unwrap().contains(r#""paused": true"#));
    // The same action from the Markets page still answers with the table.
    let (body, _) = post_as(&app, &cookie, "/markets/mar_leg/resume", format!("csrf={csrf}")).await;
    assert!(body.contains("<table") && !body.contains("You're farming this"));
    assert!(!engine.read().await.configs[0].paused);
    // A bad token changes nothing and says why, in the panel.
    let (body, trigger) = post_as(&app, &cookie, "/markets/mar_leg/pause", "csrf=wrong&view=0xabc".into()).await;
    assert!(body.contains("You're farming this") && trigger.unwrap_or_default().contains("Invalid session"));
    assert!(!engine.read().await.configs[0].paused);

    // Remove from the panel: the leg is gone and the panel empties.
    let (body, trigger) = post_as(&app, &cookie, "/markets/mar_leg/remove", format!("csrf={csrf}&view=0xabc")).await;
    assert!(!body.contains("You're farming this") && trigger.is_none(), "{body}");
    assert!(engine.read().await.configs.is_empty());
}

/// An expired leg says so (not "waiting") and offers Extend, which opens the
/// edit drawer on Expires.
#[tokio::test]
async fn an_expired_leg_offers_extend_on_the_market_page() {
    use polyfarmer::types::OrderStatus;
    let (app, pw, engine, _) = app_with_leg(OrderStatus::Idle);
    engine.write().await.configs[0].expires_at = chrono::Utc::now() - chrono::Duration::hours(1);
    let cookie = login(&app, &pw).await;
    let (_, panel, _) = get_authed(&app, &cookie, "/markets/view/position?cid=0xabc").await;
    assert!(panel.contains(">Expired<") && !panel.contains("waiting for conditions"), "{panel}");
    assert!(panel.contains(r#"id="pos-mar_leg-extend""#) && panel.contains("/markets/mar_leg/edit?focus=expires"));
    let (_, drawer, _) = get_authed(&app, &cookie, "/markets/mar_leg/edit?focus=expires").await;
    assert!(drawer.contains(r#"id="e-exp" name="expires_in" data-autofocus"#), "{drawer}");
    let (_, drawer, _) = get_authed(&app, &cookie, "/markets/mar_leg/edit").await;
    assert!(!drawer.contains("data-autofocus"));
}

/// A two-leg market's panel pauses and resumes both legs together and stays
/// the panel; the action values are JSON-encoded, whatever the stored id.
#[tokio::test]
async fn the_market_page_panel_pauses_and_resumes_both_legs() {
    use polyfarmer::types::OrderStatus;
    let (app, pw, engine, _) = app_with_leg(OrderStatus::Idle);
    {
        let mut s = engine.write().await;
        let mut no = s.configs[0].clone();
        (no.id, no.token_id, no.token_label) = ("mar_leg_no".into(), "456".into(), "No".into());
        s.configs.push(no);
        s.order_status.insert("mar_leg_no".into(), OrderStatus::Idle);
    }
    let cookie = login(&app, &pw).await;
    let (_, page, rotated) = get_authed(&app, &cookie, "/markets").await;
    let cookie = rotated.unwrap_or(cookie);
    let csrf = extract_csrf(&page);
    let (_, panel, _) = get_authed(&app, &cookie, "/markets/view/position?cid=0xabc").await;
    assert!(panel.contains(r#"data-farmed="123,456""#) && panel.contains("Pause both"), "{panel}");
    assert!(
        panel.contains(r#"hx-vals="{&#34;csrf&#34;:"#) && panel.contains(r#"&#34;view&#34;:&#34;0xabc&#34;}""#),
        "{panel}"
    );

    let (body, _) = post_as(&app, &cookie, "/markets/group/0xabc/pause", format!("csrf={csrf}&view=0xabc")).await;
    assert!(body.contains("You're farming this") && body.contains("Resume both") && !body.contains("<table"));
    assert!(engine.read().await.configs.iter().all(|c| c.paused));
    let (body, _) = post_as(&app, &cookie, "/markets/group/0xabc/resume", format!("csrf={csrf}&view=0xabc")).await;
    assert!(body.contains("Pause both") && engine.read().await.configs.iter().all(|c| !c.paused));

    // A stored id with a quote can't break out of the JSON.
    engine.write().await.configs.iter_mut().for_each(|c| c.condition_id = r#"0x"evil":"1"#.into());
    let (_, panel, _) = get_authed(&app, &cookie, "/markets/view/position?cid=0x%22evil%22:%221").await;
    assert!(panel.contains(r#"&#34;view&#34;:&#34;0x\&#34;evil\&#34;:\&#34;1&#34;"#), "{panel}");
}

/// The market page's Trades and Top holders panels are login-only fragments,
/// and a bad market link answers with a message, not an error page, without
/// any request to Polymarket.
#[tokio::test]
async fn market_trades_and_holders_need_a_login_and_handle_bad_links() {
    let (app, pw) = test_app();
    for path in ["/markets/view/trades?slug=x&min=1000", "/markets/view/holders?slug=x"] {
        let res = app.clone().oneshot(Request::builder().uri(path).body(Body::empty()).unwrap()).await.unwrap();
        assert!(res.status().is_redirection(), "{path}: got {}", res.status());
        assert_eq!(res.headers().get(header::LOCATION).unwrap(), "/login", "{path}");
    }
    let cookie = login(&app, &pw).await;
    // Empty slug: refused before any network call. An unknown size filter
    // falls back to the default, so it can't be passed through to the API.
    let (status, trades, _) = get_authed(&app, &cookie, "/markets/view/trades?slug=&min=7").await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        trades.contains("doesn&#39;t look like a Polymarket market link") || trades.contains("doesn't look like"),
        "{trades}"
    );
    let (status, holders, _) = get_authed(&app, &cookie, "/markets/view/holders?slug=").await;
    assert_eq!(status, StatusCode::OK);
    assert!(holders.contains("look like a Polymarket market link"), "{holders}");
    let (status, _, _) = get_authed(&app, &cookie, "/markets/view/trades?slug=&min=notanumber").await;
    assert!(status.is_client_error(), "a non-numeric filter is rejected: {status}");
}

/// A leg the engine paused for lack of funds shows "No balance" in the Markets
/// table and on the market page, and resuming it clears that (and its retry clock).
#[tokio::test]
async fn a_leg_paused_for_low_balance_says_so_until_resumed() {
    use polyfarmer::types::OrderStatus;
    let (app, pw, engine, _) = app_with_leg(OrderStatus::Idle);
    {
        let mut s = engine.write().await;
        s.configs[0].paused = true;
        s.low_balance_paused.insert("mar_leg".into());
        s.low_balance_since.insert("mar_leg".into(), std::time::Instant::now());
    }
    let cookie = login(&app, &pw).await;
    let (_, page, rotated) = get_authed(&app, &cookie, "/markets").await;
    let cookie = rotated.unwrap_or(cookie);
    let csrf = extract_csrf(&page);
    let (_, table, _) = get_authed(&app, &cookie, "/markets/table").await;
    assert!(table.contains(">No balance<") && table.contains("enough balance"), "{table}");
    let (_, panel, _) = get_authed(&app, &cookie, "/markets/view/position?cid=0xabc").await;
    assert!(panel.contains(">No balance<"), "{panel}");

    let (body, _) = post_as(&app, &cookie, "/markets/mar_leg/resume", format!("csrf={csrf}")).await;
    assert!(!body.contains("No balance"), "{body}");
    let s = engine.read().await;
    assert!(!s.configs[0].paused && s.low_balance_paused.is_empty() && s.low_balance_since.is_empty());
}

/// Pausing from the dashboard cancels whatever the leg holds at that moment:
/// a live order is claimed for cancelling, and a placement still in flight is
/// called off, keeping the leg until its BUY is answered (what it gets back is
/// then cancelled), never left as is.
#[tokio::test]
async fn pausing_claims_the_order_the_leg_holds_now() {
    use polyfarmer::types::OrderStatus;
    use rust_decimal_macros::dec;
    for (start, expect_cancelling) in [
        (OrderStatus::Live { order_id: "ord-now".into(), price: dec!(0.3) }, true),
        (OrderStatus::Placing { price: dec!(0.3) }, false),
    ] {
        let (app, pw, engine, _) = app_with_leg(start);
        let cookie = login(&app, &pw).await;
        let (_, page, rotated) = get_authed(&app, &cookie, "/markets").await;
        let cookie = rotated.unwrap_or(cookie);
        let csrf = extract_csrf(&page);
        post_as(&app, &cookie, "/markets/mar_leg/pause", format!("csrf={csrf}")).await;
        let s = engine.read().await;
        assert!(s.configs[0].paused);
        match s.order_status.get("mar_leg") {
            Some(OrderStatus::Cancelling { order_id, .. }) => assert!(expect_cancelling && order_id == "ord-now"),
            Some(OrderStatus::Placing { .. }) => assert!(!expect_cancelling, "kept until its BUY is answered"),
            other => panic!("unexpected status {other:?}"),
        }
    }
}

type Engine = Arc<tokio::sync::RwLock<polyfarmer::engine::ws_manager::AppState>>;
type RaceTask = Arc<std::sync::Mutex<Option<tokio::task::JoinHandle<()>>>>;
type Race = std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>;

/// Make the dashboard's first markets.json write race `race` (another change
/// that saves markets.json): the write starts it and gives it up to 200 ms to
/// finish before writing. A dashboard that writes after releasing the engine
/// lock lets `race` save first and then overwrites it with an older list; one
/// that writes under the lock makes `race` wait, so its save lands last.
/// Returns the slot holding the race's task, for the test to await.
async fn race_first_markets_write(engine: &Engine, race: Race) -> RaceTask {
    let pending = std::sync::Mutex::new(Some(race));
    let task: RaceTask = Arc::new(std::sync::Mutex::new(None));
    let slot = Arc::clone(&task);
    let writer: polyfarmer::storage::MarketsWriter =
        Arc::new(move |path: &std::path::Path, configs: &[polyfarmer::types::MarketConfig]| {
            // Taken in its own statement so the lock is released at once: in
            // an `if let` it would be held for the whole block, and a racing
            // dashboard write would wait on it here.
            let race = pending.lock().unwrap().take();
            if let Some(race) = race {
                let (done_tx, done_rx) = std::sync::mpsc::channel();
                let handle = tokio::runtime::Handle::current().spawn(async move {
                    race.await;
                    let _ = done_tx.send(());
                });
                *slot.lock().unwrap() = Some(handle);
                // Blocks the test's own thread, not the runtime's workers
                // (multi-thread test), so `race` keeps running meanwhile.
                let _ = done_rx.recv_timeout(std::time::Duration::from_millis(200));
            }
            polyfarmer::storage::save_markets(path, configs)
        });
    engine.write().await.markets_writer = writer;
    task
}

/// An engine auto-pause of `id`, which must save: decided (the leg paused in
/// memory under the lock, as `pairing::decide` does), then saved by the runner.
fn engine_auto_pause(engine: &Engine, id: &'static str) -> Race {
    let engine = Arc::clone(engine);
    Box::pin(async move {
        engine.write().await.configs.iter_mut().filter(|c| c.id == id).for_each(|c| c.paused = true);
        let saved = polyfarmer::engine::placer::auto_pause(&engine, id).await;
        assert!(matches!(saved, Some((_, Ok(())))), "auto-pause saved");
    })
}

/// Await the race, then check markets.json holds exactly what is in memory.
async fn finish_race_and_check_disk(
    task: RaceTask,
    engine: &Engine,
    markets_file: &std::path::Path,
) -> Vec<polyfarmer::types::MarketConfig> {
    let handle = task.lock().unwrap().take().expect("the dashboard wrote markets.json");
    handle.await.unwrap();
    let memory = serde_json::to_value(&engine.read().await.configs).unwrap();
    let raw = std::fs::read_to_string(markets_file).unwrap();
    let disk: serde_json::Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(disk, memory, "markets.json must match memory");
    serde_json::from_value(disk).unwrap()
}

/// A second, running leg on another market.
async fn add_other_leg(engine: &Engine) {
    let mut s = engine.write().await;
    let mut other = s.configs[0].clone();
    other.id = "mar_other".into();
    other.condition_id = "0xdef".into();
    other.token_id = "456".into();
    other.paused = false;
    s.configs.push(other);
    s.order_status.insert("mar_other".into(), polyfarmer::types::OrderStatus::Idle);
}

/// Pause both is one step: by the time the engine can act again (here, right
/// after the first save), every leg of the market is paused and the live order
/// is already claimed for cancelling, so the engine can't place for the other
/// leg while the first leg's cancel waits on Polymarket.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pause_both_stops_every_leg_before_the_engine_can_act() {
    use polyfarmer::types::OrderStatus;
    use rust_decimal_macros::dec;
    let live = OrderStatus::Live { order_id: "ord-yes".into(), price: dec!(0.3) };
    let (app, pw, engine, markets_file) = app_with_leg(live);
    {
        let mut s = engine.write().await;
        let mut no = s.configs[0].clone();
        no.id = "mar_no".into();
        no.token_id = "456".into();
        no.token_label = "No".into();
        s.configs.push(no);
        s.order_status.insert("mar_no".into(), OrderStatus::Idle);
    }
    let (cookie, csrf) = authed_with_csrf(&app, &pw).await;
    let quote_pass: Race = {
        let engine = Arc::clone(&engine);
        Box::pin(async move {
            let mut s = engine.write().await;
            let claimed = matches!(s.order_status.get("mar_leg"), Some(OrderStatus::Cancelling { .. }));
            let placed =
                polyfarmer::engine::placer::begin_place(&mut s, "mar_no", dec!(0.3), tokio::time::Instant::now());
            assert!(claimed && placed.is_none(), "claimed: {claimed}, placed for the other leg: {placed:?}");
        })
    };
    let task = race_first_markets_write(&engine, quote_pass).await;

    let (status, _) = post_form(&app, &cookie, "/markets/group/0xabc/pause", format!("csrf={csrf}")).await;
    assert_eq!(status, StatusCode::OK);

    let saved = finish_race_and_check_disk(task, &engine, &markets_file).await;
    assert!(saved.iter().all(|c| c.paused), "both legs paused: {saved:?}");
}

/// If saving fails, Pause both and Resume both change neither leg.
#[tokio::test]
async fn a_failed_save_changes_neither_leg_of_a_group() {
    use polyfarmer::types::OrderStatus;
    use rust_decimal_macros::dec;
    let live = OrderStatus::Live { order_id: "ord-yes".into(), price: dec!(0.3) };
    let (app, pw, engine, markets_file) = app_with_leg(live.clone());
    {
        let mut s = engine.write().await;
        let mut no = s.configs[0].clone();
        no.id = "mar_no".into();
        no.token_id = "456".into();
        s.configs.push(no);
        s.order_status.insert("mar_no".into(), OrderStatus::Idle);
        // A directory where the file should be: every save fails.
        std::fs::create_dir_all(markets_file.with_extension("dir")).unwrap();
        s.markets_file = markets_file.with_extension("dir");
    }
    let (cookie, csrf) = authed_with_csrf(&app, &pw).await;
    let (_, body) = post_form(&app, &cookie, "/markets/group/0xabc/pause", format!("csrf={csrf}")).await;
    assert!(body.contains("Failed to save"), "{body}");
    {
        let s = engine.read().await;
        assert!(s.configs.iter().all(|c| c.paused), "both stay paused");
        assert!(
            matches!(s.order_status.get("mar_leg"), Some(OrderStatus::Cancelling { order_id, .. }) if order_id == "ord-yes"),
            "its order claimed for cancelling: {:?}",
            s.order_status.get("mar_leg")
        );
    }
    {
        let mut s = engine.write().await;
        s.configs.iter_mut().for_each(|c| c.paused = true);
    }
    let (_, body) = post_form(&app, &cookie, "/markets/group/0xabc/resume", format!("csrf={csrf}")).await;
    assert!(body.contains("Failed to save"), "{body}");
    assert!(engine.read().await.configs.iter().all(|c| c.paused), "neither resumed");
}

/// A row's Pause whose save fails once its order's cancel went out leaves the
/// leg paused. The error says so after the save failure, in memory only, and
/// names the cancel not confirmed yet (no engine runs here).
#[tokio::test]
async fn a_failed_pause_save_says_the_leg_stays_paused_in_memory() {
    use polyfarmer::types::OrderStatus;
    use rust_decimal_macros::dec;
    let (app, pw, engine, markets_file) =
        app_with_leg(OrderStatus::Live { order_id: "ord-yes".into(), price: dec!(0.3) });
    {
        let mut s = engine.write().await;
        // A directory where the file should be: every save fails.
        std::fs::create_dir_all(markets_file.with_extension("dir")).unwrap();
        s.markets_file = markets_file.with_extension("dir");
    }
    let (cookie, csrf) = authed_with_csrf(&app, &pw).await;
    let (status, body) = post_form(&app, &cookie, "/markets/mar_leg/pause", format!("csrf={csrf}")).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("Failed to save"), "{body}");
    assert!(body.contains("1 leg is paused now, but this wasn"), "{body}");
    assert!(body.contains("1 cancel still being confirmed"), "{body}");
    assert!(engine.read().await.configs[0].paused);
}

/// A group Pause whose save fails counts every leg of it still being
/// cancelled, one an earlier action claimed included: that order may still
/// rest. It isn't cancelled twice.
#[tokio::test]
async fn a_failed_group_pause_save_counts_a_cancel_claimed_before_it() {
    use polyfarmer::types::OrderStatus;
    use rust_decimal_macros::dec;
    let (app, pw, engine, markets_file) =
        app_with_leg(OrderStatus::Live { order_id: "ord-yes".into(), price: dec!(0.3) });
    let earlier = OrderStatus::Cancelling { order_id: "ord-no".into(), since: std::time::Instant::now() };
    {
        let mut s = engine.write().await;
        let mut no = s.configs[0].clone();
        no.id = "mar_no".into();
        no.token_id = "456".into();
        s.configs.push(no);
        s.order_status.insert("mar_no".into(), earlier.clone());
        std::fs::create_dir_all(markets_file.with_extension("dir")).unwrap();
        s.markets_file = markets_file.with_extension("dir");
    }
    let (cookie, csrf) = authed_with_csrf(&app, &pw).await;
    let (_, body) = post_form(&app, &cookie, "/markets/group/0xabc/pause", format!("csrf={csrf}")).await;
    assert!(body.contains("2 legs are paused now, but this wasn"), "{body}");
    assert!(body.contains("2 cancels still being confirmed"), "{body}");
    let s = engine.read().await;
    assert!(s.configs.iter().all(|c| c.paused));
    assert_eq!(s.order_status.get("mar_no"), Some(&earlier), "its claim left as it was");
}

/// Two legs of a market sharing an id (ids are random, so a clash is rare but
/// not ruled out) are listed twice: a failed save of Resume both still leaves
/// every leg with that id paused.
#[tokio::test]
async fn a_failed_save_undoes_a_group_resume_of_a_repeated_id() {
    use polyfarmer::types::OrderStatus;
    let (app, pw, engine, markets_file) = app_with_leg(OrderStatus::Idle);
    {
        let mut s = engine.write().await;
        s.configs[0].paused = true;
        let mut twin = s.configs[0].clone();
        twin.token_id = "456".into();
        s.configs.push(twin);
        // A directory where the file should be: every save fails.
        std::fs::create_dir_all(markets_file.with_extension("dir")).unwrap();
        s.markets_file = markets_file.with_extension("dir");
    }
    let (cookie, csrf) = authed_with_csrf(&app, &pw).await;
    let (_, body) = post_form(&app, &cookie, "/markets/group/0xabc/resume", format!("csrf={csrf}")).await;
    assert!(body.contains("Failed to save"), "{body}");
    let s = engine.read().await;
    assert_eq!(s.configs.len(), 2);
    assert!(s.configs.iter().all(|c| c.id == "mar_leg" && c.paused), "every leg still paused: {:?}", s.configs);
}

/// Pause both settles what each leg holds, even a leg that was already paused:
/// its live order is claimed for cancelling, and a placement still in flight
/// on the other leg is called off, with nothing to cancel yet.
#[tokio::test]
async fn pause_both_claims_a_paused_legs_order_and_frees_a_placement() {
    use polyfarmer::types::OrderStatus;
    use rust_decimal_macros::dec;
    let (app, pw, engine, _) = app_with_leg(OrderStatus::Live { order_id: "ord-yes".into(), price: dec!(0.3) });
    {
        let mut s = engine.write().await;
        s.configs[0].paused = true;
        let mut no = s.configs[0].clone();
        no.id = "mar_no".into();
        no.token_id = "456".into();
        no.paused = false;
        s.configs.push(no);
        s.order_status.insert("mar_no".into(), OrderStatus::Placing { price: dec!(0.3) });
    }
    let (cookie, csrf) = authed_with_csrf(&app, &pw).await;
    let (status, body) = post_form(&app, &cookie, "/markets/group/0xabc/pause", format!("csrf={csrf}")).await;
    assert_eq!(status, StatusCode::OK);
    assert!(!body.contains("Failed to save"), "{body}");
    let s = engine.read().await;
    assert!(s.configs.iter().all(|c| c.paused), "both paused");
    assert!(
        matches!(s.order_status.get("mar_leg"), Some(OrderStatus::Cancelling { order_id, .. }) if order_id == "ord-yes"),
        "already-paused leg's order claimed: {:?}",
        s.order_status.get("mar_leg")
    );
    assert_eq!(
        s.order_status.get("mar_no"),
        Some(&OrderStatus::Placing { price: dec!(0.3) }),
        "placement called off, nothing claimed"
    );
}

/// A dashboard pause and an engine auto-pause of another leg at the same
/// moment: both pauses end up in markets.json, not just the dashboard's.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dashboard_pause_keeps_an_engine_auto_pause_that_saved_meanwhile() {
    let (app, pw, engine, markets_file) = app_with_leg(polyfarmer::types::OrderStatus::Idle);
    add_other_leg(&engine).await;
    let (cookie, csrf) = authed_with_csrf(&app, &pw).await;
    let task = race_first_markets_write(&engine, engine_auto_pause(&engine, "mar_other")).await;

    let (status, _) = post_form(&app, &cookie, "/markets/mar_leg/pause", format!("csrf={csrf}")).await;
    assert_eq!(status, StatusCode::OK);

    let saved = finish_race_and_check_disk(task, &engine, &markets_file).await;
    assert!(saved.iter().all(|c| c.paused), "both legs paused on disk: {saved:?}");
}

/// Resuming a leg whose auto-pause the engine has decided (paused in memory)
/// but not yet carried out: the Resume saves first, so it stands. The engine's
/// save of the auto-pause, right after it, changes nothing, and markets.json
/// says what memory says.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dashboard_resume_is_not_undone_by_an_engine_auto_pause_decided_before_it() {
    let (app, pw, engine, markets_file) = app_with_leg(polyfarmer::types::OrderStatus::Idle);
    engine.write().await.configs[0].paused = true;
    let (cookie, csrf) = authed_with_csrf(&app, &pw).await;
    let auto_pause: Race = {
        let engine = Arc::clone(&engine);
        Box::pin(async move {
            let saved = polyfarmer::engine::placer::auto_pause(&engine, "mar_leg").await;
            assert!(saved.is_none(), "the auto-pause was saved over the Resume");
        })
    };
    let task = race_first_markets_write(&engine, auto_pause).await;

    let (status, _) = post_form(&app, &cookie, "/markets/mar_leg/resume", format!("csrf={csrf}")).await;
    assert_eq!(status, StatusCode::OK);

    let saved = finish_race_and_check_disk(task, &engine, &markets_file).await;
    assert!(!saved[0].paused, "the Resume stands: {saved:?}");
}

/// An edit and an engine auto-pause of another leg at the same moment: both
/// changes end up in markets.json.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dashboard_edit_keeps_an_engine_auto_pause_that_saved_meanwhile() {
    let (app, pw, engine, markets_file, state) = app_state_with_leg(polyfarmer::types::OrderStatus::Idle);
    seed_book_and_min(&state, "123", rust_decimal_macros::dec!(0.40), rust_decimal_macros::dec!(5)).await;
    add_other_leg(&engine).await;
    let (cookie, csrf) = authed_with_csrf(&app, &pw).await;
    let task = race_first_markets_write(&engine, engine_auto_pause(&engine, "mar_other")).await;

    let body =
        format!("csrf={csrf}&order_size=60&distance_cents=2&min_depth_usd=500&max_volatility_cents=&expires_in=keep");
    let (status, out) = post_form(&app, &cookie, "/markets/mar_leg/edit", body).await;
    assert_eq!(status, StatusCode::OK, "{out}");

    let saved = finish_race_and_check_disk(task, &engine, &markets_file).await;
    let leg = saved.iter().find(|c| c.id == "mar_leg").unwrap();
    let other = saved.iter().find(|c| c.id == "mar_other").unwrap();
    assert_eq!(leg.order_size, rust_decimal_macros::dec!(60), "edit saved");
    assert!(other.paused, "auto-pause saved: {saved:?}");
}

/// A pause and a remove of another leg at the same moment, both from the
/// dashboard: the removed leg doesn't come back in markets.json.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dashboard_pause_does_not_bring_back_a_leg_removed_meanwhile() {
    let (app, pw, engine, markets_file) = app_with_leg(polyfarmer::types::OrderStatus::Idle);
    add_other_leg(&engine).await;
    let (cookie, csrf) = authed_with_csrf(&app, &pw).await;
    let remove: Race = {
        let (app, cookie, csrf) = (app.clone(), cookie.clone(), csrf.clone());
        Box::pin(async move {
            let (status, _) = post_form(&app, &cookie, "/markets/mar_other/remove", format!("csrf={csrf}")).await;
            assert_eq!(status, StatusCode::OK);
        })
    };
    let task = race_first_markets_write(&engine, remove).await;

    let (status, _) = post_form(&app, &cookie, "/markets/mar_leg/pause", format!("csrf={csrf}")).await;
    assert_eq!(status, StatusCode::OK);

    let saved = finish_race_and_check_disk(task, &engine, &markets_file).await;
    assert_eq!(saved.len(), 1, "removed leg stays gone: {saved:?}");
    assert!(saved[0].id == "mar_leg" && saved[0].paused, "{saved:?}");
}

// ── Legs loaded paused because a value is invalid ──────────────────────────────

/// The error toast a dashboard action answered with, if any.
fn error_toast(trigger: Option<String>) -> String {
    let Some(trigger) = trigger else { return String::new() };
    let event: serde_json::Value = serde_json::from_str(&trigger).unwrap();
    event["pf-error"].as_str().unwrap_or_default().to_string()
}

/// A leg loaded paused with an invalid value (here a distance of 0) can't be
/// resumed until it is fixed: Resume says why and changes nothing, alone or
/// with its market's other leg. Once Edit saves valid values, it resumes.
#[tokio::test]
async fn an_invalid_leg_cannot_resume_until_an_edit_fixes_it() {
    use polyfarmer::types::OrderStatus;
    use rust_decimal_macros::dec;
    let (app, pw, engine, markets_file, state) = app_state_with_leg(OrderStatus::Idle);
    seed_book_and_min(&state, "123", dec!(0.40), dec!(5)).await;
    {
        let mut s = engine.write().await;
        let leg = &mut s.configs[0];
        leg.distance = dec!(0);
        leg.paused = true;
        let mut other = leg.clone();
        other.id = "mar_other".into();
        other.token_id = "456".into();
        other.token_label = "No".into();
        other.distance = dec!(0.02);
        s.configs.push(other);
    }
    let (cookie, csrf) = authed_with_csrf(&app, &pw).await;

    // Listed and paused; the table renders even with a zero tick and distance.
    engine.write().await.configs[0].tick_size = dec!(0);
    let (status, table, _) = get_authed(&app, &cookie, "/markets/table").await;
    assert_eq!(status, StatusCode::OK);
    assert!(table.contains("Will the test pass?") && table.contains("Paused"), "{table}");
    {
        let mut s = engine.write().await;
        s.configs[0].tick_size = dec!(0.01);
        polyfarmer::storage::save_markets(&markets_file, &s.configs).unwrap();
    }
    let before = std::fs::read_to_string(&markets_file).unwrap();

    for uri in ["/markets/mar_leg/resume", "/markets/group/0xabc/resume"] {
        let (_, trigger) = post_as(&app, &cookie, uri, format!("csrf={csrf}")).await;
        assert_eq!(
            error_toast(trigger),
            "Can't resume Will the test pass? (Yes): distance must be > 0, got 0. Fix it in Edit, or remove it.",
            "{uri}"
        );
        let s = engine.read().await;
        assert!(s.configs.iter().all(|c| c.paused), "{uri}: nothing resumed");
        drop(s);
        assert_eq!(std::fs::read_to_string(&markets_file).unwrap(), before, "{uri}: nothing saved");
    }

    let edit =
        format!("csrf={csrf}&order_size=100&distance_cents=2&min_depth_usd=500&max_volatility_cents=&expires_in=keep");
    let (status, _) = post_form(&app, &cookie, "/markets/mar_leg/edit", edit).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(leg_of(&*engine.read().await, "mar_leg").distance, dec!(0.02));

    let (_, trigger) = post_as(&app, &cookie, "/markets/mar_leg/resume", format!("csrf={csrf}")).await;
    assert_eq!(error_toast(trigger), "", "resumed without an error");
    assert!(!leg_of(&*engine.read().await, "mar_leg").paused);
    let saved: Vec<polyfarmer::types::MarketConfig> =
        serde_json::from_str(&std::fs::read_to_string(&markets_file).unwrap()).unwrap();
    let saved_leg = saved.iter().find(|c| c.id == "mar_leg").unwrap();
    assert!(!saved_leg.paused && saved_leg.distance == dec!(0.02), "{saved_leg:?}");
}

/// A leg without a token id can't trade at all, and Edit can't give it one:
/// Resume and Edit both say to remove it (Edit before looking anything up on
/// Polymarket for token ""), and Remove works.
#[tokio::test]
async fn a_leg_without_a_token_id_can_only_be_removed() {
    use polyfarmer::types::OrderStatus;
    let (app, pw, engine, _) = app_with_leg(OrderStatus::Idle);
    {
        let mut s = engine.write().await;
        s.configs[0].token_id = String::new();
        s.configs[0].paused = true;
    }
    let (cookie, csrf) = authed_with_csrf(&app, &pw).await;
    let (_, trigger) = post_as(&app, &cookie, "/markets/mar_leg/resume", format!("csrf={csrf}")).await;
    assert_eq!(
        error_toast(trigger),
        "Can't resume Will the test pass? (Yes): token_id is empty. Remove it and add the market again."
    );
    assert!(engine.read().await.configs[0].paused);

    // Setting an auto-pause limit would read the token's best bid first.
    let edit =
        format!("csrf={csrf}&order_size=100&distance_cents=2&min_depth_usd=500&max_volatility_cents=5&expires_in=keep");
    let (status, out) = post_form(&app, &cookie, "/markets/mar_leg/edit", edit).await;
    assert_eq!(status, StatusCode::OK);
    assert!(out.contains("Remove it and add the market again."), "{out}");
    let s = engine.read().await;
    assert!(s.configs[0].paused && s.configs[0].max_volatility.is_none(), "edit refused");
    drop(s);

    let (_, trigger) = post_as(&app, &cookie, "/markets/mar_leg/remove", format!("csrf={csrf}")).await;
    assert_eq!(error_toast(trigger), "");
    assert!(engine.read().await.configs.is_empty());
}

/// A saved size above the dashboard's cap can't resume; an Edit to a size the
/// form accepts fixes it, after which the leg resumes.
#[tokio::test]
async fn a_leg_above_the_size_cap_resumes_only_after_edit() {
    use polyfarmer::types::OrderStatus;
    use rust_decimal_macros::dec;
    let (app, pw, engine, _, state) = app_state_with_leg(OrderStatus::Idle);
    seed_book_and_min(&state, "123", dec!(0.40), dec!(5)).await;
    {
        let mut s = engine.write().await;
        s.configs[0].order_size = dec!(10000000000000000000000000000);
        s.configs[0].paused = true;
    }
    let (cookie, csrf) = authed_with_csrf(&app, &pw).await;

    let (_, trigger) = post_as(&app, &cookie, "/markets/mar_leg/resume", format!("csrf={csrf}")).await;
    assert_eq!(
        error_toast(trigger),
        "Can't resume Will the test pass? (Yes): order_size must be at most 1000000, got \
         10000000000000000000000000000. Fix it in Edit, or remove it."
    );
    assert!(leg_of(&*engine.read().await, "mar_leg").paused, "not resumed");

    let (status, out) = post_form(&app, &cookie, "/markets/mar_leg/edit", edit_leg(&csrf, "100", "2", "500")).await;
    assert_eq!(status, StatusCode::OK, "{out}");
    assert_eq!(leg_of(&*engine.read().await, "mar_leg").order_size, dec!(100));

    let (_, trigger) = post_as(&app, &cookie, "/markets/mar_leg/resume", format!("csrf={csrf}")).await;
    assert_eq!(error_toast(trigger), "", "resumed without an error");
    assert!(!leg_of(&*engine.read().await, "mar_leg").paused);
}

/// A saved tick finer than Polymarket's finest can't resume, and Edit, which
/// has no tick field, saves nothing: the leg can only be added again.
#[tokio::test]
async fn a_leg_below_the_finest_tick_can_only_be_removed() {
    use polyfarmer::types::OrderStatus;
    use rust_decimal_macros::dec;
    let (app, pw, engine, _, state) = app_state_with_leg(OrderStatus::Idle);
    seed_book_and_min(&state, "123", dec!(0.40), dec!(5)).await;
    {
        let mut s = engine.write().await;
        s.configs[0].tick_size = dec!(0.000000000000000000000001);
        s.configs[0].paused = true;
    }
    let (cookie, csrf) = authed_with_csrf(&app, &pw).await;

    let (_, trigger) = post_as(&app, &cookie, "/markets/mar_leg/resume", format!("csrf={csrf}")).await;
    assert_eq!(
        error_toast(trigger),
        "Can't resume Will the test pass? (Yes): tick_size must be at least 0.0001, got \
         0.000000000000000000000001. Remove it and add the market again."
    );

    let (status, out) = post_form(&app, &cookie, "/markets/mar_leg/edit", edit_leg(&csrf, "60", "2", "500")).await;
    assert_eq!(status, StatusCode::OK);
    assert!(out.contains("tick_size must be at least 0.0001"), "{out}");
    let s = engine.read().await;
    assert!(s.configs[0].paused && s.configs[0].order_size == dec!(100), "edit refused, nothing changed");
}

/// A saved distance above the dashboard's cap can't resume; an Edit to a
/// distance the form accepts fixes it, after which the leg resumes.
#[tokio::test]
async fn a_leg_above_the_distance_cap_resumes_only_after_edit() {
    use polyfarmer::types::OrderStatus;
    use rust_decimal_macros::dec;
    let (app, pw, engine, _, state) = app_state_with_leg(OrderStatus::Idle);
    seed_book_and_min(&state, "123", dec!(0.40), dec!(5)).await;
    {
        let mut s = engine.write().await;
        s.configs[0].distance = dec!(100000000000000000000000000);
        s.configs[0].paused = true;
    }
    let (cookie, csrf) = authed_with_csrf(&app, &pw).await;

    let (_, trigger) = post_as(&app, &cookie, "/markets/mar_leg/resume", format!("csrf={csrf}")).await;
    assert_eq!(
        error_toast(trigger),
        "Can't resume Will the test pass? (Yes): distance must be at most 0.5, got 100000000000000000000000000. Fix \
         it in Edit, or remove it."
    );
    assert!(leg_of(&*engine.read().await, "mar_leg").paused, "not resumed");

    let (status, out) = post_form(&app, &cookie, "/markets/mar_leg/edit", edit_leg(&csrf, "100", "2", "500")).await;
    assert_eq!(status, StatusCode::OK, "{out}");
    assert_eq!(leg_of(&*engine.read().await, "mar_leg").distance, dec!(0.02));

    let (_, trigger) = post_as(&app, &cookie, "/markets/mar_leg/resume", format!("csrf={csrf}")).await;
    assert_eq!(error_toast(trigger), "", "resumed without an error");
    assert!(!leg_of(&*engine.read().await, "mar_leg").paused);
}

/// A saved tick coarser than Polymarket's coarsest can't resume, and Edit,
/// which has no tick field, saves nothing: the leg can only be added again.
#[tokio::test]
async fn a_leg_above_the_coarsest_tick_can_only_be_removed() {
    use polyfarmer::types::OrderStatus;
    use rust_decimal_macros::dec;
    let (app, pw, engine, _, state) = app_state_with_leg(OrderStatus::Idle);
    seed_book_and_min(&state, "123", dec!(0.40), dec!(5)).await;
    {
        let mut s = engine.write().await;
        s.configs[0].tick_size = dec!(0.2);
        s.configs[0].paused = true;
    }
    let (cookie, csrf) = authed_with_csrf(&app, &pw).await;

    let (_, trigger) = post_as(&app, &cookie, "/markets/mar_leg/resume", format!("csrf={csrf}")).await;
    assert_eq!(
        error_toast(trigger),
        "Can't resume Will the test pass? (Yes): tick_size must be at most 0.1, got 0.2. Remove it and add the \
         market again."
    );

    let (status, out) = post_form(&app, &cookie, "/markets/mar_leg/edit", edit_leg(&csrf, "60", "2", "500")).await;
    assert_eq!(status, StatusCode::OK);
    assert!(out.contains("tick_size must be at most 0.1"), "{out}");
    let s = engine.read().await;
    assert!(s.configs[0].paused && s.configs[0].order_size == dec!(100), "edit refused, nothing changed");
}

/// A saved auto-pause starting bid that isn't a price can't resume. Edit
/// samples a new one only for a changed limit, so the advice says so: an Edit
/// keeping the limit saves nothing, and one changing it repairs the leg.
#[tokio::test]
async fn an_out_of_range_auto_pause_start_resumes_only_after_the_limit_changes() {
    use polyfarmer::types::OrderStatus;
    use rust_decimal_macros::dec;
    let (app, pw, engine, _, state) = app_state_with_leg(OrderStatus::Idle);
    seed_book_and_min(&state, "123", dec!(0.40), dec!(5)).await;
    {
        let mut s = engine.write().await;
        s.configs[0].max_volatility = Some(dec!(0.05));
        s.configs[0].benchmark_bid = Some(dec!(1000000000000000000000000000));
        s.configs[0].paused = true;
    }
    let (cookie, csrf) = authed_with_csrf(&app, &pw).await;

    let (_, trigger) = post_as(&app, &cookie, "/markets/mar_leg/resume", format!("csrf={csrf}")).await;
    assert_eq!(
        error_toast(trigger),
        "Can't resume Will the test pass? (Yes): benchmark_bid must be between 0.0001 and 0.9999, got \
         1000000000000000000000000000. Change or turn off its auto-pause limit in Edit, or remove it."
    );

    let edit = |limit: &str| {
        format!(
            "csrf={csrf}&order_size=100&distance_cents=2&min_depth_usd=500&max_volatility_cents={limit}&expires_in=keep"
        )
    };
    let (status, out) = post_form(&app, &cookie, "/markets/mar_leg/edit", edit("5")).await;
    assert_eq!(status, StatusCode::OK);
    assert!(out.contains("benchmark_bid must be between 0.0001 and 0.9999"), "{out}");
    assert_eq!(leg_of(&*engine.read().await, "mar_leg").benchmark_bid, Some(dec!(1000000000000000000000000000)));

    let (status, out) = post_form(&app, &cookie, "/markets/mar_leg/edit", edit("6")).await;
    assert_eq!(status, StatusCode::OK, "{out}");
    let leg = leg_of(&*engine.read().await, "mar_leg").clone();
    assert_eq!((leg.max_volatility, leg.benchmark_bid), (Some(dec!(0.06)), Some(dec!(0.40))), "limit starts now");

    let (_, trigger) = post_as(&app, &cookie, "/markets/mar_leg/resume", format!("csrf={csrf}")).await;
    assert_eq!(error_toast(trigger), "", "resumed without an error");
    assert!(!leg_of(&*engine.read().await, "mar_leg").paused);
}

/// A saved auto-pause limit below 0 would trip at every bid, and the Edit
/// drawer shows it as off: Resume refuses it, and an Edit to a limit the form
/// accepts fixes it, measured from today's best bid.
#[tokio::test]
async fn a_negative_auto_pause_limit_resumes_only_after_edit() {
    use polyfarmer::types::OrderStatus;
    use rust_decimal_macros::dec;
    let (app, pw, engine, _, state) = app_state_with_leg(OrderStatus::Idle);
    seed_book_and_min(&state, "123", dec!(0.40), dec!(5)).await;
    {
        let mut s = engine.write().await;
        s.configs[0].max_volatility = Some(dec!(-1000000000000000000000000000));
        s.configs[0].benchmark_bid = Some(dec!(0.20));
        s.configs[0].paused = true;
    }
    let (cookie, csrf) = authed_with_csrf(&app, &pw).await;

    let (_, trigger) = post_as(&app, &cookie, "/markets/mar_leg/resume", format!("csrf={csrf}")).await;
    assert_eq!(
        error_toast(trigger),
        "Can't resume Will the test pass? (Yes): max_volatility must be > 0, got -1000000000000000000000000000. Fix \
         it in Edit, or remove it."
    );
    assert!(leg_of(&*engine.read().await, "mar_leg").paused, "not resumed");

    let edit =
        format!("csrf={csrf}&order_size=100&distance_cents=2&min_depth_usd=500&max_volatility_cents=5&expires_in=keep");
    let (status, out) = post_form(&app, &cookie, "/markets/mar_leg/edit", edit).await;
    assert_eq!(status, StatusCode::OK, "{out}");
    let leg = leg_of(&*engine.read().await, "mar_leg").clone();
    assert_eq!((leg.max_volatility, leg.benchmark_bid), (Some(dec!(0.05)), Some(dec!(0.40))), "limit starts now");

    let (_, trigger) = post_as(&app, &cookie, "/markets/mar_leg/resume", format!("csrf={csrf}")).await;
    assert_eq!(error_toast(trigger), "", "resumed without an error");
    assert!(!leg_of(&*engine.read().await, "mar_leg").paused);
}

/// An auto-pause limit with no benchmark would never trip: Resume refuses it,
/// and an Edit that keeps the same limit starts it from today's best bid, after
/// which the leg resumes.
#[tokio::test]
async fn an_auto_pause_limit_without_a_benchmark_resumes_only_after_edit() {
    use polyfarmer::types::OrderStatus;
    use rust_decimal_macros::dec;
    let (app, pw, engine, markets_file, state) = app_state_with_leg(OrderStatus::Idle);
    seed_book_and_min(&state, "123", dec!(0.40), dec!(5)).await;
    {
        let mut s = engine.write().await;
        s.configs[0].max_volatility = Some(dec!(0.05));
        s.configs[0].paused = true;
    }
    let (cookie, csrf) = authed_with_csrf(&app, &pw).await;

    let (_, trigger) = post_as(&app, &cookie, "/markets/mar_leg/resume", format!("csrf={csrf}")).await;
    assert_eq!(
        error_toast(trigger),
        "Can't resume Will the test pass? (Yes): auto-pause is set but has no starting best bid to measure from. \
         Fix it in Edit, or remove it."
    );
    assert!(leg_of(&*engine.read().await, "mar_leg").paused, "not resumed");

    let edit =
        format!("csrf={csrf}&order_size=100&distance_cents=2&min_depth_usd=500&max_volatility_cents=5&expires_in=keep");
    let (status, out) = post_form(&app, &cookie, "/markets/mar_leg/edit", edit).await;
    assert_eq!(status, StatusCode::OK, "{out}");
    let leg = leg_of(&*engine.read().await, "mar_leg").clone();
    assert_eq!((leg.max_volatility, leg.benchmark_bid), (Some(dec!(0.05)), Some(dec!(0.40))), "limit starts now");

    let (_, trigger) = post_as(&app, &cookie, "/markets/mar_leg/resume", format!("csrf={csrf}")).await;
    assert_eq!(error_toast(trigger), "", "resumed without an error");
    let saved: Vec<polyfarmer::types::MarketConfig> =
        serde_json::from_str(&std::fs::read_to_string(&markets_file).unwrap()).unwrap();
    assert_eq!((saved[0].paused, saved[0].benchmark_bid), (false, Some(dec!(0.40))), "{saved:?}");
}

/// An Edit that keeps a leg's limit keeps the benchmark it measures from.
#[tokio::test]
async fn an_edit_keeping_the_auto_pause_limit_keeps_its_benchmark() {
    use polyfarmer::types::OrderStatus;
    use rust_decimal_macros::dec;
    let (app, pw, engine, _, state) = app_state_with_leg(OrderStatus::Idle);
    seed_book_and_min(&state, "123", dec!(0.40), dec!(5)).await;
    {
        let mut s = engine.write().await;
        s.configs[0].max_volatility = Some(dec!(0.05));
        s.configs[0].benchmark_bid = Some(dec!(0.20));
    }
    let (cookie, csrf) = authed_with_csrf(&app, &pw).await;
    let edit =
        format!("csrf={csrf}&order_size=60&distance_cents=2&min_depth_usd=500&max_volatility_cents=5&expires_in=keep");
    let (status, out) = post_form(&app, &cookie, "/markets/mar_leg/edit", edit).await;
    assert_eq!(status, StatusCode::OK, "{out}");
    let leg = leg_of(&*engine.read().await, "mar_leg").clone();
    assert_eq!((leg.order_size, leg.benchmark_bid), (dec!(60), Some(dec!(0.20))), "saved, benchmark kept");
}

// ── Edit and Polymarket's minimum order ─────────────────────────────────────

/// An edit of a leg to `size` dollars, `distance` cents and `depth` dollars ahead.
fn edit_leg(csrf: &str, size: &str, distance: &str, depth: &str) -> String {
    format!(
        "csrf={csrf}&order_size={size}&distance_cents={distance}&min_depth_usd={depth}&max_volatility_cents=&expires_in=keep"
    )
}

/// Polymarket rejects an order under the market's minimum size, and the leg
/// pauses after three rejections. So Edit refuses a size that would place one,
/// priced where the leg rests on the engine's live book, and saves nothing.
#[tokio::test]
async fn edit_refuses_a_size_below_the_minimum_order() {
    use polyfarmer::types::OrderStatus;
    use rust_decimal_macros::dec;
    let (app, pw, engine, markets_file, state) = app_state_with_leg(OrderStatus::Idle);
    seed_book_and_min(&state, "123", dec!(0.40), dec!(5)).await;
    let (cookie, csrf) = authed_with_csrf(&app, &pw).await;

    // $1 at 38¢ (2¢ below the 40¢ best bid) is 2.63 shares.
    let (status, out) = post_form(&app, &cookie, "/markets/mar_leg/edit", edit_leg(&csrf, "1", "2", "500")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(leg_of(&*engine.read().await, "mar_leg").order_size, dec!(100), "not changed");
    assert!(!markets_file.exists(), "nothing saved");
    assert!(out.contains("Too small for this market: $1.00 per side is 2.6 shares of Yes at 38¢;"), "{out}");
    assert!(out.contains("minimum order is 5 shares. Enter at least $1.90."), "{out}");
    assert!(out.contains(r#"value="1""#), "what was typed is kept");
}

/// Exactly the minimum is enough. A distance change moves the price, so it is
/// checked too: 1¢ closer makes the same $1.90 too small.
#[tokio::test]
async fn edit_accepts_the_minimum_order_and_checks_a_distance_change() {
    use polyfarmer::types::OrderStatus;
    use rust_decimal_macros::dec;
    let (app, pw, engine, _, state) = app_state_with_leg(OrderStatus::Idle);
    seed_book_and_min(&state, "123", dec!(0.40), dec!(5)).await;
    let (cookie, csrf) = authed_with_csrf(&app, &pw).await;

    // $1.90 at 38¢ is exactly 5 shares.
    let (status, out) = post_form(&app, &cookie, "/markets/mar_leg/edit", edit_leg(&csrf, "1.90", "2", "500")).await;
    assert_eq!(status, StatusCode::OK);
    assert!(!out.contains("alert err"), "{out}");
    assert_eq!(leg_of(&*engine.read().await, "mar_leg").order_size, dec!(1.90), "saved");

    // At 39¢ it is 4.87 shares.
    let (_, out) = post_form(&app, &cookie, "/markets/mar_leg/edit", edit_leg(&csrf, "1.90", "1", "500")).await;
    assert!(out.contains("4.8 shares of Yes at 39¢") && out.contains("Enter at least $1.95."), "{out}");
    assert_eq!(leg_of(&*engine.read().await, "mar_leg").distance, dec!(0.02), "not changed");
}

/// The engine rests a leg at best bid − distance rounded down to the market's
/// tick, so a distance between ticks would quietly rest a tick further away
/// than typed. Edit refuses one, naming the tick, and the drawer steps by it.
#[tokio::test]
async fn edit_refuses_a_distance_between_ticks() {
    use polyfarmer::types::OrderStatus;
    use rust_decimal_macros::dec;
    let (app, pw, engine, markets_file, state) = app_state_with_leg(OrderStatus::Idle);
    seed_book_and_min(&state, "123", dec!(0.40), dec!(5)).await;
    let (cookie, csrf) = authed_with_csrf(&app, &pw).await;

    // A 1¢ tick.
    let (status, out) = post_form(&app, &cookie, "/markets/mar_leg/edit", edit_leg(&csrf, "100", "1.55", "500")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(leg_of(&*engine.read().await, "mar_leg").distance, dec!(0.02), "not changed");
    assert!(!markets_file.exists(), "nothing saved");
    assert!(out.contains("Distance must be in steps of 1¢ on this market."), "{out}");
    assert!(out.contains(r#"value="1.55""#), "what was typed is kept");
    let (_, drawer, _) = get_authed(&app, &cookie, "/markets/mar_leg/edit").await;
    assert!(drawer.contains(r#"name="distance_cents" type="number" step="1" min="1""#), "{drawer}");
    let (_, out) = post_form(&app, &cookie, "/markets/mar_leg/edit", edit_leg(&csrf, "100", "3", "500")).await;
    assert!(!out.contains("alert err"), "{out}");
    assert_eq!(leg_of(&*engine.read().await, "mar_leg").distance, dec!(0.03), "on the tick: saved");

    // A 0.1¢ tick.
    engine.write().await.configs[0].tick_size = dec!(0.001);
    let (_, drawer, _) = get_authed(&app, &cookie, "/markets/mar_leg/edit").await;
    assert!(drawer.contains(r#"name="distance_cents" type="number" step="0.1" min="0.1""#), "{drawer}");
    let (_, out) = post_form(&app, &cookie, "/markets/mar_leg/edit", edit_leg(&csrf, "100", "1.55", "500")).await;
    assert!(out.contains("Distance must be in steps of 0.1¢ on this market."), "{out}");
    assert_eq!(leg_of(&*engine.read().await, "mar_leg").distance, dec!(0.03), "not changed");
    let (_, out) = post_form(&app, &cookie, "/markets/mar_leg/edit", edit_leg(&csrf, "100", "1.5", "500")).await;
    assert!(!out.contains("alert err"), "{out}");
    assert_eq!(leg_of(&*engine.read().await, "mar_leg").distance, dec!(0.015), "on the tick: saved");
}

/// A leg saved off its tick (before Edit checked it, or when the market's tick
/// grew) keeps its other edits: the tick is checked only when the distance
/// changes, and its drawer doesn't step by a tick its value isn't on.
#[tokio::test]
async fn a_leg_saved_off_its_tick_still_saves_other_edits() {
    use polyfarmer::types::OrderStatus;
    use rust_decimal_macros::dec;
    let (app, pw, engine, _, state) = app_state_with_leg(OrderStatus::Idle);
    {
        let mut s = engine.write().await;
        s.configs[0].distance = dec!(0.0155);
        s.configs[0].expires_at = chrono::Utc::now() + chrono::Duration::days(2);
    }
    seed_book_and_min(&state, "123", dec!(0.40), dec!(5)).await;
    let (cookie, csrf) = authed_with_csrf(&app, &pw).await;

    let (_, drawer, _) = get_authed(&app, &cookie, "/markets/mar_leg/edit").await;
    assert!(drawer.contains(r#"name="distance_cents" type="number" step="any""#), "{drawer}");

    // Expiry, depth ahead and auto-pause, distance as saved.
    let body = format!(
        "csrf={csrf}&order_size=100&distance_cents=1.55&min_depth_usd=900&max_volatility_cents=5&expires_in=30d"
    );
    let (_, out) = post_form(&app, &cookie, "/markets/mar_leg/edit", body).await;
    assert!(!out.contains("alert err"), "{out}");
    {
        let s = engine.read().await;
        let leg = leg_of(&s, "mar_leg");
        assert!(leg.expires_at > chrono::Utc::now() + chrono::Duration::days(29), "expiry saved");
        assert_eq!((leg.min_depth_between, leg.max_volatility), (dec!(900), Some(dec!(0.05))), "saved");
        assert_eq!(leg.distance, dec!(0.0155), "distance as it was");
    }
    // Size, distance as saved.
    let (_, out) = post_form(&app, &cookie, "/markets/mar_leg/edit", edit_leg(&csrf, "60", "1.55", "900")).await;
    assert!(!out.contains("alert err"), "{out}");
    assert_eq!(leg_of(&*engine.read().await, "mar_leg").order_size, dec!(60), "size saved");

    // A new distance must be on the tick.
    let (_, out) = post_form(&app, &cookie, "/markets/mar_leg/edit", edit_leg(&csrf, "60", "2.55", "900")).await;
    assert!(out.contains("Distance must be in steps of 1¢ on this market."), "{out}");
    assert_eq!(leg_of(&*engine.read().await, "mar_leg").distance, dec!(0.0155), "not changed");
    let (_, out) = post_form(&app, &cookie, "/markets/mar_leg/edit", edit_leg(&csrf, "60", "2", "900")).await;
    assert!(!out.contains("alert err"), "{out}");
    assert_eq!(leg_of(&*engine.read().await, "mar_leg").distance, dec!(0.02), "back on the tick");
    let (_, drawer, _) = get_authed(&app, &cookie, "/markets/mar_leg/edit").await;
    assert!(drawer.contains(r#"name="distance_cents" type="number" step="1" min="1""#), "{drawer}");
}

/// Without the running engine's live book there is no price to check at: a
/// size or distance edit is refused until it loads. Other edits don't change
/// the order's shares, so they save without a book or a known minimum.
#[tokio::test]
async fn edit_without_a_live_book_refuses_only_size_and_distance_changes() {
    use polyfarmer::types::{EnginePhase, OrderStatus};
    use rust_decimal_macros::dec;
    let (app, pw, engine, _, state) = app_state_with_leg(OrderStatus::Idle);
    engine.write().await.engine_phase = EnginePhase::Running;
    state.caches.min_order_size.put("123", dec!(5));
    let (cookie, csrf) = authed_with_csrf(&app, &pw).await;

    for (size, distance) in [("60", "2"), ("100", "3")] {
        let (_, out) = post_form(&app, &cookie, "/markets/mar_leg/edit", edit_leg(&csrf, size, distance, "500")).await;
        assert!(out.contains("loaded yet — try again in a few seconds."), "{size}/{distance}: {out}");
        let s = engine.read().await;
        let leg = leg_of(&s, "mar_leg");
        assert!(leg.order_size == dec!(100) && leg.distance == dec!(0.02), "not changed");
    }

    // A book without a best bid gives no price either.
    engine.write().await.books.insert("123".into(), Default::default());
    let (_, out) = post_form(&app, &cookie, "/markets/mar_leg/edit", edit_leg(&csrf, "60", "2", "500")).await;
    assert!(out.contains("loaded yet — try again in a few seconds."), "{out}");

    // Depth ahead only: no price or minimum needed, saved.
    let (_, out) = post_form(&app, &cookie, "/markets/mar_leg/edit", edit_leg(&csrf, "100", "2", "900")).await;
    assert!(!out.contains("alert err"), "{out}");
    assert_eq!(leg_of(&*engine.read().await, "mar_leg").min_depth_between, dec!(900), "saved");
}

/// With no engine (no wallet yet, or a failed start) no book will ever load,
/// so the refusal says to start the bot instead of to wait. A starting engine
/// is about to load it: wait.
#[tokio::test]
async fn edit_without_a_running_bot_says_to_start_it() {
    use polyfarmer::types::{EnginePhase, OrderStatus};
    use rust_decimal_macros::dec;
    let (app, pw, engine, _, state) = app_state_with_leg(OrderStatus::Idle);
    state.caches.min_order_size.put("123", dec!(5));
    let (cookie, csrf) = authed_with_csrf(&app, &pw).await;

    let not_running = "no live order book to check the size against — start the engine (Settings), then edit.";
    for phase in [EnginePhase::AwaitingWallet, EnginePhase::Error] {
        engine.write().await.engine_phase = phase.clone();
        let (_, out) = post_form(&app, &cookie, "/markets/mar_leg/edit", edit_leg(&csrf, "60", "2", "500")).await;
        assert!(out.contains("The engine isn") && out.contains(not_running), "{phase:?}: {out}");
        assert!(!out.contains("loaded yet"), "{phase:?}: {out}");
        assert_eq!(leg_of(&*engine.read().await, "mar_leg").order_size, dec!(100), "{phase:?}: not changed");
    }

    engine.write().await.engine_phase = EnginePhase::Starting;
    let (_, out) = post_form(&app, &cookie, "/markets/mar_leg/edit", edit_leg(&csrf, "60", "2", "500")).await;
    assert!(out.contains("loaded yet — try again in a few seconds."), "{out}");
    assert_eq!(leg_of(&*engine.read().await, "mar_leg").order_size, dec!(100), "not changed");
}

/// The minimum comes from Polymarket when it isn't cached. A failed read is
/// not a pass: the edit is refused. A minimum of 0 means there is none.
#[tokio::test]
async fn edit_refuses_when_the_minimum_cannot_be_read_and_a_zero_minimum_is_none() {
    use polyfarmer::types::OrderStatus;
    use rust_decimal_macros::dec;
    let (app, pw, engine, _, state) = app_state_with_leg(OrderStatus::Idle);
    // A token id Polymarket's client refuses before sending anything: the read
    // fails offline.
    engine.write().await.configs[0].token_id = "not-a-token".into();
    let book = polyfarmer::engine::orderbook::TokenBook { best_bid: Some(dec!(0.40)), ..Default::default() };
    engine.write().await.books.insert("not-a-token".into(), book);
    let (cookie, csrf) = authed_with_csrf(&app, &pw).await;

    let (_, out) = post_form(&app, &cookie, "/markets/mar_leg/edit", edit_leg(&csrf, "60", "2", "500")).await;
    assert!(out.contains("minimum order size — try again."), "{out}");
    assert_eq!(leg_of(&*engine.read().await, "mar_leg").order_size, dec!(100), "not changed");

    state.caches.min_order_size.put("not-a-token", dec!(0));
    let (_, out) = post_form(&app, &cookie, "/markets/mar_leg/edit", edit_leg(&csrf, "0.5", "2", "500")).await;
    assert!(!out.contains("alert err"), "{out}");
    assert_eq!(leg_of(&*engine.read().await, "mar_leg").order_size, dec!(0.5), "saved");
}

/// Logging out while another request of the same session is still running must
/// end the session for good. tower-sessions saves that request's copy of the
/// session when it finishes, after logout deleted it; the save must not bring
/// the session back. The "slow" request is a real `/markets` GET that passed the
/// auth guard and is held inside its handler by a write lock on the engine state.
#[tokio::test]
async fn logout_sticks_even_when_a_slow_request_finishes_after_it() {
    use std::time::Duration;
    let limit = Duration::from_secs(10);
    let store = CredentialStore::open(unique_dir()).unwrap();
    let pw = "test-password-123";
    store.set_password(pw).unwrap();
    let engine = empty_engine();
    let app = router(WebState::new(Arc::new(store), engine.clone()));

    let cookie = login(&app, pw).await;
    let (status, page, rotated) = get_authed(&app, &cookie, "/markets").await;
    assert_eq!(status, StatusCode::OK);
    let cookie = rotated.unwrap_or(cookie);
    let csrf = extract_csrf(&page);

    let hold = engine.write().await;
    let slow = tokio::spawn({
        let (app, cookie) = (app.clone(), cookie.clone());
        async move { get_authed(&app, &cookie, "/markets").await.0 }
    });
    // Let the slow request run until it blocks on the engine lock, past the auth guard.
    for _ in 0..50 {
        tokio::task::yield_now().await;
    }
    assert!(!slow.is_finished(), "the slow request must be held open inside its handler");

    let res = tokio::time::timeout(
        limit,
        app.clone().oneshot(
            Request::builder()
                .method("POST")
                .uri("/logout")
                .header(header::COOKIE, &cookie)
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(format!("csrf={csrf}")))
                .unwrap(),
        ),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(res.headers().get(header::LOCATION).unwrap(), "/login");
    let (status, _, _) = tokio::time::timeout(limit, get_authed(&app, &cookie, "/markets")).await.unwrap();
    assert!(status.is_redirection(), "signed out right after logout, got {status}");

    drop(hold);
    let slow_status = tokio::time::timeout(limit, slow).await.unwrap().unwrap();
    assert_eq!(slow_status, StatusCode::OK, "the request that started before logout completes normally");

    let res = tokio::time::timeout(
        limit,
        app.clone()
            .oneshot(Request::builder().uri("/markets").header(header::COOKIE, &cookie).body(Body::empty()).unwrap()),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(res.status().is_redirection(), "the old cookie must stay signed out, got {}", res.status());
    assert_eq!(res.headers().get(header::LOCATION).unwrap(), "/login");
}

// ── a session that ends while htmx is polling ──────────────────────────────────

/// Send `method uri` as htmx does (`HX-Request: true`), optionally with a session cookie.
async fn htmx_request(app: &Router, method: &str, uri: &str, cookie: Option<&str>) -> axum::response::Response {
    let mut req = Request::builder().method(method).uri(uri).header("HX-Request", "true");
    if let Some(cookie) = cookie {
        req = req.header(header::COOKIE, cookie);
    }
    app.clone().oneshot(req.body(Body::empty()).unwrap()).await.unwrap()
}

/// A refused htmx request must make htmx load `dest` as a whole page. A 3xx
/// would not: the browser follows it inside the XHR and htmx swaps the login
/// page into the polled fragment. htmx acts on `HX-Redirect` for any non-3xx
/// status before its swap and error handling; 204 leaves nothing to swap.
async fn assert_navigates_whole_page(res: axum::response::Response, dest: &str, what: &str) {
    assert_eq!(res.status(), StatusCode::NO_CONTENT, "{what}");
    assert_eq!(header_str(&res, "hx-redirect").as_deref(), Some(dest), "{what}");
    assert!(res.headers().get(header::LOCATION).is_none(), "{what}: no redirect for the XHR to follow");
    assert_eq!(body_string(res).await, "", "{what}: nothing to swap into the fragment");
}

#[tokio::test]
async fn htmx_requests_without_a_session_send_the_whole_page_to_login() {
    let (app, _) = test_app();
    for (method, uri) in [
        ("GET", "/markets/table"),
        ("GET", "/status/strip"),
        ("GET", "/overview/kpis"),
        ("POST", "/markets/some-leg/pause"),
    ] {
        let res = htmx_request(&app, method, uri, None).await;
        assert_navigates_whole_page(res, "/login", &format!("{method} {uri}")).await;
    }
}

#[tokio::test]
async fn htmx_poll_after_logout_sends_the_whole_page_to_login() {
    let (app, pw) = test_app();
    let (cookie, csrf) = authed_with_csrf(&app, &pw).await;
    let res = htmx_request(&app, "GET", "/markets/table", Some(&cookie)).await;
    assert_eq!(res.status(), StatusCode::OK, "signed in: the fragment renders");
    assert!(res.headers().get("hx-redirect").is_none());

    let (status, _) = post_form(&app, &cookie, "/logout", format!("csrf={csrf}")).await;
    assert!(status.is_redirection());

    let res = htmx_request(&app, "GET", "/markets/table", Some(&cookie)).await;
    assert_navigates_whole_page(res, "/login", "poll after logout").await;
    let (status, _, _) = get_authed(&app, &cookie, "/markets").await;
    assert_eq!(status, StatusCode::SEE_OTHER, "a normal page load keeps the plain redirect");
}

#[tokio::test]
async fn htmx_requests_on_first_run_send_the_whole_page_to_welcome() {
    let (app, _) = test_app_uninit_with_code();
    for (method, uri) in [("GET", "/status/strip"), ("POST", "/markets/some-leg/pause")] {
        let res = htmx_request(&app, method, uri, None).await;
        assert_navigates_whole_page(res, "/welcome", &format!("{method} {uri}")).await;
    }
    let res = app.oneshot(Request::builder().uri("/markets/table").body(Body::empty()).unwrap()).await.unwrap();
    assert_eq!(res.status(), StatusCode::SEE_OTHER, "non-htmx requests keep the plain redirect");
    assert_eq!(res.headers().get(header::LOCATION).unwrap(), "/welcome");
}

// ── Parallel guessing can't outrun the attempt limiter ──────────────────────────

const BURST: usize = 50;

/// Send `BURST` requests built by `make` at the same instant; returns the bodies.
async fn burst(app: &Router, make: impl Fn() -> Request<Body>) -> Vec<String> {
    let start = Arc::new(tokio::sync::Barrier::new(BURST));
    let mut set = tokio::task::JoinSet::new();
    for _ in 0..BURST {
        let (app, req, start) = (app.clone(), make(), Arc::clone(&start));
        set.spawn(async move {
            start.wait().await;
            body_string(app.oneshot(req).await.unwrap()).await
        });
    }
    set.join_all().await
}

/// Fire bursts of wrong guesses until one is refused entirely; returns how many
/// guesses were actually tried (answered `wrong`). Every other answer must be the
/// lockout message.
async fn guesses_before_lockout(app: &Router, wrong: &str, make: impl Fn() -> Request<Body>) -> usize {
    let mut tried = 0;
    for _ in 0..20 {
        let bodies = burst(app, &make).await;
        let wrong_now = bodies.iter().filter(|b| b.contains(wrong)).count();
        for b in bodies.iter().filter(|b| !b.contains(wrong)) {
            assert!(b.contains("Too many attempts"), "neither a tried guess nor the lockout: {b}");
        }
        tried += wrong_now;
        if wrong_now == 0 {
            return tried;
        }
    }
    panic!("the lockout never engaged ({tried} guesses tried)");
}

fn form_post(uri: &str, cookie: &str, body: String, ip: Option<&str>) -> Request<Body> {
    let mut req = Request::builder()
        .method("POST")
        .uri(uri)
        .header(header::COOKIE, cookie)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(body))
        .unwrap();
    if let Some(ip) = ip {
        req.extensions_mut().insert(peer(ip));
    }
    req
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn parallel_wrong_passwords_get_no_more_guesses_than_sequential_ones() {
    let (app, pw) = test_app();
    let res = app.clone().oneshot(Request::builder().uri("/login").body(Body::empty()).unwrap()).await.unwrap();
    let cookie = session_cookie(&res).unwrap();
    let csrf = extract_csrf(&body_string(res).await);

    // Proxied (no peer address): the same 15 guesses as one at a time, then locked.
    let tried = guesses_before_lockout(&app, "Incorrect password", || {
        form_post("/login", &cookie, format!("csrf={csrf}&password=definitely-wrong"), None)
    })
    .await;
    assert_eq!(tried, 15, "guesses hashed before the lockout");
    let res = app.clone().oneshot(form_post("/login", &cookie, format!("csrf={csrf}&password={pw}"), None)).await;
    assert!(body_string(res.unwrap()).await.contains("Too many attempts"), "locked, even for the right password");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn parallel_wrong_passwords_from_one_ip_lock_only_that_ip_after_five() {
    let (app, pw) = test_app();
    let res = app.clone().oneshot(Request::builder().uri("/login").body(Body::empty()).unwrap()).await.unwrap();
    let cookie = session_cookie(&res).unwrap();
    let csrf = extract_csrf(&body_string(res).await);

    let tried = guesses_before_lockout(&app, "Incorrect password", || {
        form_post("/login", &cookie, format!("csrf={csrf}&password=definitely-wrong"), Some("203.0.113.7"))
    })
    .await;
    assert_eq!(tried, 5, "guesses hashed before that IP was locked");
    let res = post_login_from(&app, "203.0.113.99", &cookie, &csrf, &pw).await;
    assert!(res.status().is_redirection(), "another IP still signs in, got {}", res.status());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn parallel_wrong_current_passwords_are_throttled_like_login() {
    let (app, pw) = test_app();
    let (cookie, csrf) = authed_with_csrf(&app, &pw).await;
    let form =
        format!("csrf={csrf}&current=definitely-wrong&password=a-brand-new-password&confirm=a-brand-new-password");
    let tried = guesses_before_lockout(&app, "Current password is incorrect", || {
        form_post("/setup/password", &cookie, form.clone(), None)
    })
    .await;
    assert_eq!(tried, 15, "re-authentication guesses hashed before the lockout");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn parallel_wrong_setup_codes_are_throttled_like_sequential_ones() {
    let (app, _) = test_app_uninit_with_code();
    let (cookie, csrf, _) = welcome_page(&app, "/welcome").await;
    let pw = "supersecret-pass-1";
    let tried = guesses_before_lockout(&app, "Setup code is incorrect", || {
        form_post("/welcome", &cookie, format!("csrf={csrf}&code=zzzz-zzzz&password={pw}&confirm={pw}"), None)
    })
    .await;
    assert_eq!(tried, 15, "setup-code guesses checked before the lockout");
}

// ── Live streams end with the session ─────────────────────────────────────────

/// An app with its state (to send stream events), signed in: (router, state, cookie, CSRF token, password).
async fn signed_in_app() -> (Router, WebState, String, String, String) {
    let store = CredentialStore::open(unique_dir()).unwrap();
    let pw = "test-password-123".to_string();
    store.set_password(&pw).unwrap();
    let state = WebState::new(Arc::new(store), empty_engine());
    let app = router(state.clone());
    let (cookie, csrf) = authed_with_csrf(&app, &pw).await;
    (app, state, cookie, csrf, pw)
}

type EventStream = axum::body::BodyDataStream;

async fn open_events(app: &Router, cookie: &str) -> EventStream {
    let res = app
        .clone()
        .oneshot(Request::builder().uri("/events").header(header::COOKIE, cookie).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    res.into_body().into_data_stream()
}

/// What the stream does within `within`: `Ok(Some(text))` sent an event,
/// `Ok(None)` ended, `Err(())` still open (keep-alive comments don't count).
async fn next_from(events: &mut EventStream, within: std::time::Duration) -> Result<Option<String>, ()> {
    use futures_util::StreamExt;
    let deadline = tokio::time::Instant::now() + within;
    loop {
        match tokio::time::timeout_at(deadline, events.next()).await {
            Ok(Some(chunk)) => {
                let text = String::from_utf8(chunk.unwrap().to_vec()).unwrap();
                if !text.starts_with(':') {
                    return Ok(Some(text));
                }
            }
            Ok(None) => return Ok(None),
            Err(_) => return Err(()),
        }
    }
}

/// Logout deletes the session from the store while this stream still holds the
/// session it loaded at connect: the stream must see the store, and end before
/// sending the next event.
#[tokio::test]
async fn the_event_stream_ends_at_its_next_event_after_logout() {
    let (app, state, cookie, csrf, _) = signed_in_app().await;
    let mut events = open_events(&app, &cookie).await;
    next_bell(&mut events).await; // every stream opens with the bell's state
    state.state_tx.send(()).unwrap();
    let first = next_from(&mut events, std::time::Duration::from_secs(2)).await;
    assert!(matches!(&first, Ok(Some(t)) if t.contains("event: state")), "signed in, it streams: {first:?}");

    let (status, _) = post_form(&app, &cookie, "/logout", format!("csrf={csrf}")).await;
    assert!(status.is_redirection());
    state.state_tx.send(()).unwrap();
    let after = next_from(&mut events, std::time::Duration::from_secs(2)).await;
    assert_eq!(after, Ok(None), "the stream must end after logout, not keep sending");
}

/// With nothing to send, a signed-out stream still ends within 15 seconds.
#[tokio::test]
async fn an_idle_event_stream_ends_within_seconds_after_logout() {
    let (app, _state, cookie, csrf, _) = signed_in_app().await;
    tokio::time::pause(); // after the login: its password hashing must not race the clock
    let mut events = open_events(&app, &cookie).await;
    next_bell(&mut events).await; // every stream opens with the bell's state
    let (status, _) = post_form(&app, &cookie, "/logout", format!("csrf={csrf}")).await;
    assert!(status.is_redirection());
    let after = next_from(&mut events, std::time::Duration::from_secs(15)).await;
    assert_eq!(after, Ok(None), "an idle stream must end within 15s of logout");
}

/// A password change signs out every other session, and their streams with them.
#[tokio::test]
async fn the_event_stream_of_another_session_ends_after_a_password_change() {
    let (app, state, owner, csrf, pw) = signed_in_app().await;
    let (other, _) = authed_with_csrf(&app, &pw).await;
    let mut events = open_events(&app, &other).await;
    next_bell(&mut events).await; // every stream opens with the bell's state

    let form = format!("csrf={csrf}&current={pw}&password=a-brand-new-password&confirm=a-brand-new-password");
    let (status, page) = post_form(&app, &owner, "/setup/password", form).await;
    assert_eq!(status, StatusCode::OK);
    assert!(page.contains("Password changed"), "{page}");
    state.state_tx.send(()).unwrap();
    let after = next_from(&mut events, std::time::Duration::from_secs(2)).await;
    assert_eq!(after, Ok(None), "the other session's stream must end, not keep sending");
}

/// GET as a logged-in user without following a redirect: status, `Location`, body.
async fn get_no_follow(app: &Router, cookie: &str, uri: &str) -> (StatusCode, Option<String>, String) {
    let res = app
        .clone()
        .oneshot(Request::builder().uri(uri).header(header::COOKIE, cookie).body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = res.status();
    let location = res.headers().get(header::LOCATION).map(|v| v.to_str().unwrap().to_string());
    (status, location, body_string(res).await)
}

/// The top strip carries the search box on every logged-in page except
/// Settings, and the bell is a plain icon button that still names itself.
#[tokio::test]
async fn the_strip_has_the_search_box_on_every_page() {
    let (app, pw) = test_app_with_market();
    let cookie = login(&app, &pw).await;
    for path in ["/", "/markets", "/positions", "/rewards", "/activity", "/markets/browse"] {
        let (status, page, _) = get_authed(&app, &cookie, path).await;
        assert_eq!(status, StatusCode::OK, "{path}");
        let strip = page.split("class=\"strip\"").nth(1).and_then(|s| s.split("<main").next()).unwrap_or("");
        assert!(
            strip.contains(
                r#"<form class="qbar" id="pf-search" action="/markets/resolve" method="post" role="search">"#
            ),
            "{path}: {strip}"
        );
        assert!(
            strip.contains(r#"name="url""#) && strip.contains(r#"placeholder="Paste a link, slug or search markets""#)
        );
        assert!(strip.contains(r#"id="pf-search-paste""#) && strip.contains(">Paste</button>"), "{path}");
        assert!(
            strip.find("pf-search").unwrap_or(usize::MAX) < strip.find("pf-bell").unwrap_or(0),
            "box left of the bell"
        );
        assert!(strip.contains(r#"aria-label="Alerts" title="Alerts""#), "{path}: bell keeps its name");
        assert!(!strip.contains("</svg>Alerts<"), "{path}: no visible Alerts text");
    }
}

/// A friend's dashboard link opens the same market on this dashboard: only its
/// slug is kept, whatever the host, port, scheme case or extra parameters.
#[tokio::test]
async fn a_friends_dashboard_link_opens_the_market_here() {
    let (app, pw) = test_app();
    let cookie = login(&app, &pw).await;
    for link in [
        "http://friends-box:8080/markets/view?slug=will-x-happen",
        "https://Friend.Example.COM/markets/view?slug=will-x-happen&side=1",
        "HTTPS://friend.example.com:18443/markets/view/?tab=book&slug=will-x-happen#top",
        "http://100.64.1.2:18080/markets/view?slug=will-x-happen",
        "  http://friends-box/markets/view?slug=will-x-happen\n",
    ] {
        let (status, location, _) = get_no_follow(&app, &cookie, &format!("/markets/resolve?url={}", enc(link))).await;
        assert!(status.is_redirection(), "{link}: {status}");
        assert_eq!(location.as_deref(), Some("/markets/view?slug=will-x-happen"), "{link}");
    }
}

/// A dashboard link with a bad slug, or a scheme or shape that isn't a plain
/// http(s) link, shows the error view; nothing ever redirects off this site.
#[tokio::test]
async fn a_bad_friend_link_shows_the_error_view_and_never_redirects() {
    let (app, pw) = test_app();
    let cookie = login(&app, &pw).await;
    for link in [
        "http://friends-box:8080/markets/view?slug=%3Cscript%3E",
        "http://friends-box:8080/markets/view?slug=../../logout",
        "http://friends-box:8080/markets/view?slug=",
        "http://friends-box:8080/markets/view",
        "javascript://friends-box/markets/view?slug=will-x-happen",
        "javascript:alert(1)",
        "data:text/html,<script>alert(1)</script>",
        "//evil.com/markets/view?slug=will-x-happen",
        "//evil.com",
    ] {
        let (status, location, body) =
            get_no_follow(&app, &cookie, &format!("/markets/resolve?url={}", enc(link))).await;
        assert_eq!(status, StatusCode::OK, "{link}: {location:?}");
        assert_eq!(location, None, "{link}");
        assert!(body.contains("alert err") && body.contains(r#"action="/markets/resolve""#), "{link}: {body}");
        assert!(!body.contains("<script>alert(1)"), "{link}: escaped");
    }
}

/// Plain words go to the market search with the words as its query; an empty
/// box still says what to paste.
#[tokio::test]
async fn words_search_markets_and_an_empty_box_says_what_to_paste() {
    let (app, pw) = test_app();
    let cookie = login(&app, &pw).await;

    let (status, location, _) =
        get_no_follow(&app, &cookie, &format!("/markets/resolve?url={}", enc(" trump election "))).await;
    assert!(status.is_redirection(), "{status}");
    assert_eq!(location.as_deref(), Some("/markets/browse?q=trump%20election"));

    // Hostile words survive the round trip as text and are escaped on the page.
    let words = r#"who wins? 50/50 & "more" <b>"#;
    let (_, location, _) = get_no_follow(&app, &cookie, &format!("/markets/resolve?url={}", enc(words))).await;
    let location = location.unwrap_or_default();
    assert!(location.starts_with("/markets/browse?q="), "{location}");
    let (status, browse, _) = get_authed(&app, &cookie, &location).await;
    assert_eq!(status, StatusCode::OK);
    assert!(browse.contains(r#"value="who wins? 50/50 &#38; &#34;more&#34; &#60;b&#62;""#), "{browse}");

    // One word that can't be a slug or a link is a search too.
    let (_, location, _) = get_no_follow(&app, &cookie, &format!("/markets/resolve?url={}", enc("bitcoin?"))).await;
    assert_eq!(location.as_deref(), Some("/markets/browse?q=bitcoin%3F"));

    for empty in ["", "%20%20", "%0A%09"] {
        let (status, location, body) = get_no_follow(&app, &cookie, &format!("/markets/resolve?url={empty}")).await;
        assert_eq!((status, location), (StatusCode::OK, None), "{empty:?}");
        assert!(body.contains("Paste a Polymarket market or event URL first."), "{body}");
    }
}

/// Each market row offers a copy button for the same Polymarket link its
/// external icon opens.
#[tokio::test]
async fn a_markets_row_can_copy_its_polymarket_link() {
    let (app, pw) = test_app_with_market();
    let cookie = login(&app, &pw).await;
    let (_, table, _) = get_authed(&app, &cookie, "/markets/table").await;
    assert!(table.contains(r#"href="https://polymarket.com/event/test-event/test-market""#), "{table}");
    assert!(
        table.contains(
            r#"data-copy="https://polymarket.com/event/test-event/test-market" title="Copy Polymarket link" aria-label="Copy Polymarket link""#
        ),
        "{table}"
    );
}

/// Each market row's copy button also carries the row's Discord text (the link
/// in triple backticks, then two lines per leg), with a menu for Web or
/// Discord next to it.
#[tokio::test]
async fn a_markets_row_can_copy_for_discord() {
    // The fixture's leg expires 7 days after it is built.
    let before = (chrono::Utc::now() + chrono::Duration::days(7)).timestamp();
    let (app, pw) = test_app_with_market();
    let after = (chrono::Utc::now() + chrono::Duration::days(7)).timestamp();
    let cookie = login(&app, &pw).await;
    let (_, table, _) = get_authed(&app, &cookie, "/markets/table").await;
    let ts = table
        .split_once("&#60;t:")
        .and_then(|(_, tail)| tail.split_once(":R&#62;"))
        .and_then(|(ts, _)| ts.parse::<i64>().ok());
    assert!(ts.is_some_and(|ts| (before..=after).contains(&ts)), "{ts:?} not in {before}..={after}: {table}");
    let discord = format!(
        "```https://polymarket.com/event/test-event/test-market```\n\
         **`$100.00` Yes** _paused_\n\
         &#62; Depth **`$500.00`** · **`vol off`** · expires &#60;t:{}:R&#62;\n\
         &#62; Zone: **no**",
        ts.unwrap_or_default()
    );
    assert!(table.contains(&format!(r#"aria-label="Copy Polymarket link" data-copy-discord="{discord}""#)), "{table}");
    for (as_, label) in [("web", "Copy for Web"), ("discord", "Copy for Discord")] {
        let item = format!(r#"data-copy-as="{as_}" title="{label}" aria-label="{label}"><svg"#);
        assert!(table.contains(&item), "{item}: {table}");
        assert!(!table.contains(&format!(">{label}<")), "icons only: {table}");
    }
}

/// Settings is where a wallet key is typed: no market box (and no Paste) there.
#[tokio::test]
async fn the_settings_page_has_no_search_box() {
    let (app, pw) = test_app_with_market();
    let cookie = login(&app, &pw).await;
    let (status, page, _) = get_authed(&app, &cookie, "/setup").await;
    assert_eq!(status, StatusCode::OK);
    assert!(page.contains("class=\"strip\"") && page.contains("id=\"pf-bell\""), "the strip is still there");
    assert!(!page.contains("pf-search") && !page.contains("class=\"qbar\""), "{page}");
}

/// POST a form as a logged-in user without following a redirect: status, `Location`, body.
async fn post_no_follow(app: &Router, cookie: &str, uri: &str, body: String) -> (StatusCode, Option<String>, String) {
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(uri)
                .header(header::COOKIE, cookie)
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = res.status();
    let location = res.headers().get(header::LOCATION).map(|v| v.to_str().unwrap().to_string());
    (status, location, body_string(res).await)
}

/// A wallet key, pasted or typed into any market box (POST) or arriving in an
/// old-style GET link, is refused with a redirect to a clean page: the key is
/// never in the answer's Location or body, and the clean page says why.
#[tokio::test]
async fn a_key_is_refused_with_a_redirect_to_a_clean_page() {
    let (app, pw) = test_app();
    let (cookie, csrf) = authed_with_csrf(&app, &pw).await;
    let hex64 = "9f".repeat(32);
    let pem = format!("-----BEGIN {} KEY-----\nAbCdEf\n-----END {} KEY-----", "PRIVATE", "PRIVATE");
    let keys = [
        format!("0x{hex64}"),
        hex64.clone(),
        format!(" my key is 0x{hex64} "),
        format!("0x{}\t{}", &hex64[..32], &hex64[32..]),
        format!("http://friends-box/markets/view?slug=0x{hex64}"),
        pem,
    ];
    for key in &keys {
        let post = post_no_follow(&app, &cookie, "/markets/resolve", format!("csrf={csrf}&url={}", enc(key))).await;
        let get = get_no_follow(&app, &cookie, &format!("/markets/resolve?url={}", enc(key))).await;
        for (how, (status, location, body)) in [("POST", post), ("GET", get)] {
            assert_eq!(status, StatusCode::SEE_OTHER, "{how} {key}");
            let location = location.unwrap_or_default();
            assert_eq!(location, "/markets/resolve?notice=key", "{how} {key}");
            assert!(!body.contains(&hex64[..32]) && !body.contains(&hex64[32..]) && !body.contains("AbCdEf"), "{how}");
        }
    }
    let (status, page, _) = get_authed(&app, &cookie, "/markets/resolve?notice=key").await;
    assert_eq!(status, StatusCode::OK);
    assert!(page.contains("That looks like a key or secret, so it wasn&#39;t pasted."), "{page}");
}

/// Every market box sends its text by POST, so it never lands in a URL.
#[tokio::test]
async fn market_boxes_post_their_text_with_the_csrf_token() {
    let (app, pw) = test_app_with_market();
    let (cookie, csrf) = authed_with_csrf(&app, &pw).await;
    let (_, markets, _) = get_authed(&app, &cookie, "/markets").await;
    let (_, error, _) = get_authed(&app, &cookie, &format!("/markets/view?slug={}", "x".repeat(300))).await;
    let hidden = format!(r#"<input type="hidden" name="csrf" value="{csrf}" />"#);
    for (page, form) in [
        (&markets, r#"<form class="qbar" id="pf-search" action="/markets/resolve" method="post" role="search">"#),
        (&markets, r#"<form class="url-form" action="/markets/resolve" method="post">"#),
        (&error, r#"<form class="url-form" action="/markets/resolve" method="post">"#),
    ] {
        let after = page.split(form).nth(1).unwrap_or_else(|| panic!("{form} missing: {page}"));
        let body = after.split("</form>").next().unwrap_or("");
        assert!(body.contains(&hidden), "{form}: {body}");
    }
    assert!(!markets.contains(r#"action="/markets/resolve" method="get""#));
}

/// POST /markets/resolve answers with a 303 to the clean destination, and
/// refuses a missing or wrong CSRF token the way other forms do.
#[tokio::test]
async fn resolve_by_post_redirects_to_the_destination_and_needs_the_csrf_token() {
    let (app, pw) = test_app();
    let (cookie, csrf) = authed_with_csrf(&app, &pw).await;
    let cases = [
        ("http://friends-box:8080/markets/view?slug=will-x-happen", "/markets/view?slug=will-x-happen"),
        ("trump election", "/markets/browse?q=trump%20election"),
        ("bitcoin", "/markets/browse?q=bitcoin"),
    ];
    for (text, want) in cases {
        let (status, location, _) =
            post_no_follow(&app, &cookie, "/markets/resolve", format!("csrf={csrf}&url={}", enc(text))).await;
        assert_eq!((status, location.as_deref()), (StatusCode::SEE_OTHER, Some(want)), "{text}");
    }
    // The browse page the words land on renders their query.
    let (status, browse, _) = get_authed(&app, &cookie, "/markets/browse?q=trump%20election").await;
    assert_eq!(status, StatusCode::OK);
    assert!(browse.contains(r#"value="trump election""#));

    // Ordinary text that only resembles a secret searches as normal.
    let address = format!("0x{}", "9f".repeat(20));
    for words in [["apple"; 12].join(" "), address] {
        let (status, location, _) =
            post_no_follow(&app, &cookie, "/markets/resolve", format!("csrf={csrf}&url={}", enc(&words))).await;
        assert_eq!(status, StatusCode::SEE_OTHER, "{words}");
        assert!(location.unwrap_or_default().starts_with("/markets/browse?q="), "{words}");
    }

    let friend = enc("http://friends-box:8080/markets/view?slug=will-x-happen");
    for body in [format!("url={friend}"), format!("csrf=not-the-token&url={friend}")] {
        let (status, location, page) = post_no_follow(&app, &cookie, "/markets/resolve", body).await;
        assert_eq!((status, location), (StatusCode::OK, None));
        assert!(page.contains("Invalid session — reload the page."), "{page}");
    }
}

/// The status strip shows the API ping (the heartbeat's round trip) next to
/// the heartbeat, with a good / warn / bad dot, and "—" while unknown. The
/// existing items read as before, and there is no feed lag item.
#[tokio::test]
async fn the_status_strip_shows_the_api_ping() {
    use polyfarmer::types::EnginePhase;
    use std::time::{Duration, Instant};
    let store = CredentialStore::open(unique_dir()).unwrap();
    store.set_password("test-password-123").unwrap();
    let engine = empty_engine();
    let app = router(WebState::new(Arc::new(store), engine.clone()));
    let cookie = login(&app, "test-password-123").await;
    let ping = |tone: &str, label: &str| format!("<span class=\"dot {tone}\"></span><b class=\"num\">{label}</b>");

    let (status, body, _) = get_authed(&app, &cookie, "/status/strip").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains(&ping("idle", "—")), "engine stopped: {body}");

    {
        let mut s = engine.write().await;
        s.engine_phase = EnginePhase::Running;
        s.ws_connected = true;
        s.last_heartbeat_ok = Some(Instant::now());
    }
    let (_, body, _) = get_authed(&app, &cookie, "/status/strip").await;
    assert!(body.contains(&ping("idle", "—")), "nothing measured yet: {body}");
    assert!(body.contains("Engine <b>Running</b>") && body.contains("Heartbeat <b>OK</b>"), "{body}");
    assert!(body.contains(
        "title=\"Time for Polymarket to answer the engine's heartbeat (how fast orders and cancels reach it)\""
    ));
    assert!(!body.contains("feed <b") && !body.contains("How old the order book"), "no feed lag item: {body}");

    for (api_ms, want_ping) in [
        (48, ping("ok", "48 ms")),
        (99, ping("ok", "99 ms")),
        (100, ping("warn", "100 ms")),
        (300, ping("warn", "300 ms")),
        (301, ping("err", "301 ms")),
        (2500, ping("err", "2500 ms")),
        (12_400, ping("err", "12 s")),
    ] {
        engine.write().await.api_ping = Some(Duration::from_millis(api_ms));
        let (_, body, _) = get_authed(&app, &cookie, "/status/strip").await;
        assert!(body.contains(&want_ping), "{api_ms}: {body}");
        assert!(body.contains("Heartbeat <b>OK</b>"), "{body}");
    }

    engine.write().await.ws_connected = false;
    let (_, body, _) = get_authed(&app, &cookie, "/status/strip").await;
    assert!(body.contains(&ping("err", "12 s")), "feed down, heartbeat answering: {body}");
}

/// A failed heartbeat writes nothing (no extra lock on that path), so the
/// strip itself hides the last ping once its heartbeat is two beats old or
/// the heartbeat is paused: "—", not a stale figure.
#[tokio::test]
async fn the_status_strip_hides_the_ping_of_a_late_or_paused_heartbeat() {
    use polyfarmer::types::EnginePhase;
    use std::time::{Duration, Instant};
    let store = CredentialStore::open(unique_dir()).unwrap();
    store.set_password("test-password-123").unwrap();
    let engine = empty_engine();
    let app = router(WebState::new(Arc::new(store), engine.clone()));
    let cookie = login(&app, "test-password-123").await;
    let ping = |tone: &str, label: &str| format!("<span class=\"dot {tone}\"></span><b class=\"num\">{label}</b>");
    {
        let mut s = engine.write().await;
        s.engine_phase = EnginePhase::Running;
        s.api_ping = Some(Duration::from_millis(48));
        s.last_heartbeat_ok = Instant::now().checked_sub(Duration::from_secs(9));
    }
    let (_, body, _) = get_authed(&app, &cookie, "/status/strip").await;
    assert!(body.contains(&ping("ok", "48 ms")), "one beat old: {body}");

    engine.write().await.last_heartbeat_ok = Instant::now().checked_sub(Duration::from_secs(11));
    let (_, body, _) = get_authed(&app, &cookie, "/status/strip").await;
    assert!(body.contains(&ping("idle", "—")), "two beats old: {body}");

    {
        let mut s = engine.write().await;
        s.last_heartbeat_ok = Some(Instant::now());
        s.heartbeat_paused = true;
    }
    let (_, body, _) = get_authed(&app, &cookie, "/status/strip").await;
    assert!(body.contains(&ping("idle", "—")) && body.contains("Heartbeat <b>Failing</b>"), "paused: {body}");
}

#[tokio::test]
async fn market_sidebar_highlights_farms_on_the_farms_page() {
    let (app, pw) = test_app();
    let cookie = login(&app, &pw).await;
    let (status, page, _) = get_authed(&app, &cookie, "/markets").await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        page.contains(r##"<a href="/markets" class="active"><svg class="i"><use href="#i-markets"/></svg>Farms</a>"##),
        "Farms must link to /markets and be active on /markets"
    );
    assert!(
        page.contains(
            r##"<a href="/markets/browse" class=""><svg class="i"><use href="#i-search"/></svg>Find Markets</a>"##
        ),
        "Find Markets must link to /markets/browse and be inactive on /markets"
    );
    assert!(page.contains("<h1>Farms</h1>"));
}

#[tokio::test]
async fn market_sidebar_highlights_find_markets_on_the_browse_page() {
    let (app, pw) = test_app();
    let cookie = login(&app, &pw).await;
    let (status, page, _) = get_authed(&app, &cookie, "/markets/browse").await;
    assert_eq!(status, StatusCode::OK);
    assert!(!page.contains(r#"<a href="/markets" class="active">"#), "Farms must not be active on /markets/browse");
    assert!(
        page.contains(
            r##"<a href="/markets/browse" class="active"><svg class="i"><use href="#i-search"/></svg>Find Markets</a>"##
        ),
        "Find Markets must be active on /markets/browse"
    );
    let crumb = r##"<a class="crumb" href="/markets"><svg class="i sm"><use href="#i-back"/></svg>Farms</a>"##;
    assert!(page.contains(crumb));
}

#[tokio::test]
async fn steady_layout_overview_summary_follows_the_status_strip() {
    use polyfarmer::types::{EnginePhase, OrderStatus};
    use rust_decimal_macros::dec;

    let (app, pw, engine, _) = app_with_leg(OrderStatus::Live { order_id: "ord-yes".into(), price: dec!(0.3) });
    engine.write().await.engine_phase = EnginePhase::Running;
    let cookie = login(&app, &pw).await;
    let (_, overview, _) = get_authed(&app, &cookie, "/").await;
    assert!(overview.contains("Farming 1 market · 1 live order"), "{overview}");

    engine.write().await.order_status.insert("mar_leg".into(), OrderStatus::Idle);
    let (_, strip, _) = get_authed(&app, &cookie, "/status/strip").await;
    assert!(strip.contains(r#"Live orders <b class="num">0</b>"#), "{strip}");
    assert!(strip.contains("Farming 1 market · 0 live orders"), "refresh must supply the updated heading: {strip}");
}

/// Overview on a phone: the paused-legs figure is a pill in the page heading.
/// It sits in a wrapper desktop never draws (a bare `.pill.phone-only` would
/// be drawn there: `.pill` sets its own display), the wrapper is empty when no
/// leg is paused, and the KPI refresh brings the current figure with it.
#[tokio::test]
async fn overview_heading_has_a_paused_legs_pill_that_the_kpi_refresh_keeps_current() {
    let (app, pw, engine, _) = app_with_leg(polyfarmer::types::OrderStatus::Idle);
    let cookie = login(&app, &pw).await;
    let (_, page, _) = get_authed(&app, &cookie, "/").await;
    assert!(page.contains(r#"<span class="phone-only" id="ov-paused"></span>"#), "no leg paused: {page}");
    let (_, kpis, _) = get_authed(&app, &cookie, "/overview/kpis").await;
    let none = r#"<span class="phone-only" id="ov-paused" hx-swap-oob="true"></span>"#;
    assert!(kpis.contains(none), "a refresh must clear the pill: {kpis}");

    engine.write().await.configs[0].paused = true;
    let pill = r#"<span class="pill warn">1 leg paused</span></span>"#;
    let (_, page, _) = get_authed(&app, &cookie, "/").await;
    let (head, _) = page.split_once(r#"id="overview-summary""#).expect("the heading's summary line");
    assert!(head.contains(&format!(r#"<span class="phone-only" id="ov-paused">{pill}"#)), "{head}");
    assert!(head.find("</h1>").unwrap() < head.find(r#"id="ov-paused""#).unwrap(), "after the title, not in it");
    let (_, kpis, _) = get_authed(&app, &cookie, "/overview/kpis").await;
    assert!(kpis.contains(&format!(r#"<span class="phone-only" id="ov-paused" hx-swap-oob="true">{pill}"#)), "{kpis}");
    assert!(kpis.contains("1 leg paused</div>"), "the Markets tile keeps its own line: {kpis}");
}

#[tokio::test]
async fn overview_heading_pill_counts_legs_in_the_plural() {
    let mut legs = bulk_market(0, true);
    legs.iter_mut().for_each(|leg| leg.paused = true);
    let (app, pw, ..) = app_with_legs(legs);
    let cookie = login(&app, &pw).await;
    let (_, page, _) = get_authed(&app, &cookie, "/").await;
    assert!(page.contains(r#"id="ov-paused"><span class="pill warn">2 legs paused</span></span>"#), "{page}");
}

/// Recent fills on a phone are two-line rows: the short form (Overview) is
/// marked `m-rows`, and its trade line says the price. The long form
/// (Positions) is not: it stays the table it is, header row and all. Both name
/// the cells a phone layout places.
#[tokio::test]
async fn fills_tables_are_marked_as_two_line_rows_for_phones() {
    let wallet = "0x00000000000000000000000000000000000000de";
    let (app, pw, _, _, state) = app_state_with_leg(polyfarmer::types::OrderStatus::Idle);
    state.set_wallet_address(Some(wallet.into()));
    let fill = serde_json::from_value(serde_json::json!({
        "type": "TRADE", "side": "BUY", "outcome": "Yes", "price": "0.25", "size": "40", "usdc_size": "10",
        "title": "Will the test pass?", "slug": "test-market",
    }))
    .unwrap();
    state.caches.activity.put(wallet, vec![fill]);
    let cookie = login(&app, &pw).await;

    let (_, recent, _) = get_authed(&app, &cookie, "/overview/fills").await;
    assert!(recent.contains(r#"<table class="tbl fills m-rows compact">"#), "{recent}");
    assert!(recent.contains(r#"<td class="nowrap" data-label="Time">"#), "{recent}");
    assert!(recent.contains(r#"<td class="mkt" data-label="Market">"#), "{recent}");
    assert!(recent.contains(r#"<td class="num" data-label="Price">25¢</td>"#), "{recent}");
    let trade = r#"<span class="pos">BUY</span> 40.00 Yes <span class="phone-only">at 25¢</span></div>"#;
    assert!(recent.contains(trade), "the short form's trade line says the price on a phone: {recent}");
    assert!(!recent.contains(r#"data-label="Side""#), "the short form says the side under the market: {recent}");

    let (_, all, _) = get_authed(&app, &cookie, "/positions/table?tab=trades").await;
    assert!(all.contains(r#"<table class="tbl fills">"#), "{all}");
    assert!(!all.contains("m-rows"), "the long form keeps its header row and columns on a phone: {all}");
    assert!(!all.contains("phone-only"), "the long form has a Price column of its own: {all}");
    for label in ["Time", "Market", "Side", "Outcome", "Price"] {
        assert!(all.contains(&format!(r#"data-label="{label}""#)), "{label}: {all}");
    }
}

/// Logged in, with the CSRF token from Settings: unlike /markets, Settings
/// starts no market lookup, so nothing reaches the network.
async fn authed_on_settings(app: &Router, pw: &str) -> (String, String) {
    let cookie = login(app, pw).await;
    let (_, page, rotated) = get_authed(app, &cookie, "/setup").await;
    (rotated.unwrap_or(cookie), extract_csrf(&page))
}

/// Settings → Notifications (Discord): one row per farmed market plus saved
/// ones no longer farmed; a refused webhook is never echoed back; a saved one
/// shows masked; toggles and Remove save to notify.json at once.
/// Settings' per-market table has a box to tick a whole column, a whole
/// row and the whole table. They carry no name, so a save sends only the
/// per-market boxes, as before.
#[tokio::test]
async fn discord_notifications_table_has_unsaved_bulk_boxes() {
    use polyfarmer::notify::{MarketToggles, NotifySettings};

    let dir = unique_dir();
    let store = CredentialStore::open(&dir).unwrap();
    let pw = "test-password-123".to_string();
    store.set_password(&pw).unwrap();
    let mut saved = NotifySettings::default();
    saved.set_market("0xdead", MarketToggles { fills: true, ..MarketToggles::default() });
    saved.save(&dir).unwrap();
    let app = router(WebState::new(Arc::new(store), empty_engine()));
    let (cookie, _) = authed_on_settings(&app, &pw).await;
    let (_, page, _) = get_authed(&app, &cookie, "/setup").await;
    for bulk in ["all", "fills", "pauses", "orders", "errors", "row"] {
        let tag = format!(r#"<input type="checkbox" data-bulk="{bulk}" aria-label="#);
        assert_eq!(page.matches(&tag).count(), 1, "{bulk}: {page}");
    }
    for col in ["fills", "pauses", "orders", "errors"] {
        assert_eq!(page.matches(&format!(r#"data-col="{col}" />"#)).count(), 1, "{col}: {page}");
    }
}

#[tokio::test]
async fn discord_notifications_save_mask_and_remove() {
    use polyfarmer::notify::{MarketToggles, NotifySettings};
    use polyfarmer::types::{MarketConfig, OrderStatus};
    use rust_decimal_macros::dec;

    let dir = unique_dir();
    let store = CredentialStore::open(&dir).unwrap();
    let pw = "test-password-123".to_string();
    store.set_password(&pw).unwrap();
    let mut saved = NotifySettings::default();
    saved.set_market("0xdead", MarketToggles { fills: true, ..MarketToggles::default() });
    saved.save(&dir).unwrap();
    let engine = empty_engine();
    for (id, side) in [("mar_yes", "Yes"), ("mar_no", "No")] {
        let mut s = engine.try_write().unwrap();
        s.configs.push(MarketConfig {
            id: id.into(),
            url: "https://polymarket.com/event/test-event/test-market".into(),
            label: "Will the test pass?".into(),
            condition_id: "0xABC".into(),
            token_id: format!("tok-{side}"),
            token_label: side.into(),
            tick_size: dec!(0.01),
            distance: dec!(0.02),
            min_depth_between: dec!(500),
            order_size: dec!(100),
            expires_at: chrono::Utc::now() + chrono::Duration::days(7),
            paused: true,
            benchmark_bid: None,
            max_volatility: None,
            expiry_told: None,
        });
        s.order_status.insert(id.into(), OrderStatus::Idle);
    }
    let app = router(WebState::new(Arc::new(store), engine));
    let (cookie, csrf) = authed_on_settings(&app, &pw).await;
    let post = |uri: &'static str, body: String, htmx: bool| {
        let app = app.clone();
        let cookie = cookie.clone();
        async move {
            let mut req = Request::builder()
                .method("POST")
                .uri(uri)
                .header(header::COOKIE, cookie)
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
            if htmx {
                req = req.header("HX-Request", "true");
            }
            let res = app.oneshot(req.body(Body::from(body)).unwrap()).await.unwrap();
            (res.status(), body_string(res).await)
        }
    };
    let file = || NotifySettings::load(&dir).unwrap();

    let (_, page, _) = get_authed(&app, &cookie, "/setup").await;
    assert!(page.contains("Notifications (Discord)"), "{page}");
    assert!(page.contains(r#"type="password" name="url" id="notify-url""#) && page.contains(r#"autocomplete="off""#));
    assert_eq!(page.matches(r#"value="0xabc""#).count(), 1, "both legs share one row: {page}");
    assert!(page.contains(r#"name="m:0" value="0xabc""#) && !page.contains(r#"name="m:2""#), "{page}");
    assert!(page.contains(r#"name="m:1" value="0xdead""#) && page.contains("not farmed"), "{page}");
    assert!(page.contains(r#"name="fills:1" value="on" aria-label="Fills: 0xdead" checked"#), "{page}");
    for line in [
        "Pauses also covers a pause that couldn't be saved, and an order that vanished from Polymarket \
         (cancelled outside Polyfarmer, or a fill we couldn't confirm).",
        "Connection covers outages on any market.",
        "Everything is off until you turn it on.",
    ] {
        assert!(page.contains(line), "{line}");
    }

    // Refused: B1's reason, never the URL.
    let bad = "https://evil.example.com/api/webhooks/1/secret-token-x";
    let (status, panel) = post("/setup/notify/webhook", format!("csrf={csrf}&url={bad}"), true).await;
    assert_eq!(status, StatusCode::OK);
    assert!(panel.contains("Webhook URL host must be an allowed Discord host."), "{panel}");
    assert!(!panel.contains("secret-token-x") && !panel.contains("evil.example.com"), "{panel}");
    assert!(file().webhook.is_none());

    // Saved: masked; sending is off here (no sender), so the test says so.
    let good = "https://discord.com/api/webhooks/123/fake-token-abcd";
    let (_, panel) = post("/setup/notify/webhook", format!("csrf={csrf}&url={good}"), true).await;
    assert!(panel.contains("Webhook saved.") && panel.contains("discord.com/api/webhooks/123/••••abcd"), "{panel}");
    assert!(!panel.contains("fake-token-abcd"), "{panel}");
    assert!(panel.contains("Sending is off in this preview.") && panel.contains("Replace webhook"), "{panel}");
    assert_eq!(file().webhook, Some(good.parse().unwrap()));
    let (_, panel) = post("/setup/notify/test", format!("csrf={csrf}"), true).await;
    assert!(panel.contains("alert err") && panel.contains("Sending is off in this preview."), "{panel}");

    // Toggles: one save; a market not farmed and not saved can't be added,
    // and a saved one turned all off is dropped.
    let toggles = format!("csrf={csrf}&engine=on&m:0=0xabc&fills:0=on&pauses:0=on&m:1=0xdead&m:2=0xnew&fills:2=on");
    let (_, panel) = post("/setup/notify", toggles, true).await;
    assert!(panel.contains("Notifications saved."), "{panel}");
    let s = file();
    assert!(s.global.engine && !s.global.connection && !s.global.daily_summary, "{s:?}");
    assert_eq!(s.markets.len(), 1, "{s:?}");
    assert_eq!(s.markets["0xabc"], MarketToggles { fills: true, pauses: true, ..MarketToggles::default() });
    let (_, page, _) = get_authed(&app, &cookie, "/setup").await;
    assert!(page.contains(r#"id="notify-engine" checked"#) && !page.contains(r#"id="notify-daily" checked"#));
    assert!(page.contains(r#"name="pauses:0" value="on" aria-label="Pauses and expiry: Will the test pass?" checked"#));
    assert!(!page.contains("not farmed"), "0xdead dropped: {page}");

    // A bad CSRF token or a non-htmx post changes nothing.
    let before = file();
    let (_, panel) = post("/setup/notify/webhook/remove", "csrf=wrong".into(), true).await;
    assert!(panel.contains("Invalid session"), "{panel}");
    let (status, _) = post("/setup/notify", format!("csrf={csrf}"), false).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(file(), before);

    // Remove.
    let (_, panel) = post("/setup/notify/webhook/remove", format!("csrf={csrf}"), true).await;
    assert!(panel.contains("Webhook removed.") && panel.contains(">Webhook URL</label>"), "{panel}");
    assert!(file().webhook.is_none() && file().global.engine, "only the webhook goes");
}

/// Every field of the notifications toggles form in `page`, as a form body
/// with every box checked.
fn toggles_body_all_on(page: &str) -> String {
    let start = page.find(r#"action="/setup/notify""#).expect("toggles form");
    let form = &page[start..start + page[start..].find("</form>").unwrap()];
    let mut fields = Vec::new();
    for chunk in form.split("name=\"").skip(1) {
        let (name, rest) = chunk.split_once('"').unwrap();
        let value = rest.split_once("value=\"").map_or("on", |(_, v)| v.split_once('"').unwrap().0);
        fields.push(format!("{name}={value}"));
    }
    fields.join("&")
}

/// About 200 farmed markets, every type on: the form stays under the body
/// limit and saves. Its field names carry no ids, which only travel once
/// per row; a made-up or out-of-range field is refused.
#[tokio::test]
async fn notifications_for_two_hundred_markets_save() {
    use polyfarmer::notify::NotifySettings;
    use polyfarmer::types::{MarketConfig, OrderStatus};
    use rust_decimal_macros::dec;

    let dir = unique_dir();
    let store = CredentialStore::open(&dir).unwrap();
    let pw = "test-password-123".to_string();
    store.set_password(&pw).unwrap();
    let engine = empty_engine();
    for n in 0..200u32 {
        let mut s = engine.try_write().unwrap();
        let id = format!("mar_{n}");
        s.configs.push(MarketConfig {
            id: id.clone(),
            url: "https://polymarket.com/event/test-event/test-market".into(),
            label: format!("Market number {n}, with a fairly long title as Polymarket's are?"),
            condition_id: format!("0x{n:064x}"),
            token_id: format!("tok-{n}"),
            token_label: "Yes".into(),
            tick_size: dec!(0.01),
            distance: dec!(0.02),
            min_depth_between: dec!(500),
            order_size: dec!(100),
            expires_at: chrono::Utc::now() + chrono::Duration::days(7),
            paused: true,
            benchmark_bid: None,
            max_volatility: None,
            expiry_told: None,
        });
        s.order_status.insert(id, OrderStatus::Idle);
    }
    let app = router(WebState::new(Arc::new(store), engine));
    let (cookie, _) = authed_on_settings(&app, &pw).await;
    let (_, page, _) = get_authed(&app, &cookie, "/setup").await;
    let body = toggles_body_all_on(&page);
    let post = |body: String| {
        let app = app.clone();
        let cookie = cookie.clone();
        async move {
            let req = Request::builder()
                .method("POST")
                .uri("/setup/notify")
                .header(header::COOKIE, cookie)
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .header("HX-Request", "true")
                .body(Body::from(body))
                .unwrap();
            app.oneshot(req).await.unwrap().status()
        }
    };
    assert_eq!(post(body.clone()).await, StatusCode::OK, "{} bytes", body.len());
    let saved = NotifySettings::load(&dir).unwrap();
    assert_eq!(saved.markets.len(), 200);
    assert!(saved.markets.values().all(|t| t.fills && t.pauses && t.orders && t.errors));
    assert!(saved.global.connection && saved.global.engine && saved.global.daily_summary);

    for extra in ["fills:200=on", "fills:x=on", "made_up=1", "orders:-1=on", "m:=0xabc"] {
        assert_eq!(post(format!("{body}&{extra}")).await, StatusCode::BAD_REQUEST, "{extra}");
    }
    assert_eq!(NotifySettings::load(&dir).unwrap(), saved, "a refused form changes nothing");
}

/// An unreadable notify.json is shown on Settings, and a save doesn't
/// overwrite it until it reads again.
#[tokio::test]
async fn an_unreadable_notify_file_is_shown_and_left_alone() {
    let dir = unique_dir();
    let store = CredentialStore::open(&dir).unwrap();
    let pw = "test-password-123".to_string();
    store.set_password(&pw).unwrap();
    std::fs::write(dir.join("notify.json"), "{ broken").unwrap();
    let app = router(WebState::new(Arc::new(store), empty_engine()));
    let (cookie, csrf) = authed_on_settings(&app, &pw).await;
    let (_, page, _) = get_authed(&app, &cookie, "/setup").await;
    assert!(page.contains("Notifications are off: ") && page.contains("notify.json could not be read"), "{page}");
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/setup/notify")
                .header(header::COOKIE, &cookie)
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .header("HX-Request", "true")
                .body(Body::from(format!("csrf={csrf}&engine=on")))
                .unwrap(),
        )
        .await
        .unwrap();
    let panel = body_string(res).await;
    assert!(panel.contains("Fix or delete it, then save Settings again."), "{panel}");
    assert_eq!(std::fs::read_to_string(dir.join("notify.json")).unwrap(), "{ broken");
}

/// Settings > Notifications: the dashboard address for alert links is saved
/// with the toggles. Empty goes back to this computer's address, shown as the
/// placeholder; a bad one saves nothing at all; a form from before the field
/// existed leaves it alone.
#[tokio::test]
async fn the_dashboard_address_for_links_saves_with_the_notifications() {
    use polyfarmer::notify::{DashboardUrl, GlobalToggles, Notifications, NotifySettings};

    let dir = unique_dir();
    let store = CredentialStore::open(&dir).unwrap();
    let pw = "test-password-123".to_string();
    store.set_password(&pw).unwrap();
    let notify =
        Notifications::load(dir.clone(), None).with_local_link(DashboardUrl::from_bind("0.0.0.0:18004").unwrap());
    let app = router(WebState::new(Arc::new(store), empty_engine()).with_notifications(notify));
    let (cookie, csrf) = authed_on_settings(&app, &pw).await;
    let post = |body: String| {
        let app = app.clone();
        let cookie = cookie.clone();
        async move {
            let req = Request::builder()
                .method("POST")
                .uri("/setup/notify")
                .header(header::COOKIE, cookie)
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .header("HX-Request", "true")
                .body(Body::from(body))
                .unwrap();
            let res = app.oneshot(req).await.unwrap();
            assert_eq!(res.status(), StatusCode::OK);
            body_string(res).await
        }
    };
    let file = || NotifySettings::load(&dir).unwrap();
    let field = |value: &str, placeholder: &str| {
        format!(
            r#"<input class="input mono" type="url" name="dashboard_url" value="{value}" id="notify-dashboard-url" placeholder="{placeholder}""#
        )
    };
    let local = "http://localhost:18004";

    // Nothing saved: empty, with this computer's address as the placeholder.
    let (_, page, _) = get_authed(&app, &cookie, "/setup").await;
    assert!(page.contains(&field("", local)), "{page}");
    assert!(page.contains(r#"<label class="label" for="notify-dashboard-url">Dashboard address for links</label>"#));
    assert!(page.contains(
        "Discord alert links open this address. Empty uses this computer's dashboard address; enter your own \
         (a domain or a Tailscale link) to open it from elsewhere."
    ));
    let form = &page[page.find(r#"action="/setup/notify""#).unwrap()..];
    assert!(form[..form.find("</form>").unwrap()].contains(r#"name="dashboard_url""#), "inside the toggles form");

    // A good address: saved with the toggles, path and query dropped.
    let good = enc("https://Bot.Example.com:8443/markets?x=1#top");
    let panel = post(format!("csrf={csrf}&engine=on&dashboard_url={good}")).await;
    assert!(panel.contains("Notifications saved."), "{panel}");
    // The placeholder stays this computer's address: what clearing the field gives.
    assert!(panel.contains(&field("https://bot.example.com:8443", local)), "{panel}");
    let saved = file();
    assert_eq!(saved.dashboard_url.as_ref().map(DashboardUrl::as_str), Some("https://bot.example.com:8443"));
    assert!(saved.global.engine);
    let (_, page, _) = get_authed(&app, &cookie, "/setup").await;
    assert!(page.contains(r#"value="https://bot.example.com:8443""#), "{page}");

    // Bad addresses: the reason, the saved address still shown (what was
    // typed may hold a password), and nothing saved, not even the toggles.
    for (bad, why) in [
        ("ftp://x", "The address must start with http:// or https://."),
        ("not a url", "The address must start with http:// or https://."),
        ("https://user:secret@bot.example.com", "The address can&#39;t contain a user name or password."),
    ] {
        let panel = post(format!("csrf={csrf}&connection=on&dashboard_url={}", enc(bad))).await;
        assert!(panel.contains(&format!(r#"<div class="alert err" role="alert">{why}</div>"#)), "{bad}: {panel}");
        assert!(panel.contains(&field("https://bot.example.com:8443", local)), "{panel}");
        assert!(!panel.contains("secret"), "a refused address is not echoed: {panel}");
        assert!(panel.contains("alert err") && !panel.contains("Notifications saved."), "{panel}");
        assert_eq!(file(), saved, "{bad}");
    }

    // A form without the field (a page loaded before it existed) keeps it.
    let panel = post(format!("csrf={csrf}&connection=on")).await;
    assert!(panel.contains("Notifications saved."), "{panel}");
    let kept = file();
    assert_eq!(kept.dashboard_url, saved.dashboard_url);
    assert_eq!(kept.global, GlobalToggles { connection: true, engine: false, daily_summary: false });

    // Empty: cleared, back to this computer's address.
    let panel = post(format!("csrf={csrf}&connection=on&dashboard_url=+")).await;
    assert!(panel.contains("Notifications saved.") && panel.contains(&field("", local)), "{panel}");
    assert_eq!(file().dashboard_url, None);
}

mod market_alerts_drawer {
    use super::*;
    use polyfarmer::notify::{GlobalToggles, MarketToggles, Notifications, NotifySettings};
    use polyfarmer::types::OrderStatus;

    const ALERTS: &str = "/markets/group/0xabc/alerts";
    const SAVED: &str = r#"{"pf-saved":"Discord alerts saved"}"#;

    fn with_webhook() -> NotifySettings {
        NotifySettings {
            webhook: Some("https://discord.com/api/webhooks/123/fake-token-abcd".parse().unwrap()),
            ..NotifySettings::default()
        }
    }

    fn app_with_alerts(settings: &NotifySettings) -> (Router, String, std::path::PathBuf) {
        let (_, pw, _, path, state) = app_state_with_leg(OrderStatus::Idle);
        let dir = path.parent().unwrap().to_path_buf();
        settings.save(&dir).unwrap();
        (router(state.with_notifications(Notifications::load(dir.clone(), None))), pw, dir)
    }

    async fn post(app: &Router, cookie: &str, uri: &str, body: String, htmx: bool) -> axum::response::Response {
        let mut req = Request::builder()
            .method("POST")
            .uri(uri)
            .header(header::COOKIE, cookie)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
        if htmx {
            req = req.header("HX-Request", "true");
        }
        app.clone().oneshot(req.body(Body::from(body)).unwrap()).await.unwrap()
    }

    #[tokio::test]
    async fn polish_drawer_uses_the_settings_labels() {
        let (app, pw, _) = app_with_alerts(&with_webhook());
        let cookie = login(&app, &pw).await;
        let drawer = body_string(htmx_request(&app, "GET", ALERTS, Some(&cookie)).await).await;
        for label in ["Fills", "Pauses &amp; expiry", "Orders placed &amp; cancelled", "Errors &amp; rejections"] {
            assert!(drawer.contains(&format!(" /> {label}</label>")), "missing drawer label: {label}");
        }
    }

    #[tokio::test]
    async fn polish_drawer_explains_both_sides_only_for_two_legs() {
        let (_, pw, engine, path, state) = app_state_with_leg(OrderStatus::Idle);
        let dir = path.parent().unwrap().to_path_buf();
        let mut settings = with_webhook();
        settings.set_market("0xdead", MarketToggles { fills: true, ..MarketToggles::default() });
        settings.save(&dir).unwrap();
        let app = router(state.with_notifications(Notifications::load(dir, None)));
        let cookie = login(&app, &pw).await;
        let help = "Applies to both sides.";
        for uri in [ALERTS, "/markets/group/0xdead/alerts"] {
            let res = htmx_request(&app, "GET", uri, Some(&cookie)).await;
            assert_eq!(res.status(), StatusCode::OK);
            assert!(!body_string(res).await.contains(help), "{uri} has fewer than two legs");
        }

        {
            let mut s = engine.write().await;
            let mut leg = s.configs[0].clone();
            leg.id = "mar_leg_no".into();
            leg.condition_id = "0xABC".into();
            leg.token_id = "456".into();
            leg.token_label = "No".into();
            leg.paused = true;
            s.configs.push(leg);
        }
        let res = htmx_request(&app, "GET", ALERTS, Some(&cookie)).await;
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(body_string(res).await.matches(help).count(), 1, "two legs share the alert settings");
    }

    /// Start can add a second leg on the same token; that is one side.
    #[tokio::test]
    async fn two_legs_on_one_side_are_not_both_sides() {
        let (_, pw, engine, path, state) = app_state_with_leg(OrderStatus::Idle);
        let dir = path.parent().unwrap().to_path_buf();
        with_webhook().save(&dir).unwrap();
        let app = router(state.with_notifications(Notifications::load(dir, None)));
        let cookie = login(&app, &pw).await;
        {
            let mut s = engine.write().await;
            let mut leg = s.configs[0].clone();
            leg.id = "mar_leg_yes_2".into();
            leg.paused = true;
            s.configs.push(leg);
        }
        let res = htmx_request(&app, "GET", ALERTS, Some(&cookie)).await;
        assert_eq!(res.status(), StatusCode::OK);
        assert!(!body_string(res).await.contains("Applies to both sides."), "both legs are on one token");
    }

    #[tokio::test]
    async fn polish_drawer_links_to_notification_settings() {
        // Without a webhook the drawer's own setup line is the one link
        // (`without_webhook_links_to_settings_once`).
        for settings in [with_webhook()] {
            let (app, pw, _) = app_with_alerts(&settings);
            let cookie = login(&app, &pw).await;
            let drawer = body_string(htmx_request(&app, "GET", ALERTS, Some(&cookie)).await).await;
            assert!(
                drawer.contains(r#"Webhook and general alerts: <a href="/setup#notify-panel">Settings</a>"#),
                "missing Settings footer"
            );
        }
    }

    #[tokio::test]
    async fn polish_bell_uses_the_active_class_only_when_alerts_are_enabled() {
        let mut settings = with_webhook();
        settings.set_market("0xabc", MarketToggles { fills: true, ..MarketToggles::default() });
        let (_, pw, engine, path, state) = app_state_with_leg(OrderStatus::Idle);
        let dir = path.parent().unwrap().to_path_buf();
        settings.save(&dir).unwrap();
        {
            let mut s = engine.write().await;
            let mut leg = s.configs[0].clone();
            leg.id = "mar_leg_off".into();
            leg.condition_id = "0xdef".into();
            leg.token_id = "456".into();
            s.configs.push(leg);
        }
        let app = router(state.with_notifications(Notifications::load(dir, None)));
        let cookie = login(&app, &pw).await;

        // Render without yielding to the background Gamma cache refresh.
        tokio::task::unconstrained(async {
            let (status, farms, _) = get_authed(&app, &cookie, "/markets/table").await;
            assert_eq!(status, StatusCode::OK);
            for (cid, classes) in [("0xabc", "market-alerts is-on"), ("0xdef", "market-alerts")] {
                let uri = format!("/markets/view/position?cid={cid}");
                let (status, position, _) = get_authed(&app, &cookie, &uri).await;
                assert_eq!(status, StatusCode::OK);
                for (html, prefix) in [(&farms, "mkt"), (&position, "pos")] {
                    let id = format!(r#"id="{prefix}-{cid}-alerts""#);
                    let button = html.split('<').find(|tag| tag.starts_with("button ") && tag.contains(&id)).unwrap();
                    assert!(button.contains(&format!(r#"class="{classes}""#)), "{button}");
                }
            }
        })
        .await;
    }

    #[tokio::test]
    async fn shows_saved_boxes_and_writes_only_the_chosen_market() {
        let mut settings = with_webhook();
        settings.global = GlobalToggles { connection: true, engine: true, daily_summary: true };
        settings.set_market("0xabc", MarketToggles { fills: true, errors: true, ..MarketToggles::default() });
        settings.set_market("0xdead", MarketToggles { pauses: true, ..MarketToggles::default() });
        let (app, pw, dir) = app_with_alerts(&settings);
        let cookie = login(&app, &pw).await;

        let resp = htmx_request(&app, "GET", "/markets/group/0xABC/alerts", Some(&cookie)).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let drawer = body_string(resp).await;
        assert!(drawer.contains("Will the test pass?") && !drawer.contains("fake-token-abcd"));
        let boxes: Vec<_> =
            drawer.split('<').filter(|tag| tag.starts_with("input ") && tag.contains("checkbox")).collect();
        assert_eq!(boxes.len(), 4);
        for (name, checked) in [("fills", true), ("pauses", false), ("orders", false), ("errors", true)] {
            let field = boxes.iter().find(|tag| tag.contains(&format!(r#"name="{name}""#))).unwrap();
            assert_eq!(field.contains(" checked"), checked, "{field}");
        }

        let csrf = extract_csrf(&drawer);
        for fields in ["&pauses=true&orders=true", "&pauses=true&orders=true", ""] {
            let resp = post(&app, &cookie, ALERTS, format!("csrf={csrf}{fields}"), true).await;
            assert_eq!(resp.status(), StatusCode::OK);
            assert_eq!(resp.headers()["HX-Trigger"], SAVED);
            if fields.is_empty() {
                settings.markets.remove("0xabc");
            } else {
                settings.set_market("0xabc", MarketToggles { pauses: true, orders: true, ..MarketToggles::default() });
            }
            assert_eq!(NotifySettings::load(&dir).unwrap(), settings);
        }

        let saved_only = "/markets/group/0xDEAD/alerts";
        assert_eq!(htmx_request(&app, "GET", saved_only, Some(&cookie)).await.status(), StatusCode::OK);
        let resp = post(&app, &cookie, saved_only, format!("csrf={csrf}"), true).await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(resp.headers()["HX-Trigger"], SAVED);
        settings.markets.remove("0xdead");
        assert_eq!(NotifySettings::load(&dir).unwrap(), settings);
        assert_eq!(htmx_request(&app, "GET", saved_only, Some(&cookie)).await.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn refuses_missing_htmx_bad_csrf_and_unknown_markets() {
        let settings = with_webhook();
        let (app, pw, dir) = app_with_alerts(&settings);
        let (cookie, csrf) = authed_on_settings(&app, &pw).await;
        assert_eq!(get_authed(&app, &cookie, ALERTS).await.0, StatusCode::SEE_OTHER);
        let resp = post(&app, &cookie, ALERTS, format!("csrf={csrf}&fills=true"), false).await;
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        let resp = post(&app, &cookie, ALERTS, "csrf=wrong&fills=true".into(), true).await;
        assert!(resp.headers().get("HX-Trigger").is_none());
        assert!(body_string(resp).await.contains("Invalid session"));

        let unknown = "/markets/group/0xdef/alerts";
        assert_eq!(htmx_request(&app, "GET", unknown, Some(&cookie)).await.status(), StatusCode::NOT_FOUND);
        let resp = post(&app, &cookie, unknown, format!("csrf={csrf}&fills=true"), true).await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        assert_eq!(NotifySettings::load(&dir).unwrap(), settings);
    }

    #[tokio::test]
    async fn without_webhook_shows_setup_instead_of_saving() {
        let settings = NotifySettings::default();
        let (app, pw, dir) = app_with_alerts(&settings);
        let (cookie, csrf) = authed_on_settings(&app, &pw).await;
        let get = htmx_request(&app, "GET", ALERTS, Some(&cookie)).await;
        let post = post(&app, &cookie, ALERTS, format!("csrf={csrf}&fills=true"), true).await;
        for resp in [get, post] {
            assert_eq!(resp.status(), StatusCode::OK);
            assert!(resp.headers().get("HX-Trigger").is_none());
            let drawer = body_string(resp).await;
            assert_eq!(drawer.matches("Set up Discord first:").count(), 1);
            assert!(drawer.contains(r#"href="/setup#notify-panel">Settings &gt; Notifications (Discord)"#));
            assert!(!drawer.contains("checkbox") && !drawer.contains(r#"type="submit""#));
        }
        assert_eq!(NotifySettings::load(&dir).unwrap(), settings);
    }

    /// Without a webhook the drawer has one pointer to Settings, not a
    /// second footer link beside it.
    #[tokio::test]
    async fn without_webhook_links_to_settings_once() {
        let (app, pw, _dir) = app_with_alerts(&NotifySettings::default());
        let (cookie, _) = authed_on_settings(&app, &pw).await;
        let drawer = body_string(htmx_request(&app, "GET", ALERTS, Some(&cookie)).await).await;
        assert_eq!(drawer.matches("/setup#notify-panel").count(), 1, "{drawer}");
        assert!(!drawer.contains("Webhook and general alerts"), "{drawer}");
    }

    #[tokio::test]
    async fn shows_the_settings_error_when_the_notify_file_is_unreadable() {
        let (_, pw, _, path, state) = app_state_with_leg(OrderStatus::Idle);
        let dir = path.parent().unwrap();
        let file = dir.join("notify.json");
        std::fs::write(&file, "{ broken").unwrap();
        let app = router(state.with_notifications(Notifications::load(dir.to_path_buf(), None)));
        let (cookie, csrf) = authed_on_settings(&app, &pw).await;
        let (_, settings, _) = get_authed(&app, &cookie, "/setup").await;
        let error = settings.split_once("Notifications are off: ").unwrap().1.split_once("</div>").unwrap().0;

        let get = htmx_request(&app, "GET", ALERTS, Some(&cookie)).await;
        let post = post(&app, &cookie, ALERTS, format!("csrf={csrf}&fills=true"), true).await;
        for resp in [get, post] {
            assert_eq!(resp.status(), StatusCode::OK);
            assert!(resp.headers().get("HX-Trigger").is_none());
            let drawer = body_string(resp).await;
            assert!(drawer.contains(&format!("Notifications are off: {error}")));
            assert!(!drawer.contains(r#"type="submit""#));
        }
        assert_eq!(std::fs::read_to_string(file).unwrap(), "{ broken");
    }

    #[tokio::test]
    async fn farms_and_position_buttons_show_the_market_alert_state() {
        let off = NotifySettings::default();
        let mut on = with_webhook();
        on.set_market("0xABC", MarketToggles { fills: true, errors: true, ..MarketToggles::default() });
        let mut views = Vec::new();
        for (settings, title, enabled) in [(&off, "off", false), (&on, "Fills, Errors", true)] {
            let (app, pw, _) = app_with_alerts(settings);
            let cookie = login(&app, &pw).await;
            views.push((app, cookie, title, enabled));
        }

        // The views schedule a Gamma cache refresh; keep this current-thread test from yielding to it.
        tokio::task::unconstrained(async {
            for (app, cookie, title, enabled) in views {
                for uri in ["/markets/table", "/markets/view/position?cid=0xabc"] {
                    let (status, html, _) = get_authed(&app, &cookie, uri).await;
                    assert_eq!(status, StatusCode::OK);
                    let button = html
                        .split("<button")
                        .skip(1)
                        .find(|button| button.contains(&format!(r#"hx-get="{ALERTS}""#)))
                        .unwrap_or_else(|| panic!("no Discord button in {uri}"));
                    assert!(button.contains(&format!(r#"title="Discord alerts: {title}""#)), "{button}");
                    assert!(button.contains(r##"hx-target="#pf-drawer""##), "{button}");
                    assert_eq!(button.contains("<circle"), enabled, "{button}");
                }
            }
        })
        .await;
    }
}

/// A pasted farm setup: the raw "Copy for Discord" text of a farm.
const PASTED_SETUP: &str = "```https://polymarket.com/event/e/m```\n\
**`$150.00` ~ `333` Yes** @`45¢`\n\
> Depth **`$250.00`** · **`±5¢`** · no expiry\n\
> Zone: **no**";

/// POST `text` to the paste route, as the paste boxes do.
async fn post_paste(app: &Router, cookie: &str, csrf: &str, text: &str) -> axum::response::Response {
    let body = format!("csrf={csrf}&text={}", enc(text));
    let req = Request::builder()
        .method("POST")
        .uri("/markets/paste")
        .header(header::COOKIE, cookie)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
    app.clone().oneshot(req.body(Body::from(body)).unwrap()).await.unwrap()
}

/// The paste result and the password form render at their POST address, so
/// a reload, Back or bookmark asks for it by GET: that goes back to the page
/// with the form, never to a bare 405.
#[tokio::test]
async fn a_get_of_a_form_post_address_goes_back_to_its_page() {
    let (app, pw) = test_app();
    let cookie = login(&app, &pw).await;
    for (path, page) in [("/markets/paste", "/markets/browse"), ("/setup/password", "/setup")] {
        let (status, location, _) = get_no_follow(&app, &cookie, path).await;
        assert!(status.is_redirection(), "{path}: {status}");
        assert_eq!(location.as_deref(), Some(page), "{path}");
    }
    let res = app.clone().oneshot(Request::builder().uri("/markets/paste").body(Body::empty()).unwrap()).await.unwrap();
    assert_eq!(res.headers().get(header::LOCATION).unwrap(), "/login", "still login-only");
}

/// A market link without a slug, or with one Polymarket can't have, shows
/// the dashboard's own error view, never a bare 400 or Polymarket's error
/// page. Neither reaches the network.
#[tokio::test]
async fn a_market_link_without_a_usable_slug_shows_the_error_view() {
    let (app, pw) = test_app();
    let cookie = login(&app, &pw).await;
    for path in ["/markets/view", "/markets/view?side=1", "/markets/view?slug=%3Cscript%3E", "/markets/view?slug=a/b"] {
        let (status, page, _) = get_authed(&app, &cookie, path).await;
        assert_eq!(status, StatusCode::OK, "{path}: {page}");
        assert!(page.contains("look like a Polymarket market link"), "{path}: {page}");
        assert!(page.contains(r#"action="/markets/resolve""#) && page.contains("</nav>"), "{path}: the shell");
    }
}

/// A link naming an outcome that isn't a number (side=No), is blank, or is
/// past the market's two outcomes shows the error view, never an order form
/// for another outcome. Refused before any lookup.
#[tokio::test]
async fn a_market_link_with_an_unreadable_outcome_opens_no_order_form() {
    let (app, pw) = test_app();
    let cookie = login(&app, &pw).await;
    for side in ["No", "abc", "-1", "1.5", "", "%20", "7", "2"] {
        let (status, page, _) =
            get_authed(&app, &cookie, &format!("/markets/view?slug=will-x-happen&side={side}")).await;
        assert_eq!(status, StatusCode::OK, "{side}: {page}");
        assert!(
            page.contains("doesn&#39;t name an outcome") || page.contains("doesn't name an outcome"),
            "{side}: {page}"
        );
        assert!(!page.contains("/markets/start"), "{side}: no order form");
    }
}

/// A key-shaped slug in a market link goes to the clean refusal page, as a
/// pasted key does, before any lookup.
#[tokio::test]
async fn a_key_shaped_market_link_goes_to_the_refusal_page() {
    let (app, pw) = test_app();
    let cookie = login(&app, &pw).await;
    let key = "cd".repeat(32);
    for slug in [key.clone(), format!("0x{key}"), format!("will-{key}")] {
        let (status, location, _) = get_no_follow(&app, &cookie, &format!("/markets/view?slug={slug}&side=1")).await;
        assert!(status.is_redirection(), "{slug}: {status}");
        assert_eq!(location.as_deref(), Some("/markets/resolve?notice=key"), "{slug}");
    }
}

#[tokio::test]
async fn pasting_a_setup_needs_a_login() {
    let (app, _) = test_app();
    let res = post_paste(&app, "", "", PASTED_SETUP).await;
    assert!(res.status().is_redirection(), "got {}", res.status());
    assert_eq!(res.headers().get(header::LOCATION).unwrap(), "/login");
}

/// Text it can't open shows why on Find Markets, without quoting the text.
/// None of these reach the network.
#[tokio::test]
async fn a_paste_without_a_market_link_says_why_on_find_markets() {
    let (app, pw) = test_app();
    let (cookie, csrf) = authed_with_csrf(&app, &pw).await;
    let paste = |text: String| post_form(&app, &cookie, "/markets/paste", format!("csrf={csrf}&text={}", enc(&text)));
    let (status, page) = paste("hello there".into()).await;
    assert_eq!(status, StatusCode::OK);
    assert!(page.contains(r#"id="paste-error""#) && page.contains("no Polymarket market link"), "{page}");
    assert!(page.contains(r#"id="paste-setup-form""#) && !page.contains("hello there"), "{page}");

    let long = format!("{PASTED_SETUP}\n{}", "x".repeat(5000));
    let (status, page) = paste(long).await;
    assert_eq!(status, StatusCode::OK);
    assert!(page.contains("too long for a farm setup"), "{page}");

    let (status, page) = post_form(&app, &cookie, "/markets/paste", format!("csrf={csrf}")).await;
    assert_eq!(status, StatusCode::OK);
    assert!(page.contains(r#"id="paste-error""#), "{page}");
}

/// A key-shaped paste goes to the clean refusal page, never further; a market
/// link alone opens the market as a pasted link does, with the normal defaults.
#[tokio::test]
async fn a_pasted_key_is_refused_and_a_link_alone_opens_the_market() {
    let (app, pw) = test_app();
    let (cookie, csrf) = authed_with_csrf(&app, &pw).await;
    let res = post_paste(&app, &cookie, &csrf, &format!("{PASTED_SETUP}\n0x{}", "ab".repeat(32))).await;
    assert_eq!(res.headers().get(header::LOCATION).unwrap(), "/markets/resolve?notice=key");

    let res = post_paste(&app, &cookie, &csrf, "  https://polymarket.com/event/some-event/some-market?tid=1 \n").await;
    assert!(res.status().is_redirection(), "got {}", res.status());
    assert_eq!(res.headers().get(header::LOCATION).unwrap(), "/markets/view?slug=some-market");
}

/// Pasted text travels in a POST body with the CSRF token, never in a URL.
#[tokio::test]
async fn pasting_posts_the_text_with_the_csrf_token() {
    let (app, pw) = test_app();
    let (cookie, csrf) = authed_with_csrf(&app, &pw).await;
    let link = "https://polymarket.com/event/some-event/some-market";
    let (status, location, _) =
        post_no_follow(&app, &cookie, "/markets/paste", format!("csrf={csrf}&text={}", enc(link))).await;
    assert!(status.is_redirection(), "got {status}");
    assert_eq!(location.as_deref(), Some("/markets/view?slug=some-market"));
    let (_, location, page) =
        post_no_follow(&app, &cookie, "/markets/paste", format!("csrf=wrong&text={}", enc(link))).await;
    assert!(location.is_none() && page.contains("Invalid session"), "{page}");
    let (status, location, _) = get_no_follow(&app, &cookie, &format!("/markets/paste?text={}", enc(link))).await;
    assert!(status.is_redirection(), "got {status}");
    assert_eq!(location.as_deref(), Some("/markets/browse"), "a GET never opens the text");
}

/// The box posts with the CSRF token and has no length cap that would cut a
/// paste short (the length is checked whole, in the page and the server).
#[tokio::test]
async fn find_markets_paste_box_posts_without_a_length_cap() {
    let (app, pw) = test_app();
    let cookie = login(&app, &pw).await;
    let (_, page, _) = get_authed(&app, &cookie, "/markets/browse").await;
    let form = page.split_once(r#"id="paste-setup-form""#).unwrap().1.split_once("</form>").unwrap().0;
    assert!(form.contains(r#"method="post""#) && form.contains(r#"name="csrf""#), "{form}");
    assert!(!form.contains("maxlength"), "{form}");
}

/// Find Markets offers the Paste setup box, posting to the paste route.
#[tokio::test]
async fn find_markets_has_a_paste_setup_box() {
    let (app, pw) = test_app();
    let cookie = login(&app, &pw).await;
    let (status, page, _) = get_authed(&app, &cookie, "/markets/browse").await;
    assert_eq!(status, StatusCode::OK);
    assert!(page.contains(r#"id="paste-setup-form""#) && page.contains(r#"action="/markets/paste""#), "{page}");
    assert!(page.contains(r#"name="text""#) && !page.contains(r#"id="paste-error""#), "{page}");
}

/// The tag in `page` that has `attr` (an attribute, or the text right after it).
fn tag_with<'a>(page: &'a str, attr: &str) -> &'a str {
    let at = page.find(attr).unwrap_or_else(|| panic!("no {attr} in the page"));
    let start = page[..at].rfind('<').unwrap();
    let end = at + page[at..].find('>').unwrap();
    &page[start..=end]
}

/// The filter panel is a plain GET form, so it works without JavaScript and
/// every filter lands in the page URL. It shows the filters the URL set,
/// leaves out values it dropped, and the first results request carries them.
#[tokio::test]
async fn find_markets_filters_follow_the_page_url() {
    let (app, pw) = test_app();
    let cookie = login(&app, &pw).await;
    let url = "/markets/browse?q=btc&tag=crypto&tag=bogus&yes_min=30&yes_max=75&liq_min=10000&reward_min=abc\
               &left=7d&hide_farmed=1&show_zero=1";
    let (status, page, _) = get_authed(&app, &cookie, url).await;
    assert_eq!(status, StatusCode::OK);
    let form = tag_with(&page, r#"id="browse-form""#);
    assert!(form.contains(r#"method="get""#) && form.contains(r#"action="/markets/browse""#), "{form}");
    assert!(page.contains(r#"<details class="browse-filters" id="browse-filters">"#), "{page}");

    assert!(tag_with(&page, r#"value="crypto""#).contains("checked"));
    assert!(!tag_with(&page, r#"value="politics""#).contains("checked"));
    assert!(!page.contains("bogus"), "an unknown category is dropped: {page}");
    assert!(tag_with(&page, r#"name="yes_min""#).contains(r#"value="30""#));
    assert!(tag_with(&page, r#"name="yes_max""#).contains(r#"value="75""#));
    assert!(tag_with(&page, r#"name="liq_min""#).contains(r#"value="10000""#));
    assert!(tag_with(&page, r#"name="reward_min""#).contains(r#"value="""#), "a bad value shows as dropped");
    assert!(tag_with(&page, r#"value="7d""#).contains("selected"));
    assert!(tag_with(&page, r#"name="hide_farmed""#).contains("checked"));
    assert!(tag_with(&page, r#"name="show_zero""#).contains("checked"));
    // Category, Yes price, liquidity, time left and hide farmed.
    assert!(page.contains(r#"<span id="browse-filter-count" class="filter-count">5</span>"#), "{page}");
    assert!(
        page.contains(
            r#"hx-get="/markets/browse/results?q=btc&sort=rate_per_day&dir=DESC&tag=crypto&yes_min=30&yes_max=75&liq_min=10000&left=7d&hide_farmed=1&show_zero=1""#
        ),
        "{page}"
    );
    // Presets and Clear keep the search.
    for preset in [">My picks</a>", ">Safe</a>", ">High reward</a>"] {
        let link = tag_with(&page, preset);
        assert!(link.contains("q=btc"), "{link}");
    }
    assert!(
        page.contains(r#"href="/markets/browse?q=btc&#38;sort=rate_per_day&#38;dir=DESC">Clear filters</a>"#),
        "{page}"
    );
}

/// A bad filter value in the page link is dropped before the results request,
/// so the page itself says which ones it ignored.
#[tokio::test]
async fn find_markets_names_the_link_values_it_ignored() {
    let (app, pw) = test_app();
    let cookie = login(&app, &pw).await;
    let (status, page, _) =
        get_authed(&app, &cookie, "/markets/browse?tag=bogus&yes_min=abc&yes_max=50&reward_min=1e9").await;
    assert_eq!(status, StatusCode::OK);
    assert!(page.contains("Ignored: Category, Yes min, Daily reward"), "{page}");
    assert!(page.contains(r#"hx-get="/markets/browse/results?q=&sort=rate_per_day&dir=DESC&yes_max=50""#), "{page}");

    let (_, clean, _) = get_authed(&app, &cookie, "/markets/browse?yes_max=50").await;
    assert!(!clean.contains("Ignored:"), "{clean}");
}

/// With no filters set, $0 pools are hidden (the box to show them is off),
/// nothing is counted and there is nothing to clear.
#[tokio::test]
async fn find_markets_hides_zero_reward_markets_by_default() {
    let (app, pw) = test_app();
    let cookie = login(&app, &pw).await;
    let (status, page, _) = get_authed(&app, &cookie, "/markets/browse").await;
    assert_eq!(status, StatusCode::OK);
    assert!(!tag_with(&page, r#"name="show_zero""#).contains("checked"), "{page}");
    assert!(page.contains("Show markets paying $0"), "{page}");
    assert!(page.contains(r#"<span id="browse-filter-count" class="filter-count"></span>"#), "{page}");
    assert!(!page.contains(">Clear filters</a>"), "{page}");
    assert!(page.contains(r#"hx-get="/markets/browse/results?q=&sort=rate_per_day&dir=DESC""#), "{page}");
}

// ── Bulk pause / resume / delete on Farms ──────────────────────────────────────

/// Market `i`'s legs for a bulk test, running: "Yes" on token 1000+i, and
/// "No" on token 5000+i too when `both`. Its condition id is `0xb{i:03}`
/// and its label "Market {i}".
fn bulk_market(i: usize, both: bool) -> Vec<polyfarmer::types::MarketConfig> {
    use rust_decimal_macros::dec;
    let yes = polyfarmer::types::MarketConfig {
        id: format!("m{i}-yes"),
        url: format!("https://polymarket.com/event/e{i}/m{i}"),
        label: format!("Market {i}"),
        condition_id: format!("0xb{i:03}"),
        token_id: (1000 + i).to_string(),
        token_label: "Yes".into(),
        tick_size: dec!(0.01),
        distance: dec!(0.02),
        min_depth_between: dec!(500),
        order_size: dec!(100),
        expires_at: chrono::Utc::now() + chrono::Duration::days(7),
        paused: false,
        benchmark_bid: None,
        max_volatility: None,
        expiry_told: None,
    };
    let no = polyfarmer::types::MarketConfig {
        id: format!("m{i}-no"),
        token_id: (5000 + i).to_string(),
        token_label: "No".into(),
        ..yes.clone()
    };
    if both {
        vec![yes, no]
    } else {
        vec![yes]
    }
}

/// An app whose engine holds `legs`, each Idle, with its markets.json (not
/// written yet) in a temp dir; the last value counts that file's writes.
fn app_with_legs(
    legs: Vec<polyfarmer::types::MarketConfig>,
) -> (Router, String, Engine, std::path::PathBuf, WebState, Arc<std::sync::atomic::AtomicUsize>) {
    let (app, pw, engine, markets_file, state) = app_state_with_leg(polyfarmer::types::OrderStatus::Idle);
    let saves = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    {
        let mut s = engine.try_write().unwrap();
        s.order_status.clear();
        for leg in &legs {
            s.order_status.insert(leg.id.clone(), polyfarmer::types::OrderStatus::Idle);
        }
        s.configs = legs;
        let count = Arc::clone(&saves);
        s.markets_writer = Arc::new(move |path, configs| {
            count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            polyfarmer::storage::save_markets(path, configs)
        });
    }
    (app, pw, engine, markets_file, state, saves)
}

/// The form a bulk action posts.
fn bulk_body(csrf: &str, action: &str, cids: &[&str]) -> String {
    cids.iter().fold(format!("csrf={csrf}&action={action}"), |body, cid| format!("{body}&cid={}", enc(cid)))
}

/// What POST /markets/bulk answered: its status, `HX-Trigger`, `Location`
/// and body.
struct BulkReply {
    status: StatusCode,
    trigger: Option<String>,
    location: Option<String>,
    body: String,
}

/// POST /markets/bulk, sent by htmx when `htmx`.
async fn post_bulk(app: &Router, cookie: &str, body: String, htmx: bool) -> BulkReply {
    post_bulk_with(app, cookie, body, htmx.then_some("true")).await
}

/// POST /markets/bulk with `HX-Request: <hx_request>`, or without it.
async fn post_bulk_with(app: &Router, cookie: &str, body: String, hx_request: Option<&str>) -> BulkReply {
    let mut req = Request::builder()
        .method("POST")
        .uri("/markets/bulk")
        .header(header::COOKIE, cookie)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
    if let Some(value) = hx_request {
        req = req.header("HX-Request", value);
    }
    let res = app.clone().oneshot(req.body(Body::from(body)).unwrap()).await.unwrap();
    BulkReply {
        status: res.status(),
        trigger: header_str(&res, "HX-Trigger"),
        location: header_str(&res, "location"),
        body: body_string(res).await,
    }
}

impl BulkReply {
    /// The one toast it raised: its event ("pf-notice" or "pf-error") and text.
    fn toast(&self) -> (String, String) {
        assert_eq!(self.status, StatusCode::OK, "{}", self.body);
        let trigger = self.trigger.as_deref().expect("HX-Trigger header");
        let event: serde_json::Map<String, serde_json::Value> = serde_json::from_str(trigger).unwrap();
        assert_eq!(event.len(), 1, "{trigger}");
        let (name, text) = event.into_iter().next().unwrap();
        (name, text.as_str().unwrap().to_string())
    }
}

fn notice(text: &str) -> (String, String) {
    ("pf-notice".into(), text.into())
}

fn problem(text: &str) -> (String, String) {
    ("pf-error".into(), text.into())
}

fn partly(text: &str) -> (String, String) {
    ("pf-warn".into(), text.into())
}

fn saves_of(saves: &std::sync::atomic::AtomicUsize) -> usize {
    saves.load(std::sync::atomic::Ordering::SeqCst)
}

/// Pause on Farms takes every leg of each picked market, with one save, and
/// says so in a toast that closes on its own. Other markets keep running.
#[tokio::test]
async fn bulk_pause_pauses_every_leg_of_the_picked_markets_in_one_save() {
    let legs = [bulk_market(0, true), bulk_market(1, false), bulk_market(2, false)].concat();
    let (app, pw, engine, markets_file, _, saves) = app_with_legs(legs);
    let (cookie, csrf) = authed_with_csrf(&app, &pw).await;
    let reply = post_bulk(&app, &cookie, bulk_body(&csrf, "pause", &["0xb000", "0xb001"]), true).await;
    assert_eq!(reply.toast(), notice("Paused 3 legs in 2 markets."));
    assert!(reply.body.contains("Tracked markets") && !reply.body.contains("alert err"), "{}", reply.body);
    assert_eq!(saves_of(&saves), 1, "one save");
    let s = engine.read().await;
    for (id, paused) in [("m0-yes", true), ("m0-no", true), ("m1-yes", true), ("m2-yes", false)] {
        assert_eq!(leg_of(&s, id).paused, paused, "{id}");
    }
    let saved = polyfarmer::storage::load_markets(&markets_file).unwrap();
    assert_eq!(saved.iter().filter(|c| c.paused).count(), 3, "{saved:?}");
}

/// Resume on Farms resumes every leg of each picked market with one save and
/// pokes the quoter. An auto-pause limit restarts from today's best bid, as
/// a Resume of one market does.
#[tokio::test]
async fn bulk_resume_resumes_the_picked_markets_in_one_save() {
    use rust_decimal_macros::dec;
    let mut legs = [bulk_market(0, true), bulk_market(1, false), bulk_market(2, false)].concat();
    for leg in &mut legs {
        leg.paused = true;
    }
    legs[0].max_volatility = Some(dec!(0.05));
    legs[0].benchmark_bid = Some(dec!(0.20));
    let (app, pw, engine, markets_file, state, saves) = app_with_legs(legs);
    let book = polyfarmer::engine::orderbook::TokenBook { best_bid: Some(dec!(0.40)), ..Default::default() };
    engine.write().await.books.insert("1000".into(), book);
    let (cookie, csrf) = authed_with_csrf(&app, &pw).await;
    let reply = post_bulk(&app, &cookie, bulk_body(&csrf, "resume", &["0xb000", "0xb001"]), true).await;
    assert_eq!(reply.toast(), notice("Resumed 2 markets."));
    assert_eq!(saves_of(&saves), 1, "one save");
    let nudged = tokio::time::timeout(std::time::Duration::from_secs(1), state.quote_nudge.notified()).await;
    assert!(nudged.is_ok(), "the quoter was poked");
    let s = engine.read().await;
    for (id, paused) in [("m0-yes", false), ("m0-no", false), ("m1-yes", false), ("m2-yes", true)] {
        assert_eq!(leg_of(&s, id).paused, paused, "{id}");
    }
    assert_eq!(leg_of(&s, "m0-yes").benchmark_bid, Some(dec!(0.40)), "restarted from the best bid");
    let saved = polyfarmer::storage::load_markets(&markets_file).unwrap();
    assert_eq!(saved.iter().filter(|c| c.paused).map(|c| c.id.as_str()).collect::<Vec<_>>(), ["m2-yes"]);
}

/// Delete on Farms removes every leg of each picked market, from memory and
/// markets.json; other markets stay.
#[tokio::test]
async fn bulk_delete_removes_every_leg_of_the_picked_markets() {
    let legs = [bulk_market(0, true), bulk_market(1, false), bulk_market(2, false)].concat();
    let (app, pw, engine, markets_file, _, _) = app_with_legs(legs);
    let (cookie, csrf) = authed_with_csrf(&app, &pw).await;
    let reply = post_bulk(&app, &cookie, bulk_body(&csrf, "delete", &["0xb000", "0xb001"]), true).await;
    assert_eq!(reply.toast(), notice("Removed 2 markets."));
    assert!(!reply.body.contains("Market 0") && !reply.body.contains("Market 1"), "{}", reply.body);
    assert!(reply.body.contains("Market 2"), "{}", reply.body);
    let s = engine.read().await;
    assert_eq!(s.configs.iter().map(|c| c.id.as_str()).collect::<Vec<_>>(), ["m2-yes"]);
    assert_eq!(s.order_status.keys().collect::<Vec<_>>(), ["m2-yes"]);
    let saved = polyfarmer::storage::load_markets(&markets_file).unwrap();
    assert_eq!(saved.iter().map(|c| c.id.as_str()).collect::<Vec<_>>(), ["m2-yes"]);
}

/// Only the Farms page's bulk bar sends a bulk action, with htmx and the
/// session's token: a plain post goes back to Farms, a wrong or missing
/// token is refused, and nothing changes either way.
#[tokio::test]
async fn bulk_actions_need_htmx_and_the_csrf_token() {
    let (app, pw, engine, markets_file, _, saves) = app_with_legs(bulk_market(0, false));
    let (cookie, csrf) = authed_with_csrf(&app, &pw).await;
    for action in ["pause", "resume", "delete"] {
        let reply = post_bulk(&app, &cookie, bulk_body(&csrf, action, &["0xb000"]), false).await;
        assert_eq!((reply.status, reply.location.as_deref()), (StatusCode::SEE_OTHER, Some("/markets")), "{action}");
        assert_eq!(reply.trigger, None, "{action}");
        for body in [bulk_body("wrong", action, &["0xb000"]), format!("action={action}&cid=0xb000")] {
            let reply = post_bulk(&app, &cookie, body, true).await;
            assert_eq!(reply.toast(), problem("Invalid session — reload the page."), "{action}");
            assert!(reply.body.contains("Invalid session") && reply.body.contains("Market 0"), "{}", reply.body);
        }
    }
    let s = engine.read().await;
    assert!(s.configs.len() == 1 && !s.configs[0].paused, "nothing changed");
    assert_eq!(saves_of(&saves), 0);
    assert!(!markets_file.exists());
}

/// A selection over 100 legs is refused before anything changes, whether it
/// is 101 one-leg markets or 51 markets of which 50 have two legs.
#[tokio::test]
async fn bulk_actions_refuse_more_than_100_legs_and_change_nothing() {
    for (markets, both) in [(101, 0), (51, 50)] {
        let legs: Vec<_> = (0..markets).flat_map(|i| bulk_market(i, i < both)).collect();
        assert_eq!(legs.len(), 101);
        let (app, pw, engine, markets_file, _, saves) = app_with_legs(legs);
        let cids: Vec<String> = (0..markets).map(|i| format!("0xb{i:03}")).collect();
        let cids: Vec<&str> = cids.iter().map(String::as_str).collect();
        let (cookie, csrf) = authed_with_csrf(&app, &pw).await;
        for action in ["pause", "resume", "delete"] {
            engine.write().await.configs[0].paused = action == "resume";
            let reply = post_bulk(&app, &cookie, bulk_body(&csrf, action, &cids), true).await;
            assert_eq!(
                reply.toast(),
                problem(
                    "That's 101 legs, and one action takes at most 100. Nothing was changed: select fewer markets."
                ),
                "{action}"
            );
            let s = engine.read().await;
            assert_eq!(s.configs.len(), 101, "{action}: nothing deleted");
            assert_eq!(s.configs.iter().filter(|c| c.paused).count(), usize::from(action == "resume"), "{action}");
        }
        assert_eq!(saves_of(&saves), 0, "nothing saved");
        assert!(!markets_file.exists());
    }
}

/// Condition ids match in any case, each market is taken once however often
/// it is sent, and one no leg farms (removed meanwhile) counts as already
/// gone: said, but not a problem.
#[tokio::test]
async fn bulk_matches_condition_ids_in_any_case_once_and_counts_unknown_ones_as_gone() {
    let legs = [bulk_market(0, true), bulk_market(1, false), bulk_market(2, false)].concat();
    let (app, pw, engine, _, _, saves) = app_with_legs(legs);
    engine.write().await.configs[2].condition_id = "0XB001".into(); // a hand-edited file
    let (cookie, csrf) = authed_with_csrf(&app, &pw).await;
    let cids = ["0XB000", "0xb000", "0xB000", "0xb001", "0xdead"];
    let reply = post_bulk(&app, &cookie, bulk_body(&csrf, "pause", &cids), true).await;
    assert_eq!(reply.toast(), notice("Paused 3 legs in 2 markets. 1 market was already gone."));
    assert_eq!(saves_of(&saves), 1);
    let s = engine.read().await;
    assert!(leg_of(&s, "m0-yes").paused && leg_of(&s, "m0-no").paused && leg_of(&s, "m1-yes").paused);
    assert!(!leg_of(&s, "m2-yes").paused);
    drop(s);

    let reply = post_bulk(&app, &cookie, bulk_body(&csrf, "delete", &["0xdead", "0xbeef"]), true).await;
    assert_eq!(reply.toast(), notice("The selected markets are already gone."));
    assert_eq!((saves_of(&saves), engine.read().await.configs.len()), (1, 4), "nothing changed");
}

/// A request the bulk bar would never send (no market picked, an action we
/// don't know, a field sent twice) changes nothing and says so.
#[tokio::test]
async fn bulk_requests_that_cannot_be_read_change_nothing() {
    let (app, pw, engine, _, _, saves) = app_with_legs(bulk_market(0, false));
    let (cookie, csrf) = authed_with_csrf(&app, &pw).await;
    let reply = post_bulk(&app, &cookie, bulk_body(&csrf, "pause", &[]), true).await;
    assert_eq!(reply.toast(), problem("Select at least one market first."));
    for body in [
        bulk_body(&csrf, "archive", &["0xb000"]),
        format!("csrf={csrf}&cid=0xb000"),
        format!("{}&action=delete", bulk_body(&csrf, "pause", &["0xb000"])),
        format!("{}&csrf={csrf}", bulk_body(&csrf, "pause", &["0xb000"])),
    ] {
        let reply = post_bulk(&app, &cookie, body.clone(), true).await;
        assert_eq!(reply.toast(), problem("The selection couldn't be read — reload the page."), "{body}");
    }
    assert!(!engine.read().await.configs[0].paused);
    assert_eq!(saves_of(&saves), 0);
}

/// A bulk Resume checks each market as a Resume of one market does. One that
/// fails (here, a leg loaded paused with an invalid value) is skipped, stays
/// paused and is named with why; the others resume in one save.
#[tokio::test]
async fn bulk_resume_skips_a_market_that_fails_its_check_and_names_it() {
    use rust_decimal_macros::dec;
    let mut legs = [bulk_market(0, false), bulk_market(1, true), bulk_market(2, false)].concat();
    for leg in &mut legs {
        leg.paused = true;
    }
    legs[0].distance = dec!(0);
    let (app, pw, engine, markets_file, _, saves) = app_with_legs(legs);
    let (cookie, csrf) = authed_with_csrf(&app, &pw).await;
    let reply = post_bulk(&app, &cookie, bulk_body(&csrf, "resume", &["0xb000", "0xb001"]), true).await;
    let skipped = "Market 0 (Yes): distance must be > 0, got 0. Fix it in Edit, or remove it";
    assert_eq!(reply.toast(), partly(&format!("Resumed 1 market. Skipped 1, not resumed: {skipped}.")));
    assert!(reply.body.contains("Skipped 1, not resumed: Market 0 (Yes)"), "the banner too: {}", reply.body);
    assert_eq!(saves_of(&saves), 1);
    let s = engine.read().await;
    for (id, paused) in [("m0-yes", true), ("m1-yes", false), ("m1-no", false), ("m2-yes", true)] {
        assert_eq!(leg_of(&s, id).paused, paused, "{id}");
    }
    drop(s);
    let saved = polyfarmer::storage::load_markets(&markets_file).unwrap();
    assert!(saved.iter().any(|c| c.id == "m0-yes" && c.paused), "saved paused");

    // Every market skipped: nothing resumes, nothing is saved.
    let reply = post_bulk(&app, &cookie, bulk_body(&csrf, "resume", &["0xb000"]), true).await;
    assert_eq!(reply.toast(), problem(&format!("Resumed 0 markets. Skipped 1, not resumed: {skipped}.")));
    assert_eq!(saves_of(&saves), 1);
}

/// A bulk Pause claims each live order for cancelling under the lock that
/// saves the pause. One it can't confirm cancelled (here, no running engine
/// to cancel with) stays tracked as being cancelled, for the engine's timer
/// to retry, and the summary says so.
#[tokio::test]
async fn bulk_pause_reports_a_cancel_it_could_not_confirm() {
    use polyfarmer::types::OrderStatus;
    use rust_decimal_macros::dec;
    let legs = [bulk_market(0, false), bulk_market(1, false)].concat();
    let (app, pw, engine, _, _, saves) = app_with_legs(legs);
    let live = OrderStatus::Live { order_id: "0xorder".into(), price: dec!(0.4) };
    engine.write().await.order_status.insert("m0-yes".into(), live);
    let (cookie, csrf) = authed_with_csrf(&app, &pw).await;
    let reply = post_bulk(&app, &cookie, bulk_body(&csrf, "pause", &["0xb000", "0xb001"]), true).await;
    assert_eq!(
        reply.toast(),
        partly("Paused 2 legs in 2 markets; 1 cancel still being confirmed (retried automatically).")
    );
    assert_eq!(saves_of(&saves), 1);
    let s = engine.read().await;
    assert!(leg_of(&s, "m0-yes").paused && leg_of(&s, "m1-yes").paused);
    let held = s.order_status.get("m0-yes");
    assert!(matches!(held, Some(OrderStatus::Cancelling { order_id, .. }) if order_id == "0xorder"), "{held:?}");
}

/// A bulk Delete removes each leg the way Remove does: a leg whose order
/// can't be confirmed cancelled is kept, paused and saved, so the order stays
/// tracked, and is named with why. The other markets go.
#[tokio::test]
async fn bulk_delete_keeps_a_leg_whose_cancel_is_unconfirmed_paused_and_tracked() {
    use polyfarmer::types::OrderStatus;
    use rust_decimal_macros::dec;
    let legs = [bulk_market(0, false), bulk_market(1, true)].concat();
    let (app, pw, engine, markets_file, _, _) = app_with_legs(legs);
    let live = OrderStatus::Live { order_id: "0xorder".into(), price: dec!(0.4) };
    engine.write().await.order_status.insert("m0-yes".into(), live);
    let (cookie, csrf) = authed_with_csrf(&app, &pw).await;
    let reply = post_bulk(&app, &cookie, bulk_body(&csrf, "delete", &["0xb000", "0xb001"]), true).await;
    let kept = "Market 0 (Yes): Couldn't cancel its order on Polymarket (the engine is not running). The market is \
                paused and kept so the order stays tracked — try removing it again";
    assert_eq!(reply.toast(), partly(&format!("Removed 1 market. Kept 1: {kept}.")));
    let s = engine.read().await;
    assert_eq!(s.configs.iter().map(|c| c.id.as_str()).collect::<Vec<_>>(), ["m0-yes"]);
    assert!(leg_of(&s, "m0-yes").paused, "kept, paused");
    let held = s.order_status.get("m0-yes");
    assert!(matches!(held, Some(OrderStatus::Cancelling { order_id, .. }) if order_id == "0xorder"), "{held:?}");
    drop(s);
    let saved = polyfarmer::storage::load_markets(&markets_file).unwrap();
    assert!(saved.len() == 1 && saved[0].id == "m0-yes" && saved[0].paused, "{saved:?}");
}

/// While the startup check for orders left by the last run hasn't run, a bulk
/// Delete is refused whole, as Remove is, and nothing changes. Pause is not
/// held up by it.
#[tokio::test]
async fn bulk_delete_waits_for_the_startup_order_check() {
    let legs = [bulk_market(0, false), bulk_market(1, false)].concat();
    let (app, pw, engine, markets_file, state, saves) = app_with_legs(legs);
    state.store.set_wallet(&format!("0x{}", "11".repeat(32)), "0x0000000000000000000000000000000000000001").unwrap();
    let (cookie, csrf) = authed_with_csrf(&app, &pw).await;
    let reply = post_bulk(&app, &cookie, bulk_body(&csrf, "delete", &["0xb000", "0xb001"]), true).await;
    assert_eq!(
        reply.toast(),
        problem("The engine is still checking for orders left from its last run — try again in a moment.")
    );
    {
        let s = engine.read().await;
        assert!(s.configs.len() == 2 && s.configs.iter().all(|c| !c.paused), "nothing paused or deleted");
    }
    assert_eq!(saves_of(&saves), 0);
    assert!(!markets_file.exists());

    let reply = post_bulk(&app, &cookie, bulk_body(&csrf, "pause", &["0xb000", "0xb001"]), true).await;
    assert_eq!(reply.toast(), notice("Paused 2 legs in 2 markets."));
}

/// At the cap: 100 one-leg markets are paused, resumed and deleted in one
/// action each, pause and resume with one save each, and each summary counts
/// all 100. (With no engine running; the same at 100 against a stand-in for
/// Polymarket is in `web::markets`' tests.)
#[tokio::test]
async fn bulk_actions_on_100_markets() {
    let legs: Vec<_> = (0..100).flat_map(|i| bulk_market(i, false)).collect();
    let (app, pw, engine, markets_file, _, saves) = app_with_legs(legs);
    let cids: Vec<String> = (0..100).map(|i| format!("0xb{i:03}")).collect();
    let cids: Vec<&str> = cids.iter().map(String::as_str).collect();
    let (cookie, csrf) = authed_with_csrf(&app, &pw).await;
    for (action, said, saved, left) in [
        ("pause", "Paused 100 legs in 100 markets.", 1, (100, 100)),
        ("resume", "Resumed 100 markets.", 2, (100, 0)),
        // One save for the pause, then one per leg deleted, as Remove does.
        ("delete", "Removed 100 markets.", 103, (0, 0)),
    ] {
        let started = std::time::Instant::now();
        let reply = post_bulk(&app, &cookie, bulk_body(&csrf, action, &cids), true).await;
        let took = started.elapsed();
        eprintln!("bulk {action} of 100 markets over HTTP: {took:?}");
        assert!(took < std::time::Duration::from_secs(10), "{action} took {took:?}");
        assert_eq!(reply.toast(), notice(said), "{action}");
        assert_eq!(saves_of(&saves), saved, "{action}");
        let s = engine.read().await;
        assert_eq!((s.configs.len(), s.configs.iter().filter(|c| c.paused).count()), left, "{action}");
    }
    assert!(engine.read().await.order_status.is_empty());
    assert!(polyfarmer::storage::load_markets(&markets_file).unwrap().is_empty());
}

/// The bulk bar's htmx sends `HX-Request: true`. Any other value is treated
/// as no header at all, as the login check reads it: a plain post, sent back
/// to Farms, and nothing changes.
#[tokio::test]
async fn bulk_actions_refuse_an_htmx_header_that_is_not_true() {
    let (app, pw, engine, markets_file, _, saves) = app_with_legs(bulk_market(0, false));
    let (cookie, csrf) = authed_with_csrf(&app, &pw).await;
    for value in ["false", "1", ""] {
        let reply = post_bulk_with(&app, &cookie, bulk_body(&csrf, "pause", &["0xb000"]), Some(value)).await;
        assert_eq!((reply.status, reply.location.as_deref()), (StatusCode::SEE_OTHER, Some("/markets")), "{value:?}");
        assert_eq!(reply.trigger, None, "{value:?}");
    }
    assert!(!engine.read().await.configs[0].paused, "nothing changed");
    assert_eq!(saves_of(&saves), 0);
    assert!(!markets_file.exists());
}

/// A bulk action that did part of what was asked says so with a `pf-warn`
/// toast ("Partly done", it stays): here a Pause whose cancel isn't
/// confirmed yet. One that changed nothing keeps `pf-error` ("Couldn't do
/// that"): here a Pause whose save failed.
#[tokio::test]
async fn bulk_actions_tell_a_partial_result_apart_from_a_refusal() {
    use polyfarmer::types::OrderStatus;
    use rust_decimal_macros::dec;
    let legs = [bulk_market(0, false), bulk_market(1, false)].concat();
    let (app, pw, engine, markets_file, _, _) = app_with_legs(legs);
    let live = OrderStatus::Live { order_id: "0xorder".into(), price: dec!(0.4) };
    engine.write().await.order_status.insert("m0-yes".into(), live);
    let (cookie, csrf) = authed_with_csrf(&app, &pw).await;

    // markets.json can't be written: the Pause is refused whole.
    std::fs::create_dir(&markets_file).unwrap();
    let reply = post_bulk(&app, &cookie, bulk_body(&csrf, "pause", &["0xb000", "0xb001"]), true).await;
    let (event, text) = reply.toast();
    assert_eq!(event, "pf-error", "{text}");
    assert!(text.starts_with("Failed to save: "), "{text}");
    assert!(reply.body.contains("Failed to save"), "the banner too: {}", reply.body);
    {
        let s = engine.read().await;
        assert!(s.configs.iter().all(|c| c.paused), "both stay paused");
        assert!(matches!(s.order_status.get("m0-yes"), Some(OrderStatus::Cancelling { .. })), "its order claimed");
    }
    std::fs::remove_dir(&markets_file).unwrap();

    // Both paused, but the cancel isn't confirmed (no running engine): done in part.
    let reply = post_bulk(&app, &cookie, bulk_body(&csrf, "pause", &["0xb000", "0xb001"]), true).await;
    let said = "Paused 2 legs in 2 markets; 1 cancel still being confirmed (retried automatically).";
    assert_eq!(reply.toast(), partly(said));
    assert!(reply.body.contains(said), "the banner too: {}", reply.body);
    assert!(engine.read().await.configs.iter().all(|c| c.paused));
}

/// A market a bulk Resume skips is "not resumed", not "still paused": its
/// other leg may be running. That leg is left running with its order, and
/// nothing is paused for the skip. With nothing resumed, the Resume is told
/// as a refusal.
#[tokio::test]
async fn bulk_resume_skip_leaves_a_running_sibling_running() {
    use polyfarmer::types::OrderStatus;
    use rust_decimal_macros::dec;
    let mut legs = bulk_market(0, true);
    legs[0].paused = true; // Yes: loaded paused with an invalid value
    legs[0].distance = dec!(0);
    let (app, pw, engine, markets_file, _, saves) = app_with_legs(legs);
    let live = OrderStatus::Live { order_id: "0xorder".into(), price: dec!(0.4) };
    engine.write().await.order_status.insert("m0-no".into(), live.clone());
    let (cookie, csrf) = authed_with_csrf(&app, &pw).await;
    let reply = post_bulk(&app, &cookie, bulk_body(&csrf, "resume", &["0xb000"]), true).await;
    let skipped = "Market 0 (Yes): distance must be > 0, got 0. Fix it in Edit, or remove it";
    assert_eq!(reply.toast(), problem(&format!("Resumed 0 markets. Skipped 1, not resumed: {skipped}.")));
    let s = engine.read().await;
    assert!(leg_of(&s, "m0-yes").paused && !leg_of(&s, "m0-no").paused);
    assert_eq!(s.order_status.get("m0-no"), Some(&live), "its order untouched");
    drop(s);
    assert_eq!(saves_of(&saves), 0, "nothing saved");
    assert!(!markets_file.exists());
}

/// A bulk Resume skips a market whose auto-pause can't restart because its
/// restart price can't be read (no book loaded, and the read from
/// Polymarket fails), names it and its side with why, and leaves it paused
/// with its old reference. The market beside it resumes.
#[tokio::test]
async fn bulk_resume_skips_a_market_whose_restart_price_cannot_be_read() {
    use rust_decimal_macros::dec;
    let mut legs = [bulk_market(0, false), bulk_market(1, false)].concat();
    for leg in &mut legs {
        leg.paused = true;
    }
    // Auto-paused at a 5¢ limit from 20¢, on a token id Polymarket's client
    // refuses before sending anything: with no book loaded, the read fails
    // offline.
    legs[0].max_volatility = Some(dec!(0.05));
    legs[0].benchmark_bid = Some(dec!(0.20));
    legs[0].token_id = "not-a-token".into();
    let (app, pw, engine, markets_file, _, saves) = app_with_legs(legs);
    let (cookie, csrf) = authed_with_csrf(&app, &pw).await;
    let reply = post_bulk(&app, &cookie, bulk_body(&csrf, "resume", &["0xb000", "0xb001"]), true).await;
    let why = "Couldn't read the current best bid, so auto-pause can't restart. Try again, or turn auto-pause off in \
               Edit";
    assert_eq!(reply.toast(), partly(&format!("Resumed 1 market. Skipped 1, not resumed: Market 0 (Yes): {why}.")));
    assert_eq!(saves_of(&saves), 1);
    let s = engine.read().await;
    assert!(leg_of(&s, "m0-yes").paused && !leg_of(&s, "m1-yes").paused);
    assert_eq!(leg_of(&s, "m0-yes").benchmark_bid, Some(dec!(0.20)), "its reference kept");
    drop(s);
    let saved = polyfarmer::storage::load_markets(&markets_file).unwrap();
    let paused: Vec<_> = saved.iter().filter(|c| c.paused).map(|c| c.id.as_str()).collect();
    assert_eq!(paused, ["m0-yes"]);
}

// ── Collapsible sidebar ─────────────────────────────────────────────────────────

/// The sidebar folds to icons from a real button wired to it, placed above Toggle
/// theme, and named by its visible label in both states. Every entry keeps a text
/// name right after its icon: folded, that text is only shrunk to nothing by CSS,
/// so it stays the accessible name and app.js reads it for the tooltip.
#[tokio::test]
async fn sidebar_has_a_collapse_toggle_and_named_entries() {
    let (app, pw) = test_app();
    let cookie = login(&app, &pw).await;
    let (status, html, _) = get_authed(&app, &cookie, "/").await;
    assert_eq!(status, StatusCode::OK);

    let start =
        html.find(r#"<aside class="sidebar" id="pf-sidebar">"#).expect("sidebar with the id the toggle controls");
    let side = &html[start..start + html[start..].find("</aside>").unwrap()];

    let at = side.find(r#"id="pf-side-toggle""#).expect("toggle in the sidebar");
    let open = side[..at].rfind('<').unwrap();
    let tag = &side[open..at + side[at..].find('>').unwrap()];
    let button = &side[open..at + side[at..].find("</button>").unwrap()];
    assert!(tag.starts_with("<button"), "{tag}");
    for attr in
        [r#"type="button""#, r#"aria-controls="pf-sidebar""#, r#"aria-expanded="true""#, r#"data-key="sidebar""#]
    {
        assert!(tag.contains(attr), "toggle lacks {attr}: {tag}");
    }
    assert!(button.contains(r#"<span class="when-open">Collapse sidebar</span>"#), "{button}");
    assert!(button.contains(r#"<span class="when-shut">Expand sidebar</span>"#), "{button}");
    assert!(!tag.contains("aria-label"), "named by its visible label, which CSS switches: {tag}");
    assert!(at < side.find(r#"data-action="theme""#).unwrap(), "toggle sits above Toggle theme");

    let icons = side.match_indices("</svg>").count();
    assert_eq!(icons, 11, "brand, 7 links, 3 footer buttons");
    for (i, _) in side.match_indices("</svg>") {
        let rest = &side[i + 6..];
        let text = rest.strip_prefix("<span").and_then(|r| r.split_once('>')).map_or(rest, |(_, r)| r);
        let name = &text[..text.find('<').unwrap()];
        assert!(!name.trim().is_empty(), "icon without a text name: {}", &side[i..i + 60]);
    }
}

/// The folded state is restored before first paint by the synchronous head
/// script, so a reload never flashes the open sidebar.
#[tokio::test]
async fn folded_sidebar_state_is_restored_before_first_paint() {
    let (app, _) = test_app();
    let res = app.oneshot(Request::builder().uri("/assets/theme.js").body(Body::empty()).unwrap()).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let js = body_string(res).await;
    assert!(js.contains(r#"localStorage.getItem("pf-collapsed")"#) && js.contains("dataset.collapsed"), "{js}");
}

// ── Phone layer: the shell below 1024 px ────────────────────────────────────────

/// The phone layer loads only below the desktop widths, so desktop never applies a rule of it.
const PHONE_MEDIA: &str = r#"media="(max-width: 1023px)""#;

/// Where the `<link>` to the versioned stylesheet `path` starts in `html`, and the tag itself.
fn stylesheet_link<'a>(html: &'a str, path: &str) -> Option<(usize, &'a str)> {
    let href = html.find(&format!(r#"href="{path}?v="#))?;
    let start = html[..href].rfind('<')?;
    let end = href + html[href..].find('>')?;
    Some((start, &html[start..=end]))
}

/// Every page inside the shell links the one phone stylesheet, once, after app.css
/// (it overrides it) and with the media query that keeps desktop out.
#[tokio::test]
async fn shell_pages_link_the_one_phone_stylesheet_below_1024_px_only() {
    let (app, pw) = test_app();
    let cookie = login(&app, &pw).await;
    for uri in ["/", "/setup"] {
        let (status, html, _) = get_authed(&app, &cookie, uri).await;
        assert_eq!(status, StatusCode::OK, "{uri}");
        let (app_at, app_css) = stylesheet_link(&html, "/assets/app.css").expect("app.css");
        assert!(!app_css.contains("media="), "{uri}: app.css is for every width: {app_css}");
        let (at, link) = stylesheet_link(&html, "/assets/phone.css")
            .unwrap_or_else(|| panic!("{uri}: no versioned link to phone.css"));
        assert!(link.starts_with(r#"<link rel="stylesheet""#), "{uri}: {link}");
        assert!(link.contains(PHONE_MEDIA), "{uri}: phone.css must load below 1024 px only: {link}");
        assert!(at > app_at, "{uri}: phone.css overrides app.css, so it comes after it");
        assert_eq!(html.matches("/assets/phone.css").count(), 1, "{uri}: phone.css is linked once");
        assert!(!html.contains("/assets/phone/"), "{uri}: no area has a stylesheet of its own");
        assert!(
            html.contains(
                r#"<meta name="viewport" content="width=device-width, initial-scale=1.0, viewport-fit=cover" />"#
            ),
            "{uri}: safe-area insets need viewport-fit=cover"
        );
    }
}

/// Sign in and first run have no shell: they take the shared phone stylesheet
/// and none of the page areas.
#[tokio::test]
async fn card_pages_link_the_phone_stylesheet_but_no_page_area() {
    let (app, _) = test_app();
    let res = app.oneshot(Request::builder().uri("/login").body(Body::empty()).unwrap()).await.unwrap();
    let login = body_string(res).await;
    let (fresh, _) = test_app_uninit_with_code();
    let (_, _, welcome) = welcome_page(&fresh, "/welcome").await;
    for (name, html) in [("/login", login), ("/welcome", welcome)] {
        let (app_css, _) = stylesheet_link(&html, "/assets/app.css").expect("app.css");
        let (at, link) = stylesheet_link(&html, "/assets/phone.css").unwrap_or_else(|| panic!("{name}: no phone.css"));
        assert!(link.contains(PHONE_MEDIA), "{name}: {link}");
        assert!(at > app_css, "{name}: phone.css overrides app.css, so it comes after it");
        assert!(!html.contains("/assets/phone/"), "{name}: a card page has no page area");
        assert!(html.contains("viewport-fit=cover"), "{name}: safe-area insets need viewport-fit=cover");
    }
}

/// The big-screen layer loads only from 1536 px, so a laptop and a phone never apply a rule of it.
const WIDE_MEDIA: &str = r#"media="(min-width: 1536px)""#;

/// Every page inside the shell links the big-screen stylesheet, once and after
/// app.css (it overrides it), and it lifts the page's width limits: no strip
/// beside the page stays empty on a big screen.
#[tokio::test]
async fn shell_pages_link_the_wide_stylesheet_from_1536_px_only() {
    let (app, pw) = test_app();
    let cookie = login(&app, &pw).await;
    for uri in ["/", "/setup"] {
        let (status, html, _) = get_authed(&app, &cookie, uri).await;
        assert_eq!(status, StatusCode::OK, "{uri}");
        let (app_at, _) = stylesheet_link(&html, "/assets/app.css").expect("app.css");
        let (at, link) = stylesheet_link(&html, "/assets/wide.css")
            .unwrap_or_else(|| panic!("{uri}: no versioned link to wide.css"));
        assert!(link.contains(WIDE_MEDIA), "{uri}: wide.css must load from 1536 px only: {link}");
        assert!(at > app_at, "{uri}: wide.css overrides app.css, so it comes after it");
        assert_eq!(html.matches("/assets/wide.css").count(), 1, "{uri}: wide.css is linked once");
    }
    let res = app.oneshot(Request::builder().uri("/assets/wide.css").body(Body::empty()).unwrap()).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert!(res.headers()["content-type"].to_str().unwrap().starts_with("text/css"));
    let css = body_string(res).await;
    assert!(css.contains(".page, .page:has(> .settings) { max-width: none; }"), "{css}");
}

/// From 3000 px the tables show two markets side by side, and wide.css repeats
/// the headings over the right half: every heading of the template, each in its
/// own column. A last column of buttons has a hidden heading and no repeat.
#[test]
fn the_repeated_table_headings_are_the_templates() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    // A Windows checkout has CRLF line endings.
    let css = std::fs::read_to_string(root.join("assets/wide.css")).unwrap().replace("\r\n", "\n");
    for (rule, template) in [
        ("#markets-panel .tbl {", "_markets_table.html"),
        ("#browse-table {", "_browse_results.html"),
        ("#browse-table {", "_watchlist_results.html"),
        ("#pos-body .m-cards {", "_positions_table.html"),
        ("#pos-body .fills {", "_fills_table.html"),
    ] {
        let html = std::fs::read_to_string(root.join("templates").join(template)).unwrap();
        let head = html.split("<thead>").nth(1).unwrap().split("</thead>").next().unwrap();
        // Each heading's first words, and whether they are for screen readers only.
        let mut headings: Vec<(String, bool)> = head
            .split("<th")
            .skip(1)
            .map(|th| {
                let th = th.split("</th>").next().unwrap();
                let mut text = th.split('<').filter_map(|tag| tag.split_once('>')).map(|(_, t)| t.trim());
                let text = text.find(|t| !t.is_empty()).unwrap_or_else(|| panic!("{template}: {th}"));
                (text.replace("&amp;", "&"), th.contains("<span hidden>") || th.contains("sr-only"))
            })
            .collect();
        // Positions has its first heading twice, with and without the tick box.
        headings.dedup();
        let columns = headings.len();
        let expected: Vec<String> = headings
            .iter()
            .enumerate()
            .filter(|(_, (_, silent))| !silent)
            .map(|(i, (text, _))| {
                let at = columns + i + 1;
                format!(
                    r#"th:nth-child({})::after {{ grid-column: {at} / {}; content: "{text}" / ""; }}"#,
                    i + 1,
                    at + 1
                )
            })
            .collect();

        let block = css.split(&format!("\n  {rule}\n")).nth(1).and_then(|rest| rest.split("\n  }").next());
        let block = block.unwrap_or_else(|| panic!("no rule {rule}"));
        let repeated: Vec<&str> = block.lines().map(str::trim).filter(|l| l.starts_with("th:nth-child(")).collect();
        assert_eq!(repeated, expected, "{template}");
    }
}

#[tokio::test]
async fn the_phone_stylesheet_is_served_as_css() {
    let (app, _) = test_app();
    let res = app.oneshot(Request::builder().uri("/assets/phone.css").body(Body::empty()).unwrap()).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert!(header_str(&res, "content-type").unwrap().contains("css"));
    assert!(!body_string(res).await.trim().is_empty(), "an empty file would get no cache version");
}

/// The bottom tab bar's fifth tab: a real disclosure in the sidebar, last so
/// keyboard focus reaches it after the four tabs before it, named by its text,
/// and never drawn on desktop (the one phone-only rule app.css carries).
#[tokio::test]
async fn the_sidebar_has_a_more_toggle_that_desktop_never_draws() {
    let (app, pw) = test_app();
    let cookie = login(&app, &pw).await;
    let (_, html, _) = get_authed(&app, &cookie, "/").await;
    let start = html.find(r#"<aside class="sidebar" id="pf-sidebar">"#).expect("sidebar");
    let side = &html[start..start + html[start..].find("</aside>").unwrap()];

    let at =
        side.find(r#"<details class="nav-more phone-only" id="pf-nav-more">"#).expect("More toggle in the sidebar");
    let more = &side[at..at + side[at..].find("</details>").expect("closed details")];
    assert!(!more.contains(" open"), "closed until tapped: {more}");
    let (_, summary) = more.split_once(r#"<summary tabindex="0">"#).expect("a summary the Tab trap counts");
    let (summary, _) = summary.split_once("</summary>").unwrap();
    assert!(summary.trim_end().ends_with("More"), "named by its visible text: {summary}");
    assert!(summary.contains(r#"aria-hidden="true""#), "its icon is decoration: {summary}");
    assert!(at > side.find(r#"action="/logout""#).unwrap(), "after every other entry, as in the tab bar");

    let res = app.oneshot(Request::builder().uri("/assets/app.css").body(Body::empty()).unwrap()).await.unwrap();
    let css = body_string(res).await;
    assert!(css.contains(".phone-only { display: none; }"), "desktop hides phone-only markup");
}

// ── Customisable status strip (Settings → Top bar) ─────────────────────────────

/// The strip's items found in `body`, in the strip's order.
fn strip_items(body: &str) -> Vec<&'static str> {
    [
        "Engine <b>",
        "Feed <b>",
        "Heartbeat <b>",
        "data-label=\"Ping\"",
        "Live orders <b",
        "Markets <b",
        "Paused <b",
        "Expired <b",
        "Balance <b",
        "In orders <b",
        "Rewards today <b",
        "Yesterday <b",
        "Positions <b",
    ]
    .into_iter()
    .filter(|item| body.contains(item))
    .collect()
}

/// /status/strip takes the browser's choice from `items` and never refuses a
/// query: no parameter or an unrelated one gives the defaults, an empty one
/// only the gear, unknown keys are skipped and a repeated parameter counts once.
#[tokio::test]
async fn the_status_strip_shows_the_items_the_browser_asks_for() {
    let (app, pw) = test_app();
    let cookie = login(&app, &pw).await;
    let defaults = vec![
        "Engine <b>",
        "Feed <b>",
        "Heartbeat <b>",
        "data-label=\"Ping\"",
        "Live orders <b",
        "Markets <b",
        "Balance <b",
    ];
    for (uri, expected) in [
        ("/status/strip", defaults.clone()),
        ("/status/strip?other=1", defaults.clone()),
        ("/status/strip?items=", vec![]),
        ("/status/strip?items=nope%2CENGINE", vec![]),
        ("/status/strip?items=expired,engine,nope,engine", vec!["Engine <b>", "Expired <b"]),
        ("/status/strip?items=paused&items=feed", vec!["Paused <b"]),
        ("/status/strip?items=%2Clive%2C%20feed", vec!["Feed <b>", "Live orders <b"]),
    ] {
        let (status, body, _) = get_authed(&app, &cookie, uri).await;
        assert_eq!(status, StatusCode::OK, "{uri}");
        assert_eq!(strip_items(&body), expected, "{uri}: {body}");
        let gear = r##"<a class="strip-gear" href="/setup#top-bar" aria-label="Customise the top bar""##;
        assert!(body.contains(gear), "{uri}: {body}");
    }
}

/// Every page carries the strip's defaults for app.js and the list the
/// "+N more" button opens; Settings has the Top bar panel right after
/// Display, a box per item ticked as the defaults say.
#[tokio::test]
async fn settings_has_a_top_bar_panel_with_a_box_per_item() {
    let (app, pw) = test_app();
    let (cookie, _) = authed_on_settings(&app, &pw).await;
    let (_, page, _) = get_authed(&app, &cookie, "/setup").await;
    assert!(page.contains(r#"data-strip-defaults="engine feed heartbeat ping live markets balance""#), "{page}");
    assert!(page.contains(r#"hx-trigger="load, pf:state from:body, pf:strip, every 10s""#), "{page}");
    let pop = r#"<div class="strip-pop" id="pf-strip-more" role="group" aria-label="More top bar items" hidden></div>"#;
    assert!(page.contains(pop), "{page}");
    let panel = page.split(r#"<section class="panel" id="top-bar">"#).nth(1).expect("Top bar panel");
    let panel = panel.split("</section>").next().unwrap();
    assert!(panel.contains("<h2>Top bar</h2><span class=\"meta\">saved in this browser</span>"), "{panel}");
    for legend in ["Health", "Orders &#38; markets", "Money"] {
        assert!(panel.contains(&format!("<legend>{legend}</legend>")), "{legend}: {panel}");
    }
    for (key, on) in [
        ("engine", true),
        ("feed", true),
        ("heartbeat", true),
        ("ping", true),
        ("live", true),
        ("markets", true),
        ("paused", false),
        ("expired", false),
        ("balance", true),
        ("resting", false),
        ("today", false),
        ("yesterday", false),
        ("positions", false),
    ] {
        let tick = if on { " checked" } else { "" };
        let input = format!(r#"<input type="checkbox" data-strip-key="{key}"{tick} />"#);
        assert!(panel.contains(&input), "{key}: {panel}");
    }
    assert!(panel.contains(r#"data-action="strip-reset">Reset to default</button>"#), "{panel}");
    let display = page.find("<h2>Display</h2>").unwrap();
    assert!(display < page.find("<h2>Top bar</h2>").unwrap(), "Top bar comes right after Display");
}

/// Settings packs its panels in two columns, in page order: Wallet, Defaults
/// and Notifications on the left; Dashboard password, Display and Top bar on
/// the right. The htmx-swapped panels sit whole inside the left column, so a
/// save lands back in it.
#[tokio::test]
async fn settings_groups_panels_in_two_columns() {
    let (app, pw) = test_app();
    let (cookie, _) = authed_on_settings(&app, &pw).await;
    let (_, page, _) = get_authed(&app, &cookie, "/setup").await;
    let settings = page.split(r#"<div class="settings">"#).nth(1).expect("Settings");
    let grid = settings.split(r#"<div class="grid settings-grid">"#).nth(1).expect("column grid");
    let cols: Vec<&str> = grid.split(r#"<div class="grid settings-col">"#).skip(1).collect();
    assert_eq!(cols.len(), 2, "{grid}");
    let (left, right) = (cols[0], cols[1]);
    let at = |col: &str, needle: &str| col.find(needle).unwrap_or_else(|| panic!("{needle}: {col}"));
    assert!(at(left, "<h2>Wallet</h2>") < at(left, r#"<section class="panel" id="defaults-panel">"#));
    assert!(at(left, r#"id="defaults-panel""#) < at(left, r#"<section class="panel" id="notify-panel">"#));
    assert!(at(right, "<h2>Dashboard password</h2>") < at(right, "<h2>Display</h2>"));
    assert!(at(right, "<h2>Display</h2>") < at(right, r#"<section class="panel" id="top-bar">"#));
    for (col, other) in [(left, "Dashboard password"), (right, "Wallet")] {
        assert!(!col.contains(&format!("<h2>{other}</h2>")), "{other} is in the other column: {col}");
    }
    assert!(!right.contains(r#"id="defaults-panel""#) && !right.contains(r#"id="notify-panel""#), "{right}");
}

/// app.js builds `items=` only from the keys every page lists, in the strip's
/// order; the Top bar boxes are held back until it has ticked this browser's
/// choice, and the stylesheet hides them meanwhile.
#[tokio::test]
async fn pages_list_every_strip_key_and_settings_boxes_wait_for_the_choice() {
    let (app, pw) = test_app();
    let (cookie, _) = authed_on_settings(&app, &pw).await;
    let keys = "engine feed heartbeat ping live markets paused expired balance resting today yesterday positions";
    for uri in ["/", "/setup"] {
        let (_, page, _) = get_authed(&app, &cookie, uri).await;
        assert!(page.contains(&format!(r#"data-strip-keys="{keys}""#)), "{uri}: {page}");
    }
    let (_, page, _) = get_authed(&app, &cookie, "/setup").await;
    let panel = page.split(r#"<section class="panel" id="top-bar">"#).nth(1).expect("Top bar panel");
    assert!(panel.contains(r#"<div class="panel-body stack" data-strip-pending>"#), "{panel}");
    let res = app.oneshot(Request::builder().uri("/assets/app.css").body(Body::empty()).unwrap()).await.unwrap();
    let css = body_string(res).await;
    assert!(css.contains("[data-strip-pending] { visibility: hidden; }"), "the boxes stay hidden until synced");
}

// ── Renew an expired leg (Farms) ──────────────────────────────────────────────

/// Settings > Defaults "New markets expire", as defaults.json holds it (none:
/// the built-in 7 days), with the span a Renew gives, the Farms button's
/// label and its title.
fn renew_defaults() -> [(Option<&'static str>, chrono::Duration, &'static str, &'static str); 6] {
    let days = chrono::Duration::days;
    [
        (None, days(7), "7d", "Renew: expires 7 days from now (your default in Settings), then farms again"),
        (
            Some(r#"{"expires":"3d"}"#),
            days(3),
            "3d",
            "Renew: expires 3 days from now (your default in Settings), then farms again",
        ),
        (
            Some(r#"{"expires":"1d"}"#),
            days(1),
            "1d",
            "Renew: expires 1 day from now (your default in Settings), then farms again",
        ),
        (
            Some(r#"{"expires":"custom","expires_custom":12,"expires_custom_unit":"h"}"#),
            chrono::Duration::hours(12),
            "12h",
            "Renew: expires 12 hours from now (your default in Settings), then farms again",
        ),
        (
            Some(r#"{"expires":"custom","expires_custom":2,"expires_custom_unit":"d"}"#),
            days(2),
            "2d",
            "Renew: expires 2 days from now (your default in Settings), then farms again",
        ),
        (Some(r#"{"expires":"never"}"#), days(36_500), "∞", "Renew: remove the expiry, then farms again"),
    ]
}

/// `legs`, with the ones named in `expired` an hour past their expiry.
fn with_expired(
    mut legs: Vec<polyfarmer::types::MarketConfig>,
    expired: &[&str],
) -> Vec<polyfarmer::types::MarketConfig> {
    for leg in &mut legs {
        if expired.contains(&leg.id.as_str()) {
            leg.expires_at = chrono::Utc::now() - chrono::Duration::hours(1);
        }
    }
    legs
}

/// Write `json` as the saved defaults next to `markets_file`.
fn save_defaults(markets_file: &std::path::Path, json: Option<&str>) {
    if let Some(json) = json {
        std::fs::write(markets_file.parent().unwrap().join("defaults.json"), json).unwrap();
    }
}

/// The Farms row of leg `id`: from its row's start to its Pause/Resume button.
fn farms_row<'a>(table: &'a str, id: &str) -> &'a str {
    let row_end = table.find(&format!(r#"id="leg-{id}-toggle""#)).expect("the leg's row");
    let row_start = table[..row_end].rfind("<tr>").expect("the row's start");
    &table[row_start..row_end]
}

/// Renew sets an expired leg to expire the default from now (Settings >
/// Defaults, "never" as the far-future "no expiry"), saved to markets.json,
/// and pokes the quoter. Nothing else changes: a paused leg stays paused.
#[tokio::test]
async fn renew_moves_an_expired_leg_to_the_default_expiry_and_changes_nothing_else() {
    for (json, span, label, _) in renew_defaults() {
        for paused in [false, true] {
            let mut legs = with_expired(bulk_market(0, false), &["m0-yes"]);
            legs[0].paused = paused;
            let was = legs[0].clone();
            let (app, pw, engine, markets_file, state, saves) = app_with_legs(legs);
            save_defaults(&markets_file, json);
            let (cookie, csrf) = authed_with_csrf(&app, &pw).await;
            let before = chrono::Utc::now();
            let (body, trigger) = post_as(&app, &cookie, "/markets/m0-yes/renew", format!("csrf={csrf}")).await;
            let after = chrono::Utc::now();
            assert!(trigger.is_none() && body.contains("Tracked markets"), "{label}: {trigger:?} {body}");
            let leg = leg_of(&*engine.read().await, "m0-yes").clone();
            assert!(leg.expires_at >= before + span && leg.expires_at <= after + span, "{label}: {leg:?}");
            let expected = polyfarmer::types::MarketConfig { expires_at: leg.expires_at, ..was.clone() };
            assert_eq!(serde_json::to_value(&leg).unwrap(), serde_json::to_value(&expected).unwrap(), "{label}");
            assert_eq!(leg.paused, paused, "{label}: paused stays as it was");
            assert_eq!(saves_of(&saves), 1, "{label}: one save");
            let saved = polyfarmer::storage::load_markets(&markets_file).unwrap();
            assert_eq!(saved[0].expires_at, leg.expires_at, "{label}: saved");
            let nudged = tokio::time::timeout(std::time::Duration::from_secs(1), state.quote_nudge.notified()).await;
            assert!(nudged.is_ok(), "{label}: the quoter was poked");
        }
    }
}

/// A leg that isn't expired (say, renewed in another tab) is left as it is,
/// nothing is saved, and a toast says so.
#[tokio::test]
async fn renew_of_a_leg_that_is_not_expired_changes_nothing() {
    let legs = bulk_market(0, false);
    let was = legs[0].clone();
    let (app, pw, engine, _, _, saves) = app_with_legs(legs);
    let (cookie, csrf) = authed_with_csrf(&app, &pw).await;
    let (body, trigger) = post_as(&app, &cookie, "/markets/m0-yes/renew", format!("csrf={csrf}")).await;
    assert!(body.contains("Tracked markets") && !body.contains("alert err"), "{body}");
    let trigger = trigger.expect("a toast");
    assert!(trigger.contains("pf-notice") && trigger.contains("Not expired; nothing changed"), "{trigger}");
    assert_eq!(leg_of(&*engine.read().await, "m0-yes").expires_at, was.expires_at);
    assert_eq!(saves_of(&saves), 0, "nothing saved");
}

/// Renew needs the session's token, and an unknown leg says it is gone.
#[tokio::test]
async fn renew_needs_the_csrf_token_and_a_known_leg() {
    let legs = with_expired(bulk_market(0, false), &["m0-yes"]);
    let was = legs[0].clone();
    let (app, pw, engine, _, _, saves) = app_with_legs(legs);
    let (cookie, csrf) = authed_with_csrf(&app, &pw).await;
    let (_, trigger) = post_as(&app, &cookie, "/markets/m0-yes/renew", "csrf=wrong".into()).await;
    assert!(trigger.unwrap_or_default().contains("Invalid session"));
    assert_eq!(leg_of(&*engine.read().await, "m0-yes").expires_at, was.expires_at, "unchanged");
    let (_, trigger) = post_as(&app, &cookie, "/markets/nope/renew", format!("csrf={csrf}")).await;
    assert!(trigger.unwrap_or_default().contains("no longer exists"));
    assert_eq!(saves_of(&saves), 0, "nothing saved");
}

/// Bulk Renew renews only the selected legs that need it (here the expired
/// ones), in one save, and counts the rest, left as they were. Unselected
/// markets are not touched.
#[tokio::test]
async fn bulk_renew_renews_only_the_expired_legs_of_the_selection() {
    let legs = [bulk_market(0, true), bulk_market(1, true), bulk_market(2, false)].concat();
    let legs = with_expired(legs, &["m0-yes", "m1-yes", "m1-no", "m2-yes"]);
    let was: Vec<_> = legs.clone();
    let (app, pw, engine, markets_file, _, saves) = app_with_legs(legs);
    save_defaults(&markets_file, Some(r#"{"expires":"3d"}"#));
    let (cookie, csrf) = authed_with_csrf(&app, &pw).await;
    let before = chrono::Utc::now();
    let reply = post_bulk(&app, &cookie, bulk_body(&csrf, "renew", &["0xb000", "0xb001"]), true).await;
    assert_eq!(reply.toast(), notice("Renewed 3 legs; 1 didn't need it yet and was left as it is."));
    assert_eq!(saves_of(&saves), 1, "one save");
    let s = engine.read().await;
    for leg in &was {
        let now = leg_of(&s, &leg.id);
        if ["m0-yes", "m1-yes", "m1-no"].contains(&leg.id.as_str()) {
            assert!(now.expires_at >= before + chrono::Duration::days(3), "{} renewed", leg.id);
        } else {
            assert_eq!(now.expires_at, leg.expires_at, "{} left as it was", leg.id);
        }
    }
    drop(s);

    let reply = post_bulk(&app, &cookie, bulk_body(&csrf, "renew", &["0xb000"]), true).await;
    assert_eq!(reply.toast(), notice("None of the selected legs needs renewing yet."));
    assert_eq!(saves_of(&saves), 1, "nothing more saved");
}

/// The Farms bar offers Renew, without a confirm, as a bulk action.
#[tokio::test]
async fn farms_bulk_bar_offers_renew() {
    let (app, pw, ..) = app_with_legs(bulk_market(0, false));
    let cookie = login(&app, &pw).await;
    let (_, page, _) = get_authed(&app, &cookie, "/markets").await;
    let bar = page.split(r#"id="markets-bulk-controls""#).nth(1).expect("bulk bar");
    let bar = bar.split("</fieldset>").next().unwrap();
    let button = bar.split("<button").find(|b| b.contains(r#"{"action":"renew"}"#)).expect("Renew");
    assert!(button.contains(">Renew</button>") && !button.contains("hx-confirm"), "{button}");
}

/// An expired leg's Expires cell is a Renew button labelled with the default
/// expiry, in place of the "expired" text; other legs keep their time left.
#[tokio::test]
async fn farms_offers_renew_on_an_expired_leg_labelled_with_the_default() {
    for (json, _, label, title) in renew_defaults() {
        let legs = with_expired(bulk_market(0, true), &["m0-yes"]);
        let (app, pw, _, markets_file, _, _) = app_with_legs(legs);
        save_defaults(&markets_file, json);
        let cookie = login(&app, &pw).await;
        let (_, table, _) = get_authed(&app, &cookie, "/markets/table").await;
        let expired = farms_row(&table, "m0-yes");
        assert!(expired.contains(">Expired<"), "{label}: {expired}");
        let button = expired.split("<button").find(|b| b.contains(r#"id="leg-m0-yes-renew""#)).expect("Renew");
        assert!(
            button.contains(r#"hx-post="/markets/m0-yes/renew""#) && button.contains(r##"<use href="#i-refresh"/>"##)
        );
        assert!(button.contains(&format!(r#"title="{title}""#)), "{label}: {button}");
        assert!(button.contains(&format!("</svg>{label}</button>")), "{label}: {button}");
        assert!(!button.contains("hx-confirm") && !expired.contains(">expired<"), "{label}: {expired}");
        let running = farms_row(&table, "m0-no");
        assert!(!running.contains("-renew") && running.contains(">6d 23h<"), "{label}: {running}");
    }
}

/// A renewed leg that was paused stays paused, and the bulk toast counts it
/// apart; the bulk button doesn't promise paused legs farm again.
#[tokio::test]
async fn bulk_renew_counts_the_renewed_legs_that_stay_paused() {
    let legs = [bulk_market(0, true), bulk_market(1, false)].concat();
    let mut legs = with_expired(legs, &["m0-yes", "m1-yes"]);
    legs[0].paused = true;
    let (app, pw, engine, _, _, saves) = app_with_legs(legs);
    let (cookie, csrf) = authed_with_csrf(&app, &pw).await;
    let reply = post_bulk(&app, &cookie, bulk_body(&csrf, "renew", &["0xb000", "0xb001"]), true).await;
    let told = "Renewed 2 legs (1 stays paused); 1 didn't need it yet and was left as it is.";
    assert_eq!(reply.toast(), notice(told));
    assert_eq!(saves_of(&saves), 1, "one save");
    assert!(leg_of(&*engine.read().await, "m0-yes").paused, "stays paused");

    let (_, page, _) = get_authed(&app, &cookie, "/markets").await;
    let bar = page.split(r#"id="markets-bulk-controls""#).nth(1).expect("bulk bar");
    let button = bar.split("<button").find(|b| b.contains(r#"{"action":"renew"}"#)).expect("Renew");
    assert!(button.contains("paused ones stay paused") && !button.contains("then farms again"), "{button}");
}

/// Bulk Renew takes the legs Last call shows: expired, or 24 hours or less
/// left. A leg with more time, or with no expiry, is left as it is.
#[tokio::test]
async fn bulk_renew_takes_the_legs_in_their_last_24_hours() {
    let hours = chrono::Duration::hours;
    let cases = [
        (hours(1), true),
        (hours(24), true),
        (hours(24) + chrono::Duration::minutes(1), false),
        (chrono::Duration::days(7), false),
        (chrono::Duration::days(36_500), false),
        (-hours(1), true),
    ];
    let mut legs: Vec<_> = (0..cases.len()).flat_map(|i| bulk_market(i, false)).collect();
    for (leg, (left, _)) in legs.iter_mut().zip(cases) {
        leg.expires_at = chrono::Utc::now() + left;
    }
    let was = legs.clone();
    let (app, pw, engine, markets_file, _, saves) = app_with_legs(legs);
    save_defaults(&markets_file, Some(r#"{"expires":"3d"}"#));
    let (cookie, csrf) = authed_with_csrf(&app, &pw).await;
    let cids: Vec<&str> = was.iter().map(|leg| leg.condition_id.as_str()).collect();
    let before = chrono::Utc::now();
    let reply = post_bulk(&app, &cookie, bulk_body(&csrf, "renew", &cids), true).await;
    let after = chrono::Utc::now();
    assert_eq!(reply.toast(), notice("Renewed 3 legs; 3 didn't need it yet and were left as they are."));
    assert_eq!(saves_of(&saves), 1, "one save");
    let s = engine.read().await;
    for (leg, (left, renewed)) in was.iter().zip(cases) {
        let now = leg_of(&s, &leg.id).expires_at;
        if renewed {
            let days = chrono::Duration::days(3);
            assert!(now >= before + days && now <= after + days, "{left}: the default from now, not {now}");
        } else {
            assert_eq!(now, leg.expires_at, "{left}: left as it was");
        }
    }
}

/// With a default under 24 hours, a leg that already ends later than the
/// default from now is left as it is: Renew never shortens a farm.
#[tokio::test]
async fn bulk_renew_never_shortens_a_leg() {
    let mut legs = [bulk_market(0, false), bulk_market(1, false)].concat();
    legs[0].expires_at = chrono::Utc::now() + chrono::Duration::hours(20);
    legs[1].expires_at = chrono::Utc::now() + chrono::Duration::hours(5);
    let longer = legs[0].expires_at;
    let (app, pw, engine, markets_file, _, saves) = app_with_legs(legs);
    save_defaults(&markets_file, Some(r#"{"expires":"custom","expires_custom":12,"expires_custom_unit":"h"}"#));
    let (cookie, csrf) = authed_with_csrf(&app, &pw).await;

    let reply = post_bulk(&app, &cookie, bulk_body(&csrf, "renew", &["0xb000"]), true).await;
    assert_eq!(reply.toast(), notice("None of the selected legs needs renewing yet."));
    assert_eq!(leg_of(&*engine.read().await, "m0-yes").expires_at, longer);
    assert_eq!(saves_of(&saves), 0, "nothing saved");

    let before = chrono::Utc::now();
    let reply = post_bulk(&app, &cookie, bulk_body(&csrf, "renew", &["0xb000", "0xb001"]), true).await;
    let after = chrono::Utc::now();
    assert_eq!(reply.toast(), notice("Renewed 1 leg; 1 didn't need it yet and was left as it is."));
    let s = engine.read().await;
    assert_eq!(leg_of(&s, "m0-yes").expires_at, longer);
    let (renewed, span) = (leg_of(&s, "m1-yes").expires_at, chrono::Duration::hours(12));
    assert!(renewed >= before + span && renewed <= after + span, "5 hours left: 12 hours from now, not {renewed}");
    assert_eq!(saves_of(&saves), 1, "one save");
}

/// A paused leg in its last 24 hours is renewed too, stays paused, and is
/// counted as such.
#[tokio::test]
async fn bulk_renew_keeps_a_paused_leg_in_its_last_24_hours_paused() {
    let mut legs = bulk_market(0, false);
    legs[0].expires_at = chrono::Utc::now() + chrono::Duration::hours(5);
    legs[0].paused = true;
    let (app, pw, engine, _, _, saves) = app_with_legs(legs);
    let (cookie, csrf) = authed_with_csrf(&app, &pw).await;
    let before = chrono::Utc::now();
    let reply = post_bulk(&app, &cookie, bulk_body(&csrf, "renew", &["0xb000"]), true).await;
    assert_eq!(reply.toast(), notice("Renewed 1 leg (1 stays paused)."));
    let leg = leg_of(&*engine.read().await, "m0-yes").clone();
    assert!(leg.expires_at >= before + chrono::Duration::days(7) && leg.paused, "{leg:?}");
    assert_eq!(saves_of(&saves), 1, "one save");
}

/// The row's own Renew is for expired legs only: one with 5 hours left is
/// left as it is.
#[tokio::test]
async fn the_rows_renew_still_refuses_a_leg_in_its_last_24_hours() {
    let mut legs = bulk_market(0, false);
    legs[0].expires_at = chrono::Utc::now() + chrono::Duration::hours(5);
    let was = legs[0].expires_at;
    let (app, pw, engine, _, _, saves) = app_with_legs(legs);
    let (cookie, csrf) = authed_with_csrf(&app, &pw).await;
    let (_, trigger) = post_as(&app, &cookie, "/markets/m0-yes/renew", format!("csrf={csrf}")).await;
    let trigger = trigger.expect("a toast");
    assert!(trigger.contains("pf-notice") && trigger.contains("Not expired; nothing changed."), "{trigger}");
    assert_eq!(leg_of(&*engine.read().await, "m0-yes").expires_at, was);
    assert_eq!(saves_of(&saves), 0, "nothing saved");
}

/// A leg paused before it expired shows Expired with a paused tag, its
/// Renew button (saying it stays paused) and its Resume button; with an
/// order still in flight it says Pausing and offers no Renew.
#[tokio::test]
async fn farms_shows_a_paused_expired_leg_as_expired_with_renew() {
    let mut legs = with_expired(bulk_market(0, true), &["m0-yes", "m0-no"]);
    legs[0].paused = true;
    legs[1].paused = true;
    let (app, pw, engine, ..) = app_with_legs(legs);
    let placing = polyfarmer::types::OrderStatus::Placing { price: rust_decimal_macros::dec!(0.4) };
    engine.write().await.order_status.insert("m0-no".into(), placing);
    let cookie = login(&app, &pw).await;
    let (_, table, _) = get_authed(&app, &cookie, "/markets/table").await;
    let row = farms_row(&table, "m0-yes");
    assert!(row.contains(r#"<span class="pill expired" title="Expired and paused: no order."#), "{row}");
    let tag = r#"<span class="tag" title="Paused: it stays paused after Renew until you Resume">paused</span>"#;
    assert!(row.contains(tag), "{row}");
    let button = row.split("<button").find(|b| b.contains(r#"id="leg-m0-yes-renew""#)).expect("Renew");
    let title = "Renew: expires 7 days from now (your default in Settings); it stays paused until you Resume";
    assert!(button.contains(r#"hx-post="/markets/m0-yes/renew""#) && button.contains(title), "{button}");
    assert!(table.contains(r#"id="leg-m0-yes-toggle" title="Resume""#), "the play button still shows");
    let pausing = farms_row(&table, "m0-no");
    assert!(pausing.contains(">Pausing<") && !pausing.contains("-renew") && !pausing.contains(">paused<"), "{pausing}");
    assert!(pausing.contains(">expired<"), "{pausing}");
}

/// Renew on a paused, expired leg moves its expiry and keeps it paused: the
/// row then shows Paused with its time left and no Renew.
#[tokio::test]
async fn renew_of_a_paused_expired_leg_keeps_it_paused() {
    let mut legs = with_expired(bulk_market(0, false), &["m0-yes"]);
    legs[0].paused = true;
    let (app, pw, engine, ..) = app_with_legs(legs);
    let (cookie, csrf) = authed_with_csrf(&app, &pw).await;
    let before = chrono::Utc::now();
    let (body, trigger) = post_as(&app, &cookie, "/markets/m0-yes/renew", format!("csrf={csrf}")).await;
    assert!(trigger.is_none(), "{trigger:?}");
    let leg = leg_of(&*engine.read().await, "m0-yes").clone();
    assert!(leg.expires_at >= before + chrono::Duration::days(7) && leg.paused, "{leg:?}");
    let row = farms_row(&body, "m0-yes");
    assert!(row.contains(r#"<span class="pill paused""#) && row.contains(">Paused<"), "{row}");
    assert!(!row.contains("-renew") && !row.contains(">paused<") && row.contains(">6d 23h<"), "{row}");
}

// ── Farms: search and filters ────────────────────────────────────────────

/// The marks on leg `id`'s row, for the filters over the table (app.js).
fn farms_marks<'a>(table: &'a str, id: &str) -> Vec<&'a str> {
    let (_, marks) = farms_row(table, id).split_once(r#"data-marks=""#).expect("the leg's marks");
    marks.split('"').next().unwrap().split_whitespace().collect()
}

/// Last call marks a leg with 24 hours or less left, or already expired,
/// paused or not. Each leg is judged by its own time.
#[tokio::test]
async fn farms_marks_each_leg_that_expires_within_a_day() {
    let left = |span| chrono::Utc::now() + span;
    let cases = [
        ("24h00", left(chrono::Duration::hours(24)), true),
        ("24h01", left(chrono::Duration::hours(24) + chrono::Duration::minutes(1)), false),
        ("1 min", left(chrono::Duration::minutes(1)), true),
        ("expired", left(-chrono::Duration::hours(1)), true),
        ("never", left(chrono::Duration::days(36500)), false),
    ];
    for (name, expires_at, marked) in cases {
        for paused in [false, true] {
            let mut legs = bulk_market(0, true);
            legs[0].expires_at = expires_at;
            legs[0].paused = paused;
            let (app, pw, ..) = app_with_legs(legs);
            let cookie = login(&app, &pw).await;
            let (_, table, _) = get_authed(&app, &cookie, "/markets/table").await;
            let expected: &[&str] = if marked { &["last-call"] } else { &[] };
            assert_eq!(farms_marks(&table, "m0-yes"), expected, "{name}, paused: {paused}");
            assert!(farms_marks(&table, "m0-no").is_empty(), "{name}: the other leg has a week left");
        }
    }
}

/// The row with the search box stands outside what a refresh replaces, so the
/// box keeps its text, focus and cursor. Its numbers count farms, not legs.
#[tokio::test]
async fn farms_search_row_is_outside_the_refreshed_table() {
    let legs = [bulk_market(0, true), bulk_market(1, false), bulk_market(2, false)].concat();
    let (app, pw, ..) = app_with_legs(with_expired(legs, &["m0-yes", "m0-no", "m2-yes"]));
    let cookie = login(&app, &pw).await;
    let (_, page, _) = get_authed(&app, &cookie, "/markets").await;
    let (_, table, _) = get_authed(&app, &cookie, "/markets/table").await;

    let panel = tag_at_id(&page, "markets-panel").0;
    for id in ["farms-count", "farms-tools", "farms-q", "farms-none"] {
        assert!(tag_at_id(&page, id).0 < panel, "#{id} stands before the panel");
        assert!(!table.contains(id), "#{id} is not in the table's answer");
    }
    assert!(!tag_at_id(&page, "farms-tools").1.contains(" hidden"), "shown with farms");
    assert!(page.contains(r#"id="farms-count" aria-live="polite">3</span>"#), "every farm");
    let (_, chip) = page.split_once(r#"data-only="last-call""#).expect("the chip");
    let chip = chip.split("</button>").next().unwrap();
    assert!(chip.contains(r#"aria-pressed="false""#) && chip.contains("Last call"), "{chip}");
    assert!(chip.contains(r#"<span class="num">2</span>"#), "two farms, three legs: {chip}");
    assert!(!page.contains("updates as the engine acts") && !table.contains("updates as the engine acts"));
    assert!(table.contains(r#"<caption class="sr-only">Tracked markets</caption>"#), "the table keeps its name");
}

/// The Whales filter has a button of its own beside Last call, and a leg whose
/// holders or book aren't known says so instead of "no": on the page, after a
/// refresh and in the answer of an action.
#[tokio::test]
async fn farms_whales_filter_never_reads_not_known_as_no() {
    let mut legs = [bulk_market(0, true), bulk_market(1, false)].concat();
    for leg in &mut legs {
        leg.condition_id = format!("0x{:0>64}", leg.condition_id.trim_start_matches("0x"));
    }
    legs[1].min_depth_between = rust_decimal::Decimal::ZERO;
    let (app, pw, _, _, state, _) = app_with_legs(legs);
    // The lookup is out and unanswered, so none starts and nothing leaves the test.
    state.caches.holders.get_swr("lookup", std::future::pending::<Result<_, ()>>);
    let (cookie, csrf) = authed_with_csrf(&app, &pw).await;
    let (_, page, _) = get_authed(&app, &cookie, "/markets").await;
    let (_, chip) = page.split_once(r#"data-only="whales""#).expect("the chip");
    let (chip, after) = chip.split_once("</button>").unwrap();
    assert!(chip.contains(r##"href="#i-warn""##) && chip.contains(r#"Whales <span class="num">–</span>"#), "{chip}");
    assert!(chip.contains(r#"title="Farms where one holder is worth more than your Min depth""#), "{chip}");
    assert!(after.contains(r#"data-only="last-call""#), "left of Last call");

    let (_, table, _) = get_authed(&app, &cookie, "/markets/table").await;
    let (answer, _) = post_as(&app, &cookie, "/markets/m1-yes/pause", format!("csrf={csrf}")).await;
    for html in [&page, &table, &answer] {
        for (id, unsure) in [("m0-yes", true), ("m0-no", false), ("m1-yes", true)] {
            assert_eq!(farms_row(html, id).contains(r#"data-unsure="whales""#), unsure, "{id}: Min depth 0 is a no");
            assert!(farms_marks(html, id).is_empty(), "{id}");
        }
        assert!(html.contains(r#"data-note="Checking holders…""#), "still asking, not a market that can't be");
    }
    let (_, overview, _) = get_authed(&app, &cookie, "/").await;
    assert!(!overview.contains("whale"), "the Overview has none of it");
}

/// Without farms there is nothing to search: only the empty state shows.
#[tokio::test]
async fn farms_without_a_market_shows_no_search_row() {
    let (app, pw, ..) = app_with_legs(Vec::new());
    let cookie = login(&app, &pw).await;
    let (_, page, _) = get_authed(&app, &cookie, "/markets").await;
    assert!(tag_at_id(&page, "farms-tools").1.contains(" hidden"), "no search and no chip");
    assert!(tag_at_id(&page, "farms-none").1.contains(" hidden"));
    assert!(page.contains("No markets yet"));
}

// ── The bell: alerts that need the owner, newer than a shared "seen" marker ──

use polyfarmer::types::{Alert, AlertKind, AlertLevel};

/// An alert `mins` minutes old.
fn alert_ago(mins: i64, level: AlertLevel, kind: AlertKind, msg: &str) -> Alert {
    Alert { ts: chrono::Utc::now() - chrono::Duration::minutes(mins), ..Alert::new(level, kind, None, msg) }
}

/// `n` routine "Order replaced" alerts, the newest `mins` minutes old.
fn routine_ago(n: usize, mins: i64) -> Vec<Alert> {
    (0..n)
        .map(|i| {
            let ts = chrono::Utc::now() - chrono::Duration::minutes(mins) - chrono::Duration::seconds((n - i) as i64);
            Alert {
                ts,
                ..Alert::new(AlertLevel::Info, AlertKind::OrderPlaced, None, format!("Order replaced · X {i}"))
            }
        })
        .collect()
}

/// A signed-in app with its own data dir holding `alerts` (oldest first, as
/// the engine appends them) and, if given, `bell` as bell.json:
/// (router, state, data dir, cookie, CSRF token).
async fn bell_app(alerts: &[Alert], bell: Option<&str>) -> (Router, WebState, std::path::PathBuf, String, String) {
    let dir = unique_dir();
    let store = CredentialStore::open(dir.clone()).unwrap();
    let pw = "test-password-123".to_string();
    store.set_password(&pw).unwrap();
    let alerts_file = dir.join("alerts.json");
    for a in alerts {
        polyfarmer::storage::append_alert(&alerts_file, a).unwrap();
    }
    if let Some(bell) = bell {
        std::fs::write(dir.join("bell.json"), bell).unwrap();
    }
    let state = bell_state(store, &alerts_file);
    let app = router(state.clone());
    let (cookie, csrf) = authed_with_csrf(&app, &pw).await;
    (app, state, dir, cookie, csrf)
}

fn bell_state(store: CredentialStore, alerts_file: &std::path::Path) -> WebState {
    let (alert_tx, _) = tokio::sync::broadcast::channel(16);
    WebState::with_config(
        Arc::new(store),
        empty_engine(),
        None,
        alert_tx,
        alerts_file.to_path_buf(),
        Arc::new(tokio::sync::Notify::new()),
    )
}

/// The `bell` event in a chunk of the stream, if it holds one.
fn bell_event(text: &str) -> Option<serde_json::Value> {
    let mut lines = text.lines().skip_while(|l| *l != "event: bell");
    lines.next()?;
    let data = lines.find_map(|l| l.strip_prefix("data: "))?;
    Some(serde_json::from_str(data).unwrap())
}

/// The next `bell` event on `events` within two seconds.
async fn next_bell(events: &mut EventStream) -> serde_json::Value {
    loop {
        let got = next_from(events, std::time::Duration::from_secs(2)).await;
        let Ok(Some(text)) = got else { panic!("no bell event: {got:?}") };
        if let Some(bell) = bell_event(&text) {
            return bell;
        }
    }
}

/// What the bell shows, as a page gets it: the first event of a new stream.
async fn bell_of(app: &Router, cookie: &str) -> serde_json::Value {
    next_bell(&mut open_events(app, cookie).await).await
}

fn bell_seen(bell: &serde_json::Value) -> Option<chrono::DateTime<chrono::Utc>> {
    bell["seen"].as_str().map(|s| chrono::DateTime::parse_from_rfc3339(s).unwrap().to_utc())
}

async fn mark_seen(app: &Router, cookie: &str, csrf: &str, ts: chrono::DateTime<chrono::Utc>) -> StatusCode {
    post_form(app, cookie, "/alerts/seen", format!("csrf={csrf}&ts={}", enc(&ts.to_rfc3339()))).await.0
}

/// The feed rows of the bell's Needs you list.
async fn needs_rows(app: &Router, cookie: &str) -> Vec<String> {
    let (status, needs, _) = get_authed(app, cookie, "/activity/recent?only=needs").await;
    assert_eq!(status, StatusCode::OK);
    needs.lines().filter(|l| l.contains("feed-row")).map(str::to_string).collect()
}

/// Only action and heads_up alerts newer than the marker count: not older
/// ones, and never routine or resolved ones.
#[tokio::test]
async fn the_bell_counts_alerts_that_need_the_owner_newer_than_the_seen_marker() {
    use AlertKind::*;
    use AlertLevel::*;
    let seen = chrono::Utc::now() - chrono::Duration::minutes(60);
    let alerts = [
        alert_ago(90, Error, Engine, "Engine start aborted"),
        alert_ago(70, Warn, Paused, "Auto-paused · X"),
        alert_ago(30, Warn, Fill, "Order filled · X"),
        alert_ago(25, Info, OrderPlaced, "Order placed · X"),
        alert_ago(20, Info, Summary, "Hourly summary"),
        alert_ago(15, Info, Connection, "WS connected"),
        alert_ago(10, Info, Expired, "Expired · X"),
        alert_ago(5, Error, Rejected, "Order placement failed"),
    ];
    let marker = format!(r#"{{"seen":"{}"}}"#, seen.to_rfc3339());
    let (app, _, _, cookie, _) = bell_app(&alerts, Some(&marker)).await;
    let bell = bell_of(&app, &cookie).await;
    assert_eq!(bell["count"], 3, "the fill, the expiry and the rejection: {bell}");
    assert_eq!(bell_seen(&bell), Some(seen), "{bell}");
}

/// A busy bot writes hundreds of routine alerts after one that needs the
/// owner: it still counts, and it is still in the Needs you list.
#[tokio::test]
async fn an_alert_that_needs_the_owner_stays_counted_behind_400_routine_ones() {
    let seen = chrono::Utc::now() - chrono::Duration::hours(12);
    let mut alerts = vec![alert_ago(600, AlertLevel::Warn, AlertKind::Paused, "Auto-paused · X")];
    alerts.extend(routine_ago(400, 60));
    let marker = format!(r#"{{"seen":"{}"}}"#, seen.to_rfc3339());
    let (app, _, _, cookie, _) = bell_app(&alerts, Some(&marker)).await;
    let rows = needs_rows(&app, &cookie).await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert!(rows[0].contains("att-heads_up"), "{rows:?}");
    assert_eq!(bell_of(&app, &cookie).await["count"], 1);
}

/// After a restart the bell reads what needs the owner back from the log,
/// and from the rotated log when the current one holds too few.
#[tokio::test]
async fn the_bell_is_seeded_from_the_rotated_log_too() {
    let dir = unique_dir();
    let store = CredentialStore::open(dir.clone()).unwrap();
    store.set_password("test-password-123").unwrap();
    let alerts_file = dir.join("alerts.json");
    let rotated = polyfarmer::storage::rotated_alerts(&alerts_file);
    let old = alert_ago(90, AlertLevel::Error, AlertKind::Rejected, "Order placement failed");
    polyfarmer::storage::append_alert(&rotated, &old).unwrap();
    for a in routine_ago(5, 10) {
        polyfarmer::storage::append_alert(&alerts_file, &a).unwrap();
    }
    let app = router(bell_state(store, &alerts_file));
    let cookie = login(&app, "test-password-123").await;
    let rows = needs_rows(&app, &cookie).await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert!(rows[0].contains("att-action"), "{rows:?}");
    assert_eq!(bell_of(&app, &cookie).await["count"], 1);
}

/// A live alert counts the moment it is sent, before it reaches the log,
/// and every open stream gets the new count; a routine one changes nothing.
#[tokio::test]
async fn a_live_alert_raises_the_count_on_every_stream() {
    let (app, state, _, cookie, _) = bell_app(&[], None).await;
    let mut events = open_events(&app, &cookie).await;
    assert_eq!(next_bell(&mut events).await["count"], 0, "the first event is the bell");
    let routine = Alert::new(AlertLevel::Info, AlertKind::OrderPlaced, None, "Order placed · X");
    state.alert_tx.send(routine).unwrap();
    let fill = Alert::new(AlertLevel::Warn, AlertKind::Fill, None, "Order filled · X");
    state.alert_tx.send(fill).unwrap();
    assert_eq!(next_bell(&mut events).await["count"], 1);
    assert_eq!(bell_of(&app, &cookie).await["count"], 1, "a new stream starts with it");
    assert_eq!(needs_rows(&app, &cookie).await.len(), 1);
}

/// Never seen (no bell.json), or a bell.json that can't be read: only the
/// last 24 hours count, so a fresh install doesn't show hundreds. The page
/// still loads.
#[tokio::test]
async fn a_missing_or_unreadable_marker_counts_the_last_day_only() {
    use AlertKind::*;
    use AlertLevel::*;
    let alerts = [
        alert_ago(30 * 60, Error, Rejected, "Order placement failed"),
        alert_ago(25 * 60, Warn, Paused, "Auto-paused · X"),
        alert_ago(120, Warn, Fill, "Order filled · X"),
        alert_ago(60, Error, Engine, "Engine start aborted"),
        alert_ago(30, Info, OrderPlaced, "Order placed · X"),
    ];
    for bell in [None, Some("not json"), Some(r#"{"seen":5}"#), Some("")] {
        let (app, _, _, cookie, _) = bell_app(&alerts, bell).await;
        let got = bell_of(&app, &cookie).await;
        assert_eq!(got["count"], 2, "{bell:?}: {got}");
        assert!(got["seen"].is_null(), "{bell:?}: {got}");
        let (status, _, _) = get_authed(&app, &cookie, "/").await;
        assert_eq!(status, StatusCode::OK, "{bell:?}");
    }
}

/// A marker in the future on disk (a clock correction, a restored backup) is
/// read as now, so alerts after now still count.
#[tokio::test]
async fn a_marker_in_the_future_on_disk_loads_as_now() {
    let before = chrono::Utc::now();
    let marker = format!(r#"{{"seen":"{}"}}"#, (before + chrono::Duration::days(1)).to_rfc3339());
    let (app, state, _, cookie, _) = bell_app(&[], Some(&marker)).await;
    let seen = bell_seen(&bell_of(&app, &cookie).await).unwrap();
    assert!(seen >= before && seen <= chrono::Utc::now(), "{seen}");
    let mut events = open_events(&app, &cookie).await;
    next_bell(&mut events).await;
    state.alert_tx.send(Alert::new(AlertLevel::Error, AlertKind::Rejected, None, "Order placement failed")).unwrap();
    assert_eq!(next_bell(&mut events).await["count"], 1);
}

/// A mark is saved to bell.json and read back by a restarted app; an older
/// mark is ignored, and one in the future counts as now.
#[tokio::test]
async fn the_seen_marker_round_trips_and_only_moves_forward() {
    let (app, _, dir, cookie, csrf) = bell_app(&[], None).await;
    let newer = chrono::Utc::now() - chrono::Duration::minutes(5);
    let older = newer - chrono::Duration::minutes(30);
    assert_eq!(mark_seen(&app, &cookie, &csrf, newer).await, StatusCode::NO_CONTENT);
    assert_eq!(bell_seen(&bell_of(&app, &cookie).await), Some(newer));
    assert_eq!(mark_seen(&app, &cookie, &csrf, older).await, StatusCode::NO_CONTENT);
    assert_eq!(bell_seen(&bell_of(&app, &cookie).await), Some(newer), "an older mark is ignored");

    let saved: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(dir.join("bell.json")).unwrap()).unwrap();
    assert_eq!(saved["seen"].as_str().map(|s| chrono::DateTime::parse_from_rfc3339(s).unwrap()), Some(newer.into()));
    let restarted = bell_state(CredentialStore::open(dir.clone()).unwrap(), &dir.join("alerts.json"));
    let app2 = router(restarted);
    let cookie2 = login(&app2, "test-password-123").await;
    assert_eq!(bell_seen(&bell_of(&app2, &cookie2).await), Some(newer), "read back after a restart");

    let before = chrono::Utc::now();
    assert_eq!(mark_seen(&app, &cookie, &csrf, before + chrono::Duration::days(1)).await, StatusCode::NO_CONTENT);
    let clamped = bell_seen(&bell_of(&app, &cookie).await).unwrap();
    assert!(clamped >= before && clamped <= chrono::Utc::now(), "a future mark is clamped to now: {clamped}");
}

/// The browser reads times to the millisecond: marking the first of two
/// alerts in the same millisecond clears both.
#[tokio::test]
async fn alerts_in_the_same_millisecond_are_seen_together() {
    let first = alert_ago(5, AlertLevel::Warn, AlertKind::Fill, "Order filled · X");
    let mut second = Alert::new(AlertLevel::Error, AlertKind::Rejected, None, "Order placement failed");
    let ms = first.ts.timestamp_millis();
    second.ts = chrono::DateTime::from_timestamp_millis(ms).unwrap() + chrono::Duration::microseconds(700);
    let mut first = first;
    first.ts = chrono::DateTime::from_timestamp_millis(ms).unwrap() + chrono::Duration::microseconds(100);
    let (app, _, _, cookie, csrf) = bell_app(&[first.clone(), second], None).await;
    assert_eq!(bell_of(&app, &cookie).await["count"], 2);
    assert_eq!(mark_seen(&app, &cookie, &csrf, first.ts).await, StatusCode::NO_CONTENT);
    assert_eq!(bell_of(&app, &cookie).await["count"], 0);
}

/// Two devices marking at once can't lose the newer mark.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_marks_keep_the_newest() {
    let (app, _, dir, cookie, csrf) = bell_app(&[], None).await;
    let base = chrono::Utc::now() - chrono::Duration::hours(1);
    // Out of order on purpose: the newest is neither first nor last.
    let offsets = [7, 3, 19, 1, 12, 0, 15, 9, 4, 18, 2, 11, 6, 16, 8, 13, 5, 17, 10, 14];
    let mut set = tokio::task::JoinSet::new();
    for m in offsets {
        let (app, cookie, csrf) = (app.clone(), cookie.clone(), csrf.clone());
        set.spawn(async move { mark_seen(&app, &cookie, &csrf, base + chrono::Duration::minutes(m)).await });
    }
    for status in set.join_all().await {
        assert_eq!(status, StatusCode::NO_CONTENT);
    }
    let newest = base + chrono::Duration::minutes(19);
    assert_eq!(bell_seen(&bell_of(&app, &cookie).await), Some(newest));
    let saved: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(dir.join("bell.json")).unwrap()).unwrap();
    assert_eq!(saved["seen"].as_str().map(|s| chrono::DateTime::parse_from_rfc3339(s).unwrap()), Some(newest.into()));
}

/// Marking seen is a dashboard write: without the session's CSRF token it is
/// refused and the marker stays.
#[tokio::test]
async fn marking_seen_needs_the_csrf_token() {
    let (app, _, dir, cookie, _) = bell_app(&[], None).await;
    let ts = enc(&chrono::Utc::now().to_rfc3339());
    for body in [format!("ts={ts}"), format!("csrf=wrong&ts={ts}")] {
        let (status, _) = post_form(&app, &cookie, "/alerts/seen", body.clone()).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    }
    assert!(bell_of(&app, &cookie).await["seen"].is_null());
    assert!(!dir.join("bell.json").exists());
}

/// Signed out, the bell's routes send the browser to the login page like
/// every other dashboard route.
#[tokio::test]
async fn the_bell_routes_need_a_login() {
    let (app, _, _, _, _) = bell_app(&[], None).await;
    let res = app.clone().oneshot(Request::builder().uri("/login").body(Body::empty()).unwrap()).await.unwrap();
    let anonymous = session_cookie(&res).unwrap();
    let csrf = extract_csrf(&body_string(res).await);
    let ts = enc(&chrono::Utc::now().to_rfc3339());
    let (status, location, _) = post_no_follow(&app, &anonymous, "/alerts/seen", format!("csrf={csrf}&ts={ts}")).await;
    assert!(status.is_redirection(), "{status}");
    assert_eq!(location.as_deref(), Some("/login"));
    let res =
        app.oneshot(Request::builder().uri("/activity/recent?only=needs").body(Body::empty()).unwrap()).await.unwrap();
    assert!(res.status().is_redirection(), "{}", res.status());
    assert_eq!(res.headers().get(header::LOCATION).unwrap(), "/login");
}

/// A mark that moves the marker reaches every open stream as the bell's new
/// state: the marker and the count left after it.
#[tokio::test]
async fn marking_seen_tells_every_open_stream() {
    let fill = alert_ago(2, AlertLevel::Warn, AlertKind::Fill, "Order filled · X");
    let later = alert_ago(1, AlertLevel::Error, AlertKind::Rejected, "Order placement failed");
    let (app, _, _, cookie, csrf) = bell_app(&[fill.clone(), later], None).await;
    let mut first = open_events(&app, &cookie).await;
    let mut second = open_events(&app, &cookie).await;
    for events in [&mut first, &mut second] {
        assert_eq!(next_bell(events).await["count"], 2, "both unseen to start with");
    }
    assert_eq!(mark_seen(&app, &cookie, &csrf, fill.ts).await, StatusCode::NO_CONTENT);
    for events in [&mut first, &mut second] {
        let data = next_bell(events).await;
        assert_eq!(bell_seen(&data), Some(fill.ts), "{data}");
        assert_eq!(data["count"], 1, "the rejection after it is still unseen: {data}");
    }
    // A mark that doesn't move the marker sends nothing.
    assert_eq!(mark_seen(&app, &cookie, &csrf, fill.ts).await, StatusCode::NO_CONTENT);
    assert_eq!(next_from(&mut first, std::time::Duration::from_millis(300)).await, Err(()));
}

/// Every page's bell is a button for the Alerts popover; its count comes as
/// the first event of the page's stream.
#[tokio::test]
async fn the_page_renders_the_bell_and_its_count() {
    let alerts = [alert_ago(3, AlertLevel::Warn, AlertKind::Expired, "Expired · X")];
    let (app, _, _, cookie, _) = bell_app(&alerts, None).await;
    let (_, page, _) = get_authed(&app, &cookie, "/").await;
    let bell = page.split("<button").find(|b| b.contains(r#"id="pf-bell""#)).expect("the bell");
    assert!(bell.contains(r#"aria-expanded="false""#) && bell.contains(r#"aria-controls="pf-bell-pop""#), "{bell}");
    assert!(
        page.contains(r#"id="pf-bell-pop""#) && !page.contains(r#"id="pf-win""#),
        "the popover replaces the window"
    );
    assert_eq!(bell_of(&app, &cookie).await["count"], 1);
    let (status, _, _) = get_authed(&app, &cookie, "/alerts/bell").await;
    assert_eq!(status, StatusCode::NOT_FOUND, "the stream replaces the old count route");
}

/// The popover's Needs you tab lists only action and heads_up rows, and says
/// so when there are none.
#[tokio::test]
async fn the_needs_you_list_has_only_alerts_that_need_the_owner() {
    use AlertKind::*;
    use AlertLevel::*;
    let alerts = [
        alert_ago(9, Info, OrderPlaced, "Order placed · X"),
        alert_ago(8, Warn, Fill, "Order filled · X"),
        alert_ago(7, Info, Connection, "WS connected"),
        alert_ago(6, Error, Rejected, "Order placement failed"),
    ];
    let (app, _, _, cookie, _) = bell_app(&alerts, None).await;
    let rows = needs_rows(&app, &cookie).await;
    assert_eq!(rows.len(), 2, "{rows:?}");
    assert!(rows[0].contains("att-action") && rows[1].contains("att-heads_up"), "{rows:?}");
    let (_, all, _) = get_authed(&app, &cookie, "/activity/recent").await;
    assert_eq!(all.lines().filter(|l| l.contains("feed-row")).count(), 4, "{all}");

    let (app, _, _, cookie, _) = bell_app(&alerts[..1], None).await;
    let (_, none, _) = get_authed(&app, &cookie, "/activity/recent?only=needs").await;
    assert!(none.contains("You're all caught up.") && !none.contains("feed-row"), "{none}");
    let (status, _, _) = get_authed(&app, &cookie, "/activity/recent?only=bogus").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

// ── Alert rows: market links, what the fold reads, older pages ──────────────

/// A tracked leg on market `cid` (Yes) whose stored URL ends in `slug`.
fn leg_on(cid: &str, slug: &str) -> polyfarmer::types::MarketConfig {
    use rust_decimal_macros::dec;
    polyfarmer::types::MarketConfig {
        id: format!("mar_{cid}"),
        url: format!("https://polymarket.com/event/e/{slug}"),
        label: format!("Market {cid}"),
        condition_id: cid.into(),
        token_id: format!("tok{cid}"),
        token_label: "Yes".into(),
        tick_size: dec!(0.01),
        distance: dec!(0.02),
        min_depth_between: dec!(500),
        order_size: dec!(100),
        expires_at: chrono::Utc::now() + chrono::Duration::days(7),
        paused: true,
        benchmark_bid: None,
        max_volatility: None,
        expiry_told: None,
    }
}

/// One alerts.json line, as the engine writes it, `secs` after a fixed
/// start two days ago, with `extra` keys merged in.
fn log_line(secs: i64, kind: &str, market: Option<&str>, message: &str, extra: serde_json::Value) -> String {
    let start = chrono::Utc::now().date_naive().and_hms_opt(0, 0, 0).unwrap().and_utc() - chrono::Duration::days(2);
    let mut line = serde_json::json!({
        "ts": (start + chrono::Duration::seconds(secs)).to_rfc3339(),
        "level": "info",
        "message": message,
        "kind": kind,
    });
    if let Some(m) = market {
        line["market"] = m.into();
    }
    if let serde_json::Value::Object(extra) = extra {
        for (k, v) in extra {
            line[k] = v;
        }
    }
    line.to_string()
}

/// A signed-in app whose engine tracks `legs`, with `lines` (oldest first)
/// in alerts.json and `rotated` in alerts.json.1: (router, state, cookie).
async fn feed_app(
    legs: Vec<polyfarmer::types::MarketConfig>,
    lines: &[String],
    rotated: &[String],
) -> (Router, WebState, String) {
    let dir = unique_dir();
    let store = CredentialStore::open(dir.clone()).unwrap();
    store.set_password("test-password-123").unwrap();
    let alerts_file = dir.join("alerts.json");
    let write = |path: &std::path::Path, lines: &[String]| {
        if !lines.is_empty() {
            std::fs::write(path, lines.iter().map(|l| format!("{l}\n")).collect::<String>()).unwrap();
        }
    };
    write(&alerts_file, lines);
    write(&polyfarmer::storage::rotated_alerts(&alerts_file), rotated);
    let engine = empty_engine();
    engine.try_write().unwrap().configs = legs;
    let (alert_tx, _) = tokio::sync::broadcast::channel(16);
    let state = WebState::with_config(
        Arc::new(store),
        engine,
        None,
        alert_tx,
        alerts_file,
        Arc::new(tokio::sync::Notify::new()),
    );
    let app = router(state.clone());
    let cookie = login(&app, "test-password-123").await;
    (app, state, cookie)
}

/// The feed rows in a page or fragment, newest first: each from its opening
/// tag to its time, its last part. Either line ending: a Windows checkout
/// renders the templates with CRLF.
fn feed_rows(html: &str) -> Vec<&str> {
    html.split(r#"<div class="feed-row "#)
        .skip(1)
        .map(|r| {
            let end = ["</span>\n</div>", "</span>\r\n</div>"].iter().filter_map(|e| r.find(e)).min();
            end.map_or(r, |at| &r[..at])
        })
        .collect()
}

/// A row about a market the bot tracks links to that market's page, as the
/// Farms table does, on the Activity page, in the bell's list and on the
/// Overview. A row about no market, about one the bot no longer tracks, or
/// about one whose stored link can't be opened has no link at all.
#[tokio::test]
async fn an_alert_row_links_to_its_market_only_when_the_market_view_can_open_it() {
    let none = serde_json::json!({});
    let lines = [
        log_line(1, "order_placed", Some("0x123"), "Order placed · Odd", none.clone()),
        log_line(2, "order_placed", Some("0xdef"), "Order placed · Gone", none.clone()),
        log_line(3, "engine", None, "Bot started", none.clone()),
        log_line(4, "order_placed", Some("0xabc"), "Order placed · Tracked", none),
    ];
    let legs = vec![leg_on("0xabc", "test-market"), leg_on("0x123", "weird%20slug")];
    let (app, _, cookie) = feed_app(legs, &lines, &[]).await;
    for path in ["/activity", "/activity/recent", "/"] {
        let (status, html, _) = get_authed(&app, &cookie, path).await;
        assert_eq!(status, StatusCode::OK, "{path}");
        let rows = feed_rows(&html);
        assert_eq!(rows.len(), 4, "{path}: {html}");
        assert!(
            rows[0].contains(r#"<a href="/markets/view?slug=test-market">Order placed · Tracked</a>"#),
            "{path}: {}",
            rows[0]
        );
        for row in &rows[1..] {
            assert!(!row.contains("<a "), "{path}: {row}");
        }
    }
}

/// Each row carries what the browser folds it by: its kind, its market, and
/// its outcome and price (in cents) when the alert has them. A line written
/// before alerts had any of them carries only its kind, `other`.
#[tokio::test]
async fn rows_carry_the_kind_market_outcome_and_price_the_fold_reads() {
    let priced = serde_json::json!({"outcome": "Yes", "price": "0.415"});
    let lines = [
        r#"{"ts":"2026-11-30T10:00:00Z","level":"info","message":"Order placed · Old"}"#.to_string(),
        log_line(1, "order_cancelled", Some("0xabc"), "Order cancelled · A", serde_json::json!({})),
        log_line(2, "order_placed", Some("0xabc"), "Order placed · A", priced),
    ];
    let (app, _, cookie) = feed_app(vec![leg_on("0xabc", "test-market")], &lines, &[]).await;
    let (_, html, _) = get_authed(&app, &cookie, "/activity").await;
    let rows: Vec<&str> = feed_rows(&html).into_iter().map(|r| r.split('>').next().unwrap()).collect();
    assert_eq!(rows.len(), 3, "{html}");
    for attr in
        [r#"data-kind="order_placed""#, r#"data-market="0xabc""#, r#"data-outcome="Yes""#, r#"data-price="41.5""#]
    {
        assert!(rows[0].contains(attr), "{attr}: {}", rows[0]);
    }
    assert!(rows[1].contains(r#"data-kind="order_cancelled""#), "{}", rows[1]);
    assert!(rows[1].contains(r#"data-market="0xabc""#), "{}", rows[1]);
    assert!(!rows[1].contains("data-outcome") && !rows[1].contains("data-price"), "{}", rows[1]);
    assert!(rows[2].contains(r#"data-kind="other""#), "{}", rows[2]);
    assert!(!rows[2].contains("data-market") && !rows[2].contains("data-outcome"), "{}", rows[2]);
}

/// The `alert` event of a chunk of the stream, if it holds one.
fn alert_event(text: &str) -> Option<serde_json::Value> {
    let mut lines = text.lines().skip_while(|l| *l != "event: alert");
    lines.next()?;
    let data = lines.find_map(|l| l.strip_prefix("data: "))?;
    Some(serde_json::from_str(data).unwrap())
}

/// The next `alert` event on `events` within two seconds.
async fn next_alert(events: &mut EventStream) -> serde_json::Value {
    loop {
        let got = next_from(events, std::time::Duration::from_secs(2)).await;
        let Ok(Some(text)) = got else { panic!("no alert event: {got:?}") };
        if let Some(alert) = alert_event(&text) {
            return alert;
        }
    }
}

/// A live alert reaches the page with what its row needs: the link to its
/// market when the bot tracks it, and its outcome and price in cents.
#[tokio::test]
async fn a_live_alert_carries_its_market_link_outcome_and_price() {
    let (app, state, cookie) = feed_app(vec![leg_on("0xabc", "test-market")], &[], &[]).await;
    let mut events = open_events(&app, &cookie).await;
    let priced = serde_json::json!({"outcome": "Yes", "price": "0.41"});
    let line = log_line(1, "order_placed", Some("0xabc"), "Order placed · A", priced);
    state.alert_tx.send(serde_json::from_str(&line).unwrap()).unwrap();
    let live = next_alert(&mut events).await;
    assert_eq!(live["href"], "/markets/view?slug=test-market", "{live}");
    assert_eq!((live["outcome"].as_str(), live["price"].as_str()), (Some("Yes"), Some("41")), "{live}");
    let gone = Alert::new(AlertLevel::Info, AlertKind::OrderPlaced, Some("0xdef"), "Order placed · Gone");
    state.alert_tx.send(gone).unwrap();
    let gone = next_alert(&mut events).await;
    assert!(gone.get("href").is_none() && gone.get("outcome").is_none() && gone.get("price").is_none(), "{gone}");
}

/// The Load older link in a page or fragment, if it has one.
fn older_link(html: &str) -> Option<String> {
    let at = html.find("/activity/older?before=")?;
    Some(html[at..].split('"').next()?.replace("&amp;", "&"))
}

/// The titles of `html`'s rows, newest first.
fn row_titles(html: &str) -> Vec<String> {
    feed_rows(html)
        .iter()
        .map(|r| {
            let title = r.split(r#"class="feed-title">"#).nth(1).unwrap();
            let title = title.strip_prefix("<a ").map_or(title, |t| t.split_once('>').unwrap().1);
            title.split('<').next().unwrap().to_string()
        })
        .collect()
}

/// The Activity page says how many it shows and loads older alerts 300 at a
/// time, newest first, from the log and then from the rotated log, and says
/// so when there is nothing older.
#[tokio::test]
async fn older_alerts_load_300_at_a_time_back_into_the_rotated_log() {
    let line = |secs: i64, name: String| log_line(secs, "order_placed", None, &name, serde_json::json!({}));
    let rotated: Vec<String> = (0..200).map(|i| line(i, format!("event r{i}"))).collect();
    let current: Vec<String> = (0..450).map(|i| line(1000 + i, format!("event c{i}"))).collect();
    let (app, _, cookie) = feed_app(vec![], &current, &rotated).await;
    let names =
        |prefix: &'static str, range: std::ops::Range<i64>| range.rev().map(move |i| format!("event {prefix}{i}"));

    let (_, page, _) = get_authed(&app, &cookie, "/activity").await;
    assert_eq!(row_titles(&page), names("c", 150..450).collect::<Vec<_>>());
    assert!(page.contains("Showing the newest 300"), "{page}");
    let next = older_link(&page).expect("a Load older link");

    let (status, second, _) = get_authed(&app, &cookie, &next).await;
    assert_eq!(status, StatusCode::OK, "{second}");
    assert_eq!(row_titles(&second), names("c", 0..150).chain(names("r", 50..200)).collect::<Vec<_>>());
    let last = older_link(&second).expect("more to load");

    let (_, third, _) = get_authed(&app, &cookie, &last).await;
    assert_eq!(row_titles(&third), names("r", 0..50).collect::<Vec<_>>());
    assert!(older_link(&third).is_none(), "{third}");
    assert!(third.contains("Nothing older"), "{third}");
}

/// Every page of the Activity log, from the first to the end, each as its
/// row titles, newest first.
async fn every_page(app: &Router, cookie: &str) -> Vec<Vec<String>> {
    let (_, first, _) = get_authed(app, cookie, "/activity").await;
    let mut next = older_link(&first);
    let mut pages = vec![row_titles(&first)];
    while let Some(link) = next {
        let (status, page, _) = get_authed(app, cookie, &link).await;
        assert_eq!(status, StatusCode::OK, "{page}");
        next = older_link(&page);
        pages.push(row_titles(&page));
        assert!(pages.len() < 50, "Load older never ends");
    }
    pages
}

/// An alert line named "event {i}" at `secs`.
fn named_line(i: i64, secs: i64) -> String {
    log_line(secs, "order_placed", None, &format!("event {i}"), serde_json::json!({}))
}

/// Two alerts stamped the same time across the first page's edge (the 300th
/// and 301st newest) both show on the first page, and neither comes back.
#[tokio::test]
async fn alerts_stamped_alike_across_a_pages_edge_both_show_once() {
    // Line i at 10·i seconds; line 99 (the 301st newest) shares line 100's time.
    let lines: Vec<String> = (0..400).map(|i| named_line(i, if i == 99 { 1000 } else { 10 * i })).collect();
    let (app, _, cookie) = feed_app(vec![], &lines, &[]).await;
    let pages = every_page(&app, &cookie).await;
    assert!(pages[0].contains(&"event 100".to_string()) && pages[0].contains(&"event 99".to_string()), "{pages:?}");
    assert!(pages[1..].iter().flatten().all(|t| t != "event 100" && t != "event 99"), "{pages:?}");
}

/// An alert written to the log after one stamped later (two legs at once)
/// at the first page's edge shows once, on the first page, in time order.
#[tokio::test]
async fn an_alert_written_out_of_order_at_a_pages_edge_shows_once() {
    // Line 99 (the 301st newest) is stamped after line 100 (the 300th).
    let lines: Vec<String> = (0..400).map(|i| named_line(i, if i == 99 { 1005 } else { 10 * i })).collect();
    let (app, _, cookie) = feed_app(vec![], &lines, &[]).await;
    let pages = every_page(&app, &cookie).await;
    let at = |t: &str| pages[0].iter().position(|x| x == t);
    assert_eq!((at("event 101"), at("event 99"), at("event 100")), (Some(298), Some(299), Some(300)), "{pages:?}");
    assert_eq!(pages.iter().flatten().filter(|t| *t == "event 99").count(), 1, "{pages:?}");
}

/// Load older from the first page to the end of the rotated log, over ties
/// and alerts written out of order at several places (page edges among
/// them), shows every alert exactly once.
#[tokio::test]
async fn load_older_to_the_end_shows_every_alert_exactly_once() {
    let secs = |i: i64| -> i64 {
        let base = 10 * i;
        match i {
            // Ties with the next line, at the first and third pages' edges and elsewhere.
            699 | 99 => base + 10,
            _ if i % 41 == 0 => base + 10,
            // Written after a later-stamped line, at the second page's edge and elsewhere.
            399 => base + 15,
            _ if i % 53 == 0 => base + 12,
            _ => base,
        }
    };
    let rotated: Vec<String> = (0..300).map(|i| named_line(i, secs(i))).collect();
    let current: Vec<String> = (300..1000).map(|i| named_line(i, secs(i))).collect();
    let (app, _, cookie) = feed_app(vec![], &current, &rotated).await;
    let mut shown: Vec<String> = every_page(&app, &cookie).await.into_iter().flatten().collect();
    shown.sort();
    let mut all: Vec<String> = (0..1000).map(|i| format!("event {i}")).collect();
    all.sort();
    assert_eq!(shown, all);
}

/// The line under the Activity feed: on an empty page it is there, hidden,
/// for the first live row; its note is no live region (its count changes
/// with every alert) but describes Load older, which gives up after 15 s.
#[tokio::test]
async fn the_activity_footer_waits_hidden_on_an_empty_page_and_describes_load_older() {
    let footer = |html: &str| -> String {
        let at = html.find(r#"<div id="activity-more""#).expect("the footer line");
        html[at..].split("</div>").next().unwrap().to_string()
    };
    let (app, _, cookie) = feed_app(vec![], &[], &[]).await;
    let (_, empty, _) = get_authed(&app, &cookie, "/activity").await;
    let line = footer(&empty);
    assert!(line.contains(" hidden>") && !line.contains("role="), "{line}");

    let lines: Vec<String> = (0..301).map(|i| named_line(i, 10 * i)).collect();
    let (app, _, cookie) = feed_app(vec![], &lines, &[]).await;
    let (_, page, _) = get_authed(&app, &cookie, "/activity").await;
    let line = footer(&page);
    assert!(!line.contains(" hidden") && !line.contains("role="), "{line}");
    assert!(
        line.contains(r#"id="activity-more-note""#) && line.contains(r#"aria-describedby="activity-more-note""#),
        "{line}"
    );
    assert!(line.contains(r#"hx-request='{"timeout":15000}'"#), "{line}");
    let (_, older, _) = get_authed(&app, &cookie, &older_link(&page).unwrap()).await;
    assert!(!footer(&older).contains(" hidden"), "{older}");
}

/// A cursor at the very start of the log loads nothing and says so; one that
/// isn't a time is refused.
#[tokio::test]
async fn older_alerts_end_cleanly_and_refuse_a_bad_cursor() {
    let lines = [log_line(5, "engine", None, "Bot started", serde_json::json!({}))];
    let (app, _, cookie) = feed_app(vec![], &lines, &[]).await;
    let (_, page, _) = get_authed(&app, &cookie, "/activity").await;
    assert!(older_link(&page).is_none() && page.contains("Nothing older"), "{page}");
    let before = enc(&(chrono::Utc::now() - chrono::Duration::days(3)).to_rfc3339());
    let (status, none, _) = get_authed(&app, &cookie, &format!("/activity/older?before={before}")).await;
    assert_eq!(status, StatusCode::OK);
    assert!(feed_rows(&none).is_empty() && older_link(&none).is_none() && none.contains("Nothing older"), "{none}");
    for bad in ["/activity/older?before=yesterday", "/activity/older?before=", "/activity/older"] {
        let (status, _, _) = get_authed(&app, &cookie, bad).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}");
    }
}

#[tokio::test]
async fn the_rewards_page_puts_the_calendar_beside_the_chart_and_the_table_under_them() {
    let (app, pw) = test_app_with_market();
    let cookie = login(&app, &pw).await;
    let (status, page, _) = get_authed(&app, &cookie, "/rewards").await;
    assert_eq!(status, StatusCode::OK);
    let at = |needle: &str| page.find(needle).unwrap_or_else(|| panic!("no {needle}"));
    let (kpis, row, calendar, chart, table) = (
        at("id=\"rewards-kpis\""),
        at("<div class=\"rw-row\">"),
        at("id=\"rewards-calendar\""),
        at("class=\"rw-history\""),
        at("id=\"rewards-today\""),
    );
    assert!(kpis < row && row < calendar && calendar < chart && chart < table, "{page}");
    // The row holds the calendar and the chart, and ends before the table.
    let inside = &page[row..table];
    assert_eq!(inside.matches("<section class=\"panel").count(), 3, "two panels, then the table's: {inside}");
    // The row closes right after the chart's panel, before the table's, by
    // structure (no line endings: Windows checks templates out with CRLF).
    let table_panel = row + inside.rfind("<section class=\"panel").unwrap();
    let the_row = &page[row..table_panel];
    assert_eq!(the_row.matches("<div").count(), the_row.matches("</div>").count(), "the row is closed: {the_row}");
    let after_chart = &the_row[the_row.rfind("</section>").unwrap() + "</section>".len()..];
    assert_eq!(after_chart.trim(), "</div>", "only the row's end between the chart and the table: {the_row}");
    // The calendar asks once the chart has (the payouts are cached by then).
    let tag = tag_with_id(&page, "rewards-calendar");
    assert!(tag.contains("hx-get=\"/rewards/calendar\"") && tag.contains("from:.rw-history once"), "{tag}");
}

/// The calendar's box takes one load at a time, the last one asked for: ‹, ›
/// and "Latest" inherit that from it. Otherwise a payout that lands while ‹
/// is loading puts the reader back on the latest month.
#[tokio::test]
async fn the_last_month_asked_for_replaces_a_calendar_load_on_its_way() {
    let (app, pw) = test_app_with_market();
    let cookie = login(&app, &pw).await;
    let (_, page, _) = get_authed(&app, &cookie, "/rewards").await;
    let tag = tag_with_id(&page, "rewards-calendar");
    assert!(tag.contains("hx-sync=\"this:replace\""), "{tag}");

    let calendar = market_template("_rewards_calendar.html");
    let steps: Vec<&str> = calendar.split("<button").filter(|b| b.contains("data-cal-step=")).collect();
    assert_eq!(steps.len(), 3, "Latest, ‹ and ›");
    for step in steps {
        let tag = step.split_once("</button>").unwrap().0;
        assert!(tag.contains("hx-target=\"#rewards-calendar\"") && !tag.contains("hx-sync"), "{tag}");
    }
}

#[tokio::test]
async fn the_payout_calendar_needs_a_login_a_month_and_a_wallet() {
    let (app, pw) = test_app_with_market();
    let res =
        app.clone().oneshot(Request::builder().uri("/rewards/calendar").body(Body::empty()).unwrap()).await.unwrap();
    assert!(res.status().is_redirection(), "got {}", res.status());
    let cookie = login(&app, &pw).await;
    for bad in ["", "2026-13", "2026-00", "2026-1", "2026-11-01", "yesterday", "%3Cscript%3E"] {
        let (status, body, _) = get_authed(&app, &cookie, &format!("/rewards/calendar?month={bad}")).await;
        assert_eq!((status, body.as_str()), (StatusCode::BAD_REQUEST, "Not a month."), "{bad}");
    }
    for ok in ["/rewards/calendar", "/rewards/calendar?month=2026-12", "/rewards/calendar?month=1999-01"] {
        let (status, body, _) = get_authed(&app, &cookie, ok).await;
        assert_eq!(status, StatusCode::OK, "{ok}");
        assert!(body.contains("Payout calendar") && body.contains("Configure your wallet"), "{ok}: {body}");
    }
}

#[tokio::test]
async fn the_payout_calendar_takes_a_month_or_the_last_30_days_and_nothing_else() {
    let (app, pw) = test_app_with_market();
    let cookie = login(&app, &pw).await;
    let (status, body, _) = get_authed(&app, &cookie, "/rewards/calendar?last=30").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("Payout calendar") && body.contains("Configure your wallet"), "{body}");
    for bad in [
        "last=",
        "last=7",
        "last=31",
        "last=030",
        "last=%2B30",
        "last=30d",
        "last=-30",
        "last=30&last=30",
        "month=2026-12&last=30",
        "last=30&month=2026-12",
        "month=2026-12&last=7",
        "month=yesterday&last=30",
        "month=&last=30",
    ] {
        let (status, body, _) = get_authed(&app, &cookie, &format!("/rewards/calendar?{bad}")).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}: {body}");
    }
}

// ── Find Markets: the All markets | Watchlist switch and the stars ────────────

/// An initialized dashboard and its state, whose watchlist is saved in `dir`.
fn watchlist_app() -> (Router, String, WebState, std::path::PathBuf) {
    let dir = unique_dir();
    let store = CredentialStore::open(&dir).unwrap();
    let pw = "test-password-123".to_string();
    store.set_password(&pw).unwrap();
    let state = WebState::new(Arc::new(store), empty_engine());
    (router(state.clone()), pw, state, dir)
}

/// Market `n`'s condition id.
fn watch_id(n: usize) -> polyfarmer::web::watchlist::ConditionId {
    polyfarmer::web::watchlist::ConditionId::parse(&format!("0x{n:064x}")).unwrap()
}

/// Put market `n` on the watchlist, as a star did before.
async fn star_market(state: &WebState, n: usize) {
    use polyfarmer::web::watchlist::{AddOutcome, WatchedMarket};
    let market = WatchedMarket::new(
        watch_id(n),
        &format!("starred-{n}"),
        &format!("Starred {n}?"),
        None,
        &["Yes".to_string(), "No".to_string()],
        chrono::Utc::now(),
    )
    .unwrap();
    assert_eq!(state.watchlist.add(market).await.unwrap(), AddOutcome::Added);
}

/// POST a star's form as htmx does: the status and the event the answer triggers, as JSON text.
async fn post_star(app: &Router, cookie: &str, path: &str, body: String) -> (StatusCode, Option<String>) {
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(path)
                .header(header::COOKIE, cookie)
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .header("HX-Request", "true")
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap();
    (res.status(), res.headers().get("HX-Trigger").map(|v| v.to_str().unwrap().to_string()))
}

/// Find Markets opens on All markets, with the switch at the left of the search row and the watchlist's size in
/// the Watchlist tab's label. The page defines the star's icon and a place to announce a change.
#[tokio::test]
async fn find_markets_has_the_all_markets_and_watchlist_switch_with_the_saved_count() {
    let (app, pw, state, _) = watchlist_app();
    let cookie = login(&app, &pw).await;
    let (status, page, _) = get_authed(&app, &cookie, "/markets/browse").await;
    assert_eq!(status, StatusCode::OK);

    let all = tag_with(&page, r#"data-tab="all""#);
    assert!(all.starts_with("<button ") && all.contains(r#"type="button""#), "{all}");
    assert!(all.contains(r#"data-action="browse-tab""#) && all.contains(r#"class="selected""#), "{all}");
    assert!(all.contains(r#"aria-pressed="true""#), "{all}");
    let watchlist = tag_with(&page, r#"data-tab="watchlist""#);
    assert!(watchlist.contains(r#"data-action="browse-tab""#) && !watchlist.contains("selected"), "{watchlist}");
    assert!(watchlist.contains(r#"aria-pressed="false""#) && !watchlist.contains("title="), "{watchlist}");
    assert!(page.contains(r#">All markets</button>"#), "{page}");
    assert!(page.contains(r#">Watchlist <span class="num" id="watch-count">0</span></button>"#), "{page}");

    // The app's segmented control, inside the search form and before the search box.
    let switch = tag_with(&page, r#"aria-label="Which markets""#);
    assert!(switch.contains(r#"class="seg browse-tabs""#) && switch.contains(r#"role="group""#), "{switch}");
    let at = |text: &str| page.find(text).unwrap_or_else(|| panic!("no {text}"));
    assert!(at(r#"id="browse-form""#) < at(r#"aria-label="Which markets""#), "{page}");
    assert!(at(r#"aria-label="Which markets""#) < at(r#"id="browse-q""#), "{page}");

    // All markets: the tab isn't sent, the filters are there, the rows come from the listing.
    let tab = tag_with_id(&page, "browse-tab");
    assert!(tab.contains(r#"type="hidden""#) && tab.contains(r#"name="tab""#), "{tab}");
    assert!(tab.contains(r#"value="watchlist""#) && tab.contains(" disabled"), "{tab}");
    assert!(tab.contains(r#"autocomplete="off""#), "a reload must not restore another tab: {tab}");
    assert!(page.contains(r#"<details class="browse-filters" id="browse-filters">"#), "{page}");
    let results = tag_with_id(&page, "browse-results");
    assert!(results.contains(r#"hx-get="/markets/browse/results?q=&sort=rate_per_day&dir=DESC""#), "{results}");
    assert!(tag_with_id(&page, "browse-form").contains("pf:browse-tab"), "the switch reloads the rows");

    assert!(page.contains(r#"<symbol id="i-star""#), "{page}");
    let live = tag_with_id(&page, "watch-live");
    assert!(live.contains(r#"class="sr-only""#) && live.contains(r#"role="status""#), "{live}");

    for n in [1, 2, 3] {
        star_market(&state, n).await;
    }
    let (_, page, _) = get_authed(&app, &cookie, "/markets/browse").await;
    assert!(page.contains(r#"<span class="num" id="watch-count">3</span>"#), "{page}");
}

/// The star's icon is defined once on every signed-in page, with the app's other icons, so a star can sit on any of
/// them (Find Markets' rows, a market's own page). Only a page with a star has the place its changes are announced:
/// Find Markets has one, and a page without a star has none.
#[tokio::test]
async fn every_page_defines_the_star_icon_once_and_find_markets_the_place_to_announce_a_change() {
    let (app, pw, _, _) = watchlist_app();
    let cookie = login(&app, &pw).await;
    let no_such_market = format!("/markets/view?slug={}", "x".repeat(300));
    for path in ["/markets/browse", "/markets/browse?tab=watchlist", "/markets", "/positions", &no_such_market] {
        let (status, page, _) = get_authed(&app, &cookie, path).await;
        assert_eq!(status, StatusCode::OK, "{path}");
        assert_eq!(page.matches(r#"<symbol id="i-star""#).count(), 1, "{path}: {page}");
        let announces = usize::from(path.starts_with("/markets/browse"));
        assert_eq!(page.matches(r#"id="watch-live""#).count(), announces, "{path}: {page}");
    }
}

/// `?tab=watchlist` opens the Watchlist tab, so a reload or a shared link keeps it: its rows come from the
/// watchlist with the link's search and sort, and the filters are out of the way (one must never hide a watched
/// market). Any other `tab` is All markets.
#[tokio::test]
async fn the_watchlist_tab_is_kept_in_the_page_link() {
    let (app, pw, state, _) = watchlist_app();
    star_market(&state, 1).await;
    let cookie = login(&app, &pw).await;
    let url = "/markets/browse?tab=watchlist&q=fed%20cut&sort=volume_24hr&dir=ASC&yes_min=30&tag=crypto";
    let (status, page, _) = get_authed(&app, &cookie, url).await;
    assert_eq!(status, StatusCode::OK);

    let watchlist = tag_with(&page, r#"data-tab="watchlist""#);
    assert!(watchlist.contains(r#"class="selected""#) && watchlist.contains(r#"aria-pressed="true""#), "{watchlist}");
    let all = tag_with(&page, r#"data-tab="all""#);
    assert!(!all.contains("selected") && all.contains(r#"aria-pressed="false""#), "{all}");
    assert!(page.contains(r#"<span class="num" id="watch-count">1</span>"#), "{page}");

    let tab = tag_with_id(&page, "browse-tab");
    assert!(tab.contains(r#"value="watchlist""#) && !tab.contains("disabled"), "the tab stays in the link: {tab}");
    assert!(page.contains(r#"<details class="browse-filters" id="browse-filters" hidden>"#), "{page}");
    let results = tag_with_id(&page, "browse-results");
    assert!(
        results.contains(r#"hx-get="/markets/browse/watchlist?q=fed%20cut&sort=volume_24hr&dir=ASC""#),
        "search and sort only: {results}"
    );
    assert!(!results.contains("/markets/browse/results"), "{results}");
    // Search and sort stay.
    assert!(tag_with_id(&page, "browse-q").contains(r#"value="fed cut""#));
    assert!(tag_with(&page, r#"value="volume_24hr""#).contains("selected"));
    assert!(tag_with(&page, r#"value="ASC""#).contains("selected"));

    // A sort that isn't one falls back to the default there too.
    let (_, page, _) = get_authed(&app, &cookie, "/markets/browse?tab=watchlist&sort=bogus&dir=sideways").await;
    let results = tag_with_id(&page, "browse-results");
    assert!(results.contains(r#"hx-get="/markets/browse/watchlist?q=&sort=rate_per_day&dir=DESC""#), "{results}");

    for other in ["tab=bogus", "tab=", "tab=Watchlist", "tab=%3Cscript%3E"] {
        let (_, page, _) = get_authed(&app, &cookie, &format!("/markets/browse?{other}")).await;
        assert!(tag_with(&page, r#"data-tab="all""#).contains(r#"class="selected""#), "{other}");
        assert!(tag_with_id(&page, "browse-tab").contains(" disabled"), "{other}");
        assert!(tag_with_id(&page, "browse-results").contains("/markets/browse/results?"), "{other}");
        assert!(!page.contains("<script>alert") && !page.contains(r#"id="browse-filters" hidden"#), "{other}");
    }
}

/// The stars answer a signed-in owner's own form only. Taking a market off needs no lookup, so it runs here end
/// to end: the star is told, the file on disk no longer has the market, and asking again changes nothing.
#[tokio::test]
async fn the_star_routes_need_a_login_and_the_sessions_token_and_save_to_the_bot() {
    let (app, pw, state, dir) = watchlist_app();
    for n in [1, 2] {
        star_market(&state, n).await;
    }
    let file = dir.join("watchlist.json");
    let saved = std::fs::read_to_string(&file).unwrap();
    assert!(saved.contains("Starred 1?") && saved.contains("Starred 2?"), "{saved}");
    let form = |csrf: &str, n: usize| format!("csrf={csrf}&condition_id={}&slug=starred-{n}", watch_id(n));

    // Not signed in: sent to the login page, as htmx is told.
    for path in ["/markets/watch", "/markets/unwatch"] {
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(path)
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .header("HX-Request", "true")
                    .body(Body::from(form("x", 1)))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::NO_CONTENT, "{path}");
        assert_eq!(res.headers().get("HX-Redirect").unwrap(), "/login", "{path}");
    }

    let cookie = login(&app, &pw).await;
    let (_, page, _) = get_authed(&app, &cookie, "/markets/browse").await;
    let csrf = extract_csrf(&page);

    // Signed in without the page's token: refused, with a toast that says to reload.
    for path in ["/markets/watch", "/markets/unwatch"] {
        let (status, event) = post_star(&app, &cookie, path, form("wrong", 1)).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{path}");
        assert_eq!(event.as_deref(), Some(r#"{"pf-error":"Invalid session. Reload the page."}"#), "{path}");
    }
    assert_eq!(std::fs::read_to_string(&file).unwrap(), saved, "nothing was changed");

    // Unstar: the star hears the market is off the list and how many are left.
    let event = |watched: bool, n: usize, count: usize| {
        let standing = serde_json::json!({ "condition_id": watch_id(n).as_str(), "watched": watched, "count": count });
        serde_json::json!({ "pf-watch": standing })
    };
    let read = |answer: (StatusCode, Option<String>)| {
        assert_eq!(answer.0, StatusCode::OK);
        serde_json::from_str::<serde_json::Value>(&answer.1.expect("an HX-Trigger")).unwrap()
    };
    assert_eq!(read(post_star(&app, &cookie, "/markets/unwatch", form(&csrf, 1)).await), event(false, 1, 1));
    let after = std::fs::read_to_string(&file).unwrap();
    assert!(!after.contains("Starred 1?") && after.contains("Starred 2?"), "{after}");
    // A second click, or another tab that still shows it starred: the same answer, nothing written.
    assert_eq!(read(post_star(&app, &cookie, "/markets/unwatch", form(&csrf, 1)).await), event(false, 1, 1));
    assert_eq!(std::fs::read_to_string(&file).unwrap(), after);
    // Starring one already on the list: the same again, with no lookup.
    assert_eq!(read(post_star(&app, &cookie, "/markets/watch", form(&csrf, 2)).await), event(true, 2, 1));
    assert_eq!(std::fs::read_to_string(&file).unwrap(), after);

    // The page shows the new count on its next load.
    let (_, page, _) = get_authed(&app, &cookie, "/markets/browse?tab=watchlist").await;
    assert!(page.contains(r#"<span class="num" id="watch-count">1</span>"#), "{page}");
}

/// A watchlist file that didn't load is said, not shown as an empty list: the tab has no count and names the
/// reason, and a star's click is answered with it. Find Markets itself still opens.
#[tokio::test]
async fn find_markets_says_when_the_watchlist_cannot_be_used() {
    use polyfarmer::web::watchlist::Watchlist;
    let store = CredentialStore::open(unique_dir()).unwrap();
    let pw = "test-password-123".to_string();
    store.set_password(&pw).unwrap();
    let unavailable = Watchlist::unavailable("watchlist.json is not a watchlist".to_string());
    let app = router(WebState::new(Arc::new(store), empty_engine()).with_watchlist(unavailable));
    let cookie = login(&app, &pw).await;

    for url in ["/markets/browse", "/markets/browse?tab=watchlist"] {
        let (status, page, _) = get_authed(&app, &cookie, url).await;
        assert_eq!(status, StatusCode::OK, "{url}");
        assert!(page.contains("<h1>Find markets</h1>"), "{url}");
        assert!(page.contains(r#"<span class="num" id="watch-count"></span>"#), "no count, not 0: {page}");
        let tab = tag_with(&page, r#"data-tab="watchlist""#);
        assert!(tab.contains(r#"title="The watchlist can't be used: watchlist.json is not a watchlist""#), "{tab}");
    }

    let (_, page, _) = get_authed(&app, &cookie, "/markets/browse").await;
    let csrf = extract_csrf(&page);
    let said = "The watchlist can't be used until Polyfarmer is restarted, so nothing was changed: watchlist.json \
                is not a watchlist";
    for path in ["/markets/watch", "/markets/unwatch"] {
        let body = format!("csrf={csrf}&condition_id={}&slug=starred-1", watch_id(1));
        let (status, event) = post_star(&app, &cookie, path, body).await;
        assert_eq!(status, StatusCode::OK, "{path}");
        let event: serde_json::Value = serde_json::from_str(&event.expect("an HX-Trigger")).unwrap();
        assert_eq!(event, serde_json::json!({ "pf-error": said }), "{path}");
    }
}

/// On the Watchlist tab every filter field, and Apply with them, is switched off in one place: a value typed in
/// Filters and not applied can neither stop the tab's requests nor be sent with them. On All markets the fields
/// are as they always were.
#[tokio::test]
async fn the_filter_fields_are_switched_off_on_the_watchlist_tab_only() {
    let (app, pw, _, _) = watchlist_app();
    let cookie = login(&app, &pw).await;

    for (url, off) in [("/markets/browse?tab=watchlist&yes_min=30", true), ("/markets/browse?yes_min=30", false)] {
        let (status, page, _) = get_authed(&app, &cookie, url).await;
        assert_eq!(status, StatusCode::OK, "{url}");
        let fields = tag_with_id(&page, "browse-filter-fields");
        assert!(fields.starts_with("fieldset "), "{url}: {fields}");
        assert_eq!(fields.contains(" disabled"), off, "{url}: {fields}");

        let (_, filters) = page.split_once(r#"id="browse-filters""#).unwrap();
        let (filters, _) = filters.split_once("</details>").unwrap();
        let open = filters.find(r#"id="browse-filter-fields""#).unwrap();
        let close = filters.rfind("</fieldset>").unwrap();
        assert!(filters.find("<summary").unwrap() < open, "the Filters button itself stays usable: {filters}");
        let fields = [
            r#"name="tag""#,
            r#"name="yes_min""#,
            r#"name="yes_max""#,
            r#"name="liq_min""#,
            r#"name="liq_max""#,
            r#"name="reward_min""#,
            r#"name="vol_min""#,
            r#"name="size_max""#,
            r#"name="left""#,
            r#"name="hide_farmed""#,
            r#"name="show_zero""#,
            r#"type="submit""#,
        ];
        for field in fields {
            let first = filters.find(field).unwrap_or_else(|| panic!("{url}: no {field}"));
            let last = filters.rfind(field).unwrap();
            assert!(open < first && last < close, "{url}: {field} is outside the switch");
        }
        // Nothing with a name is in the form's filters but outside the switch.
        assert!(!filters[..open].contains("name=") && !filters[close..].contains("name="), "{url}: {filters}");
    }
}

// ── Farms on a phone (assets/phone.css) ─────────────────────────────────

/// The opening tag that carries `id`, whole, and where it starts in `html`.
fn tag_at_id<'a>(html: &'a str, id: &str) -> (usize, &'a str) {
    let at = html.find(&format!(r#"id="{id}""#)).unwrap_or_else(|| panic!("no #{id}"));
    let start = html[..at].rfind('<').unwrap();
    let end = at + html[at..].find('>').unwrap();
    (start, &html[start..=end])
}

/// What leg `id`'s chevron opens on a phone: its figures and notes.
fn farms_leg_facts<'a>(table: &'a str, id: &str) -> &'a str {
    let (start, _) = tag_at_id(table, &format!("leg-{id}-facts"));
    let end = table[start..].find("</td>").unwrap();
    &table[start..start + end]
}

/// The markup the Farms phone layout hangs on: a label on every leg cell, the
/// market's name on its cell, one menu button per market and one chevron per leg that
/// names what it opens (app.js keeps open legs by that id across refreshes).
/// All of it is phone-only, placed before the controls it reveals so the Tab
/// order follows the screen, and the desktop controls stay as they were.
#[tokio::test]
async fn farms_table_has_the_markup_its_phone_layout_needs() {
    let (app, pw, ..) = app_with_legs(bulk_market(0, true));
    let cookie = login(&app, &pw).await;
    let (status, table, _) = get_authed(&app, &cookie, "/markets/table").await;
    assert_eq!(status, StatusCode::OK);

    for label in ["Side", "Status", "Bid", "Δ mid", "Score", "Distance", "Size", "Min depth", "Expires"] {
        assert_eq!(table.matches(&format!(r#"<td data-label="{label}""#)).count(), 2, "{label}: once per leg");
    }

    assert!(table.contains(r#"<td class="mkt" rowspan="2" data-name="Market 0">"#), "the sheet's title");

    let (menu_at, menu) = tag_at_id(&table, "mkt-0xb000-more");
    assert!(menu.starts_with(r#"<button type="button" class="mkt-more phone-only""#), "{menu}");
    assert!(menu.contains(r#"aria-expanded="false""#), "{menu}");
    assert!(menu.contains(r#"aria-label="Actions for Market 0""#), "{menu}");
    for revealed in ["mkt-0xb000-ext", "mkt-0xb000-copy", "mkt-0xb000-alerts", "mkt-0xb000-group"] {
        assert!(menu_at < tag_at_id(&table, revealed).0, "the menu button comes before #{revealed}");
    }
    assert!(tag_at_id(&table, "mkt-0xb000-name").0 < menu_at, "and after the market's name");
    let (_, facts) =
        table.split_once(r#"<div class="mkt-facts phone-only">"#).expect("the market's line without its link");
    let (facts, _) = facts.split_once("</div>").unwrap();
    assert!(facts.trim().ends_with("2 legs") && !facts.contains('<'), "{facts}");

    for leg in ["m0-yes", "m0-no"] {
        let (more_at, more) = tag_at_id(&table, &format!("leg-{leg}-more"));
        assert!(more.starts_with(r#"<button type="button" class="leg-more""#), "{more}");
        assert!(more.contains(r#"aria-expanded="false""#), "{more}");
        assert!(more.contains(&format!(r#"aria-controls="leg-{leg}-facts""#)), "{more}");
        let side = if leg == "m0-yes" { "Yes" } else { "No" };
        assert!(more.contains(&format!(r#"aria-label="More about the {side} leg""#)), "{more}");
        assert!(
            table[..more_at].ends_with(r#"<td class="leg-toggle phone-only">"#),
            "the chevron's cell is phone-only"
        );
        let (facts_at, facts) = tag_at_id(&table, &format!("leg-{leg}-facts"));
        assert_eq!(facts, format!(r#"<td class="leg-facts phone-only" id="leg-{leg}-facts">"#));
        assert!(more_at < facts_at, "the chevron, then what it opens");
        for action in ["toggle", "edit", "remove"] {
            let id = format!("leg-{leg}-{action}");
            assert_eq!(table.matches(&format!(r#"id="{id}""#)).count(), 1, "exactly one #{id}");
            assert!(facts_at < tag_at_id(&table, &id).0, "then #{id}");
        }
    }
}

/// A phone has no hover, so an open leg spells out what the desktop table
/// keeps in tags and hover text: the midpoint, the shares, the depth ahead,
/// the fallback and auto-pause settings, what the status means and what
/// Renew will do.
#[tokio::test]
async fn farms_phone_leg_details_say_what_desktop_shows_on_hover() {
    let mut legs = with_expired(bulk_market(0, true), &["m0-yes"]);
    legs[0].paused = true;
    legs[0].max_volatility = Some(rust_decimal_macros::dec!(0.05));
    let (app, pw, ..) = app_with_legs(legs);
    let cookie = login(&app, &pw).await;
    let (_, table, _) = get_authed(&app, &cookie, "/markets/table").await;

    let yes = farms_leg_facts(&table, "m0-yes");
    for (name, value) in [
        ("Midpoint", "—"),
        ("Below midpoint", "—"),
        ("Depth ahead, minimum", "$500.00"),
        ("Reward-zone fallback", "Off"),
        ("Auto-pause", "±5¢"),
    ] {
        let row = format!("<dt>{name}</dt><dd>{value}</dd>");
        assert!(yes.contains(&row), "{row} in {yes}");
    }
    assert!(yes.contains("<dt>Size in shares</dt><dd>") && yes.contains("<dt>Expires</dt><dd>"), "{yes}");
    assert!(yes.contains(r#"<p class="leg-note">Expired and paused: no order."#), "the status, explained: {yes}");
    assert!(yes.contains(r#"<p class="leg-note">Auto-pauses if the best bid moves 5¢ either way</p>"#), "{yes}");
    let renew = "Renew: expires 7 days from now (your default in Settings); it stays paused until you Resume";
    assert!(yes.contains(&format!(r#"<p class="leg-note">{renew}</p>"#)), "{yes}");
    assert!(!yes.contains("Pause cancels"), "a paused leg has no order to cancel: {yes}");

    let no = farms_leg_facts(&table, "m0-no");
    assert!(no.contains("<dt>Auto-pause</dt><dd>Off</dd>"), "{no}");
    assert!(no.contains(r#"<p class="leg-note">Pause cancels its order.</p>"#), "{no}");
    assert!(!no.contains("Renew") && !no.contains("Auto-pauses if"), "{no}");
}

// ── Find Markets on a phone (below 1024 px) ───────────────────────────────────

/// Below 1024 px the filters open as a bottom sheet, which needs a title and a way out of its own. Both are in
/// the panel before the fields and outside the switch that turns the fields off, the button never submits the
/// form, and desktop never draws either.
#[tokio::test]
async fn the_filters_panel_has_a_title_and_a_close_button_that_desktop_never_draws() {
    let (app, pw) = test_app();
    let cookie = login(&app, &pw).await;
    let (status, page, _) = get_authed(&app, &cookie, "/markets/browse").await;
    assert_eq!(status, StatusCode::OK);

    let (_, filters) = page.split_once(r#"id="browse-filters""#).unwrap();
    let (filters, _) = filters.split_once("</details>").unwrap();
    let panel = filters.find(r#"<div class="browse-filter-panel">"#).expect("the filter panel");
    let fields = filters.find("<fieldset").expect("the filter fields");
    let head = filters.find(r#"<div class="bf-head phone-only">"#).expect("the sheet's head, hidden on desktop");
    assert!(panel < head && head < fields, "in the panel, before the fields: {filters}");

    let head = &filters[head..fields];
    assert!(head.contains("<h2>Filters</h2>"), "{head}");
    let close = tag_with_id(head, "browse-filters-close");
    assert!(close.starts_with("button ") && close.contains(r#"type="button""#), "it must not send the form: {close}");
    assert!(close.contains(r#"aria-label="Close filters""#), "an icon button needs a name: {close}");
    assert!(head.contains(r##"<svg class="i" aria-hidden="true"><use href="#i-x"/></svg>"##), "{head}");
}

// ── Phone layer: the market page ──────────────────────────────────────────────

/// One of the market page's templates as written. The page and its trades need
/// a market from Polymarket, which no test in this file reaches, so the markup
/// the phone layer hangs on is checked where it is written.
fn market_template(name: &str) -> String {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("templates").join(name);
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

/// A leg's button in "You're farming this", from its opening tag to its end.
fn panel_button<'a>(panel: &'a str, id: &str) -> &'a str {
    let at = panel.find(&format!(r#"id="{id}""#)).unwrap_or_else(|| panic!("no {id} in {panel}"));
    let start = panel[..at].rfind("<button").unwrap_or_else(|| panic!("{id} is not a button"));
    &panel[start..at + panel[at..].find("</button>").unwrap_or_else(|| panic!("{id} is not closed"))]
}

/// On a phone each leg's Pause or Resume, Edit and Remove say what they do in
/// words next to their icon. The words are phone-only markup inside the same
/// buttons, so desktop keeps its icons, and each button keeps its request, its
/// title and Remove its question.
#[tokio::test]
async fn the_market_page_panel_words_each_leg_action_for_phones() {
    use polyfarmer::types::OrderStatus;
    let (app, pw, _engine, _markets_file) = app_with_leg(OrderStatus::Idle);
    let cookie = login(&app, &pw).await;
    let (_, page, rotated) = get_authed(&app, &cookie, "/markets").await;
    let cookie = rotated.unwrap_or(cookie);
    let csrf = extract_csrf(&page);

    let (_, panel, _) = get_authed(&app, &cookie, "/markets/view/position?cid=0xabc").await;
    for (id, title, word) in [
        ("pos-mar_leg-toggle", "Pause (cancels its order)", "Pause"),
        ("pos-mar_leg-edit", "Edit", "Edit"),
        ("pos-mar_leg-remove", "Remove", "Remove"),
    ] {
        let button = panel_button(&panel, id);
        assert!(button.contains(&format!(r#"title="{title}""#)), "{id} keeps its desktop name: {button}");
        assert!(button.ends_with(&format!(r#"</svg><span class="phone-only">{word}</span>"#)), "{id}: {button}");
        assert_eq!(button.matches("phone-only").count(), 1, "{id}: {button}");
    }
    let remove = panel_button(&panel, "pos-mar_leg-remove");
    assert!(remove.contains(r#"hx-post="/markets/mar_leg/remove""#) && remove.contains("hx-confirm="), "{remove}");
    assert!(remove.contains(r#"data-confirm-label="Remove""#), "{remove}");

    // Paused: the same button now says Resume.
    let (paused, _) = post_as(&app, &cookie, "/markets/mar_leg/pause", format!("csrf={csrf}&view=0xabc")).await;
    let toggle = panel_button(&paused, "pos-mar_leg-toggle");
    assert!(
        toggle.contains(r#"title="Resume""#) && toggle.contains(r#"hx-post="/markets/mar_leg/resume""#),
        "{toggle}"
    );
    assert!(toggle.ends_with(r#"</svg><span class="phone-only">Resume</span>"#), "{toggle}");
}

/// Under the order book the market page carries the phone's pick bar: the bid
/// in the form, its reward weight and a link to the order form's panel. It is
/// phone-only markup right after the book, it only reads and links (no control,
/// no request of its own), and the order form's panel has the id it links to.
#[test]
fn the_market_page_has_a_pick_bar_under_the_book_that_desktop_never_draws() {
    let page = market_template("market_view.html");
    let at = |text: &str| page.find(text).unwrap_or_else(|| panic!("no {text} in market_view.html"));

    let book = at(r#"<div id="book">{% include "_book_ladder.html" %}</div>"#);
    let bar = at(r#"<div class="book-pick phone-only" id="book-pick">"#);
    assert!(book < bar && page[book..bar].matches("<div").count() == 1, "right after the book");
    let bar = &page[bar..bar + page[bar..].find("</div>").expect("closed pick bar")];
    for id in ["book-pick-bid", "book-pick-weight"] {
        assert!(bar.contains(&format!(r#"id="{id}""#)), "{id}: {bar}");
    }
    assert!(bar.contains(r##"<a class="btn" href="#order-panel">"##), "a link to the form: {bar}");
    for never in ["hx-", "<button", "<input", "<form", "data-action"] {
        assert!(!bar.contains(never), "the pick bar never acts ({never}): {bar}");
    }

    let panel = at(r#"<section class="panel" id="order-panel">"#);
    let form = at(r#"<form id="order-form""#);
    assert!(panel < form && !page[panel..form].contains("</section>"), "the form's own panel");
    assert_eq!(page.matches(r#"id="order-panel""#).count(), 1);
    assert_eq!(page.matches(r#"type="submit""#).count(), 1, "Start farming is the page's only submit");
    assert!(form < at(r#"type="submit""#), "and it is in the form");
}

/// A market's trades are two-line rows on a phone and its top holders stay a
/// table: each table says which, and every trade cell names its figure, which
/// is what the phone layout places it by.
#[test]
fn a_market_s_trades_and_holders_say_how_a_phone_lays_them_out() {
    let trades = market_template("_market_trades.html");
    assert!(trades.contains(r#"<table class="tbl trades-tbl m-rows">"#), "{trades}");
    let row = trades.split_once(r#"<tr data-usd="#).expect("a trade row").1.split_once("</tr>").unwrap().0;
    let labels: Vec<&str> = row
        .split("<td")
        .skip(1)
        .map(|td| td.split_once(r#"data-label=""#).map_or("", |(_, l)| l.split('"').next().unwrap_or("")))
        .collect();
    assert_eq!(labels, ["Time", "Side", "Outcome", "Shares", "Price", "Value", "Trader"], "{row}");

    let holders = market_template("_market_holders.html");
    assert!(holders.contains(r#"<table class="tbl holders-tbl m-table">"#), "{holders}");
}

// ── Phone layer: Positions ────────────────────────────────────────────────────

const POSITIONS_WALLET: &str = "0x00000000000000000000000000000000000000de";

/// The open positions table for `rows`, as the Data API would send them.
async fn positions_table(rows: Vec<serde_json::Value>) -> String {
    let (app, pw, _, _, state) = app_state_with_leg(polyfarmer::types::OrderStatus::Idle);
    state.set_wallet_address(Some(POSITIONS_WALLET.into()));
    let rows = rows.into_iter().map(|row| serde_json::from_value(row).unwrap()).collect();
    state.caches.positions.put(POSITIONS_WALLET, rows);
    let cookie = login(&app, &pw).await;
    let (status, table, _) = get_authed(&app, &cookie, "/positions/table?tab=open").await;
    assert_eq!(status, StatusCode::OK);
    table
}

/// A position of 40 "Yes" shares bought at 25¢; `extra` sets or replaces fields.
fn held(token: &str, extra: serde_json::Value) -> serde_json::Value {
    let mut row = serde_json::json!({
        "token_id": token, "condition_id": format!("0x{token}"), "title": format!("Market {token}"),
        "slug": "test-market", "event_slug": format!("event-{token}"), "event_title": format!("Event {token}"),
        "outcome": "Yes", "status": "OPEN", "current_size": "40", "avg_price": "0.25", "total_cost_usdc": "10",
        "current_price": "0.3", "current_value": "12", "unrealized_pnl": "2", "percent_pnl": "20",
    });
    row.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
    row
}

/// The `data-label` of each cell of the first row whose tag contains `marker`, "" for a cell without one.
fn cell_labels<'a>(table: &'a str, marker: &str) -> Vec<&'a str> {
    let row = table.split("<tr").find(|row| row.split('>').next().is_some_and(|tag| tag.contains(marker)));
    let row = row.unwrap_or_else(|| panic!("no row with {marker}: {table}"));
    let cells = row.split("<td").skip(1);
    cells
        .map(|td| {
            td.split('>')
                .next()
                .unwrap()
                .split_once(r#"data-label=""#)
                .map_or("", |(_, l)| l.split('"').next().unwrap())
        })
        .collect()
}

/// On a phone the positions table is a card per position, whose figures are named by their cells. The average has no
/// name of its own (the fourth cell, placed by the stylesheet), whether or not the cost is known.
#[tokio::test]
async fn positions_are_cards_whose_cells_name_their_figures_for_phones() {
    let lost =
        serde_json::json!({ "redeemable": true, "status": "REDEEMABLE", "current_value": "0", "event_slug": "ev" });
    let table = positions_table(vec![
        held("1", serde_json::json!({})),
        held("2", serde_json::json!({ "avg_price": "0", "total_cost_usdc": "0" })),
        held("3", lost.clone()),
        held("4", lost),
    ])
    .await;
    assert!(table.contains(r#"<table class="tbl m-cards">"#), "{table}");
    let labels = ["", "Outcome", "Shares", "", "Now", "Value", "P&amp;L"];
    assert_eq!(cell_labels(&table, r#"data-pos="1""#), labels, "{table}");
    assert_eq!(cell_labels(&table, r#"data-pos="2""#), labels, "cost unknown: {table}");
    assert_eq!(cell_labels(&table, r#"data-pos-group="ev""#), ["", "", "Shares", "", "Now", "Value", ""], "{table}");
}

/// A disabled tick box says why in its title, which a phone can't show, and so does an unknown cost. There a resolved
/// position that can't be closed out says it in words, the open ones (one reason for all) in their heading, and the
/// box that ticks them all has a label with their number. All of it is phone-only.
#[tokio::test]
async fn positions_say_on_a_phone_what_can_be_closed_out_and_why_not() {
    let resolved = |module: u8| {
        serde_json::json!({
            "redeemable": true, "status": "REDEEMABLE", "current_value": "12", "outcome_index": 0,
            "metadata": { "module": "neg_risk", "module_id": module },
        })
    };
    let no_cost = serde_json::json!({ "avg_price": "0", "total_cost_usdc": "0" });
    let table =
        positions_table(vec![held("1", serde_json::json!({})), held("2", resolved(0)), held("3", no_cost)]).await;
    let why = r#"<div class="pos-note phone-only">Not supported yet: a legacy (pre-V2) position</div>"#;
    assert_eq!(table.matches(why).count(), 1, "{table}");
    let cost = r#"<div class="pos-note phone-only">Cost unknown: Polymarket has no entry price for these shares</div>"#;
    assert_eq!(table.matches(cost).count(), 1, "{table}");
    assert_eq!(table.matches("pos-note").count(), 2, "an open position doesn't repeat its heading: {table}");
    let heading =
        r#"Open <span class="num">2</span><span class="phone-only"> · can be closed out once resolved</span>"#;
    assert!(table.contains(heading), "{table}");
    let all = r#"<label class="phone-only" for="positions-bulk-all">Select all resolved (0)</label>"#;
    assert!(table.contains(all), "{table}");
}

/// The close-out sheet's list is a short ledger: it stays a table on a phone.
#[test]
fn the_close_out_list_stays_a_table_on_a_phone() {
    let dialog = market_template("_closeout_dialog.html");
    assert!(dialog.contains(r#"<table class="tbl modal-list m-table">"#), "{dialog}");
}

// ── Phone layer: the Rewards page ─────────────────────────────────────────────

/// Below 1024 px "Today, by market" is a card per market whose figures carry
/// their column's name (`data-label`), its placeholder is as many cards, and
/// the payouts table stays a table.
#[test]
fn the_rewards_tables_say_how_a_phone_lays_them_out() {
    let today = market_template("_rewards_table.html");
    assert!(today.contains(r#"<table class="tbl m-cards">"#), "{today}");
    let row = today.split_once("{% for row in rows %}").expect("a market's row").1.split_once("</tr>").unwrap().0;
    let labels: Vec<&str> = row
        .split("<td")
        .skip(1)
        .map(|td| td.split_once(r#"data-label=""#).map_or("", |(_, l)| l.split('"').next().unwrap_or("")))
        .collect();
    assert_eq!(labels, ["", "Status", "Your share now", "Earned today", "Daily rewards"], "{row}");
    for label in &labels[1..] {
        let column = [format!("<th>{label}</th>"), format!(r#"<th class="num">{label}</th>"#)];
        assert!(column.iter().any(|th| today.contains(th)), "{label} is the column's own name: {today}");
    }

    let page = market_template("rewards.html");
    assert!(page.contains(r#"<table class="tbl m-cards" aria-hidden="true">"#), "the placeholder: {page}");
    let history = market_template("_rewards_history.html");
    assert!(history.contains(r#"<table class="tbl m-table">"#), "{history}");
}

/// A calendar tile carries a rounded amount for a phone, which desktop never
/// draws, next to the exact one; a day without a payout says so instead.
#[test]
fn a_calendar_tile_has_a_rounded_amount_only_a_phone_draws() {
    let calendar = market_template("_rewards_calendar.html");
    let tile = calendar.split_once(r#"<button type="button" class="cal-t"#).expect("a tile").1;
    let tile = tile.split_once("</button>").unwrap().0;
    let rounded = r#"{% if t.has_amount() %}<span class="cal-r phone-only">{{ t.rounded }}</span>{% endif %}"#;
    assert_eq!(tile.matches(rounded).count(), 1, "{tile}");
    assert!(tile.contains(r#"<span class="x">{{ t.amount }}</span>"#), "beside the exact amount: {tile}");
    assert!(tile.contains(r#"data-full="{{ t.full }}""#), "which a tap shows: {tile}");
}

// ── Phone layer: Activity and Settings ────────────────────────────────────────

/// Below 1024 px Settings is one long column, so it starts with a jump to each
/// panel. Desktop never draws it, it only links, and every link names a panel
/// that is on the page, in the order the panels come.
#[tokio::test]
async fn settings_starts_with_a_jump_to_each_panel_that_desktop_never_draws() {
    let (app, pw) = test_app();
    let (cookie, _) = authed_on_settings(&app, &pw).await;
    let (_, page, _) = get_authed(&app, &cookie, "/setup").await;
    let (before, rest) = page
        .split_once(r#"<nav class="set-jump phone-only" aria-label="Settings sections">"#)
        .expect("the jumps, phone-only and named");
    let (nav, panels) = rest.split_once("</nav>").unwrap();
    assert!(before.contains("<h1>Settings</h1>") && !before.contains("<h2>"), "above every panel");

    let mut last = 0;
    for (id, name, heading) in [
        ("wallet-panel", "Wallet", "Wallet"),
        ("defaults-panel", "Defaults", "Defaults for new markets"),
        ("notify-panel", "Discord", "Notifications (Discord)"),
        ("password-panel", "Password", "Dashboard password"),
        ("display-panel", "Display", "Display"),
        ("top-bar", "Top bar", "Top bar"),
    ] {
        assert!(nav.contains(&format!(r##"<a href="#{id}">{name}</a>"##)), "{id}: {nav}");
        let panel = format!(r#"<section class="panel" id="{id}">"#);
        assert_eq!(panels.matches(&panel).count(), 1, "one #{id}");
        let at = panels.find(&panel).unwrap();
        assert!(at >= last, "#{id} is out of order");
        last = at;
        let head = panels[at..].split_once("</h2>").unwrap().0;
        assert!(head.ends_with(&format!("<h2>{heading}")), "#{id}: {head}");
    }
    assert_eq!(nav.matches("<a ").count(), 6, "{nav}");
}

/// On a phone the alerts of a market are five boxes under five headings, laid
/// out on the table's columns: it says it stays a table there, and its
/// headings and cells come in the same order. Before the key that replaces a
/// wallet stands the warning about the old account's orders.
#[tokio::test]
async fn settings_marks_the_parts_its_phone_layout_places() {
    let (app, pw, ..) = app_with_legs(bulk_market(0, true));
    let (cookie, _) = authed_on_settings(&app, &pw).await;
    let (_, page, _) = get_authed(&app, &cookie, "/setup").await;

    let table = page.split_once(r#"<table class="tbl m-table" id="notify-markets">"#).expect("marked m-table").1;
    let table = table.split_once("</table>").unwrap().0;
    let (head, body) = table.split_once("<tbody>").unwrap();
    let columns = ["fills", "pauses", "orders", "errors"];
    let in_order = |html: &str, marks: Vec<String>| {
        let at: Vec<usize> = marks.iter().map(|m| html.find(m).unwrap_or_else(|| panic!("no {m}: {html}"))).collect();
        assert!(at.is_sorted(), "{marks:?}: {at:?}");
    };
    let bulk = |kind: &str| format!(r#"data-bulk="{kind}""#);
    in_order(head, std::iter::once(bulk("all")).chain(columns.map(bulk)).collect());
    in_order(body, std::iter::once(bulk("row")).chain(columns.map(|c| format!(r#"data-col="{c}""#))).collect());
    assert_eq!(head.matches("</th>").count(), 6, "the market's name, then five boxes: {head}");
    assert_eq!(body.matches("</td>").count(), 6, "{body}");

    let template = market_template("setup.html");
    let warning = template.find(r#"class="muted{% if has_wallet %} wallet-note{% endif %}""#).expect("the warning");
    assert!(warning < template.find(r#"id="private_key""#).unwrap(), "read before the key is typed");
}

/// The name of every field a Settings form holds, in the order it sends them.
fn form_fields<'a>(page: &'a str, action: &str) -> Vec<&'a str> {
    let start = page.find(&format!(r#"action="{action}""#)).unwrap_or_else(|| panic!("no form to {action}"));
    let form = &page[start..start + page[start..].find("</form>").unwrap()];
    form.split(r#" name=""#).skip(1).map(|field| field.split('"').next().unwrap()).collect()
}

/// Settings holds the wallet key, the password and the webhook: laying it out
/// for a phone must not change what any of its forms sends.
#[tokio::test]
async fn settings_forms_hold_the_fields_they_always_did() {
    let (app, pw, ..) = app_with_legs(bulk_market(0, true));
    let (cookie, _) = authed_on_settings(&app, &pw).await;
    let (_, page, _) = get_authed(&app, &cookie, "/setup").await;
    assert_eq!(form_fields(&page, "/setup/wallet"), ["csrf", "private_key", "proxy_wallet"]);
    assert_eq!(form_fields(&page, "/setup/password"), ["csrf", "current", "password", "confirm"]);
    assert_eq!(form_fields(&page, "/setup/notify/webhook"), ["csrf", "url"]);
    let alerts = ["alerts_shown", "alert_fills", "alert_pauses", "alert_orders", "alert_errors"];
    let defaults = ["csrf", "order_size", "min_depth_usd", "max_volatility_cents"];
    let expiry = ["expires_in", "expires_custom", "expires_custom_unit"];
    assert_eq!(form_fields(&page, "/setup/defaults"), [&defaults[..], &expiry, &alerts].concat());
    let general = ["csrf", "connection", "engine", "daily_summary"];
    let market = ["m:0", "fills:0", "pauses:0", "orders:0", "errors:0"];
    assert_eq!(form_fields(&page, "/setup/notify"), [&general[..], &market, &["dashboard_url"]].concat());
}

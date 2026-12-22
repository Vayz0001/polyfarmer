//! Starring a market, on its Find Markets row or on its own page:
//! `POST /markets/watch` puts it on the watchlist (`WebState::watchlist`) and
//! `POST /markets/unwatch` takes it off.
//!
//! The star sends only the market's condition id and slug. What the
//! watchlist keeps of the market (its question, image and outcome names) is
//! read here, from the page just served (Find Markets' rows, or the market's
//! own page) or else from Polymarket by the slug, never from the request.
//!
//! Both answer with an `HX-Trigger` and no body: `pf-watch` with the market's
//! condition id, whether it is on the list now and how many are, or
//! `pf-error` with why nothing was changed (the app's error toast). Asking
//! again for what is already so answers the same way, so a second click or a
//! second tab ends where the first did.

use std::future::Future;
use std::sync::Arc;

use axum::extract::State;
use axum::http::{HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Form;
use chrono::Utc;
use serde::Deserialize;
use tower_sessions::Session;

use super::auth::verify_csrf;
use super::dashboard::with_error_toast;
use super::markets;
use super::state::WebState;
use super::watchlist::{AddOutcome, ConditionId, WatchedMarket, Watchlist, WatchlistError, MAX_MARKETS};
use crate::rewards::gamma_resolve::MarketRef;

const INVALID_SESSION: &str = "Invalid session. Reload the page.";
const UNREADABLE: &str = "That market couldn't be read. Reload the page and try again.";
const NOT_FOUND: &str = "Polymarket doesn't list that market under this link, so it wasn't added. Reload the page and \
                         try again.";
const NOT_SAVED: &str = "The watchlist couldn't be saved, so nothing was changed. Polyfarmer's log says why.";

/// The star's form.
#[derive(Deserialize)]
pub struct WatchForm {
    /// Missing reads as empty, so it is refused like a wrong one.
    #[serde(default)]
    csrf: String,
    /// The market to star or unstar.
    #[serde(default)]
    condition_id: String,
    /// Where Polymarket has the market, for one no page just showed.
    #[serde(default)]
    slug: String,
}

/// Where a market stands after a star was clicked.
struct Standing {
    id: ConditionId,
    watched: bool,
    /// Markets on the watchlist now.
    count: usize,
}

/// The standing, or why nothing was changed, in words for the owner.
type Outcome = Result<Standing, String>;

/// POST /markets/watch: put the market on the watchlist.
pub async fn watch(State(state): State<WebState>, session: Session, Form(form): Form<WatchForm>) -> Response {
    if !verify_csrf(&session, &form.csrf).await {
        return invalid_session();
    }
    let resolve = |slug: String| async move { markets::load_market(&slug).await };
    answer(add(&state.watchlist, &form, resolve).await)
}

/// POST /markets/unwatch: take the market off the watchlist.
pub async fn unwatch(State(state): State<WebState>, session: Session, Form(form): Form<WatchForm>) -> Response {
    if !verify_csrf(&session, &form.csrf).await {
        return invalid_session();
    }
    answer(remove(&state.watchlist, &form).await)
}

fn invalid_session() -> Response {
    with_error_toast((StatusCode::FORBIDDEN, INVALID_SESSION).into_response(), Some(INVALID_SESSION))
}

/// The answer the star reads: `pf-watch` with the standing, or `pf-error`
/// (the error toast) with the star left as it is.
fn answer(outcome: Outcome) -> Response {
    let standing = match outcome {
        Ok(standing) => standing,
        Err(why) => return with_error_toast(StatusCode::OK.into_response(), Some(&why)),
    };
    let event = serde_json::json!({
        "pf-watch": { "condition_id": standing.id.as_str(), "watched": standing.watched, "count": standing.count }
    });
    match HeaderValue::from_str(&event.to_string()) {
        Ok(value) => ([("HX-Trigger", value)], "").into_response(),
        Err(e) => {
            tracing::error!("Watchlist: the star's answer couldn't be sent: {e}");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

/// Put the form's market on `watchlist`. One already there needs no lookup;
/// otherwise its snapshot comes from the page that showed it or from
/// `resolve` (the market at a slug, or why it couldn't be read).
async fn add<R, F>(watchlist: &Arc<Watchlist>, form: &WatchForm, resolve: R) -> Outcome
where
    R: FnOnce(String) -> F,
    F: Future<Output = Result<MarketRef, String>>,
{
    let id = ConditionId::parse(&form.condition_id).ok_or(UNREADABLE)?;
    if !watchlist.contains(&id).map_err(|why| unavailable(&why))? {
        let market = snapshot(&id, &form.slug, resolve).await?;
        match watchlist.add(market).await {
            Ok(AddOutcome::Added | AddOutcome::AlreadyThere) => {}
            Ok(AddOutcome::Full) => {
                return Err(format!("Your watchlist is full ({MAX_MARKETS} markets). Take one off to add another."))
            }
            Err(e) => return Err(not_changed(e)),
        }
    }
    standing(watchlist, id, true)
}

/// Take the form's market off `watchlist`, if it is there.
async fn remove(watchlist: &Arc<Watchlist>, form: &WatchForm) -> Outcome {
    let id = ConditionId::parse(&form.condition_id).ok_or(UNREADABLE)?;
    watchlist.remove(&id).await.map_err(not_changed)?;
    standing(watchlist, id, false)
}

fn standing(watchlist: &Watchlist, id: ConditionId, watched: bool) -> Outcome {
    let count = watchlist.count().map_err(|why| unavailable(&why))?;
    Ok(Standing { id, watched, count })
}

/// What the watchlist keeps of market `id`: as a page just showed it (Find
/// Markets' rows, the market's own page), else as `resolve` finds it at
/// `slug`. A market found there under another condition id is not the one
/// starred.
async fn snapshot<R, F>(id: &ConditionId, slug: &str, resolve: R) -> Result<WatchedMarket, String>
where
    R: FnOnce(String) -> F,
    F: Future<Output = Result<MarketRef, String>>,
{
    let now = Utc::now();
    let listed = markets::listed_market(id)
        .and_then(|m| WatchedMarket::new(id.clone(), &m.slug, &m.question, m.image.as_deref(), &m.outcomes, now));
    if let Some(market) = listed {
        return Ok(market);
    }
    let found = resolve(slug.to_string()).await?;
    if ConditionId::parse(&found.condition_id).as_ref() != Some(id) {
        return Err(NOT_FOUND.to_string());
    }
    WatchedMarket::new(id.clone(), &found.market_slug, &found.question, found.image.as_deref(), &found.outcomes, now)
        .ok_or_else(|| NOT_FOUND.to_string())
}

fn unavailable(why: &impl std::fmt::Display) -> String {
    format!("The watchlist can't be used until Polyfarmer is restarted, so nothing was changed: {why}")
}

/// Why a change wasn't made, for the owner. A failed save's cause can name a
/// path, so it goes to the log.
fn not_changed(e: WatchlistError) -> String {
    match e {
        WatchlistError::Unavailable(why) => unavailable(&why),
        WatchlistError::Save(e) => {
            tracing::error!("Watchlist not saved: {e:#}");
            NOT_SAVED.to_string()
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::Mutex;

    use axum::body::Body;
    use axum::http::{header, Request};
    use rust_decimal_macros::dec;
    use tower::ServiceExt;

    use super::*;
    use crate::creds::CredentialStore;
    use crate::engine::ws_manager::AppState;
    use crate::rewards::markets_browse::RewardsMultiMarket;
    use crate::web::auth::{begin_session, csrf_token};
    use crate::web::router::router;

    /// A folder removed when the test ends.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!("pf-watch-star-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn file(&self) -> PathBuf {
            self.0.join("watchlist.json")
        }

        /// The watchlist saved in this folder, read now.
        fn load(&self) -> Arc<Watchlist> {
            Watchlist::load(self.file())
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Market `n` of test `test`: ids are shared by every test through the
    /// listed-markets index, so each test names its own.
    fn id(test: u8, n: usize) -> ConditionId {
        ConditionId::parse(&format!("0x{test:02x}{n:062x}")).unwrap()
    }

    fn form(id: &ConditionId, slug: &str) -> WatchForm {
        WatchForm { csrf: String::new(), condition_id: id.to_string(), slug: slug.to_string() }
    }

    /// The market Polymarket has at `slug`, with condition id `id`.
    fn polymarket(id: &ConditionId, slug: &str) -> MarketRef {
        MarketRef {
            condition_id: id.as_str().to_uppercase().replacen("0X", "0x", 1),
            question: format!("Question at {slug}?"),
            group_item_title: None,
            market_slug: slug.to_string(),
            event_slug: slug.to_string(),
            image: Some(format!("https://polymarket.example/{slug}.png")),
            outcomes: vec!["Up".to_string(), "Down".to_string()],
            token_ids: vec!["1".to_string(), "2".to_string()],
            outcome_prices: vec![dec!(0.4), dec!(0.6)],
            tick_size: dec!(0.01),
            rewards_min_size: None,
            rewards_max_spread: None,
            reward_pool: dec!(0),
            volume_24hr: None,
            liquidity: None,
            last_trade_price: None,
            one_day_price_change: None,
            end_date: None,
        }
    }

    /// A lookup that must not happen.
    async fn no_lookup(slug: String) -> Result<MarketRef, String> {
        panic!("{slug} was looked up")
    }

    /// Have Find Markets list market `id` at `slug`.
    fn list_on_find_markets(id: &ConditionId, slug: &str) {
        let market: RewardsMultiMarket = serde_json::from_value(serde_json::json!({
            "condition_id": id.as_str().to_uppercase().replacen("0X", "0x", 1),
            "event_slug": slug,
            "market_slug": slug,
            "image": format!("https://polymarket.example/{slug}.png"),
            "question": format!("Listed at {slug}?"),
            "rewards_max_spread": "3",
            "rewards_min_size": "50",
            "spread": "0.02",
            "tokens": [{ "token_id": "1", "outcome": "Yes", "price": "0.4" }, { "token_id": "2", "outcome": "No", "price": "0.6" }]
        }))
        .unwrap();
        markets::remember_listed(&[markets::to_browse_row(market, &[])]);
    }

    /// The one event an answer triggers: its name and what it carries.
    fn event(response: &Response) -> (String, serde_json::Value) {
        let header = response.headers().get("HX-Trigger").expect("an HX-Trigger").to_str().unwrap();
        let serde_json::Value::Object(events) = serde_json::from_str(header).unwrap() else { panic!("{header}") };
        assert_eq!(events.len(), 1, "{header}");
        events.into_iter().next().unwrap()
    }

    fn standing_of(outcome: Outcome) -> (String, bool, usize) {
        let s = outcome.unwrap_or_else(|why| panic!("refused: {why}"));
        (s.id.to_string(), s.watched, s.count)
    }

    fn refusal(outcome: Outcome) -> String {
        match outcome {
            Ok(s) => panic!("{} now watched={} of {}", s.id, s.watched, s.count),
            Err(why) => why,
        }
    }

    /// A market Find Markets just listed is saved as the listing has it:
    /// no lookup, and nothing of the request but which market it names.
    #[tokio::test]
    async fn starring_a_listed_market_saves_what_find_markets_listed() {
        let (dir, market) = (TempDir::new(), id(1, 1));
        list_on_find_markets(&market, "listed-one");
        let list = dir.load();
        let answer = add(&list, &form(&market, "a-slug-the-request-made-up"), no_lookup).await;
        assert_eq!(standing_of(answer), (market.to_string(), true, 1));

        for list in [list, dir.load()] {
            let saved = list.list().unwrap();
            assert_eq!(saved.len(), 1);
            assert_eq!(saved[0].condition_id(), &market);
            assert_eq!((saved[0].slug(), saved[0].question()), ("listed-one", "Listed at listed-one?"));
            assert_eq!(saved[0].image(), Some("https://polymarket.example/listed-one.png"));
            assert_eq!(saved[0].outcomes(), ["Yes", "No"]);
        }
    }

    /// A market Find Markets didn't list is read from Polymarket by the
    /// slug sent, and saved as Polymarket has it.
    #[tokio::test]
    async fn starring_a_market_not_listed_looks_it_up_by_its_slug() {
        let (dir, market) = (TempDir::new(), id(2, 1));
        let list = dir.load();
        let asked = Mutex::new(Vec::new());
        let lookup = |slug: String| {
            asked.lock().unwrap().push(slug);
            let found = polymarket(&market, "as-polymarket-has-it");
            async move { Ok(found) }
        };
        let answer = add(&list, &form(&market, "as-sent"), lookup).await;
        assert_eq!(standing_of(answer), (market.to_string(), true, 1));
        assert_eq!(*asked.lock().unwrap(), ["as-sent"]);

        let saved = dir.load().list().unwrap();
        assert_eq!(
            (saved[0].slug(), saved[0].question()),
            ("as-polymarket-has-it", "Question at as-polymarket-has-it?")
        );
        assert_eq!(saved[0].image(), Some("https://polymarket.example/as-polymarket-has-it.png"));
        assert_eq!(saved[0].outcomes(), ["Up", "Down"]);
    }

    /// The slug of another market doesn't put that market on the list
    /// under the id sent, and a slug Polymarket can't have adds nothing.
    #[tokio::test]
    async fn a_market_found_under_another_id_or_an_unusable_slug_is_not_added() {
        let (dir, market, other) = (TempDir::new(), id(3, 1), id(3, 2));
        let list = dir.load();
        let lookup = |slug: String| {
            let found = polymarket(&other, &slug);
            async move { Ok(found) }
        };
        assert_eq!(refusal(add(&list, &form(&market, "another-market"), lookup).await), NOT_FOUND);

        let lookup = |_: String| {
            let found = MarketRef { market_slug: "<script>".to_string(), ..polymarket(&market, "x") };
            async move { Ok(found) }
        };
        assert_eq!(refusal(add(&list, &form(&market, "x"), lookup).await), NOT_FOUND);
        assert_eq!(list.count(), Ok(0));
        assert!(!dir.file().exists(), "nothing was saved");
    }

    /// A lookup that fails (no such market, Polymarket down, too slow) adds
    /// nothing and says what the lookup said.
    #[tokio::test]
    async fn a_failed_lookup_adds_nothing_and_says_why() {
        let (dir, market) = (TempDir::new(), id(4, 1));
        let list = dir.load();
        for why in ["Polymarket has no market called \"gone\".", "Request to Polymarket timed out — try again."] {
            let lookup = |_: String| async move { Err(why.to_string()) };
            assert_eq!(refusal(add(&list, &form(&market, "gone"), lookup).await), why);
        }
        assert_eq!((list.count(), list.contains(&market)), (Ok(0), Ok(false)));
    }

    /// A second click, or a second tab, asking for what is already so gets
    /// the same answer: one entry, and no second lookup.
    #[tokio::test]
    async fn starring_twice_keeps_one_entry_and_looks_it_up_once() {
        let (dir, market) = (TempDir::new(), id(5, 1));
        let list = dir.load();
        let lookup = |slug: String| {
            let found = polymarket(&market, &slug);
            async move { Ok(found) }
        };
        assert_eq!(standing_of(add(&list, &form(&market, "once"), lookup).await), (market.to_string(), true, 1));
        let added_at = list.list().unwrap()[0].added_at();
        assert_eq!(standing_of(add(&list, &form(&market, "once"), no_lookup).await), (market.to_string(), true, 1));
        let saved = dir.load().list().unwrap();
        assert_eq!((saved.len(), saved[0].added_at()), (1, added_at), "it keeps its place and snapshot");
    }

    #[tokio::test]
    async fn unstarring_removes_the_market_and_unstarring_again_answers_the_same() {
        let (dir, first, second) = (TempDir::new(), id(6, 1), id(6, 2));
        let list = dir.load();
        for market in [&first, &second] {
            list_on_find_markets(market, "to-unstar");
            add(&list, &form(market, ""), no_lookup).await.unwrap_or_else(|why| panic!("{why}"));
        }
        assert_eq!(standing_of(remove(&list, &form(&first, "")).await), (first.to_string(), false, 1));
        assert_eq!((list.contains(&first), list.contains(&second)), (Ok(false), Ok(true)));
        assert_eq!(dir.load().count(), Ok(1), "the removal was saved");

        let saved = std::fs::read(dir.file()).unwrap();
        assert_eq!(standing_of(remove(&list, &form(&first, "")).await), (first.to_string(), false, 1));
        assert_eq!(std::fs::read(dir.file()).unwrap(), saved, "nothing more was written");
        // Never on the list at all: the same answer.
        assert_eq!(standing_of(remove(&list, &form(&id(6, 3), "")).await), (id(6, 3).to_string(), false, 1));
    }

    /// A full list says so and takes no more; a market already on it still
    /// answers as watched, and room made by a removal is used.
    #[tokio::test]
    async fn a_full_watchlist_refuses_one_more_and_says_how_many_it_holds() {
        let dir = TempDir::new();
        let list = dir.load();
        for n in 0..MAX_MARKETS {
            let market = WatchedMarket::new(id(7, n), "full", "Full?", None, &[], Utc::now()).unwrap();
            assert_eq!(list.add(market).await.unwrap(), AddOutcome::Added);
        }
        let extra = id(7, MAX_MARKETS);
        list_on_find_markets(&extra, "one-too-many");
        let why = refusal(add(&list, &form(&extra, ""), no_lookup).await);
        assert_eq!(why, "Your watchlist is full (200 markets). Take one off to add another.");
        assert_eq!((list.count(), list.contains(&extra)), (Ok(MAX_MARKETS), Ok(false)));

        let on_it = add(&list, &form(&id(7, 5), ""), no_lookup).await;
        assert_eq!(standing_of(on_it), (id(7, 5).to_string(), true, MAX_MARKETS));

        assert_eq!(standing_of(remove(&list, &form(&id(7, 0), "")).await).2, MAX_MARKETS - 1);
        assert_eq!(standing_of(add(&list, &form(&extra, ""), no_lookup).await), (extra.to_string(), true, MAX_MARKETS));
    }

    /// A save that fails leaves the list as it was, in memory and on disk,
    /// and the answer says nothing was changed.
    #[tokio::test]
    async fn a_failed_save_changes_nothing_and_says_so() {
        let (dir, kept, new) = (TempDir::new(), id(8, 1), id(8, 2));
        let list = dir.load();
        for market in [&kept, &new] {
            list_on_find_markets(market, "save-fails");
        }
        add(&list, &form(&kept, ""), no_lookup).await.unwrap_or_else(|why| panic!("{why}"));
        let saved = std::fs::read(dir.file()).unwrap();

        // The folder is gone: nothing can be written.
        std::fs::remove_dir_all(&dir.0).unwrap();
        assert_eq!(refusal(add(&list, &form(&new, ""), no_lookup).await), NOT_SAVED);
        assert_eq!(refusal(remove(&list, &form(&kept, "")).await), NOT_SAVED);
        assert_eq!((list.count(), list.contains(&kept), list.contains(&new)), (Ok(1), Ok(true), Ok(false)));

        // Saving works again: the next change is made on the list as it was.
        std::fs::create_dir_all(&dir.0).unwrap();
        assert_eq!(standing_of(add(&list, &form(&new, ""), no_lookup).await), (new.to_string(), true, 2));
        assert_ne!(std::fs::read(dir.file()).unwrap(), saved);
    }

    /// A watchlist that didn't load refuses both ways, with the reason,
    /// before anything is looked up.
    #[tokio::test]
    async fn a_watchlist_that_did_not_load_refuses_both_and_says_why() {
        let list = Watchlist::unavailable("watchlist.json is not a watchlist".to_string());
        let market = id(9, 1);
        let expected = "The watchlist can't be used until Polyfarmer is restarted, so nothing was changed: \
                        watchlist.json is not a watchlist";
        assert_eq!(refusal(add(&list, &form(&market, "x"), no_lookup).await), expected);
        assert_eq!(refusal(remove(&list, &form(&market, "x")).await), expected);
    }

    #[tokio::test]
    async fn a_form_without_a_condition_id_is_refused() {
        let dir = TempDir::new();
        let list = dir.load();
        for raw in ["", "0x12", "<script>alert(1)</script>", "will-x-happen"] {
            let form = WatchForm { csrf: String::new(), condition_id: raw.to_string(), slug: "x".to_string() };
            assert_eq!(refusal(add(&list, &form, no_lookup).await), UNREADABLE, "{raw}");
            assert_eq!(refusal(remove(&list, &form).await), UNREADABLE, "{raw}");
        }
    }

    /// The star reads one event from the answer: `pf-watch` with the
    /// standing, or `pf-error` with the reason. Neither has a body.
    #[tokio::test]
    async fn the_answer_is_one_event_for_the_star() {
        let market = id(10, 1);
        let done = answer(Ok(Standing { id: market.clone(), watched: true, count: 3 }));
        assert_eq!(done.status(), StatusCode::OK);
        let expected = serde_json::json!({ "condition_id": market.as_str(), "watched": true, "count": 3 });
        assert_eq!(event(&done), ("pf-watch".to_string(), expected));
        assert!(axum::body::to_bytes(done.into_body(), 64).await.unwrap().is_empty());

        let refused = answer(Err("Your watchlist is full.".to_string()));
        assert_eq!(refused.status(), StatusCode::OK);
        assert_eq!(event(&refused), ("pf-error".to_string(), serde_json::json!("Your watchlist is full.")));
        assert!(axum::body::to_bytes(refused.into_body(), 64).await.unwrap().is_empty());
    }

    /// A signed-in dashboard over a fresh data directory: the state, its
    /// folder, the session cookie and its CSRF token.
    async fn signed_in() -> (WebState, TempDir, String, String) {
        let dir = TempDir::new();
        let store = CredentialStore::open(dir.0.join("data")).unwrap();
        store.set_password("test-password-123").unwrap();
        let engine = Arc::new(tokio::sync::RwLock::new(AppState::new(dir.0.join("data").join("markets.json"))));
        let state = WebState::new(Arc::new(store), engine);
        let session = Session::new(None, Arc::new(state.sessions.clone()), None);
        begin_session(&session, &state).await;
        let csrf = csrf_token(&session).await;
        session.save().await.unwrap();
        let cookie = format!("polyfarmer_session={}", session.id().unwrap());
        (state, dir, cookie, csrf)
    }

    async fn post(state: &WebState, cookie: &str, path: &str, body: String) -> Response {
        let request = Request::builder()
            .method("POST")
            .uri(path)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .header("HX-Request", "true")
            .header(header::COOKIE, cookie)
            .body(Body::from(body))
            .unwrap();
        router(state.clone()).oneshot(request).await.unwrap()
    }

    /// Through the router, as the star posts: the market is saved from the
    /// listing, whatever texts a request adds, and the star is told.
    #[tokio::test]
    async fn the_routes_star_and_unstar_and_ignore_any_text_the_request_carries() {
        let (state, _dir, cookie, csrf) = signed_in().await;
        let market = id(11, 1);
        list_on_find_markets(&market, "through-the-router");
        let body = format!(
            "csrf={csrf}&condition_id={market}&slug=evil-slug&question=Evil%3F&image=https%3A%2F%2Fevil.example%2Fx.png\
             &outcomes=Evil&added_at=1999-01-01T00%3A00%3A00Z"
        );
        let starred = post(&state, &cookie, "/markets/watch", body.clone()).await;
        assert_eq!(starred.status(), StatusCode::OK);
        let expected = serde_json::json!({ "condition_id": market.as_str(), "watched": true, "count": 1 });
        assert_eq!(event(&starred), ("pf-watch".to_string(), expected));
        let saved = state.watchlist.list().unwrap();
        assert_eq!((saved[0].slug(), saved[0].question()), ("through-the-router", "Listed at through-the-router?"));
        assert_eq!(saved[0].image(), Some("https://polymarket.example/through-the-router.png"));
        assert_eq!(saved[0].outcomes(), ["Yes", "No"]);
        assert!((Utc::now() - saved[0].added_at()).num_seconds().abs() < 60, "added now, not when the request says");

        let unstarred = post(&state, &cookie, "/markets/unwatch", body).await;
        assert_eq!(unstarred.status(), StatusCode::OK);
        let expected = serde_json::json!({ "condition_id": market.as_str(), "watched": false, "count": 0 });
        assert_eq!(event(&unstarred), ("pf-watch".to_string(), expected));
        assert_eq!(state.watchlist.count(), Ok(0));
    }

    /// A slug Polymarket can't have is refused before anything is sent
    /// there, and the star hears why.
    #[tokio::test]
    async fn the_watch_route_refuses_a_slug_polymarket_cannot_have() {
        let (state, _dir, cookie, csrf) = signed_in().await;
        let body = format!("csrf={csrf}&condition_id={}&slug=%3Cscript%3E", id(12, 1));
        let refused = post(&state, &cookie, "/markets/watch", body).await;
        assert_eq!(refused.status(), StatusCode::OK);
        let (name, why) = event(&refused);
        assert_eq!(
            (name.as_str(), why),
            ("pf-error", serde_json::json!("That doesn't look like a Polymarket market link."))
        );
        assert_eq!(state.watchlist.count(), Ok(0));
    }

    /// Without the session's token nothing is changed, either way, and the
    /// answer says to reload.
    #[tokio::test]
    async fn the_routes_refuse_a_request_without_the_sessions_token() {
        let (state, _dir, cookie, csrf) = signed_in().await;
        let (kept, new) = (id(13, 1), id(13, 2));
        for market in [&kept, &new] {
            list_on_find_markets(market, "csrf");
        }
        let starred = post(&state, &cookie, "/markets/watch", format!("csrf={csrf}&condition_id={kept}")).await;
        assert_eq!(event(&starred).0, "pf-watch");

        for token in ["", "not-the-token"] {
            for (path, market) in [("/markets/watch", &new), ("/markets/unwatch", &kept)] {
                let refused = post(&state, &cookie, path, format!("csrf={token}&condition_id={market}")).await;
                assert_eq!(refused.status(), StatusCode::FORBIDDEN, "{path} with {token:?}");
                let expected = serde_json::json!("Invalid session. Reload the page.");
                assert_eq!(event(&refused), ("pf-error".to_string(), expected), "{path}");
            }
        }
        assert_eq!((state.watchlist.contains(&kept), state.watchlist.contains(&new)), (Ok(true), Ok(false)));
    }

    /// The row both tabs render (`templates/_browse_row.html`): what its
    /// "Spread now" cell says about the reward zone.
    mod spread_cell {
        use askama::Template;

        use crate::web::markets::BrowseRow;

        #[derive(Template)]
        #[template(source = r#"{% for row in rows %}{% include "_browse_row.html" %}{% endfor %}"#, ext = "html")]
        struct Rows {
            rows: Vec<BrowseRow>,
        }

        fn row(max_spread: &str, spread_now: &str, qualifies_now: bool, rewards_ended: bool) -> BrowseRow {
            BrowseRow {
                condition_id: format!("0x{:064x}", 14),
                question: "Spread fixture?".to_string(),
                market_slug: "spread-fixture".to_string(),
                image: None,
                daily_pool: "$10".to_string(),
                min_size: "20".to_string(),
                max_spread: max_spread.to_string(),
                spread_now: spread_now.to_string(),
                qualifies_now,
                volume_24hr: "$1.0k".to_string(),
                ends: "3d 0h".to_string(),
                outcomes: vec!["Yes".to_string(), "No".to_string()],
                prices_cents: vec!["40".to_string(), "60".to_string()],
                needs_two_sided: false,
                farming: false,
                liquidity: "$2.0k".to_string(),
                watched: false,
                rewards_ended,
            }
        }

        /// The "Spread now" cell of the one row rendered: the fourth figure.
        fn cell(row: BrowseRow) -> String {
            let html = Rows { rows: vec![row] }.render().unwrap();
            let figure = html.split(r#"<td class="num">"#).nth(4).unwrap();
            figure.split_once("</td>").unwrap().0.to_string()
        }

        /// A spread is only called inside or outside the reward zone when
        /// both are known. When the zone could not be read the spread is
        /// shown without a verdict, whatever the row was built with.
        #[test]
        fn a_spread_is_not_compared_with_a_zone_that_is_not_known() {
            for qualifies in [false, true] {
                assert_eq!(cell(row("—", "1¢", qualifies, false)), r#"<span class="faint">1¢</span>"#, "{qualifies}");
            }
            assert_eq!(cell(row("—", "—", false, false)), r#"<span class="faint">—</span>"#);
        }

        /// Rows whose zone and spread are known say what they did before,
        /// as do a row with no spread and one whose rewards ended.
        #[test]
        fn a_known_spread_is_still_compared_with_a_known_zone() {
            assert_eq!(
                cell(row("±3.5¢", "1¢", true, false)),
                r#"<span class="pos" title="Current spread is inside the reward zone">1¢</span>"#
            );
            assert_eq!(
                cell(row("±3.5¢", "6¢", false, false)),
                r#"<span class="faint" title="Spread is wider than the reward zone right now">6¢</span>"#
            );
            assert_eq!(cell(row("±3.5¢", "—", false, false)), r#"<span class="faint">—</span>"#);
            assert_eq!(cell(row("—", "1¢", false, true)), r#"<span class="faint">1¢</span>"#);
        }
    }
}

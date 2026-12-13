//! Settings, "Notifications (Discord)": the webhook, which alerts go out, a
//! test message, and the daily rewards summary sent once yesterday's payout
//! lands. The settings themselves are [`crate::notify::Notifications`].

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use axum::{
    extract::{Path, State},
    http::{HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Redirect, Response},
    Form,
};
use chrono::{DateTime, NaiveDate, Utc};
use serde::Deserialize;
use tower_sessions::Session;
use zeroize::Zeroizing;

use super::auth::{csrf_token, verify_csrf};
use super::rewards::{amount_earned_on, cached_rank, load_payouts};
use super::shell::{balance_read_for, render as render_tpl};
use super::state::WebState;
use crate::notify::{
    DashboardUrl, GlobalToggles, MarketToggles, NotifierStatus, Outgoing, PostResult, TestRefused, WebhookUrl,
};
use crate::types::{AlertKind, AlertLevel};

/// How often the daily summary task looks for yesterday's payout.
const SUMMARY_EVERY: Duration = Duration::from_secs(600);

/// The dashboard address field's placeholder when this computer's own
/// dashboard address is unknown.
const EXAMPLE_DASHBOARD_URL: &str = "https://bot.example.com";

/// The panel's contents.
pub struct NotifyView {
    /// The saved webhook, masked.
    pub webhook: Option<String>,
    /// Delivery status, shown with a saved webhook.
    pub status: Option<StatusLine>,
    pub unreadable: Option<String>,
    pub global: GlobalToggles,
    pub rows: Vec<MarketRow>,
    /// The saved dashboard address for alert links, or empty.
    pub dashboard_url: String,
    /// The address links open while none is saved: this computer's dashboard.
    pub dashboard_placeholder: String,
    pub notice: Option<String>,
    pub error: Option<String>,
}

pub struct StatusLine {
    /// A `kv-row` class: "ok", "warn" or "bad".
    pub tone: &'static str,
    pub text: String,
}

/// One market in the per-market table.
pub struct MarketRow {
    /// Lowercase condition id.
    pub id: String,
    pub title: String,
    /// `false`: saved in the settings, but no leg farms it now.
    pub farmed: bool,
    pub t: MarketToggles,
}

#[derive(askama::Template)]
#[template(path = "_notify_panel.html")]
struct NotifyPanelTemplate {
    csrf_token: String,
    n: NotifyView,
}

#[derive(Deserialize)]
pub struct WebhookForm {
    csrf: String,
    /// The webhook carries its own secret token: wiped when the form drops.
    url: Zeroizing<String>,
}

#[derive(Deserialize)]
pub struct CsrfForm {
    csrf: String,
}

/// The four checkboxes and session token for one market.
#[derive(Deserialize)]
pub struct MarketAlertsForm {
    csrf: String,
    #[serde(default)]
    fills: bool,
    #[serde(default)]
    pauses: bool,
    #[serde(default)]
    orders: bool,
    #[serde(default)]
    errors: bool,
}

#[derive(askama::Template)]
#[template(path = "_notify_drawer.html")]
struct MarketAlertsDrawer {
    cid: String,
    label: Option<String>,
    both_sides: bool,
    csrf_token: String,
    t: MarketToggles,
    has_webhook: bool,
    error: Option<String>,
}

impl MarketAlertsDrawer {
    async fn load(state: &WebState, session: &Session, cid: String) -> Option<Self> {
        let (label, both_sides) = {
            let s = state.engine.read().await;
            let mut legs = s.configs.iter().filter(|c| c.condition_id.eq_ignore_ascii_case(&cid));
            match legs.next() {
                Some(first) => (Some(first.label.clone()), legs.any(|other| other.token_id != first.token_id)),
                None => (None, false),
            }
        };
        let settings = state.notify.settings();
        let saved = settings.markets.get(&cid).copied();
        if label.is_none() && saved.is_none() {
            return None;
        }
        Some(Self {
            cid,
            label,
            both_sides,
            csrf_token: csrf_token(session).await,
            t: saved.unwrap_or_default(),
            has_webhook: settings.webhook.is_some(),
            error: state.notify.unreadable(),
        })
    }

    fn render(&self) -> Response {
        render_tpl(self).into_response()
    }
}

/// The panel for the Settings page and for every htmx answer.
pub(super) async fn view(state: &WebState, notice: Option<String>, error: Option<String>) -> NotifyView {
    let notify = &state.notify;
    let settings = notify.settings();
    let mut rows: Vec<MarketRow> = {
        let s = state.engine.read().await;
        let mut seen = HashSet::new();
        s.configs
            .iter()
            .filter_map(|c| {
                let id = c.condition_id.to_lowercase();
                let t = settings.markets.get(&id).copied().unwrap_or_default();
                seen.insert(id.clone()).then(|| MarketRow { id, title: c.label.clone(), farmed: true, t })
            })
            .collect()
    };
    let not_farmed: Vec<MarketRow> = settings
        .markets
        .iter()
        .filter(|(id, _)| !rows.iter().any(|r| r.id == **id))
        .map(|(id, t)| MarketRow { id: id.clone(), title: id.clone(), farmed: false, t: *t })
        .collect();
    rows.extend(not_farmed);
    let status = settings.webhook.as_ref().map(|_| status_line(notify.status()));
    // What an empty field gives: this computer's dashboard address.
    let local = notify.local_link();
    NotifyView {
        webhook: settings.webhook.as_ref().map(WebhookUrl::masked),
        status,
        unreadable: notify.unreadable(),
        global: settings.global,
        rows,
        dashboard_url: settings.dashboard_url.as_ref().map(|url| url.as_str().to_owned()).unwrap_or_default(),
        dashboard_placeholder: local.as_ref().map_or(EXAMPLE_DASHBOARD_URL, DashboardUrl::as_str).to_owned(),
        notice,
        error,
    }
}

fn status_line(status: Option<NotifierStatus>) -> StatusLine {
    match status {
        None => StatusLine { tone: "warn", text: "Sending is off in this preview.".into() },
        Some(NotifierStatus::Ok) => StatusLine { tone: "ok", text: "OK".into() },
        Some(NotifierStatus::LastError(error, at)) => {
            StatusLine { tone: "warn", text: format!("Last error at {}: {error}", at.format("%H:%M UTC")) }
        }
        Some(NotifierStatus::WebhookRejected(code)) => {
            StatusLine { tone: "bad", text: format!("Discord rejected the webhook ({code}): replace it.") }
        }
    }
}

async fn panel(state: &WebState, session: &Session, notice: Option<String>, error: Option<String>) -> Response {
    render_tpl(&NotifyPanelTemplate { csrf_token: csrf_token(session).await, n: view(state, notice, error).await })
        .into_response()
}

fn is_htmx(headers: &HeaderMap) -> bool {
    headers.contains_key("HX-Request")
}

/// The answer after a change: the panel with `outcome` as its notice or error.
async fn answer(state: &WebState, session: &Session, outcome: Result<String, String>) -> Response {
    match outcome {
        Ok(notice) => panel(state, session, Some(notice), None).await,
        Err(error) => panel(state, session, None, Some(error)).await,
    }
}

/// POST /setup/notify/webhook: save a webhook. The URL is never echoed back
/// or logged, even when it is refused.
pub async fn save_webhook(
    State(state): State<WebState>,
    session: Session,
    headers: HeaderMap,
    Form(form): Form<WebhookForm>,
) -> Response {
    if !is_htmx(&headers) {
        return Redirect::to("/setup").into_response();
    }
    if !verify_csrf(&session, &form.csrf).await {
        return answer(&state, &session, Err("Invalid session — reload the page.".into())).await;
    }
    let url: WebhookUrl = match form.url.trim().parse() {
        Ok(url) => url,
        Err(why) => return answer(&state, &session, Err(format!("{why}."))).await,
    };
    let saved = state.notify.save_webhook(url).await;
    let outcome = saved.map(|()| "Webhook saved. Send a test message to check it.".to_string());
    answer(&state, &session, outcome).await
}

/// POST /setup/notify/webhook/remove: forget the webhook; nothing is sent.
pub async fn remove_webhook(
    State(state): State<WebState>,
    session: Session,
    headers: HeaderMap,
    Form(form): Form<CsrfForm>,
) -> Response {
    if !is_htmx(&headers) {
        return Redirect::to("/setup").into_response();
    }
    if !verify_csrf(&session, &form.csrf).await {
        return answer(&state, &session, Err("Invalid session — reload the page.".into())).await;
    }
    let removed = state.notify.update(|s| s.webhook.take().is_some());
    let outcome = removed.await.map(|_| "Webhook removed. Nothing is sent to Discord.".to_string());
    answer(&state, &session, outcome).await
}

/// POST /setup/notify/test: one test message, now, in plain words.
pub async fn send_test(
    State(state): State<WebState>,
    session: Session,
    headers: HeaderMap,
    Form(form): Form<CsrfForm>,
) -> Response {
    if !is_htmx(&headers) {
        return Redirect::to("/setup").into_response();
    }
    if !verify_csrf(&session, &form.csrf).await {
        return answer(&state, &session, Err("Invalid session — reload the page.".into())).await;
    }
    let outcome = test_outcome(state.notify.send_test().await);
    answer(&state, &session, outcome).await
}

fn test_outcome(result: Result<PostResult, TestRefused>) -> Result<String, String> {
    match result {
        Ok(PostResult::Ok) => Ok("Sent. Check your channel.".into()),
        Ok(PostResult::Rejected(404)) => Err("Discord said 404: the webhook was deleted.".into()),
        Ok(PostResult::Rejected(code @ (401 | 403))) => {
            Err(format!("Discord said {code}: the webhook's token is wrong. Replace it."))
        }
        Ok(PostResult::Rejected(code)) => Err(format!("Discord said {code}.")),
        Ok(PostResult::RateLimited { .. }) => Err("Discord is rate-limiting this webhook. Try again shortly.".into()),
        Ok(PostResult::Failed(why)) => {
            let why = if why.contains("timed out") { "timed out" } else { why.trim_start_matches("Discord ") };
            Err(format!("Couldn't reach Discord: {why}."))
        }
        Err(TestRefused::NoSender) => Err("Sending is off in this preview.".into()),
        Err(TestRefused::NoWebhook) => Err("Save a webhook first.".into()),
        Err(TestRefused::TooSoon) => Err("Wait a few seconds before sending another test.".into()),
    }
}

/// Open the Discord alerts drawer for a farmed or previously saved market.
pub async fn market_alerts(
    State(state): State<WebState>,
    session: Session,
    headers: HeaderMap,
    Path(cid): Path<String>,
) -> Response {
    if !is_htmx(&headers) {
        return Redirect::to("/markets").into_response();
    }
    match MarketAlertsDrawer::load(&state, &session, cid.to_lowercase()).await {
        Some(drawer) => drawer.render(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

/// Save only this market's Discord alerts, without changing whole-bot settings.
pub async fn save_market_alerts(
    State(state): State<WebState>,
    session: Session,
    headers: HeaderMap,
    Path(cid): Path<String>,
    Form(form): Form<MarketAlertsForm>,
) -> Response {
    if !is_htmx(&headers) {
        return Redirect::to("/markets").into_response();
    }
    let Some(mut drawer) = MarketAlertsDrawer::load(&state, &session, cid.to_lowercase()).await else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if !verify_csrf(&session, &form.csrf).await {
        drawer.error = Some("Invalid session — reload the page.".into());
        return drawer.render();
    }
    if !drawer.has_webhook {
        return drawer.render();
    }

    let t = MarketToggles { fills: form.fills, pauses: form.pauses, orders: form.orders, errors: form.errors };
    let farmed = drawer.label.is_some();
    let id = drawer.cid.clone();
    let saved = state
        .notify
        .update(move |s| s.webhook.is_some() && (farmed || s.markets.contains_key(&id)) && s.put_market(&id, t));
    match saved.await {
        Ok(true) => {}
        Ok(false) => {
            // A stale drawer may have lost its webhook or its saved-only market while waiting to write.
            let Some(current) = MarketAlertsDrawer::load(&state, &session, drawer.cid).await else {
                return StatusCode::NOT_FOUND.into_response();
            };
            if !current.has_webhook {
                return current.render();
            }
        }
        Err(error) => {
            drawer.t = t;
            drawer.error = Some(error);
            return drawer.render();
        }
    }
    ([("HX-Trigger", HeaderValue::from_static(r#"{"pf-saved":"Discord alerts saved"}"#))], "").into_response()
}

/// POST /setup/notify: the global and per-market toggles, all at once. An
/// unchecked box isn't sent, so each table row `i` carries a hidden `m:<i>`
/// with its condition id; its boxes are `fills:<i>` and so on, keeping a form
/// of many markets small. The same form carries the dashboard address for
/// alert links; a bad one saves nothing.
pub async fn save_toggles(
    State(state): State<WebState>,
    session: Session,
    headers: HeaderMap,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    if !is_htmx(&headers) {
        return Redirect::to("/setup").into_response();
    }
    let csrf = form.get("csrf").map(String::as_str).unwrap_or_default();
    if !verify_csrf(&session, csrf).await {
        return answer(&state, &session, Err("Invalid session — reload the page.".into())).await;
    }
    let Some(toggles) = Toggles::parse(&form) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let dashboard_url = match form.get(DASHBOARD_URL_FIELD).map(|raw| raw.trim()) {
        None => LinkBase::Keep,
        Some("") => LinkBase::Set(None),
        Some(raw) => match DashboardUrl::parse(raw) {
            Ok(url) => LinkBase::Set(Some(url)),
            // Not echoed back: it may carry a user name and password.
            Err(why) => return answer(&state, &session, Err(format!("{why}."))).await,
        },
    };
    let farmed: HashSet<String> =
        state.engine.read().await.configs.iter().map(|c| c.condition_id.to_lowercase()).collect();
    let saved = state.notify.update(move |s| {
        toggles.apply(s, &farmed);
        if let LinkBase::Set(url) = dashboard_url {
            s.dashboard_url = url;
        }
        true
    });
    let outcome = saved.await.map(|_| "Notifications saved.".to_string());
    answer(&state, &session, outcome).await
}

/// The notifications form's field for the address alert links open.
const DASHBOARD_URL_FIELD: &str = "dashboard_url";

/// What a save does to the saved dashboard address.
enum LinkBase {
    /// The form has no address field (a page from before it existed).
    Keep,
    /// `None`: an empty field, back to this computer's dashboard address.
    Set(Option<DashboardUrl>),
}

/// The toggles form, read strictly.
struct Toggles {
    global: GlobalToggles,
    /// Condition id (lowercase) and its toggles, one per table row.
    markets: Vec<(String, MarketToggles)>,
}

impl Toggles {
    /// `None` for a field the form doesn't have, a row index out of range,
    /// or a row with boxes but no `m:<i>`.
    fn parse(form: &HashMap<String, String>) -> Option<Self> {
        let rows = form.keys().filter(|k| k.starts_with("m:")).count();
        let mut ids: Vec<Option<String>> = vec![None; rows];
        let mut markets = vec![MarketToggles::default(); rows];
        let mut global = GlobalToggles { connection: false, engine: false, daily_summary: false };
        for (key, value) in form {
            match key.as_str() {
                "csrf" | DASHBOARD_URL_FIELD => {}
                "connection" => global.connection = true,
                "engine" => global.engine = true,
                "daily_summary" => global.daily_summary = true,
                _ => {
                    let (field, index) = key.split_once(':')?;
                    let i: usize = index.parse().ok()?;
                    let t = markets.get_mut(i)?;
                    match field {
                        "m" => *ids.get_mut(i)? = Some(value.to_lowercase()),
                        "fills" => t.fills = true,
                        "pauses" => t.pauses = true,
                        "orders" => t.orders = true,
                        "errors" => t.errors = true,
                        _ => return None,
                    }
                }
            }
        }
        let ids: Vec<String> = ids.into_iter().collect::<Option<_>>()?;
        Some(Self { global, markets: ids.into_iter().zip(markets).collect() })
    }

    /// Set these toggles. Only markets farmed now or already in the settings
    /// can be set (the ids are the client's to send); a market with every
    /// type off is left out of the file.
    fn apply(&self, settings: &mut crate::notify::NotifySettings, farmed: &HashSet<String>) {
        settings.global = self.global;
        for (id, t) in &self.markets {
            if !farmed.contains(id) && !settings.markets.contains_key(id) {
                continue;
            }
            settings.put_market(id, *t);
        }
    }
}

/// Start the daily rewards summary: every [`SUMMARY_EVERY`] it checks
/// whether yesterday's (UTC) payout has landed and, once a day, sends it.
/// Nothing starts where nothing can be sent.
pub fn spawn_daily_summary(state: WebState) {
    if !state.notify.can_send() {
        return;
    }
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(SUMMARY_EVERY);
        let mut waited = None;
        loop {
            ticker.tick().await;
            daily_summary_tick(&state, Utc::now(), &mut waited).await;
        }
    });
}

/// One check of the daily summary as of `now`; the text of what it queued, if
/// any (the embed carries the same numbers as fields).
/// Once the day is paid, a balance or rank not cached yet is looked up in
/// the background and the summary waits one tick for it (`waited` holds the
/// day it waited for), then goes out without what is still unknown.
pub(super) async fn daily_summary_tick(
    state: &WebState,
    now: DateTime<Utc>,
    waited: &mut Option<NaiveDate>,
) -> Option<String> {
    let day = now.date_naive().pred_opt()?;
    let settings = state.notify.settings();
    let due = settings.global.daily_summary && settings.webhook.is_some() && settings.daily_summary_sent != Some(day);
    if !due || state.notify.unreadable().is_some() || state.wallet_address().is_none() {
        return None;
    }
    let payouts = match load_payouts(state).await {
        Ok(payouts) => payouts,
        Err(e) => {
            tracing::warn!("Daily rewards summary: {e}");
            return None;
        }
    };
    // Until the day is paid there is nothing to send, so nothing to look up.
    amount_earned_on(&payouts, day)?;
    // Read once: the balance, the capital held and the rank are all this
    // wallet's, even if Setup switches wallets meanwhile.
    let wallet = state.wallet_address()?;
    let (balance, held) = tokio::join!(
        async { balance_read_for(state, &wallet).await.value() },
        super::capital::read(state.store.dir(), Some(&wallet))
    );
    let rank = cached_rank(state, &wallet);
    let text = super::share_card::daily_summary_held(&payouts, day, balance, &held, rank.as_ref())?;
    let (title, fields) = super::share_card::daily_summary_fields_held(&payouts, day, balance, &held, rank.as_ref())?;
    if (balance.is_none() || rank.is_none()) && *waited != Some(day) {
        *waited = Some(day);
        return None;
    }
    match state.notify.claim_daily_summary(day).await {
        Ok(true) => {}
        Ok(false) => return None,
        Err(e) => {
            tracing::warn!("Daily rewards summary not sent: {e}");
            return None;
        }
    }
    state.notify.push(Outgoing {
        ts: now,
        level: AlertLevel::Info,
        kind: AlertKind::Summary,
        resolves: false,
        title,
        detail: String::new(),
        market: None,
        fields,
    });
    Some(text)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use rust_decimal_macros::dec;
    use tokio::sync::mpsc;

    use super::*;
    use crate::notify::{fake_transport, Notifications, NotifySettings};
    use crate::rewards::lp_rank::LpRank;

    const WALLET: &str = "0x00000000000000000000000000000000000000de";
    const URL: &str = "https://discord.com/api/webhooks/123/fake-token";

    /// A web state that sends through a fake transport, with `settings`
    /// saved, the wallet `wallet` and a cached rank, balance and no payouts yet.
    fn state(
        settings: &NotifySettings,
        wallet: &str,
    ) -> (crate::engine::test_support::Env, WebState, mpsc::UnboundedReceiver<String>) {
        let env = crate::engine::test_support::env(vec![]);
        let store = crate::creds::CredentialStore::open(env.dir.join("data")).unwrap();
        settings.save(store.dir()).unwrap();
        let (transport, rx) = fake_transport();
        let notify = Notifications::load(store.dir().to_path_buf(), Some(transport));
        let state = WebState::new(Arc::new(store), Arc::clone(&env.state)).with_notifications(notify);
        state.set_wallet_address(Some(wallet.into()));
        state.caches.lp_rank.put(wallet, LpRank::Ranked { rank: 5_893, total: 150_000 });
        super::super::shell::seed_balance(&state, wallet, dec!(4460));
        state.caches.reward_payouts.put(wallet, Vec::new());
        (env, state, rx)
    }

    fn on() -> NotifySettings {
        NotifySettings { webhook: Some(URL.parse().unwrap()), ..NotifySettings::default() }
    }

    fn at(day: u32) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(&format!("2026-12-{day:02}T08:20:00Z")).unwrap().with_timezone(&Utc)
    }

    /// Payouts for rewards earned on each of `days` (of December 2026), each
    /// landing just after the next midnight UTC.
    fn paid(state: &WebState, wallet: &str, days: &[(u32, &str)]) {
        let payouts = days
            .iter()
            .map(|(day, amount)| {
                let landed = NaiveDate::from_ymd_opt(2026, 12, day + 1).unwrap().and_hms_opt(0, 0, 10).unwrap();
                serde_json::from_value(serde_json::json!({
                    "timestamp": landed.and_utc().timestamp(),
                    "type": "REWARD",
                    "usdc_size": amount,
                }))
                .unwrap()
            })
            .collect();
        state.caches.reward_payouts.put(wallet, payouts);
    }

    fn sent_on(state: &WebState) -> Option<NaiveDate> {
        NotifySettings::load(state.store.dir()).unwrap().daily_summary_sent
    }

    #[tokio::test]
    async fn the_daily_summary_goes_out_once_after_the_payout_lands() {
        let (_env, state, mut rx) = state(&on(), WALLET);
        let mut waited = None;
        paid(&state, WALLET, &[(1, "9")]);
        assert_eq!(daily_summary_tick(&state, at(3), &mut waited).await, None, "Dec 2 not paid yet");
        assert_eq!(sent_on(&state), None);

        paid(&state, WALLET, &[(1, "9"), (2, "14.79")]);
        let text = daily_summary_tick(&state, at(3), &mut waited).await.unwrap();
        assert_eq!(
            text,
            "Daily rewards · Dec 2: $14.79 · last 7 days $23.79 · last 30 days $23.79 · \
             0.33% return on capital (97% 2-day APR) · rank #5,893 (Top 4%)"
        );
        let dec2 = NaiveDate::from_ymd_opt(2026, 12, 2);
        assert_eq!(sent_on(&state), dec2, "saved before it was sent");
        assert_eq!(daily_summary_tick(&state, at(3), &mut waited).await, None, "once a day");

        // A restart reads the saved day: still once.
        let again = Notifications::load(state.store.dir().to_path_buf(), None);
        assert_eq!(again.settings().daily_summary_sent, dec2);

        // The batch goes out after its window; time is paused only now, as
        // the saves above ran on blocking threads.
        tokio::time::pause();
        let body = tokio::time::timeout(Duration::from_secs(60), rx.recv()).await.unwrap().unwrap();
        assert!(
            body.contains(r#""title":"Daily rewards · Dec 2""#)
                && body.contains(r#""name":"Yesterday","value":"$14.79""#),
            "{body}"
        );
        tokio::time::resume();

        paid(&state, WALLET, &[(1, "9"), (2, "14.79"), (3, "1")]);
        let next = daily_summary_tick(&state, at(4), &mut waited).await.unwrap();
        assert!(next.starts_with("Daily rewards · Dec 3: $1.00 ·"), "{next}");
        assert_eq!(sent_on(&state), NaiveDate::from_ymd_opt(2026, 12, 3));
    }

    /// The summary's APR is on the capital held each day, from the capital
    /// file in the data directory; its return stays on today's balance.
    #[tokio::test]
    async fn the_daily_summary_apr_is_on_the_capital_held() {
        let (_env, state, _rx) = state(&on(), WALLET);
        paid(&state, WALLET, &[(1, "9"), (2, "14.79")]);
        let held = format!(
            r#"{{"wallet":"{WALLET}","days":[{{"day":"2026-12-01","sum":"24000","samples":24}},{{"day":"2026-12-02","sum":"48000","samples":24}}]}}"#
        );
        crate::fsutil::write_private_atomic(&state.store.dir().join(super::super::capital::FILE), held.as_bytes())
            .unwrap();
        let text = daily_summary_tick(&state, at(3), &mut None).await.unwrap();
        // 23.79 / (1,000 + 2,000) x 365 = 289.4%; 14.79 / 4,460 = 0.33%.
        assert!(text.contains(" · 0.33% return on capital (289% 2-day APR) · "), "{text}");
    }

    /// The summary's balance, capital and rank are one wallet's: a wallet
    /// switch (Setup) while the summary reads them never puts the new
    /// wallet's rank next to the old wallet's balance.
    #[tokio::test]
    async fn the_daily_summary_reads_one_wallets_numbers() {
        use std::future::Future as _;
        use std::task::Poll;

        let (_env, state, _rx) = state(&on(), WALLET);
        paid(&state, WALLET, &[(1, "9"), (2, "14.79")]);
        let other = "0x00000000000000000000000000000000000000ef";
        state.caches.lp_rank.put(other, LpRank::Ranked { rank: 1, total: 150_000 });
        super::super::shell::seed_balance(&state, other, dec!(1));
        let mut waited = None;
        let tick = daily_summary_tick(&state, at(3), &mut waited);
        tokio::pin!(tick);
        // The first poll stops at the capital file, read on a blocking thread.
        let first = std::future::poll_fn(|cx| Poll::Ready(tick.as_mut().poll(cx))).await;
        assert!(first.is_pending());
        state.set_wallet_address(Some(other.into()));
        let text = tick.await.unwrap();
        assert!(text.contains(" · 0.33% return on capital ") && text.ends_with(" · rank #5,893 (Top 4%)"), "{text}");
    }

    /// The summary goes to Discord as one embed: its title and a field per
    /// number, the same numbers as the text the tick returns.
    #[tokio::test]
    async fn the_daily_summary_is_sent_as_fields() {
        let (_env, state, mut rx) = state(&on(), WALLET);
        paid(&state, WALLET, &[(1, "9"), (2, "14.79")]);
        let text = daily_summary_tick(&state, at(3), &mut None).await.unwrap();
        assert!(text.starts_with("Daily rewards · Dec 2: $14.79 · "), "{text}");

        tokio::time::pause();
        let body = tokio::time::timeout(Duration::from_secs(60), rx.recv()).await.unwrap().unwrap();
        tokio::time::resume();
        let body: serde_json::Value = serde_json::from_str(&body).unwrap();
        let embeds = body["embeds"].as_array().unwrap();
        assert_eq!(embeds.len(), 1, "{body}");
        let embed = &embeds[0];
        assert_eq!(embed["title"], "Daily rewards · Dec 2");
        assert_eq!(embed["timestamp"], "2026-12-03T08:20:00Z");
        assert!(embed.get("description").is_none(), "no detail: {embed}");
        let fields: Vec<(&str, &str)> = embed["fields"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| (f["name"].as_str().unwrap(), f["value"].as_str().unwrap()))
            .collect();
        assert_eq!(
            fields,
            [
                ("Yesterday", "$14.79"),
                ("Last 7 days", "$23.79"),
                ("Last 30 days", "$23.79"),
                ("Daily return", r"0.33% \(97% 2-day APR\)"),
                ("Balance", "$4,460.00"),
                ("Rank", r"\#5,893 \(Top 4%\)"),
            ]
        );
    }

    #[tokio::test]
    async fn no_daily_summary_when_it_is_off_or_there_is_no_webhook() {
        let off = NotifySettings { global: GlobalToggles { daily_summary: false, ..GlobalToggles::default() }, ..on() };
        for settings in [off, NotifySettings::default()] {
            let (_env, state, _rx) = state(&settings, WALLET);
            paid(&state, WALLET, &[(2, "14.79")]);
            assert_eq!(daily_summary_tick(&state, at(3), &mut None).await, None);
            assert_eq!(sent_on(&state), None);
        }
    }

    /// No balance known (this wallet isn't an address, so none is looked
    /// up): the summary waits one tick for it, then goes out without it.
    #[tokio::test]
    async fn a_missing_balance_waits_one_tick_then_is_left_out() {
        let wallet = "not-an-address";
        let (_env, state, _rx) = state(&on(), wallet);
        paid(&state, wallet, &[(2, "14.79")]);
        let mut waited = None;
        assert_eq!(daily_summary_tick(&state, at(3), &mut waited).await, None);
        assert_eq!(sent_on(&state), None);
        let text = daily_summary_tick(&state, at(3), &mut waited).await.unwrap();
        assert_eq!(
            text,
            "Daily rewards · Dec 2: $14.79 · last 7 days $14.79 · last 30 days $14.79 · rank #5,893 (Top 4%)"
        );
    }

    /// Before yesterday is paid, the tick looks nothing up. The wallet has no
    /// cached rank, so a lookup would start a refresh task; the test ends
    /// without yielding to it, so it never reaches the network.
    #[tokio::test]
    async fn no_balance_or_rank_lookup_before_the_payout_lands() {
        let wallet = "no-rank-yet";
        let (_env, state, _rx) = state(&on(), WALLET);
        state.set_wallet_address(Some(wallet.into()));
        paid(&state, wallet, &[(1, "9")]);
        let tasks = || tokio::runtime::Handle::current().metrics().num_alive_tasks();
        let before = tasks();
        assert_eq!(daily_summary_tick(&state, at(3), &mut None).await, None, "Dec 2 not paid yet");
        assert_eq!(tasks(), before, "no refresh started");
    }

    #[test]
    fn toggles_set_known_markets_only_and_drop_ones_all_off() {
        let mut settings = NotifySettings::default();
        settings.set_market("0xold", MarketToggles { fills: true, ..MarketToggles::default() });
        settings.set_market("0xkept", MarketToggles { orders: true, ..MarketToggles::default() });
        let farmed: HashSet<String> = ["0xabc".to_string()].into();
        let form: HashMap<String, String> = [
            ("csrf", "x"),
            ("engine", "on"),
            ("m:0", "0xABC"),
            ("fills:0", "on"),
            ("errors:0", "on"),
            ("m:1", "0xold"),
            ("m:2", "0xunknown"),
            ("fills:2", "on"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
        Toggles::parse(&form).unwrap().apply(&mut settings, &farmed);
        assert_eq!(settings.global, GlobalToggles { connection: false, engine: true, daily_summary: false });
        assert_eq!(settings.markets.len(), 2, "{:?}", settings.markets);
        assert_eq!(settings.markets["0xabc"], MarketToggles { fills: true, errors: true, ..MarketToggles::default() });
        assert!(settings.markets["0xkept"].orders, "a market not in the form is left as it was");
    }

    #[test]
    fn test_results_read_in_plain_words() {
        let cases = [
            (Ok(PostResult::Ok), Ok("Sent. Check your channel.")),
            (Ok(PostResult::Rejected(404)), Err("Discord said 404: the webhook was deleted.")),
            (Ok(PostResult::Failed("timed out".into())), Err("Couldn't reach Discord: timed out.")),
            (Ok(PostResult::Failed("Discord request timed out".into())), Err("Couldn't reach Discord: timed out.")),
            (
                Ok(PostResult::Failed("Discord network request failed".into())),
                Err("Couldn't reach Discord: network request failed."),
            ),
            (Err(TestRefused::TooSoon), Err("Wait a few seconds before sending another test.")),
        ];
        for (result, want) in cases {
            assert_eq!(test_outcome(result), want.map(String::from).map_err(String::from));
        }
    }

    #[test]
    fn a_rejected_webhook_says_to_replace_it() {
        let line = status_line(Some(NotifierStatus::WebhookRejected(404)));
        assert_eq!((line.tone, line.text.as_str()), ("bad", "Discord rejected the webhook (404): replace it."));
        assert_eq!(status_line(Some(NotifierStatus::Ok)).text, "OK");
    }
}

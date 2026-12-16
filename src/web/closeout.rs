//! Closing out resolved positions from the Positions tab: the confirm dialog (a dry run that sends nothing), the
//! run, and the status poller. Only position ids come from the browser: `redeem::job` re-plans from fresh Data API
//! and on-chain reads each time, and the run only goes ahead if that plan is the one the dialog showed.

use std::cmp::Ordering;
use std::future::Future;
use std::str::FromStr as _;
use std::sync::Arc;

use alloy::primitives::{Address, B256, U256};
use askama::Template;
use axum::extract::{Query, State};
use axum::http::{HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Form;
use polymarket_client_sdk_v2::clob::types::SignatureType;
use rust_decimal::Decimal;
use serde::Deserialize;
use tower_sessions::Session;
use uuid::Uuid;

use crate::redeem::builder_key::KeyStatus;
use crate::redeem::job::{self, BatchState, Check, DryRun, JobRecord, JobStatus, RedeemCtx, Started};
use crate::redeem::plan::{PlannedCall, Selection};
use crate::redeem::{self, CloseoutWallet, RedeemError, Refusal, ROUTER};
use crate::rewards::market_data;
use crate::types::EnginePhase;

use super::auth::{csrf_token, verify_csrf};
use super::dashboard::{usd, with_result_toast, ResultTone};
use super::shell::render;
use super::state::WebState;

const INVALID_SESSION: &str = "Invalid session — reload the page.";
/// A run posted without one readable plan digest.
const UNREADABLE_DIGEST: &str = "That check can't be read. Check again.";
/// The run's own task ended without an answer (it panicked).
const START_STOPPED: &str =
    "The close-out stopped before it could say whether it started. Reload the page before trying again.";
/// An unverified builder's relayer transactions per day (Polymarket's limit; one batch is one transaction).
const DAILY_RELAYER_TRANSACTIONS: usize = 100;
/// How long a signed batch stays valid, for the dialog's wording. Mirrors `BATCH_LIFETIME_SECS` in
/// `redeem/job.rs` (private there): change both together.
const BATCH_VALID_MINUTES: u64 = 10;
/// pUSD and V2 position amounts have 6 decimals.
const BASE_UNIT_DECIMALS: u32 = 6;
/// Base units in 0.01 share: an amount that isn't a multiple of it would round away a remainder at 2 places.
const CENT_OF_A_SHARE: u64 = 10_000;
/// The toast body the poller carries is the browser's; keep it short.
const MAX_EVENT_TEXT: usize = 200;
/// A finished job that confirmed nothing and failed nothing: its batches' fate isn't known.
const OUTCOME_UNKNOWN: &str = "Close-out outcome unknown";
const OUTCOME_UNKNOWN_BODY: &str = "Check polymarket.com before trying again.";
/// A job left running while the bot is stopped: only a running bot can finish it.
const PAUSED: &str = "Close-out paused: start the bot to finish it.";

/// The poller's query: the job it watches and the toast body, both from the run's answer.
#[derive(Deserialize)]
pub struct StatusQuery {
    pub job: Option<String>,
    pub event: Option<String>,
}

// ── handlers ───────────────────────────────────────────────────────────────

/// POST /positions/closeout/preview: `csrf`, `pos` repeated. The dialog body: the dry run for those ids.
pub async fn preview(
    State(state): State<WebState>,
    session: Session,
    Form(pairs): Form<Vec<(String, String)>>,
) -> Response {
    preview_with(&session, pairs, move |selection| async move {
        let ctx = redeem_ctx(&state).await?;
        job::dry_run(&ctx, &selection).await
    })
    .await
}

async fn preview_with<F, Fut>(session: &Session, pairs: Vec<(String, String)>, dry_run: F) -> Response
where
    F: FnOnce(Selection) -> Fut,
    Fut: Future<Output = Result<DryRun, RedeemError>>,
{
    let fields = Fields::read(pairs);
    if !fields.csrf_ok(session).await {
        return failed(StatusCode::FORBIDDEN, INVALID_SESSION.into(), None);
    }
    let csrf = csrf_token(session).await;
    let selection = match Selection::parse(&fields.pos) {
        Ok(selection) => selection,
        Err(e) => return failed(StatusCode::BAD_REQUEST, e.to_string(), None),
    };
    let retry = Retry { csrf: csrf.clone(), ids: id_strings(&selection) };
    match dry_run(selection).await {
        Ok(dry) => render(&plan_dialog(csrf, &dry)).into_response(),
        Err(e) => failed(StatusCode::OK, e.to_string(), Some(retry)),
    }
}

/// POST /positions/closeout/run: `csrf`, `pos` repeated, `digest`. Starts the job if a fresh plan has the digest the
/// dialog showed; answers with the poller, into `#closeout-status`.
pub async fn run(
    State(state): State<WebState>,
    session: Session,
    Form(pairs): Form<Vec<(String, String)>>,
) -> Response {
    run_with(&session, pairs, move |selection, digest| async move {
        let ctx = redeem_ctx(&state).await.map_err(|e| e.to_string())?;
        // Its own task, so a tab closed while it re-plans or creates the builder key can't stop it halfway.
        match tokio::spawn(job::start(ctx, selection, digest)).await {
            Ok(started) => started.map_err(|e| e.to_string()),
            Err(e) => {
                tracing::error!("Close-out start stopped: {e}");
                Err(START_STOPPED.into())
            }
        }
    })
    .await
}

async fn run_with<F, Fut>(session: &Session, pairs: Vec<(String, String)>, start: F) -> Response
where
    F: FnOnce(Selection, B256) -> Fut,
    Fut: Future<Output = Result<Started, String>>,
{
    let fields = Fields::read(pairs);
    if !fields.csrf_ok(session).await {
        return failed(StatusCode::FORBIDDEN, INVALID_SESSION.into(), None);
    }
    let csrf = csrf_token(session).await;
    let selection = match Selection::parse(&fields.pos) {
        Ok(selection) => selection,
        Err(e) => return failed(StatusCode::BAD_REQUEST, e.to_string(), None),
    };
    let retry = Retry { csrf, ids: id_strings(&selection) };
    let Some(digest) = fields.digest() else {
        return failed(StatusCode::BAD_REQUEST, UNREADABLE_DIGEST.into(), Some(retry));
    };
    match start(selection, digest).await {
        Ok(started) => started_response(&started),
        Err(message) => failed(StatusCode::OK, message, Some(retry)),
    }
}

/// GET /positions/closeout/status?job=&event=: the poller while a job runs; the result toast for the poller that
/// sees it finish.
pub async fn status(State(state): State<WebState>, Query(q): Query<StatusQuery>) -> Response {
    let wallet = state.wallet_address();
    let read = job::status(state.store.dir()).await;
    // Only a running bot can find out what became of a job a restart interrupted.
    status_with(read, wallet.as_deref(), &q, || async {
        let ctx = redeem_ctx(&state).await?;
        job::resume_if_needed(ctx).await
    })
    .await
}

/// Whether `job` is the configured `wallet`'s. A record of another wallet says nothing about this one's rows.
pub(super) fn is_wallets(job: &JobRecord, wallet: Option<&str>) -> bool {
    wallet.and_then(|w| Address::from_str(w).ok()) == Some(job.wallet)
}

/// What a close-out needs from the running bot. The engine lock is read once and let go before any await.
async fn redeem_ctx(state: &WebState) -> Result<RedeemCtx, RedeemError> {
    let (running, tracked_conditions) = {
        let s = state.engine.read().await;
        (s.engine_phase == EnginePhase::Running, s.configs.iter().map(|c| c.condition_id.clone()).collect())
    };
    if !running {
        return Err(RedeemError::EngineNotRunning);
    }
    let (executor, _) = state.engine_handle.get().await.ok_or(RedeemError::EngineNotRunning)?;
    Ok(RedeemCtx { executor, store: Arc::clone(&state.store), rpc: state.polygon_rpc_url.clone(), tracked_conditions })
}

/// What kind of wallet the configured one is, from how the running engine signs its orders, when that proves it
/// ([`redeem::verified_kind`]). `None` until the engine has signed in for this wallet, or when its kind isn't proven.
/// No network read.
pub(super) async fn signed_in_kind(state: &WebState) -> Option<SignatureType> {
    let configured = state.wallet_address().and_then(|w| Address::from_str(&w).ok())?;
    let (executor, _) = state.engine_handle.get().await?;
    if executor.wallet() != configured {
        return None;
    }
    redeem::verified_kind(executor.signature_type(), configured, executor.signer.address())
}

/// The posted fields. Everything but `pos` must come once.
struct Fields {
    csrf: Vec<String>,
    pos: Vec<String>,
    digest: Vec<String>,
}

impl Fields {
    fn read(pairs: Vec<(String, String)>) -> Self {
        let mut fields = Self { csrf: Vec::new(), pos: Vec::new(), digest: Vec::new() };
        for (key, value) in pairs {
            match key.as_str() {
                "csrf" => fields.csrf.push(value),
                "pos" => fields.pos.push(value),
                "digest" => fields.digest.push(value),
                _ => {}
            }
        }
        fields
    }

    async fn csrf_ok(&self, session: &Session) -> bool {
        match self.csrf.as_slice() {
            [token] => verify_csrf(session, token).await,
            _ => false,
        }
    }

    fn digest(&self) -> Option<B256> {
        match self.digest.as_slice() {
            [digest] => B256::from_str(digest).ok(),
            _ => None,
        }
    }
}

fn id_strings(selection: &Selection) -> Vec<String> {
    selection.ids().iter().map(ToString::to_string).collect()
}

// ── the dialog ─────────────────────────────────────────────────────────────

#[derive(Template)]
#[template(path = "_closeout_dialog.html")]
pub(super) struct DialogTemplate {
    view: DialogView,
}

enum DialogView {
    Plan(Box<PlanView>),
    /// The dry run refused the wallet itself (`RedeemError::UnsupportedWallet`): there is no plan to show.
    WrongWallet(WrongWallet),
    Failed(Failure),
}

/// Why this wallet can't close out, and the wallet check that says so.
struct WrongWallet {
    message: String,
    checks: Vec<CheckRow>,
}

/// No dry run to show: why, and (when it may help) the ids to check again.
struct Failure {
    message: String,
    retry: Option<Retry>,
}

struct Retry {
    csrf: String,
    ids: Vec<String>,
}

struct PlanView {
    csrf: String,
    /// The plan's ids, not the posted ones: refused rows are not posted again.
    ids: Vec<String>,
    digest: String,
    title: String,
    subtitle: String,
    groups: Vec<ListGroup>,
    /// More than one event: each gets a group row.
    grouped: bool,
    total: String,
    note: String,
    /// "<bucket> · <outcome>: <why>".
    refused: Vec<String>,
    checks: Vec<CheckRow>,
    checks_ok: bool,
    summary: String,
    action: Action,
    /// Offer "Check again" next to a blocking message (there is a plan to check).
    recheck: bool,
}

struct ListGroup {
    title: String,
    rows: Vec<ListRow>,
}

struct ListRow {
    bucket: String,
    outcome: String,
    shares: String,
    receive: String,
    tone: &'static str,
}

struct CheckRow {
    name: String,
    detail: String,
    /// " ✓", " ✗" or nothing.
    mark: &'static str,
    /// The `.kv-row` tone: "ok", "bad" or nothing.
    tone: &'static str,
}

enum Action {
    /// The blue button's label.
    Confirm(String),
    /// Why there is no blue button.
    Blocked(String),
}

/// The dialog's error state: `message`, Cancel, and "Check again" when `retry` is given.
fn failed(status: StatusCode, message: String, retry: Option<Retry>) -> Response {
    let view = DialogView::Failed(Failure { message, retry });
    (status, render(&DialogTemplate { view })).into_response()
}

/// The dialog for a dry run (B-design.md "Confirm dialog").
fn plan_dialog(csrf: String, dry: &DryRun) -> DialogTemplate {
    if let Some(refused @ RedeemError::UnsupportedWallet(_)) = &dry.blocking {
        let view = WrongWallet { message: refused.to_string(), checks: dry.checks.iter().map(check_row).collect() };
        return DialogTemplate { view: DialogView::WrongWallet(view) };
    }
    let calls = &dry.plan.calls;
    let n = calls.len();
    let events = event_titles(calls.iter());
    let digest = dry.digest.to_string();
    let batches = dry.plan.batches().count();
    let creates_key = dry.builder_key == KeyStatus::WillCreate;
    let first_failed = dry.checks.iter().find(|c| !c.ok);
    let action = match (&dry.blocking, n) {
        (Some(blocking), _) => Action::Blocked(blocking.to_string()),
        (None, 0) => Action::Blocked("Nothing to close.".into()),
        (None, _) => Action::Confirm(format!("Close out {n}")),
    };
    let key_note =
        if creates_key { " The first time, the bot creates a Polymarket builder key for this account." } else { "" };
    let view = PlanView {
        csrf,
        ids: calls.iter().map(|c| c.position.to_string()).collect(),
        title: match n {
            0 => "Nothing to close out".into(),
            1 => "Close out 1 position?".into(),
            _ => format!("Close out {n} positions?"),
        },
        subtitle: match events.as_slice() {
            [] => String::new(),
            [one] => (*one).to_owned(),
            many => format!("From {} events", many.len()),
        },
        grouped: events.len() > 1,
        groups: list_groups(calls),
        total: pusd(dry.plan.total_payout()),
        note: format!(
            "Sent gasless through Polymarket's relayer in {batches} {}. Losing positions pay $0 and are removed from \
             your list.{key_note}",
            if batches == 1 { "batch" } else { "batches" }
        ),
        refused: dry.plan.refused.iter().map(|r| format!("{}: {}", r.label, r.reason)).collect(),
        checks: check_rows(dry),
        checks_ok: first_failed.is_none(),
        summary: match first_failed {
            None => format!("Checks passed · plan {}", short_hex(&digest, 4)),
            Some(check) => format!("{} check failed · plan {}", check.name, short_hex(&digest, 4)),
        },
        digest,
        recheck: n > 0,
        action,
    };
    DialogTemplate { view: DialogView::Plan(Box::new(view)) }
}

/// Distinct event titles, in order.
fn event_titles<'a>(calls: impl Iterator<Item = &'a PlannedCall>) -> Vec<&'a str> {
    let mut titles: Vec<&str> = Vec::new();
    for call in calls {
        if !titles.contains(&call.event_title.as_str()) {
            titles.push(&call.event_title);
        }
    }
    titles
}

/// Winners first, then by event, then by bucket in its natural order ("<20", "20-39", … "580+"); one group per
/// event, in that order.
fn list_groups(calls: &[PlannedCall]) -> Vec<ListGroup> {
    let mut sorted: Vec<&PlannedCall> = calls.iter().collect();
    sorted.sort_by(|a, b| {
        (a.payout.is_zero(), &a.event_title)
            .cmp(&(b.payout.is_zero(), &b.event_title))
            .then_with(|| natural_cmp(&a.bucket, &b.bucket))
            .then_with(|| a.outcome.cmp(&b.outcome))
    });
    event_titles(sorted.iter().copied())
        .into_iter()
        .map(|title| ListGroup {
            title: title.to_owned(),
            rows: sorted.iter().filter(|c| c.event_title == title).map(|c| list_row(c)).collect(),
        })
        .collect()
}

fn list_row(call: &PlannedCall) -> ListRow {
    ListRow {
        bucket: call.bucket.clone(),
        outcome: call.outcome.clone(),
        shares: shares(call.amount),
        receive: pusd(call.payout),
        tone: if call.payout.is_zero() { "faint" } else { "pos" },
    }
}

/// The dry run's checks, then what the plan will do.
fn check_rows(dry: &DryRun) -> Vec<CheckRow> {
    let mut rows: Vec<CheckRow> = dry.checks.iter().map(check_row).collect();
    let info = |name: &str, detail: String| CheckRow { name: name.into(), detail, mark: "", tone: "" };
    let calls = dry.plan.calls.len();
    let unsimulated = dry.plan.refused.iter().filter(|r| matches!(r.reason, Refusal::SimulationFailed(_))).count();
    if calls + unsimulated > 0 {
        rows.push(info("Simulated", format!("{calls} of {} calls ok", calls + unsimulated)));
    }
    let payout = base_units(dry.plan.total_payout());
    let after = payout.and_then(|p| dry.pusd_balance.checked_add(p));
    rows.push(info(
        "pUSD",
        match (after, payout) {
            (Some(after), Some(payout)) => {
                format!("{} now → {} after (+{})", usd(dry.pusd_balance), usd(after), usd(payout))
            }
            _ => format!("{} now", usd(dry.pusd_balance)),
        },
    ));
    if calls > 0 {
        let sizes: Vec<String> = dry.plan.batches().map(|b| b.len().to_string()).collect();
        let batches = sizes.len();
        rows.push(info(
            "Gas",
            format!("paid by Polymarket. Uses {batches} of {DAILY_RELAYER_TRANSACTIONS} daily relayer transactions."),
        ));
        let each = match dry.kind() {
            CloseoutWallet::DepositWallet => format!("each valid for {BATCH_VALID_MINUTES} minutes"),
            CloseoutWallet::Safe => "each one Safe transaction".to_owned(),
            CloseoutWallet::Proxy => "each one relayed Proxy wallet transaction".to_owned(),
        };
        rows.push(info("Batches", format!("{batches} ({}), one at a time, {each}", sizes.join(" + "))));
        rows.push(info(
            "Each call",
            format!(
                "Router {} redeem(conditionId, outcome, amount), amount = the on-chain balance above",
                short_hex(&ROUTER.to_string(), 2)
            ),
        ));
        rows.push(info("Payouts", "go to this wallet only; there is no recipient field".into()));
    }
    rows
}

fn check_row(check: &Check) -> CheckRow {
    CheckRow {
        name: check.name.into(),
        detail: check.detail.clone(),
        mark: if check.ok { " ✓" } else { " ✗" },
        tone: if check.ok { "ok" } else { "bad" },
    }
}

/// The first and last `bytes` bytes of a 0x-prefixed hex string: "0x1212…2600" for 2.
fn short_hex(hex: &str, bytes: usize) -> String {
    let digits = bytes.saturating_mul(2);
    let head_end = digits.saturating_add(2);
    match (hex.get(..head_end), hex.get(hex.len().saturating_sub(digits)..)) {
        (Some(head), Some(tail)) if hex.len() > head_end.saturating_add(digits) => format!("{head}…{tail}"),
        _ => hex.to_owned(),
    }
}

/// Base units (6 decimals) as a `Decimal`, exactly; `None` past what a `Decimal` holds.
fn base_units(amount: U256) -> Option<Decimal> {
    let units = i128::try_from(amount).ok()?;
    Decimal::try_from_i128_with_scale(units, BASE_UNIT_DECIMALS).ok()
}

/// pUSD base units as dollars.
fn pusd(amount: U256) -> String {
    base_units(amount).map_or_else(|| format!("{amount} base units of pUSD"), usd)
}

/// Shares at 2 places, as the table shows them, or at 6 when that would hide a remainder.
fn shares(amount: U256) -> String {
    match base_units(amount) {
        Some(d) if (amount % U256::from(CENT_OF_A_SHARE)).is_zero() => market_data::fmt_shares(d),
        Some(d) => format!("{d:.6}"),
        None => format!("{amount} base units"),
    }
}

/// Text before numbers, numbers by value: "<20" < "20-39" < "100-119" < "580+".
fn natural_cmp(a: &str, b: &str) -> Ordering {
    natural_key(a).cmp(&natural_key(b))
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum Chunk<'a> {
    Text(&'a str),
    /// Digits without leading zeros, compared by length first: any length, no overflow.
    Number(usize, &'a str),
}

fn natural_key(s: &str) -> Vec<Chunk<'_>> {
    let mut chunks = Vec::new();
    let mut rest = s;
    while let Some(first) = rest.chars().next() {
        let digits = first.is_ascii_digit();
        let end = rest.find(|c: char| c.is_ascii_digit() != digits).unwrap_or(rest.len());
        let (chunk, tail) = rest.split_at(end);
        chunks.push(if digits {
            let number = chunk.trim_start_matches('0');
            Chunk::Number(number.len(), number)
        } else {
            Chunk::Text(chunk)
        });
        rest = tail;
    }
    chunks
}

// ── the poller ─────────────────────────────────────────────────────────────

#[derive(Template)]
#[template(path = "_closeout_status.html")]
struct StatusTemplate {
    view: StatusView,
}

enum StatusView {
    /// No job file.
    Empty,
    /// Polls every 2 s.
    Running(Poll),
    /// Polls no more.
    Finished,
    /// Polls no more, and says why (another wallet's job, the bot stopped).
    Note(String),
    /// The job file can't be read, or the interrupted job can't be resumed.
    Failed(String),
}

struct Poll {
    /// Positions in the job.
    count: usize,
    /// The `hx-vals` JSON: the job id, and the toast body when known.
    vals: String,
}

fn running_view(count: usize, job: Uuid, event: Option<&str>) -> StatusView {
    let mut vals = serde_json::json!({ "job": job.to_string() });
    if let Some(event) = event {
        vals["event"] = event.into();
    }
    StatusView::Running(Poll { count, vals: vals.to_string() })
}

/// The run's answer: the poller, put into `#closeout-status`, and a table refresh.
fn started_response(started: &Started) -> Response {
    let event = match started.event_titles.as_slice() {
        [] => String::new(),
        [one] => one.clone(),
        many => format!("{} events", many.len()),
    };
    let view = running_view(started.calls, started.job_id, Some(&event));
    let mut resp = render(&StatusTemplate { view }).into_response();
    let headers = resp.headers_mut();
    headers.insert("HX-Trigger", HeaderValue::from_static("pf:positions-refresh"));
    headers.insert("HX-Retarget", HeaderValue::from_static("#closeout-status"));
    headers.insert("HX-Reswap", HeaderValue::from_static("innerHTML"));
    resp
}

/// The status fragment for the job file as `read`, with the configured `wallet`. `resume` finishes a job a restart
/// interrupted; it fails with [`RedeemError::EngineNotRunning`] while the bot is stopped.
async fn status_with<R, Fut>(
    read: Result<Option<JobRecord>, RedeemError>,
    wallet: Option<&str>,
    q: &StatusQuery,
    resume: R,
) -> Response
where
    R: FnOnce() -> Fut,
    Fut: Future<Output = Result<(), RedeemError>>,
{
    let fragment = |view| render(&StatusTemplate { view }).into_response();
    let job = match read {
        Ok(Some(job)) => job,
        Ok(None) => return fragment(StatusView::Empty),
        Err(e) => return fragment(StatusView::Failed(e.to_string())),
    };
    let running = job.status == JobStatus::Running;
    if !is_wallets(&job, wallet) {
        return fragment(if running {
            StatusView::Note(format!(
                "An unfinished close-out of another wallet ({}) is in data/closeout.json. Switch back to that \
                 wallet to finish it.",
                short_hex(&job.wallet.to_string(), 2)
            ))
        } else {
            StatusView::Empty
        });
    }
    // Only the poller that watched this job toasts, with the label its run gave it; anything else gets neither.
    let watched = q.job.as_deref().and_then(|id| Uuid::parse_str(id).ok()) == Some(job.job_id);
    let event = q.event.as_deref().filter(|_| watched).map(|e| e.chars().take(MAX_EVENT_TEXT).collect::<String>());
    if running {
        return match resume().await {
            Ok(()) => {
                let count = job.batches.iter().map(|b| b.calls.len()).sum();
                fragment(running_view(count, job.job_id, event.as_deref()))
            }
            Err(RedeemError::EngineNotRunning) => fragment(StatusView::Note(PAUSED.into())),
            Err(e) => fragment(StatusView::Failed(e.to_string())),
        };
    }
    let resp = fragment(StatusView::Finished);
    if !watched {
        return resp;
    }
    let (title, body, tone) = result_toast(&job, event.as_deref().unwrap_or_default());
    let mut resp = with_result_toast(resp, &title, &body, tone);
    // Its own header, as the toast holds HX-Trigger; after the poller is swapped out, htmx fires it on the body.
    resp.headers_mut().insert("HX-Trigger-After-Settle", HeaderValue::from_static("pf:positions-refresh"));
    resp
}

/// No batch confirmed or failed, and at least one expired or ended unknown: nobody knows what it did.
fn unknown_only(job: &JobRecord) -> bool {
    let any = |states: &[BatchState]| job.batches.iter().any(|b| states.contains(&b.state));
    !any(&[BatchState::Confirmed, BatchState::Failed]) && any(&[BatchState::Unknown, BatchState::Expired])
}

/// The finished job's toast: title, body and tone.
fn result_toast(job: &JobRecord, event: &str) -> (String, String, ResultTone) {
    let s = job::summary(job);
    let received = pusd(s.received);
    let failure = s.first_failure.unwrap_or_default();
    if s.closed > 0 && s.closed == s.total {
        let noun = if s.closed == 1 { "position" } else { "positions" };
        (format!("Closed {} {noun} · received {received}", s.closed), event.to_owned(), ResultTone::Pos)
    } else if s.closed == 0 && unknown_only(job) {
        (OUTCOME_UNKNOWN.into(), OUTCOME_UNKNOWN_BODY.into(), ResultTone::Caution)
    } else if s.closed > 0 {
        let not_closed = s.total.saturating_sub(s.closed);
        (
            format!("Closed {} of {} · received {received}", s.closed, s.total),
            format!("{not_closed} not closed: {failure}"),
            ResultTone::Caution,
        )
    } else {
        ("Close-out failed".into(), failure, ResultTone::Caution)
    }
}

/// Rows, plans and job files shared by the close-out and Positions table tests.
#[cfg(test)]
pub(super) mod fixtures {
    use alloy::primitives::{Address, B256, U256};
    use chrono::{TimeZone as _, Utc};
    use rust_decimal::Decimal;
    use uuid::Uuid;

    use crate::redeem::builder_key::KeyStatus;
    use crate::redeem::job::{BatchRecord, BatchState, CallRecord, Check, DryRun, JobRecord, JobStatus};
    use crate::redeem::plan::{self, Plan, PlannedCall, PositionId};
    use crate::redeem::ROUTER;
    use crate::rewards::portfolio::{Position, PositionMetadata};

    pub const EVENT: &str = "Elon Musk # tweets December 8 - December 15, 2026?";
    pub const WALLET: Address = Address::repeat_byte(0x33);
    pub const SIGNER: Address = Address::repeat_byte(0x44);
    pub const JOB_ID: Uuid = Uuid::from_u128(0x8c0d_3c9e_0000_4000_8000_0000_0000_0001);

    /// A neg-risk V2 position id: module 2, condition byte `n`, outcome `outcome`.
    pub fn v2_id(n: u8, outcome: u8) -> PositionId {
        let mut bytes = [0u8; 32];
        bytes[0] = 2;
        bytes[1] = n;
        bytes[31] = outcome;
        PositionId::parse(&U256::from_be_bytes(bytes).to_string()).unwrap()
    }

    /// The `n`th bucket of the tweet-count event: "<20", "20-39", … "560+".
    pub fn bucket(n: u8) -> String {
        let low = u32::from(n) * 20;
        match n {
            0 => "<20".into(),
            28 => format!("{low}+"),
            _ => format!("{low}-{}", low + 19),
        }
    }

    /// A resolved V2 row the close-out accepts, worth `value`.
    pub fn v2_row(n: u8, event: &str, value: Decimal) -> Position {
        let id = v2_id(n, 0);
        let mut row: Position = serde_json::from_value(serde_json::json!({})).unwrap();
        row.token_id = id.to_string();
        row.condition_id = format!("0x{}00", hex::encode(id.condition()));
        row.title = format!("Will Elon post {} tweets?", bucket(n));
        row.group_item_title = bucket(n);
        row.event_slug = event.to_lowercase().replace(' ', "-");
        row.event_title = event.into();
        row.outcome = "Yes".into();
        row.outcome_index = Some(0);
        row.metadata = PositionMetadata { module: "neg_risk".into(), module_id: Some(2) };
        row.redeemable = true;
        row.status = "REDEEMABLE".into();
        row.current_size = Decimal::TEN;
        row.current_value = value;
        row
    }

    pub fn planned(n: u8, payout: U256) -> PlannedCall {
        let position = v2_id(n, 0);
        let amount = U256::from(10_000_000u64);
        PlannedCall {
            position,
            condition: position.condition(),
            outcome_index: 0,
            amount,
            payout,
            label: format!("{} · Yes", bucket(n)),
            bucket: bucket(n),
            outcome: "Yes".into(),
            event_title: EVENT.into(),
            target: ROUTER,
            data: plan::redeem_calldata(position.condition(), 0, amount),
        }
    }

    /// The test wallet's case: 29 losing rows of one event, no builder key yet.
    pub fn dry_run(rows: u8) -> DryRun {
        let plan =
            Plan { wallet: WALLET, calls: (0..rows).map(|n| planned(n, U256::ZERO)).collect(), refused: Vec::new() };
        let check = |name, detail: &str| Check { name, ok: true, detail: detail.into() };
        DryRun {
            wallet: WALLET,
            signer: SIGNER,
            selected: usize::from(rows),
            checks: vec![
                check("Wallet", "0x3333…3333 · Deposit Wallet"),
                check("Owner", "this bot's signer 0x4444…4444"),
                check("Paused", "no"),
                check("Wallet nonce", "on-chain 7"),
                check("Approval", "Polymarket Router may move this wallet's V2 positions"),
                check("Builder key", "none stored, one is created when you confirm"),
            ],
            digest: plan.digest(),
            plan,
            pusd_balance: Decimal::new(1007, 2),
            builder_key: KeyStatus::WillCreate,
            blocking: None,
        }
    }

    fn call(n: u8, payout: U256) -> CallRecord {
        let p = planned(n, payout);
        CallRecord {
            position_id: p.position,
            condition_id: B256::right_padding_from(p.condition.as_slice()),
            outcome_index: 0,
            amount: p.amount,
            payout,
            target: ROUTER,
            data: p.data,
            label: p.label,
        }
    }

    /// A job over rows `0..rows` in batches of 15, each batch in the given state; `error` on failed ones. Shaped as
    /// the bot writes it, or `job::status` refuses it: begun in the past, each signed batch valid for 10 minutes from
    /// its signing, a submitted one with its relayer id.
    pub fn job(status: JobStatus, states: &[BatchState], rows: u8, payout: U256) -> JobRecord {
        let created_at = Utc.with_ymd_and_hms(2026, 12, 1, 10, 0, 0).unwrap();
        let signed_at = |index: usize| u64::try_from(created_at.timestamp()).unwrap() + 60 * index as u64;
        let ids: Vec<u8> = (0..rows).collect();
        let batches = ids
            .chunks(15)
            .zip(states)
            .enumerate()
            .map(|(index, (ns, &state))| BatchRecord {
                index,
                nonce: (state != BatchState::Planned).then(|| U256::from(7 + index)),
                deadline: (state != BatchState::Planned).then(|| signed_at(index) + 600),
                calls: ns.iter().map(|&n| call(n, payout)).collect(),
                state,
                relayer_transaction_id: (state == BatchState::Submitted).then(|| format!("019b-test-{index}")),
                tx_hash: None,
                error: (state == BatchState::Failed)
                    .then(|| format!("Batch {} failed (STATE_FAILED): reverted", index + 1)),
                submitted_at: None,
                finished_at: None,
            })
            .collect();
        JobRecord {
            version: 1,
            job_id: JOB_ID,
            wallet: WALLET,
            signer: SIGNER,
            plan_digest: B256::repeat_byte(0x5e),
            created_at,
            status,
            batches,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    use alloy::primitives::U256;
    use axum::body::Body;
    use axum::http::{header, HeaderMap, Request, StatusCode};
    use tower::ServiceExt;
    use uuid::Uuid;

    use super::fixtures::{self, EVENT, JOB_ID};
    use super::*;
    use crate::creds::CredentialStore;
    use crate::redeem::job::{BatchState, JobStatus};
    use crate::redeem::plan::RefusedRow;
    use crate::redeem::{Refusal, MAX_SELECTED};

    /// A data directory removed when the test ends.
    struct TempDir(std::path::PathBuf);
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// A signed-in dashboard over a fresh data directory, the engine not running.
    struct App {
        state: WebState,
        cookie: String,
        csrf: String,
        _dir: TempDir,
    }

    async fn app() -> App {
        let dir = TempDir(std::env::temp_dir().join(format!("pf-closeout-{}", Uuid::new_v4())));
        let store = CredentialStore::open(dir.0.join("data")).unwrap();
        store.set_password("test-password-123").unwrap();
        let engine = Arc::new(tokio::sync::RwLock::new(crate::engine::ws_manager::AppState::new(dir.0.join("m.json"))));
        let state = WebState::new(Arc::new(store), engine);
        state.set_wallet_address(Some(fixtures::WALLET.to_string()));
        let session = Session::new(None, Arc::new(state.sessions.clone()), None);
        crate::web::auth::begin_session(&session, &state).await;
        let csrf = crate::web::auth::csrf_token(&session).await;
        session.save().await.unwrap();
        let cookie = format!("polyfarmer_session={}", session.id().unwrap());
        App { state, cookie, csrf, _dir: dir }
    }

    impl App {
        async fn send(&self, request: Request<Body>) -> (StatusCode, HeaderMap, String) {
            let response = crate::web::router(self.state.clone()).oneshot(request).await.unwrap();
            let (status, headers) = (response.status(), response.headers().clone());
            let body = axum::body::to_bytes(response.into_body(), 1 << 20).await.unwrap();
            (status, headers, String::from_utf8(body.to_vec()).unwrap())
        }

        async fn post(&self, path: &str, body: String) -> (StatusCode, HeaderMap, String) {
            let request = Request::post(path)
                .header(header::COOKIE, &self.cookie)
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .header("HX-Request", "true")
                .body(Body::from(body))
                .unwrap();
            self.send(request).await
        }

        async fn get(&self, path: &str) -> (StatusCode, HeaderMap, String) {
            let request = Request::get(path).header(header::COOKIE, &self.cookie).body(Body::empty()).unwrap();
            self.send(request).await
        }

        fn job_file(&self) -> std::path::PathBuf {
            self.state.store.dir().join("closeout.json")
        }

        fn write_job(&self, job: &JobRecord) {
            std::fs::write(self.job_file(), serde_json::to_vec_pretty(job).unwrap()).unwrap();
        }
    }

    fn ids(n: usize) -> String {
        (0..n)
            .map(|i| format!("&pos={}", fixtures::v2_id(u8::try_from(i % 256).unwrap(), u8::from(i >= 256))))
            .collect()
    }

    fn many_ids(n: usize) -> String {
        (1..=n).map(|i| format!("&pos={i}")).collect()
    }

    /// A session with a CSRF token, for the handlers' seams.
    async fn session() -> (Session, String) {
        let a = app().await;
        let session = Session::new(None, Arc::new(a.state.sessions.clone()), None);
        let csrf = crate::web::auth::csrf_token(&session).await;
        (session, csrf)
    }

    /// A form body's fields (the tests' values need no decoding).
    fn pairs(body: &str) -> Vec<(String, String)> {
        body.split('&')
            .filter(|kv| !kv.is_empty())
            .map(|kv| {
                let (k, v) = kv.split_once('=').unwrap_or((kv, ""));
                (k.to_owned(), v.to_owned())
            })
            .collect()
    }

    async fn text(response: Response) -> (StatusCode, HeaderMap, String) {
        let (status, headers) = (response.status(), response.headers().clone());
        let body = axum::body::to_bytes(response.into_body(), 1 << 20).await.unwrap();
        (status, headers, String::from_utf8(body.to_vec()).unwrap())
    }

    fn pf_result(headers: &HeaderMap) -> Option<serde_json::Value> {
        let trigger: serde_json::Value = serde_json::from_str(headers.get("HX-Trigger")?.to_str().ok()?).ok()?;
        trigger.get("pf-result").cloned()
    }

    // ── preview ──────────────────────────────────────────────────────────────

    #[tokio::test]
    async fn preview_without_csrf_is_refused_before_anything_is_read() {
        let a = app().await;
        let (status, _, body) = a.post("/positions/closeout/preview", format!("csrf=wrong{}", ids(3))).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert!(body.contains("Invalid session — reload the page."), "{body}");
        // Even an unreadable selection gets the session answer: CSRF is checked first.
        let (status, _, body) = a.post("/positions/closeout/preview", many_ids(MAX_SELECTED + 1)).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

        let (session, _) = session().await;
        let calls = AtomicUsize::new(0);
        let response = preview_with(&session, pairs(&format!("csrf=wrong{}", ids(3))), |_| {
            calls.fetch_add(1, Ordering::SeqCst);
            async { Ok(fixtures::dry_run(3)) }
        })
        .await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        assert_eq!(calls.load(Ordering::SeqCst), 0, "no dry run without a valid session token");
    }

    #[tokio::test]
    async fn preview_with_nothing_selected_says_so() {
        let a = app().await;
        let (status, _, body) = a.post("/positions/closeout/preview", format!("csrf={}", a.csrf)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(body.contains("Select at least one resolved position first."), "{body}");
        assert!(!body.contains("btn primary"), "{body}");
    }

    #[tokio::test]
    async fn preview_of_too_many_ids_is_refused() {
        let a = app().await;
        let body = format!("csrf={}{}", a.csrf, many_ids(MAX_SELECTED + 1));
        let (status, _, body) = a.post("/positions/closeout/preview", body).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(body.contains("Select at most 150 positions at a time."), "{body}");
    }

    #[tokio::test]
    async fn preview_with_the_engine_stopped_asks_to_start_it() {
        let a = app().await;
        let (status, _, body) = a.post("/positions/closeout/preview", format!("csrf={}{}", a.csrf, ids(3))).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(body.contains("Start the bot first."), "{body}");
        assert!(!body.contains("btn primary"), "{body}");
        assert!(body.contains(r#"id="pf-closeout-title""#), "{body}");
    }

    #[tokio::test]
    async fn preview_renders_the_dry_run_for_the_posted_ids() {
        let (session, csrf) = session().await;
        let seen = std::sync::Mutex::new(None);
        let response = preview_with(&session, pairs(&format!("csrf={csrf}{}", ids(29))), |selection| {
            *seen.lock().unwrap() = Some(selection.ids().len());
            async { Ok(fixtures::dry_run(29)) }
        })
        .await;
        let (status, _, body) = text(response).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(*seen.lock().unwrap(), Some(29));
        assert!(body.contains("Close out 29 positions?"), "{body}");
    }

    // ── dialog ───────────────────────────────────────────────────────────────

    #[test]
    fn the_dialog_shows_the_29_row_dry_run() {
        let dry = fixtures::dry_run(29);
        let html = plan_dialog("tok".into(), &dry).render().unwrap();
        assert!(
            html.contains(r#"<h2 class="modal-title" id="pf-closeout-title">Close out 29 positions?</h2>"#),
            "{html}"
        );
        assert!(html.contains(&format!(r#"<div class="modal-sub">{EVENT}</div>"#)), "{html}");
        assert_eq!(html.matches(r#"<tr class="modal-row">"#).count(), 29, "{html}");
        assert!(!html.contains("tbl-group"), "one event, no group rows: {html}");
        assert!(
            html.contains(r#"<div class="kv-row ok modal-total"><span class="k">You receive</span><span class="v">$0.00</span></div>"#),
            "{html}"
        );
        assert!(html.contains("relayer in 2 batches."), "{html}");
        assert!(html.contains("The first time, the bot creates a Polymarket builder key for this account."), "{html}");
        assert!(html.contains(r#"id="pf-closeout-note""#), "{html}");
        assert!(html.contains(r#"class="btn primary""#) && html.contains(">Close out 29</button>"), "{html}");
        assert!(html.contains(r#"hx-post="/positions/closeout/run""#), "{html}");
        let digest = dry.digest.to_string();
        let short = format!("Checks passed · plan {}…{}", &digest[..10], &digest[58..]);
        assert!(html.contains(&format!("<summary>{short}</summary>")), "{html}");
        assert!(html.contains(&format!(r#"name="digest" value="{digest}""#)), "{html}");
        assert!(html.contains(r#"<details class="modal-details">"#), "closed by default: {html}");
        assert_eq!(html.matches(r#"name="pos""#).count(), 29, "{html}");
        assert!(html.contains(r#"name="csrf" value="tok""#), "{html}");
        assert!(html.contains("2 (15 + 14), one at a time, each valid for 10 minutes"), "{html}");
        assert!(html.contains("Uses 2 of 100 daily relayer transactions."), "{html}");
        assert!(html.contains("29 of 29 calls ok"), "{html}");
        assert!(html.contains(r#"id="pf-closeout-cancel""#), "{html}");
        // Buckets in their natural order, not as text.
        let at = |b: &str| html.find(&format!("<td>{b}</td>")).unwrap_or_else(|| panic!("{b}: {html}"));
        assert!(at("&#60;20") < at("20-39") && at("20-39") < at("100-119") && at("100-119") < at("560+"), "{html}");
    }

    /// The note follows the dry run's key status, whatever the check row's wording.
    #[test]
    fn the_builder_key_note_follows_the_key_status() {
        const NOTE: &str = "The first time, the bot creates a Polymarket builder key for this account.";
        let mut dry = fixtures::dry_run(3);
        dry.checks[5].detail = "stored, created 2026-12-16 09:58 UTC, key 0198…c6c5".into();
        dry.builder_key = crate::redeem::builder_key::KeyStatus::WillCreate;
        let html = plan_dialog("tok".into(), &dry).render().unwrap();
        assert!(html.contains(NOTE), "none stored: {html}");

        dry.checks[5].detail = "none stored, one is created when you confirm".into();
        dry.builder_key = crate::redeem::builder_key::KeyStatus::Stored {
            key: Uuid::from_u128(0x0198_0000_0000_7000_8000_0000_0000_c6c5),
            created_at: chrono::Utc::now(),
        };
        let html = plan_dialog("tok".into(), &dry).render().unwrap();
        assert!(!html.contains(NOTE), "stored: {html}");
        assert!(
            html.contains("relayer in 1 batch. Losing positions pay $0 and are removed from your list.</p>"),
            "{html}"
        );
    }

    #[test]
    fn the_dialog_lists_a_refused_row_under_not_included() {
        let mut dry = fixtures::dry_run(3);
        dry.plan.refused.push(RefusedRow {
            label: "<20 · No".into(),
            token_id: fixtures::v2_id(0, 1).to_string(),
            reason: Refusal::LegacyCtf,
        });
        let html = plan_dialog("tok".into(), &dry).render().unwrap();
        assert!(html.contains("Not included (1)"), "{html}");
        assert!(html.contains("&#60;20 · No: Not supported yet: a legacy (pre-V2) position"), "{html}");
        assert_eq!(html.matches(r#"name="pos""#).count(), 3, "the refused id is not re-posted: {html}");
    }

    #[test]
    fn a_blocking_check_replaces_the_blue_button() {
        let mut dry = fixtures::dry_run(3);
        dry.checks[4].ok = false;
        dry.blocking = Some(RedeemError::RouterNotApproved);
        let html = plan_dialog("tok".into(), &dry).render().unwrap();
        assert!(html.contains("Polymarket&#39;s Router isn&#39;t allowed to move"), "{html}");
        assert!(!html.contains("btn primary"), "{html}");
        assert!(html.contains(r#"<details class="modal-details" open>"#), "{html}");
        assert!(html.contains("Approval check failed · plan"), "{html}");
        assert!(html.contains(">Check again</button>"), "{html}");
    }

    /// A wallet the close-out can't act for: the dry run as `job::check` gives it (no plan, one failed check).
    fn wrong_wallet() -> DryRun {
        let mut dry = fixtures::dry_run(0);
        dry.checks = vec![crate::redeem::job::Check {
            name: "Wallet",
            ok: false,
            detail: format!("{} is a plain wallet (EOA)", fixtures::WALLET),
        }];
        dry.blocking = Some(RedeemError::UnsupportedWallet("a plain wallet (EOA)"));
        dry
    }

    #[test]
    fn a_wallet_of_another_kind_says_so_instead_of_an_empty_plan() {
        let html = plan_dialog("tok".into(), &wrong_wallet()).render().unwrap();
        assert!(
            html.contains(r#"<h2 class="modal-title" id="pf-closeout-title">Can't close out with this wallet</h2>"#),
            "{html}"
        );
        assert!(
            html.contains(
                "Closing out from here works with a Polymarket Deposit Wallet, Gnosis Safe or Proxy wallet. This \
                 wallet is a plain wallet (EOA)."
            ),
            "{html}"
        );
        assert!(html.contains(r#"id="pf-closeout-note""#), "{html}");
        assert!(!html.contains("Nothing to close out"), "{html}");
        assert!(!html.contains("batch"), "no relayer batches: {html}");
        assert!(!html.contains("builder key"), "{html}");
        assert!(!html.contains("You receive"), "no empty list or total: {html}");
        assert!(!html.contains("modal-list"), "{html}");
        assert!(html.contains(&format!("{} is a plain wallet (EOA) ✗", fixtures::WALLET)), "{html}");
        assert!(html.contains(r#"id="pf-closeout-cancel""#), "{html}");
        assert!(!html.contains("btn primary"), "{html}");
        assert!(!html.contains("pf-closeout-recheck"), "Cancel only: {html}");
        assert!(!html.contains("hx-post"), "{html}");
    }

    /// The signer's Polymarket Safe's dry run, as `job::check` gives it for 29 rows.
    fn safe_dry_run() -> DryRun {
        let mut dry = fixtures::dry_run(29);
        dry.wallet =
            polymarket_client_sdk_v2::derive_safe_wallet(fixtures::SIGNER, polymarket_client_sdk_v2::POLYGON).unwrap();
        let check = |name, detail: String| Check { name, ok: true, detail };
        dry.checks = vec![
            check("Wallet", format!("{} · Gnosis Safe 1.3.0", dry.wallet)),
            check("Owner", format!("this bot's signer {}, 1 of 1", fixtures::SIGNER)),
            check("Guard", "none".into()),
            check("Wallet nonce", "on-chain 7".into()),
            check("Approval", "Polymarket Router may move this wallet's V2 positions".into()),
            check("Signing", "matches the Safe".into()),
            check("Builder key", "none stored, one is created when you confirm".into()),
        ];
        dry.digest = CloseoutWallet::Safe.plan_digest(&dry.plan);
        dry
    }

    #[test]
    fn a_safe_s_dialog_reads_naturally_and_offers_the_close_out() {
        let dry = safe_dry_run();
        assert_eq!(dry.kind(), CloseoutWallet::Safe);
        let html = plan_dialog("tok".into(), &dry).render().unwrap();
        let row = |k: &str, v: String| format!(r#"<span class="k">{k}</span><span class="v">{v} ✓</span>"#);
        assert!(html.contains(&row("Wallet", format!("{} · Gnosis Safe 1.3.0", dry.wallet))), "{html}");
        assert!(html.contains(&row("Owner", format!("this bot&#39;s signer {}, 1 of 1", fixtures::SIGNER))), "{html}");
        assert!(html.contains(&row("Guard", "none".into())), "{html}");
        assert!(html.contains(&row("Signing", "matches the Safe".into())), "{html}");
        assert!(!html.contains("Paused"), "no Paused row for a Safe: {html}");
        assert!(html.contains("2 (15 + 14), one at a time, each one Safe transaction"), "{html}");
        assert!(!html.contains("valid for"), "a Safe transaction carries no deadline: {html}");
        assert!(html.contains(r#"class="btn primary""#) && html.contains(">Close out 29</button>"), "{html}");
        assert!(html.contains(&format!(r#"name="digest" value="{}""#, dry.digest)), "{html}");
        assert!(html.contains("Checks passed · plan"), "{html}");
    }

    /// The signer's Polymarket Proxy wallet's dry run, as `job::check` gives it for 29 rows.
    fn proxy_dry_run() -> DryRun {
        let mut dry = fixtures::dry_run(29);
        dry.wallet =
            polymarket_client_sdk_v2::derive_proxy_wallet(fixtures::SIGNER, polymarket_client_sdk_v2::POLYGON).unwrap();
        let check = |name, detail: String| Check { name, ok: true, detail };
        dry.checks = vec![
            check("Wallet", format!("{} · Polymarket Proxy wallet", dry.wallet)),
            check("Wallet nonce", "relay hub 7 · relayer 7".into()),
            check("Approval", "Polymarket Router may move this wallet's V2 positions".into()),
            check("Test run", "batch 1 runs from this wallet".into()),
            check("Gas limit", "1200000 for batch 1 (Polygon estimates 1000000), within the bot's 3000000".into()),
            check("Signing", "the relay hub accepts batch 1 as signed".into()),
            check("Builder key", "none stored, one is created when you confirm".into()),
        ];
        dry.digest = CloseoutWallet::Proxy.plan_digest(&dry.plan);
        dry
    }

    #[test]
    fn a_proxy_s_dialog_reads_naturally_and_offers_the_close_out() {
        let dry = proxy_dry_run();
        assert_eq!(dry.kind(), CloseoutWallet::Proxy);
        let html = plan_dialog("tok".into(), &dry).render().unwrap();
        let row = |k: &str, v: String| format!(r#"<span class="k">{k}</span><span class="v">{v} ✓</span>"#);
        assert!(html.contains(&row("Wallet", format!("{} · Polymarket Proxy wallet", dry.wallet))), "{html}");
        assert!(html.contains(&row("Wallet nonce", "relay hub 7 · relayer 7".into())), "{html}");
        assert!(html.contains(&row("Test run", "batch 1 runs from this wallet".into())), "{html}");
        assert!(
            html.contains(&row(
                "Gas limit",
                "1200000 for batch 1 (Polygon estimates 1000000), within the bot&#39;s 3000000".into()
            )),
            "{html}"
        );
        assert!(html.contains(&row("Signing", "the relay hub accepts batch 1 as signed".into())), "{html}");
        assert!(!html.contains("Paused") && !html.contains("Owner"), "no Deposit Wallet or Safe rows: {html}");
        assert!(html.contains("2 (15 + 14), one at a time, each one relayed Proxy wallet transaction"), "{html}");
        assert!(!html.contains("valid for"), "a relayed request carries no deadline: {html}");
        assert!(html.contains(r#"class="btn primary""#) && html.contains(">Close out 29</button>"), "{html}");
        assert!(html.contains(&format!(r#"name="digest" value="{}""#, dry.digest)), "{html}");
        assert!(html.contains("Checks passed · plan"), "{html}");
    }

    #[test]
    fn a_proxy_batch_the_relay_hub_would_refuse_blocks_the_close_out() {
        let mut dry = proxy_dry_run();
        let signing = dry.checks.iter_mut().find(|c| c.name == "Signing").unwrap();
        signing.ok = false;
        signing.detail = "the relay hub would refuse batch 1 as signed (code 2)".into();
        dry.blocking = Some(RedeemError::RelayHubRefused { status: U256::from(2u8) });
        let html = plan_dialog("tok".into(), &dry).render().unwrap();
        assert!(
            html.contains(
                "Polymarket&#39;s relay hub would refuse this batch as signed (wrong relay hub nonce). Nothing \
                           was sent."
            ),
            "{html}"
        );
        assert!(html.contains("the relay hub would refuse batch 1 as signed (code 2) ✗"), "{html}");
        assert!(!html.contains("btn primary"), "{html}");
        assert!(html.contains("Signing check failed · plan"), "{html}");
    }

    #[test]
    fn several_events_get_a_group_row_each() {
        let mut dry = fixtures::dry_run(3);
        dry.plan.calls[1].event_title = "Another event".into();
        dry.plan.calls[2].payout = U256::from(1_500_000u64);
        let html = plan_dialog("tok".into(), &dry).render().unwrap();
        assert!(html.contains(r#"<div class="modal-sub">From 2 events</div>"#), "{html}");
        assert_eq!(html.matches(r#"<tr class="tbl-group">"#).count(), 2, "{html}");
        assert!(html.contains(r#"<td class="num pos">$1.50</td>"#), "{html}");
        assert!(html.contains("Close out 3 positions?"), "{html}");
        // The winner's event comes first.
        assert!(html.find(EVENT).unwrap() < html.find("Another event").unwrap(), "{html}");
    }

    // ── run ──────────────────────────────────────────────────────────────────

    #[tokio::test]
    async fn run_without_csrf_writes_no_job() {
        let a = app().await;
        let digest = fixtures::dry_run(3).digest;
        let (status, _, body) =
            a.post("/positions/closeout/run", format!("csrf=wrong{}&digest={digest}", ids(3))).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert!(!a.job_file().exists());
    }

    #[tokio::test]
    async fn run_with_a_malformed_digest_is_refused() {
        let a = app().await;
        for digest in ["&digest=0x12", "&digest=nope", "", "&digest=0x00&digest=0x00"] {
            let (status, _, body) =
                a.post("/positions/closeout/run", format!("csrf={}{}{digest}", a.csrf, ids(3))).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{digest}: {body}");
        }
        assert!(!a.job_file().exists());
    }

    #[tokio::test]
    async fn run_with_the_engine_stopped_asks_to_start_it() {
        let a = app().await;
        let digest = fixtures::dry_run(3).digest;
        let (status, _, body) =
            a.post("/positions/closeout/run", format!("csrf={}{}&digest={digest}", a.csrf, ids(3))).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(body.contains("Start the bot first."), "{body}");
        assert!(!a.job_file().exists());
    }

    #[tokio::test]
    async fn a_changed_plan_keeps_the_dialog_open_with_check_again() {
        let (session, csrf) = session().await;
        let digest = fixtures::dry_run(3).digest;
        let posted = std::sync::Mutex::new(None);
        let response = run_with(&session, pairs(&format!("csrf={csrf}{}&digest={digest}", ids(3))), |sel, d| {
            *posted.lock().unwrap() = Some((sel.ids().len(), d));
            async { Err(RedeemError::PlanChanged.to_string()) }
        })
        .await;
        let (status, headers, body) = text(response).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(*posted.lock().unwrap(), Some((3, digest)));
        assert!(body.contains("Your positions changed since the check. Check again."), "{body}");
        assert!(body.contains(">Check again</button>"), "{body}");
        assert!(body.contains(r#"hx-post="/positions/closeout/preview""#), "{body}");
        assert_eq!(body.matches(r#"name="pos""#).count(), 3, "{body}");
        assert!(!body.contains("btn primary"), "{body}");
        assert!(headers.get("HX-Retarget").is_none(), "an error stays in the dialog");
    }

    #[tokio::test]
    async fn a_started_run_answers_with_the_poller() {
        let (session, csrf) = session().await;
        let digest = fixtures::dry_run(3).digest;
        let response = run_with(&session, pairs(&format!("csrf={csrf}{}&digest={digest}", ids(3))), |_, _| async {
            Ok(Started { job_id: JOB_ID, calls: 3, event_titles: vec![EVENT.into()] })
        })
        .await;
        let (status, headers, body) = text(response).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(headers.get("HX-Trigger").unwrap(), "pf:positions-refresh");
        assert_eq!(headers.get("HX-Retarget").unwrap(), "#closeout-status");
        assert_eq!(headers.get("HX-Reswap").unwrap(), "innerHTML");
        assert!(body.contains(r#"hx-trigger="every 2s""#) && body.contains("data-running"), "{body}");
        assert!(body.contains(r#"data-count="3""#), "{body}");
        assert!(body.contains(&JOB_ID.to_string()) && body.contains("Elon Musk"), "job and event in hx-vals: {body}");
    }

    // ── status ───────────────────────────────────────────────────────────────

    #[tokio::test]
    async fn status_without_a_job_is_empty() {
        let a = app().await;
        let (status, headers, body) = a.get("/positions/closeout/status").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body.trim(), "");
        assert!(headers.get("HX-Trigger").is_none());
    }

    /// The status fragment for `read`, the configured wallet being the fixtures' one.
    async fn status_of(
        read: Result<Option<JobRecord>, RedeemError>,
        q: &StatusQuery,
        resumed: Result<(), RedeemError>,
    ) -> (StatusCode, HeaderMap, String) {
        let wallet = fixtures::WALLET.to_string();
        text(status_with(read, Some(&wallet), q, || async { resumed }).await).await
    }

    fn query(job: Option<Uuid>, event: Option<&str>) -> StatusQuery {
        StatusQuery { job: job.map(|j| j.to_string()), event: event.map(str::to_owned) }
    }

    fn other_wallet(mut job: JobRecord) -> JobRecord {
        job.wallet = alloy::primitives::Address::repeat_byte(0x99);
        job
    }

    #[tokio::test]
    async fn a_running_job_polls() {
        let job = fixtures::job(JobStatus::Running, &[BatchState::Submitted, BatchState::Planned], 29, U256::ZERO);
        let (status, headers, body) = status_of(Ok(Some(job)), &query(None, None), Ok(())).await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains(r#"hx-get="/positions/closeout/status""#), "{body}");
        assert!(body.contains(r#"hx-trigger="every 2s""#) && body.contains(r#"hx-swap="outerHTML""#), "{body}");
        assert!(body.contains("data-running") && body.contains(r#"data-count="29""#), "{body}");
        assert!(body.contains(&JOB_ID.to_string()), "{body}");
        assert!(headers.get("HX-Trigger").is_none());
    }

    #[tokio::test]
    async fn the_poller_that_sees_the_job_finish_toasts_once() {
        let a = app().await;
        a.write_job(&fixtures::job(JobStatus::Done, &[BatchState::Confirmed, BatchState::Confirmed], 29, U256::ZERO));
        let query = format!("/positions/closeout/status?job={JOB_ID}&event=Elon%20Musk%20tweets");
        let (status, headers, body) = a.get(&query).await;
        assert_eq!(status, StatusCode::OK);
        let toast = pf_result(&headers).unwrap_or_else(|| panic!("{headers:?}"));
        assert_eq!(toast["title"], "Closed 29 positions · received $0.00");
        assert_eq!(toast["body"], "Elon Musk tweets");
        assert_eq!(toast["tone"], "pos");
        assert_eq!(headers.get_all("HX-Trigger").iter().count(), 1);
        assert_eq!(headers.get("HX-Trigger-After-Settle").unwrap(), "pf:positions-refresh");
        assert!(!body.contains("hx-trigger") && !body.contains("data-running"), "stops polling: {body}");

        // A page load afterwards says nothing.
        let (_, headers, body) = a.get("/positions/closeout/status").await;
        assert!(pf_result(&headers).is_none() && headers.get("HX-Trigger-After-Settle").is_none(), "{headers:?}");
        assert!(!body.contains("hx-trigger"), "{body}");
    }

    #[tokio::test]
    async fn another_jobs_poller_gets_no_toast() {
        let a = app().await;
        a.write_job(&fixtures::job(JobStatus::Done, &[BatchState::Confirmed], 1, U256::ZERO));
        let (_, headers, _) = a.get(&format!("/positions/closeout/status?job={}", Uuid::nil())).await;
        assert!(pf_result(&headers).is_none(), "{headers:?}");
    }

    #[tokio::test]
    async fn a_failed_second_batch_toasts_the_part_that_closed() {
        let a = app().await;
        let payout = U256::from(100_000u64);
        a.write_job(&fixtures::job(JobStatus::Failed, &[BatchState::Confirmed, BatchState::Failed], 29, payout));
        let (_, headers, _) = a.get(&format!("/positions/closeout/status?job={JOB_ID}")).await;
        let toast = pf_result(&headers).unwrap_or_else(|| panic!("{headers:?}"));
        assert_eq!(toast["title"], "Closed 15 of 29 · received $1.50");
        assert_eq!(toast["body"], "14 not closed: Batch 2 failed (STATE_FAILED): reverted");
        assert_eq!(toast["tone"], "caution");
    }

    #[tokio::test]
    async fn toasts_for_one_position_and_for_none() {
        let q = query(Some(JOB_ID), None);
        let one = fixtures::job(JobStatus::Done, &[BatchState::Confirmed], 1, U256::from(1_000_000u64));
        let (_, headers, _) = status_of(Ok(Some(one)), &q, Ok(())).await;
        assert_eq!(pf_result(&headers).unwrap()["title"], "Closed 1 position · received $1.00");

        let none = fixtures::job(JobStatus::Failed, &[BatchState::Failed], 2, U256::ZERO);
        let (_, headers, _) = status_of(Ok(Some(none)), &q, Ok(())).await;
        let toast = pf_result(&headers).unwrap();
        assert_eq!(toast["title"], "Close-out failed");
        assert_eq!(toast["body"], "Batch 1 failed (STATE_FAILED): reverted");
        assert_eq!(toast["tone"], "caution");
    }

    #[tokio::test]
    async fn an_unreadable_job_file_is_shown_not_ignored() {
        let a = app().await;
        std::fs::write(a.job_file(), b"{ not json").unwrap();
        let (status, _, body) = a.get("/positions/closeout/status").await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("The close-out record (data/closeout.json) can&#39;t be used"), "{body}");
        assert!(!body.contains("hx-trigger"), "{body}");
    }

    #[tokio::test]
    async fn a_job_whose_fate_is_unknown_says_so_not_failed() {
        let q = query(Some(JOB_ID), None);
        for state in [BatchState::Unknown, BatchState::Expired] {
            let job = fixtures::job(JobStatus::Unknown, &[state, BatchState::Planned], 20, U256::ZERO);
            let (_, headers, _) = status_of(Ok(Some(job)), &q, Ok(())).await;
            let toast = pf_result(&headers).unwrap_or_else(|| panic!("{state:?}: {headers:?}"));
            assert_eq!(toast["title"], "Close-out outcome unknown", "{state:?}");
            assert_eq!(toast["body"], "Check polymarket.com before trying again.", "{state:?}");
            assert_eq!(toast["tone"], "caution", "{state:?}");
        }
    }

    #[tokio::test]
    async fn another_wallets_finished_job_gives_no_toast() {
        let a = app().await;
        a.write_job(&other_wallet(fixtures::job(JobStatus::Done, &[BatchState::Confirmed], 3, U256::ZERO)));
        let (status, headers, body) = a.get(&format!("/positions/closeout/status?job={JOB_ID}")).await;
        assert_eq!(status, StatusCode::OK);
        assert!(pf_result(&headers).is_none() && headers.get("HX-Trigger-After-Settle").is_none(), "{headers:?}");
        assert!(!body.contains("hx-trigger"), "{body}");
    }

    #[tokio::test]
    async fn another_wallets_running_job_is_named_not_polled() {
        let job = other_wallet(fixtures::job(JobStatus::Running, &[BatchState::Submitted], 3, U256::ZERO));
        let (_, headers, body) = status_of(Ok(Some(job)), &query(Some(JOB_ID), None), Ok(())).await;
        assert!(
            body.contains(
                "An unfinished close-out of another wallet (0x9999…9999) is in data/closeout.json. Switch back to \
                 that wallet to finish it."
            ),
            "{body}"
        );
        assert!(body.contains(r#"class="alert"#), "{body}");
        assert!(!body.contains("every 2s") && !body.contains("data-running"), "{body}");
        assert!(pf_result(&headers).is_none(), "{headers:?}");
    }

    #[tokio::test]
    async fn the_event_label_is_kept_only_for_its_own_job() {
        let job = fixtures::job(JobStatus::Running, &[BatchState::Submitted], 3, U256::ZERO);
        let (_, _, body) = status_of(Ok(Some(job.clone())), &query(Some(JOB_ID), Some("Tweets")), Ok(())).await;
        assert!(body.contains("Tweets"), "{body}");
        let (_, _, body) = status_of(Ok(Some(job.clone())), &query(Some(Uuid::nil()), Some("Tweets")), Ok(())).await;
        assert!(!body.contains("Tweets") && body.contains("every 2s"), "{body}");
        let (_, _, body) = status_of(Ok(Some(job)), &query(None, Some("Tweets")), Ok(())).await;
        assert!(!body.contains("Tweets") && body.contains("every 2s"), "{body}");
    }

    #[tokio::test]
    async fn a_failed_resume_is_shown_not_polled() {
        let job = fixtures::job(JobStatus::Running, &[BatchState::Submitted], 3, U256::ZERO);
        let resumed = Err(RedeemError::Transport("rpc down".into()));
        let (_, headers, body) = status_of(Ok(Some(job)), &query(Some(JOB_ID), None), resumed).await;
        assert!(body.contains(r#"class="alert err""#) && body.contains("rpc down"), "{body}");
        assert!(!body.contains("every 2s") && !body.contains("data-running"), "{body}");
        assert!(pf_result(&headers).is_none(), "{headers:?}");
    }

    #[tokio::test]
    async fn a_running_job_with_the_bot_stopped_is_paused_not_polled() {
        let a = app().await;
        a.write_job(&fixtures::job(JobStatus::Running, &[BatchState::Submitted], 3, U256::ZERO));
        let (status, _, body) = a.get(&format!("/positions/closeout/status?job={JOB_ID}")).await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("Close-out paused: start the bot to finish it."), "{body}");
        assert!(!body.contains("every 2s") && !body.contains("data-running"), "{body}");
    }

    #[tokio::test]
    async fn a_job_begun_in_the_future_is_shown_as_unreadable() {
        let a = app().await;
        let mut job = fixtures::job(JobStatus::Done, &[BatchState::Confirmed], 3, U256::ZERO);
        job.created_at = chrono::Utc::now() + chrono::Duration::days(1);
        a.write_job(&job);
        let (status, headers, body) = a.get(&format!("/positions/closeout/status?job={JOB_ID}")).await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains(r#"class="alert err""#) && body.contains("begun in the future"), "{body}");
        assert!(pf_result(&headers).is_none() && !body.contains("every 2s"), "{body}");
    }
}

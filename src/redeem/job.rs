//! The close-out job: the dry run the confirm dialog shows, the run that sends the confirmed plan batch by batch
//! through the relayer, and its record in `data/closeout.json`, which survives restarts without sending anything twice.
//!
//! One job at a time per data directory. Every step is written to the file before and after it happens, so a restart
//! knows which batch may have been signed. A restarted job never signs again: it only finds out what became of the
//! batch that was open, then ends. Per-row results ([`row_outcomes`]) and the toast's [`summary`] are derived from the
//! file alone.
//!
//! Nothing here touches orders or the engine; the signer is only used through [`relayer::sign_batch`],
//! [`safe::sign`] and [`proxy::sign`].

use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use alloy::primitives::{Address, Bytes, B256, U256};
use alloy::signers::local::PrivateKeySigner;
use chrono::{DateTime, SubsecRound as _, Utc};
use polymarket_client_sdk_v2::clob::types::SignatureType;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use tracing::{error, info, warn};
use uuid::Uuid;

use super::builder_auth::{self, BuilderCreds};
use super::builder_key::{self, KeyStatus};
use super::chain::{self, Receipt, ReceiptStatus, SafeState, SentTx, WalletState};
use super::plan::{self, ChainFacts, Plan, PlannedCall, PositionId, Selection, Simulation};
use super::proxy::{self, RelayRequest, Relayed};
use super::relayer::{self, PublicRelayer, RelayPayload, Relayer, RelayerState, RelayerTx, SubmitReply};
use super::safe::{self, SafeTx};
use super::{CloseoutWallet, RedeemError, MAX_CALLS_PER_BATCH, MAX_SELECTED};
use crate::creds::CredentialStore;
use crate::engine::executor::Executor;
use crate::rewards::portfolio;
use crate::wallet_detect;

/// The job file, in the data directory.
const JOB_FILE: &str = "closeout.json";
/// Locked while a task runs this data directory's job.
const LOCK_FILE: &str = "closeout.lock";
/// The `version` of the job file format.
const JOB_FILE_VERSION: u32 = 1;
/// The whole dry run: every read it makes.
const DRY_RUN_LIMIT: Duration = Duration::from_secs(45);
/// At a start, the receipt (and for a Proxy, transaction) reads that try to prove what used an earlier batch's nonce,
/// all together. The settlement has [`DRY_RUN_LIMIT`]: this leaves room for one balance read and the save, so a
/// proof that can't be read ends in an unknown batch, not in a start that times out every time.
const EARLIER_PROOF_LIMIT: Duration = Duration::from_secs(20);
/// A batch's deadline is this long after it is signed (the ts-sdk's `DEPOSIT_WALLET_DEFAULT_DEADLINE_SECONDS`).
const BATCH_LIFETIME_SECS: u64 = 600;
/// How often a submitted batch's relayer status is read.
const POLL_EVERY: Duration = Duration::from_secs(2);
/// The relayer is asked until this long after the deadline; a batch counts as expired only this long after its
/// deadline too, so a local clock a little ahead of the chain's can't call a batch dead that a block still takes.
const DEADLINE_GRACE_SECS: u64 = 60;
/// A node that may not have caught up with the last batch is read this many more times, this far apart.
const LAG_REREADS: usize = 3;
const LAG_REREAD_GAP: Duration = Duration::from_secs(3);
/// The time a job file allows each batch (see [`latest_deadline`]).
const BATCH_HOUR_SECS: u64 = 3600;
/// The most batches a job has: [`MAX_SELECTED`] calls in batches of [`MAX_CALLS_PER_BATCH`].
const MAX_BATCHES: usize = MAX_SELECTED.div_ceil(MAX_CALLS_PER_BATCH);
/// How far in the future a job's `created_at` may be (another clock, or this one stepped back).
const CLOCK_SLACK_SECS: i64 = 300;
/// How often the wallet's on-chain nonce is read while waiting to learn whether a batch ran.
const CHAIN_RECHECK: Duration = Duration::from_secs(15);
/// One chain read during a run: 4 s per RPC request, across the configured RPC and the public fallbacks.
const CHAIN_STEP_LIMIT: Duration = Duration::from_secs(20);
/// The relayer's `metadata` field. No project name (B-U3).
const SUBMIT_METADATA: &str = "Redeem resolved positions";
/// Row text of a batch whose fate isn't known.
const UNKNOWN_TEXT: &str = "Unknown: check polymarket.com before trying again";
/// Summary text when a job ended with batches never sent and no batch failed (the bot restarted mid-job).
/// Error of a batch not signed because its deadline would fall past what a job file may hold.
const TOO_LATE_TEXT: &str =
    "The close-out took too long to start this batch. Nothing was sent for it; run a fresh dry run.";
const NOT_SENT_TEXT: &str = "Not sent: the close-out stopped before these were sent";
/// Error of a Safe batch whose fate the follow window didn't settle: a Safe transaction carries no deadline.
const SAFE_UNSETTLED_TEXT: &str = "Polymarket's relayer never said whether this ran, and a Safe transaction has no \
                                   deadline, so it may still run. Check polymarket.com before trying again.";

/// Error of a Safe batch whose nonce the Safe used without a receipt that shows the Safe running this batch.
const SAFE_UNPROVEN_TEXT: &str = "The Safe's nonce moved but the bot couldn't prove it was this close-out.";
/// Error of a Proxy batch whose fate the follow window didn't settle: a relayed request carries no deadline.
const PROXY_UNSETTLED_TEXT: &str = "Polymarket's relayer never said whether this ran, and a relayed Proxy \
                                    transaction has no deadline, so it may still run. Check polymarket.com before \
                                    trying again.";
/// Error of a Proxy batch whose relay hub nonce was used without a receipt that shows the hub relaying this batch.
const PROXY_UNPROVEN_TEXT: &str = "The relay hub's nonce moved but the bot couldn't prove it was this close-out.";

/// What a close-out needs from the running bot. Built by the web layer; reads no lock itself.
#[derive(Clone)]
pub struct RedeemCtx {
    /// The signer, the CLOB client and the wallet.
    pub executor: Arc<Executor>,
    /// The data directory and the builder key.
    pub store: Arc<CredentialStore>,
    /// `WebState.polygon_rpc_url`, tried before the public RPCs.
    pub rpc: Option<String>,
    /// Condition ids the farming legs target, copied out of the engine state before any await.
    pub tracked_conditions: Vec<String>,
}

/// One row of the dialog's Checks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Check {
    pub name: &'static str,
    pub ok: bool,
    pub detail: String,
}

/// Everything the confirm dialog shows. Reads and simulates only: nothing is sent or created, and nothing is signed
/// but a Proxy's batch 1, for the relay hub's own check of it (an `eth_call`). That signature is never sent to the
/// relayer, nor kept.
#[derive(Debug)]
pub struct DryRun {
    pub wallet: Address,
    pub signer: Address,
    /// Ids posted. The dialog's N is `plan.calls.len()`, which may be lower.
    pub selected: usize,
    /// A Deposit Wallet's: wallet type, owner, paused, nonce, approval and builder key, in that order. A Safe's:
    /// wallet type, owner, guard, nonce, an earlier close-out's (only while it holds the Safe's nonce), approval,
    /// signing and builder key. A Proxy's: wallet type, nonce, an earlier close-out's (only while it holds the relay
    /// hub's nonce), approval, batch 1's test run, gas limit and signing (each only once the one before passed),
    /// and builder key.
    pub checks: Vec<Check>,
    /// The finalized (simulated) plan.
    pub plan: Plan,
    pub digest: B256,
    pub pusd_balance: Decimal,
    /// Whether a builder key is stored, or one is created on confirm (U4's read-only status).
    pub builder_key: KeyStatus,
    /// The first failed check; the dialog shows its message instead of the blue button.
    pub blocking: Option<RedeemError>,
}

impl DryRun {
    /// The kind of wallet the plan runs from.
    pub fn kind(&self) -> CloseoutWallet {
        CloseoutWallet::of(self.wallet, self.signer)
    }
}

/// What the run handler needs for the poller and, later, the toast body. Not stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Started {
    pub job_id: Uuid,
    pub calls: usize,
    /// Distinct event titles, in plan order.
    pub event_titles: Vec<String>,
}

/// A job as a whole.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum JobStatus {
    Running,
    Done,
    Failed,
    Unknown,
}

/// One batch. A batch is atomic: every call in it shares its state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BatchState {
    /// Not signed.
    Planned,
    /// Written just before signing; may have reached the relayer.
    Signing,
    /// The relayer took it (it has a transaction id).
    Submitted,
    /// Mined, succeeded, and the batch's balances read 0.
    Confirmed,
    /// Refused, failed or reverted: it did not run.
    Failed,
    /// Its deadline passed and the wallet's nonce never moved past it: it did not run.
    Expired,
    /// Its fate couldn't be established.
    Unknown,
}

/// `data/closeout.json`: the active or most recent job. The format is owner-approved (B-design.md); add no fields.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JobRecord {
    pub version: u32,
    pub job_id: Uuid,
    #[serde(with = "checksummed")]
    pub wallet: Address,
    #[serde(with = "checksummed")]
    pub signer: Address,
    pub plan_digest: B256,
    pub created_at: DateTime<Utc>,
    pub status: JobStatus,
    pub batches: Vec<BatchRecord>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BatchRecord {
    pub index: usize,
    /// The wallet nonce it was signed with; `None` while planned.
    #[serde(with = "decimal_opt")]
    pub nonce: Option<U256>,
    /// Unix seconds; `None` while planned. A Safe transaction or a relayed Proxy request carries no deadline: for
    /// those this is only when the bot stops following the batch.
    pub deadline: Option<u64>,
    pub calls: Vec<CallRecord>,
    pub state: BatchState,
    pub relayer_transaction_id: Option<String>,
    pub tx_hash: Option<B256>,
    /// Why it failed, owner-facing.
    pub error: Option<String>,
    pub submitted_at: Option<DateTime<Utc>>,
    pub finished_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CallRecord {
    #[serde(with = "position_decimal")]
    pub position_id: PositionId,
    /// The Data API's form: the 31-byte condition, then a zero byte.
    pub condition_id: B256,
    pub outcome_index: u8,
    #[serde(with = "decimal")]
    pub amount: U256,
    #[serde(with = "decimal")]
    pub payout: U256,
    #[serde(with = "checksummed")]
    pub target: Address,
    pub data: Bytes,
    pub label: String,
}

/// Per-row result, derived from the job file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RowOutcome {
    /// Its batch is planned, signing or submitted, and the job is running.
    Closing,
    /// Its batch is confirmed; `payout` is this row's.
    Closed { payout: U256 },
    /// Its batch failed: the batch's error text.
    Failed { reason: String },
    /// Planned, in a job that stopped first.
    NotSent,
    /// Its batch expired or its fate is unknown.
    Unknown,
}

/// For the toast: "Closed {closed} positions · received $X" or "Closed {closed} of {total} · received $X".
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobSummary {
    pub closed: usize,
    pub total: usize,
    /// pUSD base units: the payouts of the calls in confirmed batches.
    pub received: U256,
    pub first_failure: Option<String>,
}

/// Reads the dialog shows, for exactly the selected ids. Bounded by 45 s as a whole.
pub async fn dry_run(ctx: &RedeemCtx, selection: &Selection) -> Result<DryRun, RedeemError> {
    dry_run_in(ctx, selection).await
}

/// Re-plans for `selection`, compares the digest, makes sure a builder key exists, writes the job and spawns the run
/// task. Errors before the spawn mean nothing was sent.
pub async fn start(ctx: RedeemCtx, selection: Selection, confirmed: B256) -> Result<Started, RedeemError> {
    start_in(Arc::new(ctx), selection, confirmed).await.map(|(started, _run)| started)
}

/// The job in `data_dir/closeout.json`, if there is one.
pub async fn status(data_dir: &Path) -> Result<Option<JobRecord>, RedeemError> {
    read_job(data_dir, Utc::now()).await
}

/// Finishes a job a previous process left `running`: spawns a task that resolves its open batch and ends it. Never
/// signs a new batch. Does nothing while this process runs the job, or when none is unfinished.
pub async fn resume_if_needed(ctx: RedeemCtx) -> Result<(), RedeemError> {
    resume_in(Arc::new(ctx)).await.map(|_task| ())
}

/// Per-row results. Pure.
pub fn row_outcomes(job: &JobRecord) -> HashMap<PositionId, RowOutcome> {
    let running = job.status == JobStatus::Running;
    let mut rows = HashMap::new();
    for batch in &job.batches {
        for call in &batch.calls {
            let outcome = match batch.state {
                BatchState::Confirmed => RowOutcome::Closed { payout: call.payout },
                BatchState::Failed => RowOutcome::Failed { reason: batch.error.clone().unwrap_or_default() },
                BatchState::Planned | BatchState::Signing | BatchState::Submitted if running => RowOutcome::Closing,
                BatchState::Planned => RowOutcome::NotSent,
                BatchState::Signing | BatchState::Submitted | BatchState::Expired | BatchState::Unknown => {
                    RowOutcome::Unknown
                }
            };
            rows.insert(call.position_id, outcome);
        }
    }
    rows
}

/// The toast's numbers. Pure.
pub fn summary(job: &JobRecord) -> JobSummary {
    let confirmed = job.batches.iter().filter(|b| b.state == BatchState::Confirmed).flat_map(|b| &b.calls);
    let (closed, received) = confirmed.fold((0, U256::ZERO), |(n, sum), call| (n + 1, sum.saturating_add(call.payout)));
    let first_failure = job
        .batches
        .iter()
        .find_map(|b| match b.state {
            BatchState::Failed => Some(b.error.clone().unwrap_or_default()),
            BatchState::Expired | BatchState::Unknown => Some(UNKNOWN_TEXT.to_owned()),
            _ => None,
        })
        .or_else(|| {
            let unsent = job.status != JobStatus::Running && job.batches.iter().any(|b| b.state == BatchState::Planned);
            unsent.then(|| NOT_SENT_TEXT.to_owned())
        });
    JobSummary { closed, total: job.batches.iter().map(|b| b.calls.len()).sum(), received, first_failure }
}

/// The outside world of a close-out: the chain, the Data API, the relayer, the builder key and the clock. The bot's
/// is [`RedeemCtx`]; tests use a fake.
trait World: Send + Sync + 'static {
    type Relayer: RelayerApi;

    /// The Deposit Wallet.
    fn wallet(&self) -> Address;
    fn signer(&self) -> &PrivateKeySigner;
    fn data_dir(&self) -> &Path;
    /// Condition ids of the farming legs.
    fn tracked(&self) -> &[String];
    fn now(&self) -> DateTime<Utc>;
    /// What kind of wallet it is, from how the bot signs its orders, if that proves it ([`super::verified_kind`]).
    /// No network read.
    fn wallet_kind(&self) -> Option<SignatureType>;
    fn is_deposit_wallet(&self) -> impl Future<Output = Result<bool, RedeemError>> + Send;
    fn wallet_state(&self, wallet: Address) -> impl Future<Output = Result<WalletState, RedeemError>> + Send;
    /// Fresh, never the page's cache.
    fn redeemable_rows(&self) -> impl Future<Output = Result<Vec<portfolio::Position>, RedeemError>> + Send;
    fn balances(
        &self,
        wallet: Address,
        ids: &[PositionId],
    ) -> impl Future<Output = Result<HashMap<PositionId, U256>, RedeemError>> + Send;
    fn payouts(
        &self,
        items: &[(PositionId, U256)],
    ) -> impl Future<Output = Result<HashMap<PositionId, Option<U256>>, RedeemError>> + Send;
    fn router_approved(&self) -> impl Future<Output = Result<bool, RedeemError>> + Send;
    /// The wallet's `VERSION()` as a Safe; `None` when no Safe answers there.
    fn safe_version(&self) -> impl Future<Output = Result<Option<String>, RedeemError>> + Send;
    fn safe_state(&self, safe: Address) -> impl Future<Output = Result<SafeState, RedeemError>> + Send;
    fn safe_nonce(&self, safe: Address) -> impl Future<Output = Result<U256, RedeemError>> + Send;
    /// The Safe's own `getTransactionHash` of `tx`.
    fn safe_tx_hash(&self, safe: Address, tx: &SafeTx) -> impl Future<Output = Result<B256, RedeemError>> + Send;
    /// The code at the wallet's address, exactly; empty where there is no contract.
    fn wallet_code(&self) -> impl Future<Output = Result<Vec<u8>, RedeemError>> + Send;
    /// The relay hub's nonce for `signer`.
    fn hub_nonce(&self, signer: Address) -> impl Future<Output = Result<U256, RedeemError>> + Send;
    /// The relay and the hub nonce Polymarket's relayer names for `signer`'s next Proxy request. Needs no builder key.
    fn relay_payload(&self, signer: Address) -> impl Future<Output = Result<RelayPayload, RedeemError>> + Send;
    /// Polygon's gas estimate of the Proxy batch `data` sent from the signer to the proxy factory; `Ok(Err(reason))`
    /// when it reverts.
    fn proxy_gas(&self, data: &Bytes) -> impl Future<Output = Result<Result<u64, String>, RedeemError>> + Send;
    /// The Proxy batch `data` of `calls` calls, run from the signer at the latest block; `Ok(Err(reason))` when it
    /// reverts.
    fn proxy_test_run(
        &self,
        data: &Bytes,
        calls: usize,
    ) -> impl Future<Output = Result<Result<(), String>, RedeemError>> + Send;
    /// The relay hub's `canRelay` of `request` signed with `signature`: 0 when it would relay it now.
    fn can_relay(
        &self,
        request: &RelayRequest,
        signature: &[u8; 65],
    ) -> impl Future<Output = Result<U256, RedeemError>> + Send;
    fn simulate(
        &self,
        calls: &[PlannedCall],
    ) -> impl Future<Output = Result<HashMap<PositionId, Simulation>, RedeemError>> + Send;
    fn receipt(&self, tx: B256) -> impl Future<Output = Result<Option<ReceiptStatus>, RedeemError>> + Send;
    /// A Safe or Proxy transaction's receipt, with its logs.
    fn safe_receipt(&self, tx: B256) -> impl Future<Output = Result<Option<Receipt>, RedeemError>> + Send;
    /// A sent transaction: its sender, its recipient and its input.
    fn transaction(&self, tx: B256) -> impl Future<Output = Result<Option<SentTx>, RedeemError>> + Send;
    fn pusd_balance(&self) -> impl Future<Output = Result<Decimal, RedeemError>> + Send;
    /// Read-only.
    fn key_status(&self) -> impl Future<Output = Result<KeyStatus, RedeemError>> + Send;
    /// A relayer client with the stored key, if one is stored for this signer. Never creates a key.
    fn stored_relayer(&self) -> impl Future<Output = Result<Option<Self::Relayer>, RedeemError>> + Send;
    /// A relayer client with the stored key, or with one created now. Never cancelled once started.
    fn ensure_relayer(&self) -> impl Future<Output = Result<Self::Relayer, RedeemError>> + Send;
}

/// The relayer calls a job makes: a nonce and a status read for each kind of wallet, and the submit.
trait RelayerApi: Send + Sync + 'static {
    fn wallet_nonce(&self, signer: Address) -> impl Future<Output = Result<U256, RedeemError>> + Send;
    fn submit(&self, body: &str) -> impl Future<Output = Result<SubmitReply, RedeemError>> + Send;
    fn transaction(&self, id: &str) -> impl Future<Output = Result<RelayerTx, RedeemError>> + Send;
    fn safe_nonce(&self, signer: Address) -> impl Future<Output = Result<U256, RedeemError>> + Send;
    fn safe_transaction(&self, id: &str) -> impl Future<Output = Result<RelayerTx, RedeemError>> + Send;
}

impl RelayerApi for Relayer {
    fn wallet_nonce(&self, signer: Address) -> impl Future<Output = Result<U256, RedeemError>> + Send {
        Relayer::wallet_nonce(self, signer)
    }

    fn submit(&self, body: &str) -> impl Future<Output = Result<SubmitReply, RedeemError>> + Send {
        Relayer::submit(self, body)
    }

    fn transaction(&self, id: &str) -> impl Future<Output = Result<RelayerTx, RedeemError>> + Send {
        Relayer::transaction(self, id)
    }

    fn safe_nonce(&self, signer: Address) -> impl Future<Output = Result<U256, RedeemError>> + Send {
        Relayer::safe_nonce(self, signer)
    }

    fn safe_transaction(&self, id: &str) -> impl Future<Output = Result<RelayerTx, RedeemError>> + Send {
        Relayer::safe_transaction(self, id)
    }
}

impl World for RedeemCtx {
    type Relayer = Relayer;

    fn wallet(&self) -> Address {
        self.executor.wallet()
    }

    fn signer(&self) -> &PrivateKeySigner {
        &self.executor.signer
    }

    fn data_dir(&self) -> &Path {
        self.store.dir()
    }

    fn tracked(&self) -> &[String] {
        &self.tracked_conditions
    }

    fn now(&self) -> DateTime<Utc> {
        Utc::now()
    }

    fn wallet_kind(&self) -> Option<SignatureType> {
        super::verified_kind(self.executor.signature_type(), self.wallet(), self.signer().address())
    }

    async fn is_deposit_wallet(&self) -> Result<bool, RedeemError> {
        wallet_detect::deposit_wallet_check(self.wallet(), self.rpc.as_deref())
            .await
            .map_err(|e| RedeemError::Transport(format!("the wallet type: {e:#}")))
    }

    async fn wallet_state(&self, wallet: Address) -> Result<WalletState, RedeemError> {
        chain::wallet_state(self.rpc.as_deref(), wallet).await
    }

    async fn redeemable_rows(&self) -> Result<Vec<portfolio::Position>, RedeemError> {
        portfolio::redeemable_positions(&self.wallet().to_string())
            .await
            .map_err(|e| RedeemError::Transport(format!("your resolved positions: {e:#}")))
    }

    async fn balances(&self, wallet: Address, ids: &[PositionId]) -> Result<HashMap<PositionId, U256>, RedeemError> {
        chain::balances(self.rpc.as_deref(), wallet, ids).await
    }

    async fn payouts(&self, items: &[(PositionId, U256)]) -> Result<HashMap<PositionId, Option<U256>>, RedeemError> {
        chain::payouts(self.rpc.as_deref(), items).await
    }

    async fn router_approved(&self) -> Result<bool, RedeemError> {
        chain::router_approved(self.rpc.as_deref(), self.wallet()).await
    }

    async fn safe_version(&self) -> Result<Option<String>, RedeemError> {
        chain::safe_version(self.rpc.as_deref(), self.wallet()).await
    }

    async fn safe_state(&self, safe: Address) -> Result<SafeState, RedeemError> {
        chain::safe_state(self.rpc.as_deref(), safe).await
    }

    async fn safe_nonce(&self, safe: Address) -> Result<U256, RedeemError> {
        chain::safe_nonce(self.rpc.as_deref(), safe).await
    }

    async fn safe_tx_hash(&self, safe: Address, tx: &SafeTx) -> Result<B256, RedeemError> {
        chain::safe_transaction_hash(self.rpc.as_deref(), safe, tx).await
    }

    async fn wallet_code(&self) -> Result<Vec<u8>, RedeemError> {
        chain::code(self.rpc.as_deref(), self.wallet()).await
    }

    async fn hub_nonce(&self, signer: Address) -> Result<U256, RedeemError> {
        chain::hub_nonce(self.rpc.as_deref(), signer).await
    }

    async fn relay_payload(&self, signer: Address) -> Result<RelayPayload, RedeemError> {
        PublicRelayer::new(relayer::RELAYER_URL)?.relay_payload(signer).await
    }

    async fn proxy_gas(&self, data: &Bytes) -> Result<Result<u64, String>, RedeemError> {
        chain::estimate_gas(self.rpc.as_deref(), self.signer().address(), proxy::PROXY_FACTORY, data).await
    }

    async fn proxy_test_run(&self, data: &Bytes, calls: usize) -> Result<Result<(), String>, RedeemError> {
        chain::proxy_test_run(self.rpc.as_deref(), self.signer().address(), data, calls).await
    }

    async fn can_relay(&self, request: &RelayRequest, signature: &[u8; 65]) -> Result<U256, RedeemError> {
        chain::can_relay(self.rpc.as_deref(), request, signature).await
    }

    async fn simulate(&self, calls: &[PlannedCall]) -> Result<HashMap<PositionId, Simulation>, RedeemError> {
        chain::simulate(self.rpc.as_deref(), self.wallet(), calls).await
    }

    async fn receipt(&self, tx: B256) -> Result<Option<ReceiptStatus>, RedeemError> {
        chain::receipt(self.rpc.as_deref(), tx).await
    }

    async fn safe_receipt(&self, tx: B256) -> Result<Option<Receipt>, RedeemError> {
        chain::receipt_with_logs(self.rpc.as_deref(), tx).await
    }

    async fn transaction(&self, tx: B256) -> Result<Option<SentTx>, RedeemError> {
        chain::transaction(self.rpc.as_deref(), tx).await
    }

    async fn pusd_balance(&self) -> Result<Decimal, RedeemError> {
        wallet_detect::pusd_balance(self.wallet(), self.rpc.as_deref())
            .await
            .map_err(|e| RedeemError::Transport(format!("the wallet's pUSD balance: {e:#}")))
    }

    async fn key_status(&self) -> Result<KeyStatus, RedeemError> {
        let (store, signer) = (Arc::clone(&self.store), self.signer().address());
        tokio::task::spawn_blocking(move || builder_key::stored_status(&store, signer))
            .await
            .map_err(|e| RedeemError::BuilderKeyUnreadable(e.to_string()))?
    }

    async fn stored_relayer(&self) -> Result<Option<Relayer>, RedeemError> {
        let (store, signer) = (Arc::clone(&self.store), self.signer().address());
        // A key stored for another signer counts as none, as in `builder_key`.
        let record = tokio::task::spawn_blocking(move || store.load_builder_key())
            .await
            .map_err(|e| RedeemError::BuilderKeyUnreadable(e.to_string()))?
            .map_err(|e| RedeemError::BuilderKeyUnreadable(format!("{e:#}")))?
            .filter(|rec| rec.signer == signer);
        record
            .map(|rec| Relayer::new(relayer::RELAYER_URL, BuilderCreds::new(rec.key, rec.secret, rec.passphrase)))
            .transpose()
    }

    async fn ensure_relayer(&self) -> Result<Relayer, RedeemError> {
        let rec = builder_key::ensure_builder_key(&self.store, &self.executor.client, self.signer().address()).await?;
        Relayer::new(relayer::RELAYER_URL, BuilderCreds::new(rec.key, rec.secret, rec.passphrase))
    }
}

async fn dry_run_in<W: World>(world: &W, selection: &Selection) -> Result<DryRun, RedeemError> {
    tokio::time::timeout(DRY_RUN_LIMIT, check(world, selection))
        .await
        .map_err(|_| RedeemError::Timeout("the close-out check"))?
}

/// The dry run of the kind of wallet the bot uses.
async fn check<W: World>(world: &W, selection: &Selection) -> Result<DryRun, RedeemError> {
    match CloseoutWallet::of(world.wallet(), world.signer().address()) {
        CloseoutWallet::DepositWallet => check_deposit_wallet(world, selection).await,
        CloseoutWallet::Safe => check_safe(world, selection).await,
        CloseoutWallet::Proxy => check_proxy(world, selection).await,
    }
}

/// A Deposit Wallet's dry run, in two rounds: everything that needs only the wallet, then the plan (and the
/// relayer's nonce beside it).
async fn check_deposit_wallet<W: World>(world: &W, selection: &Selection) -> Result<DryRun, RedeemError> {
    let wallet = world.wallet();
    let signer = world.signer().address();
    let (deposit, state, rows, approved, pusd, key) = tokio::join!(
        world.is_deposit_wallet(),
        world.wallet_state(wallet),
        world.redeemable_rows(),
        world.router_approved(),
        world.pusd_balance(),
        world.key_status(),
    );
    let dry = |checks, plan: Plan, pusd_balance, builder_key, blocking| DryRun {
        wallet,
        signer,
        selected: selection.ids().len(),
        checks,
        digest: plan.digest(),
        plan,
        pusd_balance,
        builder_key,
        blocking,
    };
    if !deposit? {
        // Not a Deposit Wallet: its owner, nonce and pause state can't be read, so there is nothing to plan. The kind
        // the bot signed in as names it, when that kind is proven and isn't Deposit Wallet too.
        let what = match world.wallet_kind() {
            Some(kind) if kind != SignatureType::Poly1271 => super::wallet_is(kind),
            _ => "not a Deposit Wallet",
        };
        let checks = vec![check_row("Wallet", false, format!("{wallet} is {what}"))];
        let plan = Plan { wallet, calls: Vec::new(), refused: Vec::new() };
        let blocking = Some(RedeemError::UnsupportedWallet(what));
        return Ok(dry(checks, plan, pusd?, key?, blocking));
    }
    let (state, rows, approved, pusd, key) = (state?, rows?, approved?, pusd?, key?);

    let relayer_nonce = stored_relayer_nonce(world, &key, CloseoutWallet::DepositWallet, signer);
    let (plan, relayer_nonce) = tokio::join!(plan_for(world, selection, &rows), relayer_nonce);
    let plan = plan?;

    let mut checks = Vec::with_capacity(6);
    let mut blocking = None;
    let mut add = |row: Check, failure: Option<RedeemError>| {
        if !row.ok && blocking.is_none() {
            blocking = failure;
        }
        checks.push(row);
    };
    add(check_row("Wallet", true, format!("{wallet} · Deposit Wallet")), None);
    add(
        check_row(
            "Owner",
            state.owner == signer,
            if state.owner == signer {
                format!("this bot's signer {signer}")
            } else {
                format!("{} is not this bot's signer {signer}", state.owner)
            },
        ),
        Some(RedeemError::OwnerMismatch),
    );
    add(
        check_row("Paused", !state.paused, if state.paused { "yes" } else { "no" }.to_owned()),
        Some(RedeemError::WalletPaused),
    );
    let (row, failure) = nonce_row("on-chain", state.nonce, relayer_nonce);
    add(row, failure);
    add(approval_row(approved), Some(RedeemError::RouterNotApproved));
    add(key_row(&key), None);

    if blocking.is_none() && plan.calls.is_empty() {
        blocking = Some(RedeemError::NothingToClose);
    }
    Ok(dry(checks, plan, pusd, key, blocking))
}

/// A Safe's dry run, in the same two rounds, then the Safe's own hash of the first batch.
async fn check_safe<W: World>(world: &W, selection: &Selection) -> Result<DryRun, RedeemError> {
    let safe = world.wallet();
    let signer = world.signer().address();
    let (version, state, rows, approved, pusd, key, earlier) = tokio::join!(
        world.safe_version(),
        world.safe_state(safe),
        world.redeemable_rows(),
        world.router_approved(),
        world.pusd_balance(),
        world.key_status(),
        read_job(world.data_dir(), world.now()),
    );
    let dry = |checks, plan: Plan, pusd_balance, builder_key, blocking| DryRun {
        wallet: safe,
        signer,
        selected: selection.ids().len(),
        checks,
        digest: CloseoutWallet::Safe.plan_digest(&plan),
        plan,
        pusd_balance,
        builder_key,
        blocking,
    };
    let version = version?;
    if version.as_deref() != Some(safe::SAFE_VERSION) {
        // No Safe 1.3.0 at the signer's Safe address: its owners and nonce mean nothing, so there is nothing to plan.
        let detail = match &version {
            None => format!("{safe}: no Gnosis Safe answers at this address"),
            Some(other) => format!("{safe} is Gnosis Safe {}, not {}", shown_version(other), safe::SAFE_VERSION),
        };
        let checks = vec![check_row("Wallet", false, detail)];
        let plan = Plan { wallet: safe, calls: Vec::new(), refused: Vec::new() };
        let blocking = Some(RedeemError::UnsupportedWallet(super::NOT_A_SAFE_1_3_0));
        return Ok(dry(checks, plan, pusd?, key?, blocking));
    }
    let (state, rows, approved, pusd, key, earlier) = (state?, rows?, approved?, pusd?, key?, earlier?);
    // Only this Safe's own earlier job: another wallet's can't hold this Safe's nonce.
    let held = earlier
        .filter(|job| job.wallet == safe)
        .and_then(|job| signed_unsettled(&job))
        .map(|(_, nonce)| nonce)
        .filter(|nonce| state.nonce <= *nonce);

    let relayer_nonce = stored_relayer_nonce(world, &key, CloseoutWallet::Safe, signer);
    let (plan, relayer_nonce) = tokio::join!(plan_for(world, selection, &rows), relayer_nonce);
    let plan = plan?;
    // What the owner would sign for batch 1 must be what the Safe checks the signature against.
    let signing = match plan.batches().next() {
        Some(first) => Some(checked_safe_tx(world, safe, &relayer_calls(first), state.nonce).await),
        None => None,
    };

    let mut checks = Vec::with_capacity(7);
    let mut blocking = None;
    let mut add = |row: Check, failure: Option<RedeemError>| {
        if !row.ok && blocking.is_none() {
            blocking = failure;
        }
        checks.push(row);
    };
    add(check_row("Wallet", true, format!("{safe} · Gnosis Safe {}", safe::SAFE_VERSION)), None);
    let sole_owner = is_sole_owner(&state, signer);
    let owner_detail = if sole_owner {
        format!("this bot's signer {signer}, 1 of 1")
    } else {
        format!(
            "{}, {} of {}: not this bot's signer {signer} alone",
            owner_list(&state.owners),
            state.threshold,
            state.owners.len()
        )
    };
    add(check_row("Owner", sole_owner, owner_detail), Some(RedeemError::SafeOwners));
    let unguarded = state.guard.is_zero();
    let guard_detail = if unguarded { "none".to_owned() } else { format!("{} checks every transaction", state.guard) };
    add(check_row("Guard", unguarded, guard_detail), Some(RedeemError::SafeGuardSet));
    let (row, failure) = nonce_row("on-chain", state.nonce, relayer_nonce);
    add(row, failure);
    if let Some(nonce) = held {
        let detail = format!("a signed Safe transaction at nonce {nonce} hasn't settled and may still run");
        add(check_row("Earlier close-out", false, detail), Some(RedeemError::SafeNonceReserved { nonce }));
    }
    add(approval_row(approved), Some(RedeemError::RouterNotApproved));
    match signing {
        Some(Ok(_)) => add(check_row("Signing", true, "matches the Safe".to_owned()), None),
        Some(Err(e @ RedeemError::SafeHashMismatch { safe: theirs, ours })) => {
            add(check_row("Signing", false, format!("the Safe hashes batch 1 as {theirs}, the bot as {ours}")), Some(e))
        }
        Some(Err(e)) => add(check_row("Signing", false, format!("can't be compared with the Safe: {e}")), Some(e)),
        None => {}
    }
    add(key_row(&key), None);

    if blocking.is_none() && plan.calls.is_empty() {
        blocking = Some(RedeemError::NothingToClose);
    }
    Ok(dry(checks, plan, pusd, key, blocking))
}

/// A Proxy wallet's dry run: its code, both nonces and everything else that needs only the wallet, then the plan,
/// then batch 1 as the relay hub would take it ([`proxy_batch_rows`]).
async fn check_proxy<W: World>(world: &W, selection: &Selection) -> Result<DryRun, RedeemError> {
    let wallet = world.wallet();
    let signer = world.signer().address();
    let (code, hub, payload, rows, approved, pusd, key, earlier) = tokio::join!(
        world.wallet_code(),
        world.hub_nonce(signer),
        world.relay_payload(signer),
        world.redeemable_rows(),
        world.router_approved(),
        world.pusd_balance(),
        world.key_status(),
        read_job(world.data_dir(), world.now()),
    );
    let dry = |checks, plan: Plan, pusd_balance, builder_key, blocking| DryRun {
        wallet,
        signer,
        selected: selection.ids().len(),
        checks,
        digest: CloseoutWallet::Proxy.plan_digest(&plan),
        plan,
        pusd_balance,
        builder_key,
        blocking,
    };
    let code = code?;
    if code != proxy::PROXY_RUNTIME {
        // Not Polymarket's Proxy wallet at the signer's Proxy address: the factory wouldn't run anything from it.
        let detail = if code.is_empty() {
            format!("{wallet}: no contract at this address")
        } else {
            format!("{wallet}: its code isn't Polymarket's Proxy wallet's")
        };
        let checks = vec![check_row("Wallet", false, detail)];
        let plan = Plan { wallet, calls: Vec::new(), refused: Vec::new() };
        let blocking = Some(RedeemError::UnsupportedWallet(super::NOT_A_POLYMARKET_PROXY));
        return Ok(dry(checks, plan, pusd?, key?, blocking));
    }
    let (hub, rows, approved, pusd, key, earlier) = (hub?, rows?, approved?, pusd?, key?, earlier?);
    // Only this wallet's own job: the hub's nonce is the signer's, and another wallet is another signer's.
    let ours = earlier.filter(|job| job.wallet == wallet);
    // Its runner (or the resume of a job a stopped bot left) may sign at the hub's nonce before it saves that it did.
    let running = ours.as_ref().is_some_and(|job| job.status == JobStatus::Running);
    let held = ours
        .filter(|job| job.status != JobStatus::Running)
        .and_then(|job| signed_unsettled(&job))
        .map(|(_, nonce)| nonce)
        .filter(|nonce| hub <= *nonce);
    // Batch 1 is signed only for a relay the relayer names at the hub's own nonce, and never at a nonce another
    // signed request may still use: a second signature there is a second request the relay could send.
    let signing = match payload.as_ref().ok().copied() {
        _ if running => DrySigning::Running,
        Some(relay) if relay.nonce == hub && held.is_none() => DrySigning::For(relay),
        _ => DrySigning::Skipped,
    };

    let plan = plan_for(world, selection, &rows).await?;
    let batch_rows = match plan.batches().next() {
        Some(first) => proxy_batch_rows(world, &relayer_calls(first), signing).await,
        None => Vec::new(),
    };

    let mut checks = Vec::with_capacity(8);
    let mut blocking = None;
    let mut add = |row: Check, failure: Option<RedeemError>| {
        if !row.ok && blocking.is_none() {
            blocking = failure;
        }
        checks.push(row);
    };
    add(check_row("Wallet", true, format!("{wallet} · Polymarket Proxy wallet")), None);
    let (row, failure) = nonce_row("relay hub", hub, payload.map(|payload| Some(payload.nonce)));
    add(row, failure);
    if let Some(nonce) = held {
        let detail =
            format!("a signed relayed transaction at relay hub nonce {nonce} hasn't settled and may still run");
        add(check_row("Earlier close-out", false, detail), Some(RedeemError::ProxyNonceReserved { nonce }));
    }
    add(approval_row(approved), Some(RedeemError::RouterNotApproved));
    for (row, failure) in batch_rows {
        add(row, failure);
    }
    add(key_row(&key), None);

    if blocking.is_none() && plan.calls.is_empty() {
        blocking = Some(RedeemError::NothingToClose);
    }
    Ok(dry(checks, plan, pusd, key, blocking))
}

/// What the Proxy dry run signs batch 1 for, to have the relay hub check it.
enum DrySigning {
    /// The relay the relayer names at the hub's own nonce.
    For(RelayPayload),
    /// Nothing while a close-out of the wallet runs.
    Running,
    /// Nothing: no relay at the hub's nonce (the nonce row shows why), or an earlier signed request may still use
    /// that nonce (the earlier close-out row shows it).
    Skipped,
}

/// Batch 1 of a Proxy plan as the relay hub would take it, a row per step, each step only once the one before it
/// passed: its test run from the signer through the factory, the gas limit the bot would sign from Polygon's estimate
/// of it, and the signing row: for [`DrySigning::For`] the hub's own `canRelay` of exactly that request, signed for
/// the relay; while a close-out runs, a row saying it wasn't checked; otherwise none.
async fn proxy_batch_rows<W: World>(
    world: &W,
    calls: &[relayer::Call],
    signing: DrySigning,
) -> Vec<(Check, Option<RedeemError>)> {
    let data = match proxy::proxy_data(calls) {
        Ok(data) => data,
        Err(e) => return vec![(check_row("Test run", false, format!("batch 1 can't be written: {e}")), Some(e))],
    };
    let (test_run, gas) = tokio::join!(
        step(CHAIN_STEP_LIMIT, "the test run of batch 1", world.proxy_test_run(&data, calls.len())),
        step(CHAIN_STEP_LIMIT, "batch 1's gas estimate", world.proxy_gas(&data)),
    );
    let mut rows = Vec::with_capacity(3);
    match test_run {
        Ok(Ok(())) => rows.push((check_row("Test run", true, "batch 1 runs from this wallet".to_owned()), None)),
        Ok(Err(why)) => {
            let row = check_row("Test run", false, format!("batch 1 reverts: {why}"));
            rows.push((row, Some(RedeemError::ProxyTestRunFailed(why))));
            return rows;
        }
        Err(e) => {
            rows.push((check_row("Test run", false, format!("can't be run: {e}")), Some(e)));
            return rows;
        }
    }
    let gas_limit = match gas.map(|estimate| estimate.map(|gas| (gas, proxy::gas_limit(gas)))) {
        Ok(Ok((_, Ok(limit)))) => {
            let detail = format!("{limit} for batch 1, within the bot's {}", proxy::GAS_LIMIT_CEILING);
            rows.push((check_row("Gas limit", true, detail), None));
            limit
        }
        Ok(Ok((_, Err(e @ RedeemError::ProxyGasOverCeiling { needed, ceiling })))) => {
            let row = check_row("Gas limit", false, format!("batch 1 needs {needed}, over the bot's {ceiling}"));
            rows.push((row, Some(e)));
            return rows;
        }
        Ok(Ok((_, Err(e)))) => {
            rows.push((check_row("Gas limit", false, e.to_string()), Some(e)));
            return rows;
        }
        Ok(Err(why)) => {
            let row = check_row("Gas limit", false, format!("Polygon's estimate of batch 1 reverts: {why}"));
            rows.push((row, Some(RedeemError::ProxyTestRunFailed(why))));
            return rows;
        }
        Err(e) => {
            rows.push((check_row("Gas limit", false, format!("can't be estimated: {e}")), Some(e)));
            return rows;
        }
    };
    let relay = match signing {
        DrySigning::For(relay) => relay,
        DrySigning::Running => {
            let row = check_row("Signing", false, "not checked: a close-out is running".to_owned());
            rows.push((row, Some(RedeemError::JobInProgress { other_wallet: None })));
            return rows;
        }
        DrySigning::Skipped => return rows,
    };
    let signer = world.signer();
    let request = RelayRequest { from: signer.address(), data, gas_limit, nonce: relay.nonce, relay: relay.relay };
    let signature = match proxy::sign(signer, &request) {
        Ok(signature) => signature,
        Err(e) => {
            rows.push((check_row("Signing", false, format!("batch 1 can't be signed: {e}")), Some(e)));
            return rows;
        }
    };
    let scrub = Scrub::of(&signature);
    let checked = step(CHAIN_STEP_LIMIT, "the relay hub's check of batch 1", world.can_relay(&request, &signature));
    let row = match checked.await.map_err(|e| scrub.error(e)) {
        Ok(status) if status.is_zero() => {
            (check_row("Signing", true, "the relay hub accepts batch 1 as signed".to_owned()), None)
        }
        Ok(status) => {
            let detail = format!("the relay hub would refuse batch 1 as signed (code {status})");
            (check_row("Signing", false, detail), Some(RedeemError::RelayHubRefused { status }))
        }
        Err(e) => (check_row("Signing", false, format!("can't be checked with the relay hub: {e}")), Some(e)),
    };
    rows.push(row);
    rows
}

fn check_row(name: &'static str, ok: bool, detail: String) -> Check {
    Check { name, ok, detail }
}

/// The wallet's nonce (named `chain_name`) beside the relayer's, when the relayer was asked.
fn nonce_row(
    chain_name: &str,
    chain: U256,
    relayer: Result<Option<U256>, RedeemError>,
) -> (Check, Option<RedeemError>) {
    match relayer {
        Ok(None) => (check_row("Wallet nonce", true, format!("{chain_name} {chain}")), None),
        Ok(Some(relayer)) => (
            check_row("Wallet nonce", relayer == chain, format!("{chain_name} {chain} · relayer {relayer}")),
            Some(RedeemError::NonceMismatch { relayer, chain }),
        ),
        Err(e) => (check_row("Wallet nonce", false, format!("{chain_name} {chain} · relayer: {e}")), Some(e)),
    }
}

fn approval_row(approved: bool) -> Check {
    let detail = if approved {
        "Polymarket Router may move this wallet's V2 positions"
    } else {
        "Polymarket Router may not move this wallet's V2 positions"
    };
    check_row("Approval", approved, detail.to_owned())
}

fn key_row(key: &KeyStatus) -> Check {
    let detail = match key {
        KeyStatus::Stored { key, created_at } => {
            format!("stored, created {}, key {key}", created_at.format("%Y-%m-%d %H:%M UTC"))
        }
        KeyStatus::WillCreate => "none stored, one is created when you confirm".to_owned(),
    };
    check_row("Builder key", true, detail)
}

/// The relayer's nonce for `signer`'s wallet of `kind`, when a builder key is stored; `None` when none is (the run
/// creates one).
async fn stored_relayer_nonce<W: World>(
    world: &W,
    key: &KeyStatus,
    kind: CloseoutWallet,
    signer: Address,
) -> Result<Option<U256>, RedeemError> {
    match key {
        KeyStatus::Stored { .. } => match world.stored_relayer().await? {
            Some(relayer) => relayer_nonce(world, &relayer, kind, signer).await.map(Some),
            // Removed since `key_status` read it: the run creates one, as when none was stored.
            None => Ok(None),
        },
        KeyStatus::WillCreate => Ok(None),
    }
}

/// A Safe's `VERSION()` for the Wallet row: as it reads when short and plain, else described.
fn shown_version(version: &str) -> String {
    if (1..=32).contains(&version.len()) && version.bytes().all(|b| b.is_ascii_graphic()) {
        version.to_owned()
    } else {
        "of another version".to_owned()
    }
}

/// Up to three owners, then how many more.
fn owner_list(owners: &[Address]) -> String {
    const SHOWN: usize = 3;
    let mut list: Vec<String> = owners.iter().take(SHOWN).map(ToString::to_string).collect();
    if owners.len() > SHOWN {
        list.push(format!("and {} more", owners.len() - SHOWN));
    }
    if list.is_empty() {
        "no owners".to_owned()
    } else {
        list.join(", ")
    }
}

/// The calls of a planned batch as the relayer and the Safe take them.
fn relayer_calls(calls: &[PlannedCall]) -> Vec<relayer::Call> {
    calls.iter().map(|call| relayer::Call { target: call.target, value: U256::ZERO, data: call.data.clone() }).collect()
}

/// `signer` is the Safe's one owner, and one signature runs it.
fn is_sole_owner(state: &SafeState, signer: Address) -> bool {
    state.owners == [signer] && state.threshold == U256::from(1u8)
}

/// The Safe transaction of a batch, once the Safe still is what the dry run checked (Safe 1.3.0, this bot's signer
/// its one owner, no guard), still expects `nonce`, and hashes the transaction as the bot would sign it. Signs
/// nothing.
async fn checked_safe_batch<W: World>(
    world: &W,
    safe: Address,
    signer: Address,
    calls: &[relayer::Call],
    nonce: U256,
) -> Result<SafeTx, RedeemError> {
    let policy = async {
        let (version, state) = tokio::join!(
            step(CHAIN_STEP_LIMIT, "the Safe's version", world.safe_version()),
            step(CHAIN_STEP_LIMIT, "the Safe's owners and guard", world.safe_state(safe)),
        );
        if version?.as_deref() != Some(safe::SAFE_VERSION) {
            return Err(RedeemError::UnsupportedWallet(super::NOT_A_SAFE_1_3_0));
        }
        let state = state?;
        if !is_sole_owner(&state, signer) {
            return Err(RedeemError::SafeOwners);
        }
        if !state.guard.is_zero() {
            return Err(RedeemError::SafeGuardSet);
        }
        if state.nonce != nonce {
            return Err(RedeemError::SafeNonceMoved { signing: nonce, safe: state.nonce });
        }
        Ok(())
    };
    let (policy, tx) = tokio::join!(policy, checked_safe_tx(world, safe, calls, nonce));
    policy.and(tx)
}

/// The Safe transaction for `calls` at `nonce`, once the Safe itself hashes it as the bot would sign it. Signs
/// nothing.
async fn checked_safe_tx<W: World>(
    world: &W,
    safe: Address,
    calls: &[relayer::Call],
    nonce: U256,
) -> Result<SafeTx, RedeemError> {
    let tx = safe::safe_tx(calls, nonce)?;
    let ours = safe::digest(safe, &tx);
    let theirs = step(CHAIN_STEP_LIMIT, "the Safe's transaction hash", world.safe_tx_hash(safe, &tx)).await?;
    if theirs == ours {
        Ok(tx)
    } else {
        Err(RedeemError::SafeHashMismatch { safe: theirs, ours })
    }
}

/// Rows and chain facts for exactly the selected ids, then the simulated plan.
async fn plan_for<W: World>(
    world: &W,
    selection: &Selection,
    rows: &[portfolio::Position],
) -> Result<Plan, RedeemError> {
    let wallet = world.wallet();
    // Only selected rows that can be planned at all are read on-chain.
    let mut ids: Vec<PositionId> = rows
        .iter()
        .filter_map(|row| plan::precheck(row, world.tracked()).ok())
        .filter(|id| selection.contains(id))
        .collect();
    ids.sort_unstable();
    ids.dedup();

    let mut facts = ChainFacts::new(wallet);
    if !ids.is_empty() {
        facts.balances = world.balances(wallet, &ids).await?;
        let held: Vec<(PositionId, U256)> =
            facts.balances.iter().filter(|(_, amount)| !amount.is_zero()).map(|(id, amount)| (*id, *amount)).collect();
        if !held.is_empty() {
            facts.payouts = world.payouts(&held).await?;
        }
    }
    let candidates = plan::candidates(wallet, selection, rows, &facts, world.tracked())?;
    if !candidates.calls.is_empty() {
        facts.simulation = world.simulate(&candidates.calls).await?;
    }
    plan::finalize(candidates, &facts)
}

async fn start_in<W: World>(
    world: Arc<W>,
    selection: Selection,
    confirmed: B256,
) -> Result<(Started, tokio::task::JoinHandle<()>), RedeemError> {
    // Claimed first, so a second click waits for nothing and plans nothing.
    let slot = RunSlot::claim(world.data_dir()).await?.ok_or(RedeemError::JobInProgress { other_wallet: None })?;
    let earlier = read_job(world.data_dir(), world.now()).await?;
    if let Some(job) = earlier.as_ref().filter(|job| job.status == JobStatus::Running) {
        // Left running by an earlier process: `resume_if_needed` finishes it first, if it is this wallet's.
        let other_wallet = (!is_ours(&*world, job)).then_some(job.wallet);
        return Err(RedeemError::JobInProgress { other_wallet });
    }
    let mut replaced_hold = None;
    if let Some(mut job) = earlier {
        let kind = CloseoutWallet::of(job.wallet, job.signer);
        match signed_unsettled(&job) {
            // Another wallet's Safe or Proxy: it can't use this wallet's nonce, and this bot can't settle it for that
            // wallet.
            Some((_, nonce)) if job.wallet != world.wallet() => replaced_hold = Some((kind, job.wallet, nonce)),
            // The new job would replace the only record of a signed transaction that may still run.
            Some((index, nonce)) => {
                let (what, reserved) = match kind {
                    CloseoutWallet::Proxy => ("the relay hub's nonce", RedeemError::ProxyNonceReserved { nonce }),
                    _ => ("the Safe's nonce", RedeemError::SafeNonceReserved { nonce }),
                };
                let chain = step(CHAIN_STEP_LIMIT, what, wallet_nonce(&*world, kind, job.wallet, job.signer)).await?;
                if chain <= nonce {
                    return Err(reserved);
                }
                tokio::time::timeout(DRY_RUN_LIMIT, settle_earlier(&*world, &mut job, index, &slot))
                    .await
                    .map_err(|_| RedeemError::Timeout("the earlier close-out's settlement"))??;
            }
            None => {}
        }
    }
    let dry = dry_run_in(&*world, &selection).await?;
    if let Some(blocking) = dry.blocking {
        return Err(blocking);
    }
    if dry.digest != confirmed {
        return Err(RedeemError::PlanChanged);
    }
    let relayer = world.ensure_relayer().await?;

    let job = new_job(&dry, world.now());
    match replaced_hold {
        Some((CloseoutWallet::Proxy, wallet, nonce)) => warn!(
            "Close-out {} replaces the record of Proxy wallet {wallet}'s earlier close-out: a signed relayed \
             transaction at relay hub nonce {nonce} may still run",
            job.job_id
        ),
        Some((_, safe, nonce)) => warn!(
            "Close-out {} replaces the record of Safe {safe}'s earlier close-out: a signed Safe transaction at nonce \
             {nonce} may still run",
            job.job_id
        ),
        None => {}
    }
    write_job(world.data_dir(), &job, Some(&slot)).await?;
    let mut event_titles: Vec<String> = Vec::new();
    for call in &dry.plan.calls {
        if !event_titles.contains(&call.event_title) {
            event_titles.push(call.event_title.clone());
        }
    }
    let started = Started { job_id: job.job_id, calls: dry.plan.calls.len(), event_titles };
    info!("Close-out {} started: {} positions in {} batches", job.job_id, started.calls, job.batches.len());
    let run = tokio::spawn(async move { run_job(&*world, &relayer, job, &slot).await });
    Ok((started, run))
}

/// The batch of a Safe or Proxy job whose signed transaction may still run, and its nonce: one that reached signing
/// and didn't end confirmed. A Safe signature never expires and a reverted `execTransaction` leaves its nonce unused;
/// a relayed Proxy request doesn't expire either, and one the hub refused or that reverted leaves the hub's nonce
/// unused. So that batch holds the nonce until the Safe's own nonce, or the hub's nonce for the signer, passes it.
/// Batches are signed one at a time: a job has at most one. A Deposit Wallet batch carries a deadline instead, and
/// holds nothing.
fn signed_unsettled(job: &JobRecord) -> Option<(usize, U256)> {
    if !matches!(CloseoutWallet::of(job.wallet, job.signer), CloseoutWallet::Safe | CloseoutWallet::Proxy) {
        return None;
    }
    job.batches.iter().find_map(|batch| match (batch.nonce, batch.state) {
        (Some(_), BatchState::Confirmed) | (None, _) => None,
        (Some(nonce), _) => Some((batch.index, nonce)),
    })
}

/// An ended Safe or Proxy job's signed batch once the Safe's (or the hub's) nonce has passed its own: settled as any
/// such batch whose nonce was used ([`nonce_used`]), then the job's status with it. Signs nothing.
async fn settle_earlier<W: World>(
    world: &W,
    job: &mut JobRecord,
    index: usize,
    held: &RunSlot,
) -> Result<(), RedeemError> {
    let used_by = match CloseoutWallet::of(job.wallet, job.signer) {
        CloseoutWallet::Proxy => "the relay hub",
        _ => "the Safe",
    };
    info!("Close-out {}: {used_by} has used batch {}'s nonce; settling it", job.job_id, index + 1);
    nonce_used(world, job, index, &BatchCtx::new(held), Some(EARLIER_PROOF_LIMIT)).await?;
    job.status = final_status(&job.batches);
    write_job(world.data_dir(), job, Some(held)).await
}

/// The job file for a checked plan: every batch planned.
fn new_job(dry: &DryRun, now: DateTime<Utc>) -> JobRecord {
    let batches = dry
        .plan
        .batches()
        .enumerate()
        .map(|(index, calls)| BatchRecord {
            index,
            nonce: None,
            deadline: None,
            calls: calls
                .iter()
                .map(|call| CallRecord {
                    position_id: call.position,
                    condition_id: B256::right_padding_from(call.condition.as_slice()),
                    outcome_index: call.outcome_index,
                    amount: call.amount,
                    payout: call.payout,
                    target: call.target,
                    data: call.data.clone(),
                    label: call.label.clone(),
                })
                .collect(),
            state: BatchState::Planned,
            relayer_transaction_id: None,
            tx_hash: None,
            error: None,
            submitted_at: None,
            finished_at: None,
        })
        .collect();
    JobRecord {
        version: JOB_FILE_VERSION,
        job_id: Uuid::new_v4(),
        wallet: dry.wallet,
        signer: dry.signer,
        plan_digest: dry.digest,
        created_at: now.trunc_subsecs(0),
        status: JobStatus::Running,
        batches,
    }
}

/// Sends the batches one at a time until one doesn't end confirmed, then ends the job.
async fn run_job<W: World>(world: &W, relayer: &W::Relayer, mut job: JobRecord, held: &RunSlot) {
    for index in 0..job.batches.len() {
        if let Err(e) = send_batch(world, relayer, &mut job, index, held).await {
            // The file says what may have been sent; the next status read resumes from it.
            error!("Close-out {} stopped: {e}", job.job_id);
            return;
        }
        if job.batches.get(index).is_none_or(|batch| batch.state != BatchState::Confirmed) {
            break;
        }
    }
    end_job(world, &mut job, held).await;
}

/// Sets the job's final status from its batches and saves it.
async fn end_job<W: World>(world: &W, job: &mut JobRecord, held: &RunSlot) {
    job.status = final_status(&job.batches);
    match write_job(world.data_dir(), job, Some(held)).await {
        Ok(()) => info!("Close-out {} ended: {:?}", job.job_id, job.status),
        Err(e) => error!("Close-out {} ended ({:?}) but couldn't be saved: {e}", job.job_id, job.status),
    }
}

fn final_status(batches: &[BatchRecord]) -> JobStatus {
    let any = |state: BatchState| batches.iter().any(|b| b.state == state);
    if any(BatchState::Unknown) || any(BatchState::Expired) || any(BatchState::Signing) || any(BatchState::Submitted) {
        JobStatus::Unknown
    } else if batches.iter().all(|b| b.state == BatchState::Confirmed) {
        JobStatus::Done
    } else {
        // A failed batch, or batches never sent.
        JobStatus::Failed
    }
}

/// Takes one batch's wallet signature out of text that came back from outside, before it is logged or saved. The
/// relayer already hides the builder credentials; this is the one secret-like value only the job knows.
#[derive(Default)]
struct Scrub(Vec<String>);

impl Scrub {
    /// For a 65-byte signature, r ‖ s ‖ v.
    fn of(signature: &[u8; 65]) -> Self {
        let whole = alloy::hex::encode(signature);
        // r and s on their own too: a server may quote either. Longest first, so the whole goes in one piece.
        let parts = [whole.get(..64), whole.get(64..128)].into_iter().flatten().map(str::to_owned).collect::<Vec<_>>();
        let mut hide = vec![whole.clone()];
        hide.extend(parts);
        let upper: Vec<String> = hide.iter().map(|h| h.to_uppercase()).collect();
        hide.extend(upper);
        Self(hide)
    }

    /// `text` without this batch's signature, nor anything shaped like a signature.
    fn text(&self, text: &str) -> String {
        let known =
            self.0.iter().fold(text.to_owned(), |text, hide| text.replace(hide.as_str(), builder_auth::REDACTED));
        hide_signature_shapes(&known)
    }

    /// `error` without this batch's signature in the text a read brought back.
    fn error(&self, error: RedeemError) -> RedeemError {
        match error {
            RedeemError::Transport(text) => RedeemError::Transport(self.text(&text)),
            other => other,
        }
    }
}

/// `0x` and exactly 130 hex digits, not glued to a word before it: the shape of any 65-byte signature. Catches one
/// this run doesn't know (a resumed batch's).
fn hide_signature_shapes(text: &str) -> String {
    const DIGITS: usize = 130;
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find("0x") {
        let (before, from) = rest.split_at(at);
        out.push_str(before);
        let glued = out.chars().next_back().is_some_and(|c| c.is_ascii_alphanumeric());
        let after = from.get(2..).unwrap_or_default();
        let digits = after.bytes().take_while(u8::is_ascii_hexdigit).count();
        match after.get(DIGITS..) {
            Some(tail) if digits == DIGITS && !glued => {
                out.push_str(builder_auth::REDACTED);
                rest = tail;
            }
            _ => {
                out.push_str("0x");
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

/// What handling one batch needs besides the job: its signature to take out of outside text, and the run lock,
/// which every write of the job file holds until the write is done.
struct BatchCtx<'a> {
    scrub: Scrub,
    held: &'a RunSlot,
}

impl<'a> BatchCtx<'a> {
    /// Before signing, or for a batch whose signature this run doesn't know.
    fn new(held: &'a RunSlot) -> Self {
        Self { scrub: Scrub::default(), held }
    }
}

/// A batch as its wallet takes it.
enum Envelope {
    /// A Deposit Wallet batch.
    Batch(relayer::Batch),
    /// A Safe transaction, the Safe checked and its hash alike ([`checked_safe_batch`]).
    Safe(SafeTx),
    /// A relayed Proxy request, the wallet, the relay and the gas checked ([`checked_proxy_batch`]).
    Proxy(RelayRequest),
}

/// A signed batch: its `/submit` body, its signature, and what takes that signature out of outside text.
struct Signed {
    body: String,
    signature: [u8; 65],
    scrub: Scrub,
}

impl Envelope {
    /// The signed `/submit` body from `from`.
    fn sign(&self, signer: &PrivateKeySigner, from: Address, wallet: Address) -> Result<Signed, RedeemError> {
        let signed = |body, signature: [u8; 65]| Signed { body, signature, scrub: Scrub::of(&signature) };
        match self {
            Self::Batch(batch) => relayer::sign_batch(signer, batch).and_then(|signature| {
                let body = relayer::submit_body(from, batch, &signature, SUBMIT_METADATA)?;
                Ok(signed(body, signature.as_bytes()))
            }),
            Self::Safe(tx) => safe::sign(signer, safe::digest(wallet, tx)).and_then(|signature| {
                safe::submit_body(from, wallet, tx, &signature, SUBMIT_METADATA).map(|body| signed(body, signature))
            }),
            Self::Proxy(request) => proxy::sign(signer, request).and_then(|signature| {
                proxy::submit_body(request, wallet, &signature, SUBMIT_METADATA).map(|body| signed(body, signature))
            }),
        }
    }
}

/// One batch: nonce check, (for a Safe) the Safe checked again with its own hash of the batch, (for a Proxy) the
/// wallet, a fresh relay and the gas checked, then the request signed and the relay hub's own check of it, `signing`
/// saved, sign (for a Deposit Wallet or a Safe), submit, then follow it to its end. `Err` only when the file can't be
/// saved, which stops the job where it stands.
async fn send_batch<W: World>(
    world: &W,
    relayer: &W::Relayer,
    job: &mut JobRecord,
    index: usize,
    held: &RunSlot,
) -> Result<(), RedeemError> {
    let none = BatchCtx::new(held);
    let kind = CloseoutWallet::of(job.wallet, job.signer);
    let nonce = match agreed_nonce(world, relayer, kind, job.wallet, job.signer).await {
        Ok(nonce) => nonce,
        Err(e) => return finish(world, job, index, BatchState::Failed, Some(e), &none).await,
    };
    let (wallet, signer) = (job.wallet, job.signer);
    let deadline = unix_secs(world.now()).saturating_add(BATCH_LIFETIME_SECS);
    if deadline > latest_deadline(job.created_at, index) {
        // A suspended host or a clock step: this deadline would make the job file unreadable.
        return finish_text(world, job, index, BatchState::Failed, Some(TOO_LATE_TEXT.to_owned()), &none).await;
    }
    let Some(batch) = job.batches.get(index) else { return Ok(()) };
    let calls = record_calls(&batch.calls);
    let to_sign = match kind {
        CloseoutWallet::DepositWallet => {
            Envelope::Batch(relayer::Batch { wallet, nonce, deadline: U256::from(deadline), calls })
        }
        CloseoutWallet::Safe => match checked_safe_batch(world, wallet, signer, &calls, nonce).await {
            Ok(tx) => Envelope::Safe(tx),
            // Nothing was signed.
            Err(e) => return finish(world, job, index, BatchState::Failed, Some(e), &none).await,
        },
        CloseoutWallet::Proxy => match checked_proxy_batch(world, signer, &calls, nonce).await {
            Ok(request) => Envelope::Proxy(request),
            // Nothing was signed.
            Err(e) => return finish(world, job, index, BatchState::Failed, Some(e), &none).await,
        },
    };
    // A Proxy request is signed in memory and checked by the hub before anything is saved: one the hub would refuse
    // never goes out, and a stop before `signing` is saved leaves nothing holding the nonce. The check is a read, and
    // only the relay the request names can send it, which it does only once the relayer hands it over.
    let presigned = match &to_sign {
        Envelope::Proxy(request) => {
            let signed = match to_sign.sign(world.signer(), signer, wallet) {
                Ok(signed) => signed,
                Err(e) => return finish(world, job, index, BatchState::Failed, Some(e), &none).await,
            };
            if let Err(e) = hub_accepts(world, request, &signed.signature).await {
                let ctx = BatchCtx { scrub: signed.scrub, held };
                return finish(world, job, index, BatchState::Failed, Some(e), &ctx).await;
            }
            Some(signed)
        }
        Envelope::Batch(_) | Envelope::Safe(_) => None,
    };
    let Some(batch) = job.batches.get_mut(index) else { return Ok(()) };
    batch.nonce = Some(nonce);
    batch.deadline = Some(deadline);
    batch.state = BatchState::Signing;
    // Saved before it goes to the relayer: from here on a restart must assume it may have been sent.
    write_job(world.data_dir(), job, Some(held)).await?;

    let signed = match presigned.map_or_else(|| to_sign.sign(world.signer(), signer, wallet), Ok) {
        Ok(signed) => signed,
        Err(e) => return not_sent(world, job, index, e, &none).await,
    };
    let ctx = BatchCtx { scrub: signed.scrub, held };
    let body = signed.body;
    match step(relayer::REQUEST_TIMEOUT, "the relayer's answer to the batch", relayer.submit(&body)).await {
        Ok(reply) => {
            info!("Close-out {} batch {}: the relayer took it as {}", job.job_id, index + 1, reply.transaction_id);
            if let Some(batch) = job.batches.get_mut(index) {
                batch.relayer_transaction_id = Some(reply.transaction_id.clone());
                batch.submitted_at = Some(world.now().trunc_subsecs(0));
            }
            if let Some(failure) = relayer_failure(index, reply.state, None) {
                // Refused on arrival: it never ran, and there is nothing to wait for.
                return failed_after_send(world, job, index, failure, &ctx).await;
            }
            if let Some(batch) = job.batches.get_mut(index) {
                batch.state = BatchState::Submitted;
            }
            write_job(world.data_dir(), job, Some(held)).await?;
            follow(world, relayer, job, index, &reply.transaction_id, &ctx).await
        }
        // The request's headers couldn't be made: it was never sent.
        Err(e @ RedeemError::BuilderKeyUnreadable(_)) => not_sent(world, job, index, e, &ctx).await,
        // A definite refusal: the batch was not taken. Never retried.
        Err(
            e @ (RedeemError::RelayerRejected { .. }
            | RedeemError::RelayerUnauthorized
            | RedeemError::RelayerRateLimited),
        ) => failed_after_send(world, job, index, e, &ctx).await,
        // No answer: it may have been taken. Never sent again; the chain tells.
        Err(e) => {
            let e = ctx.scrub.text(&e.to_string());
            warn!("Close-out {} batch {}: no answer from the relayer ({e}); checking on-chain", job.job_id, index + 1);
            settle_on_chain(world, job, index, &ctx).await
        }
    }
}

/// The relay hub's own check of a signed Proxy request, exactly as signed, as the hub checks it when the relay sends
/// it.
async fn hub_accepts<W: World>(world: &W, request: &RelayRequest, signature: &[u8; 65]) -> Result<(), RedeemError> {
    let check = world.can_relay(request, signature);
    match step(CHAIN_STEP_LIMIT, "the relay hub's check of the batch", check).await? {
        status if status.is_zero() => Ok(()),
        status => Err(RedeemError::RelayHubRefused { status }),
    }
}

/// A batch's calls as the wallet makes them.
fn record_calls(calls: &[CallRecord]) -> Vec<relayer::Call> {
    calls.iter().map(|call| relayer::Call { target: call.target, value: U256::ZERO, data: call.data.clone() }).collect()
}

/// What a mined transaction did with a batch. For a Proxy, anything but `NotThisBatch` is said only of a transaction
/// that asks the hub to run the batch's calls for the signer at the batch's nonce, signed with the signer's key
/// ([`proxy::relays`]).
enum Mined {
    /// It ran the batch. For a Safe: the Safe's `ExecutionSuccess` of the batch's transaction is in it. For a Proxy:
    /// the hub's `TransactionRelayed` with status OK, and the batch's position transfers.
    Ran,
    /// It reverted.
    Reverted,
    /// The Safe ran the batch's transaction and its calls failed (`ExecutionFailure`), or the hub relayed the batch
    /// and its calls failed: the nonce is used. Why, owner-facing.
    CallsFailed(RedeemError),
    /// The hub refused the batch's request (`CanRelayFailed`): nothing ran and its nonce is unused. Why.
    Refused(RedeemError),
    /// It succeeded without the Safe running the batch's transaction, or without the hub relaying it; or, for a
    /// Proxy, it sent the hub another request. Why.
    NotThisBatch(RedeemError),
}

/// The receipt of `tx`, as what it did with batch `index`; `None` while it isn't mined as far as the node knows.
async fn mined<W: World>(world: &W, job: &JobRecord, index: usize, tx: B256) -> Result<Option<Mined>, RedeemError> {
    match CloseoutWallet::of(job.wallet, job.signer) {
        CloseoutWallet::DepositWallet => {
            let receipt = world.receipt(tx).await?;
            Ok(receipt.map(|receipt| if receipt.success { Mined::Ran } else { Mined::Reverted }))
        }
        CloseoutWallet::Safe => {
            let digest = safe_batch_digest(job, index)?;
            let receipt = world.safe_receipt(tx).await?;
            Ok(receipt.map(|receipt| match safe::execution(&receipt.logs, job.wallet, digest) {
                _ if !receipt.status.success => Mined::Reverted,
                safe::Execution::Succeeded => Mined::Ran,
                safe::Execution::Failed => Mined::CallsFailed(RedeemError::SafeCallsFailed { tx }),
                safe::Execution::NotSeen => Mined::NotThisBatch(RedeemError::SafeTxNotRun { tx }),
            }))
        }
        CloseoutWallet::Proxy => {
            let positions = batch_positions(job, index)?;
            let (data, nonce) = proxy_batch_request(job, index)?;
            let (receipt, sent) = tokio::join!(world.safe_receipt(tx), world.transaction(tx));
            let Some(receipt) = receipt? else { return Ok(None) };
            let sent = sent?.ok_or_else(|| RedeemError::Transport(format!("transaction {tx} isn't known yet")))?;
            // The hub's events about the signer say nothing of this batch unless the transaction asks the hub to run
            // the batch's calls for the signer at its nonce, signed with the signer's key: another request of the
            // signer's, or an earlier one for the same positions, would read the same.
            if !proxy::relays(&sent, job.signer, &data, nonce) {
                return Ok(Some(Mined::NotThisBatch(RedeemError::ProxyTxNotRelayed { tx })));
            }
            Ok(Some(match proxy::relayed(&receipt.logs, job.signer, job.wallet, &positions) {
                _ if !receipt.status.success => Mined::Reverted,
                Relayed::Ran => Mined::Ran,
                Relayed::CallsFailed => Mined::CallsFailed(RedeemError::ProxyCallsFailed { tx }),
                Relayed::Refused => Mined::Refused(RedeemError::ProxyRelayRefused { tx }),
                Relayed::NotSeen => Mined::NotThisBatch(RedeemError::ProxyTxNotRelayed { tx }),
            }))
        }
    }
}

/// The (position id, amount) each call of batch `index` redeems: the transfers a relayed run of it must show.
fn batch_positions(job: &JobRecord, index: usize) -> Result<Vec<(U256, U256)>, RedeemError> {
    let batch = job.batches.get(index).ok_or_else(|| RedeemError::JobFile(format!("no batch {}", index + 1)))?;
    Ok(batch.calls.iter().map(|call| (call.position_id.as_u256(), call.amount)).collect())
}

/// The factory calldata and hub nonce batch `index` of a Proxy job was signed with, made again from its calls and
/// nonce as [`checked_proxy_batch`] made them: the job file needn't hold them.
fn proxy_batch_request(job: &JobRecord, index: usize) -> Result<(Bytes, U256), RedeemError> {
    let batch = job.batches.get(index).ok_or_else(|| RedeemError::JobFile(format!("no batch {}", index + 1)))?;
    let nonce = batch.nonce.ok_or_else(|| RedeemError::JobFile(format!("batch {} has no nonce", index + 1)))?;
    Ok((proxy::proxy_data(&record_calls(&batch.calls))?, nonce))
}

/// The relayed request of a Proxy batch at `nonce`, once the wallet still has Polymarket's Proxy wallet code, the
/// relayer, asked again for this very request, names a relay at that nonce, and Polygon's estimate of the batch gives
/// a gas limit within the bot's ceiling. Signs nothing.
async fn checked_proxy_batch<W: World>(
    world: &W,
    signer: Address,
    calls: &[relayer::Call],
    nonce: U256,
) -> Result<RelayRequest, RedeemError> {
    let data = proxy::proxy_data(calls)?;
    let (code, payload, gas) = tokio::join!(
        step(CHAIN_STEP_LIMIT, "the wallet's code", world.wallet_code()),
        step(relayer::REQUEST_TIMEOUT, "the relayer's relay for this request", world.relay_payload(signer)),
        step(CHAIN_STEP_LIMIT, "the batch's gas estimate", world.proxy_gas(&data)),
    );
    if code? != proxy::PROXY_RUNTIME {
        return Err(RedeemError::UnsupportedWallet(super::NOT_A_POLYMARKET_PROXY));
    }
    let payload = payload?;
    if payload.nonce != nonce {
        return Err(RedeemError::NonceMismatch { relayer: payload.nonce, chain: nonce });
    }
    let gas_limit = match gas? {
        Ok(estimate) => proxy::gas_limit(estimate)?,
        Err(why) => return Err(RedeemError::ProxyTestRunFailed(why)),
    };
    Ok(RelayRequest { from: signer, data, gas_limit, nonce, relay: payload.relay })
}

/// The digest batch `index` of a Safe job was signed over, made again from its calls and nonce as
/// [`checked_safe_tx`] made it: the job file needn't hold it.
fn safe_batch_digest(job: &JobRecord, index: usize) -> Result<B256, RedeemError> {
    let batch = job.batches.get(index).ok_or_else(|| RedeemError::JobFile(format!("no batch {}", index + 1)))?;
    let nonce = batch.nonce.ok_or_else(|| RedeemError::JobFile(format!("batch {} has no nonce", index + 1)))?;
    let tx = safe::safe_tx(&record_calls(&batch.calls), nonce)?;
    Ok(safe::digest(job.wallet, &tx))
}

/// The nonce the next batch must carry: the relayer's and the chain's must agree. A node that hasn't caught up with
/// the last batch yet (chain behind the relayer) is read again, a few times, before that counts as a mismatch.
async fn agreed_nonce<W: World>(
    world: &W,
    relayer: &W::Relayer,
    kind: CloseoutWallet,
    wallet: Address,
    signer: Address,
) -> Result<U256, RedeemError> {
    let (relayer_nonce, chain_nonce) = tokio::join!(
        step(relayer::REQUEST_TIMEOUT, "the relayer's wallet nonce", relayer_nonce(world, relayer, kind, signer)),
        step(CHAIN_STEP_LIMIT, "the wallet's nonce", wallet_nonce(world, kind, wallet, signer)),
    );
    let relayer_nonce = relayer_nonce?;
    let mut chain = chain_nonce?;
    for _ in 0..LAG_REREADS {
        if chain >= relayer_nonce {
            break;
        }
        tokio::time::sleep(LAG_REREAD_GAP).await;
        chain = step(CHAIN_STEP_LIMIT, "the wallet's nonce", wallet_nonce(world, kind, wallet, signer)).await?;
    }
    if chain == relayer_nonce {
        Ok(chain)
    } else {
        Err(RedeemError::NonceMismatch { relayer: relayer_nonce, chain })
    }
}

/// The wallet's own nonce on-chain: a Deposit Wallet's (read with its owner and pause state), a Safe's, or for a
/// Proxy wallet the relay hub's nonce for its signer.
async fn wallet_nonce<W: World>(
    world: &W,
    kind: CloseoutWallet,
    wallet: Address,
    signer: Address,
) -> Result<U256, RedeemError> {
    match kind {
        CloseoutWallet::DepositWallet => world.wallet_state(wallet).await.map(|state| state.nonce),
        CloseoutWallet::Safe => world.safe_nonce(wallet).await,
        CloseoutWallet::Proxy => world.hub_nonce(signer).await,
    }
}

/// The nonce the relayer expects next from `signer`'s wallet of `kind`. A Proxy's is the hub nonce of the relay
/// payload, which needs no builder key.
async fn relayer_nonce<W: World>(
    world: &W,
    relayer: &W::Relayer,
    kind: CloseoutWallet,
    signer: Address,
) -> Result<U256, RedeemError> {
    match kind {
        CloseoutWallet::DepositWallet => relayer.wallet_nonce(signer).await,
        CloseoutWallet::Safe => relayer.safe_nonce(signer).await,
        CloseoutWallet::Proxy => world.relay_payload(signer).await.map(|payload| payload.nonce),
    }
}

/// A submitted batch's relayer status, from the endpoint for its kind of wallet.
async fn relayer_status<R: RelayerApi>(relayer: &R, kind: CloseoutWallet, id: &str) -> Result<RelayerTx, RedeemError> {
    match kind {
        CloseoutWallet::DepositWallet => relayer.transaction(id).await,
        CloseoutWallet::Safe | CloseoutWallet::Proxy => relayer.safe_transaction(id).await,
    }
}

/// `STATE_FAILED` or `STATE_INVALID` as the batch's failure; `None` for any other state.
fn relayer_failure(index: usize, state: RelayerState, error: Option<String>) -> Option<RedeemError> {
    matches!(state, RelayerState::Failed | RelayerState::Invalid).then(|| RedeemError::BatchFailed {
        batch: index,
        state: state.to_string(),
        message: error.unwrap_or_else(|| "no reason given".to_owned()),
    })
}

/// Follows a submitted batch until `deadline + 60 s`: its relayer status every 2 s until confirmed with a
/// transaction hash, then that transaction's receipt every 2 s until it is found. Whatever is still open when the
/// window closes, or once the relayer refuses to answer (401, 429, any other refusal), is settled on chain.
async fn follow<W: World>(
    world: &W,
    relayer: &W::Relayer,
    job: &mut JobRecord,
    index: usize,
    transaction_id: &str,
    ctx: &BatchCtx<'_>,
) -> Result<(), RedeemError> {
    let Some(deadline) = job.batches.get(index).and_then(|b| b.deadline) else {
        return finish(world, job, index, BatchState::Unknown, None, ctx).await;
    };
    let poll_until = deadline.saturating_add(DEADLINE_GRACE_SECS);
    let kind = CloseoutWallet::of(job.wallet, job.signer);
    let mut mined_in: Option<B256> = None;
    loop {
        if let Some(tx) = mined_in {
            match step(CHAIN_STEP_LIMIT, "the transaction receipt", mined(world, job, index, tx)).await {
                Ok(Some(Mined::Ran)) => return burned(world, job, index, ctx).await,
                Ok(Some(Mined::Reverted)) => {
                    let reverted = RedeemError::ReceiptReverted { tx };
                    return failed_after_send(world, job, index, reverted, ctx).await;
                }
                Ok(Some(Mined::CallsFailed(failed))) => {
                    return finish(world, job, index, BatchState::Failed, Some(failed), ctx).await;
                }
                // Nothing ran, and the hub may still relay the signed request.
                Ok(Some(Mined::Refused(refused))) => return failed_after_send(world, job, index, refused, ctx).await,
                // The relayer named a transaction that didn't run the batch, which may still run.
                Ok(Some(Mined::NotThisBatch(elsewhere))) => {
                    return finish(world, job, index, BatchState::Unknown, Some(elsewhere), ctx).await;
                }
                // Not mined as far as this node knows yet, or no node answered: ask again.
                Ok(None) => {}
                Err(e) => warn!("Close-out {} batch {}: {}", job.job_id, index + 1, ctx.scrub.text(&e.to_string())),
            }
        } else {
            let status = relayer_status(relayer, kind, transaction_id);
            match step(relayer::REQUEST_TIMEOUT, "the relayer's transaction status", status).await {
                Ok(tx) => {
                    if let Some(failure) = relayer_failure(index, tx.state, tx.error) {
                        return failed_after_send(world, job, index, failure, ctx).await;
                    }
                    if let (RelayerState::Confirmed, Some(hash)) = (tx.state, tx.tx_hash) {
                        mined_in = Some(hash);
                        if let Some(batch) = job.batches.get_mut(index) {
                            batch.tx_hash = Some(hash);
                        }
                        continue;
                    }
                }
                // An outage, or an id the relayer doesn't know yet just after the submit: keep asking until the
                // window closes.
                Err(
                    e @ (RedeemError::Transport(_)
                    | RedeemError::Timeout(_)
                    | RedeemError::RelayerRejected { status: 404, .. }),
                ) => {
                    warn!("Close-out {} batch {}: {}", job.job_id, index + 1, ctx.scrub.text(&e.to_string()));
                }
                // A refusal: asking again every 2 s would only repeat it.
                Err(e) => {
                    let e = ctx.scrub.text(&e.to_string());
                    warn!("Close-out {} batch {}: the relayer refused ({e}); checking on-chain", job.job_id, index + 1);
                    return settle_on_chain(world, job, index, ctx).await;
                }
            }
        }
        if unix_secs(world.now()) >= poll_until {
            return settle_on_chain(world, job, index, ctx).await;
        }
        tokio::time::sleep(POLL_EVERY).await;
    }
}

/// Settles a batch that may or may not have run, from the chain alone: the wallet's nonce moved past the batch's, so
/// it ran (then its balances say whether it was this batch); or its deadline (plus grace) passed with the nonce
/// unmoved, so it never can. Waits for one or the other. A Safe transaction or a relayed Proxy request has no
/// deadline: one still unmoved then is unknown, as it may still run; and a Safe's or the hub's nonce that moved
/// settles the batch only with its receipt ([`nonce_used`]).
async fn settle_on_chain<W: World>(
    world: &W,
    job: &mut JobRecord,
    index: usize,
    ctx: &BatchCtx<'_>,
) -> Result<(), RedeemError> {
    let Some((nonce, deadline)) = job.batches.get(index).and_then(|b| b.nonce.zip(b.deadline)) else {
        return finish(world, job, index, BatchState::Unknown, None, ctx).await;
    };
    let kind = CloseoutWallet::of(job.wallet, job.signer);
    let settle_at = deadline.saturating_add(DEADLINE_GRACE_SECS);
    loop {
        // Only a read asked after the grace ended can prove the batch is dead: one begun earlier may answer from a
        // block before the deadline, however late it returns.
        let asked_at = unix_secs(world.now());
        let read =
            step(CHAIN_STEP_LIMIT, "the wallet's nonce", wallet_nonce(world, kind, job.wallet, job.signer)).await;
        let past = asked_at >= settle_at;
        match read {
            Ok(chain) if chain > nonce => {
                return match kind {
                    CloseoutWallet::DepositWallet => burned(world, job, index, ctx).await,
                    CloseoutWallet::Safe | CloseoutWallet::Proxy => nonce_used(world, job, index, ctx, None).await,
                };
            }
            Ok(_) if past && kind == CloseoutWallet::Safe => {
                let unsettled = Some(SAFE_UNSETTLED_TEXT.to_owned());
                return finish_text(world, job, index, BatchState::Unknown, unsettled, ctx).await;
            }
            Ok(_) if past && kind == CloseoutWallet::Proxy => {
                let unsettled = Some(PROXY_UNSETTLED_TEXT.to_owned());
                return finish_text(world, job, index, BatchState::Unknown, unsettled, ctx).await;
            }
            Ok(_) if past => return finish(world, job, index, BatchState::Expired, None, ctx).await,
            Err(e) if past => return finish(world, job, index, BatchState::Unknown, Some(e), ctx).await,
            Ok(_) => {}
            Err(e) => warn!("Close-out {} batch {}: {e}", job.job_id, index + 1),
        }
        let left = settle_at.saturating_sub(unix_secs(world.now())).max(1);
        tokio::time::sleep(CHAIN_RECHECK.min(Duration::from_secs(left))).await;
    }
}

/// A Safe or Proxy batch whose nonce the Safe (or the hub, for the signer) has used: some transaction used it, which
/// proves nothing about this batch. So it is confirmed only from the receipt of the transaction the relayer named,
/// once that shows the Safe running this batch's transaction, or the hub relaying this batch (then its balances must
/// read 0 too), and failed when it shows the batch's calls failing. Anything else is unknown, and so is a proof whose
/// reads don't end within `proof_limit`, when one is given. A node that hasn't caught up yet is read again, a few
/// times.
async fn nonce_used<W: World>(
    world: &W,
    job: &mut JobRecord,
    index: usize,
    ctx: &BatchCtx<'_>,
    proof_limit: Option<Duration>,
) -> Result<(), RedeemError> {
    let reads = used_by(world, job, index, &ctx.scrub);
    let proof = match proof_limit {
        Some(limit) => tokio::time::timeout(limit, reads).await.unwrap_or_else(|_| {
            warn!("Close-out {} batch {}: no proof of what used its nonce within {limit:?}", job.job_id, index + 1);
            UsedBy::Unproven
        }),
        None => reads.await,
    };
    match proof {
        UsedBy::Batch => burned(world, job, index, ctx).await,
        UsedBy::BatchFailed(failed) => finish(world, job, index, BatchState::Failed, Some(failed), ctx).await,
        UsedBy::Unproven => {
            let unproven = match CloseoutWallet::of(job.wallet, job.signer) {
                CloseoutWallet::Proxy => PROXY_UNPROVEN_TEXT,
                _ => SAFE_UNPROVEN_TEXT,
            };
            finish_text(world, job, index, BatchState::Unknown, Some(unproven.to_owned()), ctx).await
        }
    }
}

/// What the receipt of the transaction the relayer named for batch `index` proves of the batch, once its nonce was
/// used.
enum UsedBy {
    /// It ran the batch ([`Mined::Ran`]).
    Batch,
    /// It ran the batch and the batch's calls failed. Why, owner-facing.
    BatchFailed(RedeemError),
    /// Nothing: no transaction was named, it did something else, or it couldn't be read.
    Unproven,
}

/// [`nonce_used`]'s reads of the transaction the relayer named for batch `index`. Reads only.
async fn used_by<W: World>(world: &W, job: &JobRecord, index: usize, scrub: &Scrub) -> UsedBy {
    let Some(tx) = job.batches.get(index).and_then(|b| b.tx_hash) else { return UsedBy::Unproven };
    for read in 0..=LAG_REREADS {
        if read > 0 {
            tokio::time::sleep(LAG_REREAD_GAP).await;
        }
        match step(CHAIN_STEP_LIMIT, "the transaction receipt", mined(world, job, index, tx)).await {
            Ok(Some(Mined::Ran)) => return UsedBy::Batch,
            Ok(Some(Mined::CallsFailed(failed))) => return UsedBy::BatchFailed(failed),
            // It didn't run the batch: whatever used the nonce is another transaction.
            Ok(Some(Mined::Reverted | Mined::Refused(_) | Mined::NotThisBatch(_))) => return UsedBy::Unproven,
            Ok(None) => {}
            Err(e) => warn!("Close-out {} batch {}: {}", job.job_id, index + 1, scrub.text(&e.to_string())),
        }
    }
    UsedBy::Unproven
}

/// The batch ran: confirmed when every one of its balances reads 0, else unknown. A node that hasn't caught up yet is
/// read again, a few times, before that.
async fn burned<W: World>(world: &W, job: &mut JobRecord, index: usize, ctx: &BatchCtx<'_>) -> Result<(), RedeemError> {
    let ids: Vec<PositionId> =
        job.batches.get(index).map(|b| b.calls.iter().map(|c| c.position_id).collect()).unwrap_or_default();
    let mut last = None;
    for read in 0..=LAG_REREADS {
        if read > 0 {
            tokio::time::sleep(LAG_REREAD_GAP).await;
        }
        match step(CHAIN_STEP_LIMIT, "position balances", world.balances(job.wallet, &ids)).await {
            Ok(balances) if ids.iter().all(|id| balances.get(id).is_some_and(U256::is_zero)) => {
                return finish(world, job, index, BatchState::Confirmed, None, ctx).await;
            }
            Ok(_) => {
                last = Some(RedeemError::Transport(
                    "the wallet's nonce moved on, but it still holds some of these positions".to_owned(),
                ));
            }
            Err(e) => last = Some(e),
        }
    }
    finish(world, job, index, BatchState::Unknown, last, ctx).await
}

/// Ends a batch that failed before anything left the bot. A Safe or Proxy batch also gives up its nonce and its follow
/// window: no signature of it reached the relayer, so nothing can run at that nonce and nothing holds it.
async fn not_sent<W: World>(
    world: &W,
    job: &mut JobRecord,
    index: usize,
    error: RedeemError,
    ctx: &BatchCtx<'_>,
) -> Result<(), RedeemError> {
    if matches!(CloseoutWallet::of(job.wallet, job.signer), CloseoutWallet::Safe | CloseoutWallet::Proxy) {
        if let Some(batch) = job.batches.get_mut(index) {
            batch.nonce = None;
            batch.deadline = None;
        }
    }
    finish(world, job, index, BatchState::Failed, Some(error), ctx).await
}

/// Ends a batch that was sent and refused, failed or reverted. A Safe's signed transaction or a Proxy's relayed
/// request may still run after that (neither expires, and a failed, refused or reverted run leaves the nonce
/// unused), so the owner is told so, not only that it failed.
async fn failed_after_send<W: World>(
    world: &W,
    job: &mut JobRecord,
    index: usize,
    error: RedeemError,
    ctx: &BatchCtx<'_>,
) -> Result<(), RedeemError> {
    let nonce = job.batches.get(index).and_then(|b| b.nonce);
    let text = match (CloseoutWallet::of(job.wallet, job.signer), nonce) {
        (CloseoutWallet::Safe, Some(nonce)) => format!(
            "{error} The signed Safe transaction at nonce {nonce} hasn't settled and may still run until the \
             Safe's nonce moves past it. Check polymarket.com before trying again."
        ),
        (CloseoutWallet::Proxy, Some(nonce)) => format!(
            "{error} The signed relayed transaction at relay hub nonce {nonce} hasn't settled and may still run \
             until the relay hub's nonce for this signer moves past it. Check polymarket.com before trying again."
        ),
        _ => return finish(world, job, index, BatchState::Failed, Some(error), ctx).await,
    };
    finish_text(world, job, index, BatchState::Failed, Some(text), ctx).await
}

/// Ends batch `index` in `state`, with the owner-facing error if any (the batch's signature taken out), and saves the
/// job.
async fn finish<W: World>(
    world: &W,
    job: &mut JobRecord,
    index: usize,
    state: BatchState,
    error: Option<RedeemError>,
    ctx: &BatchCtx<'_>,
) -> Result<(), RedeemError> {
    finish_text(world, job, index, state, error.map(|e| e.to_string()), ctx).await
}

/// [`finish`] with the error as text.
async fn finish_text<W: World>(
    world: &W,
    job: &mut JobRecord,
    index: usize,
    state: BatchState,
    error: Option<String>,
    ctx: &BatchCtx<'_>,
) -> Result<(), RedeemError> {
    let error = error.map(|e| ctx.scrub.text(&e));
    if let Some(batch) = job.batches.get_mut(index) {
        match (&error, state) {
            (Some(e), _) => warn!("Close-out {} batch {}: {state:?}: {e}", job.job_id, index + 1),
            (None, BatchState::Confirmed) => info!("Close-out {} batch {}: confirmed", job.job_id, index + 1),
            (None, _) => warn!("Close-out {} batch {}: {state:?}", job.job_id, index + 1),
        }
        batch.state = state;
        batch.error = error;
        batch.finished_at = Some(world.now().trunc_subsecs(0));
    }
    write_job(world.data_dir(), job, Some(ctx.held)).await
}

/// One run step, bounded. The relayer and RPC clients bound themselves too; this also bounds whatever stands in
/// for them.
async fn step<T>(
    within: Duration,
    what: &'static str,
    call: impl Future<Output = Result<T, RedeemError>>,
) -> Result<T, RedeemError> {
    tokio::time::timeout(within, call).await.map_err(|_| RedeemError::Timeout(what))?
}

/// Unix seconds; a clock before 1970 counts as 1970.
fn unix_secs(at: DateTime<Utc>) -> u64 {
    u64::try_from(at.timestamp()).unwrap_or(0)
}

async fn resume_in<W: World>(world: Arc<W>) -> Result<Option<tokio::task::JoinHandle<()>>, RedeemError> {
    // Most status polls find nothing to do; they never touch the lock, so they can't get in a start's way.
    let Some(job) = read_job(world.data_dir(), world.now()).await?.filter(|job| job.status == JobStatus::Running)
    else {
        return Ok(None);
    };
    if !is_ours(&*world, &job) {
        // Its batches were signed by another key for another wallet: this bot's reads and relayer key would settle
        // it wrongly. Left as it is until that wallet is back.
        warn!(
            "Close-out {} of wallet {} (signer {}) is unfinished; this bot now uses another wallet, so it is left \
             as it is",
            job.job_id, job.wallet, job.signer
        );
        return Ok(None);
    }
    // Held: a task (of this process or another) is running the job, so nothing was interrupted.
    let Some(slot) = RunSlot::claim(world.data_dir()).await? else { return Ok(None) };
    // Read again under the lock: it may have ended in between.
    let job = read_job(world.data_dir(), world.now()).await?;
    let Some(mut job) = job.filter(|job| job.status == JobStatus::Running) else { return Ok(None) };
    warn!("Close-out {} was interrupted; finding out what became of its open batch", job.job_id);
    Ok(Some(tokio::spawn(async move {
        if let Err(e) = settle_interrupted(&*world, &mut job, &slot).await {
            error!("Close-out {} couldn't be finished: {e}", job.job_id);
            return;
        }
        end_job(&*world, &mut job, &slot).await;
    })))
}

/// The open batch of an interrupted job, settled. Signs nothing. Its signature was never stored, so nothing can be
/// taken out of what the relayer says: the relayer never sees it again.
/// The job was made by the bot's current wallet and signer.
fn is_ours<W: World>(world: &W, job: &JobRecord) -> bool {
    job.wallet == world.wallet() && job.signer == world.signer().address()
}

async fn settle_interrupted<W: World>(world: &W, job: &mut JobRecord, held: &RunSlot) -> Result<(), RedeemError> {
    let none = BatchCtx::new(held);
    let open = job.batches.iter().position(|b| matches!(b.state, BatchState::Signing | BatchState::Submitted));
    let Some(index) = open else { return Ok(()) };
    let submitted = job
        .batches
        .get(index)
        .filter(|b| b.state == BatchState::Submitted)
        .and_then(|b| b.relayer_transaction_id.clone());
    let Some(id) = submitted else { return settle_on_chain(world, job, index, &none).await };
    match world.stored_relayer().await {
        Ok(Some(relayer)) => follow(world, &relayer, job, index, &id, &none).await,
        Ok(None) => settle_on_chain(world, job, index, &none).await,
        Err(e) => {
            warn!("Close-out {}: can't ask the relayer ({e}); checking on-chain", job.job_id);
            settle_on_chain(world, job, index, &none).await
        }
    }
}

/// The latest deadline batch `index` of a job begun at `created_at` may carry. Batches are signed one after another,
/// each with 10 minutes to run: an hour each is far more than any takes. Later batches get later hours. The writer
/// never signs past it, so the reader can refuse anything beyond.
fn latest_deadline(created_at: DateTime<Utc>, index: usize) -> u64 {
    let hours = u64::try_from(index).unwrap_or(u64::MAX).saturating_add(1);
    unix_secs(created_at).saturating_add(hours.saturating_mul(BATCH_HOUR_SECS))
}

fn job_path(data_dir: &Path) -> PathBuf {
    data_dir.join(JOB_FILE)
}

async fn read_job(data_dir: &Path, now: DateTime<Utc>) -> Result<Option<JobRecord>, RedeemError> {
    let path = job_path(data_dir);
    // Not `read` alone: a dangling closeout.json link would read as "no job".
    match tokio::fs::symlink_metadata(&path).await {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(RedeemError::JobFile(e.to_string())),
        Ok(_) => {}
    }
    let bytes = tokio::fs::read(&path).await.map_err(|e| RedeemError::JobFile(e.to_string()))?;
    let job: JobRecord = serde_json::from_slice(&bytes).map_err(|e| RedeemError::JobFile(e.to_string()))?;
    check_job(&job, now).map_err(RedeemError::JobFile)?;
    Ok(Some(job))
}

/// What every job this bot writes looks like. Anything else was not written by it, and the run and restart rules
/// can't be applied to it safely.
fn check_job(job: &JobRecord, now: DateTime<Utc>) -> Result<(), String> {
    if job.version != JOB_FILE_VERSION {
        return Err(format!("version {} is not one this bot reads", job.version));
    }
    if job.batches.is_empty() || job.batches.len() > MAX_BATCHES {
        return Err(format!("it has {} batches", job.batches.len()));
    }
    if job.created_at > now + chrono::Duration::seconds(CLOCK_SLACK_SECS) {
        return Err(format!("it was begun in the future ({})", job.created_at));
    }
    let mut open = 0;
    for (position, batch) in job.batches.iter().enumerate() {
        let n = position + 1;
        if batch.index != position {
            return Err(format!("batch {n} is numbered {}", batch.index));
        }
        if batch.calls.is_empty() || batch.calls.len() > MAX_CALLS_PER_BATCH {
            return Err(format!("batch {n} has {} calls", batch.calls.len()));
        }
        if batch.deadline.is_some_and(|deadline| deadline > latest_deadline(job.created_at, position)) {
            return Err(format!("batch {n}'s deadline is too far after the job began"));
        }
        if matches!(batch.state, BatchState::Signing | BatchState::Submitted) {
            open += 1;
            if batch.nonce.is_none() || batch.deadline.is_none() {
                return Err(format!("batch {n} is {:?} without its nonce and deadline", batch.state));
            }
            if batch.state == BatchState::Submitted && batch.relayer_transaction_id.is_none() {
                return Err(format!("batch {n} is submitted without its transaction id"));
            }
        }
    }
    if open > 1 {
        return Err(format!("{open} batches are in flight at once"));
    }
    if open > 0 && job.status != JobStatus::Running {
        return Err(format!("a {:?} job has a batch in flight", job.status));
    }
    Ok(())
}

/// Atomic, 0600, fsynced. `held`, the run lock of the task writing, stays held until the write is done, even if that
/// task is dropped meanwhile: the blocking write can't be stopped, and another run must not start under it.
async fn write_job(data_dir: &Path, job: &JobRecord, held: Option<&RunSlot>) -> Result<(), RedeemError> {
    let bytes = serde_json::to_vec_pretty(job).map_err(|e| RedeemError::JobFile(e.to_string()))?;
    let path = job_path(data_dir);
    let held = held.cloned();
    tokio::task::spawn_blocking(move || {
        let written = crate::fsutil::write_private_atomic(&path, &bytes);
        drop(held);
        written
    })
    .await
    .map_err(|e| RedeemError::JobFile(e.to_string()))?
    .map_err(|e| RedeemError::JobFile(format!("{e:#}")))
}

/// The right to run the job of one data directory: an exclusive lock on `closeout.lock`, so a second task, in this
/// process or another, can't run or resume the same job. Released when the last copy is dropped (the file is
/// closed); job file writes hold a copy until they finish.
#[derive(Clone)]
struct RunSlot {
    _lock: Arc<std::fs::File>,
}

impl RunSlot {
    /// `None` while another holds it.
    async fn claim(data_dir: &Path) -> Result<Option<Self>, RedeemError> {
        let path = data_dir.join(LOCK_FILE);
        tokio::task::spawn_blocking(move || Self::claim_blocking(&path))
            .await
            .map_err(|e| RedeemError::JobFile(e.to_string()))?
    }

    fn claim_blocking(path: &Path) -> Result<Option<Self>, RedeemError> {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(false);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let file = options.open(path).map_err(|e| RedeemError::JobFile(format!("{}: {e}", path.display())))?;
        match file.try_lock() {
            Ok(()) => Ok(Some(Self { _lock: Arc::new(file) })),
            Err(std::fs::TryLockError::WouldBlock) => Ok(None),
            Err(std::fs::TryLockError::Error(e)) => {
                Err(RedeemError::JobFile(format!("can't lock {}: {e}", path.display())))
            }
        }
    }
}

/// Addresses in their EIP-55 checksum form.
mod checksummed {
    use alloy::primitives::Address;
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(address: &Address, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&address.to_checksum(None))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Address, D::Error> {
        let text = String::deserialize(d)?;
        text.parse().map_err(serde::de::Error::custom)
    }
}

/// A uint256 as a decimal string.
mod decimal {
    use alloy::primitives::U256;
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(value: &U256, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&value.to_string())
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<U256, D::Error> {
        let text = String::deserialize(d)?;
        parse(&text).map_err(serde::de::Error::custom)
    }

    /// Digits only: no sign, no `0x`, no `_`.
    pub fn parse(text: &str) -> Result<U256, String> {
        if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
            return Err(format!("{text:?} is not a decimal number"));
        }
        U256::from_str_radix(text, 10).map_err(|e| format!("{text:?}: {e}"))
    }
}

/// An optional uint256 as a decimal string or `null`.
mod decimal_opt {
    use alloy::primitives::U256;
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(value: &Option<U256>, s: S) -> Result<S::Ok, S::Error> {
        match value {
            Some(value) => s.serialize_str(&value.to_string()),
            None => s.serialize_none(),
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Option<U256>, D::Error> {
        Option::<String>::deserialize(d)?
            .map(|text| super::decimal::parse(&text))
            .transpose()
            .map_err(serde::de::Error::custom)
    }
}

/// A position id as its decimal string.
mod position_decimal {
    use serde::{Deserialize, Deserializer, Serializer};

    use crate::redeem::plan::PositionId;

    pub fn serialize<S: Serializer>(id: &PositionId, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&id.to_string())
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<PositionId, D::Error> {
        let text = String::deserialize(d)?;
        PositionId::parse(&text).map_err(|why| serde::de::Error::custom(format!("position id {text:?}: {why}")))
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{HashSet, VecDeque};
    use std::sync::Mutex;

    use alloy::primitives::{address, keccak256};

    use super::*;
    use crate::redeem::chain::ReceiptLog;
    use crate::redeem::{Refusal, MAX_CALLS_PER_BATCH, ROUTER};

    const WALLET: Address = address!("0x3393b07edc7ba5180db56eb0c64f8eb3ed018537");
    /// The test wallet's "<20 · Yes" token: module 2 (neg-risk), outcome 0.
    const ELON_YES: &str = "1354238843633885667946301270183060488702138738987191808289943543684087676928";
    const EVENT: &str = "Elon Musk # tweets December 8 - December 15, 2026?";
    /// 10 shares in base units.
    const TEN: u64 = 10_000_000;
    const START_NONCE: u64 = 7;
    const RELAYER_FAILURE: &str = "execution reverted: BatchCallFailed";
    const KEY_UNREADABLE: &str = "the stored builder secret isn't valid base64";
    /// The relay Polymarket's relayer names for Proxy requests in these tests.
    const RELAY: Address = address!("0x4da9395388791c22684e03779c3de10934eb9cfb");
    /// Polygon's gas estimate of a Proxy batch in these tests: a gas limit of 1,200,000.
    const PROXY_GAS: u64 = 1_000_000;
    /// The bot's signer in every test: a fixed throwaway key, so stored jobs can name it.
    fn test_signer() -> PrivateKeySigner {
        PrivateKeySigner::from_bytes(&B256::repeat_byte(0x11)).unwrap()
    }

    /// The fake clock's start: in the past, as every real job's `created_at` is.
    const BASE: &str = "2026-12-01T10:00:00Z";

    // ── Fixture ────────────────────────────────────────────────────────────────

    /// The `k`-th bucket of the Elon event (its own condition), Yes.
    fn elon(k: u64) -> PositionId {
        let base = U256::from_str_radix(ELON_YES, 10).unwrap();
        PositionId::parse(&(base + U256::from(k) * U256::from(256)).to_string()).unwrap()
    }

    /// A Data API row exactly as Polymarket shapes it for `id`.
    fn row(id: PositionId) -> portfolio::Position {
        let condition = format!("0x{}00", hex::encode(id.condition()));
        let k = id.condition().as_slice()[30];
        serde_json::from_value(serde_json::json!({
            "token_id": id.to_string(), "condition_id": condition, "current_size": 10.0,
            "status": "REDEEMABLE", "redeemable": true, "negative_risk": true,
            "metadata": { "module": "neg_risk", "module_id": id.module_byte() },
            "title": format!("Will Elon Musk post bucket {k} tweets?"),
            "event_title": EVENT,
            "group_item_title": format!("b{k:02}"),
            "outcome": "Yes",
            "outcome_index": id.outcome_index(),
        }))
        .unwrap()
    }

    fn ids(n: u64) -> Vec<PositionId> {
        (0..n).map(elon).collect()
    }

    fn select(ids: &[PositionId]) -> Selection {
        Selection::parse(&ids.iter().map(ToString::to_string).collect::<Vec<_>>()).unwrap()
    }

    /// A data directory that is removed when the test ends.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!("polyfarmer-closeout-job-{}", Uuid::new_v4()));
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// What the fake relayer does with the next `/submit`.
    #[derive(Debug, Clone, Copy)]
    enum Submit {
        /// Takes it and runs it on the fake chain: nonce + 1, the batch's balances 0, receipt status 1.
        Execute,
        /// Takes it, then reports `STATE_FAILED` with [`RELAYER_FAILURE`]; the chain doesn't move.
        Fail,
        /// Answers 429.
        RateLimited,
        /// Runs it, but the answer never arrives (`Timeout`).
        TimeoutAfterExecute,
        /// Never sees it (`Timeout`).
        TimeoutUnseen,
        /// Takes it; the relayer says confirmed, but the receipt has status 0 and the chain doesn't move.
        RevertReceipt,
        /// Runs it, then never answers at all.
        HangAfterExecute,
        /// Answers with a transaction id, in `STATE_FAILED` at once.
        ReplyFailed,
        /// Answers 400, quoting the batch's wallet signature back.
        RejectEchoingSignature,
        /// Takes it, then reports `STATE_FAILED` quoting the wallet signature back.
        FailEchoingSignature,
        /// Runs it, but the next balance read and the next nonce read come from a node that hasn't seen it yet.
        ExecuteLagging,
        /// Runs it like `Execute`; the receipt carries the logs made from the Safe and the transaction's digest.
        ExecuteLogging(fn(Address, B256) -> Vec<ReceiptLog>),
        /// The builder key can't make the request's headers, so the request is never sent (`BuilderKeyUnreadable`).
        KeyUnreadable,
        /// Runs a Proxy batch like `Execute`; the receipt carries the logs made from the signer, the wallet and the
        /// (position id, amount) of each call it ran.
        ExecuteProxyLogging(ProxyLogs),
        /// Takes a Proxy batch; the relayer says confirmed, in a transaction where the hub refused it
        /// (`CanRelayFailed`): nothing ran and the hub's nonce didn't move.
        RefusedOnChain,
        /// Runs a Proxy batch like `ExecuteProxyLogging`, but the transaction the relayer names sent the hub the
        /// batch's `relayCall` changed by the function: another request.
        ExecuteProxyAs(ProxyLogs, fn(&mut proxy::relayCallCall)),
    }

    /// What the fake RPC answers to every transaction read.
    #[derive(Debug, Clone, Copy)]
    enum SentAnswer {
        /// The transaction in `Chain::sent`, if any.
        Stored,
        /// `null`: no RPC knows it.
        Unknown,
        /// No usable answer.
        Unreadable,
        /// No answer, ever.
        Hang,
    }

    /// What the fake relay hub answers to the next `canRelay`.
    #[derive(Debug, Clone, Copy)]
    enum RelayAnswer {
        /// As RelayHub.sol checks it ([`hub_status`]).
        Honest,
        /// This status.
        Status(u64),
        /// An unreadable answer, quoting the signature it was asked about.
        Unreadable,
        /// No answer, ever.
        Hang,
    }

    /// What the fake RPC does with the next receipt read.
    #[derive(Debug, Clone, Copy)]
    enum Fault {
        /// `null`: not mined as far as this node knows.
        Miss,
        /// No answer at all.
        Hang,
        /// An unreadable answer.
        Error,
    }

    /// What the fake Safe answers to the next `getTransactionHash`.
    #[derive(Debug, Clone, Copy)]
    enum HashAnswer {
        /// Its own hash of the transaction, which is the bot's digest.
        Same,
        /// Another hash.
        Foreign,
        /// No usable answer.
        Unreadable,
    }

    struct Chain {
        deposit: bool,
        /// What the bot signed in as, when that proves the wallet's kind.
        kind: Option<SignatureType>,
        owner: Address,
        paused: bool,
        nonce: U256,
        approved: bool,
        balances: HashMap<PositionId, U256>,
        payouts: HashMap<PositionId, U256>,
        receipts: HashMap<B256, ReceiptStatus>,
        /// The logs of a receipt in `receipts`; none when missing.
        receipt_logs: HashMap<B256, Vec<ReceiptLog>>,
        /// The transaction behind a receipt in `receipts`, as the relay sent it.
        sent: HashMap<B256, SentTx>,
        pusd: Decimal,
        /// The wallet's `VERSION()` as a Safe.
        safe_version: Option<String>,
        safe_owners: Vec<Address>,
        safe_threshold: U256,
        safe_guard: Address,
        /// Added to the nonce the Safe's state read answers (not the nonce read): a Safe that moved between the two.
        safe_state_nonce_skew: u64,
        /// The code at the wallet's address.
        code: Vec<u8>,
        /// The relay Polymarket's relayer names for the signer's next Proxy request.
        relay: Address,
        /// Polygon's gas estimate of any Proxy batch, or why it reverts.
        proxy_gas: Result<u64, String>,
        /// The test run of any Proxy batch.
        proxy_test_run: Result<(), String>,
    }

    /// A change to the fake chain, made between two reads.
    type ChainChange = fn(&mut Chain);

    /// The logs of a relayed Proxy run, made from the signer, the wallet and the (position id, amount) of each call
    /// it ran.
    type ProxyLogs = fn(Address, Address, Vec<(U256, U256)>) -> Vec<ReceiptLog>;

    struct State {
        chain: Chain,
        rows: Vec<portfolio::Position>,
        hang_rows: bool,
        key_stored: bool,
        keys_created: usize,
        /// Added to the chain's nonce in the relayer's answer.
        relayer_nonce_offset: u64,
        script: VecDeque<Submit>,
        /// (nonce, calls) of every `/submit` that reached the fake.
        submits: Vec<(U256, usize)>,
        txs: HashMap<String, RelayerTx>,
        /// The ids of every `balanceOfBatch` read.
        balance_reads: Vec<Vec<PositionId>>,
        /// "submit"/"poll" with the open batch's state in the job file at that moment.
        file_seen: Vec<String>,
        data_dir: PathBuf,
        /// Applied to the next receipt reads, in order; then the chain answers.
        receipt_faults: VecDeque<Fault>,
        receipt_reads: usize,
        /// The relayer reports confirmed transactions without their hash for this many more polls.
        hide_hash_polls: usize,
        /// Every relayer status poll answers this error.
        poll_error: Option<fn() -> RedeemError>,
        polls: usize,
        /// Balance reads still answering as before the last batch ran.
        stale_balances: usize,
        /// Nonce reads still answering one behind.
        stale_nonce: usize,
        /// How long each wallet state read takes.
        state_delay: Duration,
        /// When each wallet state read began (Unix seconds, the fake clock).
        state_reads_at: Vec<u64>,
        /// The wallet signature of the last submitted batch.
        last_signature: Option<String>,
        /// Added to the fake clock: a host suspend or a clock step.
        clock_jump: Duration,
        /// The bot's wallet.
        wallet: Address,
        /// The Safe's answers to the next `getTransactionHash` reads, in order; then `Same`.
        hash_script: VecDeque<HashAnswer>,
        hash_reads: usize,
        /// Every relayer read, by endpoint.
        relayer_reads: Vec<&'static str>,
        /// Applied to the chain once, right after the next `/submit` is handled.
        change_after_submit: Option<ChainChange>,
        /// The relay hub's answers to the next `canRelay` reads, in order; then `Honest`.
        relay_script: VecDeque<RelayAnswer>,
        relay_checks: usize,
        /// The signature of the last `canRelay` read.
        checked_signature: Option<String>,
        /// Added to the nonce of the next relay payload reads, in order; then 0.
        payload_skews: VecDeque<u64>,
        /// Every relay payload read answers this error.
        payload_error: Option<fn() -> RedeemError>,
        sent_answer: SentAnswer,
    }

    impl State {
        fn file_state(&self, what: &str) -> String {
            let job: JobRecord = serde_json::from_slice(&std::fs::read(self.data_dir.join(JOB_FILE)).unwrap()).unwrap();
            let open: Vec<String> = job
                .batches
                .iter()
                .filter(|b| b.state != BatchState::Planned && b.state != BatchState::Confirmed)
                .map(|b| format!("{}={:?}", b.index, b.state))
                .collect();
            format!("{what}:{}", open.join(","))
        }

        /// Runs a submitted body on the chain, as the wallet would: the (position id, amount) of each call it ran.
        fn execute(&mut self, body: &serde_json::Value) -> Vec<(U256, U256)> {
            let nonce = U256::from_str_radix(body["nonce"].as_str().unwrap(), 10).unwrap();
            assert_eq!(nonce, self.chain.nonce, "the wallet refuses another nonce");
            let calls = body_calls(body);
            let mut ran = Vec::new();
            for data in &calls {
                let id = *self
                    .chain
                    .balances
                    .iter()
                    .find(|(id, amount)| {
                        format!("{}", plan::redeem_calldata(id.condition(), id.outcome_index(), **amount)) == *data
                    })
                    .map(|(id, _)| id)
                    .unwrap();
                ran.push((id.as_u256(), self.chain.balances[&id]));
                self.chain.balances.insert(id, U256::ZERO);
            }
            self.chain.nonce += U256::from(1);
            ran
        }
    }

    /// The calldata of each call in a submitted body, as `0x…` hex: a Deposit Wallet batch's calls, or a Safe
    /// transaction's one call or its MultiSend calls, unpacked as MultiSend.sol reads them.
    fn body_calls(body: &serde_json::Value) -> Vec<String> {
        if body["type"] == "PROXY" {
            return proxy_calls(&body["data"].as_str().unwrap().parse().unwrap());
        }
        if body["type"] != "SAFE" {
            let calls = body["depositWalletParams"]["calls"].as_array().unwrap();
            return calls.iter().map(|c| c["data"].as_str().unwrap().to_owned()).collect();
        }
        let data: Bytes = body["data"].as_str().unwrap().parse().unwrap();
        match body["signatureParams"]["operation"].as_str().unwrap() {
            "0" => {
                assert_eq!(body["to"], ROUTER.to_checksum(None));
                vec![data.to_string()]
            }
            "1" => {
                assert_eq!(body["to"], crate::redeem::SAFE_MULTISEND.to_checksum(None));
                use alloy::sol_types::SolCall as _;
                let packed = safe::IMultiSend::multiSendCall::abi_decode(&data).unwrap().transactions;
                let mut calls = Vec::new();
                let mut rest = packed.as_ref();
                while !rest.is_empty() {
                    let (head, tail) = rest.split_at(85);
                    assert_eq!(head[0], 0, "a Call");
                    assert_eq!(Address::from_slice(&head[1..21]), ROUTER);
                    assert_eq!(U256::from_be_slice(&head[21..53]), U256::ZERO);
                    let len = usize::try_from(U256::from_be_slice(&head[53..85])).unwrap();
                    let (call, tail) = tail.split_at(len);
                    calls.push(Bytes::copy_from_slice(call).to_string());
                    rest = tail;
                }
                calls
            }
            other => panic!("operation {other}"),
        }
    }

    /// The calldata of each call in a Proxy batch's `proxy(calls)`, as `0x…` hex: each a CALL to the Router.
    fn proxy_calls(data: &Bytes) -> Vec<String> {
        use alloy::sol_types::SolCall as _;
        let calls = proxy::proxyCall::abi_decode(data).unwrap().calls;
        calls
            .iter()
            .map(|call| {
                assert_eq!((call.typeCode, call.to, call.value), (1, ROUTER, U256::ZERO));
                call.data.to_string()
            })
            .collect()
    }

    /// RelayHub.sol `canRelay` of `request` signed with `signature`, sent by `relay` to a hub whose nonce for the
    /// signer is `nonce`: 1 (wrong signature) unless the request's `from` signed exactly this request for that relay,
    /// 2 (wrong nonce) unless it carries `nonce`, else 0.
    fn hub_status(request: &RelayRequest, signature: &[u8; 65], relay: Address, nonce: U256) -> u64 {
        let relayed = RelayRequest { relay, ..request.clone() };
        let signature = alloy::primitives::Signature::try_from(signature.as_slice()).unwrap();
        if signature.recover_address_from_msg(relayed.hash().as_slice()).ok() != Some(request.from) {
            1
        } else if request.nonce != nonce {
            2
        } else {
            0
        }
    }

    /// A submitted Proxy body as the hub takes it: Polymarket's fixed fields, a gas limit within the ceiling, and a
    /// signature by `signer` over the request rebuilt from the body for `relay`.
    fn assert_proxy_accepts(body: &serde_json::Value, signer: Address, relay: Address) {
        let params = &body["signatureParams"];
        assert_eq!(body["from"], signer.to_checksum(None));
        assert_eq!(body["to"], proxy::PROXY_FACTORY.to_checksum(None));
        assert_eq!((params["gasPrice"].as_str(), params["relayerFee"].as_str()), (Some("0"), Some("0")));
        assert_eq!(params["relayHub"], proxy::RELAY_HUB.to_checksum(None));
        assert_eq!(params["relay"], alloy::hex::encode_prefixed(relay));
        let (request, signature) = body_request(body, signer, relay);
        assert!(request.gas_limit <= U256::from(proxy::GAS_LIMIT_CEILING), "{}", request.gas_limit);
        assert_eq!(hub_status(&request, &signature, relay, request.nonce), 0, "the hub's signature check");
    }

    /// The request a submitted Proxy body asks `relay` to send for `signer`, and its signature.
    fn body_request(body: &serde_json::Value, signer: Address, relay: Address) -> (RelayRequest, [u8; 65]) {
        let number = |text: &serde_json::Value| U256::from_str_radix(text.as_str().unwrap(), 10).unwrap();
        let gas_limit = number(&body["signatureParams"]["gasLimit"]);
        let data = body["data"].as_str().unwrap().parse().unwrap();
        let request = RelayRequest { from: signer, data, gas_limit, nonce: number(&body["nonce"]), relay };
        let signature: [u8; 65] =
            alloy::hex::decode(body["signature"].as_str().unwrap()).unwrap().as_slice().try_into().unwrap();
        (request, signature)
    }

    /// The Safe and the Safe transaction of a submitted Safe body, read field by field.
    fn body_safe_tx(body: &serde_json::Value) -> (Address, SafeTx) {
        let field = |name: &str| body["signatureParams"][name].as_str().unwrap().to_owned();
        let number = |text: String| U256::from_str_radix(&text, 10).unwrap();
        let tx = SafeTx {
            to: body["to"].as_str().unwrap().parse().unwrap(),
            value: U256::ZERO,
            data: body["data"].as_str().unwrap().parse().unwrap(),
            operation: field("operation").parse().unwrap(),
            safeTxGas: number(field("safeTxnGas")),
            baseGas: number(field("baseGas")),
            gasPrice: number(field("gasPrice")),
            gasToken: field("gasToken").parse().unwrap(),
            refundReceiver: field("refundReceiver").parse().unwrap(),
            nonce: number(body["nonce"].as_str().unwrap().to_owned()),
        };
        (body["proxyWallet"].as_str().unwrap().parse().unwrap(), tx)
    }

    /// GnosisSafe.sol `checkNSignatures` on a submitted Safe body: the packed signature (v > 30) must recover, over
    /// the eth_sign-prefixed `getTransactionHash`, to the one owner.
    fn assert_safe_accepts(body: &serde_json::Value, owner: Address) {
        let (safe_address, tx) = body_safe_tx(body);
        let mut signature: Vec<u8> = alloy::hex::decode(body["signature"].as_str().unwrap()).unwrap();
        assert_eq!(signature.len(), 65);
        assert!(signature[64] > 30, "an eth_sign signature: v = {}", signature[64]);
        signature[64] -= 4;
        let mut prefixed = b"\x19Ethereum Signed Message:\n32".to_vec();
        prefixed.extend_from_slice(safe::digest(safe_address, &tx).as_slice());
        let signature = alloy::primitives::Signature::try_from(signature.as_slice()).unwrap();
        assert_eq!(signature.recover_address_from_prehash(&keccak256(prefixed)).unwrap(), owner, "GS026");
        assert_eq!(body["from"], owner.to_checksum(None));
    }

    #[derive(Clone)]
    struct Fake {
        state: Arc<Mutex<State>>,
        signer: PrivateKeySigner,
        dir: PathBuf,
        tracked: Vec<String>,
        t0: tokio::time::Instant,
        base: DateTime<Utc>,
    }

    struct FakeRelayer(Arc<Mutex<State>>);

    /// The test wallet's shape: `n` V2 neg-risk Yes rows, 10 shares each, payout 0, healthy wallet, no key stored.
    fn fake(n: u64, dir: &TempDir) -> Fake {
        let signer = test_signer();
        let ids = ids(n);
        let chain = Chain {
            deposit: true,
            kind: Some(SignatureType::Poly1271),
            owner: signer.address(),
            paused: false,
            nonce: U256::from(START_NONCE),
            approved: true,
            balances: ids.iter().map(|id| (*id, U256::from(TEN))).collect(),
            payouts: ids.iter().map(|id| (*id, U256::ZERO)).collect(),
            receipts: HashMap::new(),
            receipt_logs: HashMap::new(),
            sent: HashMap::new(),
            pusd: Decimal::new(1007, 2),
            safe_version: None,
            safe_owners: Vec::new(),
            safe_threshold: U256::ZERO,
            safe_guard: Address::ZERO,
            safe_state_nonce_skew: 0,
            code: Vec::new(),
            relay: RELAY,
            proxy_gas: Ok(PROXY_GAS),
            proxy_test_run: Ok(()),
        };
        let state = State {
            chain,
            rows: ids.iter().map(|id| row(*id)).collect(),
            hang_rows: false,
            key_stored: false,
            keys_created: 0,
            relayer_nonce_offset: 0,
            script: VecDeque::new(),
            submits: Vec::new(),
            txs: HashMap::new(),
            balance_reads: Vec::new(),
            file_seen: Vec::new(),
            data_dir: dir.0.clone(),
            receipt_faults: VecDeque::new(),
            receipt_reads: 0,
            hide_hash_polls: 0,
            poll_error: None,
            polls: 0,
            stale_balances: 0,
            stale_nonce: 0,
            state_delay: Duration::ZERO,
            state_reads_at: Vec::new(),
            last_signature: None,
            clock_jump: Duration::ZERO,
            wallet: WALLET,
            hash_script: VecDeque::new(),
            hash_reads: 0,
            relayer_reads: Vec::new(),
            change_after_submit: None,
            relay_script: VecDeque::new(),
            relay_checks: 0,
            checked_signature: None,
            payload_skews: VecDeque::new(),
            payload_error: None,
            sent_answer: SentAnswer::Stored,
        };
        Fake {
            state: Arc::new(Mutex::new(state)),
            signer,
            dir: dir.0.clone(),
            tracked: Vec::new(),
            t0: tokio::time::Instant::now(),
            base: BASE.parse().unwrap(),
        }
    }

    impl Fake {
        fn with<T>(&self, f: impl FnOnce(&mut State) -> T) -> T {
            f(&mut self.state.lock().unwrap())
        }

        fn submits(&self) -> Vec<(U256, usize)> {
            self.with(|s| s.submits.clone())
        }

        fn script(&self, steps: &[Submit]) {
            self.with(|s| s.script = steps.iter().copied().collect());
        }

        /// The wallet's nonce (a Safe's, or the hub's for the signer), as the node answers it.
        async fn chain_nonce(&self) -> U256 {
            let began = unix_secs(self.now());
            let delay = self.with(|s| {
                s.state_reads_at.push(began);
                s.state_delay
            });
            tokio::time::sleep(delay).await;
            self.with(|s| {
                let mut nonce = s.chain.nonce;
                if s.stale_nonce > 0 {
                    s.stale_nonce -= 1;
                    nonce -= U256::from(1);
                }
                nonce
            })
        }

        /// The next receipt read: a scripted fault, else the chain's receipt of `tx`.
        async fn read_receipt(&self, tx: B256) -> Result<Option<ReceiptStatus>, RedeemError> {
            let fault = self.with(|s| {
                s.receipt_reads += 1;
                s.receipt_faults.pop_front()
            });
            match fault {
                Some(Fault::Miss) => Ok(None),
                Some(Fault::Hang) => std::future::pending().await,
                Some(Fault::Error) => Err(RedeemError::Transport("the transaction receipt: unreadable".to_owned())),
                None => Ok(self.with(|s| s.chain.receipts.get(&tx).copied())),
            }
        }
    }

    impl World for Fake {
        type Relayer = FakeRelayer;

        fn wallet(&self) -> Address {
            self.with(|s| s.wallet)
        }
        fn signer(&self) -> &PrivateKeySigner {
            &self.signer
        }
        fn data_dir(&self) -> &Path {
            &self.dir
        }
        fn tracked(&self) -> &[String] {
            &self.tracked
        }
        fn now(&self) -> DateTime<Utc> {
            let elapsed = tokio::time::Instant::now() - self.t0 + self.with(|s| s.clock_jump);
            self.base + chrono::Duration::from_std(elapsed).unwrap()
        }
        fn wallet_kind(&self) -> Option<SignatureType> {
            self.with(|s| s.chain.kind)
        }
        async fn is_deposit_wallet(&self) -> Result<bool, RedeemError> {
            Ok(self.with(|s| s.chain.deposit))
        }
        async fn wallet_state(&self, wallet: Address) -> Result<WalletState, RedeemError> {
            assert_eq!(wallet, WALLET);
            let began = unix_secs(self.now());
            let delay = self.with(|s| {
                s.state_reads_at.push(began);
                s.state_delay
            });
            tokio::time::sleep(delay).await;
            Ok(self.with(|s| {
                let mut nonce = s.chain.nonce;
                if s.stale_nonce > 0 {
                    s.stale_nonce -= 1;
                    nonce -= U256::from(1);
                }
                WalletState { owner: s.chain.owner, paused: s.chain.paused, nonce }
            }))
        }
        async fn redeemable_rows(&self) -> Result<Vec<portfolio::Position>, RedeemError> {
            if self.with(|s| s.hang_rows) {
                std::future::pending::<()>().await;
            }
            Ok(self.with(|s| s.rows.clone()))
        }
        async fn balances(
            &self,
            wallet: Address,
            ids: &[PositionId],
        ) -> Result<HashMap<PositionId, U256>, RedeemError> {
            assert_eq!(wallet, self.wallet());
            Ok(self.with(|s| {
                s.balance_reads.push(ids.to_vec());
                let stale = s.stale_balances > 0;
                s.stale_balances = s.stale_balances.saturating_sub(1);
                ids.iter()
                    .map(|id| {
                        let amount = if stale { U256::from(TEN) } else { s.chain.balances[id] };
                        (*id, amount)
                    })
                    .collect()
            }))
        }
        async fn payouts(
            &self,
            items: &[(PositionId, U256)],
        ) -> Result<HashMap<PositionId, Option<U256>>, RedeemError> {
            Ok(self.with(|s| items.iter().map(|(id, _)| (*id, s.chain.payouts.get(id).copied())).collect()))
        }
        async fn router_approved(&self) -> Result<bool, RedeemError> {
            Ok(self.with(|s| s.chain.approved))
        }
        async fn safe_version(&self) -> Result<Option<String>, RedeemError> {
            Ok(self.with(|s| s.chain.safe_version.clone()))
        }
        async fn safe_state(&self, safe: Address) -> Result<SafeState, RedeemError> {
            assert_eq!(safe, self.wallet());
            self.with(|s| match s.chain.safe_version {
                // Nothing answers getOwners() where no Safe is.
                None => Err(RedeemError::Transport("the Safe's owners: unreadable reply".to_owned())),
                Some(_) => Ok(SafeState {
                    owners: s.chain.safe_owners.clone(),
                    threshold: s.chain.safe_threshold,
                    guard: s.chain.safe_guard,
                    nonce: s.chain.nonce + U256::from(s.chain.safe_state_nonce_skew),
                }),
            })
        }
        async fn safe_nonce(&self, safe: Address) -> Result<U256, RedeemError> {
            assert_eq!(safe, self.wallet());
            Ok(self.chain_nonce().await)
        }
        async fn wallet_code(&self) -> Result<Vec<u8>, RedeemError> {
            Ok(self.with(|s| s.chain.code.clone()))
        }
        async fn hub_nonce(&self, signer: Address) -> Result<U256, RedeemError> {
            assert_eq!(signer, self.signer.address());
            Ok(self.chain_nonce().await)
        }
        async fn relay_payload(&self, signer: Address) -> Result<RelayPayload, RedeemError> {
            assert_eq!(signer, self.signer.address());
            self.with(|s| {
                s.relayer_reads.push("relay_payload");
                let skew = s.payload_skews.pop_front().unwrap_or(0);
                match s.payload_error {
                    Some(error) => Err(error()),
                    None => Ok(RelayPayload { relay: s.chain.relay, nonce: s.chain.nonce + U256::from(skew) }),
                }
            })
        }
        async fn proxy_gas(&self, data: &Bytes) -> Result<Result<u64, String>, RedeemError> {
            assert!(!proxy_calls(data).is_empty());
            Ok(self.with(|s| s.chain.proxy_gas.clone()))
        }
        async fn proxy_test_run(&self, data: &Bytes, calls: usize) -> Result<Result<(), String>, RedeemError> {
            assert_eq!(proxy_calls(data).len(), calls);
            Ok(self.with(|s| s.chain.proxy_test_run.clone()))
        }
        async fn can_relay(&self, request: &RelayRequest, signature: &[u8; 65]) -> Result<U256, RedeemError> {
            assert_eq!(request.from, self.signer.address());
            let (answer, relay, nonce) = self.with(|s| {
                s.relay_checks += 1;
                s.checked_signature = Some(alloy::hex::encode(signature));
                (s.relay_script.pop_front().unwrap_or(RelayAnswer::Honest), s.chain.relay, s.chain.nonce)
            });
            match answer {
                RelayAnswer::Honest => Ok(U256::from(hub_status(request, signature, relay, nonce))),
                RelayAnswer::Status(status) => Ok(U256::from(status)),
                RelayAnswer::Unreadable => Err(RedeemError::Transport(format!(
                    "the relay hub's check: unreadable reply to 0x{}",
                    alloy::hex::encode(signature)
                ))),
                RelayAnswer::Hang => std::future::pending().await,
            }
        }
        async fn safe_tx_hash(&self, safe: Address, tx: &SafeTx) -> Result<B256, RedeemError> {
            assert_eq!(safe, self.wallet());
            let answer = self.with(|s| {
                s.hash_reads += 1;
                s.hash_script.pop_front().unwrap_or(HashAnswer::Same)
            });
            match answer {
                HashAnswer::Same => Ok(safe::digest(safe, tx)),
                HashAnswer::Foreign => Ok(B256::repeat_byte(0xee)),
                HashAnswer::Unreadable => {
                    Err(RedeemError::Transport("the Safe's transaction hash: unreadable reply".to_owned()))
                }
            }
        }
        async fn simulate(&self, calls: &[PlannedCall]) -> Result<HashMap<PositionId, Simulation>, RedeemError> {
            let approved = self.with(|s| s.chain.approved);
            Ok(calls
                .iter()
                .map(|c| {
                    let result = if approved { Ok(()) } else { Err("not approved".to_owned()) };
                    (c.position, Simulation { target: c.target, data: c.data.clone(), result })
                })
                .collect())
        }
        async fn receipt(&self, tx: B256) -> Result<Option<ReceiptStatus>, RedeemError> {
            assert_eq!(self.wallet(), WALLET, "a Safe's receipts are read with their logs");
            self.read_receipt(tx).await
        }
        async fn safe_receipt(&self, tx: B256) -> Result<Option<Receipt>, RedeemError> {
            let status = self.read_receipt(tx).await?;
            let logs = self.with(|s| s.chain.receipt_logs.get(&tx).cloned().unwrap_or_default());
            Ok(status.map(|status| Receipt { status, logs }))
        }
        async fn transaction(&self, tx: B256) -> Result<Option<SentTx>, RedeemError> {
            let (answer, stored) = self.with(|s| (s.sent_answer, s.chain.sent.get(&tx).cloned()));
            match answer {
                SentAnswer::Stored => Ok(stored),
                SentAnswer::Unknown => Ok(None),
                SentAnswer::Unreadable => Err(RedeemError::Transport(format!("transaction {tx}: unreadable reply"))),
                SentAnswer::Hang => std::future::pending().await,
            }
        }
        async fn pusd_balance(&self) -> Result<Decimal, RedeemError> {
            Ok(self.with(|s| s.chain.pusd))
        }
        async fn key_status(&self) -> Result<KeyStatus, RedeemError> {
            Ok(if self.with(|s| s.key_stored) {
                KeyStatus::Stored { key: Uuid::nil(), created_at: self.base }
            } else {
                KeyStatus::WillCreate
            })
        }
        async fn stored_relayer(&self) -> Result<Option<FakeRelayer>, RedeemError> {
            Ok(self.with(|s| s.key_stored).then(|| FakeRelayer(Arc::clone(&self.state))))
        }
        async fn ensure_relayer(&self) -> Result<FakeRelayer, RedeemError> {
            self.with(|s| {
                if !s.key_stored {
                    s.key_stored = true;
                    s.keys_created += 1;
                }
            });
            Ok(FakeRelayer(Arc::clone(&self.state)))
        }
    }

    impl RelayerApi for FakeRelayer {
        async fn wallet_nonce(&self, _signer: Address) -> Result<U256, RedeemError> {
            let mut s = self.0.lock().unwrap();
            s.relayer_reads.push("wallet_nonce");
            Ok(s.chain.nonce + U256::from(s.relayer_nonce_offset))
        }

        async fn safe_nonce(&self, _signer: Address) -> Result<U256, RedeemError> {
            let mut s = self.0.lock().unwrap();
            s.relayer_reads.push("safe_nonce");
            Ok(s.chain.nonce + U256::from(s.relayer_nonce_offset))
        }

        async fn safe_transaction(&self, id: &str) -> Result<RelayerTx, RedeemError> {
            self.status("safe_transaction", id)
        }

        async fn submit(&self, body: &str) -> Result<SubmitReply, RedeemError> {
            let (step, answer) = self.take(body);
            if matches!(step, Submit::HangAfterExecute) {
                std::future::pending::<()>().await;
            }
            answer
        }

        async fn transaction(&self, id: &str) -> Result<RelayerTx, RedeemError> {
            self.status("transaction", id)
        }
    }

    impl FakeRelayer {
        /// A status poll through `endpoint`.
        fn status(&self, endpoint: &'static str, id: &str) -> Result<RelayerTx, RedeemError> {
            let mut s = self.0.lock().unwrap();
            s.relayer_reads.push(endpoint);
            let seen = s.file_state("poll");
            s.file_seen.push(seen);
            s.polls += 1;
            if let Some(error) = s.poll_error {
                return Err(error());
            }
            let mut tx =
                s.txs.get(id).cloned().ok_or_else(|| RedeemError::Transport(format!("no transaction {id}")))?;
            if s.hide_hash_polls > 0 {
                s.hide_hash_polls -= 1;
                tx.tx_hash = None;
            }
            Ok(tx)
        }

        /// What the relayer does with `body`, under the lock (never held across an await).
        fn take(&self, body: &str) -> (Submit, Result<SubmitReply, RedeemError>) {
            let mut s = self.0.lock().unwrap();
            let seen = s.file_state("submit");
            s.file_seen.push(seen);
            let step = s.script.pop_front().unwrap_or(Submit::Execute);
            let json: serde_json::Value = serde_json::from_str(body).unwrap();
            let nonce = U256::from_str_radix(json["nonce"].as_str().unwrap(), 10).unwrap();
            if json["type"] == "SAFE" {
                assert_eq!(json["proxyWallet"], s.wallet.to_checksum(None));
                assert_safe_accepts(&json, test_signer().address());
            }
            if json["type"] == "PROXY" {
                assert_eq!(json["proxyWallet"], s.wallet.to_checksum(None));
                assert_proxy_accepts(&json, test_signer().address(), s.chain.relay);
            }
            let calls = body_calls(&json).len();
            if !matches!(step, Submit::TimeoutUnseen | Submit::KeyUnreadable) {
                s.submits.push((nonce, calls));
            }
            let id = format!("tx-{}", s.submits.len());
            let signature = json["signature"].as_str().unwrap().to_owned();
            s.last_signature = Some(signature.clone());
            let hash = keccak256(body.as_bytes());
            if json["type"] == "PROXY" {
                // What the relay sends the hub for the request, or for another one.
                let (request, signature) = body_request(&json, test_signer().address(), s.chain.relay);
                let mut call = proxy::relay_call(&request, &signature);
                if let Submit::ExecuteProxyAs(_, resend) = step {
                    resend(&mut call);
                }
                s.chain.sent.insert(hash, proxy::sent_to_hub(request.relay, &call));
            }
            let tx = |state, error: Option<&str>| RelayerTx {
                transaction_id: id.clone(),
                state,
                tx_hash: (state == RelayerState::Confirmed).then_some(hash),
                error: error.map(str::to_owned),
            };
            match step {
                Submit::Execute | Submit::TimeoutAfterExecute | Submit::HangAfterExecute | Submit::ExecuteLagging => {
                    let ran = s.execute(&json);
                    s.chain.receipts.insert(hash, ReceiptStatus { success: true, block: 1 });
                    if json["type"] == "SAFE" {
                        let (safe, safe_tx) = body_safe_tx(&json);
                        let ran = safe::execution_log(safe, safe::EXECUTION_SUCCESS, safe::digest(safe, &safe_tx));
                        s.chain.receipt_logs.insert(hash, vec![ran]);
                    }
                    if json["type"] == "PROXY" {
                        let logs = proxy::relayed_run_logs(test_signer().address(), s.wallet, &ran, 0);
                        s.chain.receipt_logs.insert(hash, logs);
                    }
                    s.txs.insert(id.clone(), tx(RelayerState::Confirmed, None));
                    if matches!(step, Submit::ExecuteLagging) {
                        s.stale_balances = 1;
                        s.stale_nonce = 1;
                    }
                }
                Submit::FailEchoingSignature => {
                    let error = format!("signature {signature} rejected");
                    s.txs.insert(id.clone(), tx(RelayerState::Failed, Some(&error)));
                }
                Submit::Fail => {
                    s.txs.insert(id.clone(), tx(RelayerState::Failed, Some(RELAYER_FAILURE)));
                }
                Submit::ExecuteLogging(logs) => {
                    s.execute(&json);
                    s.chain.receipts.insert(hash, ReceiptStatus { success: true, block: 1 });
                    let (safe, safe_tx) = body_safe_tx(&json);
                    s.chain.receipt_logs.insert(hash, logs(safe, safe::digest(safe, &safe_tx)));
                    s.txs.insert(id.clone(), tx(RelayerState::Confirmed, None));
                }
                Submit::RevertReceipt => {
                    s.chain.receipts.insert(hash, ReceiptStatus { success: false, block: 1 });
                    s.txs.insert(id.clone(), tx(RelayerState::Confirmed, None));
                }
                Submit::ExecuteProxyLogging(logs) | Submit::ExecuteProxyAs(logs, _) => {
                    let ran = s.execute(&json);
                    s.chain.receipts.insert(hash, ReceiptStatus { success: true, block: 1 });
                    let wallet = s.wallet;
                    s.chain.receipt_logs.insert(hash, logs(test_signer().address(), wallet, ran));
                    s.txs.insert(id.clone(), tx(RelayerState::Confirmed, None));
                }
                Submit::RefusedOnChain => {
                    s.chain.receipts.insert(hash, ReceiptStatus { success: true, block: 1 });
                    s.chain.receipt_logs.insert(hash, vec![proxy::relay_refused_log(test_signer().address())]);
                    s.txs.insert(id.clone(), tx(RelayerState::Confirmed, None));
                }
                Submit::RateLimited
                | Submit::TimeoutUnseen
                | Submit::ReplyFailed
                | Submit::RejectEchoingSignature
                | Submit::KeyUnreadable => {}
            }
            if let Some(change) = s.change_after_submit.take() {
                change(&mut s.chain);
            }
            let answer = match step {
                Submit::RateLimited => Err(RedeemError::RelayerRateLimited),
                Submit::KeyUnreadable => Err(RedeemError::BuilderKeyUnreadable(KEY_UNREADABLE.to_owned())),
                Submit::ReplyFailed => Ok(SubmitReply { transaction_id: id, state: RelayerState::Failed }),
                Submit::RejectEchoingSignature => Err(RedeemError::RelayerRejected {
                    status: 400,
                    message: format!("invalid signature {signature} for nonce {nonce}"),
                }),
                Submit::TimeoutAfterExecute | Submit::TimeoutUnseen => {
                    Err(RedeemError::Timeout("the relayer's answer to the batch"))
                }
                _ => Ok(SubmitReply { transaction_id: id, state: RelayerState::New }),
            };
            (step, answer)
        }
    }

    async fn job_on_disk(dir: &TempDir) -> JobRecord {
        status(&dir.0).await.unwrap().unwrap()
    }

    // ── Selection ──────────────────────────────────────────────────────────────

    #[tokio::test]
    async fn dry_run_of_the_test_wallet_shape_plans_29_calls_in_two_batches() {
        let dir = TempDir::new();
        let world = fake(29, &dir);
        let selection = select(&ids(29));
        let dry = dry_run_in(&world, &selection).await.unwrap();

        assert!(dry.blocking.is_none(), "{:?}", dry.blocking);
        assert_eq!((dry.wallet, dry.signer, dry.selected), (WALLET, world.signer.address(), 29));
        assert_eq!(dry.plan.calls.len(), 29);
        assert!(dry.plan.refused.is_empty());
        assert_eq!(dry.plan.batches().map(<[PlannedCall]>::len).collect::<Vec<_>>(), [15, 14]);
        assert_eq!(dry.plan.total_payout(), U256::ZERO);
        assert_eq!(dry.pusd_balance, Decimal::new(1007, 2));
        let names: Vec<&str> = dry.checks.iter().map(|c| c.name).collect();
        assert_eq!(names, ["Wallet", "Owner", "Paused", "Wallet nonce", "Approval", "Builder key"]);
        assert!(dry.checks.iter().all(|c| c.ok), "{:?}", dry.checks);
        let nonce = dry.checks.iter().find(|c| c.name == "Wallet nonce").unwrap();
        assert_eq!(nonce.detail, "on-chain 7");
        let key = dry.checks.iter().find(|c| c.name == "Builder key").unwrap();
        assert_eq!(key.detail, "none stored, one is created when you confirm");
        assert_eq!(dry.builder_key, KeyStatus::WillCreate);

        // Stable: the same reads give the same digest, and it is the plan's.
        assert_eq!(dry.digest, dry.plan.digest());
        assert_eq!(dry_run_in(&world, &selection).await.unwrap().digest, dry.digest);
        // A dry run creates no key and sends nothing.
        assert_eq!(world.with(|s| s.keys_created), 0);
        assert!(world.submits().is_empty());
    }

    #[tokio::test]
    async fn one_selected_gives_one_call_and_one_batch() {
        let dir = TempDir::new();
        let world = fake(29, &dir);
        let dry = dry_run_in(&world, &select(&[elon(3)])).await.unwrap();
        assert_eq!(dry.selected, 1);
        assert_eq!(dry.plan.calls.len(), 1);
        assert_eq!(dry.plan.calls[0].position, elon(3));
        assert_eq!(dry.plan.batches().count(), 1);
        assert!(dry.blocking.is_none());
    }

    #[tokio::test]
    async fn a_selected_id_missing_from_the_data_api_is_refused() {
        let dir = TempDir::new();
        let world = fake(29, &dir);
        world.with(|s| s.rows.retain(|r| r.token_id != elon(2).to_string()));
        let dry = dry_run_in(&world, &select(&[elon(0), elon(1), elon(2)])).await.unwrap();
        assert_eq!(dry.plan.calls.iter().map(|c| c.position).collect::<Vec<_>>(), [elon(0), elon(1)]);
        assert_eq!(dry.plan.refused.len(), 1);
        assert_eq!(dry.plan.refused[0].token_id, elon(2).to_string());
        assert_eq!(dry.plan.refused[0].reason, Refusal::NotInPositions);
        assert!(dry.blocking.is_none());
    }

    #[tokio::test]
    async fn a_zero_balance_leaves_nothing_to_close() {
        let dir = TempDir::new();
        let world = fake(29, &dir);
        world.with(|s| s.chain.balances.insert(elon(4), U256::ZERO));
        let dry = dry_run_in(&world, &select(&[elon(4)])).await.unwrap();
        assert!(dry.plan.calls.is_empty());
        assert_eq!(dry.plan.refused.len(), 1);
        assert_eq!(dry.plan.refused[0].reason, Refusal::ZeroBalance);
        assert!(matches!(dry.blocking, Some(RedeemError::NothingToClose)), "{:?}", dry.blocking);
    }

    #[tokio::test]
    async fn balances_are_read_for_the_selected_ids_only() {
        let dir = TempDir::new();
        let world = fake(29, &dir);
        dry_run_in(&world, &select(&[elon(5), elon(9)])).await.unwrap();
        let reads = world.with(|s| s.balance_reads.clone());
        assert_eq!(reads.len(), 1);
        let read: HashSet<PositionId> = reads[0].iter().copied().collect();
        assert_eq!(read, HashSet::from([elon(5), elon(9)]));
    }

    // ── Failing checks ─────────────────────────────────────────────────────────

    /// The check named `name` failed, and `blocking` is set.
    fn failed_check(dry: &DryRun, name: &str) {
        let check = dry.checks.iter().find(|c| c.name == name).unwrap();
        assert!(!check.ok, "{check:?}");
        assert!(dry.blocking.is_some());
    }

    #[tokio::test]
    async fn a_wallet_of_another_kind_is_named_by_the_kind_the_bot_signed_in_as() {
        let dir = TempDir::new();
        let world = fake(29, &dir);
        world.with(|s| {
            s.chain.deposit = false;
            s.chain.kind = Some(SignatureType::GnosisSafe);
        });
        let dry = dry_run_in(&world, &select(&ids(29))).await.unwrap();
        failed_check(&dry, "Wallet");
        assert_eq!(dry.checks[0].detail, format!("{WALLET} is a Gnosis Safe (browser wallet)"));
        assert!(matches!(dry.blocking, Some(RedeemError::UnsupportedWallet("a Gnosis Safe (browser wallet)"))));
        assert!(dry.plan.calls.is_empty());
    }

    #[tokio::test]
    async fn a_wallet_of_an_unproven_kind_is_only_not_a_deposit_wallet() {
        let dir = TempDir::new();
        let world = fake(29, &dir);
        world.with(|s| {
            s.chain.deposit = false;
            s.chain.kind = None;
        });
        let dry = dry_run_in(&world, &select(&ids(29))).await.unwrap();
        assert_eq!(dry.checks[0].detail, format!("{WALLET} is not a Deposit Wallet"));
        assert!(matches!(dry.blocking, Some(RedeemError::UnsupportedWallet("not a Deposit Wallet"))));
    }

    #[tokio::test]
    async fn each_failing_check_blocks_with_its_error() {
        let dir = TempDir::new();
        let selection = select(&ids(29));

        let world = fake(29, &dir);
        world.with(|s| s.chain.deposit = false);
        let dry = dry_run_in(&world, &selection).await.unwrap();
        failed_check(&dry, "Wallet");
        assert!(matches!(dry.blocking, Some(RedeemError::UnsupportedWallet("not a Deposit Wallet"))));

        let world = fake(29, &dir);
        world.with(|s| s.chain.owner = Address::repeat_byte(9));
        let dry = dry_run_in(&world, &selection).await.unwrap();
        failed_check(&dry, "Owner");
        assert!(matches!(dry.blocking, Some(RedeemError::OwnerMismatch)));

        let world = fake(29, &dir);
        world.with(|s| s.chain.paused = true);
        let dry = dry_run_in(&world, &selection).await.unwrap();
        failed_check(&dry, "Paused");
        assert!(matches!(dry.blocking, Some(RedeemError::WalletPaused)));

        let world = fake(29, &dir);
        world.with(|s| s.chain.approved = false);
        let dry = dry_run_in(&world, &selection).await.unwrap();
        failed_check(&dry, "Approval");
        assert!(matches!(dry.blocking, Some(RedeemError::RouterNotApproved)));

        let world = fake(29, &dir);
        world.with(|s| {
            s.key_stored = true;
            s.relayer_nonce_offset = 1;
        });
        let dry = dry_run_in(&world, &selection).await.unwrap();
        failed_check(&dry, "Wallet nonce");
        let nonce = dry.checks.iter().find(|c| c.name == "Wallet nonce").unwrap();
        assert_eq!(nonce.detail, "on-chain 7 · relayer 8");
        assert!(matches!(
            dry.blocking,
            Some(RedeemError::NonceMismatch { relayer, chain }) if relayer == U256::from(8) && chain == U256::from(7)
        ));
    }

    #[tokio::test]
    async fn a_stored_key_shows_both_nonces() {
        let dir = TempDir::new();
        let world = fake(2, &dir);
        world.with(|s| s.key_stored = true);
        let dry = dry_run_in(&world, &select(&ids(2))).await.unwrap();
        assert!(dry.blocking.is_none());
        let nonce = dry.checks.iter().find(|c| c.name == "Wallet nonce").unwrap();
        assert_eq!(nonce.detail, "on-chain 7 · relayer 7");
        let key = dry.checks.iter().find(|c| c.name == "Builder key").unwrap();
        assert_eq!(key.detail, "stored, created 2026-12-01 10:00 UTC, key 00000000-0000-0000-0000-000000000000");
        assert!(matches!(dry.builder_key, KeyStatus::Stored { key, .. } if key.is_nil()));
    }

    #[tokio::test(start_paused = true)]
    async fn a_hanging_data_api_times_the_dry_run_out_at_45_s() {
        let dir = TempDir::new();
        let world = fake(2, &dir);
        world.with(|s| s.hang_rows = true);
        let began = tokio::time::Instant::now();
        let err = dry_run_in(&world, &select(&ids(2))).await.unwrap_err();
        assert!(matches!(err, RedeemError::Timeout(_)), "{err:?}");
        assert_eq!(began.elapsed(), DRY_RUN_LIMIT);
    }

    // ── Start ──────────────────────────────────────────────────────────────────

    #[tokio::test]
    async fn start_for_another_selection_than_the_dialogs_is_plan_changed() {
        let dir = TempDir::new();
        let world = Arc::new(fake(29, &dir));
        let shown = dry_run_in(&*world, &select(&ids(3))).await.unwrap();
        let err = start_in(Arc::clone(&world), select(&ids(4)), shown.digest).await.unwrap_err();
        assert!(matches!(err, RedeemError::PlanChanged), "{err:?}");
        assert!(world.submits().is_empty());
        assert_eq!(world.with(|s| s.keys_created), 0);
        assert!(status(&dir.0).await.unwrap().is_none(), "no job is written");
    }

    #[tokio::test]
    async fn a_row_gone_between_dialog_and_click_is_plan_changed() {
        let dir = TempDir::new();
        let world = Arc::new(fake(29, &dir));
        let selection = select(&ids(3));
        let shown = dry_run_in(&*world, &selection).await.unwrap();
        world.with(|s| s.rows.retain(|r| r.token_id != elon(1).to_string()));
        let err = start_in(Arc::clone(&world), selection, shown.digest).await.unwrap_err();
        assert!(matches!(err, RedeemError::PlanChanged), "{err:?}");
        assert!(world.submits().is_empty());
    }

    #[tokio::test]
    async fn a_failing_check_at_start_is_returned_before_anything_is_sent() {
        let dir = TempDir::new();
        let world = Arc::new(fake(3, &dir));
        let selection = select(&ids(3));
        let shown = dry_run_in(&*world, &selection).await.unwrap();
        world.with(|s| s.chain.paused = true);
        let err = start_in(Arc::clone(&world), selection, shown.digest).await.unwrap_err();
        assert!(matches!(err, RedeemError::WalletPaused), "{err:?}");
        assert!(world.submits().is_empty());
    }

    /// The dialog's dry run, then the click.
    async fn confirm(world: &Arc<Fake>, selection: Selection) -> (Started, tokio::task::JoinHandle<()>) {
        let shown = dry_run_in(&**world, &selection).await.unwrap();
        start_in(Arc::clone(world), selection, shown.digest).await.unwrap()
    }

    #[tokio::test(start_paused = true)]
    async fn the_happy_path_sends_two_batches_in_order_and_records_every_step() {
        let dir = TempDir::new();
        let world = Arc::new(fake(29, &dir));
        let (started, run) = confirm(&world, select(&ids(29))).await;
        assert_eq!(started.calls, 29);
        assert_eq!(started.event_titles, [EVENT]);
        assert_eq!(world.with(|s| s.keys_created), 1, "the confirmed run creates the key");
        run.await.unwrap();

        assert_eq!(world.submits(), [(U256::from(START_NONCE), 15), (U256::from(START_NONCE + 1), 14)]);
        assert!(world.submits().iter().all(|(_, calls)| *calls <= MAX_CALLS_PER_BATCH));
        let seen = world.with(|s| s.file_seen.clone());
        assert_eq!(seen.first().map(String::as_str), Some("submit:0=Signing"));
        assert!(seen.contains(&"poll:0=Submitted".to_owned()), "{seen:?}");
        assert!(seen.contains(&"submit:1=Signing".to_owned()), "{seen:?}");
        assert!(seen.contains(&"poll:1=Submitted".to_owned()), "{seen:?}");

        // Dialog and start each read the 29 ids; then each batch's ids are re-read after it is confirmed.
        let reads: Vec<usize> = world.with(|s| s.balance_reads.iter().map(Vec::len).collect());
        assert_eq!(reads, [29, 29, 15, 14]);

        let job = job_on_disk(&dir).await;
        assert_eq!(job.job_id, started.job_id);
        assert_eq!(job.status, JobStatus::Done);
        assert_eq!((job.wallet, job.signer), (WALLET, world.signer.address()));
        assert!(job.batches.iter().all(|b| b.state == BatchState::Confirmed && b.tx_hash.is_some()));
        assert_eq!(job.batches[0].nonce, Some(U256::from(START_NONCE)));
        assert_eq!(job.batches[1].nonce, Some(U256::from(START_NONCE + 1)));
        let deadline = job.batches[0].deadline.unwrap();
        assert_eq!(deadline, u64::try_from(world.base.timestamp()).unwrap() + BATCH_LIFETIME_SECS);
        assert_eq!(job.batches[0].relayer_transaction_id.as_deref(), Some("tx-1"));
        assert!(job.batches[0].submitted_at.is_some() && job.batches[0].finished_at.is_some());
        assert_eq!(summary(&job), JobSummary { closed: 29, total: 29, received: U256::ZERO, first_failure: None });
    }

    #[tokio::test(start_paused = true)]
    async fn a_relayer_state_failed_stops_the_job_before_the_next_batch() {
        let dir = TempDir::new();
        let world = Arc::new(fake(29, &dir));
        world.script(&[Submit::Fail]);
        let (_, run) = confirm(&world, select(&ids(29))).await;
        run.await.unwrap();

        assert_eq!(world.submits().len(), 1);
        let job = job_on_disk(&dir).await;
        assert_eq!(job.status, JobStatus::Failed);
        assert_eq!(job.batches[0].state, BatchState::Failed);
        assert!(job.batches[0].error.as_deref().unwrap().contains(RELAYER_FAILURE), "{:?}", job.batches[0].error);
        assert_eq!(job.batches[1].state, BatchState::Planned);
    }

    #[tokio::test(start_paused = true)]
    async fn a_429_fails_the_job_with_exactly_one_submit() {
        let dir = TempDir::new();
        let world = Arc::new(fake(20, &dir));
        world.script(&[Submit::RateLimited]);
        let (_, run) = confirm(&world, select(&ids(20))).await;
        run.await.unwrap();

        assert_eq!(world.submits().len(), 1);
        let job = job_on_disk(&dir).await;
        assert_eq!(job.status, JobStatus::Failed);
        assert_eq!(job.batches[0].state, BatchState::Failed);
        assert_eq!(job.batches[0].error.as_deref(), Some(RedeemError::RelayerRateLimited.to_string().as_str()));
        assert_eq!(job.batches[1].state, BatchState::Planned);
    }

    #[tokio::test(start_paused = true)]
    async fn a_reverted_receipt_fails_the_batch() {
        let dir = TempDir::new();
        let world = Arc::new(fake(3, &dir));
        world.script(&[Submit::RevertReceipt]);
        let (_, run) = confirm(&world, select(&ids(3))).await;
        run.await.unwrap();

        let job = job_on_disk(&dir).await;
        assert_eq!(job.status, JobStatus::Failed);
        let batch = &job.batches[0];
        assert_eq!(batch.state, BatchState::Failed);
        let tx = batch.tx_hash.unwrap();
        assert_eq!(batch.error.as_deref(), Some(RedeemError::ReceiptReverted { tx }.to_string().as_str()));
    }

    #[tokio::test(start_paused = true)]
    async fn a_relayer_nonce_ahead_of_the_chain_stops_before_signing() {
        let dir = TempDir::new();
        let world = Arc::new(fake(3, &dir));
        let (_, run) = confirm(&world, select(&ids(3))).await;
        // After the click's checks passed, the relayer moves on.
        world.with(|s| s.relayer_nonce_offset = 1);
        run.await.unwrap();

        assert!(world.submits().is_empty());
        let job = job_on_disk(&dir).await;
        assert_eq!(job.status, JobStatus::Failed);
        assert_eq!(job.batches[0].state, BatchState::Failed);
        assert!(job.batches[0].error.as_deref().unwrap().contains("doesn't match the chain's"));
    }

    #[tokio::test(start_paused = true)]
    async fn a_second_start_while_one_runs_is_job_in_progress() {
        let dir = TempDir::new();
        let world = Arc::new(fake(3, &dir));
        let selection = select(&ids(3));
        let shown = dry_run_in(&*world, &selection).await.unwrap();
        let (_, run) = start_in(Arc::clone(&world), selection.clone(), shown.digest).await.unwrap();
        let err = start_in(Arc::clone(&world), selection.clone(), shown.digest).await.unwrap_err();
        assert!(matches!(err, RedeemError::JobInProgress { other_wallet: None }), "{err:?}");
        run.await.unwrap();
        assert_eq!(world.submits().len(), 1);

        // Finished, a new job may start (it finds nothing left to close here).
        let err = start_in(Arc::clone(&world), selection, shown.digest).await.unwrap_err();
        assert!(matches!(err, RedeemError::NothingToClose), "{err:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn a_job_left_running_on_disk_blocks_a_new_start() {
        let dir = TempDir::new();
        let world = Arc::new(fake(3, &dir));
        let selection = select(&ids(3));
        let shown = dry_run_in(&*world, &selection).await.unwrap();
        write_job(&dir.0, &stored_job(&[(3, BatchState::Signing, 0)], JobStatus::Running), None).await.unwrap();
        let err = start_in(Arc::clone(&world), selection, shown.digest).await.unwrap_err();
        assert!(matches!(err, RedeemError::JobInProgress { other_wallet: None }), "{err:?}");
        assert!(world.submits().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn a_submit_that_timed_out_after_the_relayer_ran_it_ends_confirmed() {
        let dir = TempDir::new();
        let world = Arc::new(fake(3, &dir));
        world.script(&[Submit::TimeoutAfterExecute]);
        let (_, run) = confirm(&world, select(&ids(3))).await;
        run.await.unwrap();

        assert_eq!(world.submits().len(), 1);
        let job = job_on_disk(&dir).await;
        assert_eq!(job.batches[0].state, BatchState::Confirmed);
        assert_eq!(job.batches[0].relayer_transaction_id, None);
        assert_eq!(job.status, JobStatus::Done);
    }

    #[tokio::test(start_paused = true)]
    async fn a_submit_the_relayer_never_saw_expires_at_the_deadline() {
        let dir = TempDir::new();
        let world = Arc::new(fake(3, &dir));
        world.script(&[Submit::TimeoutUnseen]);
        let began = tokio::time::Instant::now();
        let (_, run) = confirm(&world, select(&ids(3))).await;
        run.await.unwrap();

        assert!(world.submits().is_empty(), "the fake never took it");
        assert_eq!(world.with(|s| s.file_seen.len()), 1, "exactly one submit was tried");
        let job = job_on_disk(&dir).await;
        assert_eq!(job.batches[0].state, BatchState::Expired);
        assert_eq!(job.status, JobStatus::Unknown);
        let waited = began.elapsed().as_secs();
        assert!(waited >= BATCH_LIFETIME_SECS + DEADLINE_GRACE_SECS, "{waited}");
        assert!(waited <= BATCH_LIFETIME_SECS + DEADLINE_GRACE_SECS + CHAIN_RECHECK.as_secs(), "{waited}");
    }

    #[tokio::test(start_paused = true)]
    async fn a_relayer_that_never_answers_is_cut_off_at_10_s_and_settled_on_chain() {
        let dir = TempDir::new();
        let world = Arc::new(fake(3, &dir));
        world.script(&[Submit::HangAfterExecute]);
        let (_, run) = confirm(&world, select(&ids(3))).await;
        let began = tokio::time::Instant::now();
        run.await.unwrap();

        assert_eq!(began.elapsed(), relayer::REQUEST_TIMEOUT, "settled by the first on-chain read after the cut-off");
        assert_eq!(world.submits().len(), 1);
        let job = job_on_disk(&dir).await;
        assert_eq!(job.batches[0].state, BatchState::Confirmed);
        assert_eq!(job.status, JobStatus::Done);
    }

    // ── Receipts, refusals and lagging reads ──────────────────────────────────

    #[tokio::test(start_paused = true)]
    async fn a_confirmed_batch_without_its_hash_yet_waits_for_the_hash_and_reads_the_receipt() {
        let dir = TempDir::new();
        let world = Arc::new(fake(3, &dir));
        world.with(|s| s.hide_hash_polls = 3);
        let (_, run) = confirm(&world, select(&ids(3))).await;
        run.await.unwrap();

        let job = job_on_disk(&dir).await;
        assert_eq!(job.batches[0].state, BatchState::Confirmed);
        assert!(job.batches[0].tx_hash.is_some(), "confirmed from its receipt, not from the nonce alone");
        assert_eq!(world.with(|s| (s.polls, s.receipt_reads)), (4, 1));
    }

    #[tokio::test(start_paused = true)]
    async fn a_missing_slow_or_unreadable_receipt_is_read_again_until_it_answers() {
        let dir = TempDir::new();
        let world = Arc::new(fake(3, &dir));
        world.with(|s| s.receipt_faults = [Fault::Miss, Fault::Hang, Fault::Error, Fault::Miss].into());
        let (_, run) = confirm(&world, select(&ids(3))).await;
        let began = tokio::time::Instant::now();
        run.await.unwrap();

        let job = job_on_disk(&dir).await;
        assert_eq!(job.batches[0].state, BatchState::Confirmed);
        assert_eq!(world.with(|s| s.receipt_reads), 5);
        // The hanging read was cut off at its limit; nothing waited for the deadline.
        let waited = began.elapsed();
        assert!(waited >= CHAIN_STEP_LIMIT && waited < Duration::from_secs(60), "{waited:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn a_reverted_receipt_after_a_miss_still_fails_the_batch() {
        let dir = TempDir::new();
        let world = Arc::new(fake(3, &dir));
        world.script(&[Submit::RevertReceipt]);
        world.with(|s| s.receipt_faults = [Fault::Miss].into());
        let (_, run) = confirm(&world, select(&ids(3))).await;
        run.await.unwrap();

        let batch = &job_on_disk(&dir).await.batches[0];
        assert_eq!(batch.state, BatchState::Failed);
        let tx = batch.tx_hash.unwrap();
        assert_eq!(batch.error.as_deref(), Some(RedeemError::ReceiptReverted { tx }.to_string().as_str()));
    }

    #[tokio::test(start_paused = true)]
    async fn no_receipt_by_the_end_of_the_window_is_settled_on_chain() {
        let dir = TempDir::new();
        let world = Arc::new(fake(3, &dir));
        world.with(|s| s.receipt_faults = std::iter::repeat_n(Fault::Miss, 10_000).collect());
        let (_, run) = confirm(&world, select(&ids(3))).await;
        let began = tokio::time::Instant::now();
        run.await.unwrap();

        let job = job_on_disk(&dir).await;
        assert_eq!(job.batches[0].state, BatchState::Confirmed, "the nonce moved and the balances are 0");
        assert!(began.elapsed().as_secs() >= BATCH_LIFETIME_SECS + DEADLINE_GRACE_SECS);
    }

    #[tokio::test(start_paused = true)]
    async fn a_submit_answered_with_state_failed_fails_at_once() {
        let dir = TempDir::new();
        let world = Arc::new(fake(20, &dir));
        world.script(&[Submit::ReplyFailed]);
        let (_, run) = confirm(&world, select(&ids(20))).await;
        let began = tokio::time::Instant::now();
        run.await.unwrap();

        let job = job_on_disk(&dir).await;
        assert_eq!(job.status, JobStatus::Failed);
        let batch = &job.batches[0];
        assert_eq!(batch.state, BatchState::Failed);
        assert_eq!(batch.relayer_transaction_id.as_deref(), Some("tx-1"));
        assert!(batch.error.as_deref().unwrap().contains("STATE_FAILED"), "{:?}", batch.error);
        assert_eq!(job.batches[1].state, BatchState::Planned);
        assert_eq!(world.with(|s| s.polls), 0, "never polled");
        assert!(began.elapsed() < POLL_EVERY, "never settled");
    }

    #[tokio::test(start_paused = true)]
    async fn a_429_while_polling_stops_asking_the_relayer() {
        let dir = TempDir::new();
        let world = Arc::new(fake(3, &dir));
        world.with(|s| s.poll_error = Some(|| RedeemError::RelayerRateLimited));
        let (_, run) = confirm(&world, select(&ids(3))).await;
        run.await.unwrap();

        assert_eq!(world.with(|s| s.polls), 1);
        assert_eq!(job_on_disk(&dir).await.batches[0].state, BatchState::Confirmed, "settled on chain");
    }

    #[tokio::test(start_paused = true)]
    async fn an_outage_while_polling_keeps_asking_every_2_s() {
        let dir = TempDir::new();
        let world = Arc::new(fake(3, &dir));
        world.with(|s| s.poll_error = Some(|| RedeemError::Transport("connection reset".to_owned())));
        let (_, run) = confirm(&world, select(&ids(3))).await;
        run.await.unwrap();

        let polls = world.with(|s| s.polls);
        let window = BATCH_LIFETIME_SECS + DEADLINE_GRACE_SECS;
        assert!(polls >= usize::try_from(window / 2 - 1).unwrap(), "{polls}");
        assert_eq!(job_on_disk(&dir).await.batches[0].state, BatchState::Confirmed);
    }

    #[tokio::test(start_paused = true)]
    async fn a_lagging_node_after_a_batch_is_read_again_before_anything_is_decided() {
        let dir = TempDir::new();
        let world = Arc::new(fake(29, &dir));
        world.script(&[Submit::ExecuteLagging, Submit::Execute]);
        let (_, run) = confirm(&world, select(&ids(29))).await;
        run.await.unwrap();

        let job = job_on_disk(&dir).await;
        assert_eq!(job.status, JobStatus::Done, "{:?}", job.batches.iter().map(|b| &b.error).collect::<Vec<_>>());
        assert_eq!(world.submits().len(), 2);
        let reads: Vec<usize> = world.with(|s| s.balance_reads.iter().map(Vec::len).collect());
        assert_eq!(reads, [29, 29, 15, 15, 14]);
    }

    #[tokio::test(start_paused = true)]
    async fn balances_that_never_read_0_after_a_confirmed_batch_are_unknown() {
        let dir = TempDir::new();
        let world = Arc::new(fake(3, &dir));
        let (_, run) = confirm(&world, select(&ids(3))).await;
        world.with(|s| s.stale_balances = 100);
        let began = tokio::time::Instant::now();
        run.await.unwrap();

        let batch = &job_on_disk(&dir).await.batches[0];
        assert_eq!(batch.state, BatchState::Unknown);
        assert_eq!(world.with(|s| s.balance_reads.len()), 2 + 4, "one read and three more");
        assert!(began.elapsed() <= Duration::from_secs(15), "{:?}", began.elapsed());
    }

    #[tokio::test(start_paused = true)]
    async fn a_chain_nonce_that_stays_behind_the_relayer_is_a_nonce_mismatch() {
        let dir = TempDir::new();
        let world = Arc::new(fake(3, &dir));
        let (_, run) = confirm(&world, select(&ids(3))).await;
        world.with(|s| s.stale_nonce = 100);
        run.await.unwrap();

        assert!(world.submits().is_empty());
        let batch = &job_on_disk(&dir).await.batches[0];
        assert_eq!(batch.state, BatchState::Failed);
        assert!(batch.error.as_deref().unwrap().contains("doesn't match the chain's"), "{:?}", batch.error);
        // Dialog and start read it once each; the run once and three more times.
        assert_eq!(world.with(|s| s.state_reads_at.len()), 2 + 4);
    }

    #[tokio::test(start_paused = true)]
    async fn expiry_is_decided_only_by_a_read_begun_after_the_grace() {
        let dir = TempDir::new();
        let world = Arc::new(fake(3, &dir));
        world.script(&[Submit::TimeoutUnseen]);
        // Long reads, so one begins before the grace ends and finishes after it.
        world.with(|s| s.state_delay = Duration::from_secs(19));
        let (_, run) = confirm(&world, select(&ids(3))).await;
        run.await.unwrap();

        let job = job_on_disk(&dir).await;
        assert_eq!(job.batches[0].state, BatchState::Expired);
        let settle_at = job.batches[0].deadline.unwrap() + DEADLINE_GRACE_SECS;
        let last = *world.with(|s| s.state_reads_at.clone()).last().unwrap();
        assert!(last >= settle_at, "decided by a read begun at {last}, grace ends at {settle_at}");
    }

    #[tokio::test(start_paused = true)]
    async fn a_404_while_polling_is_asked_again_like_an_outage() {
        let dir = TempDir::new();
        let world = Arc::new(fake(3, &dir));
        world.with(|s| {
            s.poll_error = Some(|| RedeemError::RelayerRejected { status: 404, message: "not found".to_owned() })
        });
        let (_, run) = confirm(&world, select(&ids(3))).await;
        run.await.unwrap();
        assert!(world.with(|s| s.polls) > 100, "kept polling every 2 s");

        let dir = TempDir::new();
        let world = Arc::new(fake(3, &dir));
        world.with(|s| {
            s.poll_error = Some(|| RedeemError::RelayerRejected { status: 400, message: "bad request".to_owned() })
        });
        let (_, run) = confirm(&world, select(&ids(3))).await;
        run.await.unwrap();
        assert_eq!(world.with(|s| s.polls), 1, "any other refusal switches to the chain");
    }

    #[tokio::test(start_paused = true)]
    async fn a_batch_the_job_file_couldnt_hold_is_not_signed() {
        let dir = TempDir::new();
        let world = Arc::new(fake(29, &dir));
        let (_, run) = confirm(&world, select(&ids(29))).await;
        // The host slept for an hour between the click and the first batch.
        world.with(|s| s.clock_jump = Duration::from_secs(3600));
        run.await.unwrap();

        assert!(world.submits().is_empty());
        let job = job_on_disk(&dir).await;
        assert_eq!(job.status, JobStatus::Failed);
        assert_eq!(job.batches[0].state, BatchState::Failed);
        assert_eq!(job.batches[0].nonce, None, "never signed");
        assert_eq!(job.batches[0].error.as_deref(), Some(TOO_LATE_TEXT));
        assert_eq!(row_outcomes(&job)[&elon(20)], RowOutcome::NotSent);
    }

    // ── The wallet signature ───────────────────────────────────────────────────

    #[tokio::test(start_paused = true)]
    async fn the_wallet_signature_never_reaches_the_job_file_or_the_logs() {
        let logs = crate::engine::test_support::Captured::default();
        let _guard = logs.install();
        for step in [Submit::RejectEchoingSignature, Submit::FailEchoingSignature] {
            let dir = TempDir::new();
            let world = Arc::new(fake(3, &dir));
            world.script(&[step]);
            let (_, run) = confirm(&world, select(&ids(3))).await;
            run.await.unwrap();

            let signature = world.with(|s| s.last_signature.clone()).unwrap();
            let digits = signature.trim_start_matches("0x");
            let file = std::fs::read_to_string(dir.0.join(JOB_FILE)).unwrap();
            let job = job_on_disk(&dir).await;
            assert_eq!(job.batches[0].state, BatchState::Failed, "{step:?}");
            assert!(!file.contains(digits), "{step:?}: {file}");
            assert!(!file.contains(&digits[..64]) && !file.contains(&digits[64..128]), "{step:?}: r or s");
            assert!(job.batches[0].error.as_deref().unwrap().contains(builder_auth::REDACTED), "{step:?}");
            assert!(!logs.text().contains(digits), "{step:?}: {}", logs.text());
        }
        assert!(logs.text().contains(builder_auth::REDACTED), "the failures were logged: {}", logs.text());
    }

    #[test]
    fn any_signature_shaped_hex_is_taken_out_of_relayer_text() {
        let signature = format!("0x{}", "ab".repeat(65));
        let tx_hash = format!("0x{}", "cd".repeat(32));
        let text = format!("bad signature {signature} for {tx_hash}; also 0x{}", "e".repeat(131));
        let scrubbed = Scrub::default().text(&text);
        assert_eq!(
            scrubbed,
            format!("bad signature {} for {tx_hash}; also 0x{}", builder_auth::REDACTED, "e".repeat(131))
        );
        // Glued to other text, or cut short, it isn't a signature.
        let cut = format!("sig={signature}… and 0x{}", "1".repeat(129));
        assert_eq!(Scrub::default().text(&cut), format!("sig={}… and 0x{}", builder_auth::REDACTED, "1".repeat(129)));
    }

    #[tokio::test(start_paused = true)]
    async fn a_resumed_batch_s_signature_is_taken_out_too() {
        let dir = TempDir::new();
        let world = Arc::new(fake(3, &dir));
        write_job(&dir.0, &stored_job(&[(3, BatchState::Submitted, 0)], JobStatus::Running), None).await.unwrap();
        let signature = format!("0x{}", "9f".repeat(65));
        world.with(|s| {
            s.key_stored = true;
            let error = format!("signature {signature} rejected");
            s.txs.insert(
                "tx-1".to_owned(),
                RelayerTx {
                    transaction_id: "tx-1".to_owned(),
                    state: RelayerState::Failed,
                    tx_hash: None,
                    error: Some(error),
                },
            );
        });
        resume_in(Arc::clone(&world)).await.unwrap().unwrap().await.unwrap();

        let file = std::fs::read_to_string(dir.0.join(JOB_FILE)).unwrap();
        assert!(!file.contains(&signature[2..]), "{file}");
        assert!(job_on_disk(&dir).await.batches[0].error.as_deref().unwrap().contains(builder_auth::REDACTED));
    }

    // ── One job at a time, across processes ─────────────────────────────────────

    /// The run lock, taken as another process would: its own open file.
    fn lock_as_another_process(dir: &TempDir) -> std::fs::File {
        let file =
            std::fs::OpenOptions::new().write(true).create(true).truncate(false).open(dir.0.join(LOCK_FILE)).unwrap();
        file.try_lock().unwrap();
        file
    }

    #[tokio::test(start_paused = true)]
    async fn a_job_run_by_another_process_blocks_start_and_resume() {
        let dir = TempDir::new();
        let world = Arc::new(fake(3, &dir));
        let selection = select(&ids(3));
        let shown = dry_run_in(&*world, &selection).await.unwrap();
        let other = lock_as_another_process(&dir);

        let err = start_in(Arc::clone(&world), selection.clone(), shown.digest).await.unwrap_err();
        assert!(matches!(err, RedeemError::JobInProgress { other_wallet: None }), "{err:?}");
        write_job(&dir.0, &stored_job(&[(3, BatchState::Signing, 0)], JobStatus::Running), None).await.unwrap();
        assert!(resume_in(Arc::clone(&world)).await.unwrap().is_none(), "the other process is running it");
        assert!(world.submits().is_empty());

        drop(other);
        std::fs::remove_file(dir.0.join(JOB_FILE)).unwrap();
        let (_, run) = start_in(Arc::clone(&world), selection, shown.digest).await.unwrap();
        run.await.unwrap();
        assert_eq!(world.submits().len(), 1);
    }

    #[tokio::test]
    async fn the_run_lock_is_exclusive_until_released_and_owner_only() {
        let dir = TempDir::new();
        let first = RunSlot::claim(&dir.0).await.unwrap().unwrap();
        assert!(RunSlot::claim(&dir.0).await.unwrap().is_none());
        // A copy handed to a pending write keeps it held after the slot itself is gone.
        let writing = first.clone();
        drop(first);
        assert!(RunSlot::claim(&dir.0).await.unwrap().is_none());
        drop(writing);
        let again = RunSlot::claim(&dir.0).await.unwrap();
        assert!(again.is_some());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(dir.0.join(LOCK_FILE)).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    #[tokio::test]
    async fn a_status_poll_with_nothing_to_resume_takes_no_lock() {
        let dir = TempDir::new();
        let world = Arc::new(fake(3, &dir));
        // Never even opened, so a start running at the same moment can't find it taken.
        assert!(resume_in(Arc::clone(&world)).await.unwrap().is_none(), "no job");
        assert!(!dir.0.join(LOCK_FILE).exists());
        write_job(&dir.0, &stored_job(&[(3, BatchState::Confirmed, 0)], JobStatus::Done), None).await.unwrap();
        assert!(resume_in(Arc::clone(&world)).await.unwrap().is_none(), "a finished job");
        assert!(!dir.0.join(LOCK_FILE).exists());
    }

    // ── Safe ───────────────────────────────────────────────────────────────────

    /// The signer's Polymarket Safe: v1.3.0, the signer its one owner, no guard, holding `n` Elon rows.
    const NOT_A_SAFE: &str = crate::redeem::NOT_A_SAFE_1_3_0;

    fn fake_safe(n: u64, dir: &TempDir) -> Fake {
        let world = fake(n, dir);
        let signer = world.signer.address();
        let safe = polymarket_client_sdk_v2::derive_safe_wallet(signer, polymarket_client_sdk_v2::POLYGON).unwrap();
        world.with(|s| {
            s.wallet = safe;
            s.chain.deposit = false;
            s.chain.kind = Some(SignatureType::GnosisSafe);
            s.chain.safe_version = Some("1.3.0".to_owned());
            s.chain.safe_owners = vec![signer];
            s.chain.safe_threshold = U256::from(1);
        });
        world
    }

    fn check_named<'a>(dry: &'a DryRun, name: &str) -> &'a Check {
        dry.checks.iter().find(|c| c.name == name).unwrap_or_else(|| panic!("no {name} row: {:?}", dry.checks))
    }

    #[tokio::test]
    async fn a_safe_dry_run_reads_naturally_and_plans_as_a_deposit_wallet_does() {
        let dir = TempDir::new();
        let world = fake_safe(29, &dir);
        let (safe, signer) = (world.wallet(), world.signer.address());
        let selection = select(&ids(29));
        let dry = dry_run_in(&world, &selection).await.unwrap();

        assert!(dry.blocking.is_none(), "{:?}", dry.blocking);
        assert_eq!(dry.kind(), CloseoutWallet::Safe);
        assert_eq!((dry.wallet, dry.signer, dry.selected), (safe, signer, 29));
        assert_eq!(dry.plan.batches().map(<[PlannedCall]>::len).collect::<Vec<_>>(), [15, 14]);
        let names: Vec<&str> = dry.checks.iter().map(|c| c.name).collect();
        assert_eq!(names, ["Wallet", "Owner", "Guard", "Wallet nonce", "Approval", "Signing", "Builder key"]);
        assert!(dry.checks.iter().all(|c| c.ok), "{:?}", dry.checks);
        assert_eq!(check_named(&dry, "Wallet").detail, format!("{safe} · Gnosis Safe 1.3.0"));
        assert_eq!(check_named(&dry, "Owner").detail, format!("this bot's signer {signer}, 1 of 1"));
        assert_eq!(check_named(&dry, "Guard").detail, "none");
        assert_eq!(check_named(&dry, "Wallet nonce").detail, "on-chain 7");
        assert_eq!(check_named(&dry, "Signing").detail, "matches the Safe");

        // The digest commits to the kind of wallet, and is stable.
        assert_eq!(dry.digest, CloseoutWallet::Safe.plan_digest(&dry.plan));
        assert_ne!(dry.digest, dry.plan.digest());
        assert_eq!(dry_run_in(&world, &selection).await.unwrap().digest, dry.digest);
        // The Safe hashed batch 1 (once per dry run); no key, nothing sent, no Deposit Wallet read.
        assert_eq!(world.with(|s| s.hash_reads), 2);
        assert_eq!(world.with(|s| s.keys_created), 0);
        assert!(world.submits().is_empty());
        assert!(world.with(|s| s.relayer_reads.is_empty()));
    }

    #[tokio::test]
    async fn a_safe_with_a_stored_key_compares_the_relayers_safe_nonce() {
        let dir = TempDir::new();
        let world = fake_safe(2, &dir);
        world.with(|s| s.key_stored = true);
        let dry = dry_run_in(&world, &select(&ids(2))).await.unwrap();
        assert!(dry.blocking.is_none(), "{:?}", dry.blocking);
        assert_eq!(check_named(&dry, "Wallet nonce").detail, "on-chain 7 · relayer 7");
        assert_eq!(world.with(|s| s.relayer_reads.clone()), ["safe_nonce"]);
    }

    #[tokio::test]
    async fn each_failing_safe_check_refuses_alone_with_its_own_row() {
        let dir = TempDir::new();
        let selection = select(&ids(29));
        let other = Address::repeat_byte(9);
        type Setup = fn(&mut State);
        let cases: [(&str, &str, Setup); 8] = [
            ("Owner", "SafeOwners", |s| s.chain.safe_owners = vec![Address::repeat_byte(9)]),
            ("Owner", "SafeOwners", |s| s.chain.safe_owners.push(Address::repeat_byte(9))),
            ("Owner", "SafeOwners", |s| s.chain.safe_threshold = U256::from(2)),
            ("Guard", "SafeGuardSet", |s| s.chain.safe_guard = Address::repeat_byte(9)),
            ("Wallet nonce", "NonceMismatch", |s| {
                s.key_stored = true;
                s.relayer_nonce_offset = 1;
            }),
            ("Approval", "RouterNotApproved", |s| s.chain.approved = false),
            ("Signing", "SafeHashMismatch", |s| s.hash_script.push_back(HashAnswer::Foreign)),
            ("Signing", "Transport", |s| s.hash_script.push_back(HashAnswer::Unreadable)),
        ];
        for (row, error, setup) in cases {
            let world = fake_safe(29, &dir);
            world.with(setup);
            let dry = match dry_run_in(&world, &selection).await {
                Ok(dry) => dry,
                Err(e) => panic!("{row}: {e:?}"),
            };
            let failed: Vec<&str> = dry.checks.iter().filter(|c| !c.ok).map(|c| c.name).collect();
            assert_eq!(failed, [row], "{error}: {:?}", dry.checks);
            let blocking = format!("{:?}", dry.blocking);
            assert!(blocking.starts_with(&format!("Some({error}")), "{row}: {blocking}");
            assert!(world.submits().is_empty());
            assert_eq!(world.with(|s| s.keys_created), 0);
        }

        let world = fake_safe(29, &dir);
        world.with(|s| s.chain.safe_owners = vec![other, world.signer.address()]);
        let dry = dry_run_in(&world, &selection).await.unwrap();
        assert_eq!(
            check_named(&dry, "Owner").detail,
            format!(
                "{other}, {}, 1 of 2: not this bot's signer {} alone",
                world.signer.address(),
                world.signer.address()
            )
        );
        let world = fake_safe(29, &dir);
        world.with(|s| s.chain.safe_guard = other);
        let dry = dry_run_in(&world, &select(&ids(29))).await.unwrap();
        assert_eq!(check_named(&dry, "Guard").detail, format!("{other} checks every transaction"));
        let world = fake_safe(29, &dir);
        world.with(|s| s.hash_script.push_back(HashAnswer::Foreign));
        let dry = dry_run_in(&world, &select(&ids(29))).await.unwrap();
        assert!(check_named(&dry, "Signing")
            .detail
            .starts_with(&format!("the Safe hashes batch 1 as {}", B256::repeat_byte(0xee))));
    }

    #[tokio::test]
    async fn no_safe_1_3_0_at_the_signers_safe_address_is_refused_before_anything_else() {
        let dir = TempDir::new();
        let selection = select(&ids(29));
        for (version, detail) in [
            (None, "no Gnosis Safe answers at this address"),
            (Some("1.4.1"), "is Gnosis Safe 1.4.1, not 1.3.0"),
            (Some("1.3.0\n<b>"), "is Gnosis Safe of another version, not 1.3.0"),
        ] {
            let world = fake_safe(29, &dir);
            world.with(|s| s.chain.safe_version = version.map(str::to_owned));
            let dry = dry_run_in(&world, &selection).await.unwrap();
            assert_eq!(dry.checks.len(), 1, "{:?}", dry.checks);
            failed_check(&dry, "Wallet");
            assert!(dry.checks[0].detail.ends_with(detail), "{}", dry.checks[0].detail);
            assert!(matches!(dry.blocking, Some(RedeemError::UnsupportedWallet(crate::redeem::NOT_A_SAFE_1_3_0))));
            assert!(dry.plan.calls.is_empty());
            assert_eq!(world.with(|s| s.hash_reads), 0);
        }
    }

    #[tokio::test]
    async fn a_confirmation_never_starts_a_plan_for_the_other_kind_of_wallet() {
        let dir = TempDir::new();
        let world = Arc::new(fake_safe(3, &dir));
        let selection = select(&ids(3));
        let shown = dry_run_in(&*world, &selection).await.unwrap();
        // The same plan's digest as a Deposit Wallet would confirm it.
        let as_deposit = CloseoutWallet::DepositWallet.plan_digest(&shown.plan);
        let err = start_in(Arc::clone(&world), selection.clone(), as_deposit).await.unwrap_err();
        assert!(matches!(err, RedeemError::PlanChanged), "{err:?}");
        assert!(world.submits().is_empty());
        assert!(status(&dir.0).await.unwrap().is_none(), "no job is written");
        start_in(Arc::clone(&world), selection, shown.digest).await.unwrap().1.await.unwrap();
        assert_eq!(world.submits().len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_safe_close_out_runs_batch_by_batch_through_the_safe_endpoints() {
        let dir = TempDir::new();
        let world = Arc::new(fake_safe(16, &dir));
        let (started, run) = confirm(&world, select(&ids(16))).await;
        assert_eq!(started.calls, 16);
        run.await.unwrap();

        // 15 calls through MultiSend, then 1 straight to the Router; each accepted by the Safe at its nonce.
        assert_eq!(world.submits(), [(U256::from(START_NONCE), 15), (U256::from(START_NONCE + 1), 1)]);
        let seen = world.with(|s| s.file_seen.clone());
        assert_eq!(seen.first().map(String::as_str), Some("submit:0=Signing"));
        assert!(seen.contains(&"poll:1=Submitted".to_owned()), "{seen:?}");
        let reads = world.with(|s| s.relayer_reads.clone());
        assert!(reads.iter().all(|r| r.starts_with("safe_")), "{reads:?}");
        assert_eq!(reads.iter().filter(|r| **r == "safe_nonce").count(), 2);
        // The dialog's and the start's dry runs, then once before each batch.
        assert_eq!(world.with(|s| s.hash_reads), 4);

        let job = job_on_disk(&dir).await;
        assert_eq!(job.status, JobStatus::Done);
        assert_eq!((job.wallet, job.signer), (world.wallet(), world.signer.address()));
        assert!(job.batches.iter().all(|b| b.state == BatchState::Confirmed && b.tx_hash.is_some()));
        assert_eq!(summary(&job), JobSummary { closed: 16, total: 16, received: U256::ZERO, first_failure: None });
    }

    #[tokio::test(start_paused = true)]
    async fn the_runner_refuses_a_batch_the_safe_hashes_otherwise_and_signs_nothing() {
        for answer in [HashAnswer::Foreign, HashAnswer::Unreadable] {
            let dir = TempDir::new();
            let world = Arc::new(fake_safe(29, &dir));
            // The dialog's and the start's dry runs see the same hash; batch 2 doesn't.
            world.with(|s| s.hash_script = [HashAnswer::Same, HashAnswer::Same, HashAnswer::Same, answer].into());
            let (_, run) = confirm(&world, select(&ids(29))).await;
            run.await.unwrap();

            assert_eq!(world.submits(), [(U256::from(START_NONCE), 15)], "{answer:?}");
            assert_eq!(world.with(|s| s.file_seen.iter().filter(|f| f.starts_with("submit")).count()), 1);
            let job = job_on_disk(&dir).await;
            assert_eq!(job.batches[0].state, BatchState::Confirmed);
            let refused = &job.batches[1];
            assert_eq!(refused.state, BatchState::Failed);
            assert_eq!((refused.nonce, refused.deadline, refused.submitted_at), (None, None, None), "never signing");
            let error = refused.error.clone().unwrap();
            match answer {
                HashAnswer::Foreign => {
                    assert!(error.starts_with("This Safe hashes the close-out as 0xeeee"), "{error}")
                }
                _ => assert!(error.contains("the Safe's transaction hash: unreadable reply"), "{error}"),
            }
            assert_eq!(job.status, JobStatus::Failed);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn the_runner_refuses_a_batch_once_the_safe_changed_and_signs_nothing() {
        const OTHER: Address = address!("0x00000000000000000000000000000000000000aa");
        let changes: [(&str, ChainChange, RedeemError); 6] = [
            ("version", |c| c.safe_version = Some("1.4.1".to_owned()), RedeemError::UnsupportedWallet(NOT_A_SAFE)),
            ("gone", |c| c.safe_version = None, RedeemError::UnsupportedWallet(NOT_A_SAFE)),
            ("owner added", |c| c.safe_owners.push(OTHER), RedeemError::SafeOwners),
            ("owner swapped", |c| c.safe_owners = vec![OTHER], RedeemError::SafeOwners),
            ("threshold", |c| c.safe_threshold = U256::from(2), RedeemError::SafeOwners),
            ("guard", |c| c.safe_guard = OTHER, RedeemError::SafeGuardSet),
        ];
        for (what, change, refusal) in changes {
            let dir = TempDir::new();
            let world = Arc::new(fake_safe(29, &dir));
            world.with(|s| s.change_after_submit = Some(change));
            let (_, run) = confirm(&world, select(&ids(29))).await;
            run.await.unwrap();

            assert_eq!(world.submits(), [(U256::from(START_NONCE), 15)], "{what}");
            assert_eq!(world.with(|s| s.file_seen.iter().filter(|f| f.starts_with("submit")).count()), 1, "{what}");
            let job = job_on_disk(&dir).await;
            assert_eq!(job.batches[0].state, BatchState::Confirmed, "{what}");
            let refused = &job.batches[1];
            assert_eq!(refused.state, BatchState::Failed, "{what}");
            assert_eq!((refused.nonce, refused.deadline, refused.submitted_at), (None, None, None), "{what}");
            assert_eq!(refused.error, Some(refusal.to_string()), "{what}");
            assert_eq!(job.status, JobStatus::Failed, "{what}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_safe_batch_seen_only_as_a_moved_nonce_is_unknown_never_confirmed() {
        let dir = TempDir::new();
        let world = Arc::new(fake_safe(3, &dir));
        world.with(|s| s.chain.payouts.values_mut().for_each(|payout| *payout = U256::from(TEN)));
        // It ran and its balances read 0, but no answer named its transaction.
        world.script(&[Submit::TimeoutAfterExecute]);
        let (_, run) = confirm(&world, select(&ids(3))).await;
        run.await.unwrap();

        assert_eq!(
            world.with(|s| (s.chain.nonce, s.chain.balances[&elon(0)])),
            (U256::from(START_NONCE + 1), U256::ZERO)
        );
        let job = job_on_disk(&dir).await;
        assert_eq!(job.batches[0].state, BatchState::Unknown);
        assert_eq!(job.batches[0].error.as_deref(), Some(SAFE_UNPROVEN_TEXT));
        assert_eq!(job.status, JobStatus::Unknown);
        let summary = summary(&job);
        assert_eq!((summary.closed, summary.received), (0, U256::ZERO), "no payout is counted");
    }

    /// The log `execTransaction` emits from `emitter` for `hash`.
    fn safe_log(emitter: Address, topic: B256, hash: B256) -> ReceiptLog {
        safe::execution_log(emitter, topic, hash)
    }

    #[tokio::test(start_paused = true)]
    async fn a_safe_receipt_without_the_safe_s_own_success_of_the_batch_confirms_nothing() {
        const OTHER: Address = address!("0x00000000000000000000000000000000000000aa");
        let shapes: [fn(Address, B256) -> Vec<ReceiptLog>; 4] = [
            |_, _| Vec::new(),
            |_, digest| vec![safe_log(OTHER, safe::EXECUTION_SUCCESS, digest)],
            |safe, _| vec![safe_log(safe, safe::EXECUTION_SUCCESS, B256::repeat_byte(0x06))],
            |safe, digest| vec![safe_log(safe, keccak256("ExecutionFromModuleSuccess(address)"), digest)],
        ];
        for (shape, logs) in shapes.into_iter().enumerate() {
            let dir = TempDir::new();
            let world = Arc::new(fake_safe(3, &dir));
            world.with(|s| s.chain.payouts.values_mut().for_each(|payout| *payout = U256::from(TEN)));
            world.script(&[Submit::ExecuteLogging(logs)]);
            let (_, run) = confirm(&world, select(&ids(3))).await;
            run.await.unwrap();

            let job = job_on_disk(&dir).await;
            let batch = &job.batches[0];
            assert_eq!(batch.state, BatchState::Unknown, "{shape}");
            let tx = batch.tx_hash.unwrap();
            assert_eq!(batch.error, Some(RedeemError::SafeTxNotRun { tx }.to_string()), "{shape}");
            assert_eq!(summary(&job).received, U256::ZERO, "{shape}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn the_safe_s_execution_failure_of_the_batch_fails_it() {
        let dir = TempDir::new();
        let world = Arc::new(fake_safe(3, &dir));
        world.script(&[Submit::ExecuteLogging(|safe, digest| vec![safe_log(safe, safe::EXECUTION_FAILURE, digest)])]);
        let (_, run) = confirm(&world, select(&ids(3))).await;
        run.await.unwrap();

        let job = job_on_disk(&dir).await;
        let batch = &job.batches[0];
        assert_eq!(batch.state, BatchState::Failed);
        assert_eq!(batch.error, Some(RedeemError::SafeCallsFailed { tx: batch.tx_hash.unwrap() }.to_string()));
        assert_eq!(job.status, JobStatus::Failed);
    }

    #[tokio::test(start_paused = true)]
    async fn a_safe_batch_never_seen_to_run_is_unknown_not_expired() {
        let dir = TempDir::new();
        let world = Arc::new(fake_safe(3, &dir));
        world.script(&[Submit::TimeoutUnseen]);
        let began = tokio::time::Instant::now();
        let (_, run) = confirm(&world, select(&ids(3))).await;
        run.await.unwrap();

        let job = job_on_disk(&dir).await;
        assert_eq!(job.batches[0].state, BatchState::Unknown, "a Safe transaction has no deadline");
        assert_eq!(job.batches[0].error.as_deref(), Some(SAFE_UNSETTLED_TEXT));
        assert_eq!(job.status, JobStatus::Unknown);
        let waited = began.elapsed().as_secs();
        assert!(waited >= BATCH_LIFETIME_SECS + DEADLINE_GRACE_SECS, "{waited}");
        assert!(waited <= BATCH_LIFETIME_SECS + DEADLINE_GRACE_SECS + CHAIN_RECHECK.as_secs(), "{waited}");
    }

    #[tokio::test(start_paused = true)]
    async fn a_reverted_safe_receipt_fails_the_batch() {
        let dir = TempDir::new();
        let world = Arc::new(fake_safe(3, &dir));
        world.script(&[Submit::RevertReceipt]);
        let (_, run) = confirm(&world, select(&ids(3))).await;
        run.await.unwrap();
        let job = job_on_disk(&dir).await;
        assert_eq!(job.batches[0].state, BatchState::Failed);
        assert!(job.batches[0].error.as_deref().unwrap().contains("reverted on-chain"), "{:?}", job.batches[0].error);
    }

    #[tokio::test(start_paused = true)]
    async fn a_safe_relayer_nonce_ahead_of_the_chain_stops_before_signing() {
        let dir = TempDir::new();
        let world = Arc::new(fake_safe(3, &dir));
        let (_, run) = {
            let selection = select(&ids(3));
            let shown = dry_run_in(&*world, &selection).await.unwrap();
            // After the dialog: the relayer counts one more Safe transaction than the chain shows.
            world.with(|s| s.relayer_nonce_offset = 1);
            start_in(Arc::clone(&world), selection, shown.digest).await.unwrap()
        };
        run.await.unwrap();
        assert!(world.submits().is_empty());
        let job = job_on_disk(&dir).await;
        assert_eq!(job.batches[0].state, BatchState::Failed);
        assert!(
            job.batches[0].error.as_deref().unwrap().contains("doesn't match the chain's"),
            "{:?}",
            job.batches[0].error
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_lagging_node_after_a_safe_batch_is_read_again() {
        let dir = TempDir::new();
        let world = Arc::new(fake_safe(29, &dir));
        world.script(&[Submit::ExecuteLagging, Submit::Execute]);
        let (_, run) = confirm(&world, select(&ids(29))).await;
        run.await.unwrap();
        assert_eq!(world.submits(), [(U256::from(START_NONCE), 15), (U256::from(START_NONCE + 1), 14)]);
        assert_eq!(job_on_disk(&dir).await.status, JobStatus::Done);
    }

    #[tokio::test(start_paused = true)]
    async fn restart_a_submitted_safe_batch_polls_the_safe_endpoint() {
        let dir = TempDir::new();
        let world = Arc::new(fake_safe(3, &dir));
        let mut job = stored_job(&[(3, BatchState::Submitted, 0)], JobStatus::Running);
        job.wallet = world.wallet();
        write_job(&dir.0, &job, None).await.unwrap();
        let hash = B256::repeat_byte(0xcd);
        world.with(|s| {
            s.key_stored = true;
            s.chain.nonce = U256::from(START_NONCE + 1);
            for k in 0..3 {
                s.chain.balances.insert(elon(k), U256::ZERO);
            }
            s.chain.receipts.insert(hash, ReceiptStatus { success: true, block: 1 });
            s.chain.receipt_logs.insert(hash, vec![stored_safe_success(&job, 0)]);
            let tx = RelayerTx {
                transaction_id: "tx-1".to_owned(),
                state: RelayerState::Confirmed,
                tx_hash: Some(hash),
                error: None,
            };
            s.txs.insert("tx-1".to_owned(), tx);
        });
        resume_in(Arc::clone(&world)).await.unwrap().unwrap().await.unwrap();

        assert_eq!(world.with(|s| s.relayer_reads.clone()), ["safe_transaction"]);
        let job = job_on_disk(&dir).await;
        assert_eq!(job.batches[0].state, BatchState::Confirmed);
        assert_eq!(job.status, JobStatus::Done);
        assert_eq!(world.with(|s| s.hash_reads), 0, "a restarted job signs nothing");
    }

    #[tokio::test(start_paused = true)]
    async fn restart_a_signing_safe_batch_with_an_unused_nonce_is_unknown_after_the_window() {
        let dir = TempDir::new();
        let world = Arc::new(fake_safe(3, &dir));
        let mut job = stored_job(&[(3, BatchState::Signing, 0)], JobStatus::Running);
        job.wallet = world.wallet();
        write_job(&dir.0, &job, None).await.unwrap();
        resume_in(Arc::clone(&world)).await.unwrap().unwrap().await.unwrap();
        let job = job_on_disk(&dir).await;
        assert_eq!(job.batches[0].state, BatchState::Unknown);
        assert_eq!(job.status, JobStatus::Unknown);
        assert!(world.submits().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn the_safe_signature_never_reaches_the_job_file() {
        let dir = TempDir::new();
        let world = Arc::new(fake_safe(3, &dir));
        world.script(&[Submit::FailEchoingSignature]);
        let (_, run) = confirm(&world, select(&ids(3))).await;
        run.await.unwrap();
        let signature = world.with(|s| s.last_signature.clone()).unwrap();
        let file = std::fs::read_to_string(dir.0.join(JOB_FILE)).unwrap();
        let digits = signature.trim_start_matches("0x");
        assert!(!file.contains(digits) && !file.contains(&digits[..64]) && !file.contains(&digits[64..128]), "{file}");
        let job = job_on_disk(&dir).await;
        assert_eq!(job.batches[0].state, BatchState::Failed);
        assert!(job.batches[0].error.as_deref().unwrap().contains("[redacted]"), "{:?}", job.batches[0].error);
    }

    /// The Safe's `ExecutionSuccess` of batch `index` of a stored Safe job, as signed at its nonce.
    fn stored_safe_success(job: &JobRecord, index: usize) -> ReceiptLog {
        let batch = &job.batches[index];
        let calls: Vec<relayer::Call> = batch
            .calls
            .iter()
            .map(|call| relayer::Call { target: call.target, value: U256::ZERO, data: call.data.clone() })
            .collect();
        let tx = safe::safe_tx(&calls, batch.nonce.unwrap()).unwrap();
        safe_log(job.wallet, safe::EXECUTION_SUCCESS, safe::digest(job.wallet, &tx))
    }

    /// An ended job of the fake's Safe: batch 0 confirmed at `START_NONCE` when `two`, then the signed batch in
    /// `state` (at the next nonce) with `tx_hash` and `error`.
    fn earlier_safe_job(
        world: &Fake,
        two: bool,
        state: BatchState,
        tx_hash: Option<B256>,
        error: Option<String>,
    ) -> JobRecord {
        let batches = if two { vec![(3, BatchState::Confirmed, 0), (3, state, 0)] } else { vec![(3, state, 0)] };
        let mut job = stored_job(&batches, final_status_of(state));
        job.wallet = world.wallet();
        let last = job.batches.last_mut().unwrap();
        last.relayer_transaction_id = Some("tx-9".to_owned());
        last.tx_hash = tx_hash;
        last.error = error;
        job
    }

    fn final_status_of(state: BatchState) -> JobStatus {
        if state == BatchState::Failed {
            JobStatus::Failed
        } else {
            JobStatus::Unknown
        }
    }

    const HELD_ROW: &str = "Earlier close-out";

    #[tokio::test(start_paused = true)]
    async fn a_signed_safe_batch_that_hasn_t_settled_holds_its_nonce_against_any_new_close_out() {
        let reverted = Some(RedeemError::ReceiptReverted { tx: B256::repeat_byte(0xcd) }.to_string());
        let cases = [
            ("unknown", false, BatchState::Unknown, None, Some(SAFE_UNSETTLED_TEXT.to_owned())),
            ("reverted", false, BatchState::Failed, Some(B256::repeat_byte(0xcd)), reverted),
            ("relayer failed", false, BatchState::Failed, None, Some(RELAYER_FAILURE.to_owned())),
            ("second batch", true, BatchState::Unknown, None, Some(SAFE_UNSETTLED_TEXT.to_owned())),
        ];
        for (what, two, state, tx_hash, error) in cases {
            let dir = TempDir::new();
            let world = Arc::new(fake_safe(6, &dir));
            let job = earlier_safe_job(&world, two, state, tx_hash, error);
            let held = job.batches.last().unwrap().nonce.unwrap();
            write_job(&dir.0, &job, None).await.unwrap();
            let before = std::fs::read(dir.0.join(JOB_FILE)).unwrap();
            world.with(|s| s.chain.nonce = held);
            let selection = select(&[elon(3), elon(4), elon(5)]);

            let dry = dry_run_in(&*world, &selection).await.unwrap();
            assert!(matches!(dry.blocking, Some(RedeemError::SafeNonceReserved { nonce }) if nonce == held), "{what}");
            let row = check_named(&dry, HELD_ROW);
            assert!(!row.ok, "{what}");
            assert_eq!(
                row.detail,
                format!("a signed Safe transaction at nonce {held} hasn't settled and may still run")
            );
            assert_eq!(
                RedeemError::SafeNonceReserved { nonce: held }.to_string(),
                format!(
                    "Earlier close-out: a signed Safe transaction at nonce {held} hasn't settled and may still run. \
                     Check polymarket.com before trying again."
                )
            );
            assert!(dry.checks.iter().filter(|c| c.name != HELD_ROW).all(|c| c.ok), "{what}: {:?}", dry.checks);

            let refused = start_in(Arc::clone(&world), selection, dry.digest).await.map(|_| ()).unwrap_err();
            assert!(
                matches!(refused, RedeemError::SafeNonceReserved { nonce } if nonce == held),
                "{what}: {refused:?}"
            );
            assert_eq!(std::fs::read(dir.0.join(JOB_FILE)).unwrap(), before, "{what}: the record stays as it was");
            assert!(world.submits().is_empty(), "{what}");
            assert_eq!(world.with(|s| (s.keys_created, s.hash_reads)), (0, 1), "{what}: only the dialog's hash read");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_running_safe_job_s_signing_batch_holds_its_nonce_in_the_dialog_too() {
        let dir = TempDir::new();
        let world = Arc::new(fake_safe(3, &dir));
        let mut job = stored_job(&[(3, BatchState::Signing, 0)], JobStatus::Running);
        job.wallet = world.wallet();
        write_job(&dir.0, &job, None).await.unwrap();
        let dry = dry_run_in(&*world, &select(&ids(3))).await.unwrap();
        assert!(matches!(dry.blocking, Some(RedeemError::SafeNonceReserved { .. })), "{:?}", dry.blocking);
        let refused = start_in(Arc::clone(&world), select(&ids(3)), dry.digest).await.map(|_| ()).unwrap_err();
        assert!(matches!(refused, RedeemError::JobInProgress { other_wallet: None }), "{refused:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn once_the_safe_passes_a_held_nonce_the_earlier_batch_is_settled_before_a_new_job() {
        /// An earlier batch as recorded, its receipt (status, and the topic of the Safe's log for its digest), and
        /// what it settles to.
        struct Case {
            what: &'static str,
            state: BatchState,
            tx_hash: Option<B256>,
            error: Option<String>,
            mined: Option<(bool, B256)>,
            settled: (BatchState, Option<String>),
            status: JobStatus,
        }
        let hash = B256::repeat_byte(0xcd);
        let unsettled = || Some(SAFE_UNSETTLED_TEXT.to_owned());
        let unproven = (BatchState::Unknown, Some(SAFE_UNPROVEN_TEXT.to_owned()));
        let cases = [
            Case {
                what: "no hash",
                state: BatchState::Unknown,
                tx_hash: None,
                error: unsettled(),
                mined: None,
                settled: unproven.clone(),
                status: JobStatus::Unknown,
            },
            Case {
                what: "proven",
                state: BatchState::Unknown,
                tx_hash: Some(hash),
                error: unsettled(),
                mined: Some((true, safe::EXECUTION_SUCCESS)),
                settled: (BatchState::Confirmed, None),
                status: JobStatus::Done,
            },
            Case {
                what: "reverted",
                state: BatchState::Failed,
                tx_hash: Some(hash),
                error: Some(RedeemError::ReceiptReverted { tx: hash }.to_string()),
                mined: Some((false, safe::EXECUTION_SUCCESS)),
                settled: unproven.clone(),
                status: JobStatus::Unknown,
            },
            Case {
                what: "calls failed",
                state: BatchState::Unknown,
                tx_hash: Some(hash),
                error: unsettled(),
                mined: Some((true, safe::EXECUTION_FAILURE)),
                settled: (BatchState::Failed, Some(RedeemError::SafeCallsFailed { tx: hash }.to_string())),
                status: JobStatus::Failed,
            },
            Case {
                what: "other event",
                state: BatchState::Unknown,
                tx_hash: Some(hash),
                error: unsettled(),
                mined: Some((true, B256::repeat_byte(0x44))),
                settled: unproven,
                status: JobStatus::Unknown,
            },
        ];
        for Case { what, state, tx_hash, error, mined, settled, status } in cases {
            let dir = TempDir::new();
            let world = Arc::new(fake_safe(6, &dir));
            let job = earlier_safe_job(&world, false, state, tx_hash, error);
            write_job(&dir.0, &job, None).await.unwrap();
            world.with(|s| {
                // Something used the held nonce; the earlier batch's positions read 0.
                s.chain.nonce = U256::from(START_NONCE + 1);
                for k in 0..3 {
                    s.chain.balances.insert(elon(k), U256::ZERO);
                }
                if let (Some(hash), Some((success, topic))) = (tx_hash, mined) {
                    s.chain.receipts.insert(hash, ReceiptStatus { success, block: 1 });
                    let mut log = stored_safe_success(&job, 0);
                    log.topics = vec![topic];
                    s.chain.receipt_logs.insert(hash, if success { vec![log] } else { Vec::new() });
                }
            });
            let selection = select(&[elon(3), elon(4), elon(5)]);
            let dry = dry_run_in(&*world, &selection).await.unwrap();
            assert!(dry.blocking.is_none(), "{what}: {:?}", dry.blocking);
            assert!(dry.checks.iter().all(|c| c.name != HELD_ROW), "{what}");

            // A start that stops at its own dry run still leaves the earlier batch settled.
            let changed = start_in(Arc::clone(&world), selection.clone(), B256::ZERO).await.map(|_| ()).unwrap_err();
            assert!(matches!(changed, RedeemError::PlanChanged), "{what}: {changed:?}");
            let earlier = job_on_disk(&dir).await;
            assert_eq!(earlier.job_id, job.job_id, "{what}");
            assert_eq!((earlier.batches[0].state, earlier.batches[0].error.clone()), settled, "{what}");
            assert_eq!(earlier.status, status, "{what}");
            assert!(world.submits().is_empty(), "{what}");

            let (started, run) = start_in(Arc::clone(&world), selection, dry.digest).await.unwrap();
            run.await.unwrap();
            let next = job_on_disk(&dir).await;
            assert_ne!(next.job_id, job.job_id, "{what}");
            assert_eq!((started.calls, next.status), (3, JobStatus::Done), "{what}");
            assert_eq!(world.submits(), [(U256::from(START_NONCE + 1), 3)], "{what}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_deposit_wallet_s_earlier_close_out_holds_no_nonce() {
        let dir = TempDir::new();
        let world = Arc::new(fake(6, &dir));
        let mut job = stored_job(&[(3, BatchState::Unknown, 0)], JobStatus::Unknown);
        job.batches[0].error = Some(UNKNOWN_TEXT.to_owned());
        write_job(&dir.0, &job, None).await.unwrap();
        let selection = select(&[elon(3), elon(4), elon(5)]);
        let dry = dry_run_in(&*world, &selection).await.unwrap();
        assert!(dry.blocking.is_none() && dry.checks.iter().all(|c| c.name != HELD_ROW), "{:?}", dry.checks);
        let (_, run) = start_in(Arc::clone(&world), selection, dry.digest).await.unwrap();
        run.await.unwrap();
        assert_eq!(world.submits(), [(U256::from(START_NONCE), 3)]);
    }

    /// What a Safe batch's error ends with when it failed after it was sent.
    fn may_still_run(nonce: u64) -> String {
        format!(
            " The signed Safe transaction at nonce {nonce} hasn't settled and may still run until the Safe's nonce \
             moves past it. Check polymarket.com before trying again."
        )
    }

    #[tokio::test(start_paused = true)]
    async fn a_safe_batch_that_failed_after_it_was_sent_says_it_may_still_run() {
        let cases: [(Submit, &str); 5] = [
            (Submit::Fail, RELAYER_FAILURE),
            (Submit::ReplyFailed, "STATE_FAILED"),
            (Submit::RevertReceipt, "reverted on-chain"),
            (Submit::RateLimited, "quota is used up"),
            (Submit::RejectEchoingSignature, builder_auth::REDACTED),
        ];
        for (step, reason) in cases {
            let dir = TempDir::new();
            let world = Arc::new(fake_safe(3, &dir));
            world.script(&[step]);
            let (_, run) = confirm(&world, select(&ids(3))).await;
            run.await.unwrap();

            let job = job_on_disk(&dir).await;
            let batch = &job.batches[0];
            assert_eq!((batch.state, batch.nonce), (BatchState::Failed, Some(U256::from(START_NONCE))), "{step:?}");
            let error = batch.error.clone().unwrap();
            assert!(error.ends_with(&may_still_run(START_NONCE)), "{step:?}: {error}");
            assert!(error.to_lowercase().contains(&reason.to_lowercase()), "{step:?}: {error}");
            assert_eq!(summary(&job).first_failure, Some(error), "{step:?}: the toast says so too");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_safe_batch_that_failed_before_anything_was_sent_holds_no_nonce() {
        let dir = TempDir::new();
        let world = Arc::new(fake_safe(3, &dir));
        world.script(&[Submit::KeyUnreadable]);
        let (_, run) = confirm(&world, select(&ids(3))).await;
        run.await.unwrap();

        assert!(world.submits().is_empty());
        let job = job_on_disk(&dir).await;
        let batch = &job.batches[0];
        assert_eq!(batch.state, BatchState::Failed);
        assert_eq!((batch.nonce, batch.deadline, batch.submitted_at), (None, None, None), "no signature escaped");
        assert_eq!(batch.error, Some(RedeemError::BuilderKeyUnreadable(KEY_UNREADABLE.to_owned()).to_string()));
        assert_eq!(job.status, JobStatus::Failed);

        // Nothing holds the Safe's nonce: the next close-out runs at the same one.
        let dry = dry_run_in(&*world, &select(&ids(3))).await.unwrap();
        assert!(dry.blocking.is_none() && dry.checks.iter().all(|c| c.name != HELD_ROW), "{:?}", dry.checks);
        let (_, run) = start_in(Arc::clone(&world), select(&ids(3)), dry.digest).await.unwrap();
        run.await.unwrap();
        assert_eq!(world.submits(), [(U256::from(START_NONCE), 3)]);
        assert_eq!(job_on_disk(&dir).await.status, JobStatus::Done);
    }

    #[tokio::test(start_paused = true)]
    async fn the_runner_refuses_a_batch_when_the_safe_s_nonce_isnt_the_one_it_would_sign() {
        let dir = TempDir::new();
        let world = Arc::new(fake_safe(29, &dir));
        // After batch 1 the Safe's state answers one nonce further than its nonce read did.
        world.with(|s| s.change_after_submit = Some(|c| c.safe_state_nonce_skew = 1));
        let (_, run) = confirm(&world, select(&ids(29))).await;
        run.await.unwrap();

        assert_eq!(world.submits(), [(U256::from(START_NONCE), 15)]);
        let job = job_on_disk(&dir).await;
        let refused = &job.batches[1];
        assert_eq!(refused.state, BatchState::Failed);
        assert_eq!((refused.nonce, refused.deadline, refused.submitted_at), (None, None, None), "never signing");
        let moved =
            RedeemError::SafeNonceMoved { signing: U256::from(START_NONCE + 1), safe: U256::from(START_NONCE + 2) };
        assert_eq!(refused.error, Some(moved.to_string()));
        assert_eq!(
            moved.to_string(),
            format!(
                "The Safe's nonce reads {}, not {} as this batch was about to be signed with, so nothing was signed \
                 or sent.",
                START_NONCE + 2,
                START_NONCE + 1
            )
        );
    }

    /// The record of an unsettled Safe batch at `START_NONCE` from `safe`, signed by `signer`.
    fn another_wallet_s_held_job(safe: Address, signer: Address) -> JobRecord {
        let mut job = stored_job(&[(3, BatchState::Unknown, 0)], JobStatus::Unknown);
        (job.wallet, job.signer) = (safe, signer);
        job.batches[0].error = Some(SAFE_UNSETTLED_TEXT.to_owned());
        job
    }

    #[tokio::test(start_paused = true)]
    async fn another_wallet_s_unsettled_safe_batch_holds_nothing_here_and_is_named_in_the_log() {
        let logs = crate::engine::test_support::Captured::default();
        let _guard = logs.install();
        let safe_of = |signer| polymarket_client_sdk_v2::derive_safe_wallet(signer, polymarket_client_sdk_v2::POLYGON);
        let other_signer = PrivateKeySigner::from_bytes(&B256::repeat_byte(0x22)).unwrap().address();
        let (deposit_dir, safe_dir) = (TempDir::new(), TempDir::new());
        // (this bot's wallet, the earlier job's Safe and signer): moved to a Deposit Wallet, or to another Safe.
        let cases = [
            (
                "deposit wallet",
                fake(6, &deposit_dir),
                safe_of(test_signer().address()).unwrap(),
                test_signer().address(),
            ),
            ("another safe", fake_safe(6, &safe_dir), safe_of(other_signer).unwrap(), other_signer),
        ];
        for (what, world, safe, signer) in cases {
            let world = Arc::new(world);
            let dir = world.dir.clone();
            write_job(&dir, &another_wallet_s_held_job(safe, signer), None).await.unwrap();
            let selection = select(&[elon(3), elon(4), elon(5)]);
            let dry = dry_run_in(&*world, &selection).await.unwrap();
            assert!(dry.blocking.is_none() && dry.checks.iter().all(|c| c.name != HELD_ROW), "{what}");
            let (_, run) = start_in(Arc::clone(&world), selection, dry.digest).await.unwrap();
            run.await.unwrap();

            assert_eq!(world.submits(), [(U256::from(START_NONCE), 3)], "{what}");
            let next = status(&dir).await.unwrap().unwrap();
            assert_eq!((next.wallet, next.status), (world.wallet(), JobStatus::Done), "{what}");
            let named = format!(
                "Safe {safe}'s earlier close-out: a signed Safe transaction at nonce {START_NONCE} may still run"
            );
            assert!(logs.text().contains(&named), "{what}: {}", logs.text());
        }
    }

    // ── Proxy ──────────────────────────────────────────────────────────────────

    /// The fake as the signer's Polymarket Proxy wallet: deployed, the hub's nonce for the signer at `START_NONCE`.
    fn fake_proxy(n: u64, dir: &TempDir) -> Fake {
        let world = fake(n, dir);
        let signer = world.signer.address();
        let wallet = polymarket_client_sdk_v2::derive_proxy_wallet(signer, polymarket_client_sdk_v2::POLYGON).unwrap();
        world.with(|s| {
            s.wallet = wallet;
            s.chain.deposit = false;
            s.chain.kind = Some(SignatureType::Proxy);
            s.chain.code = proxy::PROXY_RUNTIME.to_vec();
        });
        world
    }

    fn reads_of(world: &Fake, endpoint: &str) -> usize {
        world.with(|s| s.relayer_reads.iter().filter(|r| **r == endpoint).count())
    }

    #[tokio::test]
    async fn a_proxy_dry_run_reads_naturally_and_plans_as_a_deposit_wallet_does() {
        let dir = TempDir::new();
        let world = fake_proxy(29, &dir);
        let (wallet, signer) = (world.wallet(), world.signer.address());
        let selection = select(&ids(29));
        let dry = dry_run_in(&world, &selection).await.unwrap();

        assert!(dry.blocking.is_none(), "{:?}", dry.blocking);
        assert_eq!(dry.kind(), CloseoutWallet::Proxy);
        assert_eq!((dry.wallet, dry.signer, dry.selected), (wallet, signer, 29));
        assert_eq!(dry.plan.batches().map(<[PlannedCall]>::len).collect::<Vec<_>>(), [15, 14]);
        let names: Vec<&str> = dry.checks.iter().map(|c| c.name).collect();
        assert_eq!(names, ["Wallet", "Wallet nonce", "Approval", "Test run", "Gas limit", "Signing", "Builder key"]);
        assert!(dry.checks.iter().all(|c| c.ok), "{:?}", dry.checks);
        assert_eq!(check_named(&dry, "Wallet").detail, format!("{wallet} · Polymarket Proxy wallet"));
        assert_eq!(check_named(&dry, "Wallet nonce").detail, "relay hub 7 · relayer 7");
        assert_eq!(check_named(&dry, "Test run").detail, "batch 1 runs from this wallet");
        assert_eq!(check_named(&dry, "Gas limit").detail, "1200000 for batch 1, within the bot's 3000000");
        assert_eq!(check_named(&dry, "Signing").detail, "the relay hub accepts batch 1 as signed");

        // The digest commits to the kind of wallet, and is stable.
        assert_eq!(dry.digest, CloseoutWallet::Proxy.plan_digest(&dry.plan));
        assert_ne!(dry.digest, dry.plan.digest());
        assert_eq!(dry_run_in(&world, &selection).await.unwrap().digest, dry.digest);
        // The hub checked batch 1 once per dry run; no key, nothing sent, and only the relay payload asked for.
        assert_eq!(world.with(|s| s.relay_checks), 2);
        assert_eq!(world.with(|s| s.keys_created), 0);
        assert!(world.submits().is_empty());
        assert_eq!(world.with(|s| s.relayer_reads.clone()), ["relay_payload", "relay_payload"]);
    }

    #[tokio::test]
    async fn each_failing_proxy_check_refuses_alone_with_its_own_row() {
        let dir = TempDir::new();
        let selection = select(&ids(29));
        type Setup = fn(&mut State);
        let cases: [(&str, &str, Setup); 10] = [
            ("Wallet nonce", "NonceMismatch", |s| s.payload_skews = [1, 1].into()),
            ("Wallet nonce", "Transport", |s| {
                s.payload_error =
                    Some(|| RedeemError::Transport("the relayer's relay for this request: 503".to_owned()))
            }),
            ("Approval", "RouterNotApproved", |s| s.chain.approved = false),
            ("Test run", "ProxyTestRunFailed", |s| s.chain.proxy_test_run = Err("BatchCallFailed".to_owned())),
            ("Gas limit", "ProxyGasOverCeiling", |s| s.chain.proxy_gas = Ok(2_600_000)),
            ("Gas limit", "ProxyTestRunFailed", |s| s.chain.proxy_gas = Err("out of gas".to_owned())),
            ("Gas limit", "Transport", |s| s.chain.proxy_gas = Ok(20_000)),
            ("Signing", "RelayHubRefused", |s| s.relay_script.push_back(RelayAnswer::Status(3))),
            ("Signing", "RelayHubRefused", |s| s.relay_script.push_back(RelayAnswer::Status(1))),
            ("Signing", "Transport", |s| s.relay_script.push_back(RelayAnswer::Unreadable)),
        ];
        for (row, error, setup) in cases {
            let world = fake_proxy(29, &dir);
            world.with(setup);
            let dry = match dry_run_in(&world, &selection).await {
                Ok(dry) => dry,
                Err(e) => panic!("{row}: {e:?}"),
            };
            let failed: Vec<&str> = dry.checks.iter().filter(|c| !c.ok).map(|c| c.name).collect();
            assert_eq!(failed, [row], "{error}: {:?}", dry.checks);
            let blocking = format!("{:?}", dry.blocking);
            assert!(blocking.starts_with(&format!("Some({error}")), "{row}: {blocking}");
            assert!(world.submits().is_empty());
            assert_eq!(world.with(|s| s.keys_created), 0);
            if row == "Wallet nonce" {
                // No relay at the hub's own nonce: batch 1 isn't signed at all.
                assert!(dry.checks.iter().all(|c| c.name != "Signing"), "{:?}", dry.checks);
                assert_eq!(world.with(|s| s.relay_checks), 0);
            }
        }

        let world = fake_proxy(29, &dir);
        world.with(|s| s.payload_skews = [1].into());
        let dry = dry_run_in(&world, &selection).await.unwrap();
        assert_eq!(check_named(&dry, "Wallet nonce").detail, "relay hub 7 · relayer 8");
        let world = fake_proxy(29, &dir);
        world.with(|s| s.chain.proxy_gas = Ok(2_600_000));
        let dry = dry_run_in(&world, &selection).await.unwrap();
        assert_eq!(check_named(&dry, "Gas limit").detail, "batch 1 needs 3120000, over the bot's 3000000");
        let world = fake_proxy(29, &dir);
        world.with(|s| s.chain.proxy_test_run = Err("BatchCallFailed".to_owned()));
        let dry = dry_run_in(&world, &selection).await.unwrap();
        assert_eq!(check_named(&dry, "Test run").detail, "batch 1 reverts: BatchCallFailed");
        assert!(dry.checks.iter().all(|c| c.name != "Gas limit" && c.name != "Signing"), "{:?}", dry.checks);
        let world = fake_proxy(29, &dir);
        world.with(|s| s.relay_script.push_back(RelayAnswer::Status(3)));
        let dry = dry_run_in(&world, &selection).await.unwrap();
        assert_eq!(check_named(&dry, "Signing").detail, "the relay hub would refuse batch 1 as signed (code 3)");
        assert_eq!(
            dry.blocking.unwrap().to_string(),
            "Polymarket's relay hub would refuse this batch as signed (the proxy factory refused it). Nothing was sent."
        );
    }

    #[tokio::test]
    async fn the_hub_s_unreadable_answer_never_shows_the_signature_it_was_asked_about() {
        let dir = TempDir::new();
        let world = fake_proxy(29, &dir);
        world.with(|s| s.relay_script.push_back(RelayAnswer::Unreadable));
        let dry = dry_run_in(&world, &select(&ids(29))).await.unwrap();
        let signature = world.with(|s| s.checked_signature.clone()).unwrap();
        let row = check_named(&dry, "Signing").detail.clone();
        let blocking = dry.blocking.unwrap().to_string();
        for text in [&row, &blocking] {
            assert!(!text.contains(&signature[..64]) && !text.contains(&signature[64..128]), "{text}");
            assert!(text.contains(builder_auth::REDACTED), "{text}");
        }
        assert!(row.starts_with("can't be checked with the relay hub: "), "{row}");
    }

    #[tokio::test]
    async fn no_polymarket_proxy_code_at_the_signers_proxy_address_is_refused_before_anything_else() {
        let dir = TempDir::new();
        let selection = select(&ids(29));
        let mut other_implementation = proxy::PROXY_RUNTIME.to_vec();
        other_implementation[20] ^= 1;
        for (code, detail) in [
            (Vec::new(), "no contract at this address"),
            (vec![0x60, 0x80], "its code isn't Polymarket's Proxy wallet's"),
            (other_implementation, "its code isn't Polymarket's Proxy wallet's"),
        ] {
            let world = fake_proxy(29, &dir);
            world.with(|s| s.chain.code = code);
            let dry = dry_run_in(&world, &selection).await.unwrap();
            assert_eq!(dry.checks.len(), 1, "{:?}", dry.checks);
            failed_check(&dry, "Wallet");
            assert_eq!(dry.checks[0].detail, format!("{}: {detail}", world.wallet()));
            assert!(matches!(
                dry.blocking,
                Some(RedeemError::UnsupportedWallet(crate::redeem::NOT_A_POLYMARKET_PROXY))
            ));
            assert!(dry.plan.calls.is_empty());
            assert_eq!(world.with(|s| s.relay_checks), 0);
        }
    }

    #[tokio::test]
    async fn a_confirmation_never_starts_a_proxy_plan_for_another_kind_of_wallet() {
        let dir = TempDir::new();
        let world = Arc::new(fake_proxy(3, &dir));
        let selection = select(&ids(3));
        let shown = dry_run_in(&*world, &selection).await.unwrap();
        for other in [CloseoutWallet::DepositWallet, CloseoutWallet::Safe] {
            let err =
                start_in(Arc::clone(&world), selection.clone(), other.plan_digest(&shown.plan)).await.unwrap_err();
            assert!(matches!(err, RedeemError::PlanChanged), "{other:?}: {err:?}");
        }
        assert!(world.submits().is_empty());
        assert!(status(&dir.0).await.unwrap().is_none(), "no job is written");
        start_in(Arc::clone(&world), selection, shown.digest).await.unwrap().1.await.unwrap();
        assert_eq!(world.submits().len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_proxy_close_out_runs_batch_by_batch_through_the_relay_hub() {
        let dir = TempDir::new();
        let world = Arc::new(fake_proxy(16, &dir));
        let (started, run) = confirm(&world, select(&ids(16))).await;
        assert_eq!(started.calls, 16);
        run.await.unwrap();

        // 15 calls, then 1, each signed for the relay at the hub's nonce and accepted by the hub
        // (`assert_proxy_accepts`).
        assert_eq!(world.submits(), [(U256::from(START_NONCE), 15), (U256::from(START_NONCE + 1), 1)]);
        let seen = world.with(|s| s.file_seen.clone());
        assert_eq!(seen.first().map(String::as_str), Some("submit:0=Signing"));
        assert!(seen.contains(&"poll:1=Submitted".to_owned()), "{seen:?}");
        // The two dry runs, then twice before each batch: the nonce agreement and the batch's own fresh relay.
        assert_eq!(reads_of(&world, "relay_payload"), 6);
        let reads = world.with(|s| s.relayer_reads.clone());
        assert!(reads.iter().all(|r| *r == "relay_payload" || *r == "safe_transaction"), "{reads:?}");
        // The two dry runs' batch 1, then each batch as signed, before it was sent.
        assert_eq!(world.with(|s| s.relay_checks), 4);

        let job = job_on_disk(&dir).await;
        assert_eq!(job.status, JobStatus::Done);
        assert_eq!((job.wallet, job.signer), (world.wallet(), world.signer.address()));
        assert!(job.batches.iter().all(|b| b.state == BatchState::Confirmed && b.tx_hash.is_some()));
        assert_eq!(summary(&job), JobSummary { closed: 16, total: 16, received: U256::ZERO, first_failure: None });
    }

    #[tokio::test(start_paused = true)]
    async fn the_runner_sends_nothing_the_relay_hub_would_refuse_and_holds_no_nonce_for_it() {
        for answer in [RelayAnswer::Status(1), RelayAnswer::Status(2), RelayAnswer::Status(3), RelayAnswer::Unreadable]
        {
            let dir = TempDir::new();
            let world = Arc::new(fake_proxy(29, &dir));
            // The dialog's and the start's dry runs and batch 1 pass; batch 2 as signed doesn't.
            world.with(|s| {
                s.relay_script = [RelayAnswer::Honest, RelayAnswer::Honest, RelayAnswer::Honest, answer].into()
            });
            let (_, run) = confirm(&world, select(&ids(29))).await;
            run.await.unwrap();

            assert_eq!(world.submits(), [(U256::from(START_NONCE), 15)], "{answer:?}");
            let job = job_on_disk(&dir).await;
            assert_eq!(job.batches[0].state, BatchState::Confirmed);
            let refused = &job.batches[1];
            assert_eq!(refused.state, BatchState::Failed, "{answer:?}");
            assert_eq!((refused.nonce, refused.deadline), (None, None), "{answer:?}: nothing holds the nonce");
            let error = refused.error.clone().unwrap();
            match answer {
                RelayAnswer::Status(status) => {
                    assert_eq!(error, RedeemError::RelayHubRefused { status: U256::from(status) }.to_string())
                }
                _ => {
                    let signature = world.with(|s| s.checked_signature.clone()).unwrap();
                    assert!(!error.contains(&signature[..64]) && error.contains(builder_auth::REDACTED), "{error}");
                }
            }
            assert_eq!(job.status, JobStatus::Failed);

            // Nothing holds the hub's nonce: the next close-out runs at it.
            let dry = dry_run_in(&*world, &select(&ids(29))).await.unwrap();
            assert!(dry.blocking.is_none() && dry.checks.iter().all(|c| c.name != HELD_ROW), "{:?}", dry.checks);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_proxy_batch_is_saved_as_signing_only_once_the_relay_hub_accepts_it() {
        // The dialog's and the start's dry runs pass; the hub never answers about batch 1 as signed.
        let hang_at_batch_1 = || [RelayAnswer::Honest, RelayAnswer::Honest, RelayAnswer::Hang].into();

        // Stopped while the hub checks it: nothing on disk holds the nonce, so the restart releases the job.
        let dir = TempDir::new();
        let world = Arc::new(fake_proxy(3, &dir));
        world.with(|s| s.relay_script = hang_at_batch_1());
        let (_, run) = confirm(&world, select(&ids(3))).await;
        while world.with(|s| s.relay_checks) < 3 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        let job = job_on_disk(&dir).await;
        assert_eq!(job.status, JobStatus::Running);
        let batch = &job.batches[0];
        assert_eq!((batch.state, batch.nonce, batch.deadline), (BatchState::Planned, None, None));
        run.abort();
        assert!(run.await.unwrap_err().is_cancelled());

        resume_in(Arc::clone(&world)).await.unwrap().unwrap().await.unwrap();
        let job = job_on_disk(&dir).await;
        assert_eq!(job.status, JobStatus::Failed);
        assert!(job.batches.iter().all(|b| b.nonce.is_none() && b.deadline.is_none()), "{:?}", job.batches);
        assert!(world.submits().is_empty());
        let dry = dry_run_in(&*world, &select(&ids(3))).await.unwrap();
        assert!(dry.blocking.is_none() && dry.checks.iter().all(|c| c.name != HELD_ROW), "{:?}", dry.checks);
        let (_, run) = confirm(&world, select(&ids(3))).await;
        run.await.unwrap();
        assert_eq!(world.submits(), [(U256::from(START_NONCE), 3)], "the next start runs at the same nonce");

        // Timed out: the batch fails with no nonce and nothing sent.
        let dir = TempDir::new();
        let world = Arc::new(fake_proxy(3, &dir));
        world.with(|s| s.relay_script = hang_at_batch_1());
        let (_, run) = confirm(&world, select(&ids(3))).await;
        run.await.unwrap();
        let job = job_on_disk(&dir).await;
        let batch = &job.batches[0];
        assert_eq!((batch.state, batch.nonce, batch.deadline), (BatchState::Failed, None, None));
        let timeout = RedeemError::Timeout("the relay hub's check of the batch").to_string();
        assert_eq!(batch.error.as_deref(), Some(timeout.as_str()));
        assert!(world.submits().is_empty());
        let dry = dry_run_in(&*world, &select(&ids(3))).await.unwrap();
        assert!(dry.blocking.is_none() && dry.checks.iter().all(|c| c.name != HELD_ROW), "{:?}", dry.checks);
    }

    #[tokio::test(start_paused = true)]
    async fn no_proxy_dry_run_signs_while_a_close_out_of_the_wallet_runs() {
        let refuses_unsigned = |world: &Fake, dry: &DryRun, checks: usize| {
            let row = check_named(dry, "Signing");
            assert_eq!((row.ok, row.detail.as_str()), (false, "not checked: a close-out is running"));
            assert!(matches!(dry.blocking, Some(RedeemError::JobInProgress { other_wallet: None })), "{dry:?}");
            assert!(dry.checks.iter().all(|c| c.name != HELD_ROW), "{:?}", dry.checks);
            assert_eq!(world.with(|s| s.relay_checks), checks, "nothing signed for the hub to check");
        };

        // The runner is between the hub's check of batch 1 and saving it as signing: nothing on disk holds the nonce.
        let dir = TempDir::new();
        let world = Arc::new(fake_proxy(3, &dir));
        world.with(|s| s.relay_script = [RelayAnswer::Honest, RelayAnswer::Honest, RelayAnswer::Hang].into());
        let (_, run) = confirm(&world, select(&ids(3))).await;
        while world.with(|s| s.relay_checks) < 3 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        let runner_s = world.with(|s| s.checked_signature.clone());
        let dry = dry_run_in(&*world, &select(&ids(3))).await.unwrap();
        refuses_unsigned(&world, &dry, 3);
        assert_eq!(world.with(|s| s.checked_signature.clone()), runner_s);
        run.abort();
        assert!(run.await.unwrap_err().is_cancelled());

        // A running job a stopped bot left, and a job running at a nonce it already saved: the same.
        for batches in [[(3, BatchState::Planned, 0)], [(3, BatchState::Submitted, 0)]] {
            let dir = TempDir::new();
            let world = Arc::new(fake_proxy(3, &dir));
            let mut job = stored_job(&batches, JobStatus::Running);
            job.wallet = world.wallet();
            write_job(&dir.0, &job, None).await.unwrap();
            let dry = dry_run_in(&*world, &select(&ids(3))).await.unwrap();
            refuses_unsigned(&world, &dry, 0);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn the_runner_refuses_a_proxy_batch_once_the_wallet_or_its_gas_changed_and_signs_nothing() {
        let changes: [(&str, ChainChange, RedeemError); 4] = [
            ("code", |c| c.code = vec![0xfe], RedeemError::UnsupportedWallet(crate::redeem::NOT_A_POLYMARKET_PROXY)),
            ("no code", |c| c.code = Vec::new(), RedeemError::UnsupportedWallet(crate::redeem::NOT_A_POLYMARKET_PROXY)),
            (
                "gas over",
                |c| c.proxy_gas = Ok(2_600_000),
                RedeemError::ProxyGasOverCeiling { needed: 3_120_000, ceiling: proxy::GAS_LIMIT_CEILING },
            ),
            (
                "estimate reverts",
                |c| c.proxy_gas = Err("BatchCallFailed".to_owned()),
                RedeemError::ProxyTestRunFailed("BatchCallFailed".to_owned()),
            ),
        ];
        for (what, change, refusal) in changes {
            let dir = TempDir::new();
            let world = Arc::new(fake_proxy(29, &dir));
            world.with(|s| s.change_after_submit = Some(change));
            let (_, run) = confirm(&world, select(&ids(29))).await;
            run.await.unwrap();

            assert_eq!(world.submits(), [(U256::from(START_NONCE), 15)], "{what}");
            assert_eq!(world.with(|s| s.relay_checks), 3, "{what}: batch 2 was never signed");
            let job = job_on_disk(&dir).await;
            let refused = &job.batches[1];
            assert_eq!(refused.state, BatchState::Failed, "{what}");
            assert_eq!((refused.nonce, refused.deadline, refused.submitted_at), (None, None, None), "{what}");
            assert_eq!(refused.error, Some(refusal.to_string()), "{what}");
            assert_eq!(job.status, JobStatus::Failed, "{what}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn the_runner_refuses_a_proxy_batch_when_the_relayer_and_the_hub_disagree() {
        /// The relay payload reads' skews, then the batch refused (after the ones before it were sent) and the
        /// nonces the relayer and the hub gave.
        struct Case {
            skews: &'static [u64],
            index: usize,
            relayer: u64,
            chain: u64,
        }
        let cases = [
            // Batch 2's nonce agreement: the relayer counts one more than the hub, read after read.
            Case { skews: &[0, 0, 0, 0, 1], index: 1, relayer: START_NONCE + 2, chain: START_NONCE + 1 },
            // Batch 1's own relay, asked again just before signing, names the next nonce.
            Case { skews: &[0, 0, 0, 1], index: 0, relayer: START_NONCE + 1, chain: START_NONCE },
        ];
        for Case { skews, index, relayer, chain } in cases {
            let dir = TempDir::new();
            let world = Arc::new(fake_proxy(29, &dir));
            world.with(|s| s.payload_skews = skews.iter().copied().collect());
            let (_, run) = confirm(&world, select(&ids(29))).await;
            run.await.unwrap();

            assert_eq!(world.submits().len(), index, "{skews:?}");
            let job = job_on_disk(&dir).await;
            let refused = &job.batches[index];
            assert_eq!(refused.state, BatchState::Failed, "{skews:?}");
            assert_eq!((refused.nonce, refused.deadline), (None, None), "{skews:?}: never signing");
            let mismatch = RedeemError::NonceMismatch { relayer: U256::from(relayer), chain: U256::from(chain) };
            assert_eq!(refused.error, Some(mismatch.to_string()), "{skews:?}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_proxy_receipt_without_the_hub_s_relay_of_exactly_the_batch_confirms_nothing() {
        let shapes: [ProxyLogs; 5] = [
            |_, _, _| Vec::new(),
            // The hub's OK, but no position moved.
            |signer, wallet, _| proxy::relayed_run_logs(signer, wallet, &[], 0),
            // Another amount moved than the batch redeems.
            |signer, wallet, ran| {
                let other: Vec<(U256, U256)> = ran.iter().map(|(id, amount)| (*id, *amount - U256::from(1))).collect();
                proxy::relayed_run_logs(signer, wallet, &other, 0)
            },
            // Another signer's relayed call.
            |_, wallet, ran| proxy::relayed_run_logs(Address::repeat_byte(0x99), wallet, &ran, 0),
            // The positions moved without the hub's record of relaying the batch.
            |signer, wallet, ran| {
                let mut logs = proxy::relayed_run_logs(signer, wallet, &ran, 0);
                logs.pop();
                logs
            },
        ];
        for (shape, logs) in shapes.into_iter().enumerate() {
            let dir = TempDir::new();
            let world = Arc::new(fake_proxy(3, &dir));
            world.with(|s| s.chain.payouts.values_mut().for_each(|payout| *payout = U256::from(TEN)));
            world.script(&[Submit::ExecuteProxyLogging(logs)]);
            let (_, run) = confirm(&world, select(&ids(3))).await;
            run.await.unwrap();

            let job = job_on_disk(&dir).await;
            let batch = &job.batches[0];
            assert_eq!(batch.state, BatchState::Unknown, "{shape}");
            let tx = batch.tx_hash.unwrap();
            assert_eq!(batch.error, Some(RedeemError::ProxyTxNotRelayed { tx }.to_string()), "{shape}");
            assert_eq!(summary(&job).received, U256::ZERO, "{shape}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn the_hub_s_relay_of_the_batch_with_its_calls_failing_fails_it() {
        let dir = TempDir::new();
        let world = Arc::new(fake_proxy(3, &dir));
        world.script(&[Submit::ExecuteProxyLogging(|signer, wallet, ran| {
            proxy::relayed_run_logs(signer, wallet, &ran, 1)
        })]);
        let (_, run) = confirm(&world, select(&ids(3))).await;
        run.await.unwrap();

        let job = job_on_disk(&dir).await;
        let batch = &job.batches[0];
        assert_eq!(batch.state, BatchState::Failed);
        assert_eq!(batch.error, Some(RedeemError::ProxyCallsFailed { tx: batch.tx_hash.unwrap() }.to_string()));
        assert_eq!(job.status, JobStatus::Failed);
    }

    #[tokio::test(start_paused = true)]
    async fn a_proxy_batch_is_settled_only_from_the_transaction_that_relays_its_own_request() {
        type Resend = fn(&mut proxy::relayCallCall);
        /// The batch's state and error, from the named transaction's hash.
        type Settled = fn(B256) -> (BatchState, Option<String>);
        let ok: ProxyLogs = |signer, wallet, ran| proxy::relayed_run_logs(signer, wallet, &ran, 0);
        let failed: ProxyLogs = |signer, wallet, _| proxy::relayed_run_logs(signer, wallet, &[], 1);
        let not_ours = |tx| (BatchState::Unknown, Some(RedeemError::ProxyTxNotRelayed { tx }.to_string()));
        let cases: [(&str, ProxyLogs, Resend, Settled); 6] = [
            ("its own run", ok, |_| {}, |_| (BatchState::Confirmed, None)),
            (
                "its own failed run",
                failed,
                |_| {},
                |tx| (BatchState::Failed, Some(RedeemError::ProxyCallsFailed { tx }.to_string())),
            ),
            (
                "another request of the signer whose calls failed",
                failed,
                |call| {
                    let other = relayer::Call { target: ROUTER, value: U256::ZERO, data: Bytes::from_static(&[1]) };
                    call.encodedFunction = proxy::proxy_data(&[other]).unwrap();
                },
                not_ours,
            ),
            ("an earlier request of the same positions", ok, |call| call.nonce -= U256::from(1u8), not_ours),
            ("a run whose signature isn't the signer's", ok, |call| call.signature = vec![0x1b; 65].into(), not_ours),
            ("a relayed call of another recipient", ok, |call| call.recipient = Address::repeat_byte(0x77), not_ours),
        ];
        for (what, logs, resend, settled) in cases {
            let dir = TempDir::new();
            let world = Arc::new(fake_proxy(3, &dir));
            world.with(|s| s.chain.payouts.values_mut().for_each(|payout| *payout = U256::from(TEN)));
            world.script(&[Submit::ExecuteProxyAs(logs, resend)]);
            let (_, run) = confirm(&world, select(&ids(3))).await;
            run.await.unwrap();

            let job = job_on_disk(&dir).await;
            let batch = &job.batches[0];
            let tx = batch.tx_hash.unwrap();
            let (state, error) = settled(tx);
            assert_eq!((batch.state, batch.error.clone()), (state, error), "{what}");
            let closed = summary(&job);
            if state == BatchState::Confirmed {
                assert_eq!((closed.closed, closed.received), (3, U256::from(3 * TEN)), "{what}");
            } else {
                assert_eq!((closed.closed, closed.received), (0, U256::ZERO), "{what}: no payout counted");
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_proxy_run_whose_transaction_can_t_be_read_proves_nothing() {
        for answer in [SentAnswer::Unknown, SentAnswer::Unreadable] {
            let dir = TempDir::new();
            let world = Arc::new(fake_proxy(3, &dir));
            world.with(|s| {
                s.chain.payouts.values_mut().for_each(|payout| *payout = U256::from(TEN));
                s.sent_answer = answer;
            });
            let (_, run) = confirm(&world, select(&ids(3))).await;
            run.await.unwrap();

            let job = job_on_disk(&dir).await;
            let batch = &job.batches[0];
            assert_eq!(batch.state, BatchState::Unknown, "{answer:?}");
            assert_eq!(batch.error.as_deref(), Some(PROXY_UNPROVEN_TEXT), "{answer:?}");
            assert_eq!(summary(&job).received, U256::ZERO, "{answer:?}");
            assert_eq!(job.status, JobStatus::Unknown, "{answer:?}");
        }
    }

    /// What a Proxy batch's error ends with when it failed after it was sent.
    fn proxy_may_still_run(nonce: u64) -> String {
        format!(
            " The signed relayed transaction at relay hub nonce {nonce} hasn't settled and may still run until the \
             relay hub's nonce for this signer moves past it. Check polymarket.com before trying again."
        )
    }

    #[tokio::test(start_paused = true)]
    async fn a_relay_the_hub_refused_on_chain_fails_the_batch_and_holds_its_nonce() {
        let dir = TempDir::new();
        let world = Arc::new(fake_proxy(3, &dir));
        world.script(&[Submit::RefusedOnChain]);
        let (_, run) = confirm(&world, select(&ids(3))).await;
        run.await.unwrap();

        let job = job_on_disk(&dir).await;
        let batch = &job.batches[0];
        assert_eq!((batch.state, batch.nonce), (BatchState::Failed, Some(U256::from(START_NONCE))));
        let refused = RedeemError::ProxyRelayRefused { tx: batch.tx_hash.unwrap() }.to_string();
        assert_eq!(batch.error, Some(format!("{refused}{}", proxy_may_still_run(START_NONCE))));

        // The hub never used the nonce, and the signed request may still be relayed.
        let dry = dry_run_in(&*world, &select(&ids(3))).await.unwrap();
        let nonce = U256::from(START_NONCE);
        assert!(matches!(dry.blocking, Some(RedeemError::ProxyNonceReserved { nonce: held }) if held == nonce));
        let refused = start_in(Arc::clone(&world), select(&ids(3)), dry.digest).await.map(|_| ()).unwrap_err();
        assert!(matches!(refused, RedeemError::ProxyNonceReserved { nonce: held } if held == nonce), "{refused:?}");
        assert_eq!(world.submits().len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_proxy_batch_never_seen_to_run_is_unknown_not_expired() {
        let dir = TempDir::new();
        let world = Arc::new(fake_proxy(3, &dir));
        world.script(&[Submit::TimeoutUnseen]);
        let began = tokio::time::Instant::now();
        let (_, run) = confirm(&world, select(&ids(3))).await;
        run.await.unwrap();

        let job = job_on_disk(&dir).await;
        assert_eq!(job.batches[0].state, BatchState::Unknown, "a relayed request has no deadline");
        assert_eq!(job.batches[0].error.as_deref(), Some(PROXY_UNSETTLED_TEXT));
        assert_eq!(job.status, JobStatus::Unknown);
        let waited = began.elapsed().as_secs();
        assert!(waited >= BATCH_LIFETIME_SECS + DEADLINE_GRACE_SECS, "{waited}");
        assert!(waited <= BATCH_LIFETIME_SECS + DEADLINE_GRACE_SECS + CHAIN_RECHECK.as_secs(), "{waited}");
    }

    #[tokio::test(start_paused = true)]
    async fn a_proxy_batch_seen_only_as_a_moved_hub_nonce_is_unknown_never_confirmed() {
        let dir = TempDir::new();
        let world = Arc::new(fake_proxy(3, &dir));
        world.with(|s| s.chain.payouts.values_mut().for_each(|payout| *payout = U256::from(TEN)));
        // It ran and its balances read 0, but no answer named its transaction.
        world.script(&[Submit::TimeoutAfterExecute]);
        let (_, run) = confirm(&world, select(&ids(3))).await;
        run.await.unwrap();

        assert_eq!(world.with(|s| s.chain.nonce), U256::from(START_NONCE + 1));
        let job = job_on_disk(&dir).await;
        assert_eq!(job.batches[0].state, BatchState::Unknown);
        assert_eq!(job.batches[0].error.as_deref(), Some(PROXY_UNPROVEN_TEXT));
        let summary = summary(&job);
        assert_eq!((summary.closed, summary.received), (0, U256::ZERO), "no payout is counted");
    }

    #[tokio::test(start_paused = true)]
    async fn a_proxy_batch_that_failed_after_it_was_sent_says_it_may_still_run() {
        let cases: [(Submit, &str); 5] = [
            (Submit::Fail, RELAYER_FAILURE),
            (Submit::ReplyFailed, "STATE_FAILED"),
            (Submit::RevertReceipt, "reverted on-chain"),
            (Submit::RateLimited, "quota is used up"),
            (Submit::RejectEchoingSignature, builder_auth::REDACTED),
        ];
        for (step, reason) in cases {
            let dir = TempDir::new();
            let world = Arc::new(fake_proxy(3, &dir));
            world.script(&[step]);
            let (_, run) = confirm(&world, select(&ids(3))).await;
            run.await.unwrap();

            let job = job_on_disk(&dir).await;
            let batch = &job.batches[0];
            assert_eq!((batch.state, batch.nonce), (BatchState::Failed, Some(U256::from(START_NONCE))), "{step:?}");
            let error = batch.error.clone().unwrap();
            assert!(error.ends_with(&proxy_may_still_run(START_NONCE)), "{step:?}: {error}");
            assert!(error.to_lowercase().contains(&reason.to_lowercase()), "{step:?}: {error}");
            assert_eq!(summary(&job).first_failure, Some(error), "{step:?}: the toast says so too");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_proxy_batch_that_failed_before_anything_was_sent_holds_no_nonce() {
        let dir = TempDir::new();
        let world = Arc::new(fake_proxy(3, &dir));
        world.script(&[Submit::KeyUnreadable]);
        let (_, run) = confirm(&world, select(&ids(3))).await;
        run.await.unwrap();

        assert!(world.submits().is_empty());
        let job = job_on_disk(&dir).await;
        let batch = &job.batches[0];
        assert_eq!(batch.state, BatchState::Failed);
        assert_eq!((batch.nonce, batch.deadline, batch.submitted_at), (None, None, None), "no signature escaped");
        assert_eq!(batch.error, Some(RedeemError::BuilderKeyUnreadable(KEY_UNREADABLE.to_owned()).to_string()));

        let dry = dry_run_in(&*world, &select(&ids(3))).await.unwrap();
        assert!(dry.blocking.is_none() && dry.checks.iter().all(|c| c.name != HELD_ROW), "{:?}", dry.checks);
        let (_, run) = start_in(Arc::clone(&world), select(&ids(3)), dry.digest).await.unwrap();
        run.await.unwrap();
        assert_eq!(world.submits(), [(U256::from(START_NONCE), 3)]);
        assert_eq!(job_on_disk(&dir).await.status, JobStatus::Done);
    }

    /// The logs of a relayed run of batch `index` of a stored Proxy job, with the hub's `status`.
    fn stored_proxy_run(job: &JobRecord, index: usize, status: u8) -> Vec<ReceiptLog> {
        let ran: Vec<(U256, U256)> =
            job.batches[index].calls.iter().map(|call| (call.position_id.as_u256(), call.amount)).collect();
        proxy::relayed_run_logs(job.signer, job.wallet, &ran, status)
    }

    /// The transaction in which `RELAY` sent the hub batch `index` of a stored Proxy job, signed by the test signer.
    fn stored_proxy_sent(job: &JobRecord, index: usize) -> SentTx {
        let batch = &job.batches[index];
        let request = RelayRequest {
            from: job.signer,
            data: proxy::proxy_data(&record_calls(&batch.calls)).unwrap(),
            gas_limit: proxy::gas_limit(PROXY_GAS).unwrap(),
            nonce: batch.nonce.unwrap(),
            relay: RELAY,
        };
        let signature = proxy::sign(&test_signer(), &request).unwrap();
        proxy::sent_to_hub(RELAY, &proxy::relay_call(&request, &signature))
    }

    #[tokio::test(start_paused = true)]
    async fn a_signed_proxy_batch_that_hasn_t_settled_holds_its_hub_nonce_against_any_new_close_out() {
        let dir = TempDir::new();
        let world = Arc::new(fake_proxy(6, &dir));
        let job = earlier_safe_job(&world, false, BatchState::Unknown, None, Some(PROXY_UNSETTLED_TEXT.to_owned()));
        let held = job.batches[0].nonce.unwrap();
        write_job(&dir.0, &job, None).await.unwrap();
        let before = std::fs::read(dir.0.join(JOB_FILE)).unwrap();
        let selection = select(&[elon(3), elon(4), elon(5)]);

        let dry = dry_run_in(&*world, &selection).await.unwrap();
        assert!(matches!(dry.blocking, Some(RedeemError::ProxyNonceReserved { nonce }) if nonce == held));
        let row = check_named(&dry, HELD_ROW);
        assert!(!row.ok);
        assert_eq!(
            row.detail,
            format!("a signed relayed transaction at relay hub nonce {held} hasn't settled and may still run")
        );
        assert!(dry.checks.iter().filter(|c| c.name != HELD_ROW).all(|c| c.ok), "{:?}", dry.checks);
        // Nothing is signed at a nonce a signed request may still use: no Signing row, nothing for the hub to check.
        assert!(dry.checks.iter().all(|c| c.name != "Signing"), "{:?}", dry.checks);
        assert_eq!(world.with(|s| (s.relay_checks, s.checked_signature.clone())), (0, None));

        let refused = start_in(Arc::clone(&world), selection, dry.digest).await.map(|_| ()).unwrap_err();
        assert!(matches!(refused, RedeemError::ProxyNonceReserved { nonce } if nonce == held), "{refused:?}");
        assert_eq!(std::fs::read(dir.0.join(JOB_FILE)).unwrap(), before, "the record stays as it was");
        assert!(world.submits().is_empty());
        assert_eq!(world.with(|s| (s.keys_created, s.relay_checks)), (0, 0), "nothing was signed or checked");
    }

    #[tokio::test(start_paused = true)]
    async fn once_the_hub_passes_a_held_nonce_the_earlier_proxy_batch_is_settled_before_a_new_job() {
        /// What the transaction the relayer named for the earlier batch did.
        #[derive(Clone, Copy)]
        enum Named {
            /// No transaction was named.
            Unnamed,
            /// The hub relayed it with this status.
            Relayed(u8),
            /// The hub refused it.
            Refused,
        }
        let hash = B256::repeat_byte(0xcd);
        let unproven = (BatchState::Unknown, Some(PROXY_UNPROVEN_TEXT.to_owned()));
        let calls_failed = (BatchState::Failed, Some(RedeemError::ProxyCallsFailed { tx: hash }.to_string()));
        let cases = [
            ("no hash", Named::Unnamed, unproven.clone(), JobStatus::Unknown),
            ("proven", Named::Relayed(0), (BatchState::Confirmed, None), JobStatus::Done),
            ("calls failed", Named::Relayed(1), calls_failed, JobStatus::Failed),
            ("refused", Named::Refused, unproven, JobStatus::Unknown),
        ];
        for (what, mined, settled, status) in cases {
            let tx_hash = (!matches!(mined, Named::Unnamed)).then_some(hash);
            let dir = TempDir::new();
            let world = Arc::new(fake_proxy(6, &dir));
            let error = Some(PROXY_UNSETTLED_TEXT.to_owned());
            let job = earlier_safe_job(&world, false, BatchState::Unknown, tx_hash, error);
            write_job(&dir.0, &job, None).await.unwrap();
            world.with(|s| {
                // Something used the held nonce; the earlier batch's positions read 0.
                s.chain.nonce = U256::from(START_NONCE + 1);
                for k in 0..3 {
                    s.chain.balances.insert(elon(k), U256::ZERO);
                }
                let logs = match mined {
                    Named::Unnamed => return,
                    Named::Relayed(status) => stored_proxy_run(&job, 0, status),
                    Named::Refused => vec![proxy::relay_refused_log(job.signer)],
                };
                s.chain.receipts.insert(hash, ReceiptStatus { success: true, block: 1 });
                s.chain.receipt_logs.insert(hash, logs);
                s.chain.sent.insert(hash, stored_proxy_sent(&job, 0));
            });
            let selection = select(&[elon(3), elon(4), elon(5)]);
            let dry = dry_run_in(&*world, &selection).await.unwrap();
            assert!(dry.blocking.is_none(), "{what}: {:?}", dry.blocking);
            assert!(dry.checks.iter().all(|c| c.name != HELD_ROW), "{what}");

            // A start that stops at its own dry run still leaves the earlier batch settled.
            let changed = start_in(Arc::clone(&world), selection.clone(), B256::ZERO).await.map(|_| ()).unwrap_err();
            assert!(matches!(changed, RedeemError::PlanChanged), "{what}: {changed:?}");
            let earlier = job_on_disk(&dir).await;
            assert_eq!(earlier.job_id, job.job_id, "{what}");
            assert_eq!((earlier.batches[0].state, earlier.batches[0].error.clone()), settled, "{what}");
            assert_eq!(earlier.status, status, "{what}");

            let (started, run) = start_in(Arc::clone(&world), selection, dry.digest).await.unwrap();
            run.await.unwrap();
            let next = job_on_disk(&dir).await;
            assert_ne!(next.job_id, job.job_id, "{what}");
            assert_eq!((started.calls, next.status), (3, JobStatus::Done), "{what}");
            assert_eq!(world.submits(), [(U256::from(START_NONCE + 1), 3)], "{what}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn an_earlier_proxy_batch_the_hub_passed_is_settled_within_the_start_s_limit_even_unproven() {
        let hash = B256::repeat_byte(0xcd);
        for answer in [SentAnswer::Hang, SentAnswer::Unreadable] {
            let dir = TempDir::new();
            let world = Arc::new(fake_proxy(6, &dir));
            let error = Some(PROXY_UNSETTLED_TEXT.to_owned());
            let mut job = earlier_safe_job(&world, false, BatchState::Unknown, Some(hash), error);
            job.batches[0].calls.iter_mut().for_each(|call| call.payout = U256::from(TEN));
            write_job(&dir.0, &job, None).await.unwrap();
            world.with(|s| {
                // The hub used the held nonce, in a run of the batch the bot can't read the transaction of.
                s.chain.nonce = U256::from(START_NONCE + 1);
                for k in 0..3 {
                    s.chain.balances.insert(elon(k), U256::ZERO);
                }
                s.chain.receipts.insert(hash, ReceiptStatus { success: true, block: 1 });
                s.chain.receipt_logs.insert(hash, stored_proxy_run(&job, 0, 0));
                s.chain.sent.insert(hash, stored_proxy_sent(&job, 0));
                s.sent_answer = answer;
            });
            let selection = select(&[elon(3), elon(4), elon(5)]);
            let dry = dry_run_in(&*world, &selection).await.unwrap();
            assert!(dry.blocking.is_none(), "{answer:?}: {:?}", dry.blocking);

            // A start that stops at its own dry run still leaves the earlier batch settled, within the limit.
            let began = tokio::time::Instant::now();
            let changed = start_in(Arc::clone(&world), selection.clone(), B256::ZERO).await.map(|_| ()).unwrap_err();
            assert!(matches!(changed, RedeemError::PlanChanged), "{answer:?}: {changed:?}");
            assert!(began.elapsed() < DRY_RUN_LIMIT, "{answer:?}: {:?}", began.elapsed());
            let earlier = job_on_disk(&dir).await;
            assert_eq!(earlier.job_id, job.job_id, "{answer:?}");
            let batch = &earlier.batches[0];
            assert_eq!((batch.state, batch.error.as_deref()), (BatchState::Unknown, Some(PROXY_UNPROVEN_TEXT)));
            assert_eq!((earlier.status, summary(&earlier).received), (JobStatus::Unknown, U256::ZERO), "{answer:?}");

            // The hub has passed its nonce, so it holds nothing: the new close-out runs.
            let began = tokio::time::Instant::now();
            let (started, run) = start_in(Arc::clone(&world), selection, dry.digest).await.unwrap();
            assert!(began.elapsed() < DRY_RUN_LIMIT, "{answer:?}: {:?}", began.elapsed());
            world.with(|s| s.sent_answer = SentAnswer::Stored);
            run.await.unwrap();
            let next = job_on_disk(&dir).await;
            assert_ne!(next.job_id, job.job_id, "{answer:?}");
            assert_eq!((started.calls, next.status), (3, JobStatus::Done), "{answer:?}");
            assert_eq!(world.submits(), [(U256::from(START_NONCE + 1), 3)], "{answer:?}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn another_wallet_s_unsettled_proxy_batch_holds_nothing_here_and_is_named_in_the_log() {
        let logs = crate::engine::test_support::Captured::default();
        let _guard = logs.install();
        let dir = TempDir::new();
        // The same signer's Proxy wallet left a signed request; the bot now signs for its Deposit Wallet.
        let world = Arc::new(fake(6, &dir));
        let proxy_wallet =
            polymarket_client_sdk_v2::derive_proxy_wallet(test_signer().address(), polymarket_client_sdk_v2::POLYGON)
                .unwrap();
        let mut earlier = stored_job(&[(3, BatchState::Unknown, 0)], JobStatus::Unknown);
        earlier.wallet = proxy_wallet;
        earlier.batches[0].error = Some(PROXY_UNSETTLED_TEXT.to_owned());
        write_job(&dir.0, &earlier, None).await.unwrap();
        let selection = select(&[elon(3), elon(4), elon(5)]);
        let dry = dry_run_in(&*world, &selection).await.unwrap();
        assert!(dry.blocking.is_none() && dry.checks.iter().all(|c| c.name != HELD_ROW));
        let (_, run) = start_in(Arc::clone(&world), selection, dry.digest).await.unwrap();
        run.await.unwrap();

        assert_eq!(world.submits(), [(U256::from(START_NONCE), 3)]);
        let named = format!(
            "Proxy wallet {proxy_wallet}'s earlier close-out: a signed relayed transaction at relay hub nonce \
             {START_NONCE} may still run"
        );
        assert!(logs.text().contains(&named), "{}", logs.text());
    }

    #[tokio::test(start_paused = true)]
    async fn restart_a_submitted_proxy_batch_polls_the_status_endpoint_and_proves_it_from_the_receipt() {
        let dir = TempDir::new();
        let world = Arc::new(fake_proxy(3, &dir));
        let mut job = stored_job(&[(3, BatchState::Submitted, 0)], JobStatus::Running);
        job.wallet = world.wallet();
        write_job(&dir.0, &job, None).await.unwrap();
        let hash = B256::repeat_byte(0xcd);
        world.with(|s| {
            s.key_stored = true;
            s.chain.nonce = U256::from(START_NONCE + 1);
            for k in 0..3 {
                s.chain.balances.insert(elon(k), U256::ZERO);
            }
            s.chain.receipts.insert(hash, ReceiptStatus { success: true, block: 1 });
            s.chain.receipt_logs.insert(hash, stored_proxy_run(&job, 0, 0));
            s.chain.sent.insert(hash, stored_proxy_sent(&job, 0));
            let tx = RelayerTx {
                transaction_id: "tx-1".to_owned(),
                state: RelayerState::Confirmed,
                tx_hash: Some(hash),
                error: None,
            };
            s.txs.insert("tx-1".to_owned(), tx);
        });
        resume_in(Arc::clone(&world)).await.unwrap().unwrap().await.unwrap();

        assert_eq!(world.with(|s| s.relayer_reads.clone()), ["safe_transaction"]);
        let job = job_on_disk(&dir).await;
        assert_eq!(job.batches[0].state, BatchState::Confirmed);
        assert_eq!(job.status, JobStatus::Done);
        assert_eq!(world.with(|s| s.relay_checks), 0, "a restarted job signs nothing");
    }

    #[tokio::test(start_paused = true)]
    async fn the_proxy_signature_never_reaches_the_job_file() {
        let dir = TempDir::new();
        let world = Arc::new(fake_proxy(3, &dir));
        world.script(&[Submit::FailEchoingSignature]);
        let (_, run) = confirm(&world, select(&ids(3))).await;
        run.await.unwrap();
        let signature = world.with(|s| s.last_signature.clone()).unwrap();
        let file = std::fs::read_to_string(dir.0.join(JOB_FILE)).unwrap();
        let digits = signature.trim_start_matches("0x");
        assert!(!file.contains(digits) && !file.contains(&digits[..64]) && !file.contains(&digits[64..128]), "{file}");
        let job = job_on_disk(&dir).await;
        assert_eq!(job.batches[0].state, BatchState::Failed);
        assert!(job.batches[0].error.as_deref().unwrap().contains("[redacted]"), "{:?}", job.batches[0].error);
    }

    // ── Restart ────────────────────────────────────────────────────────────────

    /// A job of `batches` (calls, state, payout per call) of Elon rows, in order, for the fake's wallet.
    fn stored_job(batches: &[(u64, BatchState, u64)], status: JobStatus) -> JobRecord {
        let mut next = 0;
        let base: DateTime<Utc> = BASE.parse().unwrap();
        let batches = batches
            .iter()
            .enumerate()
            .map(|(index, &(calls, state, payout))| {
                let calls = (next..next + calls)
                    .map(|k| {
                        let id = elon(k);
                        CallRecord {
                            position_id: id,
                            condition_id: B256::right_padding_from(id.condition().as_slice()),
                            outcome_index: id.outcome_index(),
                            amount: U256::from(TEN),
                            payout: U256::from(payout),
                            target: ROUTER,
                            data: plan::redeem_calldata(id.condition(), id.outcome_index(), U256::from(TEN)),
                            label: format!("b{k:02} · Yes"),
                        }
                    })
                    .collect::<Vec<_>>();
                next += u64::try_from(calls.len()).unwrap();
                let sent = state != BatchState::Planned;
                BatchRecord {
                    index,
                    nonce: sent.then(|| U256::from(START_NONCE + u64::try_from(index).unwrap())),
                    deadline: sent.then(|| u64::try_from(base.timestamp()).unwrap() + BATCH_LIFETIME_SECS),
                    calls,
                    state,
                    relayer_transaction_id: matches!(
                        state,
                        BatchState::Submitted | BatchState::Confirmed | BatchState::Failed
                    )
                    .then(|| format!("tx-{}", index + 1)),
                    tx_hash: (state == BatchState::Confirmed).then(|| B256::repeat_byte(0xab)),
                    error: (state == BatchState::Failed).then(|| RELAYER_FAILURE.to_owned()),
                    submitted_at: sent.then_some(base),
                    finished_at: None,
                }
            })
            .collect();
        JobRecord {
            version: 1,
            job_id: Uuid::nil(),
            wallet: WALLET,
            signer: test_signer().address(),
            plan_digest: B256::repeat_byte(0x5e),
            created_at: base,
            status,
            batches,
        }
    }

    #[tokio::test(start_paused = true)]
    async fn restart_a_signing_batch_whose_nonce_was_used_is_confirmed() {
        let dir = TempDir::new();
        let world = Arc::new(fake(3, &dir));
        write_job(&dir.0, &stored_job(&[(3, BatchState::Signing, 0)], JobStatus::Running), None).await.unwrap();
        world.with(|s| {
            s.chain.nonce = U256::from(START_NONCE + 1);
            for k in 0..3 {
                s.chain.balances.insert(elon(k), U256::ZERO);
            }
        });
        resume_in(Arc::clone(&world)).await.unwrap().unwrap().await.unwrap();

        let job = job_on_disk(&dir).await;
        assert_eq!(job.batches[0].state, BatchState::Confirmed);
        assert_eq!(job.status, JobStatus::Done);
        assert!(world.submits().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn restart_a_used_nonce_with_balances_left_is_unknown() {
        let dir = TempDir::new();
        let world = Arc::new(fake(3, &dir));
        write_job(&dir.0, &stored_job(&[(3, BatchState::Signing, 0)], JobStatus::Running), None).await.unwrap();
        world.with(|s| s.chain.nonce = U256::from(START_NONCE + 1));
        resume_in(Arc::clone(&world)).await.unwrap().unwrap().await.unwrap();

        let job = job_on_disk(&dir).await;
        assert_eq!(job.batches[0].state, BatchState::Unknown);
        assert_eq!(job.status, JobStatus::Unknown);
    }

    #[tokio::test(start_paused = true)]
    async fn restart_a_signing_batch_with_an_unused_nonce_waits_for_its_deadline_then_expires() {
        let dir = TempDir::new();
        let world = Arc::new(fake(20, &dir));
        let job = stored_job(&[(15, BatchState::Signing, 0), (5, BatchState::Planned, 0)], JobStatus::Running);
        write_job(&dir.0, &job, None).await.unwrap();
        let began = tokio::time::Instant::now();
        let resumed = resume_in(Arc::clone(&world)).await.unwrap().unwrap();

        // While it waits, nothing new may start.
        let selection = select(&ids(20));
        let err = start_in(Arc::clone(&world), selection, B256::ZERO).await.unwrap_err();
        assert!(matches!(err, RedeemError::JobInProgress { other_wallet: None }), "{err:?}");
        resumed.await.unwrap();

        let waited = began.elapsed().as_secs();
        assert!(waited >= BATCH_LIFETIME_SECS + DEADLINE_GRACE_SECS, "{waited}");
        let job = job_on_disk(&dir).await;
        assert_eq!(job.batches[0].state, BatchState::Expired);
        assert_eq!(job.batches[1].state, BatchState::Planned, "a restarted job never signs again");
        assert_eq!(job.status, JobStatus::Unknown);
        assert!(world.submits().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn restart_a_submitted_batch_resumes_polling_its_id() {
        let dir = TempDir::new();
        let world = Arc::new(fake(3, &dir));
        write_job(&dir.0, &stored_job(&[(3, BatchState::Submitted, 0)], JobStatus::Running), None).await.unwrap();
        let hash = B256::repeat_byte(0xcd);
        world.with(|s| {
            s.key_stored = true;
            s.chain.nonce = U256::from(START_NONCE + 1);
            for k in 0..3 {
                s.chain.balances.insert(elon(k), U256::ZERO);
            }
            s.chain.receipts.insert(hash, ReceiptStatus { success: true, block: 1 });
            s.txs.insert(
                "tx-1".to_owned(),
                RelayerTx {
                    transaction_id: "tx-1".to_owned(),
                    state: RelayerState::Confirmed,
                    tx_hash: Some(hash),
                    error: None,
                },
            );
        });
        resume_in(Arc::clone(&world)).await.unwrap().unwrap().await.unwrap();

        assert_eq!(world.with(|s| s.file_seen.clone()), ["poll:0=Submitted"]);
        let job = job_on_disk(&dir).await;
        assert_eq!(job.batches[0].state, BatchState::Confirmed);
        assert_eq!(job.batches[0].tx_hash, Some(hash));
        assert_eq!(job.status, JobStatus::Done);
        assert_eq!(world.with(|s| s.keys_created), 0, "resuming never creates a key");
    }

    #[tokio::test(start_paused = true)]
    async fn a_job_of_another_wallet_is_left_alone_and_blocks_a_start() {
        for (other_wallet, other_signer) in [(true, false), (false, true)] {
            let dir = TempDir::new();
            let world = Arc::new(fake(3, &dir));
            let selection = select(&ids(3));
            let shown = dry_run_in(&*world, &selection).await.unwrap();
            let mut job = stored_job(&[(3, BatchState::Signing, 0)], JobStatus::Running);
            if other_wallet {
                job.wallet = Address::repeat_byte(7);
            }
            if other_signer {
                job.signer = Address::repeat_byte(8);
            }
            write_job(&dir.0, &job, None).await.unwrap();
            let before = std::fs::read(dir.0.join(JOB_FILE)).unwrap();

            assert!(resume_in(Arc::clone(&world)).await.unwrap().is_none());
            assert_eq!(std::fs::read(dir.0.join(JOB_FILE)).unwrap(), before, "left untouched");
            assert!(!dir.0.join(LOCK_FILE).exists(), "never claimed");

            let err = start_in(Arc::clone(&world), selection, shown.digest).await.unwrap_err();
            assert!(matches!(err, RedeemError::JobInProgress { other_wallet: Some(w) } if w == job.wallet), "{err:?}");
            assert!(err.to_string().contains("another wallet"), "{err}");
            assert!(world.submits().is_empty());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn resume_leaves_finished_jobs_and_this_process_s_own_job_alone() {
        let dir = TempDir::new();
        let world = Arc::new(fake(3, &dir));
        assert!(resume_in(Arc::clone(&world)).await.unwrap().is_none(), "no file");

        let done = stored_job(&[(3, BatchState::Confirmed, 0)], JobStatus::Done);
        write_job(&dir.0, &done, None).await.unwrap();
        assert!(resume_in(Arc::clone(&world)).await.unwrap().is_none());
        assert_eq!(job_on_disk(&dir).await, done);

        let (_, run) = confirm(&Arc::new(fake(3, &dir)), select(&ids(3))).await;
        assert!(resume_in(Arc::clone(&world)).await.unwrap().is_none(), "the running task owns it");
        run.await.unwrap();
    }

    // ── Derived results ────────────────────────────────────────────────────────

    #[test]
    fn a_confirmed_batch_and_a_failed_one_close_15_of_20() {
        let job = stored_job(&[(15, BatchState::Confirmed, 2_000_000), (5, BatchState::Failed, 0)], JobStatus::Failed);
        let rows = row_outcomes(&job);
        assert_eq!(rows.len(), 20);
        for k in 0..15 {
            assert_eq!(rows[&elon(k)], RowOutcome::Closed { payout: U256::from(2_000_000) });
        }
        for k in 15..20 {
            assert_eq!(rows[&elon(k)], RowOutcome::Failed { reason: RELAYER_FAILURE.to_owned() });
        }
        assert_eq!(
            summary(&job),
            JobSummary {
                closed: 15,
                total: 20,
                received: U256::from(30_000_000),
                first_failure: Some(RELAYER_FAILURE.to_owned()),
            }
        );
    }

    #[test]
    fn batches_after_a_failed_one_are_not_sent() {
        let job = stored_job(
            &[(15, BatchState::Confirmed, 0), (15, BatchState::Failed, 0), (3, BatchState::Planned, 0)],
            JobStatus::Failed,
        );
        let rows = row_outcomes(&job);
        for k in 30..33 {
            assert_eq!(rows[&elon(k)], RowOutcome::NotSent);
        }
        assert_eq!(summary(&job).closed, 15);
    }

    #[test]
    fn a_running_job_shows_closing_for_unconfirmed_batches() {
        let job = stored_job(
            &[(15, BatchState::Confirmed, 0), (15, BatchState::Submitted, 0), (3, BatchState::Planned, 0)],
            JobStatus::Running,
        );
        let rows = row_outcomes(&job);
        assert_eq!(rows[&elon(0)], RowOutcome::Closed { payout: U256::ZERO });
        for k in 15..33 {
            assert_eq!(rows[&elon(k)], RowOutcome::Closing);
        }
        let signing = stored_job(&[(2, BatchState::Signing, 0)], JobStatus::Running);
        assert_eq!(row_outcomes(&signing)[&elon(1)], RowOutcome::Closing);
    }

    #[test]
    fn expired_and_unknown_batches_are_unknown() {
        let job = stored_job(&[(2, BatchState::Expired, 0), (2, BatchState::Unknown, 0)], JobStatus::Unknown);
        let rows = row_outcomes(&job);
        assert!(rows.values().all(|r| *r == RowOutcome::Unknown));
        let s = summary(&job);
        assert_eq!((s.closed, s.total), (0, 4));
        assert_eq!(s.first_failure.as_deref(), Some(UNKNOWN_TEXT));
    }

    #[test]
    fn a_done_job_with_one_winner_and_ten_losers_received_500() {
        let mut job = stored_job(&[(11, BatchState::Confirmed, 0)], JobStatus::Done);
        job.batches[0].calls[0].payout = U256::from(500_000_000u64);
        assert_eq!(
            summary(&job),
            JobSummary { closed: 11, total: 11, received: U256::from(500_000_000u64), first_failure: None }
        );
        assert_eq!(row_outcomes(&job)[&elon(0)], RowOutcome::Closed { payout: U256::from(500_000_000u64) });
    }

    #[test]
    fn a_job_stopped_with_batches_unsent_says_why() {
        let job = stored_job(&[(15, BatchState::Confirmed, 0), (3, BatchState::Planned, 0)], JobStatus::Failed);
        assert_eq!(row_outcomes(&job)[&elon(16)], RowOutcome::NotSent);
        assert_eq!(summary(&job).first_failure.as_deref(), Some(NOT_SENT_TEXT));
    }

    // ── Job file ───────────────────────────────────────────────────────────────

    #[test]
    fn the_job_file_matches_the_approved_format() {
        let base: DateTime<Utc> = "2026-12-16T10:00:00Z".parse().unwrap();
        let id = PositionId::parse(ELON_YES).unwrap();
        let job = JobRecord {
            version: 1,
            job_id: "8c0d3c9e-1d2b-4b6f-9f0a-3e2d1c0b9a87".parse().unwrap(),
            wallet: WALLET,
            signer: address!("0x00000000000000000000000000000000000000aa"),
            plan_digest: B256::repeat_byte(0x5e),
            created_at: base,
            status: JobStatus::Running,
            batches: vec![
                BatchRecord {
                    index: 0,
                    nonce: Some(U256::from(12)),
                    deadline: Some(1_797_400_000),
                    calls: vec![CallRecord {
                        position_id: id,
                        condition_id: B256::right_padding_from(id.condition().as_slice()),
                        outcome_index: 0,
                        amount: U256::from(TEN),
                        payout: U256::ZERO,
                        target: ROUTER,
                        data: Bytes::from(vec![0xd2, 0x17]),
                        label: "<20 · Yes".to_owned(),
                    }],
                    state: BatchState::Submitted,
                    relayer_transaction_id: Some("019b0000-aaaa".to_owned()),
                    tx_hash: None,
                    error: None,
                    submitted_at: Some("2026-12-16T10:00:03Z".parse().unwrap()),
                    finished_at: None,
                },
                BatchRecord {
                    index: 1,
                    nonce: None,
                    deadline: None,
                    calls: Vec::new(),
                    state: BatchState::Planned,
                    relayer_transaction_id: None,
                    tx_hash: None,
                    error: None,
                    submitted_at: None,
                    finished_at: None,
                },
            ],
        };
        let golden = r#"{
  "version": 1,
  "job_id": "8c0d3c9e-1d2b-4b6f-9f0a-3e2d1c0b9a87",
  "wallet": "0x3393B07edC7Ba5180Db56eb0c64F8eB3ED018537",
  "signer": "0x00000000000000000000000000000000000000AA",
  "plan_digest": "0x5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e",
  "created_at": "2026-12-16T10:00:00Z",
  "status": "running",
  "batches": [
    {
      "index": 0,
      "nonce": "12",
      "deadline": 1797400000,
      "calls": [
        {
          "position_id": "1354238843633885667946301270183060488702138738987191808289943543684087676928",
          "condition_id": "0x02fe78d67baa3ba0288f333ab8e0efaba6001e00000000000000000000000000",
          "outcome_index": 0,
          "amount": "10000000",
          "payout": "0",
          "target": "0x12121212006e4CD160D18e3f00711DA5c3372600",
          "data": "0xd217",
          "label": "<20 · Yes"
        }
      ],
      "state": "submitted",
      "relayer_transaction_id": "019b0000-aaaa",
      "tx_hash": null,
      "error": null,
      "submitted_at": "2026-12-16T10:00:03Z",
      "finished_at": null
    },
    {
      "index": 1,
      "nonce": null,
      "deadline": null,
      "calls": [],
      "state": "planned",
      "relayer_transaction_id": null,
      "tx_hash": null,
      "error": null,
      "submitted_at": null,
      "finished_at": null
    }
  ]
}"#;
        assert_eq!(serde_json::to_string_pretty(&job).unwrap(), golden);
        assert_eq!(serde_json::from_str::<JobRecord>(golden).unwrap(), job);
    }

    #[tokio::test]
    async fn the_job_file_round_trips_and_refuses_what_it_does_not_know() {
        let dir = TempDir::new();
        assert!(status(&dir.0).await.unwrap().is_none());
        let job = stored_job(&[(2, BatchState::Submitted, 0), (1, BatchState::Planned, 0)], JobStatus::Running);
        write_job(&dir.0, &job, None).await.unwrap();
        assert_eq!(status(&dir.0).await.unwrap(), Some(job.clone()));

        let path = dir.0.join(JOB_FILE);
        let text = serde_json::to_string(&job).unwrap();
        for bad in [
            text.replace("\"version\":1", "\"version\":2"),
            text.replace("\"status\":\"running\"", "\"status\":\"paused\""),
            text.replace("\"index\":0", "\"index\":0,\"extra\":1"),
            text.replace("\"amount\":\"10000000\"", "\"amount\":\"-1\""),
            "{".to_owned(),
        ] {
            std::fs::write(&path, &bad).unwrap();
            let err = status(&dir.0).await.unwrap_err();
            assert!(matches!(err, RedeemError::JobFile(_)), "{err:?}");
        }
    }

    #[tokio::test]
    async fn impossible_job_files_are_refused() {
        let dir = TempDir::new();
        let running = |batches: &[(u64, BatchState, u64)]| stored_job(batches, JobStatus::Running);
        let mut cases: Vec<(&str, JobRecord)> = vec![
            ("two open batches", running(&[(2, BatchState::Signing, 0), (2, BatchState::Submitted, 0)])),
            ("no calls", running(&[(0, BatchState::Planned, 0)])),
            ("16 calls", running(&[(16, BatchState::Planned, 0)])),
            ("open batch in a done job", stored_job(&[(2, BatchState::Submitted, 0)], JobStatus::Done)),
        ];
        let mut no_nonce = running(&[(2, BatchState::Signing, 0)]);
        no_nonce.batches[0].nonce = None;
        cases.push(("signing without a nonce", no_nonce));
        let mut no_deadline = running(&[(2, BatchState::Submitted, 0)]);
        no_deadline.batches[0].deadline = None;
        cases.push(("submitted without a deadline", no_deadline));
        let mut far = running(&[(2, BatchState::Signing, 0)]);
        far.batches[0].deadline = Some(u64::try_from(far.created_at.timestamp()).unwrap() + 3601);
        cases.push(("deadline over an hour after the job began", far));
        let mut renumbered = running(&[(2, BatchState::Confirmed, 0), (2, BatchState::Planned, 0)]);
        renumbered.batches[1].index = 0;
        cases.push(("batch index out of order", renumbered));

        for (what, job) in cases {
            write_job(&dir.0, &job, None).await.unwrap();
            let err = status(&dir.0).await.unwrap_err();
            assert!(matches!(err, RedeemError::JobFile(_)), "{what}: {err:?}");
        }
        // A later batch may carry a deadline past the first hour: each batch gets its own hour.
        let mut later = running(&[(15, BatchState::Confirmed, 0), (2, BatchState::Signing, 0)]);
        later.batches[1].deadline = Some(u64::try_from(later.created_at.timestamp()).unwrap() + 7000);
        write_job(&dir.0, &later, None).await.unwrap();
        assert_eq!(status(&dir.0).await.unwrap(), Some(later));
    }

    #[tokio::test]
    async fn job_files_with_too_many_or_no_batches_or_a_future_start_are_refused() {
        let dir = TempDir::new();
        let running = |batches: &[(u64, BatchState, u64)]| stored_job(batches, JobStatus::Running);
        let mut future = running(&[(2, BatchState::Planned, 0)]);
        future.created_at = Utc::now() + chrono::Duration::minutes(6);
        let eleven = running(&[(1, BatchState::Planned, 0); 11]);
        let none = running(&[]);
        for (what, job) in [("no batches", none), ("11 batches", eleven), ("begun in the future", future)] {
            write_job(&dir.0, &job, None).await.unwrap();
            let err = status(&dir.0).await.unwrap_err();
            assert!(matches!(err, RedeemError::JobFile(_)), "{what}: {err:?}");
        }
        let ten = running(&[(1, BatchState::Planned, 0); 10]);
        write_job(&dir.0, &ten, None).await.unwrap();
        assert_eq!(status(&dir.0).await.unwrap(), Some(ten));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_dangling_job_file_link_is_an_error_not_no_job() {
        let dir = TempDir::new();
        std::os::unix::fs::symlink(dir.0.join("gone.json"), dir.0.join(JOB_FILE)).unwrap();
        let err = status(&dir.0).await.unwrap_err();
        assert!(matches!(err, RedeemError::JobFile(_)), "{err:?}");
    }

    #[test]
    fn job_file_errors_say_which_file() {
        assert_eq!(
            RedeemError::JobFile("bad version".into()).to_string(),
            "The close-out record (data/closeout.json) can't be used: bad version"
        );
    }

    #[tokio::test]
    async fn the_job_file_is_owner_only() {
        let dir = TempDir::new();
        write_job(&dir.0, &stored_job(&[(1, BatchState::Planned, 0)], JobStatus::Running), None).await.unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(dir.0.join(JOB_FILE)).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }
}

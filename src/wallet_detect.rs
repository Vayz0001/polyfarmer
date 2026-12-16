//! On-chain detection of a user's real Polymarket wallet address from their EOA.
//!
//! Polymarket wallets come in (at least) three independent flavors, each from
//! a different factory contract: classic Gnosis Safe and classic EIP-1167
//! Proxy (pre June 2026), and the newer "Deposit Wallet" (rolled out June 8
//! 2026 — `https://docs.polymarket.com/trading/deposit-wallets`), which itself
//! has two clone shapes (legacy UUPS / current BeaconProxy).
//!
//! Rather than reimplement Polymarket's CREATE2/Solady bytecode-hash math
//! (verified unreliable — see [`crate::creds`] module docs / memory notes:
//! our SDK's hardcoded constants did not match a real on-chain wallet), we
//! ask the chain directly:
//!   - Deposit Wallet candidates: call the factory's own
//!     `predictWalletAddress(address,bytes32)` view function — ground truth,
//!     no bytecode hashing needed on our end.
//!   - Classic Safe/Proxy candidates: still computed locally via the SDK's
//!     `derive_safe_wallet`/`derive_proxy_wallet` (the *formula* is confirmed
//!     correct against Polymarket's own example repos; only some constants
//!     drift over time).
//!
//! Every candidate is then checked with `eth_getCode` — only addresses with
//! real deployed bytecode are reported. This makes the result self-correcting
//! even if our local derivation constants go stale again: we only ever
//! surface candidates that actually exist on-chain.

use alloy::primitives::{address, keccak256, Address, Bytes, B256};
use eyre::{eyre, Result};
use polymarket_client_sdk_v2::{derive_proxy_wallet, derive_safe_wallet, POLYGON};
use serde_json::{json, Value};
use std::time::Duration;

use crate::redeem::DEPOSIT_WALLET_FACTORY;

/// Default public Polygon RPC endpoints, tried in order until one responds.
/// Overridable/extendable via `POLYGON_RPC_URL` (tried first if set).
pub const DEFAULT_RPC_URLS: &[&str] =
    &["https://polygon-bor-rpc.publicnode.com", "https://polygon.drpc.org", "https://polygon.meowrpc.com"];

const DEPOSIT_WALLET_BEACON: Address = address!("0x7A18EDfe055488A3128f01F563e5B479D92ffc3a");
const DEPOSIT_WALLET_LEGACY_IMPL: Address = address!("0x58ca52ebe0dadfdf531cde7062e76746de4db1eb");

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WalletKind {
    DepositWallet,
    GnosisSafe,
    ProxyWallet,
}

impl WalletKind {
    pub fn label(&self) -> &'static str {
        match self {
            WalletKind::DepositWallet => "Deposit Wallet",
            WalletKind::GnosisSafe => "Gnosis Safe (browser wallet)",
            WalletKind::ProxyWallet => "Proxy wallet (email/Magic)",
        }
    }
}

#[derive(Debug, Clone)]
pub struct WalletCandidate {
    pub address: Address,
    pub kind: WalletKind,
}

/// `bytes32(owner)` — the address left-padded to 32 bytes, exactly as
/// Solidity's `abi.encode` represents an `address` parameter.
fn left_pad_32(addr: Address) -> [u8; 32] {
    let mut out = [0u8; 32];
    out[12..].copy_from_slice(addr.as_slice());
    out
}

/// 4-byte selector for `predictWalletAddress(address,bytes32)`.
fn predict_wallet_address_selector() -> [u8; 4] {
    let hash = keccak256(b"predictWalletAddress(address,bytes32)");
    let mut sel = [0u8; 4];
    sel.copy_from_slice(&hash[..4]);
    sel
}

fn predict_wallet_calldata(implementation: Address, wallet_id: [u8; 32]) -> Vec<u8> {
    let mut data = Vec::with_capacity(4 + 32 + 32);
    data.extend_from_slice(&predict_wallet_address_selector());
    data.extend_from_slice(&left_pad_32(implementation));
    data.extend_from_slice(&wallet_id);
    data
}

/// Decode a 32-byte ABI-encoded `address` return value (last 20 bytes).
fn decode_address_result(hex_result: &str) -> Result<Address> {
    let bytes =
        hex::decode(hex_result.trim_start_matches("0x")).map_err(|e| eyre!("bad hex in eth_call result: {e}"))?;
    if bytes.len() < 20 {
        return Err(eyre!("eth_call result too short for an address"));
    }
    Ok(Address::from_slice(&bytes[bytes.len() - 20..]))
}

/// Per-request HTTP timeout. Kept short so an unreachable/slow RPC fails fast
/// rather than leaving the UI hanging.
const PER_REQUEST_TIMEOUT: Duration = Duration::from_secs(4);
/// Hard ceiling on the whole detection pass (connect + all calls), regardless
/// of how many candidates or retries are involved — guarantees the caller
/// gets an answer (success or "couldn't check") in bounded time, including
/// when the user has no internet connection at all.
const TOTAL_BUDGET: Duration = Duration::from_secs(9);

/// One shared client for every RPC call (clones are cheap handles to the same pool).
/// Holds the build error text instead of panicking; see [`rpc_http`].
static RPC_HTTP: std::sync::LazyLock<Result<reqwest::Client, String>> = std::sync::LazyLock::new(|| {
    reqwest::Client::builder().timeout(PER_REQUEST_TIMEOUT).build().map_err(|e| e.to_string())
});

fn rpc_http() -> Result<reqwest::Client> {
    RPC_HTTP.as_ref().cloned().map_err(|e| eyre!("HTTP client unavailable: {e}"))
}

/// The client of the strict reads ([`eth_call_any`], [`eth_get_transaction_receipt`]): same time limit, but it never
/// follows a redirect, so the answer comes from the RPC asked or not at all.
static STRICT_RPC_HTTP: std::sync::LazyLock<Result<reqwest::Client, String>> = std::sync::LazyLock::new(|| {
    reqwest::Client::builder()
        .timeout(PER_REQUEST_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| e.to_string())
});

fn strict_rpc_http() -> Result<reqwest::Client> {
    STRICT_RPC_HTTP.as_ref().cloned().map_err(|e| eyre!("HTTP client unavailable: {e}"))
}

// ── Minimal JSON-RPC client ───────────────────────────────────────────────────

struct Rpc {
    client: reqwest::Client,
    url: String,
}

impl Rpc {
    /// Probe every candidate URL (configured one plus the public fallback
    /// list) *concurrently* and use whichever answers `eth_chainId` with
    /// Polygon's chain id (137 / 0x89) first. Concurrent rather than
    /// sequential so a handful of dead/slow endpoints — or no network at
    /// all — resolve in one timeout window, not one-per-candidate.
    async fn connect(configured: Option<&str>) -> Result<Self> {
        let client = rpc_http()?;

        let mut urls: Vec<String> = Vec::new();
        if let Some(u) = configured {
            urls.push(u.to_string());
        }
        urls.extend(DEFAULT_RPC_URLS.iter().map(|s| s.to_string()));

        let mut probes: futures_util::stream::FuturesUnordered<_> = urls
            .into_iter()
            .map(|url| {
                let client = client.clone();
                async move {
                    let body = json!({"jsonrpc":"2.0","id":1,"method":"eth_chainId","params":[]});
                    let res = client.post(&url).json(&body).send().await.ok()?;
                    let v: Value = res.json().await.ok()?;
                    (v.get("result").and_then(|r| r.as_str()) == Some("0x89")).then_some(url)
                }
            })
            .collect();

        while let Some(result) = futures_util::StreamExt::next(&mut probes).await {
            if let Some(url) = result {
                return Ok(Self { client, url });
            }
        }
        Err(eyre!("no configured/public Polygon RPC responded — check your internet connection"))
    }

    /// The whole JSON-RPC reply, whatever it says.
    async fn request(&self, method: &str, params: Value) -> Result<Value> {
        let body = json!({"jsonrpc":"2.0","id":1,"method":method,"params":params});
        Ok(self.client.post(&self.url).json(&body).send().await?.json().await?)
    }

    /// The reply's `result`; its `error` is an error naming this RPC.
    fn result(&self, mut reply: Value) -> Result<Value> {
        if let Some(err) = reply.get("error") {
            return Err(eyre!("RPC error from {}: {}", self.url, err));
        }
        reply.get_mut("result").map(Value::take).ok_or_else(|| eyre!("RPC response missing result field"))
    }

    async fn call(&self, method: &str, params: Value) -> Result<String> {
        let result = self.result(self.request(method, params).await?)?;
        result.as_str().map(str::to_string).ok_or_else(|| eyre!("RPC response missing result field"))
    }

    async fn eth_call(&self, to: Address, data: &[u8]) -> Result<String> {
        self.call("eth_call", eth_call_params(None, to, data)).await
    }

    /// Like [`Rpc::request`], but a non-2xx status (a redirect included, with [`strict_rpc_http`]) is a server error,
    /// whatever its body says.
    async fn request_2xx(&self, method: &str, params: Value) -> Result<Value> {
        let body = json!({"jsonrpc":"2.0","id":1,"method":method,"params":params});
        let res = self.client.post(&self.url).json(&body).send().await?;
        let status = res.status();
        if !status.is_success() {
            return Err(eyre!("RPC {} answered HTTP {status}", self.url));
        }
        Ok(res.json().await?)
    }

    async fn eth_call_outcome(&self, from: Option<Address>, to: Address, data: &[u8]) -> Result<CallOutcome> {
        let reply = self.request_2xx("eth_call", eth_call_params(from, to, data)).await?;
        parse_call_reply(&reply).map_err(|e| eyre!("{e} (from {})", self.url))
    }

    async fn get_code(&self, addr: Address) -> Result<bool> {
        let code = self.call("eth_getCode", json!([addr.to_string(), "latest"])).await?;
        Ok(!code.trim_start_matches("0x").is_empty())
    }
}

/// ERC-20 `balanceOf(address)` selector.
const BALANCE_OF_SELECTOR: [u8; 4] = [0x70, 0xa0, 0x82, 0x31];

/// pUSD (Polymarket's collateral token) balance of `owner` — the Polymarket
/// wallet's real on-chain balance, in USD (6 decimals). Tries each RPC in turn
/// (a public endpoint can answer `eth_chainId` yet fail real calls), so one
/// flaky node doesn't blank the dashboard.
pub async fn pusd_balance(owner: Address, configured_rpc: Option<&str>) -> Result<rust_decimal::Decimal> {
    let token = polymarket_client_sdk_v2::contract_config(POLYGON, false)
        .ok_or_else(|| eyre!("no contract config for Polygon"))?
        .collateral;
    let mut data = Vec::with_capacity(36);
    data.extend_from_slice(&BALANCE_OF_SELECTOR);
    data.extend_from_slice(&left_pad_32(owner));

    let client = rpc_http()?;
    let urls = configured_rpc.into_iter().chain(DEFAULT_RPC_URLS.iter().copied());
    let mut last_err = eyre!("no RPC configured");
    for url in urls {
        let rpc = Rpc { client: client.clone(), url: url.to_string() };
        match rpc.eth_call(token, &data).await {
            Ok(hex) => match parse_token_amount(&hex, 6) {
                Ok(v) => return Ok(v),
                Err(e) => last_err = e,
            },
            Err(e) => last_err = e,
        }
    }
    Err(last_err)
}

/// Decode a 32-byte uint256 eth_call result into a decimal with `decimals`.
fn parse_token_amount(hex_result: &str, decimals: u32) -> Result<rust_decimal::Decimal> {
    let bytes = hex::decode(hex_result.trim_start_matches("0x")).map_err(|e| eyre!("bad hex: {e}"))?;
    if bytes.len() < 32 {
        return Err(eyre!("balanceOf result too short"));
    }
    // Balances fit comfortably in u128 (≈3.4e38 base units).
    let mut low = [0u8; 16];
    low.copy_from_slice(&bytes[16..32]);
    let raw = u128::from_be_bytes(low);
    if bytes[..16].iter().any(|b| *b != 0) {
        return Err(eyre!("balance out of range"));
    }
    let raw = i128::try_from(raw).map_err(|_| eyre!("balance out of range"))?;
    rust_decimal::Decimal::try_from_i128_with_scale(raw, decimals).map_err(|e| eyre!("balance: {e}"))
}

/// Detect which Polymarket wallet(s) actually exist on-chain for this EOA.
/// `configured_rpc` is tried first if set, then [`DEFAULT_RPC_URLS`]. Bounded
/// by [`TOTAL_BUDGET`] — always returns within that window, including when
/// there is no network connectivity at all.
pub async fn detect_wallets(eoa: Address, configured_rpc: Option<&str>) -> Result<Vec<WalletCandidate>> {
    match tokio::time::timeout(TOTAL_BUDGET, detect_wallets_inner(eoa, configured_rpc)).await {
        Ok(result) => result,
        Err(_) => Err(eyre!("timed out checking on-chain — network may be slow or unreachable")),
    }
}

/// Is `addr` a Polymarket **Deposit Wallet**? Reads its on-chain EIP-712
/// domain (`eip712Domain()`); a deposit wallet reports `name = "DepositWallet"`
/// and must be traded via the EIP-1271 (`Poly1271`) flow, not the classic
/// Gnosis-Safe/proxy signature.
///
/// `Ok` is a definite answer: a wallet without that function (Safe, proxy)
/// makes the call revert, which means "no"; a plain address answers "0x".
/// `Err` means no RPC could answer at all. Each RPC is tried in turn (the
/// configured one first): one can answer `eth_chainId` yet fail real calls.
/// The caller must not guess on `Err` — the wrong signature type gets every
/// order rejected for the whole session.
pub async fn deposit_wallet_check(addr: Address, configured_rpc: Option<&str>) -> Result<bool> {
    deposit_wallet_check_on(&rpc_urls(configured_rpc), addr).await
}

/// [`deposit_wallet_check`] over exactly `urls`, in order.
async fn deposit_wallet_check_on(urls: &[&str], addr: Address) -> Result<bool> {
    // selector for eip712Domain()  (ERC-5267)
    const EIP712_DOMAIN_SELECTOR: [u8; 4] = [0x84, 0xb0, 0x19, 0x6e];
    match eth_call_first(urls, None, addr, &EIP712_DOMAIN_SELECTOR).await? {
        CallOutcome::Returned(reply) => Ok(is_deposit_wallet_domain(&hex::encode(reply))),
        CallOutcome::Reverted(_) => Ok(false),
    }
}

/// The ABI-encoded `eip712Domain()` reply names "DepositWallet" (searched as
/// hex, avoiding a full tuple decode).
fn is_deposit_wallet_domain(hex_result: &str) -> bool {
    const DEPOSIT_WALLET_HEX: &str = "4465706f73697457616c6c6574";
    hex_result.to_lowercase().contains(DEPOSIT_WALLET_HEX)
}

/// The node ran the call and it reverted (the contract has no such function):
/// a definite answer, unlike a network or server error.
fn is_revert(e: &impl std::fmt::Display) -> bool {
    e.to_string().to_ascii_lowercase().contains("revert")
}

/// A JSON-RPC error object that reports a revert: code 3, or a `message` that says so ([`is_revert`]). Never its
/// keys or its `data`: a rate limit carrying `{"reverted": false}` is not a revert.
fn is_revert_error(error: &Value) -> bool {
    error.get("code").and_then(Value::as_i64) == Some(3)
        || error.get("message").and_then(Value::as_str).is_some_and(|message| is_revert(&message))
}

// ── Reads shared with the close-out (`crate::redeem::chain`) ──────────────────

/// What a node said to one `eth_call`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CallOutcome {
    /// The call ran: its ABI-encoded return data.
    Returned(Vec<u8>),
    /// The call reverted, a definite answer: the node's message, then the revert data when it sent any.
    Reverted(String),
}

/// A mined transaction, from `eth_getTransactionReceipt`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReceiptStatus {
    /// `status` 1; 0 means it reverted.
    pub success: bool,
    pub block: u64,
}

/// One log of a mined transaction: the contract that emitted it, its topics and its data.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReceiptLog {
    pub address: Address,
    pub topics: Vec<B256>,
    pub data: Bytes,
}

/// A mined transaction with its logs, from `eth_getTransactionReceipt`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Receipt {
    pub status: ReceiptStatus,
    pub logs: Vec<ReceiptLog>,
}

/// A sent transaction, from `eth_getTransactionByHash`: who sent it, to what, and its input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SentTx {
    pub from: Address,
    /// `None` for a contract creation.
    pub to: Option<Address>,
    pub input: Bytes,
}

/// `eth_call` of `data` on `to` (from `from` when given) against `configured_rpc`, then [`DEFAULT_RPC_URLS`]. A
/// revert is an answer and ends the search; a network or server error moves on to the next RPC. `Err` only when none
/// could answer.
pub(crate) async fn eth_call_any(
    configured_rpc: Option<&str>,
    from: Option<Address>,
    to: Address,
    data: &[u8],
) -> Result<CallOutcome> {
    eth_call_first(&rpc_urls(configured_rpc), from, to, data).await
}

/// What a node said to one `eth_estimateGas`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum GasOutcome {
    /// The call runs with this much gas.
    Estimated(u64),
    /// The call reverts, a definite answer: the node's message, then the revert data when it sent any.
    Reverted(String),
}

/// The code at `address`, exactly (empty when there is no contract), from `configured_rpc`, then
/// [`DEFAULT_RPC_URLS`]. The first answer wins; a network or server error, or a reply that isn't exactly hex bytes,
/// moves on to the next RPC. `Err` only when none could answer.
pub(crate) async fn eth_get_code_any(configured_rpc: Option<&str>, address: Address) -> Result<Vec<u8>> {
    get_code_first(&rpc_urls(configured_rpc), address).await
}

/// `eth_estimateGas` of `data` from `from` to `to`, from `configured_rpc`, then [`DEFAULT_RPC_URLS`]. A revert is
/// an answer and ends the search; a network or server error, or a reply that isn't a gas quantity, moves on to the
/// next RPC. `Err` only when none could answer.
pub(crate) async fn eth_estimate_gas_any(
    configured_rpc: Option<&str>,
    from: Address,
    to: Address,
    data: &[u8],
) -> Result<GasOutcome> {
    estimate_gas_first(&rpc_urls(configured_rpc), from, to, data).await
}

/// `configured_rpc` (if set), then [`DEFAULT_RPC_URLS`].
fn rpc_urls(configured_rpc: Option<&str>) -> Vec<&str> {
    configured_rpc.into_iter().chain(DEFAULT_RPC_URLS.iter().copied()).collect()
}

/// [`eth_call_any`] over exactly `urls`, in order.
async fn eth_call_first(urls: &[&str], from: Option<Address>, to: Address, data: &[u8]) -> Result<CallOutcome> {
    let client = strict_rpc_http()?;
    let mut last_err = eyre!("no RPC configured");
    for url in urls {
        let rpc = Rpc { client: client.clone(), url: (*url).to_string() };
        match rpc.eth_call_outcome(from, to, data).await {
            Ok(outcome) => return Ok(outcome),
            Err(e) => last_err = e,
        }
    }
    Err(last_err)
}

/// The receipt of `tx` from `configured_rpc`, then [`DEFAULT_RPC_URLS`]. `Ok(None)`: not mined yet as far as every
/// RPC that answered knows. The first receipt found wins (a lagging node may not have it yet). `Err` only when none
/// could answer.
pub async fn eth_get_transaction_receipt(configured_rpc: Option<&str>, tx: B256) -> Result<Option<ReceiptStatus>> {
    receipt_first(&rpc_urls(configured_rpc), tx).await
}

/// [`eth_get_transaction_receipt`] with the transaction's logs, each read exactly: a receipt whose logs don't read
/// is not an answer.
pub async fn eth_get_transaction_receipt_with_logs(configured_rpc: Option<&str>, tx: B256) -> Result<Option<Receipt>> {
    read_receipt_first(&rpc_urls(configured_rpc), tx, receipt_with_logs_of).await
}

/// The transaction `tx` from `configured_rpc`, then [`DEFAULT_RPC_URLS`], each field read exactly. `Ok(None)`: no RPC
/// that answered knows it. The first one found wins. `Err` only when none could answer.
pub async fn eth_get_transaction(configured_rpc: Option<&str>, tx: B256) -> Result<Option<SentTx>> {
    read_by_hash_first(&rpc_urls(configured_rpc), "eth_getTransactionByHash", tx, transaction_of).await
}

/// [`eth_get_transaction_receipt`] over exactly `urls`, in order.
async fn receipt_first(urls: &[&str], tx: B256) -> Result<Option<ReceiptStatus>> {
    read_receipt_first(urls, tx, receipt_of).await
}

/// The receipt of `tx` over exactly `urls`, in order, as `read` takes it from a node's `result`.
async fn read_receipt_first<T>(
    urls: &[&str],
    tx: B256,
    read: fn(B256, &Value) -> Result<Option<T>>,
) -> Result<Option<T>> {
    read_by_hash_first(urls, "eth_getTransactionReceipt", tx, read).await
}

/// `method` of transaction `tx` over exactly `urls`, in order, as `read` takes it from a node's `result`.
/// `Ok(None)`: every node that answered doesn't know it (`null`). The first one found wins.
async fn read_by_hash_first<T>(
    urls: &[&str],
    method: &'static str,
    tx: B256,
    read: fn(B256, &Value) -> Result<Option<T>>,
) -> Result<Option<T>> {
    let client = strict_rpc_http()?;
    let mut unknown = false;
    let mut last_err = eyre!("no RPC configured");
    for url in urls {
        let rpc = Rpc { client: client.clone(), url: (*url).to_string() };
        let reply = rpc.request_2xx(method, json!([tx.to_string()])).await;
        match reply.and_then(|reply| rpc.result(reply)).and_then(|result| read(tx, &result)) {
            Ok(Some(found)) => return Ok(Some(found)),
            // An answer, but this node may lag: ask the rest before saying it isn't known.
            Ok(None) => unknown = true,
            Err(e) => last_err = e,
        }
    }
    if unknown {
        Ok(None)
    } else {
        Err(last_err)
    }
}

/// [`eth_get_code_any`] over exactly `urls`, in order.
async fn get_code_first(urls: &[&str], address: Address) -> Result<Vec<u8>> {
    let client = strict_rpc_http()?;
    let mut last_err = eyre!("no RPC configured");
    for url in urls {
        let rpc = Rpc { client: client.clone(), url: (*url).to_string() };
        let reply = rpc.request_2xx("eth_getCode", json!([address.to_string(), "latest"])).await;
        let code = reply.and_then(|reply| rpc.result(reply)).and_then(|result| {
            let text = result.as_str().ok_or_else(|| eyre!("eth_getCode result isn't text"))?;
            hex_exactly(text, None)
        });
        match code {
            Ok(code) => return Ok(code),
            Err(e) => last_err = e,
        }
    }
    Err(last_err)
}

/// [`eth_estimate_gas_any`] over exactly `urls`, in order.
async fn estimate_gas_first(urls: &[&str], from: Address, to: Address, data: &[u8]) -> Result<GasOutcome> {
    let client = strict_rpc_http()?;
    let mut last_err = eyre!("no RPC configured");
    // The call object alone: the node estimates against its latest state.
    let params = json!([{"from": from.to_string(), "to": to.to_string(), "data": format!("0x{}", hex::encode(data))}]);
    for url in urls {
        let rpc = Rpc { client: client.clone(), url: (*url).to_string() };
        let reply = rpc.request_2xx("eth_estimateGas", params.clone()).await;
        match reply.and_then(|reply| parse_estimate_reply(&reply).map_err(|e| eyre!("{e} (from {})", rpc.url))) {
            Ok(outcome) => return Ok(outcome),
            Err(e) => last_err = e,
        }
    }
    Err(last_err)
}

/// A JSON-RPC reply to `eth_estimateGas`: a gas quantity, a revert ([`is_revert_error`]), or an error.
fn parse_estimate_reply(reply: &Value) -> Result<GasOutcome> {
    if reply.get("error").is_some() && reply.get("result").is_some() {
        return Err(eyre!("RPC reply has both a result and an error"));
    }
    if let Some(error) = reply.get("error") {
        if !is_revert_error(error) {
            return Err(eyre!("RPC error: {error}"));
        }
        return Ok(GasOutcome::Reverted(revert_reason(error)));
    }
    let result = reply.get("result").and_then(Value::as_str).ok_or_else(|| eyre!("RPC reply has no gas estimate"))?;
    // A quantity: "0x" and 1 to 16 hex digits, so it fits a u64.
    let digits = result
        .strip_prefix("0x")
        .filter(|digits| (1..=16).contains(&digits.len()) && digits.bytes().all(|b| b.is_ascii_hexdigit()))
        .ok_or_else(|| eyre!("gas estimate {result:?} isn't a hex quantity"))?;
    u64::from_str_radix(digits, 16).map(GasOutcome::Estimated).map_err(|e| eyre!("gas estimate {result:?}: {e}"))
}

/// The `eth_call` params: the call object (with `from` only when given), at the latest block.
fn eth_call_params(from: Option<Address>, to: Address, data: &[u8]) -> Value {
    let (to, data) = (to.to_string(), format!("0x{}", hex::encode(data)));
    let call = match from {
        Some(from) => json!({"from": from.to_string(), "to": to, "data": data}),
        None => json!({"to": to, "data": data}),
    };
    json!([call, "latest"])
}

/// A JSON-RPC reply to `eth_call`: return data, a revert ([`is_revert_error`]), or an error.
fn parse_call_reply(reply: &Value) -> Result<CallOutcome> {
    if reply.get("error").is_some() && reply.get("result").is_some() {
        return Err(eyre!("RPC reply has both a result and an error"));
    }
    if let Some(error) = reply.get("error") {
        if !is_revert_error(error) {
            return Err(eyre!("RPC error: {error}"));
        }
        return Ok(CallOutcome::Reverted(revert_reason(error)));
    }
    let result = reply.get("result").and_then(Value::as_str).ok_or_else(|| eyre!("RPC reply has no result"))?;
    // Exactly one "0x", then even-length hex: "" or "0x0x" is a broken reply, not empty return data.
    let digits = result.strip_prefix("0x").ok_or_else(|| eyre!("eth_call result {result:?} doesn't start with 0x"))?;
    let bytes = hex::decode(digits).map_err(|e| eyre!("bad hex in eth_call result: {e}"))?;
    Ok(CallOutcome::Returned(bytes))
}

/// A revert error's text: its message, then its revert data when it carries any.
fn revert_reason(error: &Value) -> String {
    let message = error.get("message").and_then(Value::as_str).map_or_else(|| error.to_string(), str::to_string);
    match error.get("data").and_then(Value::as_str) {
        Some(data) if !data.is_empty() && data != "0x" => format!("{message} ({data})"),
        _ => message,
    }
}

/// The receipt in `result`, if it is the one for `tx`.
fn receipt_of(tx: B256, result: &Value) -> Result<Option<ReceiptStatus>> {
    if !result.is_null() {
        let named = result.get("transactionHash").and_then(Value::as_str).and_then(|hash| hash.parse::<B256>().ok());
        if named != Some(tx) {
            return Err(eyre!("the receipt sent for {tx} is for another transaction"));
        }
    }
    parse_receipt(result)
}

/// [`receipt_of`] with the receipt's logs, each read by [`parse_log`].
fn receipt_with_logs_of(tx: B256, result: &Value) -> Result<Option<Receipt>> {
    let Some(status) = receipt_of(tx, result)? else { return Ok(None) };
    let logs = result.get("logs").and_then(Value::as_array).ok_or_else(|| eyre!("receipt has no logs"))?;
    let logs = logs.iter().map(|log| parse_log(tx, log)).collect::<Result<Vec<_>>>()?;
    Ok(Some(Receipt { status, logs }))
}

/// One log of `tx`'s receipt: an object with a 20-byte address, at most four 32-byte topics and hex data, not
/// removed by a reorg, and naming `tx` when it names a transaction at all.
fn parse_log(tx: B256, log: &Value) -> Result<ReceiptLog> {
    const MAX_TOPICS: usize = 4;
    let log = log.as_object().ok_or_else(|| eyre!("a receipt log isn't an object"))?;
    let text = |name: &str| log.get(name).and_then(Value::as_str).ok_or_else(|| eyre!("a receipt log has no {name}"));
    let address = Address::from_slice(&hex_exactly(text("address")?, Some(20))?);
    let topics = log.get("topics").and_then(Value::as_array).ok_or_else(|| eyre!("a receipt log has no topics"))?;
    if topics.len() > MAX_TOPICS {
        return Err(eyre!("a receipt log has {} topics", topics.len()));
    }
    let topics = topics
        .iter()
        .map(|topic| {
            let topic = topic.as_str().ok_or_else(|| eyre!("a receipt log topic isn't text"))?;
            Ok(B256::from_slice(&hex_exactly(topic, Some(32))?))
        })
        .collect::<Result<Vec<_>>>()?;
    let data = Bytes::from(hex_exactly(text("data")?, None)?);
    if log.get("removed").is_some_and(|removed| removed != &Value::Bool(false)) {
        return Err(eyre!("a receipt log was removed"));
    }
    if let Some(named) = log.get("transactionHash") {
        let named = named.as_str().map(|hash| hex_exactly(hash, Some(32))).transpose()?;
        if named.as_deref() != Some(tx.as_slice()) {
            return Err(eyre!("a log in the receipt for {tx} is for another transaction"));
        }
    }
    Ok(ReceiptLog { address, topics, data })
}

/// The transaction in `result` (`null` when the node doesn't know it), if it is `tx`: a 20-byte sender, a 20-byte
/// recipient or `null` for a creation, and hex input.
fn transaction_of(tx: B256, result: &Value) -> Result<Option<SentTx>> {
    if result.is_null() {
        return Ok(None);
    }
    let field = |name: &str| result.get(name).and_then(Value::as_str).ok_or_else(|| eyre!("transaction has no {name}"));
    if hex_exactly(field("hash")?, Some(32))? != tx.as_slice() {
        return Err(eyre!("the transaction sent for {tx} is another one"));
    }
    let from = Address::from_slice(&hex_exactly(field("from")?, Some(20))?);
    let to = match result.get("to") {
        Some(Value::Null) => None,
        Some(Value::String(to)) => Some(Address::from_slice(&hex_exactly(to, Some(20))?)),
        _ => return Err(eyre!("transaction {tx} has no recipient, not even null")),
    };
    let input = Bytes::from(hex_exactly(field("input")?, None)?);
    Ok(Some(SentTx { from, to, input }))
}

/// `0x`, then hex digits for exactly `len` bytes when given, else for any whole number of bytes.
fn hex_exactly(text: &str, len: Option<usize>) -> Result<Vec<u8>> {
    let digits = text.strip_prefix("0x").ok_or_else(|| eyre!("{text:?} doesn't start with 0x"))?;
    let bytes = hex::decode(digits).map_err(|e| eyre!("bad hex {text:?}: {e}"))?;
    match len {
        Some(len) if bytes.len() != len => Err(eyre!("{text:?} isn't {len} bytes")),
        _ => Ok(bytes),
    }
}

/// The `result` of `eth_getTransactionReceipt`: `null` while not mined.
fn parse_receipt(result: &Value) -> Result<Option<ReceiptStatus>> {
    if result.is_null() {
        return Ok(None);
    }
    let field = |name: &str| result.get(name).and_then(Value::as_str).ok_or_else(|| eyre!("receipt has no {name}"));
    let success = match field("status")? {
        "0x1" => true,
        "0x0" => false,
        other => return Err(eyre!("receipt status {other} is neither 0 nor 1")),
    };
    let block = field("blockNumber")?;
    let block = block
        .strip_prefix("0x")
        .filter(|digits| !digits.is_empty())
        .and_then(|digits| u64::from_str_radix(digits, 16).ok())
        .ok_or_else(|| eyre!("receipt block number {block} isn't a hex quantity"))?;
    Ok(Some(ReceiptStatus { success, block }))
}

async fn detect_wallets_inner(eoa: Address, configured_rpc: Option<&str>) -> Result<Vec<WalletCandidate>> {
    let rpc = Rpc::connect(configured_rpc).await?;
    let wallet_id = left_pad_32(eoa);

    // Both Deposit Wallet shapes checked concurrently, not sequentially.
    let deposit_wallet_futs = [DEPOSIT_WALLET_LEGACY_IMPL, DEPOSIT_WALLET_BEACON].into_iter().map(|implementation| {
        let rpc = &rpc;
        let data = predict_wallet_calldata(implementation, wallet_id);
        async move {
            let result = rpc.eth_call(DEPOSIT_WALLET_FACTORY, &data).await.ok()?;
            decode_address_result(&result).ok().map(|addr| (addr, WalletKind::DepositWallet))
        }
    });
    let mut raw_candidates: Vec<(Address, WalletKind)> =
        futures_util::future::join_all(deposit_wallet_futs).await.into_iter().flatten().collect();

    if let Some(addr) = derive_safe_wallet(eoa, POLYGON) {
        raw_candidates.push((addr, WalletKind::GnosisSafe));
    }
    if let Some(addr) = derive_proxy_wallet(eoa, POLYGON) {
        raw_candidates.push((addr, WalletKind::ProxyWallet));
    }

    // Deduplicate by address: the two Deposit Wallet clone shapes (legacy UUPS +
    // current Beacon) frequently predict the SAME address, and a derived
    // Safe/Proxy can coincide too. Keep the first (highest-priority) kind so the
    // picker never shows the same address twice.
    let mut seen = std::collections::HashSet::new();
    raw_candidates.retain(|(addr, _)| seen.insert(*addr));

    // Likewise, check all candidates' on-chain code concurrently.
    let code_futs = raw_candidates.iter().map(|&(address, kind)| {
        let rpc = &rpc;
        async move { rpc.get_code(address).await.unwrap_or(false).then_some(WalletCandidate { address, kind }) }
    });
    let confirmed = futures_util::future::join_all(code_futs).await.into_iter().flatten().collect();
    Ok(confirmed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::str::FromStr;

    /// A revert is a definite "not a Deposit Wallet"; a network or server
    /// error is not an answer at all (the engine start retries instead of
    /// guessing).
    #[test]
    fn a_revert_is_an_answer_but_a_network_error_is_not() {
        let revert = eyre!("RPC error from https://x: {{\"code\":3,\"message\":\"execution reverted\"}}");
        assert!(is_revert(&revert));
        let geth = eyre!("RPC error from https://x: {{\"code\":-32000,\"message\":\"Execution Reverted\"}}");
        assert!(is_revert(&geth));
        for not in [
            "error sending request for url",
            "RPC error from https://x: {\"code\":-32005,\"message\":\"rate limited\"}",
            "operation timed out",
        ] {
            assert!(!is_revert(&eyre!("{not}")), "{not}");
        }
        // The reply that names a deposit wallet (ABI-encoded "DepositWallet").
        assert!(is_deposit_wallet_domain("0x0f...4465706F73697457616C6C6574..."));
        assert!(!is_deposit_wallet_domain("0x"));
    }

    /// Live (`cargo test -- --ignored`, set PF_LIVE_WALLET=0x… to a Polymarket
    /// wallet address): the check returns a definite answer through the public
    /// RPCs, and an unreachable RPC alone yields an error, not a guess.
    #[tokio::test]
    #[ignore = "network"]
    async fn live_deposit_wallet_check() {
        let Ok(addr) = std::env::var("PF_LIVE_WALLET") else { return };
        let addr: Address = addr.parse().unwrap();
        let answer = deposit_wallet_check(addr, None).await;
        eprintln!("deposit wallet? {answer:?}");
        assert!(answer.is_ok(), "{answer:?}");
        // A non-contract address answers too (definitely not a deposit wallet).
        let eoa: Address = "0x000000000000000000000000000000000000dEaD".parse().unwrap();
        assert!(!deposit_wallet_check(eoa, None).await.unwrap());
    }

    #[test]
    fn selector_matches_known_value() {
        // keccak256("predictWalletAddress(address,bytes32)")[..4] — verified
        // against the live Deposit Wallet Factory contract on Polygon.
        assert_eq!(hex::encode(predict_wallet_address_selector()), "1f264778");
    }

    #[test]
    fn wallet_id_left_pads_address() {
        let addr = Address::from_str("0xe2d1DB006b8042c99AA8Ae31a0ada8D9b7f11c4E").unwrap();
        let id = left_pad_32(addr);
        assert_eq!(&id[..12], &[0u8; 12]);
        assert_eq!(&id[12..], addr.as_slice());
    }

    #[test]
    fn calldata_layout_matches_known_call() {
        // Reproduces the exact calldata verified against the live factory.
        let implementation = Address::from_str("0x7A18EDfe055488A3128f01F563e5B479D92ffc3a").unwrap();
        let eoa = Address::from_str("0xe2d1DB006b8042c99AA8Ae31a0ada8D9b7f11c4E").unwrap();
        let data = predict_wallet_calldata(implementation, left_pad_32(eoa));
        assert_eq!(
            hex::encode(&data),
            "1f2647780000000000000000000000007a18edfe055488a3128f01f563e5b479d92ffc3a\
             000000000000000000000000e2d1db006b8042c99aa8ae31a0ada8d9b7f11c4e"
        );
    }

    #[test]
    fn decode_address_result_takes_last_20_bytes() {
        let result = "0x00000000000000000000000078f3fbbad90d9076126e05cb4b834c074a84cfb0";
        let addr = decode_address_result(result).unwrap();
        assert_eq!(addr, Address::from_str("0x78f3fbbaD90D9076126E05Cb4b834C074a84CFb0").unwrap());
    }

    #[test]
    fn parses_pusd_balance_in_usd() {
        // 100.123456 pUSD = 100_123_456 base units (6 decimals).
        let hex = format!("0x{:064x}", 100_123_456u128);
        assert_eq!(parse_token_amount(&hex, 6).unwrap().to_string(), "100.123456");
        assert_eq!(parse_token_amount(&format!("0x{:064x}", 0u8), 6).unwrap().to_string(), "0.000000");
        assert!(parse_token_amount("0x12", 6).is_err());
    }

    #[test]
    fn balance_of_calldata_is_selector_plus_padded_owner() {
        let owner = Address::from_str("0xe2d1DB006b8042c99AA8Ae31a0ada8D9b7f11c4E").unwrap();
        let mut data = BALANCE_OF_SELECTOR.to_vec();
        data.extend_from_slice(&left_pad_32(owner));
        assert_eq!(hex::encode(&data), "70a08231000000000000000000000000e2d1db006b8042c99aa8ae31a0ada8d9b7f11c4e");
    }

    #[test]
    fn decode_address_result_rejects_short_input() {
        assert!(decode_address_result("0x1234").is_err());
    }

    const WALLET: Address = address!("0x3393b07edc7ba5180db56eb0c64f8eb3ed018537");

    #[test]
    fn eth_call_params_carry_from_only_when_given() {
        let to = DEPOSIT_WALLET_FACTORY;
        assert_eq!(
            eth_call_params(None, to, &[0xab, 0x01]),
            json!([{"to": "0x00000000000Fb5C9ADea0298D729A0CB3823Cc07", "data": "0xab01"}, "latest"])
        );
        assert_eq!(
            eth_call_params(Some(WALLET), to, &[]),
            json!([
                {"from": "0x3393B07edC7Ba5180Db56eb0c64F8eB3ED018537",
                 "to": "0x00000000000Fb5C9ADea0298D729A0CB3823Cc07", "data": "0x"},
                "latest"
            ])
        );
    }

    #[test]
    fn call_replies_are_return_data_a_revert_or_an_error() {
        let reply = |v: Value| parse_call_reply(&v);
        assert_eq!(
            reply(json!({"jsonrpc":"2.0","id":1,"result":"0x00ff"})).unwrap(),
            CallOutcome::Returned(vec![0x00, 0xff])
        );
        assert_eq!(reply(json!({"jsonrpc":"2.0","id":1,"result":"0x"})).unwrap(), CallOutcome::Returned(vec![]));
        // geth: code 3 with the revert data.
        assert_eq!(
            reply(
                json!({"jsonrpc":"2.0","id":1,"error":{"code":3,"message":"execution reverted","data":"0x5d0e2d7b"}})
            )
            .unwrap(),
            CallOutcome::Reverted("execution reverted (0x5d0e2d7b)".into())
        );
        // Erigon-style: no data, the reason in the message.
        assert_eq!(
            reply(json!({"jsonrpc":"2.0","id":1,"error":{"code":-32000,"message":"Execution Reverted: no balance"}}))
                .unwrap(),
            CallOutcome::Reverted("Execution Reverted: no balance".into())
        );
        for not_an_answer in [
            json!({"jsonrpc":"2.0","id":1,"error":{"code":-32005,"message":"rate limited"}}),
            json!({"jsonrpc":"2.0","id":1}),
            json!({"jsonrpc":"2.0","id":1,"result":"0xzz"}),
            json!({"jsonrpc":"2.0","id":1,"result":7}),
            json!("bad gateway"),
        ] {
            assert!(parse_call_reply(&not_an_answer).is_err(), "{not_an_answer}");
        }
    }

    #[test]
    fn receipts_parse_status_and_block() {
        assert_eq!(parse_receipt(&Value::Null).unwrap(), None);
        assert_eq!(
            parse_receipt(&json!({"status":"0x1","blockNumber":"0x5e83549"})).unwrap(),
            Some(ReceiptStatus { success: true, block: 0x5e8_3549 })
        );
        assert_eq!(
            parse_receipt(&json!({"status":"0x0","blockNumber":"0x10"})).unwrap(),
            Some(ReceiptStatus { success: false, block: 16 })
        );
        for bad in [
            json!({"blockNumber":"0x10"}),
            json!({"status":"0x2","blockNumber":"0x10"}),
            json!({"status":"0x1"}),
            json!({"status":"0x1","blockNumber":"16"}),
            json!({"status":"0x1","blockNumber":"0x"}),
            json!("0x1"),
        ] {
            assert!(parse_receipt(&bad).is_err(), "{bad}");
        }
    }

    /// A mined receipt of `tx` carrying `logs`.
    fn receipt_with(tx: B256, logs: Value) -> Value {
        json!({"transactionHash": tx, "status": "0x1", "blockNumber": "0x10", "logs": logs})
    }

    /// A log as nodes send it: lower-case hex, with its block and transaction fields.
    fn node_log(tx: B256, address: &str, topics: Value, data: &str) -> Value {
        json!({
            "address": address, "topics": topics, "data": data, "blockNumber": "0x10", "transactionHash": tx,
            "transactionIndex": "0x0", "blockHash": B256::repeat_byte(0x99), "logIndex": "0x3", "removed": false
        })
    }

    #[test]
    fn a_receipt_with_logs_reads_every_log_exactly() {
        let tx = B256::repeat_byte(0x67);
        let emitter = "0xd93b25cb943d14d0d34fbaf01fc93a0f8b5f6e47";
        let topic = B256::repeat_byte(0x44);
        let data = format!("0x{}{}", "06".repeat(32), "00".repeat(32));
        let logs = json!([node_log(tx, emitter, json!([topic]), &data), node_log(tx, emitter, json!([]), "0x")]);
        let found = receipt_with_logs_of(tx, &receipt_with(tx, logs)).unwrap().unwrap();
        assert_eq!(found.status, ReceiptStatus { success: true, block: 16 });
        assert_eq!(
            found.logs,
            [
                ReceiptLog {
                    address: emitter.parse().unwrap(),
                    topics: vec![topic],
                    data: hex::decode(&data[2..]).unwrap().into()
                },
                ReceiptLog { address: emitter.parse().unwrap(), topics: Vec::new(), data: Default::default() },
            ]
        );
        assert_eq!(receipt_with_logs_of(tx, &Value::Null).unwrap(), None);
        let reverted = json!({"transactionHash": tx, "status": "0x0", "blockNumber": "0x10", "logs": []});
        assert_eq!(receipt_with_logs_of(tx, &reverted).unwrap().unwrap().logs, []);
    }

    #[test]
    fn a_receipt_whose_logs_dont_read_exactly_is_an_error() {
        let tx = B256::repeat_byte(0x67);
        let emitter = "0xd93b25cb943d14d0d34fbaf01fc93a0f8b5f6e47";
        let topic = json!([B256::repeat_byte(0x44)]);
        let log = |address: &str, topics: Value, data: &str| node_log(tx, address, topics, data);
        let mut removed = log(emitter, topic.clone(), "0x");
        removed["removed"] = json!(true);
        let mut elsewhere = log(emitter, topic.clone(), "0x");
        elsewhere["transactionHash"] = json!(B256::repeat_byte(0x68));
        let five = json!([B256::ZERO, B256::ZERO, B256::ZERO, B256::ZERO, B256::ZERO]);
        for logs in [
            json!(null),
            json!({}),
            json!(["log"]),
            json!([[emitter, topic.clone(), "0x"]]),
            json!([{"topics": topic.clone(), "data": "0x"}]),
            json!([{"address": emitter, "data": "0x"}]),
            json!([{"address": emitter, "topics": topic.clone()}]),
            json!([log("0xd93b25cb943d14d0d34fbaf01fc93a0f8b5f6e", topic.clone(), "0x")]),
            json!([log("d93b25cb943d14d0d34fbaf01fc93a0f8b5f6e47", topic.clone(), "0x")]),
            json!([log(emitter, json!(["0x44"]), "0x")]),
            json!([log(emitter, json!([7]), "0x")]),
            json!([log(emitter, json!("0x44"), "0x")]),
            json!([log(emitter, five, "0x")]),
            json!([log(emitter, topic.clone(), "0x0")]),
            json!([log(emitter, topic.clone(), "")]),
            json!([log(emitter, topic.clone(), "0xzz")]),
            json!([removed]),
            json!([elsewhere]),
        ] {
            let mut receipt = receipt_with(tx, logs.clone());
            if logs.is_null() {
                receipt.as_object_mut().unwrap().remove("logs");
            }
            assert!(receipt_with_logs_of(tx, &receipt).is_err(), "{logs}");
        }
        // The receipt itself is read as strictly as without logs.
        let other = receipt_with(B256::repeat_byte(0x68), json!([]));
        assert!(receipt_with_logs_of(tx, &other).is_err());
    }

    #[test]
    fn a_sent_transaction_is_read_exactly() {
        let tx = B256::repeat_byte(0x67);
        let from = "0x4da9395388791c22684e03779c3de10934eb9cfb";
        let to = "0xd216153c06e857cd7f72665e0af1d7d82172f494";
        let sent = |fields: Value| {
            let mut sent = json!({"hash": tx, "from": from, "to": to, "input": "0x405cec67", "nonce": "0x1"});
            for (name, value) in fields.as_object().unwrap() {
                if value == "absent" {
                    sent.as_object_mut().unwrap().remove(name);
                } else {
                    sent[name] = value.clone();
                }
            }
            sent
        };
        let found = transaction_of(tx, &sent(json!({}))).unwrap().unwrap();
        assert_eq!(
            found,
            SentTx {
                from: from.parse().unwrap(),
                to: Some(to.parse().unwrap()),
                input: Bytes::from(vec![0x40, 0x5c, 0xec, 0x67])
            }
        );
        // The same hash in upper-case hex counts, a creation has no recipient, and empty input is input.
        let upper = format!("0x{}", hex::encode_upper(tx));
        let creation = transaction_of(tx, &sent(json!({"hash": upper, "to": null, "input": "0x"}))).unwrap().unwrap();
        assert_eq!((creation.to, creation.input.len()), (None, 0));
        assert_eq!(transaction_of(tx, &json!(null)).unwrap(), None);

        for bad in [
            json!({"hash": B256::repeat_byte(0x68)}),
            json!({"hash": "absent"}),
            json!({"hash": "0x67"}),
            json!({"from": "absent"}),
            json!({"from": "0x4da9395388791c22684e03779c3de10934eb9c"}),
            json!({"from": "4da9395388791c22684e03779c3de10934eb9cfb"}),
            json!({"from": 7}),
            json!({"to": "absent"}),
            json!({"to": "0xd216"}),
            json!({"to": 7}),
            json!({"input": "absent"}),
            json!({"input": "0x405cec6"}),
            json!({"input": ""}),
            json!({"input": "0xzz"}),
        ] {
            assert!(transaction_of(tx, &sent(bad.clone())).is_err(), "{bad}");
        }
        for bad in [json!("0x"), json!([]), json!(7)] {
            assert!(transaction_of(tx, &bad).is_err(), "{bad}");
        }
    }

    #[tokio::test]
    async fn the_transaction_is_asked_by_its_hash_and_the_first_found_wins() {
        let tx = B256::repeat_byte(0x67);
        let refused = refused_url().await;
        let lagging = Node::answering(json!({"result": null})).await;
        let other = Node::answering(json!({"result": {"hash": B256::repeat_byte(0x68), "from": WALLET, "to": null,
            "input": "0x"}}))
        .await;
        let sent = Node::answering(json!({"result": {"hash": tx, "from": WALLET, "to": null, "input": "0xab"}})).await;
        let urls = [refused.as_str(), &lagging.url, &other.url, &sent.url];
        let found = read_by_hash_first(&urls, "eth_getTransactionByHash", tx, transaction_of).await.unwrap();
        assert_eq!(found, Some(SentTx { from: WALLET, to: None, input: Bytes::from(vec![0xab]) }));
        let asked = sent.requests();
        assert_eq!(asked[0]["method"], "eth_getTransactionByHash");
        assert_eq!(asked[0]["params"], json!([tx.to_string()]));

        let unknown = [refused.as_str(), &lagging.url, &other.url];
        assert_eq!(read_by_hash_first(&unknown, "eth_getTransactionByHash", tx, transaction_of).await.unwrap(), None);
        let unanswered = [refused.as_str(), &other.url];
        assert!(read_by_hash_first(&unanswered, "eth_getTransactionByHash", tx, transaction_of).await.is_err());
    }

    #[tokio::test]
    async fn the_receipt_with_logs_is_asked_like_the_receipt() {
        let tx = B256::repeat_byte(0x67);
        let refused = refused_url().await;
        let lagging = Node::answering(json!({"result": null})).await;
        let mined = Node::answering(json!({"result": receipt_with(tx, json!([]))})).await;
        let urls = [refused.as_str(), &lagging.url, &mined.url];
        let found = read_receipt_first(&urls, tx, receipt_with_logs_of).await.unwrap().unwrap();
        assert_eq!((found.status.success, found.logs.len()), (true, 0));
        let asked = mined.requests();
        assert_eq!(asked[0]["method"], "eth_getTransactionReceipt");
        assert_eq!(asked[0]["params"], json!([tx.to_string()]));
        assert_eq!(
            read_receipt_first(&[refused.as_str(), &lagging.url], tx, receipt_with_logs_of).await.unwrap(),
            None
        );
    }

    #[tokio::test]
    async fn the_code_is_read_exactly_from_the_first_rpc_that_answers() {
        let refused = refused_url().await;
        let broken = Node::with_body("502 Bad Gateway", "bad gateway").await;
        let limited = Node::answering(json!({"error":{"code":-32005,"message":"rate limited"}})).await;
        let both = Node::answering(json!({"result":"0x60", "error":{"code":-32000,"message":"odd"}})).await;
        let answering = Node::answering(json!({"result":"0x6001"})).await;
        let urls = [refused.as_str(), &broken.url, &limited.url, &both.url, &answering.url];
        assert_eq!(get_code_first(&urls, WALLET).await.unwrap(), vec![0x60, 0x01]);
        let asked = answering.requests();
        assert_eq!(asked[0]["method"], "eth_getCode");
        assert_eq!(asked[0]["params"], json!(["0x3393B07edC7Ba5180Db56eb0c64F8eB3ED018537", "latest"]));

        // No contract is an answer too.
        let empty = Node::answering(json!({"result":"0x"})).await;
        assert_eq!(get_code_first(&[empty.url.as_str(), &answering.url], WALLET).await.unwrap(), Vec::<u8>::new());
        assert!(answering.requests().len() == 1, "the RPC after an answer isn't asked");

        for bad in [json!("0x6"), json!("6001"), json!("0xzz"), json!(""), json!(42), json!(null), json!(["0x60"])] {
            let node = Node::answering(json!({ "result": bad })).await;
            let code = get_code_first(&[node.url.as_str(), &answering.url], WALLET).await.unwrap();
            assert_eq!(code, vec![0x60, 0x01], "moved past {bad}");
            assert!(get_code_first(&[node.url.as_str()], WALLET).await.is_err(), "{bad}");
        }
        let overloaded =
            Node::with_body("503 Service Unavailable", r#"{"jsonrpc":"2.0","id":1,"result":"0x60"}"#).await;
        assert!(get_code_first(&[overloaded.url.as_str()], WALLET).await.is_err());
        assert!(get_code_first(&[refused.as_str(), &broken.url, &limited.url], WALLET).await.is_err());
        assert!(get_code_first(&[], WALLET).await.is_err());
    }

    #[tokio::test]
    async fn the_gas_estimate_is_a_quantity_or_a_revert() {
        let to = DEPOSIT_WALLET_FACTORY;
        let refused = refused_url().await;
        let limited = Node::answering(json!({"error":{"code":-32005,"message":"rate limited"}})).await;
        let answering = Node::answering(json!({"result":"0x5208"})).await;
        let urls = [refused.as_str(), &limited.url, &answering.url];
        assert_eq!(estimate_gas_first(&urls, WALLET, to, &[0xab]).await.unwrap(), GasOutcome::Estimated(21_000));
        let asked = answering.requests();
        assert_eq!(asked[0]["method"], "eth_estimateGas");
        assert_eq!(
            asked[0]["params"],
            json!([{"from": "0x3393B07edC7Ba5180Db56eb0c64F8eB3ED018537",
                    "to": "0x00000000000Fb5C9ADea0298D729A0CB3823Cc07", "data": "0xab"}])
        );

        // A revert is an answer: the RPC after it isn't asked.
        let reverting = Node::answering(json!({"error":{"code":3,"message":"execution reverted","data":"0x01"}})).await;
        let urls = [reverting.url.as_str(), &answering.url];
        assert_eq!(
            estimate_gas_first(&urls, WALLET, to, &[]).await.unwrap(),
            GasOutcome::Reverted("execution reverted (0x01)".into())
        );
        assert_eq!(answering.requests().len(), 1);
        let geth = Node::answering(json!({"error":{"code":-32000,"message":"execution reverted"}})).await;
        assert_eq!(
            estimate_gas_first(&[geth.url.as_str()], WALLET, to, &[]).await.unwrap(),
            GasOutcome::Reverted("execution reverted".into())
        );

        // Not a quantity, or not only one: that node can't answer.
        let too_big = format!("0x1{}", "0".repeat(16));
        for bad in [
            json!({"result":"0x"}),
            json!({"result":"5208"}),
            json!({"result":"0xzz"}),
            json!({"result": too_big}),
            json!({"result": 21000}),
            json!({"result": null}),
            json!({"result":"0x5208", "error":{"code":3,"message":"execution reverted"}}),
            json!({"error":{"code":-32000,"message":"gas required exceeds allowance (30000000)"}}),
        ] {
            let node = Node::answering(bad.clone()).await;
            let urls = [node.url.as_str(), &answering.url];
            assert_eq!(
                estimate_gas_first(&urls, WALLET, to, &[]).await.unwrap(),
                GasOutcome::Estimated(21_000),
                "{bad}"
            );
            assert!(estimate_gas_first(&[node.url.as_str()], WALLET, to, &[]).await.is_err(), "{bad}");
        }
        let overloaded =
            Node::with_body("503 Service Unavailable", r#"{"jsonrpc":"2.0","id":1,"result":"0x5208"}"#).await;
        assert!(estimate_gas_first(&[overloaded.url.as_str()], WALLET, to, &[]).await.is_err());
        assert!(estimate_gas_first(&[], WALLET, to, &[]).await.is_err());
    }

    /// A JSON-RPC node on loopback: answers every POST with `status` and `body`, and keeps each request body.
    struct Node {
        url: String,
        seen: std::sync::Arc<std::sync::Mutex<Vec<Value>>>,
    }

    impl Node {
        async fn start(status: &'static str, body: String) -> Self {
            Self::start_with(status, String::new(), body).await
        }

        /// `headers`: extra header lines, each ending in CRLF.
        async fn start_with(status: &'static str, headers: String, body: String) -> Self {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}/", listener.local_addr().unwrap());
            let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let log = std::sync::Arc::clone(&seen);
            tokio::spawn(async move {
                while let Ok((mut sock, _)) = listener.accept().await {
                    let (headers, body, log) = (headers.clone(), body.clone(), std::sync::Arc::clone(&log));
                    tokio::spawn(async move {
                        let mut req = Vec::new();
                        let mut buf = [0u8; 4096];
                        let complete = |req: &[u8]| {
                            let head_end = req.windows(4).position(|w| w == b"\r\n\r\n")? + 4;
                            let head = String::from_utf8_lossy(&req[..head_end]).to_ascii_lowercase();
                            let len: usize = head
                                .lines()
                                .find_map(|l| l.strip_prefix("content-length:"))
                                .map_or(0, |v| v.trim().parse().unwrap());
                            (req.len() >= head_end + len).then(|| req[head_end..head_end + len].to_vec())
                        };
                        let request = loop {
                            if let Some(request) = complete(&req) {
                                break request;
                            }
                            match sock.read(&mut buf).await {
                                Ok(0) | Err(_) => return,
                                Ok(n) => req.extend_from_slice(&buf[..n]),
                            }
                        };
                        log.lock().unwrap().push(serde_json::from_slice(&request).unwrap());
                        let reply = format!(
                            "HTTP/1.1 {status}\r\n{headers}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = sock.write_all(reply.as_bytes()).await;
                    });
                }
            });
            Self { url, seen }
        }

        /// A 200 JSON-RPC reply carrying `fields` (`result` or `error`).
        async fn answering(fields: Value) -> Self {
            let mut reply = json!({"jsonrpc":"2.0","id":1});
            reply.as_object_mut().unwrap().extend(fields.as_object().unwrap().clone());
            Self::start("200 OK", reply.to_string()).await
        }

        async fn with_body(status: &'static str, body: &str) -> Self {
            Self::start(status, body.to_string()).await
        }

        fn requests(&self) -> Vec<Value> {
            self.seen.lock().unwrap().clone()
        }
    }

    /// A loopback port nothing listens on: the connection is refused at once.
    async fn refused_url() -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        drop(listener);
        url
    }

    #[tokio::test]
    async fn eth_call_moves_past_failing_rpcs_and_stops_at_a_revert() {
        let refused = refused_url().await;
        let broken = Node::with_body("502 Bad Gateway", "bad gateway").await;
        let limited = Node::answering(json!({"error":{"code":-32005,"message":"rate limited"}})).await;
        let reverting = Node::answering(json!({"error":{"code":3,"message":"execution reverted","data":"0x01"}})).await;
        let answering = Node::answering(json!({"result":"0x2a"})).await;

        let urls = [refused.as_str(), &broken.url, &limited.url, &reverting.url, &answering.url];
        let outcome = eth_call_first(&urls, Some(WALLET), DEPOSIT_WALLET_FACTORY, &[0x8d, 0xa5]).await.unwrap();
        assert_eq!(outcome, CallOutcome::Reverted("execution reverted (0x01)".into()));
        // The revert was an answer: the RPC after it was never asked.
        assert!(answering.requests().is_empty());
        let asked = reverting.requests();
        assert_eq!(asked.len(), 1);
        assert_eq!(asked[0]["method"], "eth_call");
        assert_eq!(asked[0]["params"], eth_call_params(Some(WALLET), DEPOSIT_WALLET_FACTORY, &[0x8d, 0xa5]));

        let urls = [broken.url.as_str(), &answering.url];
        assert_eq!(
            eth_call_first(&urls, None, DEPOSIT_WALLET_FACTORY, &[]).await.unwrap(),
            CallOutcome::Returned(vec![0x2a])
        );

        let urls = [refused.as_str(), &broken.url, &limited.url];
        assert!(eth_call_first(&urls, None, DEPOSIT_WALLET_FACTORY, &[]).await.is_err());
        assert!(eth_call_first(&[], None, DEPOSIT_WALLET_FACTORY, &[]).await.is_err());
    }

    #[tokio::test]
    async fn the_first_receipt_found_wins_and_unmined_is_none() {
        let tx = B256::repeat_byte(0x67);
        let refused = refused_url().await;
        let lagging = Node::answering(json!({"result": null})).await;
        let mined =
            Node::answering(json!({"result": {"transactionHash": tx, "status":"0x1","blockNumber":"0x10"}})).await;

        let found = receipt_first(&[refused.as_str(), &lagging.url, &mined.url], tx).await.unwrap();
        assert_eq!(found, Some(ReceiptStatus { success: true, block: 16 }));
        let asked = mined.requests();
        assert_eq!(asked[0]["method"], "eth_getTransactionReceipt");
        assert_eq!(asked[0]["params"], json!([tx.to_string()]));

        assert_eq!(receipt_first(&[refused.as_str(), &lagging.url], tx).await.unwrap(), None);
        assert!(receipt_first(&[refused.as_str()], tx).await.is_err());
    }

    /// A non-2xx status is a server error even when its body looks like an answer.
    #[tokio::test]
    async fn a_server_error_status_moves_on_even_with_a_json_body() {
        let tx = B256::repeat_byte(0x67);
        let overloaded = Node::with_body("503 Service Unavailable", r#"{"jsonrpc":"2.0","id":1,"result":"0x"}"#).await;
        let answering = Node::answering(json!({"result":"0x2a"})).await;
        let urls = [overloaded.url.as_str(), &answering.url];
        assert_eq!(
            eth_call_first(&urls, None, DEPOSIT_WALLET_FACTORY, &[]).await.unwrap(),
            CallOutcome::Returned(vec![0x2a])
        );
        assert_eq!(overloaded.requests().len(), 1);

        let receipt = json!({"jsonrpc":"2.0","id":1,
            "result": {"transactionHash": tx, "status":"0x1","blockNumber":"0x10"}});
        let overloaded = Node::with_body("503 Service Unavailable", &receipt.to_string()).await;
        assert!(receipt_first(&[overloaded.url.as_str()], tx).await.is_err());
        let not_mined = Node::with_body("500 Internal Server Error", r#"{"jsonrpc":"2.0","id":1,"result":null}"#).await;
        assert!(receipt_first(&[not_mined.url.as_str()], tx).await.is_err());
    }

    #[tokio::test]
    async fn a_receipt_for_another_transaction_is_not_an_answer() {
        let tx = B256::repeat_byte(0x67);
        let other = Node::answering(
            json!({"result": {"transactionHash": B256::repeat_byte(0x68), "status":"0x1","blockNumber":"0x10"}}),
        )
        .await;
        let unnamed = Node::answering(json!({"result": {"status":"0x1","blockNumber":"0x10"}})).await;
        // The same hash in upper-case hex still counts.
        let upper = format!("0x{}", hex::encode_upper(tx));
        let mined =
            Node::answering(json!({"result": {"transactionHash": upper, "status":"0x0","blockNumber":"0x11"}})).await;

        assert!(receipt_first(&[other.url.as_str()], tx).await.is_err());
        assert!(receipt_first(&[unnamed.url.as_str()], tx).await.is_err());
        let found = receipt_first(&[other.url.as_str(), &unnamed.url, &mined.url], tx).await.unwrap();
        assert_eq!(found, Some(ReceiptStatus { success: false, block: 17 }));
    }

    /// Only the error's code (3) or its message says "reverted": never a key or the data field.
    #[tokio::test]
    async fn only_a_revert_error_is_a_revert() {
        let rate_limited =
            json!({"jsonrpc":"2.0","id":1,"error":{"code":-32005,"message":"rate limited","data":{"reverted":false}}});
        assert!(parse_call_reply(&rate_limited).is_err());
        let data_only = json!({"jsonrpc":"2.0","id":1,"error":{"code":-32000,"message":"busy","data":"reverted"}});
        assert!(parse_call_reply(&data_only).is_err());
        let code_3 = json!({"jsonrpc":"2.0","id":1,"error":{"code":3,"message":"VM error","data":"0x01"}});
        assert_eq!(parse_call_reply(&code_3).unwrap(), CallOutcome::Reverted("VM error (0x01)".into()));

        let limited =
            Node::answering(json!({"error":{"code":-32005,"message":"rate limited","data":{"reverted":false}}})).await;
        let answering = Node::answering(json!({"result":"0x2a"})).await;
        let urls = [limited.url.as_str(), &answering.url];
        assert_eq!(
            eth_call_first(&urls, None, DEPOSIT_WALLET_FACTORY, &[]).await.unwrap(),
            CallOutcome::Returned(vec![0x2a])
        );
    }

    #[tokio::test]
    async fn deposit_wallet_check_on_mock_nodes() {
        // An ABI-encoded eip712Domain() reply that names "DepositWallet".
        let domain = format!("0x{}{}", "00".repeat(32), "4465706f73697457616c6c6574");
        let deposit = Node::answering(json!({"result": domain})).await;
        let plain = Node::answering(json!({"result":"0x"})).await;
        let reverting = Node::answering(json!({"error":{"code":3,"message":"execution reverted"}})).await;
        let limited =
            Node::answering(json!({"error":{"code":-32005,"message":"rate limited","data":{"reverted":false}}})).await;
        let overloaded = Node::with_body("503 Service Unavailable", r#"{"jsonrpc":"2.0","id":1,"result":"0x"}"#).await;
        let refused = refused_url().await;

        assert!(deposit_wallet_check_on(&[deposit.url.as_str()], WALLET).await.unwrap());
        assert!(!deposit_wallet_check_on(&[plain.url.as_str()], WALLET).await.unwrap());
        assert!(!deposit_wallet_check_on(&[reverting.url.as_str()], WALLET).await.unwrap());
        // Neither a rate limit nor a 503 is a "no": the next RPC decides.
        let urls = [limited.url.as_str(), &overloaded.url, &deposit.url];
        assert!(deposit_wallet_check_on(&urls, WALLET).await.unwrap());
        let urls = [refused.as_str(), &limited.url, &overloaded.url];
        assert!(deposit_wallet_check_on(&urls, WALLET).await.is_err());
        let asked = deposit.requests();
        assert_eq!(asked[0]["params"], eth_call_params(None, WALLET, &[0x84, 0xb0, 0x19, 0x6e]));
    }

    #[test]
    fn a_result_is_exactly_one_0x_then_even_hex() {
        for bad in ["", "0x0x", "0x0x00", "00ff", "0x0", "0xzz", "0X00"] {
            let reply = json!({"jsonrpc":"2.0","id":1,"result": bad});
            assert!(parse_call_reply(&reply).is_err(), "{bad:?}");
        }
        let reply = json!({"jsonrpc":"2.0","id":1,"result":"0x00FF"});
        assert_eq!(parse_call_reply(&reply).unwrap(), CallOutcome::Returned(vec![0x00, 0xff]));
    }

    #[test]
    fn a_reply_with_both_result_and_error_is_malformed() {
        let both = json!({"jsonrpc":"2.0","id":1,"result":"0x",
            "error":{"code":3,"message":"execution reverted"}});
        assert!(parse_call_reply(&both).is_err());
        let null_error = json!({"jsonrpc":"2.0","id":1,"result":"0x","error":null});
        assert!(parse_call_reply(&null_error).is_err());
    }

    #[tokio::test]
    async fn malformed_replies_move_on_to_the_next_rpc() {
        let empty = Node::answering(json!({"result": ""})).await;
        let doubled = Node::answering(json!({"result": "0x0x"})).await;
        let both = Node::answering(json!({"result":"0x","error":{"code":3,"message":"execution reverted"}})).await;
        let answering = Node::answering(json!({"result":"0x2a"})).await;
        let urls = [empty.url.as_str(), &doubled.url, &both.url, &answering.url];
        assert_eq!(
            eth_call_first(&urls, None, DEPOSIT_WALLET_FACTORY, &[]).await.unwrap(),
            CallOutcome::Returned(vec![0x2a])
        );
        for node in [&empty, &doubled, &both, &answering] {
            assert_eq!(node.requests().len(), 1);
        }
        let urls = [empty.url.as_str(), &doubled.url, &both.url];
        assert!(deposit_wallet_check_on(&urls, WALLET).await.is_err());
    }

    /// A redirect is not an answer: the strict path never follows one to another endpoint.
    #[tokio::test]
    async fn a_redirect_moves_on_instead_of_following() {
        let elsewhere = Node::answering(json!({"result":"0x"})).await;
        let receipt_elsewhere = Node::answering(json!({"result": null})).await;
        let redirecting =
            Node::start_with("307 Temporary Redirect", format!("Location: {}\r\n", elsewhere.url), "{}".into()).await;
        let redirecting_receipt =
            Node::start_with("307 Temporary Redirect", format!("Location: {}\r\n", receipt_elsewhere.url), "{}".into())
                .await;
        let answering = Node::answering(json!({"result":"0x2a"})).await;

        let urls = [redirecting.url.as_str(), &answering.url];
        assert_eq!(
            eth_call_first(&urls, None, DEPOSIT_WALLET_FACTORY, &[]).await.unwrap(),
            CallOutcome::Returned(vec![0x2a])
        );
        assert!(receipt_first(&[redirecting_receipt.url.as_str()], B256::repeat_byte(0x67)).await.is_err());
        assert!(elsewhere.requests().is_empty());
        assert!(receipt_elsewhere.requests().is_empty());
    }
}
